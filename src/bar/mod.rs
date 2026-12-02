//! Our own taskbar: one bar per monitor, registered as an AppBar so maximized windows stop
//! above it. Built from Windows.UI.Composition visuals (real acrylic via HostBackdropBrush,
//! GPU-animated macOS-style magnification). Work happens only on events: window list /
//! focus changes, mouse movement over the bar and a once-a-minute clock tick.

pub mod batteries;
mod snow;
mod snowcap;
mod fan;
mod ime;
mod jumplist;
pub mod menubar;
pub mod net;
mod panel;
pub mod stacks;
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

use crate::config::{BarConfig, BarStyle, DockPin};
use crate::gfx::Gfx;
use crate::util::log;
use crate::comp::{self, Comp};
use panel::{Drag, Panel};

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
/// Autohide: the mouse left the dock; tuck it away unless it came back.
const TIMER_AUTOHIDE: usize = 6;
/// Autohide: the dock finished sliding down; shrink the window to the edge strip.
const TIMER_TUCKED: usize = 7;
/// Shell hook code: a window flashes for attention (HSHELL_REDRAW | HSHELL_HIGHBIT).
const HSHELL_FLASH: usize = 0x8006;
const HSHELL_WINDOWACTIVATED: usize = 4;
const HSHELL_RUDEAPPACTIVATED: usize = 0x8004;
/// Posted by the tray host when icons changed.
const WM_TRAY_CHANGED: u32 = WM_APP + 11;
/// Re-check the Trash shortly after files were dropped on it.
const TIMER_BIN: usize = 8;
/// Drives the genie effects: drops finished ones, restores the window at the end of one.
const TIMER_GENIE: usize = 9;
/// Resting on an app with several windows: open its window fan.
const TIMER_FAN: usize = 10;
/// While the fan is open: is the pointer still on it (or its icon)?
const TIMER_FAN_WATCH: usize = 11;
/// The fan has folded away: drop its window.
const TIMER_FAN_GONE: usize = 12;
/// Christmas: the dock's snow settling after the pointer ploughed it.
const TIMER_SNOWCAP: usize = 13;
/// Resting on the battery tile: show its hover card; and drop a faded one.
const TIMER_BATTERY_TIP: usize = 14;
const TIMER_BATTERY_TIP_GONE: usize = 15;
/// How many recently quit apps the dock shows.
const RECENTS: usize = 3;
/// Icon surfaces are rendered once at this size; plenty for 36 DIP × 150% DPI × 1.8 zoom.
const ICON_PX: f32 = 160.0;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Hit {
    Start,
    Task(HWND),
    /// A kept app that is not running (key from its id, stable across reordering).
    Pin(u64),
    /// A recently quit app (after the divider; key from its id).
    Recent(u64),
    /// Opens Start's Apps view (all apps by category).
    Apps,
    /// Wireless devices' batteries.
    Batteries,
    /// The Downloads stack.
    Downloads,
    /// The Trash (whether it holds anything: its icon differs).
    Trash(bool),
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
    /// Right-click on a dock item: its menu (shown outside the app-state borrow). The window
    /// (none for a kept app that is not running), the app as a pin, and whether it is kept.
    ItemMenu(Option<HWND>, DockPin, bool),
    /// The kept apps changed (reordered, dragged off): save them.
    PinsChanged,
    /// Click on the Downloads stack: its menu (outside the app-state borrow).
    DownloadsMenu,
    /// The wireless battery tile was clicked: its menu above this point.
    BatteriesMenu(POINT),
    /// Open Start on its Apps view (the dock's bar rectangle and DPI scale).
    AppsView(RECT, f32),
    /// Right-click on the Trash.
    TrashMenu,
    /// A menu of the menu bar (logo, app, File…) at this screen point, for the app window in
    /// front (and its name).
    TopMenu(menubar::TopHit, POINT, HWND, String),
    /// The menu bar's magnifier.
    Spotlight,
    /// The menu bar's Wi-Fi / battery icon: its menu at this screen point.
    WifiMenu(POINT),
    BatteryMenu(POINT),
    /// The menu bar clock: the calendar below this point (DPI scale).
    Calendar(POINT, f32),
    /// The menu bar's switches icon: Control Center below this point (DPI scale).
    ControlCenter(POINT, f32),
    /// The menu bar's AI usage item: its flyout below this point (DPI scale).
    AiUsage(POINT, f32),
}

/// What the user chose in a dock item's menu that the app has to apply.
pub enum MenuChoice {
    Nothing,
    /// Keep in Dock.
    Keep,
    /// Remove from Dock.
    Remove,
    /// Pick a custom icon for the app (its id) / go back to its own.
    ChangeIcon(String),
    ResetIcon(String),
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Settings {
    pub style: BarStyle,
    pub magnify: bool,
    pub magnify_scale: f32,
    pub transparency: f32,
    pub autohide: bool,
    /// The macOS-style menu bar on top (it takes the tray and clock; the dock floats).
    pub menubar: bool,
    /// One dock icon per app (see `BarConfig::group_apps`).
    pub group_apps: bool,
    /// Window fan on hover (see `BarConfig::window_fan`).
    pub window_fan: bool,
    /// The wireless battery tile (see `BarConfig::device_batteries`).
    pub device_batteries: bool,
    /// The Apps icons in the dock and menu bar (see `BarConfig::apps_icon`).
    pub apps_icon: bool,
    /// Christmas theme: 0 = in December, 1 = on, 2 = off; and snow (menu bar and dock).
    pub christmas: u8,
    pub snow: bool,
}

impl Settings {
    /// The Christmas theme shows now (set on, or "December" and it is December).
    pub fn christmas_now(&self) -> bool {
        match self.christmas {
            1 => true,
            2 => false,
            _ => unsafe { windows::Win32::System::SystemInformation::GetLocalTime() }.wMonth == 12,
        }
    }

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
            autohide: c.autohide,
            menubar: c.menubar,
            group_apps: c.group_apps,
            window_fan: c.window_fan,
            device_batteries: c.device_batteries,
            apps_icon: c.apps_icon,
            christmas: match c.christmas.as_str() {
                "on" => 1,
                "off" => 2,
                _ => 0,
            },
            snow: !c.christmas_snow_off,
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
    /// Kept apps, in dock order.
    pins: Vec<DockPin>,
    pin_surfaces: HashMap<u64, Option<CompositionDrawingSurface>>,
    /// The dock items after the start button, and the kept app each belongs to.
    hits: Vec<Hit>,
    hit_pins: Vec<Option<usize>>,
    /// When each window last bounced for attention (apps flash repeatedly).
    /// Per window asking for attention: its last bounce, the bounces of this request, and
    /// its last flash (a new request after a quiet spell starts over).
    flashed: HashMap<isize, (Option<std::time::Instant>, u8, std::time::Instant)>,
    /// Windows by when they were last activated, most recent first (for the app switcher).
    recent: Vec<isize>,
    /// Recently quit apps, most recent first (the dock shows those not kept or running).
    recents: Vec<DockPin>,
    recents_dirty: bool,
    /// Each window's app as a pin, noted while it is open (gone once it closes).
    window_pins: HashMap<isize, Option<DockPin>>,
    /// The Trash's state and when it was last checked.
    bin_full: bool,
    bin_checked: Option<std::time::Instant>,
    /// The items after the apps, as last shown.
    last_extras: Vec<Hit>,
    /// Snapshots of windows minimized from the dock (to genie them back out), and small
    /// sharp pictures of them for the window fan.
    snaps: HashMap<isize, crate::genie::Snapshot>,
    previews: HashMap<isize, (CompositionDrawingSurface, f32, f32)>,
    /// Running genie effects and when each ends.
    genies: Vec<(crate::genie::Genie, std::time::Instant)>,
    /// Windows to restore once their genie has poured them back out (several cascade).
    pending_restore: Vec<(HWND, std::time::Instant)>,
    /// Each app's windows, keyed by the window its dock icon stands for (the first one seen),
    /// most recently used first; and each window's group key.
    groups: HashMap<isize, Vec<HWND>>,
    leader: HashMap<isize, HWND>,
    /// The window fan above a dock icon, while it is open (or closing), the windows it shows,
    /// the icon it waits to open on, and since when the pointer has been away from it.
    fan: Option<fan::Fan>,
    fan_windows: Vec<HWND>,
    fan_want: Option<HWND>,
    fan_away: Option<std::time::Instant>,
    /// Wireless devices' batteries (see `batteries`), and the tile's picture.
    batteries: Vec<crate::devices::Device>,
    battery_surface: Option<CompositionDrawingSurface>,
    /// The battery tile's hover card, and one fading out.
    battery_tip: Option<batteries::Tip>,
    battery_tip_gone: Option<batteries::Tip>,
    /// Christmas as last applied (lights, snow), and the menu bars' snow.
    christmas: (bool, bool),
    snows: Vec<snow::Snow>,
    /// Windows' own minimize animation, while ours has it switched off.
    system_anim: Option<bool>,
    /// When the last genie action happened (the system animation comes back after that).
    genie_last: Option<std::time::Instant>,
    /// Menu bars on top of each screen (when on).
    tops: Vec<menubar::MenuBar>,
    /// Hovered menu bar item: (bar window, item).
    top_hover: Option<(HWND, menubar::TopHit)>,
    /// The app the menu bar names, and its window the menus act on.
    top_app: (HWND, String),
    /// Custom icons: app id (lowercase) -> image file.
    icons: HashMap<String, String>,
    /// A newer MyDock is out (the menu bar shows a dot).
    update: bool,
    /// AI usage for the menu bar (see `menubar::Status::ai`).
    ai: Option<(f32, Option<f32>)>,
    /// Unread counts shown on window icons (from their titles), as last shown.
    badges: Vec<(Hit, u32)>,
    /// Network state for the menu bar (see `net::net_status`), and when it was read.
    wifi: Option<net::Net>,
    /// Connected, but no way to the internet (see `net::has_internet`).
    no_internet: bool,
    wifi_checked: Option<std::time::Instant>,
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
                pins: Vec::new(),
                pin_surfaces: HashMap::new(),
                hits: Vec::new(),
                hit_pins: Vec::new(),
                flashed: HashMap::new(),
                recent: Vec::new(),
                recents: Vec::new(),
                recents_dirty: false,
                window_pins: HashMap::new(),
                bin_full: false,
                bin_checked: None,
                last_extras: Vec::new(),
                snaps: HashMap::new(),
                previews: HashMap::new(),
                genies: Vec::new(),
                pending_restore: Vec::new(),
                groups: HashMap::new(),
                leader: HashMap::new(),
                fan: None,
                fan_windows: Vec::new(),
                fan_want: None,
                fan_away: None,
                batteries: Vec::new(),
                battery_surface: None,
                battery_tip: None,
                battery_tip_gone: None,
                christmas: (false, false),
                snows: Vec::new(),
                system_anim: None,
                genie_last: None,
                tops: Vec::new(),
                top_hover: None,
                top_app: (HWND::default(), String::new()),
                wifi: None,
                no_internet: false,
                wifi_checked: None,
                icons: HashMap::new(),
                badges: Vec::new(),
                update: false,
                ai: None,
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
            if self.settings.menubar {
                match menubar::MenuBar::new(&self.comp, self.hinstance, CLASS, mon, scale) {
                    Ok(top) => self.tops.push(top),
                    Err(e) => log!("menu bar failed: {e}"),
                }
            }
            let panel = Panel::new(&self.comp, &self.gfx, self.hinstance, CLASS, mon, scale, &self.settings)?;
            stacks::register(panel.hwnd);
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
        self.christmas = (false, false);
        self.apply_christmas();
        log!("bar enabled on {} monitor(s)", self.panels.len());
        Ok(())
    }

