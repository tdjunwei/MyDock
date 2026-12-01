//! Our own taskbar: one bar per monitor, registered as an AppBar so maximized windows stop
//! above it. Built from Windows.UI.Composition visuals (real acrylic via HostBackdropBrush,
//! GPU-animated macOS-style magnification). Work happens only on events: window list /
//! focus changes, mouse movement over the bar and a once-a-minute clock tick.

mod ime;
mod jumplist;
mod panel;
mod system;
mod tasks;
mod tray;

use std::collections::HashMap;
use std::rc::Rc;

use windows::core::{w, Error, Result, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::{D2D1_COLOR_F, D2D_RECT_F};
use windows::Win32::Graphics::Direct2D::{D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, D2D1_ROUNDED_RECT};
use windows::Win32::Graphics::DirectWrite::{DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_MEASURING_MODE_NATURAL};
use windows::Win32::Graphics::Gdi::{DeleteObject, MonitorFromRect, HBITMAP, MONITOR_DEFAULTTONEAREST};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::ABN_FULLSCREENAPP;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::UI::Composition::CompositionDrawingSurface;

use crate::config::{BarConfig, BarStyle};
use crate::gfx::Gfx;
use crate::util::log;
use crate::comp::{self, Comp};
use panel::Panel;

pub use system::{autohide as system_autohide, restore as restore_system_taskbar};
pub use tray::{click as tray_click, explorer_tray, with_icons as with_tray_icons, Button as TrayButton};

const CLASS: PCWSTR = w!("MyDock.Bar");
pub(crate) const WM_APPBAR: u32 = WM_APP + 10;
const WM_MOUSELEAVE: u32 = 0x02A3;
const TIMER_CLOCK: usize = 1;
const TIMER_COLLAPSE: usize = 2;
const TIMER_REHIDE: usize = 3;
const TIMER_TRAY: usize = 4; // coalesces bursts of tray changes
const TIMER_IME: usize = 5;
/// Posted by the tray host when icons changed.
const WM_TRAY_CHANGED: u32 = WM_APP + 11;
/// Icon surfaces are rendered once at this size; plenty for 36 DIP × 150% DPI × 1.8 zoom.
const ICON_PX: f32 = 160.0;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Hit {
    Start,
    Task(HWND),
    Clock,
    /// Index into the tray icon list.
    TrayIcon(usize),
    /// "^" button: icons not promoted to the taskbar.
    TrayMore,
    /// Network / volume -> Quick Settings.
    Quick,
    /// Input method indicator (中/英).
    Ime,
}

/// What the app should do after the bar handled a message.
pub enum BarResult {
    Unhandled,
    Handled,
    ShowMenu,
    /// Open our start menu above the bar (bar rect in screen coordinates, DPI scale).
    StartMenu(RECT, f32),
    /// Open the tray overflow popup anchored at this screen point.
    TrayOverflow(POINT, f32),
    /// Right-click on a task: its window menu (shown outside the app-state borrow).
    TaskMenu(HWND),
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Settings {
    pub style: BarStyle,
    pub magnify: bool,
    pub magnify_scale: f32,
    pub transparency: f32,
}

impl Settings {
    pub fn look(&self) -> crate::comp::Look {
        crate::comp::Look { style: self.style, transparency: self.transparency }
    }
}

impl From<&BarConfig> for Settings {
    fn from(c: &BarConfig) -> Self {
        Self {
            style: c.style,
            magnify: c.magnify,
            magnify_scale: c.magnify_scale.clamp(1.0, 3.0),
            transparency: c.transparency.clamp(0.0, 1.0),
        }
    }
}

pub struct Bars {
    hinstance: HINSTANCE,
    gfx: Rc<Gfx>,
    comp: Rc<Comp>,
    settings: Settings,
    panels: Vec<Panel>,
    tasks: Vec<HWND>,
    surfaces: HashMap<isize, Option<CompositionDrawingSurface>>,
    start_surface: Option<CompositionDrawingSurface>,
    last_foreground: HWND,
    last_iconic: Vec<bool>,
    shell_msg: u32,
    tray: Option<tray::Tray>,
    rehide_ticks: u32,
    /// Bars hidden because a fullscreen app (game, video) is in front on their monitor.
    fullscreen_hidden: Vec<HWND>,
    /// Some of those are shown for now (Win key pressed in a game).
    revealed: bool,
    /// Input method indicator text ("中", "英", "EN"…); empty until known.
    ime: String,
    /// Hovered tray item / clock: (bar window, item), and whether the button is down on it.
    tray_hover: Option<(HWND, Hit)>,
    tray_pressed: bool,
}

impl Bars {
    pub fn new(hinstance: HINSTANCE, gfx: Rc<Gfx>, comp: Rc<Comp>) -> Result<Self> {
        unsafe {
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: hinstance,
                lpszClassName: CLASS,
                hCursor: LoadCursorW(HINSTANCE::default(), IDC_ARROW).unwrap_or_default(),
                ..Default::default()
            };
            if RegisterClassW(&wc) == 0 {
                return Err(Error::from_win32());
            }
            Ok(Self {
                hinstance,
                gfx,
                comp,
                settings: Settings::from(&BarConfig::default()),
                panels: Vec::new(),
                tasks: Vec::new(),
                surfaces: HashMap::new(),
                start_surface: None,
                last_foreground: HWND::default(),
                last_iconic: Vec::new(),
                shell_msg: RegisterWindowMessageW(w!("SHELLHOOK")),
                tray: None,
                rehide_ticks: 0,
                fullscreen_hidden: Vec::new(),
                revealed: false,
                ime: String::new(),
                tray_hover: None,
                tray_pressed: false,
            })
        }
    }

    pub fn is_enabled(&self) -> bool {
        !self.panels.is_empty()
    }

    /// Hide the system taskbar and show ours on every monitor.
    pub fn enable(&mut self, settings: Settings) -> Result<()> {
        self.disable();
        self.settings = settings;
        system::hide();
        for mon in crate::wallpaper::monitors() {
            let scale = unsafe {
                let hmon = MonitorFromRect(&mon, MONITOR_DEFAULTTONEAREST);
                let (mut dx, mut dy) = (96u32, 96u32);
                let _ = GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
                dx as f32 / 96.0
            };
            let panel = Panel::new(&self.comp, &self.gfx, self.hinstance, CLASS, mon, scale, &self.settings)?;
            self.panels.push(panel);
        }
        unsafe {
            if let Some(first) = self.panels.first() {
                // Window created/destroyed/activated notifications from the shell.
                let _ = RegisterShellHookWindow(first.hwnd);
                crate::launch::allow_messages(first.hwnd, &[self.shell_msg]);
            }
        }
        self.tasks.clear();
        if let Some(first) = self.panels.first() {
            match tray::Tray::new(self.hinstance, first.hwnd, WM_TRAY_CHANGED) {
                Ok(t) => self.tray = Some(t),
                Err(e) => log!("tray host failed: {e}"),
            }
            // Explorer may re-show its taskbar right after auto-hide is switched on.
            self.rehide_ticks = 6;
            unsafe {
                SetTimer(first.hwnd, TIMER_REHIDE, 500, None);
            }
        }
        self.draw_trays();
        self.refresh(true);
        self.schedule_clock();
        log!("bar enabled on {} monitor(s)", self.panels.len());
        Ok(())
    }

    /// Remove our bars. The caller restores the system taskbar.
    pub fn disable(&mut self) {
        self.tray = None;
        for mut p in self.panels.drain(..) {
            unsafe {
                let _ = DeregisterShellHookWindow(p.hwnd);
            }
            p.destroy();
        }
        self.surfaces.clear();
    }

    /// Apply new settings; window geometry changes (magnification) need a rebuild.
    pub fn update_settings(&mut self, settings: Settings) {
        // Only a new magnification size needs new windows (their headroom); switching it on or
        // off just re-lays out the icons in place.
        let rebuild = settings.magnify_scale != self.settings.magnify_scale;
        let magnify_changed = settings.magnify != self.settings.magnify;
        self.settings = settings;
        if !self.is_enabled() {
            return;
        }
        if rebuild {
            if let Err(e) = self.enable(settings) {
                log!("bar rebuild failed: {e}");
            }
            return;
        }
        if magnify_changed {
            for i in 0..self.panels.len() {
                let p = &mut self.panels[i];
                p.mouse_x = None;
                p.hover_icon = None;
                p.pressed_icon = false;
                p.set_hover(None, false);
                p.set_expanded(false);
                self.layout(i);
            }
        }
        for p in &mut self.panels {
            let _ = p.apply_look(settings.look());
        }
    }

    /// Re-hide the system taskbar if Explorer brought it back.
    pub fn keep_system_hidden(&self) {
        if !self.is_enabled() {
            return;
        }
        if system::any_visible() {
            system::hide();
        }
        if let Some(t) = &self.tray {
            t.keep_on_top();
        }
    }

    pub fn look(&self) -> crate::comp::Look {
        self.settings.look()
    }

    /// The bar on the monitor under the mouse: (bar rect in screen coordinates, DPI scale).
    pub fn bar_at_cursor(&self) -> Option<(RECT, f32)> {
        let mut pt = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut pt);
        }
        let rects: Vec<(RECT, f32)> = self.panels.iter().map(|p| (p.screen_rect(), p.s)).collect();
        rects.iter().find(|(r, _)| pt.x >= r.left && pt.x < r.right).or(rects.first()).copied()
    }

    /// Lay out and draw the notification area on every bar.
    fn draw_trays(&mut self) {
        let (inline, overflow) = tray_partition();
        let ime = self.ime.clone();
        let Bars { comp, gfx, panels, .. } = self;
        for p in panels.iter_mut() {
            let s = p.s;
            let cell = (panel::TRAY_CELL * s).round();
            let quick_w = cell * 2.0;
            let more = !overflow.is_empty();
            let ime_w = if ime.is_empty() { 0.0 } else { cell };
            let w = if more { cell } else { 0.0 } + inline.len() as f32 * cell + ime_w + quick_w;
            let right = p.tray_right();
            let left = right - w;
            let (top, bottom) = (p.extra, p.extra + p.bar_h);

            let mut slots = Vec::new();
            let mut x = left;
            if more {
                slots.push((D2D_RECT_F { left: x, top, right: x + cell, bottom }, Hit::TrayMore));
                x += cell;
            }
            for &idx in &inline {
                slots.push((D2D_RECT_F { left: x, top, right: x + cell, bottom }, Hit::TrayIcon(idx)));
                x += cell;
            }
            if ime_w > 0.0 {
                slots.push((D2D_RECT_F { left: x, top, right: x + ime_w, bottom }, Hit::Ime));
                x += ime_w;
            }
            slots.push((D2D_RECT_F { left: x, top, right: x + quick_w, bottom }, Hit::Quick));

            let text = p.text_color(0.9);
            let bar_h = p.bar_h;
            let result = tray::with_icons(|icons| {
                p.set_tray(comp, w, |dc| unsafe {
                    let Ok(brush) = dc.CreateSolidColorBrush(&text, None) else { return };
                    let Ok(shade) = dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.35 }, None) else { return };
                    let glyphs = panel::glyph_format(gfx, 14.0 * s);
                    let glyph = |ch: &str, x: f32, cw: f32| {
                        if let Some(f) = &glyphs {
                            let t: Vec<u16> = ch.encode_utf16().collect();
                            let r = D2D_RECT_F { left: x, top: 0.0, right: x + cw, bottom: bar_h };
                            let d = D2D_RECT_F { top: r.top + s, bottom: r.bottom + s, ..r };
                            dc.DrawText(&t, f, &d, &shade, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
                            dc.DrawText(&t, f, &r, &brush, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
                        }
                    };
                    let mut x = 0.0;
                    if more {
                        glyph("\u{E70E}", x, cell);
                        x += cell;
                    }
                    let size = (18.0 * s).round();
                    for &idx in &inline {
                        if let Some(icon) = icons.get(idx) {
                            if let Ok(bmp) = gfx.icon_bitmap(dc, icon.icon) {
                                let r = D2D_RECT_F {
                                    left: x + (cell - size) / 2.0,
                                    top: (bar_h - size) / 2.0,
                                    right: x + (cell + size) / 2.0,
                                    bottom: (bar_h + size) / 2.0,
                                };
                                dc.DrawBitmap(&bmp, Some(&r), 1.0, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, None, None);
                            }
                        }
                        x += cell;
                    }
                    if ime_w > 0.0 {
                        if let Some(f) = panel::text_format(gfx, 13.0 * s, DWRITE_FONT_WEIGHT_SEMI_BOLD) {
                            let t: Vec<u16> = ime.encode_utf16().collect();
                            let r = D2D_RECT_F { left: x, top: 0.0, right: x + ime_w, bottom: bar_h };
                            let d = D2D_RECT_F { top: r.top + s, bottom: r.bottom + s, ..r };
                            dc.DrawText(&t, &f, &d, &shade, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
                            dc.DrawText(&t, &f, &r, &brush, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
                        }
                        x += ime_w;
                    }
                    glyph("\u{E701}", x, cell); // network
                    glyph("\u{E767}", x + cell, cell); // volume
                })
            });
            if let Err(e) = result {
                log!("tray draw failed: {e}");
            }
            if let Err(e) = p.set_tray_capsule(comp, left) {
                log!("tray capsule failed: {e}");
            }
            // Apps ask where their icon is (Shell_NotifyIconGetRect) to place their menus;
            // answer with the primary monitor's bar (whose top-left is the screen origin).
            let bar = p.screen_rect();
            let origin = POINT { x: bar.left, y: bar.top - p.extra as i32 };
            if bar.left == 0 {
                let screen = |r: &D2D_RECT_F| RECT {
                    left: origin.x + r.left as i32,
                    top: origin.y + r.top as i32,
                    right: origin.x + r.right as i32,
                    bottom: origin.y + r.bottom as i32,
                };
                let icons: Vec<(usize, RECT)> =
                    slots.iter().filter_map(|(r, h)| if let Hit::TrayIcon(i) = h { Some((*i, screen(r))) } else { None }).collect();
                // Hidden (overflow) icons point at the "^" button, like Explorer.
                let fallback = slots.first().map(|(r, _)| screen(r)).unwrap_or_default();
                tray::set_rects(icons, fallback);
            }
            p.tray_slots = slots;
        }
        for i in 0..self.panels.len() {
            self.layout(i);
        }
    }

    /// Re-scan windows (keeping existing button order); update visuals only on change.
    pub fn refresh(&mut self, force: bool) {
        if !self.is_enabled() {
            return;
        }
        let ours: Vec<HWND> = self.panels.iter().map(|p| p.hwnd).collect();
        let now: Vec<HWND> = tasks::enumerate().into_iter().filter(|h| !ours.contains(h)).collect();
        let mut list: Vec<HWND> = self.tasks.iter().copied().filter(|h| now.contains(h)).collect();
        for h in now.iter().rev() {
            if !list.contains(h) {
                list.push(*h);
            }
        }
        let foreground = foreground_task(&list);
        // Shell notifications fire constantly (title changes, flashing); only update when
        // something we actually show has changed.
        let iconic: Vec<bool> = list.iter().map(|&h| unsafe { IsIconic(h).as_bool() }).collect();
        if !force && list == self.tasks && foreground == self.last_foreground && iconic == self.last_iconic {
            return;
        }
        self.last_iconic = iconic;
        let list_changed = list != self.tasks;
        if list_changed {
            self.surfaces.retain(|k, _| list.iter().any(|h| h.0 as isize == *k));
            self.tasks = list;
        }
        self.last_foreground = foreground;

        let mut hits = vec![Hit::Start];
        hits.extend(self.tasks.iter().map(|h| Hit::Task(*h)));
        for i in 0..self.panels.len() {
            if list_changed || force {
                let Bars { comp, gfx, surfaces, start_surface, panels, .. } = self;
                let mut surface_for = |hit: Hit| icon_surface(comp, gfx, surfaces, start_surface, hit);
                if let Err(e) = panels[i].set_items(comp, &hits, &mut surface_for) {
                    log!("set_items failed: {e}");
                }
            }
            self.layout(i);
        }
    }

    fn layout(&mut self, i: usize) {
        let Bars { comp, panels, settings, last_foreground, .. } = self;
        if let Err(e) = panels[i].layout(comp, settings, *last_foreground) {
            log!("layout failed: {e}");
        }
    }

    /// The clock shows seconds: tick just after each second boundary.
    fn schedule_clock(&self) {
        let Some(first) = self.panels.first() else { return };
        unsafe {
            let st = GetLocalTime();
            let ms = 1000 - st.wMilliseconds as u32 + 15;
            SetTimer(first.hwnd, TIMER_CLOCK, ms, None);
        }
    }

    /// Re-read the input method state; redraw the tray if it changed.
    pub fn update_ime(&mut self) {
        if let Some(state) = ime::state() {
            if state != self.ime {
                self.ime = state;
                self.draw_trays();
            }
        }
    }

    /// Check the input method shortly (after a toggle key / focus change).
    pub fn schedule_ime(&self) {
        if let Some(p) = self.panels.first() {
            unsafe {
                SetTimer(p.hwnd, TIMER_IME, 80, None);
            }
        }
    }

    /// Show bars that a fullscreen app hid (Win key pressed in a game), on top of everything,
    /// like the Windows taskbar does.
    pub fn reveal(&mut self) {
        if self.fullscreen_hidden.is_empty() {
            return;
        }
        self.revealed = true;
        for &h in &self.fullscreen_hidden {
            unsafe {
                let _ = ShowWindow(h, SW_SHOWNA);
                let _ = SetWindowPos(h, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
            }
        }
    }

    /// Hide the bar on a monitor whose foreground window fills it (fullscreen or borderless
    /// fullscreen game / video), show it again otherwise. Runs on foreground changes and once
    /// a second (a window can go fullscreen without a focus change). The shell's own
    /// ABN_FULLSCREENAPP is not sent for every borderless window, so we don't rely on it alone.
    pub fn check_fullscreen(&mut self) {
        unsafe {
            let fg = GetForegroundWindow();
            if fg.0.is_null() {
                return;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(fg, Some(&mut pid));
            if pid == windows::Win32::System::Threading::GetCurrentProcessId() {
                // Our own popup (e.g. the start menu opened with Win in a game): keep as is.
                return;
            }
            let full = fullscreen_monitor(fg);
            for p in &self.panels {
                let monitor = windows::Win32::Graphics::Gdi::MonitorFromWindow(p.hwnd, windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTONEAREST);
                let cover = full.is_some_and(|m| m == monitor);
                let hidden = self.fullscreen_hidden.contains(&p.hwnd);
                if cover && (!hidden || self.revealed) {
                    let _ = ShowWindow(p.hwnd, SW_HIDE);
                    if !hidden {
                        self.fullscreen_hidden.push(p.hwnd);
                    }
                } else if !cover && hidden {
                    let _ = ShowWindow(p.hwnd, SW_SHOWNA);
                    self.fullscreen_hidden.retain(|h| *h != p.hwnd);
                }
            }
            self.revealed = false;
        }
    }

    /// Handle a message for one of our bar windows.
    pub fn handle(&mut self, hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> BarResult {
        let Some(i) = self.panels.iter().position(|p| p.hwnd == hwnd) else {
            return BarResult::Unhandled;
        };
        let pos = || ((lp.0 & 0xFFFF) as i16 as f32, ((lp.0 >> 16) & 0xFFFF) as i16 as f32);
        unsafe {
            match msg {
                WM_MOUSEMOVE => {
                    {
                        let (x, y) = pos();
                        let p = &self.panels[i];
                        let hit = p.hit(x, y).filter(|h| matches!(h, Hit::TrayIcon(_) | Hit::TrayMore | Hit::Quick | Hit::Ime | Hit::Clock));
                        let hover = hit.map(|h| (hwnd, h));
                        if hover != self.tray_hover {
                            self.tray_hover = hover;
                            self.tray_pressed = false;
                            p.set_hover(hit.and_then(|h| p.slot_rect(h)), false);
                        }
                    }
                    let magnify = self.settings.magnify;
                    let p = &mut self.panels[i];
                    if !p.tracking_mouse {
                        let mut tme = TRACKMOUSEEVENT {
                            cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                            dwFlags: TME_LEAVE,
                            hwndTrack: hwnd,
                            dwHoverTime: 0,
                        };
                        let _ = TrackMouseEvent(&mut tme);
                        p.tracking_mouse = true;
                    }
                    // The dock item under the mouse (highlight + lift without magnification).
                    {
                        let (x, y) = pos();
                        let hit = p.hit(x, y);
                        let idx = hit.and_then(|h| p.items.iter().position(|it| it.hit == h));
                        if idx != p.hover_icon {
                            p.hover_icon = idx;
                            p.pressed_icon = false;
                            if !magnify {
                                match hit.filter(|_| idx.is_some()) {
                                    Some(h) => p.set_hover(p.slot_rect(h), false),
                                    None if self.tray_hover.is_none() => p.set_hover(None, false),
                                    None => {}
                                }
                                self.layout(i);
                            }
                        }
                    }
                    let p = &mut self.panels[i];
                    if magnify {
                        let (x, y) = pos();
                        let _ = KillTimer(hwnd, TIMER_COLLAPSE);
                        if !p.expanded {
                            p.set_expanded(true);
                        }
                        // Above the (magnified) icons, or beside the dock (tray, clock),
                        // counts as leaving the dock.
                        let (dl, dr) = p.dock_range();
                        let inside = y >= p.icons_top() - 4.0 * p.s && x >= dl && x <= dr;
                        let new_x = inside.then_some(x);
                        if new_x != p.mouse_x {
                            p.mouse_x = new_x;
                            if new_x.is_none() {
                                SetTimer(hwnd, TIMER_COLLAPSE, 220, None);
                            }
                            self.layout(i);
                        }
                    }
                    BarResult::Handled
                }
                WM_MOUSELEAVE => {
                    self.tray_hover = None;
                    self.tray_pressed = false;
                    self.panels[i].set_hover(None, false);
                    let p = &mut self.panels[i];
                    p.tracking_mouse = false;
                    if p.hover_icon.take().is_some() {
                        p.pressed_icon = false;
                        self.layout(i);
                    }
                    let p = &mut self.panels[i];
                    if p.mouse_x.take().is_some() {
                        self.layout(i);
                    }
                    // Shrink the click region once the icons have animated back down.
                    SetTimer(hwnd, TIMER_COLLAPSE, 220, None);
                    BarResult::Handled
                }
                WM_LBUTTONDOWN | WM_RBUTTONDOWN if self.panels[i].hover_icon.is_some() => {
                    // Press feedback on a dock icon.
                    let p = &mut self.panels[i];
                    p.pressed_icon = true;
                    if !self.settings.magnify {
                        if let Some(h) = p.hover_icon.and_then(|k| p.items.get(k)).map(|it| it.hit) {
                            p.set_hover(p.slot_rect(h), true);
                        }
                    }
                    self.layout(i);
                    BarResult::Handled
                }
                WM_LBUTTONDOWN | WM_RBUTTONDOWN => {
                    if let Some((h, hit)) = self.tray_hover.filter(|(h, _)| *h == hwnd) {
                        let _ = h;
                        self.tray_pressed = true;
                        let p = &self.panels[i];
                        p.set_hover(p.slot_rect(hit), true);
                    }
                    BarResult::Handled
                }
                WM_LBUTTONUP | WM_RBUTTONUP if self.panels[i].pressed_icon => {
                    let p = &mut self.panels[i];
                    p.pressed_icon = false;
                    if !self.settings.magnify {
                        if let Some(h) = p.hover_icon.and_then(|k| p.items.get(k)).map(|it| it.hit) {
                            p.set_hover(p.slot_rect(h), false);
                        }
                    }
                    self.layout(i);
                    // Then the click itself, as usual.
                    self.handle(hwnd, msg, wp, lp)
                }
                WM_LBUTTONUP => {
                    if self.tray_pressed {
                        self.tray_pressed = false;
                        if let Some((_, hit)) = self.tray_hover {
                            let p = &self.panels[i];
                            p.set_hover(p.slot_rect(hit), false);
                        }
                    }
                    let (x, y) = pos();
                    let p = &self.panels[i];
                    match p.hit(x, y) {
                        Some(Hit::Start) => return BarResult::StartMenu(p.screen_rect(), p.s),
                        Some(Hit::Task(t)) => activate(t, foreground_task(&self.tasks)),
                        Some(Hit::Clock) => send_keys(&[VK_LWIN, VIRTUAL_KEY(b'N' as u16)]),
                        Some(Hit::TrayIcon(idx)) => tray::click(hwnd, idx, tray::Button::Left, p.anchor(x)),
                        Some(Hit::TrayMore) => return BarResult::TrayOverflow(p.anchor(x), p.s),
                        Some(Hit::Quick) => send_keys(&[VK_LWIN, VIRTUAL_KEY(b'A' as u16)]),
                        // Shift toggles 中/英 in Chinese IMEs (sent to the focused app).
                        Some(Hit::Ime) => {
                            send_keys(&[VK_SHIFT]);
                            SetTimer(hwnd, TIMER_IME, 120, None);
                        }
                        None => {}
                    }
                    BarResult::Handled
                }
                WM_RBUTTONUP => {
                    if self.tray_pressed {
                        self.tray_pressed = false;
                        if let Some((_, hit)) = self.tray_hover {
                            let p = &self.panels[i];
                            p.set_hover(p.slot_rect(hit), false);
                        }
                    }
                    let (x, y) = pos();
                    let p = &self.panels[i];
                    match p.hit(x, y) {
                        Some(Hit::TrayIcon(idx)) => {
                            tray::click(hwnd, idx, tray::Button::Right, p.anchor(x));
                            BarResult::Handled
                        }
                        Some(Hit::Task(t)) => BarResult::TaskMenu(t),
                        // Input method switcher, as on Windows.
                        Some(Hit::Ime) => {
                            send_keys(&[VK_LWIN, VK_SPACE]);
                            SetTimer(hwnd, TIMER_IME, 400, None);
                            BarResult::Handled
                        }
                        // Like Windows: right-click Start = the Win+X menu.
                        Some(Hit::Start) => {
                            send_keys(&[VK_LWIN, VIRTUAL_KEY(b'X' as u16)]);
                            BarResult::Handled
                        }
                        _ => BarResult::ShowMenu,
                    }
                }
                WM_TRAY_CHANGED => {
                    SetTimer(hwnd, TIMER_TRAY, 250, None);
                    BarResult::Handled
                }
                WM_TIMER if wp.0 == TIMER_TRAY => {
                    let _ = KillTimer(hwnd, TIMER_TRAY);
                    self.draw_trays();
                    BarResult::Handled
                }
                WM_TIMER if wp.0 == TIMER_REHIDE => {
                    self.keep_system_hidden();
                    self.rehide_ticks = self.rehide_ticks.saturating_sub(1);
                    if self.rehide_ticks == 0 {
                        let _ = KillTimer(hwnd, TIMER_REHIDE);
                    }
                    BarResult::Handled
                }
                WM_TIMER if wp.0 == TIMER_COLLAPSE => {
                    let _ = KillTimer(hwnd, TIMER_COLLAPSE);
                    let p = &mut self.panels[i];
                    if p.mouse_x.is_none() && p.expanded {
                        p.set_expanded(false);
                    }
                    BarResult::Handled
                }
                WM_TIMER if wp.0 == TIMER_CLOCK => {
                    for p in &self.panels {
                        let _ = p.draw_clock(&self.gfx);
                    }
                    self.schedule_clock();
                    // Cheap fallback for input-method changes we don't get events for.
                    self.update_ime();
                    self.check_fullscreen();
                    BarResult::Handled
                }
                WM_TIMER if wp.0 == TIMER_IME => {
                    let _ = KillTimer(hwnd, TIMER_IME);
                    self.update_ime();
                    BarResult::Handled
                }
                WM_APPBAR => {
                    if wp.0 as u32 == ABN_FULLSCREENAPP {
                        // The shell says a fullscreen app opened/closed on this monitor. Trust a
                        // "fullscreen" (exclusive-mode games may not fill the monitor
                        // geometrically); for "closed", let our own check decide.
                        if lp.0 != 0 && !self.revealed {
                            if !self.fullscreen_hidden.contains(&hwnd) {
                                self.fullscreen_hidden.push(hwnd);
                            }
                            let _ = ShowWindow(hwnd, SW_HIDE);
                        } else if lp.0 == 0 {
                            self.check_fullscreen();
                        }
                    }
                    BarResult::Handled
                }
                m if m == self.shell_msg && m != 0 => {
                    self.refresh(false);
                    BarResult::Handled
                }
                _ => BarResult::Unhandled,
            }
        }
    }
}

/// The (cached) surface showing `hit`'s icon, rendered once at ICON_PX.
fn icon_surface(
    comp: &Comp,
    gfx: &Gfx,
    surfaces: &mut HashMap<isize, Option<CompositionDrawingSurface>>,
    start_surface: &mut Option<CompositionDrawingSurface>,
    hit: Hit,
) -> Option<CompositionDrawingSurface> {
    match hit {
        Hit::Start => {
            if start_surface.is_none() {
                let surface = comp.surface(ICON_PX, ICON_PX).ok()?;
                comp::draw(&surface, |dc| unsafe { draw_start_glyph(dc, ICON_PX) }).ok()?;
                *start_surface = Some(surface);
            }
            start_surface.clone()
        }
        Hit::Task(h) => surfaces
            .entry(h.0 as isize)
            .or_insert_with(|| {
                let surface = comp.surface(ICON_PX, ICON_PX).ok()?;
                let exe = tasks::exe_path(h);
                // Packaged apps: real artwork from the package manifest (Store/UWP windows all
                // belong to ApplicationFrameHost, so those are found via their app id).
                let logo = match &exe {
                    Some(e) if e.to_ascii_lowercase().contains("\\windowsapps\\") => crate::appx::logo_for_exe(e),
                    Some(_) => None,
                    None => tasks::app_id(h).and_then(|id| crate::appx::logo_for_aumid(&id)),
                };
                let app = if exe.is_none() { tasks::app_id(h) } else { None };
                // Same icon pipeline as the start menu and desktop boxes: the real icon (not the
                // shell's framed thumbnail), trimmed and scaled to fill the tile.
                let decoded = |source: crate::iconloader::Source| unsafe {
                    crate::iconloader::pixels(&gfx.wic, &source, ICON_PX as u32).ok().and_then(|px| gfx.bitmap_from_pixels(&px, ICON_PX as u32, ICON_PX as u32))
                };
                let exe_icon = if logo.is_none() { exe.clone().and_then(|p| decoded(crate::iconloader::Source::Shell(p))) } else { None };
                let app_icon = if logo.is_none() && exe_icon.is_none() {
                    app.as_deref().and_then(|id| decoded(crate::iconloader::Source::Package(id.to_string())))
                } else {
                    None
                };
                comp::draw(&surface, |dc| unsafe {
                    // Package logo, then the real icon, then the window's own icon.
                    let bmp = logo
                        .as_deref()
                        .and_then(|p| gfx.file_image(dc, p))
                        .or(exe_icon)
                        .or(app_icon)
                        .or_else(|| tasks::window_icon(h).and_then(|i| gfx.icon_bitmap(dc, i.handle).ok()));
                    if let Some(bmp) = bmp {
                        let m = ICON_PX * 0.07;
                        let r = D2D_RECT_F { left: m, top: m, right: ICON_PX - m, bottom: ICON_PX - m };
                        dc.DrawBitmap(&bmp, Some(&r), 1.0, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, None, None);
                    }
                })
                .ok()?;
                Some(surface)
            })
            .clone(),
        _ => None,
    }
}

/// Four rounded squares on a soft tile, sized like an app icon.
unsafe fn draw_start_glyph(dc: &windows::Win32::Graphics::Direct2D::ID2D1DeviceContext, size: f32) {
    let rr = |x: f32, y: f32, w: f32, r: f32| D2D1_ROUNDED_RECT {
        rect: D2D_RECT_F { left: x, top: y, right: x + w, bottom: y + w },
        radiusX: r,
        radiusY: r,
    };
    if let Ok(tile) = dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 0.12 }, None) {
        dc.FillRoundedRectangle(&rr(size * 0.06, size * 0.06, size * 0.88, size * 0.22), &tile);
    }
    let Ok(b) = dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 0.38, g: 0.75, b: 1.0, a: 1.0 }, None) else { return };
    let cell = size * 0.24;
    let gap = size * 0.05;
    let x0 = (size - (cell * 2.0 + gap)) / 2.0;
    for (cx, cy) in [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
        dc.FillRoundedRectangle(&rr(x0 + cx * (cell + gap), x0 + cy * (cell + gap), cell, size * 0.04), &b);
    }
}

