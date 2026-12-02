//! The macOS-style menu bar on the top edge of each screen.
//!
//! ```text
//!  [logo] App  File  Edit  View  Window  Help        (island)        ⌃ tray  中  wifi  🔍  ☰  Wed Dec 2 12:45
//! ```
//!
//! The left side names the app in front and offers its menus; their items send that app the
//! usual shortcuts (Ctrl+S, Ctrl+Z…). The right side hosts the notification-area icons, the
//! input method, Wi-Fi, Spotlight, Control Center and the clock. It reserves its strip as an
//! AppBar, so maximized windows stop below it; the Dynamic Island sits in its middle.

use windows::core::{w, Interface, Result, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::{D2D1_COLOR_F, D2D1_FIGURE_BEGIN_HOLLOW, D2D1_FIGURE_END_OPEN, D2D_POINT_2F, D2D_RECT_F, D2D_SIZE_F};
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::System::WinRT::Composition::ICompositorDesktopInterop;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::UI::Composition::Desktop::DesktopWindowTarget;
use windows::UI::Composition::*;

use super::{panel, WM_APPBAR};
use crate::comp::{self, color, v2, v3, Comp};
use crate::gfx::Gfx;

/// Bar height in DIPs.
pub const HEIGHT: f32 = 28.0;
const UI_FONT: &str = "Segoe UI Variable Text";

/// The app menus after the app's name.
pub const MENUS: [&str; 5] = ["文件", "编辑", "显示", "窗口", "帮助"];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TopHit {
    Logo,
    App,
    Menu(usize),
    TrayMore,
    TrayIcon(usize),
    Ime,
    Battery,
    Wifi,
    Ai,
    Spotlight,
    /// Start's Apps view.
    Apps,
    Control,
    Clock,
}

impl TopHit {
    /// Opens a menu on press (like macOS), rather than acting on release.
    pub fn is_menu(self) -> bool {
        matches!(self, TopHit::Logo | TopHit::App | TopHit::Menu(_))
    }
}

/// What the right side shows (gathered by the owner).
#[derive(Clone, Default, PartialEq)]
pub struct Status {
    pub app: String,
    pub ime: String,
    pub clock: String,
    /// Tray icons shown inline, and whether some are hidden behind "⌃".
    pub tray: Vec<usize>,
    pub more: bool,
    /// Battery percent (None on a desktop) and whether it is charging.
    pub battery: Option<(u8, bool)>,
    /// Wi-Fi: None = no wireless adapter, Some(None) = not connected, Some(Some(bars 0..=4)).
    pub wifi: Option<super::net::Net>,
    /// Connected, but Windows finds no way to the internet ("!" next to the network icon).
    pub no_internet: bool,
    /// A newer MyDock is out (a blue dot on the logo).
    pub update: bool,
    /// AI usage: tokens per second (last 5 min) and the tightest limit (0..1), when an agent's
    /// logs exist.
    pub ai: Option<(f32, Option<f32>)>,
    /// Show the Apps button.
    pub apps: bool,
}

pub struct MenuBar {
    pub hwnd: HWND,
    pub s: f32,
    pub w: f32,
    pub h: f32,
    origin: POINT,
    _target: DesktopWindowTarget,
    _root: ContainerVisual,
    content: SpriteVisual,
    surface: CompositionDrawingSurface,
    hover: SpriteVisual,
    hover_brush: CompositionColorBrush,
    pub slots: Vec<(D2D_RECT_F, TopHit)>,
    pub status: Status,
    pub tracking: bool,
}

fn appbar_data(hwnd: HWND) -> APPBARDATA {
    APPBARDATA { cbSize: std::mem::size_of::<APPBARDATA>() as u32, hWnd: hwnd, ..Default::default() }
}

impl MenuBar {
    pub fn new(comp: &Comp, hinstance: HINSTANCE, class: PCWSTR, mon: RECT, s: f32) -> Result<Self> {
        let h = (HEIGHT * s).round();
        let w = (mon.right - mon.left) as f32;
        unsafe {
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP,
                class,
                w!("MyDock Menu Bar"),
                WS_POPUP,
                mon.left,
                mon.top,
                w as i32,
                h as i32,
                HWND::default(),
                HMENU::default(),
                hinstance,
                None,
            )?;
            let mut abd = appbar_data(hwnd);
            abd.uCallbackMessage = WM_APPBAR;
            SHAppBarMessage(ABM_NEW, &mut abd);
            abd.uEdge = ABE_TOP;
            abd.rc = RECT { left: mon.left, top: mon.top, right: mon.right, bottom: mon.top + h as i32 };
            SHAppBarMessage(ABM_SETPOS, &mut abd);
            SetWindowPos(hwnd, HWND_TOPMOST, mon.left, mon.top, w as i32, h as i32, SWP_NOACTIVATE | SWP_SHOWWINDOW)?;
            comp::enable_host_backdrop(hwnd);

            let c = &comp.compositor;
            let target = c.cast::<ICompositorDesktopInterop>()?.CreateDesktopWindowTarget(hwnd, true)?;
            let root = c.CreateContainerVisual()?;
            target.SetRoot(&root)?;
            let children = root.Children()?;
            // Frosted: the blurred desktop behind, darkened a little, with a hairline below.
            let blur = c.CreateSpriteVisual()?;
            blur.SetBrush(&c.CreateHostBackdropBrush()?)?;
            blur.SetSize(v2(w, h))?;
            children.InsertAtTop(&blur)?;
            let tint = comp.sprite_with_color(color(92, 18, 18, 22))?;
            tint.SetSize(v2(w, h))?;
            children.InsertAtTop(&tint)?;
            let line = comp.sprite_with_color(color(40, 255, 255, 255))?;
            line.SetSize(v2(w, 1.0))?;
            line.SetOffset(v3(0.0, h - 1.0, 0.0))?;
            children.InsertAtTop(&line)?;

            let hover_brush = c.CreateColorBrushWithColor(color(56, 255, 255, 255))?;
            let hover = c.CreateSpriteVisual()?;
            hover.SetBrush(&hover_brush)?;
            hover.SetOpacity(0.0)?;
            comp.round_clip(&hover.cast()?, 5.0 * s)?;
            hover.SetImplicitAnimations(&comp.implicit_ease(&["Offset", "Opacity"], 110)?)?;
            children.InsertAtTop(&hover)?;

            let surface = comp.surface(w, h)?;
            let content = c.CreateSpriteVisual()?;
            let brush = c.CreateSurfaceBrushWithSurface(&surface)?;
            brush.SetStretch(CompositionStretch::None)?;
            brush.SetHorizontalAlignmentRatio(0.0)?;
            brush.SetVerticalAlignmentRatio(0.0)?;
            content.SetBrush(&brush)?;
            content.SetSize(v2(w, h))?;
            children.InsertAtTop(&content)?;

            Ok(Self {
                hwnd,
                s,
                w,
                h,
                origin: POINT { x: mon.left, y: mon.top },
                _target: target,
                _root: root,
                content,
                surface,
                hover,
                hover_brush,
                slots: Vec::new(),
                status: Status::default(),
                tracking: false,
            })
        }
    }

    pub fn destroy(&mut self) {
        unsafe {
            let mut abd = appbar_data(self.hwnd);
            SHAppBarMessage(ABM_REMOVE, &mut abd);
            let _ = DestroyWindow(self.hwnd);
        }
    }

    /// Screen rectangle of the bar.
    pub fn screen_rect(&self) -> RECT {
        RECT { left: self.origin.x, top: self.origin.y, right: self.origin.x + self.w as i32, bottom: self.origin.y + self.h as i32 }
    }

    /// Bottom-left corner of a slot on screen (where its menu opens).
    pub fn menu_anchor(&self, hit: TopHit) -> POINT {
        let r = self.slot_rect(hit).unwrap_or_default();
        POINT { x: self.origin.x + r.left as i32, y: self.origin.y + self.h as i32 }
    }

    /// Bottom center of a slot on screen (where its flyout hangs).
    pub fn flyout_anchor(&self, hit: TopHit) -> POINT {
        let r = self.slot_rect(hit).unwrap_or_default();
        POINT { x: self.origin.x + ((r.left + r.right) / 2.0) as i32, y: self.origin.y + self.h as i32 }
    }

    pub fn slot_rect(&self, hit: TopHit) -> Option<D2D_RECT_F> {
        self.slots.iter().find(|(_, h)| *h == hit).map(|(r, _)| *r)
    }

    pub fn hit(&self, x: f32, y: f32) -> Option<TopHit> {
        self.slots.iter().find(|(r, _)| x >= r.left && x < r.right && y >= r.top && y < r.bottom).map(|(_, h)| *h)
    }

    /// Highlight a slot (menu title / icon), dimmer while pressed; None hides it.
    pub fn set_hover(&self, hit: Option<TopHit>, pressed: bool) {
        let Some(r) = hit.and_then(|h| self.slot_rect(h)) else {
            let _ = self.hover.SetOpacity(0.0);
            return;
        };
        let s = self.s;
        let (x, y, w, h) = (r.left, 3.0 * s, r.right - r.left, self.h - 6.0 * s);
        if self.hover.Opacity().unwrap_or(0.0) < 0.01 {
            let anims = self.hover.ImplicitAnimations().ok();
            let _ = self.hover.SetImplicitAnimations(None);
            let _ = self.hover.SetOffset(v3(x, y, 0.0));
            if let Some(a) = anims {
                let _ = self.hover.SetImplicitAnimations(&a);
            }
        }
        let _ = self.hover.SetOffset(v3(x, y, 0.0));
        let _ = self.hover.SetSize(v2(w, h));
        let _ = self.hover_brush.SetColor(if pressed { color(80, 255, 255, 255) } else { color(48, 255, 255, 255) });
        let _ = self.hover.SetOpacity(1.0);
    }

    /// Lay out and draw everything for `status` (only when it changed, unless `force`).
    pub fn update(&mut self, gfx: &Gfx, status: Status, force: bool) {
        if !force && status == self.status && !self.slots.is_empty() {
            return;
        }
        self.status = status;
        let s = self.s;
        let (w, h) = (self.w, self.h);
        let st = self.status.clone();
        let ui = |size: f32, weight: DWRITE_FONT_WEIGHT| gfx.text_format(UI_FONT, size * s, weight, DWRITE_TEXT_ALIGNMENT_CENTER, false);
        let regular = ui(13.0, DWRITE_FONT_WEIGHT_NORMAL);
        let bold = ui(13.0, DWRITE_FONT_WEIGHT_BOLD);
        let glyphs = panel::glyph_format(gfx, 15.0 * s);
        let measure = |t: &str, f: &Option<IDWriteTextFormat>| -> f32 {
            let Some(f) = f else { return 0.0 };
            let t: Vec<u16> = t.encode_utf16().collect();
            unsafe {
                let Ok(layout) = gfx.dwrite.CreateTextLayout(&t, f, 2000.0, 100.0) else { return 0.0 };
                let mut m = DWRITE_TEXT_METRICS::default();
                if layout.GetMetrics(&mut m).is_ok() {
                    m.widthIncludingTrailingWhitespace
                } else {
                    0.0
                }
            }
        };
        let pad = 9.0 * s;
        let cell = (30.0 * s).round();
        let tray_cell = (26.0 * s).round();
        // Left: logo, the app (bold), its menus.
        let mut slots: Vec<(D2D_RECT_F, TopHit)> = Vec::new();
        let rect = |l: f32, r: f32| D2D_RECT_F { left: l, top: 0.0, right: r, bottom: h };
        let mut x = 8.0 * s;
        slots.push((rect(x, x + (34.0 * s).round()), TopHit::Logo));
        x += (34.0 * s).round();
        let app = if st.app.is_empty() { "MyDock".to_string() } else { st.app.clone() };
        let app_w = measure(&app, &bold).min(220.0 * s) + 2.0 * pad;
        slots.push((rect(x, x + app_w), TopHit::App));
        x += app_w;
        let menu_names: Vec<&str> = MENUS.iter().map(|m| crate::i18n::tr(m)).collect();
        for (k, name) in menu_names.iter().enumerate() {
            let mw = measure(name, &regular) + 2.0 * pad;
            slots.push((rect(x, x + mw), TopHit::Menu(k)));
            x += mw;
        }
        // Right, from the edge inward: clock, Control Center, Spotlight, Wi-Fi, battery, input
        // method, tray icons, "⌃".
        let mut r = w - 8.0 * s;
        let clock_w = measure(&st.clock, &regular) + 2.0 * pad;
        slots.push((rect(r - clock_w, r), TopHit::Clock));
        r -= clock_w;
        for hit in [TopHit::Control, TopHit::Spotlight] {
            slots.push((rect(r - cell, r), hit));
            r -= cell;
        }
        if st.apps {
            slots.push((rect(r - cell, r), TopHit::Apps));
            r -= cell;
        }
        let ai_text = st.ai.filter(|(rate, _)| *rate >= 1.0).map(|(rate, _)| format!("{}/s", crate::aiusage::short(rate as f64)));
        if st.ai.is_some() {
            let aw = (24.0 * s).round() + ai_text.as_ref().map_or(0.0, |t| measure(t, &ui(12.0, DWRITE_FONT_WEIGHT_NORMAL)) + 4.0 * s) + 6.0 * s;
            slots.push((rect(r - aw, r), TopHit::Ai));
            r -= aw;
        }
        if st.wifi.is_some() {
            slots.push((rect(r - cell, r), TopHit::Wifi));
            r -= cell;
        }
        let battery_text = st.battery.map(|(p, _)| format!("{p}%"));
        if let Some(t) = &battery_text {
            let bw = measure(t, &ui(12.0, DWRITE_FONT_WEIGHT_NORMAL)) + 34.0 * s;
            slots.push((rect(r - bw, r), TopHit::Battery));
            r -= bw;
        }
        if !st.ime.is_empty() {
            slots.push((rect(r - cell, r), TopHit::Ime));
            r -= cell;
        }
        for &idx in st.tray.iter().rev() {
            slots.push((rect(r - tray_cell, r), TopHit::TrayIcon(idx)));
            r -= tray_cell;
        }
        if st.more {
            slots.push((rect(r - tray_cell, r), TopHit::TrayMore));
        }
        self.slots = slots.clone();

        let tray_icons: Vec<(usize, D2D_RECT_F)> = slots.iter().filter_map(|(r, h)| if let TopHit::TrayIcon(i) = h { Some((*i, *r)) } else { None }).collect();
        let small = ui(12.0, DWRITE_FONT_WEIGHT_NORMAL);
        let ime_font = ui(12.5, DWRITE_FONT_WEIGHT_SEMI_BOLD);
        let menu_names: Vec<String> = menu_names.iter().map(|m| m.to_string()).collect();
        let result = super::tray::with_icons(|icons| {
            comp::draw(&self.surface, |dc| unsafe {
                dc.Clear(None);
                let Ok(ink) = dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 0.95 }, None) else { return };
                let text = |t: &str, f: &Option<IDWriteTextFormat>, r: D2D_RECT_F, b: &ID2D1SolidColorBrush| {
                    if let Some(f) = f {
                        let _ = f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
                        let _ = f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
                        let t: Vec<u16> = t.encode_utf16().collect();
                        dc.DrawText(&t, f, &r, b, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
                    }
                };
                for (r, hit) in &slots {
                    match hit {
                        TopHit::Logo => {
                            draw_logo(dc, *r, h, s);
                            if st.update {
                                if let Ok(blue) = dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 0.04, g: 0.52, b: 1.0, a: 1.0 }, None) {
                                    let c = D2D_POINT_2F { x: r.right - 7.0 * s, y: h / 2.0 - 6.0 * s };
                                    dc.FillEllipse(&D2D1_ELLIPSE { point: c, radiusX: 3.5 * s, radiusY: 3.5 * s }, &blue);
                                }
                            }
                        }
                        TopHit::App => text(&app, &bold, *r, &ink),
                        TopHit::Menu(k) => text(&menu_names[*k], &regular, *r, &ink),
                        TopHit::Clock => text(&st.clock, &regular, *r, &ink),
                        TopHit::Control => draw_control(dc, *r, h, s),
                        TopHit::Spotlight => text("\u{E721}", &glyphs, *r, &ink),
                        // A 3 x 3 grid of dots, like macOS's Apps.
                        TopHit::Apps => {
                            let (cx, cy) = ((r.left + r.right) / 2.0, (r.top + r.bottom) / 2.0);
                            let (gap, dot) = (4.6 * s, 1.45 * s);
                            for k in 0..9 {
                                let (col, row) = ((k % 3) as f32 - 1.0, (k / 3) as f32 - 1.0);
                                let c = D2D_POINT_2F { x: cx + col * gap, y: cy + row * gap };
                                dc.FillEllipse(&D2D1_ELLIPSE { point: c, radiusX: dot, radiusY: dot }, &ink);
                            }
                        }
                        TopHit::Wifi => {
                            match st.wifi {
                                // Windows' own wired-network glyph (Segoe Fluent Icons "Ethernet").
                                Some(super::net::Net::Wired) => text("\u{E839}", &glyphs, *r, &ink),
                                Some(super::net::Net::Wifi(b)) => draw_wifi(dc, *r, h, s, Some(b), false),
                                Some(super::net::Net::WifiOff) => draw_wifi(dc, *r, h, s, None, true),
                                _ => draw_wifi(dc, *r, h, s, None, false),
                            }
                            if st.no_internet && matches!(st.wifi, Some(super::net::Net::Wired | super::net::Net::Wifi(_))) {
                                draw_alert(dc, *r, h, s);
                            }
                        }
                        TopHit::Ai => {
                            if let Some((rate, tight)) = st.ai {
                                draw_ai_ring(dc, *r, h, s, rate, tight);
                                if let Some(t) = &ai_text {
                                    text(t, &small, D2D_RECT_F { left: r.left + 22.0 * s, ..*r }, &ink);
                                }
                            }
                        }
                        TopHit::Battery => {
                            if let (Some((p, charging)), Some(t)) = (st.battery, &battery_text) {
                                let tw = r.right - r.left - 34.0 * s;
                                text(t, &small, D2D_RECT_F { right: r.left + tw + 6.0 * s, ..*r }, &ink);
                                draw_battery(dc, D2D_RECT_F { left: r.left + tw + 6.0 * s, ..*r }, h, s, p, charging);
                            }
                        }
                        TopHit::Ime => text(&st.ime, &ime_font, *r, &ink),
                        TopHit::TrayMore => text("\u{E70D}", &panel::glyph_format(gfx, 11.0 * s), *r, &ink),
                        TopHit::TrayIcon(_) => {}
                    }
                }
                let size = (16.0 * s).round();
                for (idx, r) in &tray_icons {
                    if let Some(icon) = icons.get(*idx) {
                        if let Ok(bmp) = gfx.icon_bitmap(dc, icon.icon) {
                            let cx = ((r.left + r.right) / 2.0).round();
                            let d = D2D_RECT_F { left: cx - size / 2.0, top: ((h - size) / 2.0).round(), right: cx + size / 2.0, bottom: ((h + size) / 2.0).round() };
                            dc.DrawBitmap(&bmp, Some(&d), 1.0, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, None, None);
                        }
                    }
                }
            })
        });
        if let Err(e) = result {
            crate::util::log!("menu bar draw failed: {e}");
        }
        let _ = (&self.content, w);
    }
}

