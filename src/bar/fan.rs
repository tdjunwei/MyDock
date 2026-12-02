//! The window fan: resting the pointer on a dock app with two or more windows fans pictures of
//! them out above its icon, like a hand of cards on an arc. Hovering a card lifts it in front
//! of the others; clicking it brings that window up.
//!
//! ```text
//! root
//!  └─ outer (per card)   rotated about a point far below the icon -> the arc
//!      └─ inner          lift + scale on hover, the fly-out from the icon
//!          ├─ shadow     soft shadow in the card's shape
//!          ├─ picture    the window (rounded clip)
//!          ├─ rim        thin light edge
//!          └─ title      the window title in a pill (shown on hover)
//! ```
//!
//! Every motion is a key-frame animation the compositor plays; the UI thread only reacts to
//! the mouse.

use windows::core::{w, Interface, Result, HSTRING, PCWSTR};
use windows::Foundation::Numerics::{Vector2, Vector3};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::{D2D1_COLOR_F, D2D_POINT_2F, D2D_RECT_F};
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Gdi::{CombineRgn, CreatePolygonRgn, CreateRectRgn, DeleteObject, SetWindowRgn, ValidateRect, RGN_OR, WINDING};
use windows::Win32::System::WinRT::Composition::ICompositorDesktopInterop;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::UI::Composition::Desktop::DesktopWindowTarget;
use windows::UI::Composition::*;

use crate::comp::{self, color, v2, v3, Comp};
use crate::gfx::Gfx;

const CLASS: PCWSTR = w!("MyDock.Fan");
/// Most cards shown (the most recently used windows).
pub const MAX_CARDS: usize = 8;
const OPEN_MS: u64 = 320;
pub const CLOSE_MS: u64 = 170;
const HOVER_MS: u64 = 160;
/// Each card leaves the icon a little after the one before.
const STAGGER_MS: u64 = 22;

/// One window to show: its picture (None = draw the app icon instead) and size in pixels.
pub struct Shot {
    pub window: HWND,
    pub title: String,
    pub picture: Option<(CompositionDrawingSurface, f32, f32)>,
}

struct Card {
    window: HWND,
    outer: ContainerVisual,
    inner: ContainerVisual,
    title: SpriteVisual,
    w: f32,
    h: f32,
    angle: f32,
    /// Corners in window coordinates (rotated), for hit tests and the window region.
    corners: [(f32, f32); 4],
}

pub struct Fan {
    pub hwnd: HWND,
    /// The dock icon (its window) the fan belongs to, and the bar it is on.
    pub lead: HWND,
    pub panel: usize,
    pub hover: Option<usize>,
    pub closing: bool,
    _target: DesktopWindowTarget,
    root: ContainerVisual,
    cards: Vec<Card>,
    /// Window top-left in screen pixels.
    origin: POINT,
    /// The icon (screen pixels): the pointer may rest there without closing the fan.
    pub icon: RECT,
    /// How far each card falls back toward the icon when opening / closing.
    fly: f32,
    s: f32,
}

impl Drop for Fan {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

fn register(hinstance: HINSTANCE) {
    unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        match msg {
            WM_PAINT => {
                let _ = ValidateRect(hwnd, None);
                LRESULT(0)
            }
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            _ => match crate::app::bar_event(hwnd, msg, wp, lp) {
                Some(r) => r,
                None => DefWindowProcW(hwnd, msg, wp, lp),
            },
        }
    }
    unsafe {
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinstance,
            lpszClassName: CLASS,
            hCursor: LoadCursorW(HINSTANCE::default(), IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&wc);
    }
}

/// A window's picture scaled down to `w` x `h` (cubic filtering averages the pixels it drops,
/// so text stays crisp instead of jagged).
pub fn picture(comp: &Comp, gfx: &Gfx, px: &[u8], pw: i32, ph: i32, w: f32, h: f32) -> Option<CompositionDrawingSurface> {
    let bmp = gfx.bitmap_from_pixels(px, pw as u32, ph as u32)?;
    let surface = comp.surface(w.round().max(1.0), h.round().max(1.0)).ok()?;
    comp::draw(&surface, |dc| unsafe {
        dc.DrawBitmap(&bmp, Some(&D2D_RECT_F { left: 0.0, top: 0.0, right: w.round(), bottom: h.round() }), 1.0, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, None, None);
    })
    .ok()?;
    Some(surface)
}