/// Press and release `keys` (as a chord).
fn send_keys(keys: &[VIRTUAL_KEY]) {
    let key = |vk: VIRTUAL_KEY, up: bool| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                dwFlags: if up { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) },
                ..Default::default()
            },
        },
    };
    let mut inputs: Vec<INPUT> = keys.iter().map(|k| key(*k, false)).collect();
    inputs.extend(keys.iter().rev().map(|k| key(*k, true)));
    unsafe {
        SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
    }
}

/// Taskbar button click: focus the window, or minimize it if it already has focus.
/// The taskbar window that "owns" the foreground: the foreground window itself, its root
/// owner, or (for apps whose active window is a separate host, e.g. Electron/Chromium) a
/// task window of the same process.
fn foreground_task(tasks: &[HWND]) -> HWND {
    unsafe {
        let fg = GetForegroundWindow();
        if tasks.contains(&fg) {
            return fg;
        }
        let root = GetAncestor(fg, GA_ROOTOWNER);
        if tasks.contains(&root) {
            return root;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(fg, Some(&mut pid));
        tasks
            .iter()
            .copied()
            .find(|&t| {
                let mut p = 0u32;
                GetWindowThreadProcessId(t, Some(&mut p));
                pid != 0 && p == pid
            })
            .unwrap_or(fg)
    }
}

/// Right-click menu of a task button, laid out like Windows': the app's jump list (custom
/// categories, Recent / Frequent, Tasks), then the app itself (opens a new window) and
/// "关闭窗口". Shift+right-click gives the window menu (restore / minimize / maximize), as on
/// Windows. WM_SYSCOMMAND is used because it also reaches windows of elevated apps.
pub fn task_menu(owner: HWND, task: HWND) {
    if unsafe { GetKeyState(VK_SHIFT.0 as i32) } < 0 {
        window_menu(owner, task);
        return;
    }
    const NEW: usize = 1;
    const CLOSE: usize = 2;
    const ENTRY_BASE: usize = 100;
    let app_id = jumplist::app_id(task);
    let sections = app_id.as_deref().map(jumplist::load).unwrap_or_default();
    let name = app_id
        .as_deref()
        .and_then(jumplist::app_name)
        .or_else(|| tasks::exe_path(task).and_then(|p| std::path::Path::new(&p).file_stem().map(|s| s.to_string_lossy().into_owned())))
        .unwrap_or_else(|| crate::i18n::tr("打开新窗口").to_string());
    let mut targets = Vec::new();
    let mut bitmaps = Vec::new();
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let set_bitmap = |id: usize, bmp: Option<HBITMAP>, bitmaps: &mut Vec<HBITMAP>| {
            if let Some(b) = bmp {
                let info = MENUITEMINFOW {
                    cbSize: std::mem::size_of::<MENUITEMINFOW>() as u32,
                    fMask: MIIM_BITMAP,
                    hbmpItem: b,
                    ..Default::default()
                };
                let _ = SetMenuItemInfoW(menu, id as u32, false, &info);
                bitmaps.push(b);
            }
        };
        for section in &sections {
            // Section title, greyed like a header.
            let title = crate::util::wide(&section.name);
            let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, PCWSTR(title.as_ptr()));
            for entry in &section.entries {
                match entry {
                    jumplist::Entry::Separator => {
                        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
                    }
                    jumplist::Entry::Item { title, target } => {
                        let id = ENTRY_BASE + targets.len();
                        let label = crate::util::wide(title.replace('&', "&&"));
                        let _ = AppendMenuW(menu, MF_STRING, id, PCWSTR(label.as_ptr()));
                        set_bitmap(id, jumplist::icon(target), &mut bitmaps);
                        targets.push(target);
                    }
                }
            }
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        }
        let label = crate::util::wide(name.replace('&', "&&"));
        let _ = AppendMenuW(menu, MF_STRING, NEW, PCWSTR(label.as_ptr()));
        let icon_source = app_id.as_deref().map(|id| format!("shell:AppsFolder\\{id}"));
        let app_icon = icon_source
            .as_deref()
            .and_then(jumplist::icon_for_parsing_name)
            .or_else(|| tasks::exe_path(task).as_deref().and_then(jumplist::icon_for_parsing_name));
        set_bitmap(NEW, app_icon, &mut bitmaps);
        let _ = AppendMenuW(menu, MF_STRING, CLOSE, &crate::i18n::h("关闭窗口"));

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(owner);
        // Right-clicking the app entry opens the system menu (Pin to Start, Properties…), as on
        // Windows; so no TPM_RIGHTBUTTON here (it would make right-click choose the item).
        let shell_name = app_id
            .as_deref()
            .map(|id| format!("shell:AppsFolder\\{id}"))
            .filter(|n| jumplist::icon_for_parsing_name(n).map(|b| { let _ = DeleteObject(b); }).is_some())
            .or_else(|| tasks::exe_path(task));
        APP_MENU.with(|m| *m.borrow_mut() = shell_name.map(|n| (menu, NEW, n)));
        let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_BOTTOMALIGN | TPM_CENTERALIGN, pt.x, pt.y, 0, owner, None);
        APP_MENU.with(|m| *m.borrow_mut() = None);
        let _ = DestroyMenu(menu);
        for b in bitmaps {
            let _ = DeleteObject(b);
        }
        let _ = PostMessageW(owner, WM_NULL, WPARAM(0), LPARAM(0));
        match cmd.0 as usize {
            NEW => launch_new(task),
            CLOSE => {
                let _ = PostMessageW(task, WM_SYSCOMMAND, WPARAM(SC_CLOSE as usize), LPARAM(0));
            }
            c if c >= ENTRY_BASE => {
                if let Some(t) = targets.get(c - ENTRY_BASE) {
                    jumplist::invoke(t);
                }
            }
            _ => {}
        }
    }
}