/// The logo at the far left: MyDock's four-pane mark.
unsafe fn draw_logo(dc: &ID2D1DeviceContext, r: D2D_RECT_F, h: f32, s: f32) {
    let size = (14.0 * s).round();
    let (cx, cy) = (((r.left + r.right) / 2.0).round(), (h / 2.0).round());
    let Ok(b) = dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 0.95 }, None) else { return };
    let gap = (1.6 * s).max(1.0);
    let half = (size - gap) / 2.0;
    let (x0, y0) = (cx - size / 2.0, cy - size / 2.0);
    let radius = 1.6 * s;
    for (dx, dy) in [(0.0, 0.0), (half + gap, 0.0), (0.0, half + gap), (half + gap, half + gap)] {
        let rr = D2D1_ROUNDED_RECT { rect: D2D_RECT_F { left: x0 + dx, top: y0 + dy, right: x0 + dx + half, bottom: y0 + dy + half }, radiusX: radius, radiusY: radius };
        dc.FillRoundedRectangle(&rr, &b);
    }
}

/// Wi-Fi: a dot and three arcs fanning up; arcs beyond the signal level are dimmed, all of
/// them when not connected.
unsafe fn draw_wifi(dc: &ID2D1DeviceContext, r: D2D_RECT_F, h: f32, s: f32, bars: Option<u8>, slashed: bool) {
    let Ok(factory) = dc.GetFactory() else { return };
    let (Ok(on), Ok(off)) = (
        dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 0.95 }, None),
        dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 0.3 }, None),
    ) else {
        return;
    };
    let props = D2D1_STROKE_STYLE_PROPERTIES { startCap: D2D1_CAP_STYLE_ROUND, endCap: D2D1_CAP_STYLE_ROUND, ..Default::default() };
    let Ok(round) = factory.CreateStrokeStyle(&props, None) else { return };
    let cx = ((r.left + r.right) / 2.0).round();
    let base = (h / 2.0 + 6.0 * s).round();
    // Arcs lit for the signal (bars 0..=4 -> 0..=3 arcs).
    let lit = bars.map_or(0, |b| match b {
        0 => 0,
        1 => 1,
        2 | 3 => 2,
        _ => 3,
    });
    let stroke = 1.7 * s;
    let a = std::f32::consts::FRAC_PI_4;
    for k in 0..3 {
        let radius = (4.6 + 4.0 * k as f32) * s;
        let start = D2D_POINT_2F { x: cx - radius * a.sin(), y: base - radius * a.cos() };
        let end = D2D_POINT_2F { x: cx + radius * a.sin(), y: base - radius * a.cos() };
        let Ok(path) = factory.CreatePathGeometry() else { return };
        let Ok(sink) = path.Open() else { return };
        sink.BeginFigure(start, D2D1_FIGURE_BEGIN_HOLLOW);
        sink.AddArc(&D2D1_ARC_SEGMENT {
            point: end,
            size: D2D_SIZE_F { width: radius, height: radius },
            rotationAngle: 0.0,
            sweepDirection: D2D1_SWEEP_DIRECTION_CLOCKWISE,
            arcSize: D2D1_ARC_SIZE_SMALL,
        });
        sink.EndFigure(D2D1_FIGURE_END_OPEN);
        let _ = sink.Close();
        dc.DrawGeometry(&path, if k < lit { &on } else { &off }, stroke, &round);
    }
    let dot = D2D1_ELLIPSE { point: D2D_POINT_2F { x: cx, y: base - 0.6 * s }, radiusX: 1.6 * s, radiusY: 1.6 * s };
    dc.FillEllipse(&dot, if bars.is_some() { &on } else { &off });
    // Switched off: a slash across the fan.
    if slashed {
        let (a, b) = (D2D_POINT_2F { x: cx - 7.5 * s, y: base - 13.0 * s }, D2D_POINT_2F { x: cx + 7.5 * s, y: base + 1.0 * s });
        dc.DrawLine(a, b, &on, 1.7 * s, &round);
    }
}