    /// Remove our bars. The caller restores the system taskbar.
    pub fn disable(&mut self) {
        self.tray = None;
        self.genies.clear();
        self.pending_restore.clear();
        self.fan = None;
        self.snows.clear();
        self.christmas = (false, false);
        if let Some(was) = self.system_anim.take() {
            crate::genie::set_system_animation(was);
        }
        for mut t in self.tops.drain(..) {
            t.destroy();
        }
        self.top_hover = None;
        for mut p in self.panels.drain(..) {
            unsafe {
                let _ = DeregisterShellHookWindow(p.hwnd);
            }
            stacks::revoke(p.hwnd);
            p.destroy();
        }
        self.surfaces.clear();
    }

    /// Apply new settings; window geometry changes (magnification) need a rebuild.
    pub fn update_settings(&mut self, settings: Settings) {
        // Only a new magnification size needs new windows (their headroom); switching it on or
        // off just re-lays out the icons in place.
        let rebuild = settings.magnify_scale != self.settings.magnify_scale || settings.autohide != self.settings.autohide || settings.menubar != self.settings.menubar;
        let magnify_changed = settings.magnify != self.settings.magnify;
        let regroup = settings.group_apps != self.settings.group_apps || settings.device_batteries != self.settings.device_batteries || settings.apps_icon != self.settings.apps_icon;
        self.settings = settings;
        if !settings.window_fan {
            self.close_fan(true);
        }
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
        self.apply_christmas();
        if regroup {
            self.refresh(true);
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
        if !self.tops.is_empty() {
            // The menu bar holds the tray and clock; the dock below just floats.
            for p in self.panels.iter_mut() {
                p.set_floating(true);
            }
            self.draw_tops(true);
            for i in 0..self.panels.len() {
                self.layout(i);
            }
            return;
        }
        for p in self.panels.iter_mut() {
            p.set_floating(false);
        }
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

    /// What the menu bars show right now.
    fn top_status(&self) -> menubar::Status {
        let (inline, overflow) = tray_partition();
        let st = unsafe { GetLocalTime() };
        menubar::Status {
            app: self.top_app.1.clone(),
            ime: self.ime.clone(),
            clock: crate::i18n::menubar_clock(st.wMonth, st.wDay, st.wDayOfWeek, st.wHour, st.wMinute),
            tray: inline,
            more: !overflow.is_empty(),
            battery: battery_status(),
            wifi: self.wifi,
            no_internet: self.no_internet,
            update: self.update,
            ai: self.ai,
            apps: self.settings.apps_icon,
        }
    }

    /// Redraw the menu bars (only what changed, unless `force`), and tell apps where their tray
    /// icons are (on the primary screen's bar).
    fn draw_tops(&mut self, force: bool) {
        if self.tops.is_empty() {
            return;
        }
        // The Wi-Fi signal every few seconds.
        if self.wifi_checked.map_or(true, |t| t.elapsed().as_secs() >= 5) {
            self.wifi_checked = Some(std::time::Instant::now());
            self.wifi = Some(net::net_status());
            self.no_internet = net::has_internet() == Some(false);
        }
        let status = self.top_status();
        let Bars { gfx, tops, .. } = self;
        for t in tops.iter_mut() {
            t.update(gfx, status.clone(), force);
        }
        if let Some(t) = self.tops.iter().find(|t| t.screen_rect().left == 0 && t.screen_rect().top == 0).or(self.tops.first()) {
            let o = t.screen_rect();
            let screen = |r: &D2D_RECT_F| RECT { left: o.left + r.left as i32, top: o.top + r.top as i32, right: o.left + r.right as i32, bottom: o.top + r.bottom as i32 };
            let icons: Vec<(usize, RECT)> = t.slots.iter().filter_map(|(r, h)| if let menubar::TopHit::TrayIcon(i) = h { Some((*i, screen(r))) } else { None }).collect();
            let fallback = t.slot_rect(menubar::TopHit::TrayMore).or_else(|| t.slot_rect(menubar::TopHit::Clock)).map(|r| screen(&r)).unwrap_or_default();
            tray::set_rects(icons, fallback);
        }
    }

    /// The app in front changed: name it in the menu bar (our own windows don't count; the
    /// desktop is named as such).
    fn update_top_app(&mut self) {
        if self.tops.is_empty() {
            return;
        }
        unsafe {
            let fg = GetForegroundWindow();
            if fg.0.is_null() {
                return;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(fg, Some(&mut pid));
            if pid == windows::Win32::System::Threading::GetCurrentProcessId() {
                return;
            }
            let mut class = [0u16; 64];
            let n = GetClassNameW(fg, &mut class) as usize;
            let class = String::from_utf16_lossy(&class[..n]);
            let app = if class == "Progman" || class == "WorkerW" || class == "Shell_TrayWnd" {
                (fg, crate::i18n::tr("桌面").to_string())
            } else {
                let t = foreground_task(&self.tasks);
                let key = app_key(t).unwrap_or_default();
                (t, app_label(t, &key))
            };
            if app != self.top_app {
                self.top_app = app;
                self.draw_tops(false);
            }
        }
    }

    /// New AI usage numbers for the menu bar.
    pub fn set_ai(&mut self, ai: Option<(f32, Option<f32>)>) {
        if self.ai != ai {
            self.ai = ai;
            self.draw_tops(false);
        }
    }

    /// A newer MyDock is out (or not): the dot on the menu bar's logo.
    pub fn set_update(&mut self, available: bool) {
        if self.update != available {
            self.update = available;
            self.draw_tops(true);
        }
    }

    /// The menu of a menu bar item closed: drop its highlight.
    /// The menu titles (logo, app, menus) of the menu bar a menu opened under at `anchor`:
    /// each with its screen rectangle and where its menu opens.
    pub fn menu_titles(&self, anchor: POINT) -> Vec<(menubar::TopHit, RECT, POINT)> {
        let Some(t) = self.tops.iter().find(|t| {
            let r = t.screen_rect();
            anchor.y == r.bottom && anchor.x >= r.left && anchor.x < r.right
        }) else {
            return Vec::new();
        };
        let o = t.screen_rect();
        t.slots
            .iter()
            .filter(|(_, h)| h.is_menu())
            .map(|(r, h)| (*h, RECT { left: o.left + r.left as i32, top: o.top, right: o.left + r.right as i32, bottom: o.bottom }, t.menu_anchor(*h)))
            .collect()
    }

    /// Show `hit` as the open menu's title on the menu bar at `anchor`.
    pub fn top_menu_moved(&mut self, anchor: POINT, hit: menubar::TopHit) {
        for t in &self.tops {
            let r = t.screen_rect();
            let mine = anchor.y == r.bottom && anchor.x >= r.left && anchor.x < r.right;
            t.set_hover(mine.then_some(hit), true);
        }
    }

    pub fn top_menu_closed(&mut self) {
        self.top_hover = None;
        for t in &self.tops {
            t.set_hover(None, false);
        }
    }

    /// Mouse and shell messages for a menu bar.
    fn handle_top(&mut self, k: usize, hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> BarResult {
        use menubar::TopHit;
        let (x, y) = ((lp.0 & 0xFFFF) as i16 as f32, ((lp.0 >> 16) & 0xFFFF) as i16 as f32);
        unsafe {
            match msg {
                WM_MOUSEMOVE => {
                    let t = &mut self.tops[k];
                    if !t.tracking {
                        let mut tme = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                        let _ = TrackMouseEvent(&mut tme);
                        t.tracking = true;
                    }
                    let hit = t.hit(x, y);
                    let hover = hit.map(|h| (hwnd, h));
                    if hover != self.top_hover {
                        self.top_hover = hover;
                        t.set_hover(hit, false);
                    }
                    BarResult::Handled
                }
                WM_MOUSELEAVE => {
                    let t = &mut self.tops[k];
                    t.tracking = false;
                    self.top_hover = None;
                    // An open menu took the mouse: its title stays lit until it closes.
                    if !crate::menu::is_open() {
                        t.set_hover(None, false);
                    }
                    BarResult::Handled
                }
                WM_LBUTTONDOWN => {
                    let t = &self.tops[k];
                    let Some(hit) = t.hit(x, y) else { return BarResult::Handled };
                    t.set_hover(Some(hit), true);
                    if hit.is_menu() {
                        // Menus open on press, like macOS.
                        self.update_top_app();
                        let t = &self.tops[k];
                        return BarResult::TopMenu(hit, t.menu_anchor(hit), self.top_app.0, self.top_app.1.clone());
                    }
                    BarResult::Handled
                }
                WM_LBUTTONUP => {
                    let t = &self.tops[k];
                    let Some(hit) = t.hit(x, y) else { return BarResult::Handled };
                    t.set_hover(Some(hit), false);
                    let anchor = t.flyout_anchor(hit);
                    match hit {
                        TopHit::TrayIcon(idx) => tray::click(hwnd, idx, tray::Button::Left, anchor),
                        TopHit::TrayMore => return BarResult::TrayOverflow(anchor, t.s),
                        TopHit::Ime => {
                            send_keys(&[VK_SHIFT]);
                            if let Some(p) = self.panels.first() {
                                SetTimer(p.hwnd, TIMER_IME, 120, None);
                            }
                        }
                        TopHit::Battery => return BarResult::BatteryMenu(anchor),
                        TopHit::Wifi => {
                            self.wifi_checked = None;
                            return BarResult::WifiMenu(anchor);
                        }
                        TopHit::Spotlight => return BarResult::Spotlight,
                        TopHit::Apps => {
                            // The dock on this menu bar's screen (Start opens above it).
                            let bar = t.screen_rect();
                            let here = |p: &&panel::Panel| {
                                let r = p.screen_rect();
                                let cx = (r.left + r.right) / 2;
                                cx >= bar.left && cx < bar.right
                            };
                            if let Some(p) = self.panels.iter().find(here).or(self.panels.first()) {
                                return BarResult::AppsView(p.screen_rect(), p.s);
                            }
                        }
                        TopHit::Ai => return BarResult::AiUsage(anchor, t.s),
                        TopHit::Control => return BarResult::ControlCenter(anchor, t.s),
                        TopHit::Clock => return BarResult::Calendar(anchor, t.s),
                        _ => {}
                    }
                    BarResult::Handled
                }
                WM_RBUTTONUP => {
                    let t = &self.tops[k];
                    match t.hit(x, y) {
                        Some(TopHit::TrayIcon(idx)) => {
                            tray::click(hwnd, idx, tray::Button::Right, t.flyout_anchor(TopHit::TrayIcon(idx)));
                            BarResult::Handled
                        }
                        Some(TopHit::Ime) => {
                            send_keys(&[VK_LWIN, VK_SPACE]);
                            if let Some(p) = self.panels.first() {
                                SetTimer(p.hwnd, TIMER_IME, 400, None);
                            }
                            BarResult::Handled
                        }
                        Some(h) if h.is_menu() => BarResult::Handled,
                        _ => BarResult::ShowMenu,
                    }
                }
                WM_APPBAR => {
                    self.on_appbar(hwnd, wp, lp);
                    BarResult::Handled
                }
                _ => BarResult::Unhandled,
            }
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
        let badges: Vec<(Hit, u32)> = list.iter().filter_map(|&h| unread_count(h).map(|n| (Hit::Task(h), n))).collect();
        if !force && list == self.tasks && foreground == self.last_foreground && iconic == self.last_iconic && !self.bin_due() && badges == self.badges {
            return;
        }
        let badges_changed = badges != self.badges;
        self.badges = badges;
        self.last_iconic = iconic;
        if list != self.tasks {
            self.note_quits(&list);
            self.surfaces.retain(|k, _| list.iter().any(|h| h.0 as isize == *k));
            self.snaps.retain(|k, _| list.iter().any(|h| h.0 as isize == *k));
            self.previews.retain(|k, _| list.iter().any(|h| h.0 as isize == *k));
            self.flashed.retain(|k, _| list.iter().any(|h| h.0 as isize == *k));
            self.tasks = list;
        }
        let bin_changed = self.check_bin();
        self.last_foreground = foreground;
        self.update_top_app();

        let dock = self.dock_hits();
        if let Some(lead) = self.fan.as_ref().filter(|f| !f.closing).map(|f| f.lead) {
            let mut now = self.group_of(lead);
            now.truncate(fan::MAX_CARDS);
            let mut was = self.fan_windows.clone();
            now.sort_by_key(|h| h.0 as isize);
            was.sort_by_key(|h| h.0 as isize);
            if now != was {
                self.close_fan(false);
            }
        }
        let extras = self.extra_hits();
        let changed = dock != self.hits || bin_changed || extras != self.last_extras;
        self.last_extras = extras.clone();
        self.hits = dock;
        let mut hits = vec![Hit::Start];
        hits.extend(self.hits.iter().copied());
        hits.extend(extras);
        let known: Vec<DockPin> = self.pins.iter().chain(self.recents.iter()).cloned().collect();
        for i in 0..self.panels.len() {
            if changed || force {
                let Bars { comp, gfx, surfaces, start_surface, pin_surfaces, panels, icons, battery_surface, .. } = self;
                let mut surface_for = |hit: Hit| match hit {
                    Hit::Batteries => battery_surface.clone(),
                    _ => icon_surface(comp, gfx, surfaces, start_surface, pin_surfaces, &known, icons, hit),
                };
                if let Err(e) = panels[i].set_items(comp, &hits, &mut surface_for) {
                    log!("set_items failed: {e}");
                }
            }
            if changed || force || badges_changed {
                let shown = self.app_badges();
                let Bars { comp, gfx, panels, .. } = self;
                panels[i].set_badges(comp, gfx, &shown);
            }
            let minimized = self.minimized_apps();
            self.panels[i].minimized = minimized;
            self.layout(i);
        }
    }

    /// New battery levels for the wireless devices: redraw the tile (adding or removing it).
    pub fn set_batteries(&mut self, list: Vec<crate::devices::Device>) {
        if list == self.batteries {
            return;
        }
        let came_or_went = list.is_empty() != self.batteries.is_empty();
        self.batteries = list;
        if self.battery_surface.is_none() {
            self.battery_surface = batteries::surface(&self.comp, ICON_PX);
        }
        if let Some(sf) = &self.battery_surface {
            batteries::draw(&self.gfx, sf, ICON_PX, &self.batteries);
        }
        if came_or_went {
            self.refresh(true);
        }
    }

    /// Fade the battery hover card away.
    fn hide_battery_tip(&mut self, hwnd: HWND) {
        if let Some(tip) = self.battery_tip.take() {
            tip.fade(&self.comp);
            self.battery_tip_gone = Some(tip);
            unsafe {
                SetTimer(hwnd, TIMER_BATTERY_TIP_GONE, 170, None);
            }
        }
    }

    /// The wireless devices last read.
    pub fn batteries(&self) -> &[crate::devices::Device] {
        &self.batteries
    }

    /// Show or take down the Christmas theme as the settings and the date say: fairy-light
    /// dots and snow on the dock, snow in the menu bars (not with Reduce motion).
    pub fn apply_christmas(&mut self) {
        let lights = self.is_enabled() && self.settings.christmas_now();
        let snow = lights && self.settings.snow && !snow::motion_reduced();
        let want = (lights, snow);
        let menubars_changed = self.snows.len() != if snow { self.tops.len() } else { 0 };
        if want == self.christmas && !menubars_changed {
            return;
        }
        self.christmas = want;
        let Bars { comp, panels, .. } = self;
        for p in panels.iter_mut() {
            p.set_christmas(comp, lights, snow);
        }
        self.snows.clear();
        if snow {
            for t in &self.tops {
                if let Some(sn) = snow::Snow::new(&self.comp, t.screen_rect(), t.s) {
                    self.snows.push(sn);
                }
            }
        }
    }

    /// The kept apps, in dock order.
    pub fn pins(&self) -> &[DockPin] {
        &self.pins
    }

    pub fn set_pins(&mut self, pins: Vec<DockPin>) {
        self.pin_surfaces.retain(|k, _| pins.iter().any(|p| pin_key(&p.id) == *k));
        self.pins = pins;
        self.refresh(true);
    }

    /// Click on an app's icon. Its windows in front: they all pour into the icon (the front
    /// one first). All minimized: they pour back out, the front one last so it lands on top.
    /// Otherwise its open windows come to the front together.
    fn click_task(&mut self, i: usize, t: HWND) {
        let group = self.group_of(t);
        let fg = foreground_task(&self.tasks);
        let shown: Vec<HWND> = group.iter().copied().filter(|&h| unsafe { !IsIconic(h).as_bool() }).collect();
        if group.contains(&fg) && !shown.is_empty() {
            self.minimize_all(i, t, &shown);
        } else if shown.is_empty() {
            self.restore_all(i, t, &group);
        } else {
            unsafe {
                // Back to front: the others rise without taking the focus, the front one last.
                for &h in shown.iter().skip(1).rev() {
                    let _ = SetWindowPos(h, HWND_TOP, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
                }
            }
            activate(shown[0], fg);
        }
    }

    /// Pour `windows` (front first) into the icon of `lead`, each with its own genie.
    fn minimize_all(&mut self, i: usize, lead: HWND, windows: &[HWND]) {
        const OUT_MS: u64 = 520;
        const CASCADE_MS: u64 = 70;
        let now = std::time::Instant::now();
        let icon = self.panels[i].icon_screen_rect(Hit::Task(lead));
        // Pictures first, while every window is still on screen.
        let s = self.panels[i].s;
        let mut shots: Vec<(HWND, Option<(crate::genie::Snapshot, RECT)>)> = Vec::with_capacity(windows.len());
        for &h in windows {
            let Some((px, pw, ph, frame)) = icon.and_then(|_| crate::genie::capture_pixels(h)) else {
                shots.push((h, None));
                continue;
            };
            // The fan's card for it while it is minimized, scaled down now while the pixels
            // are at hand (sharper than shrinking the full snapshot later).
            let (cw, ch) = fan::card_size(pw as f32, ph as f32, s);
            match fan::picture(&self.comp, &self.gfx, &px, pw, ph, cw, ch) {
                Some(p) => {
                    self.previews.insert(h.0 as isize, (p, cw, ch));
                }
                None => {
                    self.previews.remove(&(h.0 as isize));
                }
            }
            shots.push((h, crate::genie::snapshot(&self.comp, &self.gfx, h, px, pw, ph).map(|snap| (snap, frame))));
        }
        if shots.iter().any(|(_, s)| s.is_some()) {
            self.system_animation_off();
        }
        // Back ones first: a later effect window lies on top, so the front one is created last.
        for (k, (h, shot)) in shots.into_iter().enumerate().rev() {
            minimize(h);
            let (Some(icon), Some((snap, frame))) = (icon, shot) else { continue };
            let delay = k as u64 * CASCADE_MS;
            if let Some(g) = crate::genie::play(&self.comp, &snap, frame, icon, false, OUT_MS, delay) {
                self.genies.push((g, now + std::time::Duration::from_millis(delay + OUT_MS + 40)));
            }
            if self.snaps.len() >= 16 {
                let drop_key = self.snaps.keys().copied().find(|&k| !windows.iter().any(|w| w.0 as isize == k));
                if let Some(k) = drop_key {
                    self.snaps.remove(&k);
                    self.previews.remove(&k);
                }
            }
            self.snaps.insert(h.0 as isize, snap);
        }
        self.genie_started(i);
    }

    /// Pour minimized `windows` (front first) back out of the icon of `lead`; the back one
    /// starts first and the front one lands last, on top.
    fn restore_all(&mut self, i: usize, lead: HWND, windows: &[HWND]) {
        const BACK_MS: u64 = 420;
        const CASCADE_MS: u64 = 70;
        let now = std::time::Instant::now();
        let icon = self.panels[i].icon_screen_rect(Hit::Task(lead));
        let mut played = false;
        for (k, &h) in windows.iter().rev().enumerate() {
            let delay = k as u64 * CASCADE_MS;
            let frame = crate::genie::restored_frame(h);
            let effect = match (icon, frame, self.snaps.get(&(h.0 as isize))) {
                (Some(icon), Some(frame), Some(snap)) => crate::genie::play(&self.comp, snap, frame, icon, true, BACK_MS, delay),
                _ => None,
            };
            unsafe {
                // The restore happens later, when this click no longer counts: hand the right
                // to come to the front to the app now.
                let mut pid = 0u32;
                GetWindowThreadProcessId(h, Some(&mut pid));
                let _ = windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(pid);
            }
            match effect {
                Some(g) => {
                    // The real window appears just as the effect lands; the effect then stays
                    // a moment longer on top so the swap isn't seen.
                    self.genies.push((g, now + std::time::Duration::from_millis(delay + BACK_MS + 160)));
                    self.pending_restore.push((h, now + std::time::Duration::from_millis((delay + BACK_MS).saturating_sub(30))));
                    played = true;
                }
                // No picture of it: it comes back at once, in the same order.
                None => self.pending_restore.push((h, now + std::time::Duration::from_millis(delay))),
            }
        }
        if played {
            self.system_animation_off();
        }
        self.genie_started(i);
    }

    /// The pointer moved onto dock item `task` (None = something else): wait a moment, then
    /// fan out its windows (at once when another app's fan is already open).
    fn fan_follow(&mut self, i: usize, task: Option<HWND>) {
        let hwnd = self.panels[i].hwnd;
        let open_on = self.fan.as_ref().filter(|f| !f.closing).map(|f| f.lead);
        let wanted = task.filter(|&t| self.settings.window_fan && self.group_of(t).len() >= 2 && open_on != Some(t) && self.panels[i].drag.is_none());
        self.fan_want = wanted;
        unsafe {
            match wanted {
                Some(_) => {
                    SetTimer(hwnd, TIMER_FAN, if open_on.is_some() { 90 } else { 450 }, None);
                }
                None => {
                    let _ = KillTimer(hwnd, TIMER_FAN);
                }
            }
        }
    }

    /// Fan out the windows of the app at `lead`'s icon on bar `i`.
    fn open_fan(&mut self, i: usize, lead: HWND) {
        let group = self.group_of(lead);
        if group.len() < 2 {
            return;
        }
        let Some(icon) = self.panels[i].icon_screen_rect(Hit::Task(lead)) else { return };
        self.close_fan(true);
        let s = self.panels[i].s;
        let monitor = unsafe {
            let mon = MonitorFromRect(&icon, MONITOR_DEFAULTTONEAREST);
            let mut mi = windows::Win32::Graphics::Gdi::MONITORINFO { cbSize: std::mem::size_of::<windows::Win32::Graphics::Gdi::MONITORINFO>() as u32, ..Default::default() };
            let _ = windows::Win32::Graphics::Gdi::GetMonitorInfoW(mon, &mut mi);
            mi.rcMonitor
        };
        let windows: Vec<HWND> = group.into_iter().take(fan::MAX_CARDS).collect();
        let mut shots = Vec::with_capacity(windows.len());
        for &h in &windows {
            let picture = if unsafe { IsIconic(h).as_bool() } {
                // Minimized: the picture saved when it went into the dock.
                self.previews.get(&(h.0 as isize)).cloned().or_else(|| {
                    self.snaps.get(&(h.0 as isize)).map(|snap| {
                        let (surface, w, hh) = snap.surface();
                        (surface.clone(), w, hh)
                    })
                })
            } else {
                crate::genie::capture_pixels(h).and_then(|(px, pw, ph, _)| {
                    let (cw, ch) = fan::card_size(pw as f32, ph as f32, s);
                    fan::picture(&self.comp, &self.gfx, &px, pw, ph, cw, ch).map(|surface| (surface, cw, ch))
                })
            };
            shots.push(fan::Shot { window: h, title: window_title(h), picture });
        }
        let app_icon = self.icon_for(lead);
        self.fan = fan::Fan::open(&self.comp, &self.gfx, self.hinstance, i, lead, icon, monitor, s, shots, app_icon);
        if self.fan.is_some() {
            self.fan_windows = windows;
            self.fan_away = None;
            unsafe {
                SetTimer(self.panels[i].hwnd, TIMER_FAN_WATCH, 60, None);
            }
        }
    }

    /// Fold the fan away (or drop it at once when `now`).
    fn close_fan(&mut self, now: bool) {
        let Some(f) = self.fan.as_mut() else { return };
        let hwnd = self.panels.get(f.panel).map(|p| p.hwnd);
        if now {
            self.fan = None;
        } else if !f.closing {
            f.close(&self.comp);
        }
        if let Some(hwnd) = hwnd {
            unsafe {
                let _ = KillTimer(hwnd, TIMER_FAN_WATCH);
                if !now {
                    SetTimer(hwnd, TIMER_FAN_GONE, fan::CLOSE_MS as u32 + 40, None);
                }
            }
        }
    }

    /// Input on the fan's own window: lift the card under the pointer, bring its window up on
    /// a click.
    fn fan_message(&mut self, msg: u32, lp: LPARAM) -> BarResult {
        let Some(f) = self.fan.as_mut() else { return BarResult::Unhandled };
        if f.closing {
            return BarResult::Handled;
        }
        let mut pt = POINT { x: (lp.0 & 0xFFFF) as i16 as i32, y: ((lp.0 >> 16) & 0xFFFF) as i16 as i32 };
        unsafe {
            let _ = windows::Win32::Graphics::Gdi::ClientToScreen(f.hwnd, &mut pt);
        }
        match msg {
            WM_MOUSEMOVE => {
                let k = f.card_at(pt);
                f.set_hover(&self.comp, k);
                BarResult::Handled
            }
            WM_LBUTTONUP => {
                let (i, lead) = (f.panel, f.lead);
                let Some(h) = f.card_at(pt).and_then(|k| f.window(k)) else { return BarResult::Handled };
                self.close_fan(false);
                if i < self.panels.len() && unsafe { IsIconic(h).as_bool() } {
                    self.restore_all(i, lead, &[h]);
                } else {
                    bring_to_front(h);
                }
                BarResult::Handled
            }
            WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MOUSEACTIVATE => BarResult::Handled,
            _ => BarResult::Unhandled,
        }
    }

    /// While the fan is open: follow the pointer; fold it away once the pointer has been off
    /// the fan and its icon for a moment.
    fn fan_watch(&mut self) {
        let Some(f) = self.fan.as_mut().filter(|f| !f.closing) else { return };
        let mut pt = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut pt);
        }
        let k = f.card_at(pt);
        f.set_hover(&self.comp, k);
        if f.holds(pt) || in_menu() {
            self.fan_away = None;
            return;
        }
        let since = *self.fan_away.get_or_insert_with(std::time::Instant::now);
        if since.elapsed().as_millis() >= 350 {
            self.fan_away = None;
            self.close_fan(false);
        }
    }

    /// The windows sharing `lead`'s dock icon, most recently used first.
    fn group_of(&self, lead: HWND) -> Vec<HWND> {
        self.groups.get(&(lead.0 as isize)).cloned().unwrap_or_else(|| vec![lead])
    }

    /// The window whose dock icon shows `h` (itself when it is alone).
    fn leader_of(&self, h: HWND) -> HWND {
        self.leader.get(&(h.0 as isize)).copied().unwrap_or(h)
    }

    /// Unread counts per dock icon (an app's windows added up).
    fn app_badges(&self) -> Vec<(Hit, u32)> {
        let mut out: Vec<(Hit, u32)> = Vec::new();
        for (hit, n) in &self.badges {
            let Hit::Task(h) = hit else { continue };
            let lead = Hit::Task(self.leader_of(*h));
            match out.iter_mut().find(|(k, _)| *k == lead) {
                Some((_, total)) => *total += n,
                None => out.push((lead, *n)),
            }
        }
        out
    }

    /// Dock icons whose windows are all minimized.
    fn minimized_apps(&self) -> std::collections::HashSet<isize> {
        self.groups.iter().filter(|(_, ws)| ws.iter().all(|&h| unsafe { IsIconic(h).as_bool() })).map(|(k, _)| *k).collect()
    }

    fn system_animation_off(&mut self) {
        if self.system_anim.is_none() {
            self.system_anim = Some(crate::genie::set_system_animation(false));
        }
    }

    fn genie_started(&mut self, i: usize) {
        self.genie_last = Some(std::time::Instant::now());
        crate::frames::start(self.panels[i].hwnd, TIMER_GENIE);
    }

    /// Finish what is due: restore a window whose effect landed, drop finished effects, and
    /// give Windows its animation back once all is quiet.
    fn genie_tick(&mut self, hwnd: HWND) {
        let now = std::time::Instant::now();
        let due: Vec<HWND> = self.pending_restore.iter().filter(|(_, at)| now >= *at).map(|(t, _)| *t).collect();
        if !due.is_empty() {
            self.pending_restore.retain(|(_, at)| now < *at);
            self.genie_last = Some(now);
            for t in due {
                unsafe {
                    // Restore it ourselves; for elevated windows (where that is refused) the
                    // app restores and activates itself on the system command.
                    if !ShowWindowAsync(t, SW_RESTORE).as_bool() {
                        let _ = PostMessageW(t, WM_SYSCOMMAND, WPARAM(SC_RESTORE as usize), LPARAM(0));
                    }
                    let _ = SetForegroundWindow(t);
                }
            }
        }
        self.genies.retain(|(_, end)| now < *end);
        let quiet = self.genie_last.map_or(true, |t| now.duration_since(t).as_millis() > 700);
        if self.genies.is_empty() && self.pending_restore.is_empty() && quiet {
            if let Some(was) = self.system_anim.take() {
                crate::genie::set_system_animation(was);
            }
            crate::frames::stop(hwnd, TIMER_GENIE);
        }
    }

    /// Custom dock icons changed (app id -> image file): render the icons again.
    pub fn set_icons(&mut self, icons: HashMap<String, String>) {
        self.icons = icons;
        self.surfaces.clear();
        self.pin_surfaces.clear();
        for p in self.panels.iter_mut() {
            p.clear_items(&self.comp);
        }
        self.refresh(true);
    }

    /// Recently quit apps (from the config at start).
    pub fn set_recents(&mut self, recents: Vec<DockPin>) {
        self.recents = recents;
        self.refresh(true);
    }

    /// The recently quit apps, once they changed since the last call (to save them).
    pub fn take_recents(&mut self) -> Option<Vec<DockPin>> {
        std::mem::take(&mut self.recents_dirty).then(|| self.recents.clone())
    }

    /// Windows went away: an app whose last window closed (and that isn't kept) becomes a
    /// recent app. New windows have their app noted now, while it can still be looked up.
    fn note_quits(&mut self, now: &[HWND]) {
        for &h in now {
            self.window_pins.entry(h.0 as isize).or_insert_with(|| pin_for_window(h));
        }
        let gone: Vec<HWND> = self.tasks.iter().copied().filter(|h| !now.contains(h)).collect();
        for h in gone {
            let Some(Some(pin)) = self.window_pins.remove(&(h.0 as isize)) else { continue };
            let still_open = now.iter().any(|w| self.window_pins.get(&(w.0 as isize)).is_some_and(|p| p.as_ref().is_some_and(|p| p.id.eq_ignore_ascii_case(&pin.id))));
            if still_open || self.pins.iter().any(|p| p.id.eq_ignore_ascii_case(&pin.id)) {
                continue;
            }
            self.recents.retain(|p| !p.id.eq_ignore_ascii_case(&pin.id));
            self.recents.insert(0, pin);
            self.recents.truncate(RECENTS);
            self.recents_dirty = true;
        }
    }

    /// Time to look at the Trash again (it can change without any window event).
    fn bin_due(&self) -> bool {
        self.bin_checked.map_or(true, |t| t.elapsed().as_secs() >= 3)
    }

    /// Re-read the Trash state now and then; true if it changed.
    fn check_bin(&mut self) -> bool {
        if !self.bin_due() {
            return false;
        }
        self.bin_checked = Some(std::time::Instant::now());
        let full = stacks::bin_full();
        std::mem::replace(&mut self.bin_full, full) != full
    }

    /// After the apps: up to three recently quit apps (not kept, not running), then the
    /// Downloads stack and the Trash.
    fn extra_hits(&self) -> Vec<Hit> {
        let running: Vec<String> = self.tasks.iter().filter_map(|h| self.window_pins.get(&(h.0 as isize)).cloned().flatten().map(|p| p.id.to_lowercase())).collect();
        let mut out: Vec<Hit> = self
            .recents
            .iter()
            .filter(|r| !self.pins.iter().any(|p| p.id.eq_ignore_ascii_case(&r.id)) && !running.contains(&r.id.to_lowercase()))
            .take(RECENTS)
            .map(|r| Hit::Recent(pin_key(&r.id)))
            .collect();
        if self.settings.apps_icon {
            out.insert(0, Hit::Apps);
        }
        if self.settings.device_batteries && !self.batteries.is_empty() {
            out.push(Hit::Batteries);
        }
        if stacks::downloads_dir().is_some() {
            out.push(Hit::Downloads);
        }
        out.push(Hit::Trash(self.bin_full));
        out
    }

    fn recent_of(&self, k: u64) -> Option<&DockPin> {
        self.recents.iter().find(|p| pin_key(&p.id) == k)
    }

    /// A file drag over a bar: which item takes the files (highlighted), and on drop what to
    /// do with them (run by the caller, outside this borrow).
    pub fn drop_files(&mut self, hwnd: HWND, phase: stacks::DropPhase, pt: POINT, files: &[String]) -> (windows::Win32::System::Ole::DROPEFFECT, Option<stacks::DropAction>) {
        use stacks::{DropAction, DropPhase};
        use windows::Win32::System::Ole::{DROPEFFECT_COPY, DROPEFFECT_MOVE, DROPEFFECT_NONE};
        let Some(i) = self.panels.iter().position(|p| p.hwnd == hwnd) else { return (DROPEFFECT_NONE, None) };
        let reset = |b: &mut Self| {
            let p = &mut b.panels[i];
            p.mouse_x = None;
            p.hover_icon = None;
            p.set_hover(None, false);
            b.layout(i);
            unsafe {
                SetTimer(hwnd, TIMER_COLLAPSE, 220, None);
                if b.panels[i].autohide {
                    SetTimer(hwnd, TIMER_AUTOHIDE, 700, None);
                }
            }
        };
        if phase == DropPhase::Leave || files.is_empty() {
            reset(self);
            return (DROPEFFECT_NONE, None);
        }
        let mut local = pt;
        unsafe {
            let _ = windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut local);
        }
        let (x, y) = (local.x as f32, local.y as f32);
        if self.panels[i].tucked {
            let _ = unsafe { KillTimer(hwnd, TIMER_TUCKED) };
            self.panels[i].tuck(&self.comp, false);
        }
        let hit = self.panels[i].hit(x, y);
        let program = |b: &Self, hit: Hit| -> Option<String> {
            match hit {
                Hit::Task(t) => stacks::program_for(tasks::exe_path(t)),
                Hit::Pin(k) => stacks::program_for(b.pins.iter().find(|p| pin_key(&p.id) == k).map(|p| p.launch.clone())),
                Hit::Recent(k) => stacks::program_for(b.recent_of(k).map(|p| p.launch.clone())),
                _ => None,
            }
        };
        let target = hit.and_then(|h| match h {
            Hit::Trash(_) => Some((DROPEFFECT_MOVE, h, None)),
            _ => program(self, h).map(|prog| (DROPEFFECT_COPY, h, Some(prog))),
        });
        if phase == DropPhase::Drop {
            reset(self);
            return match target {
                Some((effect, Hit::Trash(_), _)) => {
                    self.bin_checked = None;
                    unsafe {
                        SetTimer(hwnd, TIMER_BIN, 600, None);
                    }
                    (effect, Some(DropAction::Recycle(files.to_vec())))
                }
                Some((effect, h, Some(program))) => {
                    self.bounce(h, 3);
                    (effect, Some(DropAction::Open { program, files: files.to_vec() }))
                }
                _ => (DROPEFFECT_NONE, None),
            };
        }
        // Over: magnify / highlight like the mouse would, and mark the item that takes it.
        let magnify = self.settings.magnify;
        let p = &mut self.panels[i];
        let _ = unsafe { KillTimer(hwnd, TIMER_COLLAPSE) };
        if !p.expanded {
            p.set_expanded(true);
        }
        let (dl, dr) = p.dock_range();
        p.mouse_x = (magnify && x >= dl && x <= dr).then_some(x);
        let over = target.as_ref().map(|t| (t.0, t.1));
        p.hover_icon = over.and_then(|(_, h)| p.items.iter().position(|it| it.hit == h));
        match over {
            Some((_, h)) if !magnify => p.set_hover(p.slot_rect(h), false),
            _ => p.set_hover(None, false),
        }
        self.layout(i);
        (over.map_or(DROPEFFECT_NONE, |t| t.0), None)
    }

    /// Dock order: each kept app in place (its windows, or its own icon while it isn't
    /// running), then the other windows.
    fn dock_hits(&mut self) -> Vec<Hit> {
        let ids: Vec<Option<String>> = self.tasks.iter().map(|&h| jumplist::app_id(h)).collect();
        // Windows of one app share the icon of the first one seen (stable while it stays open).
        self.groups.clear();
        self.leader.clear();
        let mut leaders: Vec<HWND> = Vec::with_capacity(self.tasks.len());
        for (k, &t) in self.tasks.iter().enumerate() {
            let lead = match &ids[k] {
                Some(id) if self.settings.group_apps => (0..k).find(|&j| ids[j].as_deref().is_some_and(|o| o.eq_ignore_ascii_case(id))).map_or(t, |j| leaders[j]),
                _ => t,
            };
            leaders.push(lead);
            self.leader.insert(t.0 as isize, lead);
            self.groups.entry(lead.0 as isize).or_default().push(t);
        }
        let recent = &self.recent;
        let rank = |h: &HWND| recent.iter().position(|&r| r == h.0 as isize).unwrap_or(usize::MAX);
        for windows in self.groups.values_mut() {
            windows.sort_by_key(rank);
        }
        let mut used: Vec<bool> = self.tasks.iter().zip(&leaders).map(|(t, l)| t != l).collect();
        let mut hits = Vec::new();
        let mut owners = Vec::new();
        for (j, pin) in self.pins.iter().enumerate() {
            let mut running = false;
            for (k, &t) in self.tasks.iter().enumerate() {
                if !used[k] && ids[k].as_deref().is_some_and(|id| id.eq_ignore_ascii_case(&pin.id)) {
                    used[k] = true;
                    running = true;
                    hits.push(Hit::Task(t));
                    owners.push(Some(j));
                }
            }
            if !running {
                hits.push(Hit::Pin(pin_key(&pin.id)));
                owners.push(Some(j));
            }
        }
        for (k, &t) in self.tasks.iter().enumerate() {
            if !used[k] {
                hits.push(Hit::Task(t));
                owners.push(None);
            }
        }
        self.hit_pins = owners;
        hits
    }

    /// The kept app a dock item belongs to.
    fn pin_of(&self, hit: Hit) -> Option<usize> {
        let k = self.hits.iter().position(|h| *h == hit)?;
        self.hit_pins.get(k).copied().flatten()
    }

    /// Where dock item `k` (index among the panel's items, 0 = start) may be dropped:
    /// (first, last, removable). Kept apps move among themselves (and can be dragged off),
    /// the other windows among themselves.
    fn drag_range(&self, k: usize) -> (usize, usize, bool) {
        let n = self.hits.len();
        let kept = self.hit_pins.iter().filter(|o| o.is_some()).count();
        if k <= kept {
            (1, kept.max(1), true)
        } else {
            (kept + 1, n, false)
        }
    }

    /// Mouse messages while an icon may be dragged. Some(result) when the drag took it.
    fn drag_message(&mut self, i: usize, hwnd: HWND, msg: u32, lp: LPARAM) -> Option<BarResult> {
        let (x, y) = ((lp.0 & 0xFFFF) as i16 as f32, ((lp.0 >> 16) & 0xFFFF) as i16 as f32);
        unsafe {
            match msg {
                WM_LBUTTONDOWN => {
                    let k = self.panels[i].hover_icon.filter(|&k| k > 0 && k <= self.hits.len())?;
                    let (lo, hi, removable) = self.drag_range(k);
                    self.panels[i].drag = Some(Drag { from: k, start: (x, y), x, y, active: false, lo, hi, removable });
                    SetCapture(hwnd);
                    None
                }
                WM_MOUSEMOVE => {
                    let p = &mut self.panels[i];
                    let mut d = p.drag?;
                    d.x = x;
                    d.y = y;
                    if !d.active && ((x - d.start.0).abs() > 6.0 * p.s || (y - d.start.1).abs() > 6.0 * p.s) {
                        d.active = true;
                        p.mouse_x = None;
                        p.hover_icon = None;
                        p.pressed_icon = false;
                        p.set_hover(None, false);
                        p.set_expanded(true);
                        let _ = KillTimer(hwnd, TIMER_COLLAPSE);
                    }
                    p.drag = Some(d);
                    if !d.active {
                        return None;
                    }
                    self.layout(i);
                    Some(BarResult::Handled)
                }
                WM_LBUTTONUP => {
                    let d = self.panels[i].drag.take()?;
                    let _ = ReleaseCapture();
                    if !d.active {
                        return None;
                    }
                    self.panels[i].pressed_icon = false;
                    let r = self.drop_item(i, d);
                    SetTimer(hwnd, TIMER_COLLAPSE, 300, None);
                    Some(r)
                }
                WM_CAPTURECHANGED => {
                    if self.panels[i].drag.take().is_some_and(|d| d.active) {
                        self.layout(i);
                        SetTimer(hwnd, TIMER_COLLAPSE, 300, None);
                    }
                    Some(BarResult::Handled)
                }
                _ => None,
            }
        }
    }

    /// An icon was dropped: reorder (or remove a kept app dragged off the dock).
    fn drop_item(&mut self, i: usize, d: Drag) -> BarResult {
        let k = d.from - 1;
        if k >= self.hits.len() {
            self.layout(i);
            return BarResult::Handled;
        }
        if self.panels[i].drag_removing(&d) {
            if let Some(j) = self.hit_pins.get(k).copied().flatten() {
                self.pins.remove(j);
                self.refresh(true);
                return BarResult::PinsChanged;
            }
        }
        let t = self.panels[i].drag_target(&d).saturating_sub(1);
        let mut order: Vec<usize> = (0..self.hits.len()).collect();
        let moved = order.remove(k);
        order.insert(t.min(order.len()), moved);
        let hits = &self.hits;
        let rank = |hit: Hit| order.iter().position(|&o| hits[o] == hit).unwrap_or(usize::MAX);
        let mut tasks = self.tasks.clone();
        tasks.sort_by_key(|&t| rank(Hit::Task(t)));
        let mut pin_rank = vec![usize::MAX; self.pins.len()];
        for (pos, &o) in order.iter().enumerate() {
            if let Some(j) = self.hit_pins.get(o).copied().flatten() {
                pin_rank[j] = pin_rank[j].min(pos);
            }
        }
        let mut idx: Vec<usize> = (0..self.pins.len()).collect();
        idx.sort_by_key(|&j| pin_rank[j]);
        let pins: Vec<DockPin> = idx.iter().map(|&j| self.pins[j].clone()).collect();
        let changed = pins != self.pins;
        self.tasks = tasks;
        self.pins = pins;
        self.refresh(true);
        if changed {
            BarResult::PinsChanged
        } else {
            BarResult::Handled
        }
    }

    /// Bounce the icon showing `hit` on every bar (launch / attention).
    fn bounce(&mut self, hit: Hit, times: i32) {
        let Bars { comp, panels, .. } = self;
        for p in panels.iter_mut() {
            if let Some(idx) = p.items.iter().position(|it| it.hit == hit) {
                let ms = p.bounce(comp, idx, times);
                unsafe {
                    SetTimer(p.hwnd, TIMER_COLLAPSE, ms + 60, None);
                }
            }
        }
    }

    fn layout(&mut self, i: usize) {
        let active = self.leader_of(self.last_foreground);
        let Bars { comp, panels, settings, .. } = self;
        if let Err(e) = panels[i].layout(comp, settings, active) {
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

    /// The shell says a fullscreen app opened / closed on this bar's monitor. Trust a
    /// "fullscreen" (exclusive-mode games may not fill the monitor geometrically); for
    /// "closed", let our own check decide. Our own genie overlay can fill the screen for a
    /// moment (a big window pouring into its icon): that is not a fullscreen app.
    fn on_appbar(&mut self, hwnd: HWND, wp: WPARAM, lp: LPARAM) {
        if wp.0 as u32 != ABN_FULLSCREENAPP {
            return;
        }
        let genie = !self.genies.is_empty() || self.genie_last.is_some_and(|t| t.elapsed().as_millis() < 1000);
        if lp.0 != 0 && !genie && !self.revealed {
            // Both bars of that monitor go.
            let mon = unsafe { windows::Win32::Graphics::Gdi::MonitorFromWindow(hwnd, windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTONEAREST) };
            for h in self.bar_windows() {
                if unsafe { windows::Win32::Graphics::Gdi::MonitorFromWindow(h, windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTONEAREST) } == mon {
                    if !self.fullscreen_hidden.contains(&h) {
                        self.fullscreen_hidden.push(h);
                    }
                    unsafe {
                        let _ = ShowWindow(h, SW_HIDE);
                    }
                }
            }
        } else if lp.0 == 0 {
            self.check_fullscreen();
        }
    }

    /// Every bar window: the docks and the menu bars.
    fn bar_windows(&self) -> Vec<HWND> {
        self.panels.iter().map(|p| p.hwnd).chain(self.tops.iter().map(|t| t.hwnd)).chain(self.snows.iter().map(|s| s.hwnd)).collect()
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
            for h in self.bar_windows() {
                let monitor = windows::Win32::Graphics::Gdi::MonitorFromWindow(h, windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTONEAREST);
                let cover = full.is_some_and(|m| m == monitor);
                let hidden = self.fullscreen_hidden.contains(&h);
                if cover && (!hidden || self.revealed) {
                    let _ = ShowWindow(h, SW_HIDE);
                    if !hidden {
                        self.fullscreen_hidden.push(h);
                    }
                } else if !cover && hidden {
                    let _ = ShowWindow(h, SW_SHOWNA);
                    self.fullscreen_hidden.retain(|x| *x != h);
                }
            }
            self.revealed = false;
        }
    }

    /// Handle a message for one of our bar windows.
    pub fn handle(&mut self, hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> BarResult {
        if let Some(k) = self.tops.iter().position(|t| t.hwnd == hwnd) {
            return self.handle_top(k, hwnd, msg, wp, lp);
        }
        if self.fan.as_ref().is_some_and(|f| f.hwnd == hwnd) {
            return self.fan_message(msg, lp);
        }
        let Some(i) = self.panels.iter().position(|p| p.hwnd == hwnd) else {
            return BarResult::Unhandled;
        };
        let pos = || ((lp.0 & 0xFFFF) as i16 as f32, ((lp.0 >> 16) & 0xFFFF) as i16 as f32);
        unsafe {
            // Autohide: the mouse touched the strip on the bottom edge.
            if msg == WM_MOUSEMOVE && self.panels[i].tucked {
                let _ = KillTimer(hwnd, TIMER_TUCKED);
                let p = &mut self.panels[i];
                p.tuck(&self.comp, false);
                let mut tme = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                let _ = TrackMouseEvent(&mut tme);
                p.tracking_mouse = true;
                return BarResult::Handled;
            }
            if let Some(r) = self.drag_message(i, hwnd, msg, lp) {
                return r;
            }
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
                    {
                        let (x, _) = pos();
                        let Bars { comp, panels, .. } = self;
                        if panels[i].plough(comp, Some(x)) {
                            SetTimer(hwnd, TIMER_SNOWCAP, 40, None);
                        }
                    }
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
                            let task = match hit {
                                Some(Hit::Task(t)) if idx.is_some() => Some(t),
                                _ => None,
                            };
                            self.fan_follow(i, task);
                            if hit == Some(Hit::Batteries) && idx.is_some() {
                                SetTimer(hwnd, TIMER_BATTERY_TIP, 450, None);
                            } else {
                                let _ = KillTimer(hwnd, TIMER_BATTERY_TIP);
                                self.hide_battery_tip(hwnd);
                            }
                            let p = &mut self.panels[i];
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
                WM_MOUSELEAVE if self.panels[i].drag.is_some_and(|d| d.active) => {
                    self.panels[i].tracking_mouse = false;
                    BarResult::Handled
                }
                WM_MOUSELEAVE => {
                    let _ = KillTimer(hwnd, TIMER_BATTERY_TIP);
                    self.hide_battery_tip(hwnd);
                    {
                        let Bars { comp, panels, .. } = self;
                        panels[i].plough(comp, None);
                    }
                    self.fan_want = None;
                    let _ = KillTimer(hwnd, TIMER_FAN);
                    if self.panels[i].autohide {
                        SetTimer(hwnd, TIMER_AUTOHIDE, 700, None);
                    }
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
                    let _ = KillTimer(hwnd, TIMER_BATTERY_TIP);
                    self.hide_battery_tip(hwnd);
                    self.fan_want = None;
                    let _ = KillTimer(hwnd, TIMER_FAN);
                    self.close_fan(false);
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
                        Some(Hit::Task(t)) => self.click_task(i, t),
                        Some(Hit::Pin(k)) => {
                            if let Some(pin) = self.pins.iter().find(|p| pin_key(&p.id) == k) {
                                launch_target(&pin.launch);
                            }
                            self.bounce(Hit::Pin(k), 5);
                        }
                        Some(Hit::Recent(k)) => {
                            if let Some(pin) = self.recent_of(k) {
                                launch_target(&pin.launch);
                            }
                            self.bounce(Hit::Recent(k), 5);
                        }
                        Some(Hit::Downloads) => return BarResult::DownloadsMenu,
                        Some(Hit::Batteries) => return BarResult::BatteriesMenu(p.anchor_above(Hit::Batteries)),
                        Some(Hit::Apps) => return BarResult::AppsView(p.screen_rect(), p.s),
                        Some(Hit::Trash(_)) => stacks::open_bin(),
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
                        Some(Hit::Task(lead)) => {
                            let kept = self.pin_of(Hit::Task(lead));
                            let t = self.group_of(lead)[0];
                            let pin = kept.map(|j| self.pins[j].clone()).or_else(|| pin_for_window(t)).unwrap_or_default();
                            BarResult::ItemMenu(Some(t), pin, kept.is_some())
                        }
                        Some(Hit::Pin(k)) => match self.pins.iter().find(|p| pin_key(&p.id) == k) {
                            Some(pin) => BarResult::ItemMenu(None, pin.clone(), true),
                            None => BarResult::Handled,
                        },
                        Some(Hit::Recent(k)) => match self.recent_of(k) {
                            Some(pin) => BarResult::ItemMenu(None, pin.clone(), false),
                            None => BarResult::Handled,
                        },
                        Some(Hit::Downloads) => BarResult::DownloadsMenu,
                        Some(Hit::Batteries) => BarResult::BatteriesMenu(p.anchor_above(Hit::Batteries)),
                        Some(Hit::Apps) => BarResult::AppsView(p.screen_rect(), p.s),
                        Some(Hit::Trash(_)) => BarResult::TrashMenu,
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
                WM_TIMER if wp.0 == TIMER_FAN => {
                    let _ = KillTimer(hwnd, TIMER_FAN);
                    let p = &self.panels[i];
                    let still = p.hover_icon.and_then(|k| p.items.get(k)).map(|it| it.hit);
                    if let (Some(lead), Some(Hit::Task(t))) = (self.fan_want.take(), still) {
                        if lead == t && p.drag.is_none() && !p.pressed_icon && !in_menu() {
                            self.open_fan(i, lead);
                        }
                    }
                    BarResult::Handled
                }
                WM_TIMER if wp.0 == TIMER_BATTERY_TIP => {
                    let _ = KillTimer(hwnd, TIMER_BATTERY_TIP);
                    let p = &self.panels[i];
                    let still = p.hover_icon.and_then(|k| p.items.get(k)).map(|it| it.hit) == Some(Hit::Batteries);
                    if still && self.battery_tip.is_none() && !in_menu() {
                        if let Some(icon) = p.icon_screen_rect(Hit::Batteries) {
                            self.battery_tip = batteries::Tip::show(&self.comp, &self.gfx, self.hinstance, icon, p.s, self.settings.look(), &self.batteries);
                        }
                    }
                    BarResult::Handled
                }
                WM_TIMER if wp.0 == TIMER_BATTERY_TIP_GONE => {
                    let _ = KillTimer(hwnd, TIMER_BATTERY_TIP_GONE);
                    self.battery_tip_gone = None;
                    BarResult::Handled
                }
                WM_TIMER if wp.0 == TIMER_SNOWCAP => {
                    if !self.panels[i].snow_step(&self.comp) {
                        let _ = KillTimer(hwnd, TIMER_SNOWCAP);
                    }
                    BarResult::Handled
                }
                WM_TIMER if wp.0 == TIMER_FAN_WATCH => {
                    self.fan_watch();
                    BarResult::Handled
                }
                WM_TIMER if wp.0 == TIMER_FAN_GONE => {
                    let _ = KillTimer(hwnd, TIMER_FAN_GONE);
                    if self.fan.as_ref().is_some_and(|f| f.closing) {
                        self.fan = None;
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
                    self.draw_tops(false);
                    if GetLocalTime().wSecond == 0 {
                        self.apply_christmas();
                    }
                    // Every other second: keep the running dots readable on what is behind.
                    if GetLocalTime().wSecond % 2 == 0 {
                        for p in &mut self.panels {
                            p.update_dot_colors(&self.comp);
                        }
                    }
                    if self.bin_due() {
                        self.refresh(false);
                    }
                    BarResult::Handled
                }
                WM_TIMER if wp.0 == TIMER_AUTOHIDE => {
                    let _ = KillTimer(hwnd, TIMER_AUTOHIDE);
                    let p = &mut self.panels[i];
                    let mut pt = POINT::default();
                    let _ = GetCursorPos(&mut pt);
                    let r = p.screen_rect();
                    let over = pt.x >= r.left && pt.x < r.right && pt.y >= r.top - p.extra as i32 && pt.y < r.bottom;
                    if over || p.drag.is_some() || in_menu() {
                        SetTimer(hwnd, TIMER_AUTOHIDE, 700, None);
                    } else {
                        p.tuck(&self.comp, true);
                        SetTimer(hwnd, TIMER_TUCKED, 320, None);
                    }
                    BarResult::Handled
                }
                WM_TIMER if wp.0 == TIMER_TUCKED => {
                    let _ = KillTimer(hwnd, TIMER_TUCKED);
                    let p = &mut self.panels[i];
                    p.mouse_x = None;
                    p.hover_icon = None;
                    p.set_hover(None, false);
                    p.set_expanded(false);
                    self.layout(i);
                    BarResult::Handled
                }
                WM_TIMER if wp.0 == TIMER_BIN => {
                    let _ = KillTimer(hwnd, TIMER_BIN);
                    self.bin_checked = None;
                    self.refresh(false);
                    BarResult::Handled
                }
                WM_TIMER if wp.0 == TIMER_GENIE => {
                    crate::frames::took(hwnd, TIMER_GENIE);
                    self.genie_tick(hwnd);
                    BarResult::Handled
                }
                WM_TIMER if wp.0 == TIMER_IME => {
                    let _ = KillTimer(hwnd, TIMER_IME);
                    self.update_ime();
                    BarResult::Handled
                }
                WM_APPBAR => {
                    self.on_appbar(hwnd, wp, lp);
                    BarResult::Handled
                }
                m if m == self.shell_msg && m != 0 => {
                    if (wp.0 == HSHELL_WINDOWACTIVATED || wp.0 == HSHELL_RUDEAPPACTIVATED) && lp.0 != 0 {
                        // Seen: its next request for attention may bounce again.
                        self.flashed.remove(&lp.0);
                        self.recent.retain(|&k| k != lp.0);
                        self.recent.insert(0, lp.0);
                        self.recent.truncate(64);
                    }
                    if wp.0 == HSHELL_FLASH {
                        // An app wants attention: bounce its icon (not again for a while).
                        let h = HWND(lp.0 as *mut _);
                        // Like macOS: a few bounces per request, not one every few seconds for
                        // as long as the app keeps flashing.
                        const MAX_BOUNCES: u8 = 3;
                        let now = std::time::Instant::now();
                        let key = h.0 as isize;
                        let entry = self.flashed.entry(key).or_insert((None, 0, now));
                        if entry.2.elapsed().as_secs() > 30 {
                            // Quiet for a while: this is a new request.
                            entry.1 = 0;
                        }
                        entry.2 = now;
                        let due = entry.0.map_or(true, |t| t.elapsed().as_secs() >= 5) && entry.1 < MAX_BOUNCES;
                        if due && foreground_task(&self.tasks) != h {
                            entry.0 = Some(now);
                            entry.1 += 1;
                            self.bounce(Hit::Task(self.leader_of(h)), 3);
                        }
                    }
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
    pin_surfaces: &mut HashMap<u64, Option<CompositionDrawingSurface>>,
    pins: &[DockPin],
    icons: &HashMap<String, String>,
    hit: Hit,
) -> Option<CompositionDrawingSurface> {
    // A custom icon the user picked for the app.
    let custom = match hit {
        Hit::Task(h) => jumplist::app_id(h).and_then(|id| icons.get(&id.to_lowercase()).cloned()).map(|p| (h.0 as isize as u64, p, true)),
        Hit::Pin(k) | Hit::Recent(k) => pins.iter().find(|p| pin_key(&p.id) == k).and_then(|p| icons.get(&p.id.to_lowercase()).cloned()).map(|p| (k, p, false)),
        _ => None,
    };
    if let Some((key, path, task)) = custom {
        let render = || -> Option<CompositionDrawingSurface> {
            let surface = comp.surface(ICON_PX, ICON_PX).ok()?;
            comp::draw(&surface, |dc| unsafe {
                if let Some(bmp) = gfx.file_image(dc, std::path::Path::new(&path)) {
                    let size = bmp.GetSize();
                    let m = ICON_PX * 0.04;
                    let room = ICON_PX - 2.0 * m;
                    let k = (room / size.width.max(1.0)).min(room / size.height.max(1.0));
                    let (w, h) = (size.width * k, size.height * k);
                    let r = D2D_RECT_F { left: (ICON_PX - w) / 2.0, top: (ICON_PX - h) / 2.0, right: (ICON_PX + w) / 2.0, bottom: (ICON_PX + h) / 2.0 };
                    dc.DrawBitmap(&bmp, Some(&r), 1.0, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, None, None);
                }
            })
            .ok()?;
            Some(surface)
        };
        return if task { surfaces.entry(key as isize).or_insert_with(render).clone() } else { pin_surfaces.entry(key).or_insert_with(render).clone() };
    }
    match hit {
        Hit::Downloads | Hit::Trash(_) => {
            // Shell icons, cached among the pins' under fixed keys (the Trash full / empty).
            let (key, path) = match hit {
                Hit::Trash(full) => (if full { 2 } else { 1 }, stacks::BIN.to_string()),
                _ => (3, stacks::downloads_dir()?.to_string_lossy().into_owned()),
            };
            pin_surfaces
                .entry(key)
                .or_insert_with(|| {
                    let surface = comp.surface(ICON_PX, ICON_PX).ok()?;
                    let bmp = unsafe { crate::iconloader::pixels(&gfx.wic, &crate::iconloader::Source::Shell(path), ICON_PX as u32).ok().and_then(|px| gfx.bitmap_from_pixels(&px, ICON_PX as u32, ICON_PX as u32)) };
                    comp::draw(&surface, |dc| unsafe {
                        if let Some(bmp) = &bmp {
                            let m = ICON_PX * 0.07;
                            let r = D2D_RECT_F { left: m, top: m, right: ICON_PX - m, bottom: ICON_PX - m };
                            dc.DrawBitmap(bmp, Some(&r), 1.0, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, None, None);
                        }
                    })
                    .ok()?;
                    Some(surface)
                })
                .clone()
        }
        Hit::Pin(k) | Hit::Recent(k) => pin_surfaces
            .entry(k)
            .or_insert_with(|| {
                let pin = pins.iter().find(|p| pin_key(&p.id) == k)?;
                let surface = comp.surface(ICON_PX, ICON_PX).ok()?;
                let packaged = pin.id.contains('!');
                let logo = if packaged { crate::appx::logo_for_aumid(&pin.id) } else { None };
                let source = if packaged { crate::iconloader::Source::Package(pin.id.clone()) } else { crate::iconloader::Source::Shell(pin.launch.clone()) };
                let decoded = if logo.is_none() {
                    unsafe { crate::iconloader::pixels(&gfx.wic, &source, ICON_PX as u32).ok().and_then(|px| gfx.bitmap_from_pixels(&px, ICON_PX as u32, ICON_PX as u32)) }
                } else {
                    None
                };
                comp::draw(&surface, |dc| unsafe {
                    if let Some(bmp) = logo.as_deref().and_then(|p| gfx.file_image(dc, p)).or(decoded) {
                        let m = ICON_PX * 0.07;
                        let r = D2D_RECT_F { left: m, top: m, right: ICON_PX - m, bottom: ICON_PX - m };
                        dc.DrawBitmap(&bmp, Some(&r), 1.0, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, None, None);
                    }
                })
                .ok()?;
                Some(surface)
            })
            .clone(),
        Hit::Apps => pin_surfaces
            .entry(5)
            .or_insert_with(|| {
                let surface = comp.surface(ICON_PX, ICON_PX).ok()?;
                comp::draw(&surface, |dc| unsafe { draw_apps_glyph(dc, ICON_PX) }).ok()?;
                Some(surface)
            })
            .clone(),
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
/// The Apps icon: a tile with a 3 x 3 grid of coloured dots (like macOS's Apps).
unsafe fn draw_apps_glyph(dc: &windows::Win32::Graphics::Direct2D::ID2D1DeviceContext, size: f32) {
    use windows::Win32::Graphics::Direct2D::Common::*;
    let m = size * 0.07;
    let tile = D2D1_ROUNDED_RECT { rect: D2D_RECT_F { left: m, top: m, right: size - m, bottom: size - m }, radiusX: size * 0.22, radiusY: size * 0.22 };
    if let Ok(b) = dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 0.95, g: 0.95, b: 0.97, a: 1.0 }, None) {
        dc.FillRoundedRectangle(&tile, &b);
    }
    const DOTS: [(f32, f32, f32); 9] = [
        (1.0, 0.36, 0.36), (1.0, 0.62, 0.20), (1.0, 0.82, 0.25),
        (0.35, 0.80, 0.42), (0.20, 0.72, 0.95), (0.36, 0.48, 1.0),
        (0.66, 0.42, 0.98), (0.96, 0.40, 0.72), (0.55, 0.60, 0.68),
    ];
    let inner = size - 2.0 * m;
    let r = inner * 0.095;
    for (k, (cr, cg, cb)) in DOTS.iter().enumerate() {
        let (row, col) = ((k / 3) as f32, (k % 3) as f32);
        let c = D2D_POINT_2F { x: m + inner * (0.25 + 0.25 * col), y: m + inner * (0.25 + 0.25 * row) };
        if let Ok(b) = dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: *cr, g: *cg, b: *cb, a: 1.0 }, None) {
            dc.FillEllipse(&windows::Win32::Graphics::Direct2D::D2D1_ELLIPSE { point: c, radiusX: r, radiusY: r }, &b);
        }
    }
}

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
pub fn send_keys(keys: &[VIRTUAL_KEY]) {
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

/// Right-click menu of a dock item, laid out like Windows': the app's jump list (custom
/// categories, Recent / Frequent, Tasks), then the app itself (opens a new window), "Keep in
/// Dock" / "Remove from Dock", "Show in Explorer", "关闭窗口" and closing all of the app's windows. Shift+right-click on a window gives the window
/// menu (restore / minimize / maximize), as on Windows. WM_SYSCOMMAND is used because it also
/// reaches windows of elevated apps. `task` is None for a kept app that is not running.
pub fn task_menu(owner: HWND, task: Option<HWND>, pin: &DockPin, pinned: bool, custom_icon: bool) -> MenuChoice {
    if let Some(t) = task {
        if unsafe { GetKeyState(VK_SHIFT.0 as i32) } < 0 {
            window_menu(owner, t);
            return MenuChoice::Nothing;
        }
    }
    const NEW: usize = 1;
    const CLOSE: usize = 2;
    const KEEP: usize = 3;
    const SHOW: usize = 4;
    const CLOSE_ALL: usize = 5;
    const CHANGE_ICON: usize = 6;
    const RESET_ICON: usize = 7;
    /// The app's open windows (one item each, the front one ticked).
    const WINDOW_BASE: usize = 50;
    const ENTRY_BASE: usize = 100;
    let app_id = task.and_then(jumplist::app_id).or_else(|| (!pin.id.is_empty()).then(|| pin.id.clone()));
    let sections = app_id.as_deref().map(jumplist::load).unwrap_or_default();
    let exe = task.and_then(tasks::exe_path);
    // The program file, for "Show in Explorer" (not for packaged apps, whose folder is locked).
    let file = exe
        .clone()
        .or_else(|| (!pin.launch.is_empty() && !pin.launch.starts_with("shell:")).then(|| pin.launch.clone()))
        .filter(|p| {
            let l = p.to_lowercase();
            !l.contains(r"\windowsapps\") && !l.ends_with(r"\applicationframehost.exe") && std::path::Path::new(p).exists()
        });
    // All open windows of this app (for "Close all N windows").
    let siblings: Vec<HWND> = match (&app_id, task) {
        (Some(id), Some(_)) => task_windows().into_iter().filter(|&h| jumplist::app_id(h).is_some_and(|k| k.eq_ignore_ascii_case(id))).collect(),
        _ => Vec::new(),
    };
    let name = Some(pin.name.clone())
        .filter(|n| !n.is_empty())
        .or_else(|| app_id.as_deref().and_then(jumplist::app_name))
        .or_else(|| exe.as_deref().and_then(|p| std::path::Path::new(p).file_stem().map(|s| s.to_string_lossy().into_owned())))
        .unwrap_or_else(|| crate::i18n::tr("打开新窗口").to_string());
    let mut targets = Vec::new();
    let mut bitmaps = Vec::new();
    let mut choice = MenuChoice::Nothing;
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return choice };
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
        // Several windows: one item each to bring it up, as macOS lists an app's windows.
        if siblings.len() > 1 {
            let front = GetForegroundWindow();
            for (k, &h) in siblings.iter().take(ENTRY_BASE - WINDOW_BASE).enumerate() {
                let mut title = window_title(h);
                if title.is_empty() {
                    title = name.clone();
                }
                let label = crate::util::wide(title.replace('&', "&&"));
                let flags = if h == front { MF_STRING | MF_CHECKED } else { MF_STRING };
                let _ = AppendMenuW(menu, flags, WINDOW_BASE + k, PCWSTR(label.as_ptr()));
            }
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        }
        let label = crate::util::wide(name.replace('&', "&&"));
        let _ = AppendMenuW(menu, MF_STRING, NEW, PCWSTR(label.as_ptr()));
        // Right-clicking the app entry opens the system menu (Pin to Start, Properties…), as on
        // Windows; so no TPM_RIGHTBUTTON here (it would make right-click choose the item).
        let shell_name = app_id
            .as_deref()
            .map(|id| format!("shell:AppsFolder\\{id}"))
            .filter(|n| jumplist::icon_for_parsing_name(n).map(|b| { let _ = DeleteObject(b); }).is_some())
            .or_else(|| (!pin.launch.is_empty()).then(|| pin.launch.clone()))
            .or_else(|| exe.clone());
        set_bitmap(NEW, shell_name.as_deref().and_then(jumplist::icon_for_parsing_name), &mut bitmaps);
        if !pin.id.is_empty() {
            let _ = AppendMenuW(menu, MF_STRING, KEEP, &crate::i18n::h(if pinned { "从程序坞移除" } else { "保留在程序坞" }));
        }
        if file.is_some() {
            let _ = AppendMenuW(menu, MF_STRING, SHOW, &crate::i18n::h("在资源管理器中显示"));
        }
        if app_id.is_some() {
            let _ = AppendMenuW(menu, MF_STRING, CHANGE_ICON, &crate::i18n::h("更换图标…"));
            if custom_icon {
                let _ = AppendMenuW(menu, MF_STRING, RESET_ICON, &crate::i18n::h("恢复默认图标"));
            }
        }
        if task.is_some() {
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            let _ = AppendMenuW(menu, MF_STRING, CLOSE, &crate::i18n::h("关闭窗口"));
            if siblings.len() > 1 {
                let label = crate::util::wide(crate::i18n::fill(crate::i18n::tr("关闭全部 {} 个窗口"), &[&siblings.len().to_string()]));
                let _ = AppendMenuW(menu, MF_STRING, CLOSE_ALL, PCWSTR(label.as_ptr()));
            }
        }

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(owner);
        APP_MENU.with(|m| *m.borrow_mut() = shell_name.map(|n| (menu, NEW, n)));
        let cmd = crate::menu::track_popup_menu(menu, TPM_RETURNCMD | TPM_BOTTOMALIGN | TPM_CENTERALIGN, pt.x, pt.y, 0, owner, None);
        APP_MENU.with(|m| *m.borrow_mut() = None);
        let _ = DestroyMenu(menu);
        for b in bitmaps {
            let _ = DeleteObject(b);
        }
        let _ = PostMessageW(owner, WM_NULL, WPARAM(0), LPARAM(0));
        match cmd.0 as usize {
            NEW => match task {
                Some(t) => launch_new(t),
                None => launch_target(&pin.launch),
            },
            CLOSE => {
                if let Some(t) = task {
                    let _ = PostMessageW(t, WM_SYSCOMMAND, WPARAM(SC_CLOSE as usize), LPARAM(0));
                }
            }
            SHOW => {
                if let Some(f) = &file {
                    use std::os::windows::process::CommandExt;
                    let _ = std::process::Command::new("explorer.exe").raw_arg(format!("/select,\"{f}\"")).spawn();
                }
            }
            CLOSE_ALL => {
                for &h in &siblings {
                    let _ = PostMessageW(h, WM_SYSCOMMAND, WPARAM(SC_CLOSE as usize), LPARAM(0));
                }
            }
            CHANGE_ICON => choice = MenuChoice::ChangeIcon(app_id.clone().unwrap_or_default()),
            RESET_ICON => choice = MenuChoice::ResetIcon(app_id.clone().unwrap_or_default()),
            KEEP => choice = if pinned { MenuChoice::Remove } else { MenuChoice::Keep },
            c if (WINDOW_BASE..ENTRY_BASE).contains(&c) => {
                if let Some(&h) = siblings.get(c - WINDOW_BASE) {
                    bring_to_front(h);
                }
            }
            c if c >= ENTRY_BASE => {
                if let Some(t) = targets.get(c - ENTRY_BASE) {
                    jumplist::invoke(t);
                }
            }
            _ => {}
        }
    }
    choice
}

/// The window's app as a dock pin (for "Keep in Dock").
pub fn pin_for_window(task: HWND) -> Option<DockPin> {
    let id = jumplist::app_id(task)?;
    // The app's own program, not a helper process that happens to own the window.
    let exe = tasks::exe_path(task).and(tasks::launcher_path(task));
    let listed = jumplist::app_name(&id);
    let launch = match (&listed, &exe) {
        (Some(_), _) => format!("shell:AppsFolder\\{id}"),
        (None, Some(e)) => e.clone(),
        (None, None) => return None,
    };
    let name = listed
        .or_else(|| exe.as_deref().and_then(|p| std::path::Path::new(p).file_stem().map(|s| capitalized(&s.to_string_lossy()))))
        .unwrap_or_default();
    Some(DockPin { id, launch, name })
}

/// "steam" -> "Steam" (file names stand in for app names); mixed case is left alone.
fn capitalized(name: &str) -> String {
    if name.chars().any(|c| c.is_uppercase()) {
        return name.to_string();
    }
    let mut chars = name.chars();
    chars.next().map(|c| c.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

/// What a fresh dock keeps: File Explorer, Edge and Settings (those that are installed).
pub fn default_pins() -> Vec<DockPin> {
    ["Microsoft.Windows.Explorer", "MSEdge", "windows.immersivecontrolpanel_cw5n1h2txyewy!microsoft.windows.immersivecontrolpanel"]
        .iter()
        .filter_map(|id| {
            let name = jumplist::app_name(id)?;
            Some(DockPin { id: id.to_string(), launch: format!("shell:AppsFolder\\{id}"), name })
        })
        .collect()
}

/// Stable key of a kept app (by its id) for its dock item.
fn pin_key(id: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    id.to_lowercase().hash(&mut h);
    h.finish()
}

/// Whether a menu is open on this thread (the dock stays out while it is).
fn in_menu() -> bool {
    unsafe {
        let mut info = GUITHREADINFO { cbSize: std::mem::size_of::<GUITHREADINFO>() as u32, ..Default::default() };
        GetGUIThreadInfo(0, &mut info).is_ok() && (info.flags.0 & (GUI_INMENUMODE.0 | GUI_POPUPMENUMODE.0)) != 0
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
        let cmd = crate::menu::track_popup_menu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN | TPM_CENTERALIGN, pt.x, pt.y, 0, owner, None);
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
    let target = match tasks::exe_path(task).and(tasks::launcher_path(task)) {
        Some(p) if !p.to_ascii_lowercase().contains("\\windowsapps\\") => p,
        _ => match tasks::app_id(task) {
            Some(id) => format!("shell:AppsFolder\\{id}"),
            None => return,
        },
    };
    launch_target(&target);
}

/// Open a shell parsing name / path (as our normal, unelevated user).
pub fn launch_target(target: &str) {
    use windows::Win32::UI::Shell::ShellExecuteW;
    if target.is_empty() || crate::launch::unelevated(target, "", "") {
        return;
    }
    let dir = crate::util::wide(crate::launch::work_dir(target));
    let target = crate::util::wide(target);
    unsafe {
        let _ = ShellExecuteW(HWND::default(), w!("open"), PCWSTR(target.as_ptr()), PCWSTR::null(), PCWSTR(dir.as_ptr()), SW_SHOWNORMAL);
    }
}

/// An unread count in a window's title: "(3) Discord", "[12] Inbox – Mail"…
fn unread_count(hwnd: HWND) -> Option<u32> {
    let mut buf = [0u16; 128];
    let n = unsafe { GetWindowTextW(hwnd, &mut buf) } as usize;
    parse_unread(&String::from_utf16_lossy(&buf[..n]))
}

fn parse_unread(title: &str) -> Option<u32> {
    let t = title.trim_start();
    let close = match t.chars().next()? {
        '(' => ')',
        '[' => ']',
        _ => return None,
    };
    let end = t.find(close)?;
    let digits = t[1..end].trim().trim_end_matches('+');
    if digits.is_empty() || digits.len() > 5 || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok().filter(|&n| n > 0)
}

#[cfg(test)]
mod tests {
    use super::parse_unread;

    #[test]
    fn unread() {
        assert_eq!(parse_unread("(3) Discord"), Some(3));
        assert_eq!(parse_unread("[12] Inbox"), Some(12));
        assert_eq!(parse_unread("(99+) Gmail"), Some(99));
        assert_eq!(parse_unread("(0) Chat"), None);
        assert_eq!(parse_unread("(beta) App"), None);
        assert_eq!(parse_unread("Notepad"), None);
    }
}

/// Windows' quick settings (Win+A).
pub fn open_quick_settings() {
    send_keys(&[VK_LWIN, VIRTUAL_KEY(b'A' as u16)]);
}

/// Windows' notification center (Win+N).
pub fn open_notification_center() {
    send_keys(&[VK_LWIN, VIRTUAL_KEY(b'N' as u16)]);
}

/// Battery charge and whether it is charging; None without a battery (desktops).
fn battery_status() -> Option<(u8, bool)> {
    use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    let mut st = SYSTEM_POWER_STATUS::default();
    unsafe {
        GetSystemPowerStatus(&mut st).ok()?;
    }
    // 128 = no system battery, 255 = unknown.
    if st.BatteryFlag & 128 != 0 || st.BatteryFlag == 255 || st.BatteryLifePercent > 100 {
        return None;
    }
    Some((st.BatteryLifePercent, st.ACLineStatus == 1 && st.BatteryLifePercent < 100))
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

/// Windows that get a dock / switcher entry, in z-order (most recently used first).
pub fn task_windows() -> Vec<HWND> {
    tasks::enumerate()
}

/// What groups a window with its app's other windows (its AppUserModelID).
pub fn app_key(hwnd: HWND) -> Option<String> {
    jumplist::app_id(hwnd)
}

/// The app's display name for a window (Start's name, else the exe name, else the title).
pub fn app_label(hwnd: HWND, key: &str) -> String {
    jumplist::app_name(key)
        .or_else(|| tasks::exe_path(hwnd).and(tasks::launcher_path(hwnd)).and_then(|p| std::path::Path::new(&p).file_stem().map(|s| capitalized(&s.to_string_lossy()))))
        .unwrap_or_else(|| unsafe {
            let mut buf = [0u16; 256];
            let n = GetWindowTextW(hwnd, &mut buf) as usize;
            String::from_utf16_lossy(&buf[..n])
        })
}

/// Bring a window to the front (restoring it if minimized), also for elevated apps.
pub fn bring_to_front(hwnd: HWND) {
    unsafe {
        if IsIconic(hwnd).as_bool() || !SetForegroundWindow(hwnd).as_bool() {
            SwitchToThisWindow(hwnd, true);
        }
    }
}

impl Bars {
    /// The (cached) icon surface for a window, the same one the dock shows.
    /// Windows by last activation, most recent first (only the ones seen activating).
    pub fn recent(&self) -> &[isize] {
        &self.recent
    }

    pub fn icon_for(&mut self, hwnd: HWND) -> Option<CompositionDrawingSurface> {
        let Bars { comp, gfx, surfaces, start_surface, pin_surfaces, pins, icons, .. } = self;
        icon_surface(comp, gfx, surfaces, start_surface, pin_surfaces, pins, icons, Hit::Task(hwnd))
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

/// A window's title.
fn window_title(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetWindowTextW(hwnd, &mut buf) } as usize;
    String::from_utf16_lossy(&buf[..n])
}

/// Minimize a window (also an elevated one).
fn minimize(hwnd: HWND) {
    unsafe {
        // ShowWindowAsync is refused for elevated windows (UIPI); WM_SYSCOMMAND gets through.
        if !ShowWindowAsync(hwnd, SW_MINIMIZE).as_bool() {
            let _ = PostMessageW(hwnd, WM_SYSCOMMAND, WPARAM(SC_MINIMIZE as usize), LPARAM(0));
        }
    }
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
        let visible: Vec<usize> = (0..icons.len()).filter(|&i| !icons[i].hidden && !icons[i].icon.0.is_null() && !icons[i].is_shell_system()).collect();
        visible.into_iter().partition(|&i| is_promoted(&icons[i].exe))
    })
}