/// The size a card shows a `pw` x `ph` picture at (fits a box, keeps the shape).
pub fn card_size(pw: f32, ph: f32, s: f32) -> (f32, f32) {
    let (bw, bh) = (230.0 * s, 150.0 * s);
    let a = (pw / ph.max(1.0)).clamp(0.45, 3.0);
    let (w, h) = if a > bw / bh { (bw, bw / a) } else { (bh * a, bh) };
    (w.round(), h.round())
}

fn rotate(p: (f32, f32), c: (f32, f32), deg: f32) -> (f32, f32) {
    let (sn, cs) = deg.to_radians().sin_cos();
    let (dx, dy) = (p.0 - c.0, p.1 - c.1);
    (c.0 + dx * cs - dy * sn, c.1 + dx * sn + dy * cs)
}

fn ease(c: &Compositor) -> Result<CubicBezierEasingFunction> {
    c.CreateCubicBezierEasingFunction(Vector2 { X: 0.2, Y: 0.9 }, Vector2 { X: 0.25, Y: 1.0 })
}

fn span(ms: u64) -> windows::Foundation::TimeSpan {
    windows::Foundation::TimeSpan::from(std::time::Duration::from_millis(ms))
}

fn go_v3(c: &Compositor, v: &Visual, prop: &str, to: Vector3, ms: u64, delay: u64) -> Result<()> {
    let a = c.CreateVector3KeyFrameAnimation()?;
    a.InsertKeyFrameWithEasingFunction(1.0, to, &ease(c)?)?;
    a.SetDuration(span(ms))?;
    a.SetDelayTime(span(delay))?;
    v.StartAnimation(&HSTRING::from(prop), &a)
}

fn go_f(c: &Compositor, v: &CompositionObject, prop: &str, to: f32, ms: u64, delay: u64) -> Result<()> {
    let a = c.CreateScalarKeyFrameAnimation()?;
    a.InsertKeyFrameWithEasingFunction(1.0, to, &ease(c)?)?;
    a.SetDuration(span(ms))?;
    a.SetDelayTime(span(delay))?;
    v.StartAnimation(&HSTRING::from(prop), &a)
}

/// The title pill: white text on dark glass, at most `max_w` wide.
fn title_surface(comp: &Comp, gfx: &Gfx, text: &str, max_w: f32, s: f32) -> Option<(CompositionDrawingSurface, f32, f32)> {
    unsafe {
        let format = super::panel::text_format(gfx, 12.0 * s, DWRITE_FONT_WEIGHT_SEMI_BOLD)?;
        let _ = format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
        let sign = gfx.dwrite.CreateEllipsisTrimmingSign(&format).ok();
        let trimming = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 };
        let _ = format.SetTrimming(&trimming, sign.as_ref());
        let wide: Vec<u16> = text.encode_utf16().collect();
        let pad = 10.0 * s;
        let layout = gfx.dwrite.CreateTextLayout(&wide, &format, (max_w - 2.0 * pad).max(10.0), 40.0 * s).ok()?;
        let mut m = DWRITE_TEXT_METRICS::default();
        layout.GetMetrics(&mut m).ok()?;
        let (w, h) = ((m.width + 2.0 * pad).min(max_w).ceil(), (22.0 * s).round());
        let surface = comp.surface(w, h).ok()?;
        comp::draw(&surface, |dc| {
            if let Ok(bg) = dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 0.08, g: 0.08, b: 0.1, a: 0.72 }, None) {
                let rect = D2D_RECT_F { left: 0.0, top: 0.0, right: w, bottom: h };
                dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect, radiusX: h / 2.0, radiusY: h / 2.0 }, &bg);
            }
            if let Ok(ink) = dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 0.96 }, None) {
                // The format centres both ways: give the layout the pill's own box.
                let _ = layout.SetMaxWidth(w - 2.0 * pad);
                let _ = layout.SetMaxHeight(h);
                dc.DrawTextLayout(D2D_POINT_2F { x: pad, y: 0.0 }, &layout, &ink, D2D1_DRAW_TEXT_OPTIONS_NONE);
            }
        })
        .ok()?;
        Some((surface, w, h))
    }
}