/// "!" at the lower right of the network icon: connected, but no internet.
unsafe fn draw_alert(dc: &ID2D1DeviceContext, r: D2D_RECT_F, h: f32, s: f32) {
    let Ok(factory) = dc.GetFactory() else { return };
    let Ok(ink) = dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 0.95 }, None) else { return };
    let props = D2D1_STROKE_STYLE_PROPERTIES { startCap: D2D1_CAP_STYLE_ROUND, endCap: D2D1_CAP_STYLE_ROUND, ..Default::default() };
    let Ok(round) = factory.CreateStrokeStyle(&props, None) else { return };
    let x = ((r.left + r.right) / 2.0 + 12.5 * s).round() + 0.5;
    let base = (h / 2.0 + 6.0 * s).round();
    dc.DrawLine(D2D_POINT_2F { x, y: base - 9.0 * s }, D2D_POINT_2F { x, y: base - 3.6 * s }, &ink, 1.7 * s, &round);
    let dot = D2D1_ELLIPSE { point: D2D_POINT_2F { x, y: base - 0.6 * s }, radiusX: 1.1 * s, radiusY: 1.1 * s };
    dc.FillEllipse(&dot, &ink);
}

/// AI usage: a ring filled to the tightest limit (green, orange, red), or a blue ring while
/// tokens are flowing and no limit is known; faint when idle.
unsafe fn draw_ai_ring(dc: &ID2D1DeviceContext, r: D2D_RECT_F, h: f32, s: f32, rate: f32, tight: Option<f32>) {
    let Ok(factory) = dc.GetFactory() else { return };
    let (cx, cy, rad) = (r.left + 12.0 * s, h / 2.0, 6.5 * s);
    let stroke = 2.0 * s;
    let circle = D2D1_ELLIPSE { point: D2D_POINT_2F { x: cx, y: cy }, radiusX: rad, radiusY: rad };
    if let Ok(track) = dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 0.28 }, None) {
        dc.DrawEllipse(&circle, &track, stroke, None);
    }
    let (fraction, color) = match tight {
        Some(u) => (
            u.clamp(0.0, 1.0),
            if u >= 0.9 {
                D2D1_COLOR_F { r: 1.0, g: 0.27, b: 0.23, a: 1.0 }
            } else if u >= 0.7 {
                D2D1_COLOR_F { r: 1.0, g: 0.62, b: 0.04, a: 1.0 }
            } else {
                D2D1_COLOR_F { r: 0.2, g: 0.78, b: 0.35, a: 1.0 }
            },
        ),
        None if rate >= 1.0 => (1.0, D2D1_COLOR_F { r: 0.04, g: 0.52, b: 1.0, a: 1.0 }),
        None => return,
    };
    let Ok(brush) = dc.CreateSolidColorBrush(&color, None) else { return };
    if fraction >= 0.999 {
        dc.DrawEllipse(&circle, &brush, stroke, None);
        return;
    }
    if fraction <= 0.001 {
        return;
    }
    // Clockwise from the top.
    let angle = fraction * std::f32::consts::TAU;
    let start = D2D_POINT_2F { x: cx, y: cy - rad };
    let end = D2D_POINT_2F { x: cx + rad * angle.sin(), y: cy - rad * angle.cos() };
    let Ok(path) = factory.CreatePathGeometry() else { return };
    let Ok(sink) = path.Open() else { return };
    sink.BeginFigure(start, D2D1_FIGURE_BEGIN_HOLLOW);
    sink.AddArc(&D2D1_ARC_SEGMENT {
        point: end,
        size: D2D_SIZE_F { width: rad, height: rad },
        rotationAngle: 0.0,
        sweepDirection: D2D1_SWEEP_DIRECTION_CLOCKWISE,
        arcSize: if fraction > 0.5 { D2D1_ARC_SIZE_LARGE } else { D2D1_ARC_SIZE_SMALL },
    });
    sink.EndFigure(D2D1_FIGURE_END_OPEN);
    let _ = sink.Close();
    dc.DrawGeometry(&path, &brush, stroke, None);
}

