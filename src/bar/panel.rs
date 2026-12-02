//! One bar on one monitor, built from composition visuals:
//!
//! ```text
//! root
//!  ├─ glass      shared material (blurred desktop + tint + grain + highlight)
//!  ├─ items…     icon sprites (Offset/Scale animate implicitly → magnification)
//!  ├─ dots…      active-window indicators
//!  ├─ tray       notification-area icons (drawn surface)
//!  └─ clock
//! ```
//!
//! The window is taller than the bar when magnification is on, so enlarged icons have room
//! above it. A window region limits it to the bar strip whenever the mouse is elsewhere, so
//! the transparent area never blocks clicks on windows behind.

use std::f32::consts::PI;

use windows::core::{w, Interface, Result};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::{D2D1_COLOR_F, D2D_RECT_F};
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Gdi::{CreateRectRgn, SetWindowRgn};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::WinRT::Composition::ICompositorDesktopInterop;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::UI::Composition::Desktop::DesktopWindowTarget;
use windows::UI::Composition::*;

use super::{Hit, Settings, WM_APPBAR};
use crate::comp::{self, color, v2, v3, Comp, Glass};
use crate::gfx::Gfx;

// Layout, in DIPs (scaled by monitor DPI).
pub const BAR_HEIGHT: f32 = 52.0;
pub const ICON: f32 = 36.0;
pub const SPACING: f32 = 8.0;
pub const CLOCK_WIDTH: f32 = 96.0;
/// One tray icon cell.
pub const TRAY_CELL: f32 = 30.0;
/// Icon motion: fast ease-out, restarted on every new target (smooth exponential follow).
const ANIM_MS: u64 = 160;
/// How high a bouncing icon hops.
const BOUNCE: f32 = 16.0;
/// Room for a divider in the dock (DIPs).
const GAP: f32 = 14.0;

/// An icon being dragged along the dock (reorder) or off it (remove).
#[derive(Clone, Copy, Debug)]
pub struct Drag {
    /// Index of the dragged item.
    pub from: usize,
    pub start: (f32, f32),
    /// Current mouse position (window coordinates).
    pub x: f32,
    pub y: f32,
    /// Moved far enough to be a drag (else it is a click).
    pub active: bool,
    /// Item positions it may land on (its own section), inclusive.
    pub lo: usize,
    pub hi: usize,
    /// Dragging it off the dock removes it (kept apps).
    pub removable: bool,
}

pub struct Item {
    pub hit: Hit,
    visual: SpriteVisual,
    dot: SpriteVisual,
    /// Implicit animations are attached after the first placement (so it doesn't fly in).
    placed: bool,
    /// Current magnification (a bounce hops the same height at any size).
    scale: f32,
    /// Red unread badge: the count it shows and its sprite.
    badge: Option<(u32, SpriteVisual)>,
    /// The running dot is dark (it sits on light glass).
    dark_dot: bool,
}

pub struct Panel {
    pub hwnd: HWND,
    pub s: f32,
    pub bar_h: f32,
    pub extra: f32,
    pub w: f32,
    _target: DesktopWindowTarget,
    root: ContainerVisual,
    /// Floating capsule behind the start button + app icons (the "dock").
    dock_glass: Glass,
    /// Floating capsule behind the tray + clock.
    tray_glass: Glass,
    /// Gradient style: full-width blur (masked to fade upwards) and shade.
    band_blur: ContainerVisual,
    band_tint: SpriteVisual,
    band_stops: Vec<(CompositionColorGradientStop, f32)>,
    _clock: SpriteVisual,
    clock_surface: CompositionDrawingSurface,
    tray: SpriteVisual,
    tray_surface: Option<CompositionDrawingSurface>,
    /// Rounded highlight under the hovered tray item / clock (glides between items).
    hover: SpriteVisual,
    hover_brush: CompositionColorBrush,
    pub items: Vec<Item>,
    /// Tray icon hit boxes (window coordinates), set by the owner when the tray is redrawn.
    pub tray_slots: Vec<(D2D_RECT_F, Hit)>,
    /// Hit-test rectangles (window coordinates) from the latest layout.
    pub slots: Vec<(D2D_RECT_F, Hit)>,
    pub mouse_x: Option<f32>,
    /// Dock item under the mouse (hover feedback without magnification) and whether the
    /// mouse button is down on it.
    pub hover_icon: Option<usize>,
    pub pressed_icon: bool,
    /// Window top-left in screen coordinates.
    origin: POINT,
    pub expanded: bool,
    pub tracking_mouse: bool,
    pub drag: Option<Drag>,
    /// Autohide: the dock slides below the screen edge when the mouse leaves it.
    pub autohide: bool,
    /// Hidden below the edge; only a thin strip on the bottom edge takes the mouse.
    pub tucked: bool,
    /// Icons shrink by this much when the dock would run into the screen edge or the tray.
    fit: f32,
    /// Item indices with a divider before them (recent apps, then Downloads / Trash).
    breaks: Vec<usize>,
    dividers: Vec<SpriteVisual>,
    /// The menu bar holds the tray and clock: only the dock capsule is left down here.
    pub floating: bool,
    look: crate::comp::Look,
    /// Dock icons (keyed by window) whose windows are all minimized: no running dot.
    pub minimized: std::collections::HashSet<isize>,
    /// Christmas: running dots are fairy lights, and snow lies on the capsule.
    lights: bool,
    pub snowcap: Option<super::snowcap::SnowCap>,
}

/// Fairy light colours: red, green, gold.
const LIGHTS: [(u8, u8, u8); 3] = [(255, 70, 70), (60, 220, 110), (255, 200, 60)];

fn appbar_data(hwnd: HWND) -> APPBARDATA {
    APPBARDATA { cbSize: std::mem::size_of::<APPBARDATA>() as u32, hWnd: hwnd, ..Default::default() }
}