thread_local! {
    /// While a task menu is open: (menu, id of the app entry, its shell parsing name).
    static APP_MENU: std::cell::RefCell<Option<(HMENU, usize, String)>> = const { std::cell::RefCell::new(None) };
}

/// WM_MENURBUTTONUP on the app entry of an open task menu: show the system menu for the app.
fn app_item_right_click(owner: HWND, wp: WPARAM, lp: LPARAM) -> bool {
    let Some((menu, id, name)) = APP_MENU.with(|m| m.borrow().clone()) else { return false };
    unsafe {
        if lp.0 != menu.0 as isize || GetMenuItemID(menu, wp.0 as i32) != id as u32 {
            return false;
        }
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        use crate::shellmenu::Choice;
        let pinned = crate::app::is_start_pinned(&name);
        match crate::shellmenu::show_pins(owner, &name, pt, true, pinned) {
            Choice::Nothing => {}
            choice => {
                match &choice {
                    Choice::UnpinOwn => crate::app::post_start_pin(&name, false),
                    Choice::Verb(v) if v.eq_ignore_ascii_case("pintostartscreen") => crate::app::post_start_pin(&name, true),
                    Choice::Verb(v) if v.eq_ignore_ascii_case("unpinfromstart") => crate::app::post_start_pin(&name, false),
                    _ => {}
                }
                let _ = EndMenu();
            }
        }
    }
    true
}