/// Control Center: two switches, one on the left, one on the right.
unsafe fn draw_control(dc: &ID2D1DeviceContext, r: D2D_RECT_F, h: f32, s: f32) {
    let Ok(ink) = dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 0.95 }, None) else { return };
    let (pw, ph) = ((16.0 * s).round(), (6.0 * s).round());
    let cx = ((r.left + r.right) / 2.0).round();
    let x = cx - pw / 2.0;
    for (k, knob_left) in [(0.0f32, false), (1.0, true)] {
        let y = (h / 2.0 - ph - 1.5 * s + k * (ph + 3.0 * s)).round();
        let pill = D2D1_ROUNDED_RECT { rect: D2D_RECT_F { left: x, top: y, right: x + pw, bottom: y + ph }, radiusX: ph / 2.0, radiusY: ph / 2.0 };
        dc.DrawRoundedRectangle(&pill, &ink, 1.2 * s, None);
        let kx = if knob_left { x + ph / 2.0 } else { x + pw - ph / 2.0 };
        let knob = D2D1_ELLIPSE { point: D2D_POINT_2F { x: kx, y: y + ph / 2.0 }, radiusX: ph / 2.0 + 0.6 * s, radiusY: ph / 2.0 + 0.6 * s };
        dc.FillEllipse(&knob, &ink);
    }
}