/// A rounded-rectangle surface: filled black (a shadow mask) or a thin light edge.
fn rounded(comp: &Comp, w: f32, h: f32, r: f32, edge: Option<f32>) -> Option<CompositionDrawingSurface> {
    let surface = comp.surface(w, h).ok()?;
    comp::draw(&surface, |dc| unsafe {
        match edge {
            None => {
                if let Ok(b) = dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 1.0 }, None) {
                    let rect = D2D_RECT_F { left: 0.0, top: 0.0, right: w, bottom: h };
                    dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect, radiusX: r, radiusY: r }, &b);
                }
            }
            Some(t) => {
                if let Ok(b) = dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 0.28 }, None) {
                    let rect = D2D_RECT_F { left: t / 2.0, top: t / 2.0, right: w - t / 2.0, bottom: h - t / 2.0 };
                    dc.DrawRoundedRectangle(&D2D1_ROUNDED_RECT { rect, radiusX: r, radiusY: r }, &b, t, None);
                }
            }
        }
    })
    .ok()?;
    Some(surface)
}

impl Fan {
    /// Fan `shots` (most recent first) out above `icon` (screen pixels) on `monitor`.
    #[allow(clippy::too_many_arguments)]
    pub fn open(comp: &Comp, gfx: &Gfx, hinstance: HINSTANCE, panel: usize, lead: HWND, icon: RECT, monitor: RECT, s: f32, shots: Vec<Shot>, app_icon: Option<CompositionDrawingSurface>) -> Option<Self> {
        register(hinstance);
        let shots: Vec<Shot> = shots.into_iter().take(MAX_CARDS).collect();
        let n = shots.len();
        if n == 0 {
            return None;
        }
        let sizes: Vec<(f32, f32)> = shots
            .iter()
            .map(|sh| match &sh.picture {
                Some((_, pw, ph)) => card_size(*pw, *ph, s),
                None => card_size(16.0, 10.0, s),
            })
            .collect();
        let avg_w = sizes.iter().map(|z| z.0).sum::<f32>() / n as f32;
        let max_h = sizes.iter().map(|z| z.1).fold(0.0, f32::max);
        // The arc: cards turn about a point far below the icon. Wider spread for more cards,
        // but never past 16° at the ends (beyond that the outer cards sink onto the dock).
        let step = if n > 1 { (32.0 / (n - 1) as f32).min(11.0) } else { 0.0 };
        let spacing = 0.58 * avg_w;
        let radius = if n > 1 { (spacing / step.to_radians() - max_h / 2.0).max(520.0 * s) } else { 520.0 * s };
        let end = step * (n as f32 - 1.0) / 2.0;
        let sink = radius * (1.0 - end.to_radians().cos());
        let gap = (18.0 * s).round();
        let icx = (icon.left + icon.right) as f32 / 2.0;
        let base = icon.top as f32 - gap - sink;
        let mut pivot = (icx, base + radius);
        let angles: Vec<f32> = (0..n).map(|k| (k as f32 - (n as f32 - 1.0) / 2.0) * step).collect();
        let corners_at = |pivot: (f32, f32), k: usize| -> [(f32, f32); 4] {
            let (w, h) = sizes[k];
            let (l, t) = (pivot.0 - w / 2.0, pivot.1 - radius - h);
            [(l, t), (l + w, t), (l + w, t + h), (l, t + h)].map(|p| rotate(p, pivot, angles[k]))
        };
        // Keep the whole fan on the screen: slide it sideways at an edge.
        let margin = 60.0 * s;
        let all = |pivot: (f32, f32)| (0..n).flat_map(|k| corners_at(pivot, k)).collect::<Vec<_>>();
        let pts = all(pivot);
        let (minx, maxx) = pts.iter().fold((f32::MAX, f32::MIN), |(a, b), p| (a.min(p.0), b.max(p.0)));
        if minx - margin < monitor.left as f32 {
            pivot.0 += monitor.left as f32 - (minx - margin);
        } else if maxx + margin > monitor.right as f32 {
            pivot.0 -= maxx + margin - monitor.right as f32;
        }
        let pts = all(pivot);
        let (mut l, mut t, mut r) = (f32::MAX, f32::MAX, f32::MIN);
        for p in &pts {
            l = l.min(p.0);
            t = t.min(p.1);
            r = r.max(p.0);
        }
        let area = RECT {
            left: ((l - margin).min(icon.left as f32)).floor() as i32,
            top: (t - margin).floor().max(monitor.top as f32) as i32,
            right: ((r + margin).max(icon.right as f32)).ceil() as i32,
            bottom: icon.top + (4.0 * s) as i32,
        };
        let origin = POINT { x: area.left, y: area.top };
        let local = |p: (f32, f32)| (p.0 - origin.x as f32, p.1 - origin.y as f32);
        unsafe {
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP,
                CLASS,
                w!("MyDock Window Fan"),
                WS_POPUP,
                area.left,
                area.top,
                area.right - area.left,
                area.bottom - area.top,
                HWND::default(),
                HMENU::default(),
                hinstance,
                None,
            )
            .ok()?;
            let c = &comp.compositor;
            let built = (|| -> Result<(DesktopWindowTarget, ContainerVisual, Vec<Card>)> {
                let target = c.cast::<ICompositorDesktopInterop>()?.CreateDesktopWindowTarget(hwnd, true)?;
                let root = c.CreateContainerVisual()?;
                target.SetRoot(&root)?;
                let mut cards = Vec::with_capacity(n);
                let fly = (gap + sink + max_h * 0.6).round();
                let radius_px = (10.0 * s).round();
                for (k, shot) in shots.iter().enumerate() {
                    let (w, h) = sizes[k];
                    let outer = c.CreateContainerVisual()?;
                    outer.SetSize(v2(w, h))?;
                    let (px, py) = local(pivot);
                    outer.SetOffset(v3(px - w / 2.0, py - radius - h, 0.0))?;
                    outer.SetCenterPoint(v3(w / 2.0, h + radius, 0.0))?;
                    let inner = c.CreateContainerVisual()?;
                    inner.SetSize(v2(w, h))?;
                    inner.SetCenterPoint(v3(w / 2.0, h, 0.0))?;
                    let kids = inner.Children()?;
                    // Shadow, in the card's shape.
                    if let Some(mask) = rounded(comp, w, h, radius_px, None) {
                        let shadow_sprite = c.CreateSpriteVisual()?;
                        shadow_sprite.SetSize(v2(w, h))?;
                        let shadow = c.CreateDropShadow()?;
                        shadow.SetBlurRadius(24.0 * s)?;
                        shadow.SetOpacity(0.45)?;
                        shadow.SetOffset(v3(0.0, 8.0 * s, 0.0))?;
                        shadow.SetColor(color(255, 0, 0, 0))?;
                        shadow.SetMask(&c.CreateSurfaceBrushWithSurface(&mask)?)?;
                        shadow_sprite.SetShadow(&shadow)?;
                        kids.InsertAtTop(&shadow_sprite)?;
                    }
                    // The window, or its app's icon on dark glass.
                    let pic = match &shot.picture {
                        Some((surface, _, _)) => {
                            let brush = c.CreateSurfaceBrushWithSurface(surface)?;
                            brush.SetStretch(CompositionStretch::UniformToFill)?;
                            let sprite = c.CreateSpriteVisual()?;
                            sprite.SetBrush(&brush)?;
                            sprite
                        }
                        None => {
                            let sprite = comp.sprite_with_color(color(200, 36, 38, 44))?;
                            if let Some(icon_surface) = &app_icon {
                                let glyph = comp.sprite_with_surface(icon_surface)?;
                                let size = (h * 0.42).round();
                                glyph.SetSize(v2(size, size))?;
                                glyph.SetOffset(v3(((w - size) / 2.0).round(), ((h - size) / 2.0 - 6.0 * s).round(), 0.0))?;
                                sprite.Children()?.InsertAtTop(&glyph)?;
                            }
                            sprite
                        }
                    };
                    pic.SetSize(v2(w, h))?;
                    comp.round_clip(&pic.cast()?, radius_px)?;
                    kids.InsertAtTop(&pic)?;
                    if let Some(edge) = rounded(comp, w, h, radius_px, Some((1.0 * s).max(1.0))) {
                        let rim = comp.sprite_with_surface(&edge)?;
                        rim.SetSize(v2(w, h))?;
                        kids.InsertAtTop(&rim)?;
                    }
                    let title = c.CreateSpriteVisual()?;
                    if let Some((surface, tw, th)) = title_surface(comp, gfx, &shot.title, w - 16.0 * s, s) {
                        title.SetBrush(&c.CreateSurfaceBrushWithSurface(&surface)?)?;
                        title.SetSize(v2(tw, th))?;
                        title.SetOffset(v3(((w - tw) / 2.0).round(), (h - th - 8.0 * s).round(), 0.0))?;
                    }
                    title.SetOpacity(0.0)?;
                    kids.InsertAtTop(&title)?;
                    outer.Children()?.InsertAtTop(&inner)?;
                    // The fly-out: from the icon, small and clear, turning out onto the arc.
                    outer.SetRotationAngleInDegrees(0.0)?;
                    inner.SetOffset(v3(0.0, fly, 0.0))?;
                    inner.SetScale(v3(0.3, 0.3, 1.0))?;
                    inner.SetOpacity(0.0)?;
                    let delay = k as u64 * STAGGER_MS;
                    go_f(c, &outer.cast()?, "RotationAngleInDegrees", angles[k], OPEN_MS, delay)?;
                    let iv: Visual = inner.cast()?;
                    go_v3(c, &iv, "Offset", v3(0.0, 0.0, 0.0), OPEN_MS, delay)?;
                    go_v3(c, &iv, "Scale", v3(1.0, 1.0, 1.0), OPEN_MS, delay)?;
                    go_f(c, &inner.cast()?, "Opacity", 1.0, OPEN_MS * 2 / 3, delay)?;
                    let corners = corners_at(pivot, k).map(local);
                    cards.push(Card { window: shot.window, outer, inner, title, w, h, angle: angles[k], corners });
                }
                // The most recent window lies on top.
                let children = root.Children()?;
                for card in cards.iter().rev() {
                    children.InsertAtTop(&card.outer)?;
                }
                Ok((target, root, cards))
            })();
            let (target, root, cards) = match built {
                Ok(b) => b,
                Err(e) => {
                    crate::util::log!("window fan failed: {e}");
                    let _ = DestroyWindow(hwnd);
                    return None;
                }
            };
            let fan = Fan { hwnd, lead, panel, hover: None, closing: false, _target: target, root, cards, origin, icon, fly: (gap + sink + max_h * 0.6).round(), s };
            fan.set_region(true);
            let _ = SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW);
            Some(fan)
        }
    }

    /// Clicks only land on the cards (and the strip down to the icon); everywhere else they go
    /// to the windows behind.
    fn set_region(&self, live: bool) {
        unsafe {
            let rgn = CreateRectRgn(0, 0, 0, 0);
            if live {
                let s = self.s;
                for card in &self.cards {
                    // The region also clips what is drawn: leave room for the shadow and for
                    // the hovered card, lifted and slightly larger.
                    let c = card.corners;
                    let u = ((c[1].0 - c[0].0) / card.w, (c[1].1 - c[0].1) / card.w);
                    let v = ((c[3].0 - c[0].0) / card.h, (c[3].1 - c[0].1) / card.h);
                    let side = 0.035 * card.w + 22.0 * s;
                    let top = 18.0 * s + 0.07 * card.h + 22.0 * s;
                    let bottom = 30.0 * s;
                    let at = |p: (f32, f32), a: f32, b: f32| POINT { x: (p.0 + u.0 * a + v.0 * b).round() as i32, y: (p.1 + u.1 * a + v.1 * b).round() as i32 };
                    let pts = [at(c[0], -side, -top), at(c[1], side, -top), at(c[2], side, bottom), at(c[3], -side, bottom)];
                    let poly = CreatePolygonRgn(&pts, WINDING);
                    CombineRgn(rgn, rgn, poly, RGN_OR);
                    let _ = DeleteObject(poly);
                }
                // The bridge from the cards down to the icon.
                let bottom = self.cards.iter().flat_map(|c| c.corners).map(|p| p.1).fold(f32::MIN, f32::max);
                let (l, r) = (self.icon.left - self.origin.x, self.icon.right - self.origin.x);
                let top = self.cards.iter().map(|c| c.corners[3].1.min(c.corners[2].1)).fold(f32::MAX, f32::min).min(bottom);
                let bridge = CreateRectRgn(l, top as i32, r, self.icon.top - self.origin.y + (4.0 * self.s) as i32);
                CombineRgn(rgn, rgn, bridge, RGN_OR);
                let _ = DeleteObject(bridge);
            }
            // The window owns the region from here on.
            SetWindowRgn(self.hwnd, rgn, true);
        }
    }

    /// The card under a screen point (the one drawn on top wins).
    pub fn card_at(&self, pt: POINT) -> Option<usize> {
        let p = ((pt.x - self.origin.x) as f32, (pt.y - self.origin.y) as f32);
        let inside = |k: usize| {
            let c = &self.cards[k];
            // Into the card's own (unrotated) frame: turn back about its top-left corner.
            let q = rotate(p, c.corners[0], -c.angle);
            let (dx, dy) = (q.0 - c.corners[0].0, q.1 - c.corners[0].1);
            let lift = if self.hover == Some(k) { 24.0 * self.s } else { 0.0 };
            dx >= 0.0 && dx <= c.w && dy >= -lift && dy <= c.h
        };
        // On top: the hovered card, then the most recent ones.
        if let Some(k) = self.hover.filter(|&k| inside(k)) {
            return Some(k);
        }
        (0..self.cards.len()).find(|&k| inside(k))
    }

    /// Whether a screen point is on the fan or on its icon (the pointer may rest there).
    pub fn holds(&self, pt: POINT) -> bool {
        let on_icon = pt.x >= self.icon.left && pt.x < self.icon.right && pt.y >= self.icon.top - (24.0 * self.s) as i32 && pt.y < self.icon.bottom;
        if on_icon || self.card_at(pt).is_some() {
            return true;
        }
        // Anywhere over the fan's area: the pointer crosses empty room on its way from the
        // icon to an outer card.
        let mut r = RECT::default();
        unsafe {
            let _ = GetWindowRect(self.hwnd, &mut r);
        }
        pt.x >= r.left && pt.x < r.right && pt.y >= r.top && pt.y < r.bottom
    }

    pub fn window(&self, k: usize) -> Option<HWND> {
        self.cards.get(k).map(|c| c.window)
    }

    /// Lift the card under the pointer (and settle the one before).
    pub fn set_hover(&mut self, comp: &Comp, hover: Option<usize>) {
        if hover == self.hover || self.closing {
            return;
        }
        let c = &comp.compositor;
        let s = self.s;
        let _ = (|| -> Result<()> {
            if let Some(old) = self.hover.and_then(|k| self.cards.get(k)) {
                let iv: Visual = old.inner.cast()?;
                go_v3(c, &iv, "Offset", v3(0.0, 0.0, 0.0), HOVER_MS, 0)?;
                go_v3(c, &iv, "Scale", v3(1.0, 1.0, 1.0), HOVER_MS, 0)?;
                go_f(c, &old.title.cast()?, "Opacity", 0.0, HOVER_MS, 0)?;
            }
            if let Some(card) = hover.and_then(|k| self.cards.get(k)) {
                // In front of its neighbours while it is lifted.
                let children = self.root.Children()?;
                children.Remove(&card.outer)?;
                children.InsertAtTop(&card.outer)?;
                let iv: Visual = card.inner.cast()?;
                go_v3(c, &iv, "Offset", v3(0.0, -18.0 * s, 0.0), HOVER_MS, 0)?;
                go_v3(c, &iv, "Scale", v3(1.06, 1.06, 1.0), HOVER_MS, 0)?;
                go_f(c, &card.title.cast()?, "Opacity", 1.0, HOVER_MS, 0)?;
            }
            Ok(())
        })();
        self.hover = hover;
    }

    /// Fold the cards back into the icon; drop the fan after `CLOSE_MS`. Clicks pass through
    /// it from now on.
    pub fn close(&mut self, comp: &Comp) {
        if self.closing {
            return;
        }
        self.closing = true;
        self.set_region(false);
        let c = &comp.compositor;
        let fly = self.fly;
        for card in &self.cards {
            let _ = (|| -> Result<()> {
                go_f(c, &card.outer.cast()?, "RotationAngleInDegrees", 0.0, CLOSE_MS, 0)?;
                let iv: Visual = card.inner.cast()?;
                go_v3(c, &iv, "Offset", v3(0.0, fly, 0.0), CLOSE_MS, 0)?;
                go_v3(c, &iv, "Scale", v3(0.3, 0.3, 1.0), CLOSE_MS, 0)?;
                go_f(c, &card.inner.cast()?, "Opacity", 0.0, CLOSE_MS, 0)
            })();
        }
    }
}