impl Panel {
    pub fn new(comp: &Comp, gfx: &Gfx, hinstance: HINSTANCE, class: windows::core::PCWSTR, mon: RECT, scale: f32, settings: &Settings) -> Result<Self> {
        let s = scale;
        let bar_h = (BAR_HEIGHT * s).round();
        // Headroom for magnified icons, kept even while magnification is off (it is outside the
        // window region then): toggling magnification needs no new window, so no flash.
        let max_scale = settings.magnify_scale.max(1.0);
        // Plus room for a launch / attention bounce above a magnified icon.
        let extra = if max_scale > 1.0 { (ICON * s * (max_scale - 1.0) + 6.0 * s + BOUNCE * s).ceil() } else { (BOUNCE * s).ceil() };
        let w = (mon.right - mon.left) as f32;
        let total_h = (bar_h + extra) as i32;

        unsafe {
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP,
                class,
                w!("MyDock Bar"),
                WS_POPUP,
                mon.left,
                mon.bottom - total_h,
                w as i32,
                total_h,
                HWND::default(),
                HMENU::default(),
                hinstance,
                None,
            )?;

            // Reserve only the bar strip so maximized windows stop above it.
            let mut abd = appbar_data(hwnd);
            abd.uCallbackMessage = WM_APPBAR;
            SHAppBarMessage(ABM_NEW, &mut abd);
            abd.uEdge = ABE_BOTTOM;
            // No ABM_QUERYPOS: it would move us above space Explorer's (hidden) taskbar still
            // claims — e.g. a secondary taskbar right after Explorer restarts — leaving the bar
            // floating mid-screen. Our bar replaces that taskbar, so it always sits on the
            // monitor's bottom edge.
            // Autohide reserves nothing: maximized windows use the whole screen.
            let reserve = if settings.autohide { 0 } else { bar_h as i32 };
            abd.rc = RECT { left: mon.left, top: mon.bottom - reserve, right: mon.right, bottom: mon.bottom };
            SHAppBarMessage(ABM_SETPOS, &mut abd);
            let bottom = mon.bottom;

            SetWindowPos(hwnd, HWND_TOPMOST, mon.left, bottom - total_h, w as i32, total_h, SWP_NOACTIVATE | SWP_SHOWWINDOW)?;
            comp::enable_host_backdrop(hwnd);

            let c = &comp.compositor;
            let interop: ICompositorDesktopInterop = c.cast()?;
            let target = interop.CreateDesktopWindowTarget(hwnd, true)?;
            let root = c.CreateContainerVisual()?;
            target.SetRoot(&root)?;
            let children = root.Children()?;

            let (cap_top, cap_h) = capsule_band(extra, bar_h, s);
            // Dock: iOS-style rounded rect; tray: full capsule.
            let dock_glass = Glass::new(comp, settings.look(), cap_h * 2.0, cap_h, cap_h * 0.36, s, true)?;
            dock_glass.root.SetOffset(v3((w - cap_h * 2.0) / 2.0, cap_top, 0.0))?;
            children.InsertAtTop(&dock_glass.root)?;
            let tray_glass = Glass::new(comp, settings.look(), cap_h * 2.0, cap_h, cap_h / 2.0, s, true)?;
            tray_glass.root.SetOffset(v3(w - cap_h * 2.0, cap_top, 0.0))?;
            children.InsertAtTop(&tray_glass.root)?;

            // Gradient style band (behind everything): clear upper half, the lower half fades in
            // from the bottom edge — blurred desktop masked by an alpha ramp, plus a dark ramp.
            let ramp = |stops: &[(f32, f32)], rgb: (u8, u8, u8)| -> Result<(CompositionLinearGradientBrush, Vec<(CompositionColorGradientStop, f32)>)> {
                let b = c.CreateLinearGradientBrush()?;
                let mut out = Vec::new();
                for (offset, alpha) in stops {
                    let stop = c.CreateColorGradientStopWithOffsetAndColor(*offset, color((alpha * 255.0) as u8, rgb.0, rgb.1, rgb.2))?;
                    b.ColorStops()?.Append(&stop)?;
                    out.push((stop, *alpha));
                }
                b.SetStartPoint(v2(0.0, 0.0))?;
                b.SetEndPoint(v2(0.0, 1.0))?;
                Ok((b, out))
            };
            // A mask brush can't take the host backdrop as its source, so the fading blur is
            // built from thin strips of it with rising opacity (2-3 px each: no visible steps).
            let band_blur = c.CreateContainerVisual()?;
            band_blur.SetSize(v2(w, bar_h))?;
            band_blur.SetOffset(v3(0.0, extra, 0.0))?;
            const STRIPS: usize = 14;
            let (from, to) = ((bar_h * 0.45).round(), bar_h);
            let strip_h = ((to - from) / STRIPS as f32).ceil();
            let backdrop = c.CreateHostBackdropBrush()?;
            for k in 0..STRIPS {
                let strip = c.CreateSpriteVisual()?;
                strip.SetBrush(&backdrop)?;
                let y = from + k as f32 * strip_h;
                strip.SetOffset(v3(0.0, y, 0.0))?;
                strip.SetSize(v2(w, strip_h.min(to - y).max(0.0)))?;
                strip.SetOpacity(((k + 1) as f32 / STRIPS as f32).powf(1.2))?;
                band_blur.Children()?.InsertAtTop(&strip)?;
            }
            let (shade, band_stops) = ramp(&[(0.0, 0.0), (0.45, 0.0), (0.75, 0.45), (1.0, 1.0)], (0, 0, 0))?;
            let band_tint = c.CreateSpriteVisual()?;
            band_tint.SetBrush(&shade)?;
            band_tint.SetSize(v2(w, bar_h))?;
            band_tint.SetOffset(v3(0.0, extra, 0.0))?;
            children.InsertAtBottom(&band_tint)?;
            children.InsertAtBottom(&band_blur)?;

            // Hover highlight: below the tray content, above the glass.
            let hover_brush = c.CreateColorBrushWithColor(color(46, 255, 255, 255))?;
            let hover = c.CreateSpriteVisual()?;
            hover.SetBrush(&hover_brush)?;
            hover.SetOpacity(0.0)?;
            comp.round_clip(&hover.cast()?, 7.0 * s)?;
            let glide = c.CreateImplicitAnimationCollection()?;
            let ease = c.CreateCubicBezierEasingFunction(v2(0.2, 0.8), v2(0.25, 1.0))?;
            let dur = windows::Foundation::TimeSpan::from(std::time::Duration::from_millis(140));
            let offset = c.CreateVector3KeyFrameAnimation()?;
            offset.InsertExpressionKeyFrameWithEasingFunction(1.0, windows::core::h!("this.FinalValue"), &ease)?;
            offset.SetDuration(dur)?;
            offset.SetTarget(windows::core::h!("Offset"))?;
            glide.Insert(windows::core::h!("Offset"), &offset)?;
            let size = c.CreateVector2KeyFrameAnimation()?;
            size.InsertExpressionKeyFrameWithEasingFunction(1.0, windows::core::h!("this.FinalValue"), &ease)?;
            size.SetDuration(dur)?;
            size.SetTarget(windows::core::h!("Size"))?;
            glide.Insert(windows::core::h!("Size"), &size)?;
            let fade = c.CreateScalarKeyFrameAnimation()?;
            fade.InsertExpressionKeyFrameWithEasingFunction(1.0, windows::core::h!("this.FinalValue"), &ease)?;
            fade.SetDuration(windows::Foundation::TimeSpan::from(std::time::Duration::from_millis(120)))?;
            fade.SetTarget(windows::core::h!("Opacity"))?;
            glide.Insert(windows::core::h!("Opacity"), &fade)?;
            hover.SetImplicitAnimations(&glide)?;
            children.InsertAtTop(&hover)?;

            let clock_w = (CLOCK_WIDTH * s).round();
            let clock_surface = comp.surface(clock_w, bar_h)?;
            let clock = comp.sprite_with_surface(&clock_surface)?;
            clock.SetSize(v2(clock_w, bar_h))?;
            clock.SetOffset(v3(w - clock_w - 8.0 * s, extra, 0.0))?;
            children.InsertAtTop(&clock)?;

            let tray = c.CreateSpriteVisual()?;
            children.InsertAtTop(&tray)?;

            let mut panel = Self {
                hwnd,
                s,
                bar_h,
                extra,
                w,
                _target: target,
                root,
                dock_glass,
                tray_glass,
                band_blur,
                band_tint,
                band_stops,
                _clock: clock,
                clock_surface,
                tray,
                tray_surface: None,
                hover,
                hover_brush,
                items: Vec::new(),
                hover_icon: None,
                pressed_icon: false,
                tray_slots: Vec::new(),
                slots: Vec::new(),
                mouse_x: None,
                origin: POINT { x: mon.left, y: bottom - total_h },
                expanded: false,
                tracking_mouse: false,
                drag: None,
                autohide: settings.autohide,
                tucked: settings.autohide,
                fit: 1.0,
                breaks: Vec::new(),
                dividers: Vec::new(),
                floating: false,
                look: settings.look(),
                minimized: Default::default(),
                lights: false,
                snowcap: None,
            };
            if panel.tucked {
                let y = panel.hidden_offset();
                panel.root.SetOffset(v3(0.0, y, 0.0))?;
            }
            panel.draw_clock(gfx)?;
            panel.set_expanded(false);
            panel.apply_look(settings.look())?;
            Ok(panel)
        }
    }

    pub fn destroy(&mut self) {
        unsafe {
            let mut abd = appbar_data(self.hwnd);
            SHAppBarMessage(ABM_REMOVE, &mut abd);
            let _ = DestroyWindow(self.hwnd);
        }
    }

    pub fn apply_look(&mut self, look: crate::comp::Look) -> Result<()> {
        self.look = look;
        self.dock_glass.set_look(look)?;
        self.tray_glass.set_look(look)?;
        // Gradient style: no capsules, the bottom band instead (strength from transparency).
        // A floating dock (menu bar on) is always just its capsule.
        let gradient = look.style == crate::config::BarStyle::Gradient && !self.floating;
        self.dock_glass.root.SetIsVisible(!gradient)?;
        self.tray_glass.root.SetIsVisible(!gradient && !self.floating)?;
        self._clock.SetIsVisible(!self.floating)?;
        self.tray.SetIsVisible(!self.floating)?;
        self.band_blur.SetIsVisible(gradient)?;
        self.band_tint.SetIsVisible(gradient)?;
        let strength = 0.35 + 0.5 * (1.0 - look.transparency).clamp(0.0, 1.0);
        for (stop, alpha) in &self.band_stops {
            stop.SetColor(color((alpha * strength * 255.0) as u8, 0, 0, 0))?;
        }
        Ok(())
    }

    fn dot_color(&self) -> windows::UI::Color {
        color(235, 255, 255, 255)
    }

    /// Running dots read the glass right beside them: dark on light glass (a white window
    /// behind the dock), light on dark glass. One thin strip of the screen is read per call.
    pub fn update_dot_colors(&mut self, comp: &Comp) {
        if self.lights || self.tucked || !unsafe { IsWindowVisible(self.hwnd).as_bool() } {
            return;
        }
        let shown: Vec<(usize, f32, f32, f32, f32)> = self
            .items
            .iter()
            .enumerate()
            .filter(|(_, it)| it.dot.IsVisible().unwrap_or(false))
            .filter_map(|(k, it)| {
                let (o, z) = (it.dot.Offset().ok()?, it.dot.Size().ok()?);
                Some((k, o.X, o.Y, z.X, z.Y))
            })
            .collect();
        if shown.is_empty() {
            return;
        }
        let s = self.s;
        let half = (self.slot() * 0.42).max(8.0 * s);
        let left = shown.iter().map(|d| d.1 + d.3 / 2.0 - half).fold(f32::MAX, f32::min).max(0.0);
        let right = shown.iter().map(|d| d.1 + d.3 / 2.0 + half).fold(f32::MIN, f32::max).min(self.w);
        // The rows just above the dots: plain glass (the bottom rim and the icons stay out).
        let y = shown[0].2;
        let (top, bottom) = ((y - 3.0 * s).floor(), (y + shown[0].4 / 2.0).ceil());
        let r = RECT {
            left: self.origin.x + left as i32,
            top: self.origin.y + top as i32,
            right: self.origin.x + right as i32,
            bottom: self.origin.y + bottom as i32,
        };
        let Some(px) = comp::screen_pixels(r) else { return };
        let light = self.dot_color();
        let (w, h) = ((r.right - r.left) as usize, (r.bottom - r.top) as usize);
        for (k, x, _, dw, _) in shown {
            let c = x + dw / 2.0 - left;
            let gap = dw / 2.0 + 2.0 * s;
            let mut v = Vec::new();
            for row in 0..h {
                for col in 0..w {
                    let d = (col as f32 + 0.5 - c).abs();
                    if d > gap && d < half {
                        let p = &px[(row * w + col) * 4..][..4];
                        v.push((0.0722 * p[0] as f32 + 0.7152 * p[1] as f32 + 0.2126 * p[2] as f32) / 255.0);
                    }
                }
            }
            if v.is_empty() {
                continue;
            }
            v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let lum = v[v.len() / 2];
            let item = &mut self.items[k];
            // Hysteresis, so glass near the middle doesn't flip the dot back and forth.
            let dark = if item.dark_dot { lum > 0.52 } else { lum > 0.62 };
            if dark != item.dark_dot {
                item.dark_dot = dark;
                let to = if dark { color(225, 28, 28, 30) } else { light };
                if let Ok(brush) = item.dot.Brush().and_then(|b| b.cast::<CompositionColorBrush>()) {
                    let _ = comp::fade_brush(comp, &brush, to);
                }
            }
        }
    }

    pub fn text_color(&self, alpha: f32) -> D2D1_COLOR_F {
        D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: alpha }
    }

    /// Show the hover highlight over `slot` (window coordinates), or hide it. `pressed`
    /// dims it while the button is down.
    pub fn set_hover(&self, slot: Option<D2D_RECT_F>, pressed: bool) {
        let Some(r) = slot else {
            let _ = self.hover.SetOpacity(0.0);
            return;
        };
        let s = self.s;
        let (cap_top, cap_h) = capsule_band(self.extra, self.bar_h, s);
        let inset = 5.0 * s;
        let (x, y) = (r.left + 1.0 * s, cap_top + inset);
        let (w, h) = ((r.right - r.left) - 2.0 * s, cap_h - 2.0 * inset);
        let first = self.hover.Opacity().unwrap_or(0.0) < 0.01;
        if first {
            // Appear in place instead of gliding in from the last spot.
            let anims = self.hover.ImplicitAnimations().ok();
            let _ = self.hover.SetImplicitAnimations(None);
            let _ = self.hover.SetOffset(v3(x, y, 0.0));
            let _ = self.hover.SetSize(v2(w, h));
            if let Some(a) = anims {
                let _ = self.hover.SetImplicitAnimations(&a);
            }
        } else {
            let _ = self.hover.SetOffset(v3(x, y, 0.0));
            let _ = self.hover.SetSize(v2(w, h));
        }
        let _ = self.hover_brush.SetColor(if pressed { color(26, 255, 255, 255) } else { color(46, 255, 255, 255) });
        let _ = self.hover.SetOpacity(1.0);
    }

    /// Floating dock: the tray and clock live in the menu bar; only the dock capsule stays.
    pub fn set_floating(&mut self, on: bool) {
        if self.floating == on {
            return;
        }
        self.floating = on;
        if on {
            self.tray_slots.clear();
        }
        let _ = self.apply_look(self.look);
        let expanded = self.expanded;
        self.set_expanded(expanded);
    }

    /// Place the tray/clock capsule from window-x `left` to the right edge of the clock.
    pub fn set_tray_capsule(&mut self, comp: &Comp, left: f32) -> Result<()> {
        let (cap_top, cap_h) = capsule_band(self.extra, self.bar_h, self.s);
        let (cx, clock_w) = self.clock_rect();
        let left = left - 8.0 * self.s;
        let right = cx + clock_w + 2.0 * self.s;
        self.tray_glass.set_size(comp, right - left, cap_h)?;
        self.tray_glass.root.SetOffset(v3(left, cap_top, 0.0))
    }

    /// Grow the clickable region to the whole window (while magnifying) or shrink it to the bar.
    pub fn set_expanded(&mut self, expanded: bool) {
        self.expanded = expanded;
        unsafe {
            let bottom = (self.extra + self.bar_h) as i32;
            // Tucked away (autohide): just a strip on the screen edge for the mouse to touch.
            let top = if self.tucked { bottom - 2 } else if expanded || self.extra == 0.0 { 0 } else { self.extra as i32 };
            // A floating dock leaves the rest of the strip to the windows behind it.
            let (left, right) = if self.floating && !expanded && !self.tucked {
                let margin = 12.0 * self.s;
                let l = self.base_left() - margin;
                ((l.max(0.0)) as i32, (l + self.row_width() + 2.0 * margin).min(self.w) as i32)
            } else {
                (0, self.w as i32)
            };
            let rgn = CreateRectRgn(left, top, right, bottom);
            SetWindowRgn(self.hwnd, rgn, true);
        }
    }

    /// Autohide: slide the dock below the screen edge, or back up. Hiding keeps the window
    /// region until the slide is done (the caller shrinks it with `set_expanded` afterwards).
    pub fn tuck(&mut self, comp: &Comp, hide: bool) {
        if self.tucked == hide {
            return;
        }
        self.tucked = hide;
        // Only as far as the capsule (and its shadow) needs to clear the screen edge: the
        // headroom above it is empty, and sliding through it only delays what is seen.
        let y = if hide { self.hidden_offset() } else { 0.0 };
        let c = &comp.compositor;
        // Hiding speeds up then settles out of sight; showing starts fast and eases in softly.
        let (ease, ms) = if hide { (c.CreateCubicBezierEasingFunction(v2(0.4, 0.0), v2(0.2, 1.0)), 240) } else { (c.CreateCubicBezierEasingFunction(v2(0.16, 1.0), v2(0.3, 1.0)), 280) };
        if let (Ok(a), Ok(ease)) = (c.CreateScalarKeyFrameAnimation(), ease) {
            let _ = a.InsertKeyFrameWithEasingFunction(1.0, y, &ease);
            let _ = a.SetDuration(windows::Foundation::TimeSpan::from(std::time::Duration::from_millis(ms)));
            let _ = self.root.StartAnimation(windows::core::h!("Offset.Y"), &a);
        }
        if !hide {
            self.set_expanded(false);
        }
    }

    /// Christmas on or off: fairy-light dots, and (with `snow`) snow along the capsule.
    pub fn set_christmas(&mut self, comp: &Comp, lights: bool, snow: bool) {
        if lights != self.lights {
            self.lights = lights;
            let light = self.dot_color();
            for (k, item) in self.items.iter_mut().enumerate() {
                if lights {
                    light_up(comp, &item.dot, k, self.s);
                } else {
                    if let Ok(brush) = item.dot.Brush().and_then(|b| b.cast::<CompositionColorBrush>()) {
                        let _ = brush.SetColor(light);
                    }
                    let _ = item.dot.SetShadow(None::<&CompositionShadow>);
                    item.dark_dot = false;
                }
            }
        }
        let children = self.root.Children();
        if let Some(old) = self.snowcap.take() {
            if let Ok(ch) = &children {
                let _ = ch.Remove(&old.sprite);
                let _ = ch.Remove(&old.bits);
            }
        }
        if !(lights && snow) {
            return;
        }
        let (cap_top, _) = capsule_band(self.extra, self.bar_h, self.s);
        let width = self.row_width() + 12.0 * self.s;
        let left = ((self.w - width) / 2.0).round();
        let built = (|| -> Result<super::snowcap::SnowCap> {
            let falling = comp.compositor.CreateContainerVisual()?;
            let (_, cap_h) = capsule_band(self.extra, self.bar_h, self.s);
            let cap = super::snowcap::SnowCap::new(comp, width, cap_h * 0.36, self.s, falling.clone())?;
            let ch = self.root.Children()?;
            // Just above the glass: the icons stand in front of the snow.
            ch.InsertAbove(&cap.sprite, &self.dock_glass.root)?;
            ch.InsertAtTop(&falling)?;
            Ok(cap)
        })();
        if let Ok(cap) = built {
            cap.place(left, cap_top);
            self.snowcap = Some(cap);
        }
    }

    /// The pointer is at `x` (window pixels; None = gone): plough the snow. True when the snow
    /// changed (keep calling `snow_step` from a timer until it returns false).
    pub fn plough(&mut self, comp: &Comp, x: Option<f32>) -> bool {
        let width = self.row_width() + 12.0 * self.s;
        let left = ((self.w - width) / 2.0).round();
        match &mut self.snowcap {
            Some(cap) => cap.plough(comp, x.map(|x| x - left).filter(|x| *x >= -8.0 * self.s && *x <= width + 8.0 * self.s)),
            None => false,
        }
    }

    pub fn snow_step(&mut self, comp: &Comp) -> bool {
        self.snowcap.as_mut().is_some_and(|c| c.step(comp))
    }

    /// How far down the dock slides to be out of sight (autohide).
    fn hidden_offset(&self) -> f32 {
        let (cap_top, _) = capsule_band(self.extra, self.bar_h, self.s);
        (self.extra + self.bar_h - cap_top + 28.0 * self.s).ceil()
    }

    /// Bounce item `idx` `times` times (launching / wants attention). Returns how long it
    /// lasts (ms); the window region is grown meanwhile so the hops aren't clipped.
    pub fn bounce(&mut self, comp: &Comp, idx: usize, times: i32) -> u32 {
        const HOP_MS: u32 = 640;
        let Some(item) = self.items.get(idx) else { return 0 };
        let s = self.s;
        let height = BOUNCE * s;
        let c = &comp.compositor;
        let (Ok(a), Ok(up), Ok(down)) = (
            c.CreateScalarKeyFrameAnimation(),
            c.CreateCubicBezierEasingFunction(v2(0.2, 0.6), v2(0.35, 1.0)),
            c.CreateCubicBezierEasingFunction(v2(0.6, 0.0), v2(0.8, 0.4)),
        ) else {
            return 0;
        };
        let _ = a.InsertKeyFrame(0.0, 0.0);
        // AnchorPoint lifts the icon by a fraction of its size; the layout never touches it,
        // so hops and the magnification's Offset / Scale animations run side by side.
        let lift = height / ((ICON * s).round() * item.scale.max(0.5));
        let _ = a.InsertKeyFrameWithEasingFunction(0.45, lift, &up);
        let _ = a.InsertKeyFrameWithEasingFunction(0.9, 0.0, &down);
        let _ = a.InsertKeyFrame(1.0, 0.0);
        let _ = a.SetDuration(windows::Foundation::TimeSpan::from(std::time::Duration::from_millis(HOP_MS as u64)));
        let _ = a.SetIterationBehavior(AnimationIterationBehavior::Count);
        let _ = a.SetIterationCount(times.max(1));
        let _ = item.visual.StartAnimation(windows::core::h!("AnchorPoint.Y"), &a);
        if !self.expanded && !self.tucked {
            self.set_expanded(true);
        }
        HOP_MS * times.max(1) as u32
    }

    /// Where a dragged icon would land (item index, within its section).
    pub fn drag_target(&self, d: &Drag) -> usize {
        let slot = self.slot();
        let base_left = self.base_left();
        let t = ((d.x - base_left) / slot).floor().max(0.0) as usize;
        t.clamp(d.lo, d.hi.max(d.lo))
    }

    /// The dragged icon is far enough above the dock to be removed when dropped.
    pub fn drag_removing(&self, d: &Drag) -> bool {
        d.removable && d.active && d.y < self.extra + self.bar_h / 2.0 - 1.6 * ICON * self.s
    }

    /// Make the item visuals match `hits`, reusing existing ones so animations stay smooth.
    pub fn set_items(&mut self, comp: &Comp, hits: &[Hit], surface_for: &mut dyn FnMut(Hit) -> Option<CompositionDrawingSurface>) -> Result<()> {
        let children = self.root.Children()?;
        let mut old = std::mem::take(&mut self.items);
        let icon = (ICON * self.s).round();
        let dot_color = self.dot_color();
        for hit in hits {
            if let Some(pos) = old.iter().position(|i| i.hit == *hit) {
                self.items.push(old.remove(pos));
                continue;
            }
            let visual = match surface_for(*hit) {
                Some(surface) => comp.sprite_with_surface(&surface)?,
                None => comp.sprite_with_color(color(60, 255, 255, 255))?,
            };
            visual.SetSize(v2(icon, icon))?;
            visual.SetCenterPoint(v3(icon / 2.0, icon, 0.0))?; // grow upward from the bottom
            let _ = comp.icon_shadow(&visual, self.s);
            let dot = comp.sprite_with_color(dot_color)?;
            if self.lights {
                light_up(comp, &dot, self.items.len(), self.s);
            }
            let d = (4.0 * self.s).round();
            dot.SetSize(v2(d, d))?;
            comp.round_clip(&dot.cast()?, d / 2.0)?;
            dot.SetIsVisible(false)?;
            children.InsertAtTop(&visual)?;
            children.InsertAtTop(&dot)?;
            self.items.push(Item { hit: *hit, visual, dot, placed: false, scale: 1.0, badge: None, dark_dot: false });
        }
        for gone in old {
            let _ = children.Remove(&gone.visual);
            let _ = children.Remove(&gone.dot);
            if let Some((_, b)) = gone.badge {
                let _ = children.Remove(&b);
            }
        }
        // Dividers: before the recent apps, and before the Downloads / Trash.
        let side = |h: &Hit| matches!(h, Hit::Apps | Hit::Recent(_) | Hit::Batteries | Hit::Downloads | Hit::Trash(_));
        self.breaks = (1..hits.len())
            .filter(|&k| (side(&hits[k]) && !side(&hits[k - 1])) || (matches!(hits[k], Hit::Batteries | Hit::Downloads | Hit::Trash(_)) && matches!(hits[k - 1], Hit::Recent(_) | Hit::Apps)))
            .collect();
        while self.dividers.len() < self.breaks.len() {
            let line = comp.sprite_with_color(color(90, 255, 255, 255))?;
            line.SetImplicitAnimations(&comp.implicit_ease(&["Offset"], ANIM_MS)?)?;
            children.InsertAtTop(&line)?;
            self.dividers.push(line);
        }
        for gone in self.dividers.drain(self.breaks.len()..) {
            let _ = children.Remove(&gone);
        }
        self.fit = self.fit_now();
        self.place_capsule(comp)
    }

    /// Drop every item (their icons are rendered again on the next `set_items`).
    pub fn clear_items(&mut self, _comp: &Comp) {
        if let Ok(children) = self.root.Children() {
            for it in self.items.drain(..) {
                let _ = children.Remove(&it.visual);
                let _ = children.Remove(&it.dot);
                if let Some((_, b)) = it.badge {
                    let _ = children.Remove(&b);
                }
            }
        }
    }

    /// Red unread badges on the items in `counts` (others lose theirs).
    pub fn set_badges(&mut self, comp: &Comp, gfx: &Gfx, counts: &[(Hit, u32)]) {
        let s = self.s;
        let Ok(children) = self.root.Children() else { return };
        for it in self.items.iter_mut() {
            let n = counts.iter().find(|(h, _)| *h == it.hit).map(|(_, n)| *n);
            if it.badge.as_ref().map(|(c, _)| *c) == n {
                continue;
            }
            if let Some((_, old)) = it.badge.take() {
                let _ = children.Remove(&old);
            }
            let Some(n) = n else { continue };
            let label = if n > 99 { "99+".to_string() } else { n.to_string() };
            let bh = (18.0 * s).round();
            let bw = (bh + (label.len().saturating_sub(1)) as f32 * 7.0 * s).round();
            let Ok(surface) = comp.surface(bw, bh) else { continue };
            let font = text_format(gfx, 11.0 * s, DWRITE_FONT_WEIGHT_BOLD);
            let _ = comp::draw(&surface, |dc| unsafe {
                dc.Clear(None);
                if let Ok(red) = dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 1.0, g: 0.23, b: 0.19, a: 1.0 }, None) {
                    let rr = D2D1_ROUNDED_RECT { rect: D2D_RECT_F { left: 0.0, top: 0.0, right: bw, bottom: bh }, radiusX: bh / 2.0, radiusY: bh / 2.0 };
                    dc.FillRoundedRectangle(&rr, &red);
                }
                if let (Some(f), Ok(white)) = (&font, dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 1.0 }, None)) {
                    let _ = f.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
                    let _ = f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
                    let t: Vec<u16> = label.encode_utf16().collect();
                    dc.DrawText(&t, f, &D2D_RECT_F { left: 0.0, top: -0.5 * s, right: bw, bottom: bh }, &white, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
                }
            });
            let Ok(sprite) = comp.sprite_with_surface(&surface) else { continue };
            let _ = sprite.SetSize(v2(bw, bh));
            let _ = children.InsertAtTop(&sprite);
            it.badge = Some((n, sprite));
            // Placed (and from then on animated along with the icon) by the next layout.
        }
    }

    /// Room between the left edge and the tray / clock, for a centered dock: icons shrink
    /// (down to half) once a full-size row would not fit.
    fn fit_now(&self) -> f32 {
        let s = self.s;
        let full = self.items.len() as f32 * ((ICON * s).round() + SPACING * s) + self.breaks.len() as f32 * GAP * s + 12.0 * s;
        let tray_w = self.tray.Size().map(|z| z.X).unwrap_or(0.0);
        let right = if self.floating { self.w - 16.0 * s } else { self.tray_right() - tray_w - 16.0 * s };
        let half = (self.w / 2.0 - 8.0 * s).min(right - self.w / 2.0);
        if full <= 0.0 || 2.0 * half >= full {
            1.0
        } else {
            (2.0 * half / full).clamp(0.5, 1.0)
        }
    }

    /// Width of one dock slot (icon plus spacing) at the current fit.
    fn slot(&self) -> f32 {
        ((ICON * self.s).round() + SPACING * self.s) * self.fit
    }

    /// Space taken by one divider.
    fn gap(&self) -> f32 {
        GAP * self.s * self.fit
    }

    /// Width of the resting row (icons and dividers).
    fn row_width(&self) -> f32 {
        self.items.len() as f32 * self.slot() + self.breaks.len() as f32 * self.gap()
    }

    fn base_left(&self) -> f32 {
        ((self.w - self.row_width()) / 2.0).round()
    }

    /// Left edge of item `i` in the resting row.
    fn rest_left(&self, i: usize) -> f32 {
        let before = self.breaks.iter().filter(|&&b| b <= i).count() as f32;
        self.base_left() + self.slot() * i as f32 + self.gap() * before
    }

    /// The dock capsule hugs the resting icons.
    fn place_capsule(&mut self, comp: &Comp) -> Result<()> {
        let (cap_top, cap_h) = capsule_band(self.extra, self.bar_h, self.s);
        let width = self.row_width() + 12.0 * self.s;
        self.dock_glass.set_size(comp, width, cap_h)?;
        let left = ((self.w - width) / 2.0).round();
        self.dock_glass.root.SetOffset(v3(left, cap_top, 0.0))?;
        if self.snowcap.as_ref().is_some_and(|c| (c.width() - width).abs() > 0.5) {
            // A new width: fresh snow.
            self.set_christmas(comp, self.lights, true);
        }
        if let Some(c) = &self.snowcap {
            c.place(left, cap_top);
        }
        if self.floating {
            // The window region hugs the capsule.
            let expanded = self.expanded;
            self.set_expanded(expanded);
        }
        Ok(())
    }

    /// Position (and magnify) every item. Open windows get a dot, the active one a short
    /// bar, minimized ones no indicator and a slightly faded icon.
    pub fn layout(&mut self, comp: &Comp, settings: &Settings, active: HWND) -> Result<()> {
        let s = self.s;
        // The tray may have grown or shrunk since: fit the row again.
        let fit = self.fit_now();
        if (fit - self.fit).abs() > 0.001 {
            self.fit = fit;
            self.place_capsule(comp)?;
        }
        let icon = (ICON * s).round();
        let slot = self.slot();
        let n = self.items.len();
        let gap = self.gap();
        let rest: Vec<f32> = (0..n).map(|i| self.rest_left(i)).collect();
        let max_scale = if settings.magnify { settings.magnify_scale.max(1.0) } else { 1.0 };
        let radius = slot * 3.0;

        // Scale from the distance between the cursor and each icon's *resting* center.
        let scales: Vec<f32> = (0..n)
            .map(|i| match self.mouse_x {
                Some(mx) if max_scale > 1.0 => {
                    let center = rest[i] + slot / 2.0;
                    let t = ((mx - center).abs() / radius).min(1.0);
                    1.0 + (max_scale - 1.0) * (1.0 + (PI * t).cos()) / 2.0
                }
                _ => 1.0,
            })
            .collect();
        let total: f32 = scales.iter().map(|sc| slot * sc).sum::<f32>() + gap * self.breaks.len() as f32;
        let gaps_before = |i: usize, breaks: &[usize]| breaks.iter().filter(|&&b| b <= i).count() as f32;
        // Anchor the row at the cursor (as macOS / Plank do): the point under the mouse in
        // the resting layout stays under the mouse, and neighbours are pushed outward. Plain
        // re-centering would slide the hovered icon away from the cursor and make the row
        // jitter sideways as the mouse moves.
        let mut x = match self.mouse_x {
            Some(mx) if max_scale > 1.0 && n > 0 => {
                // The resting item under the mouse, and how far into it.
                let whole = (0..n).rev().find(|&i| rest[i] <= mx).unwrap_or(0);
                let u = ((mx - rest[whole]) / slot).clamp(0.0, 1.0);
                let before: f32 = scales[..whole].iter().map(|sc| slot * sc).sum::<f32>() + gap * gaps_before(whole, &self.breaks);
                let within = u * slot * scales[whole];
                mx - (before + within)
            }
            _ => ((self.w - total) / 2.0).round(),
        };
        let (cap_top, cap_h) = capsule_band(self.extra, self.bar_h, s);
        let icon_bottom = cap_top + (cap_h + icon) / 2.0 - 1.0 * s;

        let mut slots = Vec::with_capacity(n + 1 + self.tray_slots.len());
        let (hover_icon, pressed) = (self.hover_icon, self.pressed_icon);
        let magnify = max_scale > 1.0;
        // Dragging: the others make room where the icon would land; it follows the mouse.
        let drag = self.drag.filter(|d| d.active);
        let target = drag.map(|d| self.drag_target(&d));
        let removing = drag.is_some_and(|d| self.drag_removing(&d));
        let extra = self.extra;
        let breaks = self.breaks.clone();
        let mut divider_x = Vec::with_capacity(breaks.len());
        for (idx, (item, sc)) in self.items.iter_mut().zip(&scales).enumerate() {
            if breaks.contains(&idx) {
                if drag.is_some() {
                    divider_x.push(rest[idx] - gap / 2.0);
                } else {
                    divider_x.push(x + gap / 2.0);
                    x += gap;
                }
            }
            if let (Some(d), Some(t)) = (drag, target) {
                let pos = if idx == d.from {
                    t
                } else {
                    let j = if idx > d.from { idx - 1 } else { idx };
                    if j >= t { j + 1 } else { j }
                };
                let rest = rest[pos.min(n - 1)] + slot / 2.0;
                let (cx, lift, scale) = if idx == d.from {
                    // Up to the window's top edge (beyond it the icon would be cut off).
                    let rise = ((icon_bottom - icon / 2.0) - d.y).clamp(0.0, extra.max(0.0) + 2.0 * s);
                    (d.x, rise, 1.12 * fit)
                } else {
                    (rest, 0.0, fit)
                };
                item.visual.SetOffset(v3(cx - icon / 2.0, icon_bottom - icon - lift, 0.0))?;
                item.visual.SetScale(v3(scale, scale, 1.0))?;
                item.visual.SetOpacity(if idx == d.from && removing { 0.35 } else { 1.0 })?;
                item.dot.SetIsVisible(idx != d.from && item.dot.IsVisible().unwrap_or(false))?;
                let dw = item.dot.Size().map(|z| z.X).unwrap_or(0.0);
                item.dot.SetOffset(v3(rest - dw / 2.0, cap_top + cap_h - (4.0 * s).round() - 1.0 * s, 0.0))?;
                slots.push((D2D_RECT_F { left: rest - slot / 2.0, top: icon_bottom - icon * fit, right: rest + slot / 2.0, bottom: self.extra + self.bar_h }, item.hit));
                continue;
            }
            // Without magnification the hovered icon still answers: it lifts and grows a
            // little (Windows 11 taskbar style); pressed, it dips. Both ease via the implicit
            // Offset / Scale animations.
            let (react, lift) = match hover_icon {
                Some(h) if h == idx && pressed => (0.88, 0.0),
                Some(h) if h == idx && !magnify => (1.1, 2.0 * s),
                _ => (1.0, 0.0),
            };
            let width = slot * sc;
            let center = x + width / 2.0;
            if !item.placed {
                item.visual.SetOffset(v3(center - icon / 2.0, icon_bottom - icon, 0.0))?;
                item.visual.SetImplicitAnimations(&comp.implicit_ease(&["Offset", "Scale"], ANIM_MS)?)?;
                item.dot.SetImplicitAnimations(&comp.implicit_ease(&["Offset"], ANIM_MS)?)?;
                item.placed = true;
            }
            item.visual.SetOffset(v3(center - icon / 2.0, icon_bottom - icon - lift, 0.0))?;
            item.visual.SetScale(v3(sc * react * fit, sc * react * fit, 1.0))?;
            item.scale = sc * react * fit;
            if let Some((_, badge)) = &item.badge {
                let shown = icon * item.scale;
                let size = badge.Size().unwrap_or_default();
                let (bx, by) = (center + shown / 2.0 - size.X * 0.7, icon_bottom - lift - shown - size.Y * 0.25);
                // A new badge appears in place; afterwards it glides with the icon.
                if badge.Offset().map(|o| o.X == 0.0 && o.Y == 0.0).unwrap_or(true) {
                    badge.SetOffset(v3(bx, by, 0.0))?;
                    badge.SetImplicitAnimations(&comp.implicit_ease(&["Offset"], ANIM_MS)?)?;
                }
                badge.SetOffset(v3(bx, by, 0.0))?;
            }

            let d = (4.0 * s).round();
            let (open, is_active) = match item.hit {
                // A minimized window can still be the foreground window; it is not "active".
                Hit::Task(h) => {
                    let open = !self.minimized.contains(&(h.0 as isize));
                    (open, open && h == active)
                }
                _ => (false, false),
            };
            let dot_w = if is_active { (14.0 * s).round() } else { d };
            item.dot.SetIsVisible(open || is_active)?;
            item.dot.SetSize(v2(dot_w, d))?;
            item.dot.SetOpacity(if is_active { 1.0 } else { 0.75 })?;
            item.dot.SetOffset(v3(center - dot_w / 2.0, cap_top + cap_h - d - 1.0 * s, 0.0))?;
            let minimized = matches!(item.hit, Hit::Task(_)) && !open;
            item.visual.SetOpacity(if minimized { 0.6 } else { 1.0 })?;

            let top = icon_bottom - icon * sc * fit;
            slots.push((D2D_RECT_F { left: x, top, right: x + width, bottom: self.extra + self.bar_h }, item.hit));
            x += width;
        }
        // Dividers: a thin line in each gap, as tall as most of an icon.
        let (lw, lh) = ((1.0 * s).max(1.0).round(), (icon * fit * 0.62).round());
        for (line, dx) in self.dividers.iter().zip(&divider_x) {
            line.SetSize(v2(lw, lh))?;
            line.SetOffset(v3((dx - lw / 2.0).round(), (icon_bottom - icon * fit / 2.0 - lh / 2.0).round(), 0.0))?;
        }
        let (cx, clock_w) = self.clock_rect();
        if !self.floating {
            slots.push((D2D_RECT_F { left: cx, top: self.extra, right: cx + clock_w, bottom: self.extra + self.bar_h }, Hit::Clock));
        }
        slots.extend_from_slice(&self.tray_slots);
        self.slots = slots;
        Ok(())
    }

    fn clock_rect(&self) -> (f32, f32) {
        let clock_w = (CLOCK_WIDTH * self.s).round();
        (self.w - clock_w - 8.0 * self.s, clock_w)
    }

    /// Right edge (window x) available for the tray, i.e. the clock's left edge.
    pub fn tray_right(&self) -> f32 {
        self.clock_rect().0 - 4.0 * self.s
    }

    /// Show the tray strip drawn by the caller (`w` px wide, ending at `tray_right`).
    pub fn set_tray(&mut self, comp: &Comp, w: f32, draw: impl FnOnce(&ID2D1DeviceContext)) -> Result<()> {
        let h = self.bar_h;
        let w = w.max(1.0).round();
        let reuse = matches!(&self.tray_surface, Some(s) if s.Size().map(|z| z.Width == w).unwrap_or(false));
        if !reuse {
            let surface = comp.surface(w, h)?;
            let brush = comp.compositor.CreateSurfaceBrushWithSurface(&surface)?;
            brush.SetStretch(CompositionStretch::None)?;
            self.tray.SetBrush(&brush)?;
            self.tray_surface = Some(surface);
        }
        self.tray.SetSize(v2(w, h))?;
        self.tray.SetOffset(v3(self.tray_right() - w, self.extra, 0.0))?;
        comp::draw(self.tray_surface.as_ref().unwrap(), draw)
    }

    /// The bar strip in screen coordinates.
    pub fn screen_rect(&self) -> RECT {
        let top = self.origin.y + self.extra as i32;
        RECT { left: self.origin.x, top, right: self.origin.x + self.w as i32, bottom: top + self.bar_h as i32 }
    }

    /// Screen point at window-x `x` on the bar's vertical center (for tray menus/popups).
    pub fn anchor(&self, x: f32) -> POINT {
        POINT { x: self.origin.x + x as i32, y: self.origin.y + (self.extra + self.bar_h / 2.0) as i32 }
    }

    /// Where the icon showing `hit` is on screen right now (magnified or not).
    /// Just above the icon showing `hit` (screen pixels), for a menu that opens upwards.
    pub fn anchor_above(&self, hit: Hit) -> POINT {
        match self.icon_screen_rect(hit) {
            Some(r) => POINT { x: (r.left + r.right) / 2, y: r.top - (6.0 * self.s) as i32 },
            None => self.anchor(self.w / 2.0),
        }
    }

    pub fn icon_screen_rect(&self, hit: Hit) -> Option<RECT> {
        let item = self.items.iter().find(|it| it.hit == hit)?;
        let (o, size, sc) = (item.visual.Offset().ok()?, item.visual.Size().ok()?, item.visual.Scale().ok()?);
        // Scaled about the bottom center.
        let left = o.X + size.X / 2.0 * (1.0 - sc.X);
        let bottom = o.Y + size.Y;
        let (w, h) = (size.X * sc.X, size.Y * sc.Y);
        Some(RECT {
            left: self.origin.x + left as i32,
            top: self.origin.y + (bottom - h) as i32,
            right: self.origin.x + (left + w) as i32,
            bottom: self.origin.y + bottom as i32,
        })
    }

    /// The rectangle of the slot showing `hit`.
    pub fn slot_rect(&self, hit: Hit) -> Option<D2D_RECT_F> {
        self.slots.iter().find(|(_, h)| *h == hit).map(|(r, _)| *r)
    }

    pub fn hit(&self, x: f32, y: f32) -> Option<Hit> {
        self.slots
            .iter()
            .find(|(r, _)| x >= r.left && x < r.right && y >= r.top && y < r.bottom)
            .map(|(_, h)| *h)
    }

    /// Horizontal extent of the dock (resting layout, plus half an icon of slack on each
    /// side). Magnification only applies while the mouse is inside it — otherwise moving to
    /// the tray would drag the anchored icon row across the bar.
    pub fn dock_range(&self) -> (f32, f32) {
        let slot = self.slot();
        let total = self.row_width();
        let left = self.base_left();
        (left - slot * 0.5, left + total + slot * 0.5)
    }

    /// Top edge of the magnified icon area; above it the mouse counts as "left the dock".
    pub fn icons_top(&self) -> f32 {
        self.slots.iter().map(|(r, _)| r.top).fold(self.extra, f32::min)
    }

    pub fn draw_clock(&self, gfx: &Gfx) -> Result<()> {
        let s = self.s;
        let w = (CLOCK_WIDTH * s).round();
        let h = self.bar_h;
        // Like the Windows 11 clock: two lines in the same weight, stacked tight and centered
        // together, the date in the user's short date format.
        let (main, dim) = (self.text_color(0.95), self.text_color(0.88));
        comp::draw(&self.clock_surface, |dc| unsafe {
            let st = GetLocalTime();
            let time: Vec<u16> = format!("{:02}:{:02}:{:02}", st.wHour, st.wMinute, st.wSecond).encode_utf16().collect();
            let date = short_date(&st);
            let (Some(tf), Some(df)) = (text_format(gfx, 12.0 * s, DWRITE_FONT_WEIGHT_NORMAL), text_format(gfx, 12.0 * s, DWRITE_FONT_WEIGHT_NORMAL)) else { return };
            let Ok(main) = dc.CreateSolidColorBrush(&main, None) else { return };
            let Ok(dim) = dc.CreateSolidColorBrush(&dim, None) else { return };
            let Ok(shade) = dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.35 }, None) else { return };
            let line = 16.0 * s;
            let y = ((h - 2.0 * line) / 2.0).round();
            let top = D2D_RECT_F { left: 0.0, top: y, right: w, bottom: y + line };
            let bottom = D2D_RECT_F { left: 0.0, top: y + line, right: w, bottom: y + 2.0 * line };
            let down = |r: D2D_RECT_F| D2D_RECT_F { top: r.top + s, bottom: r.bottom + s, ..r };
            // Soft shadow keeps white text readable on any wallpaper behind clear glass.
            dc.DrawText(&time, &tf, &down(top), &shade, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
            dc.DrawText(&date, &df, &down(bottom), &shade, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
            dc.DrawText(&time, &tf, &top, &main, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
            dc.DrawText(&date, &df, &bottom, &dim, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
        })
    }
}

/// The date in the user's short date format (as the Windows clock shows it).
fn short_date(st: &SYSTEMTIME) -> Vec<u16> {
    use windows::Win32::Globalization::{GetDateFormatEx, DATE_SHORTDATE};
    let mut buf = [0u16; 64];
    let n = unsafe { GetDateFormatEx(windows::core::PCWSTR::null(), DATE_SHORTDATE, Some(st), windows::core::PCWSTR::null(), Some(&mut buf), windows::core::PCWSTR::null()) };
    if n > 1 {
        buf[..n as usize - 1].to_vec()
    } else {
        format!("{}/{}/{}", st.wYear, st.wMonth, st.wDay).encode_utf16().collect()
    }
}

/// Centered text format in the system UI font.
/// Make a running dot a fairy light: the k-th colour, glowing.
fn light_up(comp: &Comp, dot: &SpriteVisual, k: usize, s: f32) {
    let (r, g, b) = LIGHTS[k % LIGHTS.len()];
    if let Ok(brush) = dot.Brush().and_then(|x| x.cast::<CompositionColorBrush>()) {
        let _ = brush.SetColor(color(255, r, g, b));
    }
    if let Ok(glow) = comp.compositor.CreateDropShadow() {
        let _ = glow.SetColor(color(255, r, g, b));
        let _ = glow.SetBlurRadius(7.0 * s);
        let _ = glow.SetOpacity(0.95);
        let _ = dot.SetShadow(&glow);
    }
}

pub fn text_format(gfx: &Gfx, size: f32, weight: DWRITE_FONT_WEIGHT) -> Option<IDWriteTextFormat> {
    unsafe {
        let f = gfx
            .dwrite
            .CreateTextFormat(w!("Segoe UI Variable Text"), None, weight, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size, crate::i18n::font_locale())
            .ok()?;
        let _ = f.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
        let _ = f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
        Some(f)
    }
}

/// Icon glyph format (Segoe Fluent Icons, Win11's system icon font).
pub fn glyph_format(gfx: &Gfx, size: f32) -> Option<IDWriteTextFormat> {
    unsafe {
        let f = gfx
            .dwrite
            .CreateTextFormat(w!("Segoe Fluent Icons"), None, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size, w!("en-us"))
            .ok()?;
        let _ = f.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
        let _ = f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
        Some(f)
    }
}

/// Vertical band of the floating capsules: (top, height) in window coordinates.
pub fn capsule_band(extra: f32, bar_h: f32, s: f32) -> (f32, f32) {
    let margin = (5.0 * s).round();
    (extra + margin, bar_h - 2.0 * margin)
}