/// A small battery outline filled to `percent` (green while charging, red when low).
unsafe fn draw_battery(dc: &ID2D1DeviceContext, r: D2D_RECT_F, h: f32, s: f32, percent: u8, charging: bool) {
    let (bw, bh) = ((22.0 * s).round(), (11.0 * s).round());
    let x = r.left;
    let y = ((h - bh) / 2.0).round();
    let Ok(edge) = dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 0.6 }, None) else { return };
    let fill_color = if charging {
        D2D1_COLOR_F { r: 0.30, g: 0.85, b: 0.39, a: 1.0 }
    } else if percent <= 20 {
        D2D1_COLOR_F { r: 1.0, g: 0.27, b: 0.23, a: 1.0 }
    } else {
        D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 0.95 }
    };
    let Ok(fill) = dc.CreateSolidColorBrush(&fill_color, None) else { return };
    let body = D2D1_ROUNDED_RECT { rect: D2D_RECT_F { left: x, top: y, right: x + bw, bottom: y + bh }, radiusX: 3.0 * s, radiusY: 3.0 * s };
    dc.DrawRoundedRectangle(&body, &edge, 1.0 * s, None);
    let inner = 2.0 * s;
    let fw = ((bw - 2.0 * inner) * percent.min(100) as f32 / 100.0).max(1.0);
    let level = D2D1_ROUNDED_RECT { rect: D2D_RECT_F { left: x + inner, top: y + inner, right: x + inner + fw, bottom: y + bh - inner }, radiusX: 1.5 * s, radiusY: 1.5 * s };
    dc.FillRoundedRectangle(&level, &fill);
    let nub = D2D_RECT_F { left: x + bw + 1.0 * s, top: y + bh * 0.32, right: x + bw + 2.5 * s, bottom: y + bh * 0.68 };
    dc.FillRectangle(&nub, &edge);
}