/// Shift+right-click: the classic window menu.
fn window_menu(owner: HWND, task: HWND) {
    const RESTORE: usize = 2;
    const MINIMIZE: usize = 3;
    const MAXIMIZE: usize = 4;
    const CLOSE: usize = 5;
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let iconic = IsIconic(task).as_bool();
        let zoomed = IsZoomed(task).as_bool();
        let flag = |on: bool| if on { MF_STRING } else { MF_STRING | MF_GRAYED };
        let _ = AppendMenuW(menu, flag(iconic || zoomed), RESTORE, &crate::i18n::h("还原"));
        let _ = AppendMenuW(menu, flag(!iconic), MINIMIZE, &crate::i18n::h("最小化"));
        let _ = AppendMenuW(menu, flag(!zoomed), MAXIMIZE, &crate::i18n::h("最大化"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, CLOSE, &crate::i18n::h("关闭窗口"));
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(owner);
        let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN | TPM_CENTERALIGN, pt.x, pt.y, 0, owner, None);
        let _ = DestroyMenu(menu);
        let _ = PostMessageW(owner, WM_NULL, WPARAM(0), LPARAM(0));
        let sys = |sc: u32| {
            let _ = PostMessageW(task, WM_SYSCOMMAND, WPARAM(sc as usize), LPARAM(0));
        };
        match cmd.0 as usize {
            RESTORE => {
                sys(SC_RESTORE);
                let _ = SetForegroundWindow(task);
            }
            MINIMIZE => sys(SC_MINIMIZE),
            MAXIMIZE => {
                sys(SC_MAXIMIZE);
                let _ = SetForegroundWindow(task);
            }
            CLOSE => sys(SC_CLOSE),
            _ => {}
        }
    }
}