/// What an app menu item does to the app in front.
#[derive(Clone, Copy)]
enum Act {
    /// Virtual-key codes, pressed in order and released in reverse.
    Keys(&'static [u16]),
    Minimize,
    Zoom,
    HideApp,
    HideOthers,
    QuitApp,
    BringAll,
}

const K_CTRL: u16 = VK_CONTROL.0;
const K_SHIFT: u16 = VK_SHIFT.0;
const K_WIN: u16 = VK_LWIN.0;
const K_DEL: u16 = VK_DELETE.0;
const K_PLUS: u16 = VK_OEM_PLUS.0;
const K_MINUS: u16 = VK_OEM_MINUS.0;
const K_F1: u16 = VK_F1.0;
const K_F5: u16 = VK_F5.0;
const K_F11: u16 = VK_F11.0;
const K_LEFT: u16 = VK_LEFT.0;
const K_RIGHT: u16 = VK_RIGHT.0;

/// The items of menu `k` (None = separator): (label, shortcut text, action).
fn items(menu: usize) -> Vec<Option<(&'static str, &'static str, Act)>> {
    match menu {
        0 => vec![
            Some(("新建", "Ctrl+N", Act::Keys(&[K_CTRL, 78]))),
            Some(("打开…", "Ctrl+O", Act::Keys(&[K_CTRL, 79]))),
            None,
            Some(("关闭", "Ctrl+W", Act::Keys(&[K_CTRL, 87]))),
            Some(("保存", "Ctrl+S", Act::Keys(&[K_CTRL, 83]))),
            Some(("另存为…", "Ctrl+Shift+S", Act::Keys(&[K_CTRL, K_SHIFT, 83]))),
            None,
            Some(("打印…", "Ctrl+P", Act::Keys(&[K_CTRL, 80]))),
        ],
        1 => vec![
            Some(("撤销", "Ctrl+Z", Act::Keys(&[K_CTRL, 90]))),
            Some(("重做", "Ctrl+Y", Act::Keys(&[K_CTRL, 89]))),
            None,
            Some(("剪切", "Ctrl+X", Act::Keys(&[K_CTRL, 88]))),
            Some(("拷贝", "Ctrl+C", Act::Keys(&[K_CTRL, 67]))),
            Some(("粘贴", "Ctrl+V", Act::Keys(&[K_CTRL, 86]))),
            Some(("删除", "Del", Act::Keys(&[K_DEL]))),
            Some(("全选", "Ctrl+A", Act::Keys(&[K_CTRL, 65]))),
            None,
            Some(("查找…", "Ctrl+F", Act::Keys(&[K_CTRL, 70]))),
        ],
        2 => vec![
            Some(("放大", "Ctrl++", Act::Keys(&[K_CTRL, K_PLUS]))),
            Some(("缩小", "Ctrl+-", Act::Keys(&[K_CTRL, K_MINUS]))),
            Some(("实际大小", "Ctrl+0", Act::Keys(&[K_CTRL, 48]))),
            None,
            Some(("刷新", "F5", Act::Keys(&[K_F5]))),
            Some(("进入全屏幕", "F11", Act::Keys(&[K_F11]))),
        ],
        3 => vec![
            Some(("最小化", "", Act::Minimize)),
            Some(("缩放", "", Act::Zoom)),
            None,
            Some(("将窗口移到屏幕左侧", "Win+←", Act::Keys(&[K_WIN, K_LEFT]))),
            Some(("将窗口移到屏幕右侧", "Win+→", Act::Keys(&[K_WIN, K_RIGHT]))),
            None,
            Some(("前置全部窗口", "", Act::BringAll)),
        ],
        _ => vec![Some(("帮助", "F1", Act::Keys(&[K_F1])))],
    }
}

/// The app menu (under the app's name): hide it, hide the others, quit it.
fn app_items() -> Vec<Option<(&'static str, &'static str, Act)>> {
    vec![
        Some(("隐藏 {}", "", Act::HideApp)),
        Some(("隐藏其他", "", Act::HideOthers)),
        None,
        Some(("退出 {}", "", Act::QuitApp)),
    ]
}

/// Show an app menu (None = the app's own menu, Some(k) = menu `k`) at `anchor`, and apply the
/// choice to `target` (the app's window in front). `name` is the app's name.
pub fn run_menu(owner: HWND, menu: Option<usize>, anchor: POINT, target: HWND, name: &str) {
    let list = match menu {
        None => app_items(),
        Some(k) => items(k),
    };
    let cmd = unsafe {
        let Ok(popup) = CreatePopupMenu() else { return };
        for (i, item) in list.iter().enumerate() {
            match item {
                None => {
                    let _ = AppendMenuW(popup, MF_SEPARATOR, 0, PCWSTR::null());
                }
                Some((label, keys, _)) => {
                    let label = crate::i18n::fill(crate::i18n::tr(label), &[&name]);
                    let text = if keys.is_empty() { label } else { format!("{label}\t{keys}") };
                    let wide = crate::util::wide(text.replace('&', "&&"));
                    let flags = if target.0.is_null() { MF_STRING | MF_GRAYED } else { MF_STRING };
                    let _ = AppendMenuW(popup, flags, i + 1, PCWSTR(wide.as_ptr()));
                }
            }
        }
        let _ = SetForegroundWindow(owner);
        let cmd = crate::menu::track_popup_menu(popup, TPM_RETURNCMD | TPM_TOPALIGN | TPM_LEFTALIGN, anchor.x, anchor.y, 0, owner, None);
        let _ = PostMessageW(owner, WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(popup);
        cmd.0 as usize
    };
    let Some(Some((_, _, act))) = cmd.checked_sub(1).and_then(|i| list.get(i)) else {
        // Nothing chosen: give the app its focus back.
        unsafe {
            let _ = SetForegroundWindow(target);
        }
        return;
    };
    apply(*act, target);
}

fn apply(act: Act, target: HWND) {
    let syscmd = |h: HWND, c: u32| unsafe {
        let _ = PostMessageW(h, WM_SYSCOMMAND, WPARAM(c as usize), LPARAM(0));
    };
    let key = super::app_key(target);
    let siblings = || -> Vec<HWND> { super::task_windows().into_iter().filter(|&h| key.is_some() && super::app_key(h) == key).collect() };
    unsafe {
        match act {
            Act::Keys(keys) => {
                let _ = SetForegroundWindow(target);
                // Let the activation land before the keys.
                std::thread::sleep(std::time::Duration::from_millis(40));
                let keys: Vec<VIRTUAL_KEY> = keys.iter().map(|&k| VIRTUAL_KEY(k)).collect();
                super::send_keys(&keys);
            }
            Act::Minimize => syscmd(target, SC_MINIMIZE),
            Act::Zoom => syscmd(target, if IsZoomed(target).as_bool() { SC_RESTORE } else { SC_MAXIMIZE }),
            Act::HideApp => siblings().into_iter().for_each(|h| syscmd(h, SC_MINIMIZE)),
            Act::HideOthers => {
                let mine = siblings();
                for h in super::task_windows() {
                    if !mine.contains(&h) {
                        syscmd(h, SC_MINIMIZE);
                    }
                }
                let _ = SetForegroundWindow(target);
            }
            Act::QuitApp => siblings().into_iter().for_each(|h| syscmd(h, SC_CLOSE)),
            Act::BringAll => {
                for h in siblings().into_iter().rev() {
                    super::bring_to_front(h);
                }
            }
        }
    }
}