/// Start another instance of the app that owns `task` (its exe, or its AUMID for Store apps).
fn launch_new(task: HWND) {
    use windows::Win32::UI::Shell::ShellExecuteW;
    let target = match tasks::exe_path(task) {
        Some(p) if !p.to_ascii_lowercase().contains("\\windowsapps\\") => p,
        _ => match tasks::app_id(task) {
            Some(id) => format!("shell:AppsFolder\\{id}"),
            None => return,
        },
    };
    if crate::launch::unelevated(&target, "", "") {
        return;
    }
    let target = crate::util::wide(&target);
    unsafe {
        let _ = ShellExecuteW(HWND::default(), w!("open"), PCWSTR(target.as_ptr()), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
    }
}

/// The monitor `hwnd` completely fills (a fullscreen / borderless game or video), if any.
/// The desktop and minimized windows don't count.
pub fn fullscreen_monitor(hwnd: HWND) -> Option<windows::Win32::Graphics::Gdi::HMONITOR> {
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONULL};
    unsafe {
        if IsIconic(hwnd).as_bool() || !IsWindowVisible(hwnd).as_bool() {
            return None;
        }
        let mut class = [0u16; 32];
        let n = GetClassNameW(hwnd, &mut class) as usize;
        let class = String::from_utf16_lossy(&class[..n]);
        if class == "Progman" || class == "WorkerW" {
            return None;
        }
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONULL);
        if monitor.is_invalid() {
            return None;
        }
        let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return None;
        }
        let mut r = RECT::default();
        GetWindowRect(hwnd, &mut r).ok()?;
        let m = info.rcMonitor;
        (r.left <= m.left && r.top <= m.top && r.right >= m.right && r.bottom >= m.bottom).then_some(monitor)
    }
}

/// Bring the app with this AppUserModelID (e.g. a media player) to the front. Matches the
/// window's AppID, or the exe file name (players such as Spotify report "Spotify.exe").
/// Returns false if no window matched.
pub fn activate_app(app_id: &str) -> bool {
    struct Search<'a> {
        id: &'a str,
        found: HWND,
    }
    unsafe extern "system" fn each(h: HWND, lp: LPARAM) -> BOOL {
        let search = &mut *(lp.0 as *mut Search);
        if !tasks::is_task(h) {
            return TRUE;
        }
        let id_match = jumplist::app_id(h).is_some_and(|a| a.eq_ignore_ascii_case(search.id));
        let exe_match = tasks::exe_path(h)
            .and_then(|p| std::path::Path::new(&p).file_name().map(|f| f.to_string_lossy().into_owned()))
            .is_some_and(|f| f.eq_ignore_ascii_case(search.id));
        if id_match || exe_match {
            search.found = h;
            return FALSE;
        }
        TRUE
    }
    let mut search = Search { id: app_id, found: HWND::default() };
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut search as *mut Search as isize));
        if search.found.0.is_null() {
            return false;
        }
        if IsIconic(search.found).as_bool() {
            SwitchToThisWindow(search.found, true);
        } else {
            let _ = SetForegroundWindow(search.found);
        }
    }
    true
}

fn activate(hwnd: HWND, foreground: HWND) {
    unsafe {
        if foreground == hwnd && !IsIconic(hwnd).as_bool() {
            // ShowWindowAsync is refused for elevated windows (UIPI); WM_SYSCOMMAND gets through.
            if !ShowWindowAsync(hwnd, SW_MINIMIZE).as_bool() {
                let _ = PostMessageW(hwnd, WM_SYSCOMMAND, WPARAM(SC_MINIMIZE as usize), LPARAM(0));
            }
        } else if IsIconic(hwnd).as_bool() {
            // Restores and activates, also for windows of elevated apps.
            SwitchToThisWindow(hwnd, true);
        } else {
            let _ = SetForegroundWindow(hwnd);
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if let Some(r) = crate::shellmenu::forward(msg, wp, lp) {
        return r;
    }
    if msg == WM_MENURBUTTONUP && app_item_right_click(hwnd, wp, lp) {
        return LRESULT(0);
    }
    match msg {
        WM_PAINT => {
            // Content lives in the composition tree; just validate.
            let _ = windows::Win32::Graphics::Gdi::ValidateRect(hwnd, None);
            LRESULT(0)
        }
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        _ => match crate::app::bar_event(hwnd, msg, wp, lp) {
            Some(r) => r,
            None => DefWindowProcW(hwnd, msg, wp, lp),
        },
    }
}

/// Tray icons split into (shown on the bar, in the "^" overflow), following the user's
/// Settings -> Taskbar -> "Other system tray icons" choices.
pub fn tray_partition() -> (Vec<usize>, Vec<usize>) {
    let promoted = tray::promoted_exes();
    let is_promoted = |exe: &str| promoted.iter().find(|(p, _)| p == exe).map(|(_, on)| *on).unwrap_or(true);
    tray::with_icons(|icons| {
        let visible: Vec<usize> = (0..icons.len()).filter(|&i| !icons[i].hidden && !icons[i].icon.0.is_null()).collect();
        visible.into_iter().partition(|&i| is_promoted(&icons[i].exe))
    })
}
