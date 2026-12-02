//! Host window, tray icon, menu and the main message loop.
//!
//! Everything runs on one UI thread. State lives in a thread-local `App`; all access goes
//! through `with_app`, which uses `try_borrow_mut` so a re-entrant message (e.g. one
//! dispatched inside a modal loop) can never panic — it is simply skipped.

use std::cell::RefCell;
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Instant;

use windows::core::{w, Error, Result, PCWSTR, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::Controls::Dialogs::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::apps::Catalog;
use crate::bar::{self, BarResult, Bars};
use crate::comp::Comp;
use crate::config::{BarStyle, Config, TRANSPARENCY_LEVELS};
use crate::overflow::Overflow;
use crate::popup::Popup;
use crate::startmenu::{self, StartMenu};
use crate::gfx::Gfx;
use crate::island::Island;
use crate::util::{log, wide};
use crate::wallpaper::Wallpaper;

const WM_TRAY: u32 = WM_APP + 1;
const TRAY_ID: u32 = 1;

const TIMER_REBUILD: usize = 2; // debounced rebuild after display/Explorer changes
const TIMER_CLOSING: usize = 3; // drop popups after their fade-out
const TIMER_ICONS: usize = 4; // coalesce "icons decoded" notifications
const TIMER_WARM: usize = 5; // preload start-menu icons a few seconds after start
/// Frames of a popup's transition (calendar month, Control Center tiles and sliders).
const TIMER_POPUP_ANIM: usize = 0x4D60;
/// Posted by the icon loader thread.
const WM_ICONS: u32 = WM_APP + 32;

const ID_PICK: usize = 1;
const ID_CLEAR: usize = 2;
const ID_BAR_TOGGLE: usize = 3;
const ID_MAGNIFY: usize = 4;
const ID_AUTOSTART: usize = 5;
const ID_ISLAND: usize = 6;
const ID_TASKMGR: usize = 7;
const ID_TASKBAR_SETTINGS: usize = 8;
/// MyDock's own wallpaper.
const ID_DEFAULT_WALL: usize = 9;
const ID_DESK_BOXES: usize = 40;
const ID_DESK_SCREEN_BASE: usize = 60;
const ID_VIZ: usize = 41;
/// Desktop visualizer frames (fast while music plays, slow polling otherwise).
const TIMER_VIZ: usize = 12;
/// ~30 fps: the music spectrum for a web wallpaper's audio listeners.
const TIMER_WEB_AUDIO: usize = 13;
const ID_EXIT: usize = 99;
// 70..=90 are the music apps.
const ID_AUTOHIDE: usize = 93;
const ID_GROUP_APPS: usize = 190;
/// Desktop widgets: open the editor; add one of each kind (`crate::desk::KINDS`).
const ID_EDIT_WIDGETS: usize = 199;
const ID_ADD_WIDGET_BASE: usize = 200;
/// The music playing changed (the island's player watch), for the desktop widgets.
pub const WM_DESK_MEDIA: u32 = WM_APP + 65;
/// The weather was fetched (see `refresh_weather`).
const WM_WEATHER: u32 = WM_APP + 66;
/// Fetch the weather again every half hour.
const TIMER_WEATHER: usize = 0x5E47;
const ID_WINDOW_FAN: usize = 191;
const ID_DEVICE_BATTERIES: usize = 192;
const ID_CHRISTMAS_SNOW: usize = 193;
const ID_APPS_ICON: usize = 194;
const ID_WIN_SPOTLIGHT: usize = 195;
const ID_ISLAND_GLOW: usize = 196;
/// New battery levels for the dock's wireless device tile.
const WM_BATTERIES: u32 = WM_APP + 67;
const ID_SWITCHER: usize = 94;
const ID_SPOTLIGHT: usize = 95;
const ID_MENUBAR: usize = 96;
const ID_UPDATE: usize = 97;
/// Hide the desktop icons (a clean desktop; turns the desk boxes off).
const ID_HIDE_ICONS: usize = 98;
/// Logo menu (menu bar).
const ID_LOGO_ABOUT: usize = 180;
const ID_LOGO_SETTINGS: usize = 181;
const ID_LOGO_STORE: usize = 182;
const ID_LOGO_LOCK: usize = 183;
const ID_LOGO_SLEEP: usize = 184;
const ID_LOGO_RESTART: usize = 185;
const ID_LOGO_SHUTDOWN: usize = 186;
const ID_LOGO_SIGNOUT: usize = 187;
const ID_STYLE_BASE: usize = 10;
const ID_TRANSPARENCY_BASE: usize = 30;

/// Close the open popup (posted, so it never happens inside the popup's own handler).
const WM_CLOSE_POPUP: u32 = WM_APP + 30;
/// The Win key was tapped on its own: open our start menu.
const WM_OPEN_START: u32 = WM_APP + 31;
/// Posted by the keyboard hook after keys that may switch the input method.
const WM_IME_CHECK: u32 = WM_APP + 33;
/// Show / hide the YouTube Music panel.
const WM_MUSIC_TOGGLE: u32 = WM_APP + 34;
/// A pin change for MyDock's start menu (from a menu shown while the app state is busy).
const WM_START_PIN: u32 = WM_APP + 35;
/// From the keyboard hook: Alt+Tab switcher step (wparam: 0 = switch, 1 = next, 2 = back,
/// 3 = cancel, 4 = quit the app, 5 = hide it).
const WM_SWITCH: u32 = WM_APP + 37;
/// From the keyboard hook: Alt+Space.
const WM_SPOTLIGHT: u32 = WM_APP + 38;
/// Alt+` (wParam 1 with Shift): the front app's next window, like Cmd+` on a Mac.
const WM_APP_WINDOW: u32 = WM_APP + 72;
/// An update check finished (wParam 1 = asked for in the menu: always answer).
const WM_UPDATE: u32 = WM_APP + 43;
/// The update was downloaded and swapped in (wParam 1) or failed (0).
const WM_UPDATE_READY: u32 = WM_APP + 44;
/// New AI usage numbers (from the log watcher).
const WM_AI: u32 = WM_APP + 45;
/// A Wi-Fi scan the menu asked for is done (see `bar::net::scanned`).
const WM_WIFI_SCANNED: u32 = WM_APP + 46;
thread_local! {
    /// Claude Code / Codex usage from their local logs (for the menu bar).
    static AI: std::cell::RefCell<Option<crate::aiusage::AiUsage>> = const { std::cell::RefCell::new(None) };
}
/// The last update check: Some(release) or None (could not reach GitHub).
static UPDATE: std::sync::Mutex<Option<Option<crate::update::Release>>> = std::sync::Mutex::new(None);
static UPDATE_ERROR: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
/// macOS-style Alt+Tab / Alt+Space are on (read by the keyboard hook thread).
static SWITCHER_ON: AtomicBool = AtomicBool::new(true);
static SPOTLIGHT_ON: AtomicBool = AtomicBool::new(true);
/// The Windows key on its own opens Spotlight (not Start).
static WIN_SPOTLIGHT: AtomicBool = AtomicBool::new(false);

thread_local! {
    static PENDING_PINS: RefCell<Vec<(String, bool)>> = const { RefCell::new(Vec::new()) };
    /// Parsing names pinned in MyDock's start menu (lowercase), for menus shown elsewhere.
    static PINNED_NAMES: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// Queue a pin / unpin for MyDock's start menu.
pub fn post_start_pin(name: &str, on: bool) {
    PENDING_PINS.with(|p| p.borrow_mut().push((name.to_string(), on)));
    unsafe {
        let _ = PostMessageW(HOST.with(|h| h.get()), WM_START_PIN, WPARAM(0), LPARAM(0));
    }
}

/// Whether `name` is pinned in MyDock's start menu (None until the pins have loaded).
pub fn is_start_pinned(name: &str) -> Option<bool> {
    PINNED_NAMES.with(|p| {
        let p = p.borrow();
        (!p.is_empty()).then(|| p.contains(&name.to_lowercase()))
    })
}
const ID_MUSIC: usize = 42;
const ID_WE_LIBRARY: usize = 45;
const ID_SECONDARY_ANIM: usize = 46;
const ID_SETTINGS: usize = 47;
/// Open the YouTube Music panel if it's tucked away, else tuck it away (the settings window's
/// button: there the panel is never the foreground window, so "bring forward" never ends).
const ID_MUSIC_SHOW_HIDE: usize = 48;
const ID_NOTIFICATIONS: usize = 43;
const ID_DND_SETTINGS: usize = 44;
/// "Music button opens": 70 = built-in YouTube Music, 71.. = detected music apps.
const ID_MUSIC_APP_BASE: usize = 70;
const MUSIC_APPS_MAX: usize = 20;

static MSG_TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);
/// Our taskbar is active (the Win-key hook only acts then).
static BAR_ON: AtomicBool = AtomicBool::new(false);

enum ActivePopup {
    Start(StartMenu),
    Overflow(Overflow),
    Library(crate::walllib::WallLib),
    Spotlight(crate::spotlight::Spotlight),
    Calendar(crate::calendar::Calendar),
    Control(crate::control::ControlCenter),
    Ai(crate::aiusage::panel::AiPanel),
}

impl ActivePopup {
    fn popup(&self) -> &Popup {
        match self {
            ActivePopup::Start(m) => &m.popup,
            ActivePopup::Overflow(o) => &o.popup,
            ActivePopup::Library(l) => &l.popup,
            ActivePopup::Spotlight(s) => &s.popup,
            ActivePopup::Calendar(c) => &c.popup,
            ActivePopup::Control(c) => &c.popup,
            ActivePopup::Ai(p) => &p.popup,
        }
    }

    fn hwnd(&self) -> HWND {
        self.popup().hwnd
    }
}

struct App {
    hinstance: HINSTANCE,
    cfg: Config,
    gfx: Rc<Gfx>,
    comp: Rc<Comp>,
    wallpaper: Wallpaper,
    bars: Bars,
    catalog: Catalog,
    popup: Option<ActivePopup>,
    start_closed_at: Option<Instant>,
    island: Option<Island>,
    /// The desktop's own watch on what is playing, for the music widget while the island
    /// (which has one) is off.
    media: Option<crate::media::MediaWorker>,
    /// Desktop boxes and widgets (on the wallpaper layer).
    desk: Option<crate::desk::Desk>,
    /// Built-in YouTube Music panel (created on first use; kept so the music keeps playing).
    music: Option<crate::musicpanel::MusicPanel>,
    /// Live spectrum of the playing audio (island, desktop visualizer).
    analyzer: crate::audio::Analyzer,
    /// Desktop music visualizer (on the wallpaper layer), and whether it is animating.
    viz: Option<crate::viz::Viz>,
    viz_fast: bool,
    /// Popups playing their exit fade.
    closing: Vec<ActivePopup>,
    /// The Alt+Tab switcher while Alt is held.
    switcher: Option<crate::switcher::Switcher>,
}

impl App {
    fn enable_bar(&mut self) {
        if self.cfg.taskbar_autohide_backup.is_none() {
            // Save the user's setting *before* touching it.
            self.cfg.taskbar_autohide_backup = Some(bar::system_autohide());
            self.cfg.save();
        }
        if !self.cfg.bar.pins_seeded {
            self.cfg.bar.pinned = bar::default_pins();
            self.cfg.bar.pins_seeded = true;
            self.cfg.save();
        }
        self.bars.set_pins(self.cfg.bar.pinned.clone());
        self.bars.set_recents(self.cfg.bar.recent.clone());
        self.bars.set_icons(self.cfg.bar.icons.clone().into_iter().collect());
        if let Err(e) = self.bars.enable(bar::Settings::from(&self.cfg.bar)) {
            log!("bar failed: {e}");
            self.disable_bar();
            return;
        }
        BAR_ON.store(true, Ordering::Relaxed);
    }

    fn disable_bar(&mut self) {
        BAR_ON.store(false, Ordering::Relaxed);
        self.popup = None;
        self.bars.disable();
        if let Some(was_autohide) = self.cfg.taskbar_autohide_backup.take() {
            bar::restore_system_taskbar(was_autohide);
            self.cfg.save();
        }
    }

    /// (Re)create everything that depends on Explorer windows or monitor layout.
    fn rebuild(&mut self) {
        self.wallpaper.rebuild();
        if self.cfg.bar.enabled {
            self.enable_bar();
        }
        self.set_island(self.cfg.island.enabled);
        self.sync_desk();
    }

    /// Create / update / remove desktop boxes and widgets to match the config, and attach
    /// them to the (possibly rebuilt) wallpaper windows.
    /// Run the desktop's own player watch only while a music widget needs one and the
    /// island (which has its own) is off.
    fn sync_media(&mut self) {
        let wanted = self.island.is_none() && self.desk.as_ref().is_some_and(|d| d.shows("music"));
        if wanted && self.media.is_none() {
            // The watch calls back on its own thread: post to the host window directly.
            let host = HOST.with(|h| h.get()).0 as isize;
            self.media = Some(crate::media::MediaWorker::start(move || unsafe {
                let _ = PostMessageW(HWND(host as *mut _), WM_DESK_MEDIA, WPARAM(0), LPARAM(0));
            }));
        } else if !wanted {
            self.media = None;
        }
        // Show what is playing now.
        notify_media();
    }

    fn sync_desk(&mut self) {
        let want = self.cfg.desk.any();
        let viz_on = !self.cfg.desk.visualizer_off;
        self.wallpaper.set_overlay_wanted(want || viz_on);
        self.attach_viz();
        if !want {
            self.desk = None;
            return;
        }
        let look = bar::Settings::from(&self.cfg.bar).look();
        match &mut self.desk {
            Some(d) => {
                d.set_config(self.cfg.desk.clone());
                // Only rebuild on other screens / wallpaper: a widget toggle just adds or
                // removes its card (rebuilding all of them made every card flash).
                let screens = self.wallpaper.screens();
                if !d.same_screens(&screens) {
                    d.attach(screens);
                }
            }
            None => {
                let (_, scale) = primary_monitor();
                let mut d = crate::desk::Desk::new(self.gfx.clone(), HOST.with(|h| h.get()), self.cfg.desk.clone(), look, scale);
                d.attach(self.wallpaper.screens());
                self.desk = Some(d);
            }
        }
        // Keep the positions chosen for new cards (below the menu bar).
        self.fit_desk();
        self.sync_media();
    }

    /// Pin / unpin an app in MyDock's start menu (kept in our config, since Windows 11 does
    /// not let other apps change its own Start pins).
    fn set_start_pin(&mut self, name: &str, on: bool) {
        let same = |s: &String| s.eq_ignore_ascii_case(name);
        self.cfg.start_pins_added.retain(|s| !same(s));
        self.cfg.start_pins_removed.retain(|s| !same(s));
        // Re-resolve without our own change for this item to see what Windows says.
        self.catalog.set_own_pins(&self.cfg.start_pins_added, &self.cfg.start_pins_removed);
        let windows_has = self.catalog.is_pinned(name);
        if on && !windows_has {
            self.cfg.start_pins_added.push(name.to_string());
        } else if !on && windows_has {
            self.cfg.start_pins_removed.push(name.to_string());
        }
        self.catalog.set_own_pins(&self.cfg.start_pins_added, &self.cfg.start_pins_removed);
        self.cfg.save();
        self.remember_pins();
    }

    /// A step of the Alt+Tab switcher (see WM_SWITCH).
    fn switch(&mut self, cmd: usize) {
        match cmd {
            1 | 2 => match &mut self.switcher {
                Some(s) => s.step(&self.gfx, cmd == 1),
                None => {
                    self.switcher = crate::switcher::Switcher::new(&self.comp, &self.gfx, &mut self.bars, self.hinstance, cmd == 1);
                }
            },
            0 => {
                if let Some(s) = self.switcher.take() {
                    s.commit();
                }
            }
            4 => {
                if let Some(s) = &mut self.switcher {
                    s.quit_selected(&self.gfx);
                }
            }
            5 => {
                if let Some(s) = &mut self.switcher {
                    s.hide_selected(&self.gfx);
                }
            }
            _ => self.switcher = None,
        }
        if self.switcher.as_ref().is_some_and(|s| s.is_empty()) {
            self.switcher = None;
        }
    }

    /// Give an app a custom dock icon (an image file), or its own back.
    fn set_custom_icon(&mut self, id: &str, path: Option<String>) {
        if id.is_empty() {
            return;
        }
        match path {
            Some(p) => {
                self.cfg.bar.icons.insert(id.to_lowercase(), p);
            }
            None => {
                self.cfg.bar.icons.remove(&id.to_lowercase());
            }
        }
        self.cfg.save();
        self.bars.set_icons(self.cfg.bar.icons.clone().into_iter().collect());
    }

    /// Keep an app in the dock, or remove it.
    fn dock_pin(&mut self, pin: crate::config::DockPin, on: bool) {
        self.cfg.bar.pinned.retain(|p| !p.id.eq_ignore_ascii_case(&pin.id));
        if on && !pin.id.is_empty() {
            self.cfg.bar.pinned.push(pin);
        }
        self.cfg.save();
        self.bars.set_pins(self.cfg.bar.pinned.clone());
    }

    /// Mirror the pinned list for menus that cannot borrow the app state.
    fn remember_pins(&mut self) {
        let names = if self.catalog.has_pins() { self.catalog.pinned.iter().map(|e| e.parsing_name().to_lowercase()).collect() } else { Vec::new() };
        PINNED_NAMES.with(|p| *p.borrow_mut() = names);
    }

    /// The island's music button: open the chosen music app (bring it to the front if it is
    /// already running), or the built-in YouTube Music panel.
    fn open_music_app(&mut self) {
        let name = self.cfg.island.music_app.clone();
        if name.is_empty() {
            self.toggle_music();
            return;
        }
        let Some(entry) = self.catalog.find(&name) else {
            // Uninstalled: fall back to the built-in player.
            self.toggle_music();
            return;
        };
        if !crate::bar::activate_app(&entry.window_id()) {
            entry.launch();
        }
    }

    /// Set (and remember) the wallpaper: image, video, or a Wallpaper Engine web page.
    fn set_wallpaper(&mut self, path: Option<PathBuf>) {
        self.cfg.wallpaper = path.clone();
        self.cfg.save();
        self.wallpaper.set(path);
        self.sync_desk();
        self.sync_web_audio();
    }

    /// Run the spectrum feed while a web wallpaper is set.
    fn sync_web_audio(&self) {
        let host = HOST.with(|h| h.get());
        unsafe {
            if self.wallpaper.has_web() {
                SetTimer(host, TIMER_WEB_AUDIO, 33, None);
            } else {
                let _ = KillTimer(host, TIMER_WEB_AUDIO);
            }
        }
    }

    /// Show / hide the YouTube Music panel (created on first use).
    fn toggle_music(&mut self) {
        if self.music.is_none() {
            let (monitor, scale) = primary_monitor();
            match crate::musicpanel::MusicPanel::new(self.hinstance, monitor, scale) {
                Ok(m) => {
                    m.show();
                    self.music = Some(m);
                }
                Err(e) => log!("music panel failed: {e}"),
            }
            return;
        }
        if let Some(m) = &self.music {
            m.toggle();
        }
    }

    /// Create / attach / remove the desktop music visualizer (on the cards' monitor).
    fn attach_viz(&mut self) {
        let host = HOST.with(|h| h.get());
        if self.cfg.desk.visualizer_off {
            self.viz = None;
            unsafe {
                let _ = KillTimer(host, TIMER_VIZ);
            }
            return;
        }
        let screens = self.wallpaper.screens();
        let monitors = crate::desk::ordered_monitors(screens.iter().map(|s| s.monitor).collect());
        let target = monitors.get(self.cfg.desk.monitor).or(monitors.first()).copied();
        let screen = target.and_then(|m| screens.iter().find(|s| s.monitor.left == m.left && s.monitor.top == m.top));
        let (_, scale) = primary_monitor();
        let viz = self.viz.get_or_insert_with(|| crate::viz::Viz::new(self.gfx.clone(), scale));
        if viz.attached_to(screen) {
            return;
        }
        viz.attach(screen);
        self.viz_fast = false;
        unsafe {
            SetTimer(host, TIMER_VIZ, 300, None);
        }
    }

    /// Save desk changes made by the user (dragging, folding, closing from its menu).
    /// Take the desk's own copy of its settings (cards moved, tasks ticked) before changing
    /// them from elsewhere, so nothing it changed is lost.
    fn pull_desk(&mut self) {
        if let Some(d) = &self.desk {
            self.cfg.desk = d.cfg.clone();
        }
    }

    fn save_desk(&mut self) {
        let Some(d) = &mut self.desk else { return };
        if !d.take_dirty() {
            return;
        }
        self.cfg.desk = d.cfg.clone();
        self.cfg.save();
        if !self.cfg.desk.any() {
            self.desk = None;
            self.wallpaper.set_overlay_wanted(false);
        }
    }

    /// Create (on the primary monitor) or remove the dynamic island.
    fn set_island(&mut self, on: bool) {
        self.island = None;
        if !on {
            self.sync_media();
            return;
        }
        let (monitor, scale) = primary_monitor();
        let look = bar::Settings::from(&self.cfg.bar).look();
        crate::island::NOTCH.store(self.notch(), Ordering::Relaxed);
        match Island::new(&self.comp, self.hinstance, monitor, scale, look, self.analyzer.latest.clone(), self.cfg.island.notifications) {
            Ok(mut i) => {
                if !self.cfg.island.glow {
                    i.set_glow(&self.comp, false);
                }
                self.island = Some(i);
            }
            Err(e) => log!("island failed: {e}"),
        }
    }

    /// The island sits in the menu bar (when the bar and its menu bar are on).
    fn notch(&self) -> bool {
        self.cfg.bar.enabled && self.cfg.bar.menubar
    }

    /// The menu bar came or went: rebuild the island at its new height.
    fn refit_island(&mut self) {
        if self.island.is_some() && crate::island::NOTCH.load(Ordering::Relaxed) != self.notch() {
            self.set_island(true);
        }
        self.fit_desk();
    }

    /// Keep the desktop cards below the menu bar.
    fn fit_desk(&mut self) {
        let inset = if self.notch() { bar::menubar::HEIGHT } else { 0.0 };
        if let Some(d) = &mut self.desk {
            d.set_top_inset(inset);
        }
        self.save_desk();
    }

    fn apply_look(&mut self) {
        let settings = bar::Settings::from(&self.cfg.bar);
        self.bars.update_settings(settings);
        crate::menu::set_look(settings.look());
        if let Some(i) = &self.island {
            i.set_look(settings.look());
        }
        if let Some(d) = &mut self.desk {
            d.set_look(settings.look());
        }
    }
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    static HOST: std::cell::Cell<HWND> = const { std::cell::Cell::new(HWND(std::ptr::null_mut())) };
    /// Explorer's taskbar window; a change means Explorer really restarted (as opposed to
    /// the "TaskbarCreated" broadcast our own tray host sends to collect icons).
    static EXPLORER: std::cell::Cell<HWND> = const { std::cell::Cell::new(HWND(std::ptr::null_mut())) };
}

fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|cell| cell.try_borrow_mut().ok().and_then(|mut g| g.as_mut().map(f)))
}

/// Messages for our bar windows are routed here so they can reach the shared app state.
pub fn bar_event(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
    let result = with_app(|a| {
        let r = a.bars.handle(hwnd, msg, wp, lp);
        // A window closing may have made its app a recent one: keep that list.
        if let Some(recent) = a.bars.take_recents() {
            a.cfg.bar.recent = recent;
            a.cfg.save();
        }
        r
    })?;
    match result {
        BarResult::Unhandled => None,
        BarResult::Handled => Some(LRESULT(0)),
        BarResult::ShowMenu => {
            show_menu(HOST.with(|h| h.get()));
            Some(LRESULT(0))
        }
        BarResult::StartMenu(bar_rect, scale) => {
            open_start_menu(bar_rect, scale, false);
            Some(LRESULT(0))
        }
        BarResult::AppsView(bar_rect, scale) => {
            open_start_menu(bar_rect, scale, true);
            Some(LRESULT(0))
        }
        BarResult::TrayOverflow(anchor, scale) => {
            open_tray_overflow(anchor, scale);
            Some(LRESULT(0))
        }
        BarResult::ItemMenu(task, pin, pinned) => {
            let custom = with_app(|a| a.cfg.bar.icons.contains_key(&pin.id.to_lowercase())).unwrap_or(false);
            match crate::bar::task_menu(hwnd, task, &pin, pinned, custom) {
                bar::MenuChoice::Keep => with_app(|a| a.dock_pin(pin, true)),
                bar::MenuChoice::Remove => with_app(|a| a.dock_pin(pin, false)),
                bar::MenuChoice::ChangeIcon(id) => {
                    if let Some(path) = pick_icon(hwnd) {
                        with_app(|a| a.set_custom_icon(&id, Some(path.to_string_lossy().into_owned())));
                    }
                    None
                }
                bar::MenuChoice::ResetIcon(id) => with_app(|a| a.set_custom_icon(&id, None)),
                bar::MenuChoice::Nothing => None,
            };
            Some(LRESULT(0))
        }
        BarResult::DownloadsMenu => {
            bar::stacks::downloads_menu(hwnd);
            Some(LRESULT(0))
        }
        BarResult::BatteriesMenu(anchor) => {
            let list = with_app(|a| a.bars.batteries().to_vec()).unwrap_or_default();
            if let bar::batteries::Choice::Remove = bar::batteries::menu(hwnd, anchor, &list) {
                handle_command(hwnd, ID_DEVICE_BATTERIES);
            }
            Some(LRESULT(0))
        }
        BarResult::TopMenu(mut hit, mut anchor, target, name) => {
            // Resting on a neighbouring title (or Left / Right) moves to its menu, like macOS.
            loop {
                let titles = with_app(|a| a.bars.menu_titles(anchor)).unwrap_or_default();
                if let Some(current) = titles.iter().position(|t| t.0 == hit) {
                    crate::menu::switch_zones(titles.iter().map(|t| t.1).collect(), current);
                }
                // The open menu's title stays lit.
                with_app(|a| a.bars.top_menu_moved(anchor, hit));
                match hit {
                    bar::menubar::TopHit::Logo => logo_menu(hwnd, anchor),
                    bar::menubar::TopHit::App => bar::menubar::run_menu(hwnd, None, anchor, target, &name),
                    bar::menubar::TopHit::Menu(k) => bar::menubar::run_menu(hwnd, Some(k), anchor, target, &name),
                    _ => {}
                }
                let Some(next) = crate::menu::take_switch().and_then(|j| titles.get(j)) else { break };
                hit = next.0;
                anchor = next.2;
            }
            with_app(|a| a.bars.top_menu_closed());
            Some(LRESULT(0))
        }
        BarResult::Spotlight => {
            open_spotlight();
            Some(LRESULT(0))
        }
        BarResult::WifiMenu(anchor) => {
            bar::net::wifi_menu(hwnd, anchor, (HOST.with(|h| h.get()).0 as isize, WM_WIFI_SCANNED));
            with_app(|a| a.bars.top_menu_closed());
            Some(LRESULT(0))
        }
        BarResult::BatteryMenu(anchor) => {
            bar::net::battery_menu(hwnd, anchor);
            with_app(|a| a.bars.top_menu_closed());
            Some(LRESULT(0))
        }
        BarResult::Calendar(anchor, scale) => {
            open_calendar(anchor, scale);
            Some(LRESULT(0))
        }
        BarResult::ControlCenter(anchor, scale) => {
            open_control(anchor, scale);
            Some(LRESULT(0))
        }
        BarResult::AiUsage(anchor, scale) => {
            open_ai(anchor, scale);
            Some(LRESULT(0))
        }
        BarResult::TrashMenu => {
            bar::stacks::trash_menu(hwnd);
            Some(LRESULT(0))
        }
        BarResult::PinsChanged => {
            with_app(|a| {
                a.cfg.bar.pinned = a.bars.pins().to_vec();
                a.cfg.save();
            });
            Some(LRESULT(0))
        }
    }
}

/// Files dragged over / dropped on a bar (from its drop target).
pub fn bar_drop(hwnd: HWND, phase: bar::stacks::DropPhase, pt: POINT, files: &[String]) -> Option<(windows::Win32::System::Ole::DROPEFFECT, Option<bar::stacks::DropAction>)> {
    with_app(|a| a.bars.drop_files(hwnd, phase, pt, files))
}

pub fn run() -> Result<()> {
    unsafe {
        let hinstance: HINSTANCE = GetModuleHandleW(PCWSTR::null())?.into();
        let class = w!("MyDock.Host");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinstance,
            lpszClassName: class,
            hIcon: app_icon(GetSystemMetrics(SM_CXICON)),
            ..Default::default()
        };
        if RegisterClassW(&wc) == 0 {
            return Err(Error::from_win32());
        }
        // A hidden top-level window (not message-only) so we receive broadcasts such as
        // WM_DISPLAYCHANGE and "TaskbarCreated".
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class,
            w!("MyDock"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            HWND::default(),
            HMENU::default(),
            hinstance,
            None,
        )?;
        HOST.with(|h| h.set(hwnd));
        EXPLORER.with(|e| e.set(bar::explorer_tray().unwrap_or_default()));
        MSG_TASKBAR_CREATED.store(RegisterWindowMessageW(w!("TaskbarCreated")), Ordering::Relaxed);
        crate::launch::allow_messages(hwnd, &[MSG_TASKBAR_CREATED.load(Ordering::Relaxed), WM_SETTINGCHANGE, WM_DISPLAYCHANGE]);

        let gfx = Rc::new(Gfx::new()?);
        let cfg = Config::load();
        crate::i18n::set(&cfg.language);
        SWITCHER_ON.store(cfg.bar.app_switcher, Ordering::Relaxed);
        SPOTLIGHT_ON.store(cfg.bar.spotlight, Ordering::Relaxed);
        WIN_SPOTLIGHT.store(cfg.bar.win_spotlight, Ordering::Relaxed);
        let wallpaper = Wallpaper::new(hinstance, gfx.clone())?;
        let comp = Rc::new(Comp::new(&gfx)?);
        let bars = Bars::new(hinstance, gfx.clone(), comp.clone())?;
        crate::popup::register(hinstance);
        APP.with(|c| {
            *c.borrow_mut() = Some(App {
                hinstance,
                cfg,
                gfx,
                comp,
                wallpaper,
                bars,
                catalog: Catalog::new({
                    let host = hwnd.0 as isize;
                    move || {
                        let _ = PostMessageW(HWND(host as *mut _), WM_ICONS, WPARAM(0), LPARAM(0));
                    }
                }),
                popup: None,
                start_closed_at: None,
                island: None,
                media: None,
                desk: None,
                music: None,
                analyzer: crate::audio::Analyzer::start(),
                viz: None,
                viz_fast: false,
                closing: Vec::new(),
                switcher: None,
            })
        });

        add_tray(hwnd);
        with_app(|a| {
            let path = a.cfg.wallpaper.clone();
            let secondary = a.cfg.wallpaper_secondary_animated;
            a.wallpaper.set_animate_secondary(secondary);
            a.wallpaper.set(path);
            a.sync_web_audio();
            if a.cfg.bar.enabled {
                a.enable_bar();
            } else if a.cfg.taskbar_autohide_backup.is_some() {
                // Previous run was killed while the system taskbar was hidden.
                a.disable_bar();
            }
            crate::island::COMP.with(|c| *c.borrow_mut() = Some(a.comp.clone()));
            // Fetch the user's Windows Start pins in the background so the menu opens ready,
            // then preload icons a few seconds later.
            a.catalog.request_pins();
            let (added, removed) = (a.cfg.start_pins_added.clone(), a.cfg.start_pins_removed.clone());
            a.catalog.set_own_pins(&added, &removed);
            SetTimer(hwnd, TIMER_WARM, 5000, None);
            let on = a.cfg.island.enabled;
            a.set_island(on);
            a.sync_desk();
        });

        let hook = SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            HMODULE::default(),
            Some(on_foreground),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        );

        // On its own thread: a busy UI thread would get the hook removed by Windows.
        HOST_FOR_HOOKS.store(hwnd.0 as isize, Ordering::Relaxed);
        with_app(|a| crate::menu::init(a.comp.clone(), a.gfx.clone(), a.hinstance, a.bars.look()));
        schedule_update_checks(hwnd);
        // The first weather for the widgets, once things have settled (then every half hour).
        SetTimer(hwnd, TIMER_WEATHER, 4000, None);
        BATTERIES_ON.store(with_app(|a| a.cfg.bar.device_batteries).unwrap_or(true), Ordering::Relaxed);
        watch_batteries(hwnd);
        {
            let host = hwnd.0 as isize;
            let watcher = crate::aiusage::AiUsage::start(move || {
                let _ = PostMessageW(HWND(host as *mut _), WM_AI, WPARAM(0), LPARAM(0));
            });
            AI.with(|a| *a.borrow_mut() = Some(watcher));
        }
        let keys = crate::util::HookThread::start(WH_KEYBOARD_LL, Some(keyboard_hook));
        crate::hang::start(hwnd);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
            crate::hang::dispatching(&msg);
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let _ = UnhookWinEvent(hook);
        drop(keys);
    }
    Ok(())
}

unsafe extern "system" fn on_foreground(
    _hook: HWINEVENTHOOK,
    _event: u32,
    _hwnd: HWND,
    _obj: i32,
    _child: i32,
    _thread: u32,
    _time: u32,
) {
    with_app(|a| {
        a.bars.keep_system_hidden();
        a.bars.refresh(false);
        a.bars.check_fullscreen();
        a.bars.schedule_ime();
        a.wallpaper.update_pause();
        let App { island, comp, gfx, .. } = a;
        if let Some(i) = island {
            i.on_foreground(comp, gfx);
        }
    });
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if let Some(r) = crate::shellmenu::forward(msg, wp, lp) {
        return r;
    }
    match msg {
        crate::desk::WM_DESK_DRAG => {
            // The shell drag runs its own loop: outside the app borrow.
            if let Some(path) = with_app(|a| a.desk.as_ref().and_then(|d| d.item_path(wp.0))).flatten() {
                let on_card = crate::desk::drag_item(hwnd, &path);
                with_app(|a| {
                    if let Some(d) = &mut a.desk {
                        d.item_dragged(wp.0, on_card);
                    }
                    a.save_desk();
                });
            }
            LRESULT(0)
        }
        crate::desk::WM_DESK_DROP_HOVER => {
            let pt = crate::desk::unpack(lp);
            with_app(|a| {
                if let Some(d) = &mut a.desk {
                    d.drop_hover(pt, wp.0);
                }
            });
            LRESULT(0)
        }
        crate::desk::WM_DESK_DROP => {
            if let Some((pt, files, moving)) = crate::desk::take_drop() {
                with_app(|a| {
                    if let Some(d) = &mut a.desk {
                        d.files_dropped(pt, files, moving);
                    }
                    a.save_desk();
                });
            }
            LRESULT(0)
        }
        crate::desk::WM_DESK_MOUSE => {
            let pt = crate::desk::unpack(lp);
            with_app(|a| {
                if let Some(d) = &mut a.desk {
                    d.mouse(wp.0 as u32, pt);
                }
                a.save_desk();
            });
            LRESULT(0)
        }
        crate::desk::WM_DESK_WHEEL => {
            let pt = crate::desk::unpack(lp);
            with_app(|a| a.desk.as_mut().map(|d| d.wheel(wp.0 as u16 as i16, pt)));
            LRESULT(0)
        }
        crate::desk::WM_DESK_ICONS => {
            with_app(|a| a.desk.as_mut().map(|d| d.icons_arrived()));
            LRESULT(0)
        }
        crate::desk::WM_DESK_CHANGED => {
            SetTimer(hwnd, crate::desk::TIMER_DESK_RESCAN, 600, None);
            LRESULT(0)
        }
        WM_TIMER if wp.0 == TIMER_WEB_AUDIO => {
            with_app(|a| {
                if a.wallpaper.web_active() {
                    let spec = a.analyzer.snapshot();
                    a.wallpaper.push_audio(&spec);
                }
            });
            LRESULT(0)
        }
        WM_TIMER if wp.0 == TIMER_VIZ => {
            with_app(|a| {
                let spec = a.analyzer.snapshot();
                let accent = a.island.as_ref().map(|i| i.accent());
                let Some(v) = &mut a.viz else { return };
                if let Some(c) = accent {
                    v.set_accent(c);
                }
                let fast = v.tick(&spec);
                if fast != a.viz_fast {
                    a.viz_fast = fast;
                    unsafe {
                        SetTimer(hwnd, TIMER_VIZ, if fast { 33 } else { 300 }, None);
                    }
                }
            });
            LRESULT(0)
        }
        WM_TIMER if wp.0 == crate::desk::TIMER_DESK_TICK => {
            with_app(|a| a.desk.as_mut().map(|d| d.tick()));
            LRESULT(0)
        }
        WM_TIMER if wp.0 == crate::desk::TIMER_DESK_REAP => {
            with_app(|a| a.desk.as_mut().map(|d| d.reap()));
            LRESULT(0)
        }
        WM_TIMER if wp.0 == crate::desk::TIMER_DESK_ANIM => {
            with_app(|a| a.desk.as_mut().map(|d| d.finish_animation()));
            LRESULT(0)
        }
        WM_TIMER if wp.0 == crate::desk::TIMER_DESK_RESCAN => {
            let _ = KillTimer(hwnd, crate::desk::TIMER_DESK_RESCAN);
            with_app(|a| a.desk.as_mut().map(|d| d.rescan()));
            LRESULT(0)
        }
        WM_TRAY => {
            let event = (lp.0 as u32) & 0xFFFF;
            if event == WM_RBUTTONUP || event == WM_LBUTTONUP {
                show_menu(hwnd);
            }
            LRESULT(0)
        }
        WM_TIMER if wp.0 == TIMER_REBUILD => {
            let _ = KillTimer(hwnd, TIMER_REBUILD);
            with_app(|a| a.rebuild());
            LRESULT(0)
        }
        WM_CLOSE_POPUP => {
            with_app(|a| {
                if let Some(p) = a.popup.take() {
                    if matches!(p, ActivePopup::Start(_)) {
                        a.start_closed_at = Some(Instant::now());
                    }
                    p.popup().fade_out(&a.comp);
                    a.closing.push(p);
                    SetTimer(hwnd, TIMER_CLOSING, 140, None);
                }
            });
            LRESULT(0)
        }
        WM_ICONS => {
            SetTimer(hwnd, TIMER_ICONS, 60, None);
            LRESULT(0)
        }
        WM_TIMER if wp.0 == TIMER_ICONS => {
            let _ = KillTimer(hwnd, TIMER_ICONS);
            with_app(|a| {
                a.remember_pins();
                if a.catalog.accept_icons(&a.gfx) > 0 {
                    let App { popup, gfx, catalog, .. } = a;
                    match popup {
                        Some(ActivePopup::Start(m)) => m.icons_arrived(),
                        Some(ActivePopup::Spotlight(s)) => s.draw(gfx, catalog),
                        _ => {}
                    }
                }
            });
            LRESULT(0)
        }
        WM_TIMER if wp.0 == TIMER_WARM => {
            let _ = KillTimer(hwnd, TIMER_WARM);
            with_app(|a| {
                a.catalog.refresh();
                a.catalog.warm_icons();
            });
            LRESULT(0)
        }
        WM_TIMER if wp.0 == TIMER_POPUP_ANIM => {
            crate::frames::took(hwnd, TIMER_POPUP_ANIM);
            let more = with_app(|a| {
                let App { gfx, popup, .. } = a;
                match popup {
                    Some(ActivePopup::Calendar(c)) => c.tick(gfx),
                    Some(ActivePopup::Control(c)) => c.tick(gfx),
                    _ => false,
                }
            })
            .unwrap_or(false);
            if !more {
                crate::frames::stop(hwnd, TIMER_POPUP_ANIM);
            }
            LRESULT(0)
        }
        WM_TIMER if wp.0 == TIMER_CLOSING => {
            let _ = KillTimer(hwnd, TIMER_CLOSING);
            with_app(|a| a.closing.clear());
            LRESULT(0)
        }
        WM_POWERBROADCAST => {
            with_app(|a| a.wallpaper.update_pause());
            LRESULT(1)
        }
        WM_START_PIN => {
            for (name, on) in PENDING_PINS.with(|p| std::mem::take(&mut *p.borrow_mut())) {
                with_app(|a| a.set_start_pin(&name, on));
            }
            LRESULT(0)
        }
        crate::settings::WM_SETTINGS_MSG => {
            settings_messages(hwnd);
            LRESULT(0)
        }
        WM_MUSIC_TOGGLE => {
            if wp.0 == 1 {
                with_app(|a| a.open_music_app());
            } else {
                with_app(|a| a.toggle_music());
            }
            LRESULT(0)
        }
        WM_IME_CHECK => {
            with_app(|a| a.bars.schedule_ime());
            LRESULT(0)
        }
        WM_SWITCH => {
            with_app(|a| a.switch(wp.0));
            LRESULT(0)
        }
        WM_SPOTLIGHT => {
            open_spotlight();
            LRESULT(0)
        }
        WM_APP_WINDOW => {
            next_app_window(wp.0 == 1);
            LRESULT(0)
        }
        WM_OPEN_START if wp.0 == 1 => {
            open_spotlight();
            LRESULT(0)
        }
        WM_OPEN_START => {
            // In a fullscreen game the bar is hidden: bring it up with the menu, like Windows.
            with_app(|a| a.bars.reveal());
            if let Some(Some((rect, s))) = with_app(|a| a.bars.bar_at_cursor()) {
                open_start_menu(rect, s, false);
            }
            LRESULT(0)
        }
        WM_DISPLAYCHANGE => {
            SetTimer(hwnd, TIMER_REBUILD, 500, None);
            LRESULT(0)
        }
        WM_UPDATE => {
            on_update_checked(hwnd, wp.0 == 1);
            LRESULT(0)
        }
        WM_DESK_MEDIA => {
            with_app(|a| {
                let media = match (&a.island, &a.media) {
                    (Some(i), _) => Some(i.media()),
                    (None, Some(w)) => w.latest.lock().ok().map(|m| m.clone()),
                    _ => None,
                }
                .filter(|m| !m.title.is_empty());
                if let Some(d) = &mut a.desk {
                    d.set_media(media);
                }
            });
            LRESULT(0)
        }
        WM_WEATHER => {
            on_weather();
            LRESULT(0)
        }
        WM_BATTERIES => {
            if let Some(list) = BATTERIES.lock().ok().and_then(|mut b| b.take()) {
                with_app(|a| a.bars.set_batteries(list));
            }
            LRESULT(0)
        }
        WM_TIMER if wp.0 == TIMER_WEATHER => {
            refresh_weather();
            LRESULT(0)
        }
        m if m == crate::desk::WM_DESK_MEDIA_CMD => {
            // Through the island's player watch (the session shown); without the island,
            // the media keys every player understands.
            let sent = with_app(|a| {
                let cmd = || match wp.0 {
                    0 => crate::media::Cmd::Prev,
                    1 => crate::media::Cmd::PlayPause,
                    _ => crate::media::Cmd::Next,
                };
                match (&a.island, &a.media) {
                    (Some(island), _) => island.media_cmd(cmd()),
                    (None, Some(w)) => w.send(cmd()),
                    _ => return false,
                }
                true
            })
            .unwrap_or(false);
            if !sent {
                use windows::Win32::UI::Input::KeyboardAndMouse::{VK_MEDIA_NEXT_TRACK, VK_MEDIA_PLAY_PAUSE, VK_MEDIA_PREV_TRACK};
                let key = match wp.0 {
                    0 => VK_MEDIA_PREV_TRACK,
                    1 => VK_MEDIA_PLAY_PAUSE,
                    _ => VK_MEDIA_NEXT_TRACK,
                };
                bar::send_keys(&[key]);
            }
            LRESULT(0)
        }
        m if m == crate::desk::WM_DESK_EDIT => {
            crate::settings::show_tab(&format!("widgets:{}", wp.0));
            let was_open = crate::settings::is_open();
            open_settings();
            if was_open {
                push_settings();
            }
            LRESULT(0)
        }
        WM_WIFI_SCANNED => {
            bar::net::scanned();
            LRESULT(0)
        }
        WM_AI => {
            if let Some(summary) = AI.with(|a| a.borrow().as_ref().map(|w| w.latest())) {
                with_app(|a| {
                    a.bars.set_ai(summary.present.then(|| (summary.rate5, summary.tightest())));
                    if let Some(d) = &mut a.desk {
                        d.set_ai(summary.clone());
                    }
                    if let Some(ActivePopup::Ai(p)) = &mut a.popup {
                        p.set_summary(summary.clone());
                        p.draw(&a.gfx);
                    }
                });
            }
            LRESULT(0)
        }
        WM_UPDATE_READY => {
            if wp.0 == 1 && crate::update::relaunch() {
                // The new exe waits for us to exit, then takes over.
                let _ = DestroyWindow(hwnd);
            } else {
                let err = UPDATE_ERROR.lock().map(|e| e.clone()).unwrap_or_default();
                let t = crate::util::wide(crate::i18n::fill(crate::i18n::tr("更新失败：{}"), &[&err]));
                MessageBoxW(hwnd, PCWSTR(t.as_ptr()), w!("MyDock"), MB_OK | MB_ICONWARNING);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            remove_tray(hwnd);
            if let Some(mut app) = APP.with(|c| c.try_borrow_mut().ok().and_then(|mut g| g.take())) {
                app.island = None;
                app.popup = None;
                app.wallpaper.set(None);
                app.disable_bar(); // config keeps bar.enabled for next start
            }
            PostQuitMessage(0);
            LRESULT(0)
        }
        m if m != 0 && m == MSG_TASKBAR_CREATED.load(Ordering::Relaxed) => {
            add_tray(hwnd);
            let explorer = bar::explorer_tray().unwrap_or_default();
            if explorer != EXPLORER.with(|e| e.get()) {
                // Explorer restarted: desktop windows and taskbar are all new.
                log!("explorer restarted");
                EXPLORER.with(|e| e.set(explorer));
                SetTimer(hwnd, TIMER_REBUILD, 1500, None);
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

// ---------------------------------------------------------------------------------------
// Tray icon & menu
// ---------------------------------------------------------------------------------------

fn tray_data(hwnd: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ID,
        ..Default::default()
    }
}

fn add_tray(hwnd: HWND) {
    unsafe {
        let mut nid = tray_data(hwnd);
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.uCallbackMessage = WM_TRAY;
        nid.hIcon = app_icon(GetSystemMetrics(SM_CXSMICON));
        let tip: Vec<u16> = "MyDock".encode_utf16().collect();
        nid.szTip[..tip.len()].copy_from_slice(&tip);
        let _ = Shell_NotifyIconW(NIM_ADD, &nid);
    }
}

/// MyDock's icon (resource 1) at `size` px; the system default if missing.
pub fn app_icon(size: i32) -> HICON {
    unsafe {
        let module: HINSTANCE = GetModuleHandleW(PCWSTR::null()).map(Into::into).unwrap_or_default();
        LoadImageW(module, PCWSTR(1 as *const u16), IMAGE_ICON, size, size, LR_DEFAULTCOLOR)
            .map(|h| HICON(h.0))
            .unwrap_or_else(|_| LoadIconW(HINSTANCE::default(), IDI_APPLICATION).unwrap_or_default())
    }
}

fn remove_tray(hwnd: HWND) {
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &tray_data(hwnd));
    }
}

fn show_menu(hwnd: HWND) {
    let Some((has_wallpaper, bar_on, style, magnify, transparency, island_on, desk)) = with_app(|a| {
        (a.cfg.wallpaper.is_some(), a.cfg.bar.enabled, a.cfg.bar.style, a.cfg.bar.magnify, a.cfg.bar.transparency, a.cfg.island.enabled, a.cfg.desk.clone())
    }) else {
        return;
    };
    let notifications = with_app(|a| a.cfg.island.notifications).unwrap_or(true);
    let (music_apps, music_choice) = with_app(|a| {
        let mut apps = a.catalog.music_apps();
        apps.truncate(MUSIC_APPS_MAX);
        (apps, a.cfg.island.music_app.clone())
    })
    .unwrap_or_default();
    let checked = |on: bool| if on { MF_STRING | MF_CHECKED } else { MF_STRING };
    let cmd = unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let Ok(sub) = CreatePopupMenu() else { return };

        let _ = AppendMenuW(menu, MF_STRING, ID_SETTINGS, &crate::i18n::h("设置…"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, ID_MUSIC, w!("YouTube Music"));
        // Which app the island's music button opens.
        if let Ok(msub) = CreatePopupMenu() {
            let builtin = music_choice.is_empty() || !music_apps.iter().any(|e| e.parsing_name().eq_ignore_ascii_case(&music_choice));
            let _ = AppendMenuW(msub, checked(builtin), ID_MUSIC_APP_BASE, &crate::i18n::h("内置 YouTube Music"));
            if !music_apps.is_empty() {
                let _ = AppendMenuW(msub, MF_SEPARATOR, 0, PCWSTR::null());
            }
            for (i, e) in music_apps.iter().enumerate() {
                let label = wide(&e.name);
                let on = e.parsing_name().eq_ignore_ascii_case(&music_choice);
                let _ = AppendMenuW(msub, checked(on), ID_MUSIC_APP_BASE + 1 + i, PCWSTR(label.as_ptr()));
            }
            let _ = AppendMenuW(menu, MF_POPUP, msub.0 as usize, &crate::i18n::h("灵动岛音乐按钮打开"));
        }
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, ID_TASKMGR, &crate::i18n::h("任务管理器"));
        let _ = AppendMenuW(menu, MF_STRING, ID_TASKBAR_SETTINGS, &crate::i18n::h("任务栏设置"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, ID_PICK, &crate::i18n::h("选择壁纸（图片 / 视频）…"));
        let _ = AppendMenuW(menu, MF_STRING, ID_DEFAULT_WALL, &crate::i18n::h("MyDock 默认壁纸"));
        let _ = AppendMenuW(menu, MF_STRING, ID_WE_LIBRARY, &crate::i18n::h("Wallpaper Engine 壁纸库…"));
        let multi = crate::wallpaper::monitors().len() > 1;
        let secondary = with_app(|a| a.cfg.wallpaper_secondary_animated).unwrap_or(false);
        let _ = AppendMenuW(menu, checked(secondary) | if multi { MF_STRING } else { MF_GRAYED }, ID_SECONDARY_ANIM, &crate::i18n::h("副屏也播放动态壁纸（视频 / 网页）"));
        let clear_flags = if has_wallpaper { MF_STRING } else { MF_STRING | MF_GRAYED };
        let _ = AppendMenuW(menu, clear_flags, ID_CLEAR, &crate::i18n::h("恢复系统壁纸"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());

        let _ = AppendMenuW(menu, checked(bar_on), ID_BAR_TOGGLE, &crate::i18n::h("使用 MyDock 任务栏"));
        for (i, (s, label)) in BarStyle::ALL.iter().enumerate() {
            let label = wide(crate::i18n::tr(label));
            let _ = AppendMenuW(sub, checked(*s == style), ID_STYLE_BASE + i, PCWSTR(label.as_ptr()));
        }
        let _ = AppendMenuW(menu, MF_POPUP, sub.0 as usize, &crate::i18n::h("任务栏样式"));
        if let Ok(tsub) = CreatePopupMenu() {
            for (i, (level, label)) in TRANSPARENCY_LEVELS.iter().enumerate() {
                let label = wide(crate::i18n::tr(label));
                let on = (transparency - level).abs() < 0.05;
                let _ = AppendMenuW(tsub, checked(on), ID_TRANSPARENCY_BASE + i, PCWSTR(label.as_ptr()));
            }
            let _ = AppendMenuW(menu, MF_POPUP, tsub.0 as usize, &crate::i18n::h("玻璃透明度"));
        }
        let _ = AppendMenuW(menu, checked(magnify), ID_MAGNIFY, &crate::i18n::h("图标悬停放大"));
        let (autohide, switcher, spotlight, menubar) = with_app(|a| (a.cfg.bar.autohide, a.cfg.bar.app_switcher, a.cfg.bar.spotlight, a.cfg.bar.menubar)).unwrap_or((false, true, true, true));
        let _ = AppendMenuW(menu, checked(menubar), ID_MENUBAR, &crate::i18n::h("顶部菜单栏"));
        let _ = AppendMenuW(menu, checked(autohide), ID_AUTOHIDE, &crate::i18n::h("自动隐藏程序坞"));
        let (group_apps, window_fan) = with_app(|a| (a.cfg.bar.group_apps, a.cfg.bar.window_fan)).unwrap_or((true, true));
        let _ = AppendMenuW(menu, checked(group_apps), ID_GROUP_APPS, &crate::i18n::h("同一应用的窗口合并为一个图标"));
        let _ = AppendMenuW(menu, checked(group_apps && window_fan) | if group_apps { MF_STRING } else { MF_GRAYED }, ID_WINDOW_FAN, &crate::i18n::h("悬停时扇形展开窗口"));
        let batteries_on = with_app(|a| a.cfg.bar.device_batteries).unwrap_or(true);
        let _ = AppendMenuW(menu, checked(batteries_on), ID_DEVICE_BATTERIES, &crate::i18n::h("程序坞显示无线设备电量"));
        let _ = AppendMenuW(menu, checked(switcher), ID_SWITCHER, &crate::i18n::h("macOS 式 Alt+Tab"));
        let _ = AppendMenuW(menu, checked(spotlight), ID_SPOTLIGHT, &crate::i18n::h("Spotlight 搜索（Alt+空格）"));
        let _ = AppendMenuW(menu, checked(island_on), ID_ISLAND, &crate::i18n::h("灵动岛"));
        let _ = AppendMenuW(menu, checked(island_on && notifications) | if island_on { MF_STRING } else { MF_GRAYED }, ID_NOTIFICATIONS, &crate::i18n::h("灵动岛显示系统通知"));
        let _ = AppendMenuW(menu, MF_STRING, ID_DND_SETTINGS, &crate::i18n::h("隐藏系统通知弹窗（开启「请勿打扰」）…"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, checked(desk.boxes), ID_DESK_BOXES, &crate::i18n::h("桌面收纳（按类型自动整理）"));
        let _ = AppendMenuW(menu, checked(desk.hide_icons), ID_HIDE_ICONS, &crate::i18n::h("隐藏桌面图标"));
        if let Ok(wsub) = CreatePopupMenu() {
            // Add a widget of a kind (shown ticked when one is on the desktop).
            for (i, (id, label)) in crate::desk::KINDS.iter().enumerate() {
                let label = wide(crate::i18n::tr(label));
                let on = desk.items.iter().any(|w| w.kind == *id);
                let _ = AppendMenuW(wsub, checked(on), ID_ADD_WIDGET_BASE + i, PCWSTR(label.as_ptr()));
            }
            let _ = AppendMenuW(wsub, MF_SEPARATOR, 0, PCWSTR::null());
            let _ = AppendMenuW(wsub, MF_STRING, ID_EDIT_WIDGETS, &crate::i18n::h("编辑小组件…"));
            let _ = AppendMenuW(menu, MF_POPUP, wsub.0 as usize, &crate::i18n::h("桌面小组件"));
        }
        let _ = AppendMenuW(menu, checked(!desk.visualizer_off), ID_VIZ, &crate::i18n::h("桌面音乐律动"));
        let monitors = monitor_labels();
        if monitors.len() > 1 {
            if let Ok(msub) = CreatePopupMenu() {
                for (i, label) in monitors.iter().enumerate() {
                    let label = wide(label);
                    let _ = AppendMenuW(msub, checked(desk.monitor == i), ID_DESK_SCREEN_BASE + i, PCWSTR(label.as_ptr()));
                }
                let _ = AppendMenuW(menu, MF_POPUP, msub.0 as usize, &crate::i18n::h("收纳盒、组件和律动放在"));
            }
        }
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, checked(crate::autostart::is_enabled()), ID_AUTOSTART, &crate::i18n::h("开机自动启动"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let update = crate::util::wide(update_label());
        let _ = AppendMenuW(menu, MF_STRING, ID_UPDATE, PCWSTR(update.as_ptr()));
        let _ = AppendMenuW(menu, MF_STRING, ID_EXIT, &crate::i18n::h("退出 MyDock"));

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let cmd = crate::menu::track_popup_menu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN,
            pt.x,
            pt.y,
            0,
            hwnd,
            None,
        );
        let _ = DestroyMenu(menu); // also destroys the submenu
        let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
        cmd.0 as usize
    };
    if (ID_MUSIC_APP_BASE..=ID_MUSIC_APP_BASE + MUSIC_APPS_MAX).contains(&cmd) {
        let pick = if cmd == ID_MUSIC_APP_BASE { None } else { music_apps.get(cmd - ID_MUSIC_APP_BASE - 1) };
        with_app(|a| {
            a.cfg.island.music_app = pick.map(|e| e.parsing_name()).unwrap_or_default();
            a.cfg.save();
        });
        return;
    }
    handle_command(hwnd, cmd);
}

/// "主屏幕", "屏幕 2（右侧）"… in the order the desk uses.
fn monitor_labels() -> Vec<String> {
    let monitors = crate::desk::ordered_monitors(crate::wallpaper::monitors());
    monitors
        .iter()
        .enumerate()
        .map(|(i, m)| {
            if i == 0 {
                crate::i18n::tr("主屏幕").to_string()
            } else {
                use crate::i18n::tr;
                let side = if m.left >= monitors[0].right { tr("右侧") } else if m.right <= monitors[0].left { tr("左侧") } else if m.top >= monitors[0].bottom { tr("下方") } else { tr("上方") };
                crate::i18n::fill(tr("屏幕 {}（{}）"), &[&(i + 1), &side])
            }
        })
        .collect()
}

fn open_settings() {
    let (monitor, scale) = primary_monitor();
    let hinstance = with_app(|a| a.hinstance).unwrap_or_default();
    let host = HOST.with(|h| h.get());
    unsafe {
        crate::settings::open(hinstance, host, monitor, scale, app_icon(GetSystemMetrics(SM_CXICON)));
    }
}

/// Everything the settings page shows (and the command ids it sends back).
fn settings_state() -> Option<String> {
    let labels = monitor_labels();
    let autostart = crate::autostart::is_enabled();
    with_app(|a| {
        let keys = ["glass", "gradient", "acrylic", "blur", "transparent"];
        let styles: Vec<serde_json::Value> = BarStyle::ALL
            .iter()
            .map(|(s, label)| {
                let key = match s {
                    BarStyle::Glass => keys[0],
                    BarStyle::Gradient => keys[1],
                    BarStyle::Acrylic => keys[2],
                    BarStyle::Blur => keys[3],
                    BarStyle::Transparent => keys[4],
                };
                serde_json::json!({ "key": key, "label": crate::i18n::tr(label) })
            })
            .collect();
        let style = BarStyle::ALL.iter().position(|(s, _)| *s == a.cfg.bar.style).unwrap_or(0);
        let transparency = TRANSPARENCY_LEVELS.iter().position(|(l, _)| (a.cfg.bar.transparency - l).abs() < 0.05).unwrap_or(2);
        let mut apps = a.catalog.music_apps();
        apps.truncate(MUSIC_APPS_MAX);
        let music_apps: Vec<serde_json::Value> = apps.iter().map(|e| serde_json::json!({ "id": e.parsing_name(), "name": e.name })).collect();
        let label_list = |list: &[(&str, &'static str)]| list.iter().map(|(id, name)| serde_json::json!({ "id": id, "name": crate::i18n::tr(name) })).collect::<Vec<_>>();
        let widgets = serde_json::json!({
            "items": a.cfg.desk.items,
            "kinds": label_list(&crate::desk::KINDS),
            "sizes": label_list(&crate::desk::SIZES),
            "styles": label_list(&crate::desk::STYLES),
            "colors": crate::desk::COLORS.iter().map(|((r, g, b), name)| serde_json::json!({ "name": crate::i18n::tr(name), "css": format!("rgb({},{},{})", (r * 255.0) as u8, (g * 255.0) as u8, (b * 255.0) as u8) })).collect::<Vec<_>>(),
            "scale": if a.cfg.desk.widget_scale > 0.0 { a.cfg.desk.widget_scale } else { 1.0 },
            "city": a.cfg.desk.weather_city,
            "place": a.cfg.desk.weather_place.as_ref().map(|p| p.2.clone()).unwrap_or_default(),
            "today": crate::desk::today(),
        });
        let wall = a.cfg.wallpaper.clone();
        let wall_name = wall.as_ref().map(|p| {
            // A Wallpaper Engine wallpaper by its title.
            crate::we::scan()
                .into_iter()
                .find(|i| i.wallpaper_path().as_deref() == Some(p.as_path()) || i.file.as_deref() == Some(p.as_path()))
                .map(|i| i.title)
                .unwrap_or_else(|| p.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default())
        });
        serde_json::json!({
            "version": env!("CARGO_PKG_VERSION"),
            "ids": {
                "bar_toggle": ID_BAR_TOGGLE, "magnify": ID_MAGNIFY, "autohide": ID_AUTOHIDE, "group_apps": ID_GROUP_APPS, "window_fan": ID_WINDOW_FAN, "device_batteries": ID_DEVICE_BATTERIES, "christmas_snow": ID_CHRISTMAS_SNOW, "apps_icon": ID_APPS_ICON, "menubar": ID_MENUBAR, "switcher": ID_SWITCHER, "spotlight": ID_SPOTLIGHT, "win_spotlight": ID_WIN_SPOTLIGHT, "island": ID_ISLAND, "notifications": ID_NOTIFICATIONS, "island_glow": ID_ISLAND_GLOW,
                "dnd": ID_DND_SETTINGS, "music": ID_MUSIC_SHOW_HIDE, "pick": ID_PICK, "default_wall": ID_DEFAULT_WALL, "library": ID_WE_LIBRARY,
                "secondary": ID_SECONDARY_ANIM, "clear": ID_CLEAR, "boxes": ID_DESK_BOXES, "hide_icons": ID_HIDE_ICONS, "viz": ID_VIZ,
                "autostart": ID_AUTOSTART, "exit": ID_EXIT, "taskmgr": ID_TASKMGR, "taskbar_settings": ID_TASKBAR_SETTINGS,
                "style_base": ID_STYLE_BASE, "transparency_base": ID_TRANSPARENCY_BASE,
                "desk_screen_base": ID_DESK_SCREEN_BASE,
            },
            "bar": {
                "enabled": a.cfg.bar.enabled, "magnify": a.cfg.bar.magnify, "autohide": a.cfg.bar.autohide, "menubar": a.cfg.bar.menubar,
                "group_apps": a.cfg.bar.group_apps, "window_fan": a.cfg.bar.window_fan, "device_batteries": a.cfg.bar.device_batteries, "apps_icon": a.cfg.bar.apps_icon,
                "christmas": if a.cfg.bar.christmas.is_empty() { "auto".to_string() } else { a.cfg.bar.christmas.clone() }, "christmas_snow": !a.cfg.bar.christmas_snow_off,
                "switcher": a.cfg.bar.app_switcher, "spotlight": a.cfg.bar.spotlight, "win_spotlight": a.cfg.bar.win_spotlight,
                "styles": styles, "style": style,
                "levels": TRANSPARENCY_LEVELS.iter().map(|(_, l)| crate::i18n::tr(l)).collect::<Vec<_>>(), "transparency": transparency,
            },
            "island": {
                "enabled": a.cfg.island.enabled, "notifications": a.cfg.island.notifications, "glow": a.cfg.island.glow,
                "music_app": a.cfg.island.music_app, "music_apps": music_apps,
                "music_open": crate::musicpanel::MusicPanel::is_open(),
            },
            "wallpaper": {
                "path": wall.as_ref().map(|p| p.display().to_string()), "name": wall_name,
                "secondary": a.cfg.wallpaper_secondary_animated, "multi": labels.len() > 1,
            },
            "desk": {
                "boxes": a.cfg.desk.boxes, "hide_icons": a.cfg.desk.hide_icons, "viz": !a.cfg.desk.visualizer_off, "widgets": widgets, "tab": crate::settings::take_tab(),
                "monitor": a.cfg.desk.monitor, "monitors": labels,
            },
            "autostart": autostart,
            "lang": crate::i18n::tag(),
            "language": a.cfg.language,
            "languages": crate::i18n::CHOICES.iter().map(|(id, name)| serde_json::json!({ "id": id, "name": crate::i18n::tr(name) })).collect::<Vec<_>>(),
        })
        .to_string()
    })
}

/// Run what the settings page asked for, then show it the new state.
fn settings_messages(host: HWND) {
    let mut changed = false;
    for msg in crate::settings::take_messages() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&msg) else { continue };
        if let Some(id) = v.get("id").and_then(|x| x.as_u64()) {
            handle_command(host, id as usize);
            changed = true;
        } else if let Some(app) = v.get("music_app").and_then(|x| x.as_str()) {
            with_app(|a| {
                a.cfg.island.music_app = app.to_string();
                a.cfg.save();
            });
            changed = true;
        } else if let Some(lang) = v.get("language").and_then(|x| x.as_str()) {
            crate::i18n::set(lang);
            with_app(|a| {
                a.cfg.language = lang.to_string();
                a.cfg.save();
                // Menus and popups are built when opened; the widgets show text all the time.
                if let Some(d) = &mut a.desk {
                    d.redraw();
                }
            });
            crate::settings::retitle();
            changed = true;
        } else if v.get("open").and_then(|x| x.as_str()) == Some("github") {
            unsafe {
                let _ = windows::Win32::UI::Shell::ShellExecuteW(HWND::default(), w!("open"), w!("https://github.com/tdjunwei/MyDock"), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
            }
        } else if v.get("ready").is_some() {
            changed = true;
        } else if let Some(mode) = v.get("christmas").and_then(|x| x.as_str()) {
            with_app(|a| {
                a.cfg.bar.christmas = match mode {
                    "on" | "off" => mode.to_string(),
                    _ => String::new(),
                };
                a.cfg.save();
                a.bars.update_settings(bar::Settings::from(&a.cfg.bar));
            });
            changed = true;
        } else if widget_edit(&v) {
            changed = true;
        } else if v.get("reset").is_some() {
            // Every part of MyDock reads its settings when it starts: save the defaults and
            // start over, as an update does.
            with_app(|a| {
                a.cfg = a.cfg.defaults_keeping_content();
                a.cfg.save();
            });
            if crate::update::relaunch() {
                unsafe {
                    let _ = DestroyWindow(host);
                }
                return;
            }
        }
    }
    if changed && crate::settings::is_open() {
        if let Some(state) = settings_state() {
            crate::settings::push_state(&state);
        }
    }
}

fn handle_command(hwnd: HWND, cmd: usize) {
    match cmd {
        ID_SETTINGS => open_settings(),
        ID_TASKMGR => {
            // Task Manager asks for admin rights: a plain CreateProcess fails with "elevation
            // required"; ShellExecute lets Windows elevate it.
            unsafe {
                let _ = windows::Win32::UI::Shell::ShellExecuteW(HWND::default(), w!("open"), w!("taskmgr.exe"), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
            }
        }
        ID_TASKBAR_SETTINGS => unsafe {
            let _ = windows::Win32::UI::Shell::ShellExecuteW(HWND::default(), w!("open"), w!("ms-settings:taskbar"), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
        },
        ID_PICK => {
            // No borrow is held while the modal dialog runs.
            if let Some(path) = pick_image(hwnd) {
                with_app(|a| a.set_wallpaper(Some(path)));
            }
        }
        ID_WE_LIBRARY => open_wallpaper_library(),
        ID_DEFAULT_WALL => {
            if let Some(path) = crate::config::default_wallpaper() {
                with_app(|a| a.set_wallpaper(Some(path)));
            }
        }
        ID_SECONDARY_ANIM => {
            with_app(|a| {
                a.cfg.wallpaper_secondary_animated = !a.cfg.wallpaper_secondary_animated;
                a.cfg.save();
                a.wallpaper.set_animate_secondary(a.cfg.wallpaper_secondary_animated);
                a.sync_desk();
                a.sync_web_audio();
            });
        }
        ID_CLEAR => {
            with_app(|a| a.set_wallpaper(None));
        }
        ID_BAR_TOGGLE => {
            with_app(|a| {
                a.cfg.bar.enabled = !a.cfg.bar.enabled;
                a.cfg.save();
                if a.cfg.bar.enabled {
                    a.enable_bar();
                } else {
                    a.disable_bar();
                }
                a.refit_island();
            });
        }
        ID_MAGNIFY => {
            with_app(|a| {
                a.cfg.bar.magnify = !a.cfg.bar.magnify;
                a.cfg.save();
                a.bars.update_settings(bar::Settings::from(&a.cfg.bar));
            });
        }
        ID_AUTOHIDE => {
            with_app(|a| {
                a.cfg.bar.autohide = !a.cfg.bar.autohide;
                a.cfg.save();
                a.bars.update_settings(bar::Settings::from(&a.cfg.bar));
            });
        }
        ID_APPS_ICON => {
            with_app(|a| {
                a.cfg.bar.apps_icon = !a.cfg.bar.apps_icon;
                a.cfg.save();
                a.bars.update_settings(bar::Settings::from(&a.cfg.bar));
            });
        }
        ID_CHRISTMAS_SNOW => {
            with_app(|a| {
                a.cfg.bar.christmas_snow_off = !a.cfg.bar.christmas_snow_off;
                a.cfg.save();
                a.bars.update_settings(bar::Settings::from(&a.cfg.bar));
            });
        }
        ID_DEVICE_BATTERIES => {
            with_app(|a| {
                a.cfg.bar.device_batteries = !a.cfg.bar.device_batteries;
                a.cfg.save();
                a.bars.update_settings(bar::Settings::from(&a.cfg.bar));
            });
            BATTERIES_ON.store(with_app(|a| a.cfg.bar.device_batteries).unwrap_or(true), Ordering::Relaxed);
        }
        ID_GROUP_APPS => {
            with_app(|a| {
                a.cfg.bar.group_apps = !a.cfg.bar.group_apps;
                a.cfg.save();
                a.bars.update_settings(bar::Settings::from(&a.cfg.bar));
            });
        }
        ID_WINDOW_FAN => {
            with_app(|a| {
                a.cfg.bar.window_fan = !a.cfg.bar.window_fan;
                a.cfg.save();
                a.bars.update_settings(bar::Settings::from(&a.cfg.bar));
            });
        }
        ID_UPDATE => check_update(hwnd, true),
        ID_MENUBAR => {
            with_app(|a| {
                a.cfg.bar.menubar = !a.cfg.bar.menubar;
                a.cfg.save();
                a.bars.update_settings(bar::Settings::from(&a.cfg.bar));
                a.refit_island();
            });
        }
        ID_SWITCHER => {
            with_app(|a| {
                a.cfg.bar.app_switcher = !a.cfg.bar.app_switcher;
                a.cfg.save();
                SWITCHER_ON.store(a.cfg.bar.app_switcher, Ordering::Relaxed);
            });
        }
        ID_WIN_SPOTLIGHT => {
            with_app(|a| {
                a.cfg.bar.win_spotlight = !a.cfg.bar.win_spotlight;
                a.cfg.save();
                WIN_SPOTLIGHT.store(a.cfg.bar.win_spotlight, Ordering::Relaxed);
            });
        }
        ID_SPOTLIGHT => {
            with_app(|a| {
                a.cfg.bar.spotlight = !a.cfg.bar.spotlight;
                a.cfg.save();
                SPOTLIGHT_ON.store(a.cfg.bar.spotlight, Ordering::Relaxed);
            });
        }
        ID_AUTOSTART => crate::autostart::set_enabled(!crate::autostart::is_enabled()),
        c if (ID_DESK_SCREEN_BASE..ID_DESK_SCREEN_BASE + 8).contains(&c) => {
            let index = c - ID_DESK_SCREEN_BASE;
            with_app(|a| {
                a.cfg.desk.monitor = index;
                a.cfg.desk.positions.clear();
                if let Some(d) = &mut a.desk {
                    d.move_to_monitor(index);
                }
                a.save_desk();
                a.cfg.save();
                a.attach_viz();
            });
        }
        ID_MUSIC => {
            with_app(|a| a.toggle_music());
        }
        ID_MUSIC_SHOW_HIDE => {
            with_app(|a| match &a.music {
                Some(m) if crate::musicpanel::MusicPanel::is_open() => m.hide(),
                _ => a.toggle_music(),
            });
        }
        ID_ISLAND_GLOW => {
            with_app(|a| {
                a.cfg.island.glow = !a.cfg.island.glow;
                a.cfg.save();
                let on = a.cfg.island.glow;
                if let Some(i) = &mut a.island {
                    i.set_glow(&a.comp, on);
                }
            });
        }
        ID_NOTIFICATIONS => {
            with_app(|a| {
                a.cfg.island.notifications = !a.cfg.island.notifications;
                a.cfg.save();
                let on = a.cfg.island.enabled;
                a.set_island(on);
            });
        }
        ID_DND_SETTINGS => unsafe {
            let _ = windows::Win32::UI::Shell::ShellExecuteW(HWND::default(), w!("open"), w!("ms-settings:notifications"), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
        },
        ID_VIZ => {
            with_app(|a| {
                a.cfg.desk.visualizer_off = !a.cfg.desk.visualizer_off;
                a.cfg.save();
                a.sync_desk();
            });
        }
        ID_DESK_BOXES => {
            with_app(|a| {
                a.cfg.desk.boxes = !a.cfg.desk.boxes;
                // The boxes show the desktop's items: not hidden as well.
                if a.cfg.desk.boxes {
                    a.cfg.desk.hide_icons = false;
                }
                a.cfg.save();
                a.sync_desk();
            });
        }
        ID_HIDE_ICONS => {
            with_app(|a| {
                a.cfg.desk.hide_icons = !a.cfg.desk.hide_icons;
                // Can't go with the boxes (they show the very icons being hidden).
                if a.cfg.desk.hide_icons {
                    a.cfg.desk.boxes = false;
                }
                a.cfg.save();
                a.sync_desk();
            });
        }
        c if (ID_ADD_WIDGET_BASE..ID_ADD_WIDGET_BASE + crate::desk::KINDS.len()).contains(&c) => {
            let kind = crate::desk::KINDS[c - ID_ADD_WIDGET_BASE].0;
            add_widget(kind);
        }
        ID_EDIT_WIDGETS => {
            crate::settings::show_tab("widgets");
            let was_open = crate::settings::is_open();
            open_settings();
            // A window just made asks for its state once its page has loaded.
            if was_open {
                push_settings();
            }
        }
        ID_ISLAND => {
            with_app(|a| {
                a.cfg.island.enabled = !a.cfg.island.enabled;
                a.cfg.save();
                let on = a.cfg.island.enabled;
                a.set_island(on);
            });
        }
        ID_EXIT => unsafe {
            let _ = DestroyWindow(hwnd);
        },
        c if (ID_TRANSPARENCY_BASE..ID_TRANSPARENCY_BASE + TRANSPARENCY_LEVELS.len()).contains(&c) => {
            let level = TRANSPARENCY_LEVELS[c - ID_TRANSPARENCY_BASE].0;
            with_app(|a| {
                a.cfg.bar.transparency = level;
                a.cfg.save();
                a.apply_look();
            });
        }
        c if (ID_STYLE_BASE..ID_STYLE_BASE + BarStyle::ALL.len()).contains(&c) => {
            let style = BarStyle::ALL[c - ID_STYLE_BASE].0;
            with_app(|a| {
                a.cfg.bar.style = style;
                a.cfg.save();
                a.apply_look();
            });
        }
        _ => {}
    }
}

/// Pick an image for a dock icon.
fn pick_icon(owner: HWND) -> Option<PathBuf> {
    use crate::i18n::tr;
    const IMAGES: &str = "*.png;*.ico;*.jpg;*.jpeg;*.bmp;*.gif;*.webp;*.tif;*.tiff";
    let filter: Vec<u16> = format!("{}\0{IMAGES}\0{}\0*.*\0\0", tr("图片"), tr("所有文件")).encode_utf16().collect();
    let title = crate::i18n::h("选择图标图片");
    let mut buf = vec![0u16; 4096];
    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: owner,
        lpstrFilter: PCWSTR(filter.as_ptr()),
        lpstrFile: PWSTR(buf.as_mut_ptr()),
        nMaxFile: buf.len() as u32,
        lpstrTitle: PCWSTR(title.as_ptr()),
        Flags: OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_EXPLORER | OFN_NOCHANGEDIR,
        ..Default::default()
    };
    unsafe {
        if !GetOpenFileNameW(&mut ofn).as_bool() {
            return None;
        }
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(PathBuf::from(OsString::from_wide(&buf[..len])))
}

fn pick_image(owner: HWND) -> Option<PathBuf> {
    // Filter is a sequence of null-separated pairs, terminated by a double null.
    use crate::i18n::tr;
    const IMAGES: &str = "*.jpg;*.jpeg;*.png;*.bmp;*.gif;*.webp;*.heic;*.jxr;*.tif;*.tiff";
    const VIDEOS: &str = "*.mp4;*.m4v;*.mkv;*.webm;*.mov;*.avi;*.wmv";
    let filter: Vec<u16> = format!("{}\0{IMAGES};{VIDEOS}\0{}\0{IMAGES}\0{}\0{VIDEOS}\0{}\0*.*\0\0", tr("图片和视频"), tr("图片"), tr("视频"), tr("所有文件"))
        .encode_utf16()
        .collect();
    let title = crate::i18n::h("选择壁纸");
    let mut buf = vec![0u16; 4096];
    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: owner,
        lpstrFilter: PCWSTR(filter.as_ptr()),
        lpstrFile: PWSTR(buf.as_mut_ptr()),
        nMaxFile: buf.len() as u32,
        lpstrTitle: PCWSTR(title.as_ptr()),
        Flags: OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_EXPLORER | OFN_NOCHANGEDIR,
        ..Default::default()
    };
    unsafe {
        if !GetOpenFileNameW(&mut ofn).as_bool() {
            return None;
        }
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(PathBuf::from(OsString::from_wide(&buf[..len])))
}

/// Open Start (on its Apps view when `apps`), or close it when it is open.
fn open_start_menu(bar: RECT, scale: f32, apps: bool) {
    with_app(|a| {
        // Clicking the start button while the menu is open: the click first deactivates
        // (closes) the menu — don't immediately reopen it.
        if matches!(a.popup, Some(ActivePopup::Start(_))) || a.start_closed_at.is_some_and(|t| t.elapsed().as_millis() < 350) {
            a.popup = None;
            a.start_closed_at = None;
            return;
        }
        a.catalog.refresh();
        let rect = startmenu::rect_for(bar, scale);
        match Popup::new(&a.comp, a.hinstance, rect, scale, a.bars.look(), startmenu::radius()) {
            Ok(popup) => {
                match StartMenu::new(popup, a.comp.clone(), &mut a.catalog) {
                    Ok(mut menu) => {
                        if apps {
                            menu.show_apps(&mut a.catalog);
                        }
                        menu.draw(&a.gfx);
                        a.popup = Some(ActivePopup::Start(menu));
                    }
                    Err(e) => log!("start menu failed: {e}"),
                }
            }
            Err(e) => log!("start menu failed: {e}"),
        }
    });
}

/// Alt+`: bring up the front app's window that has been behind the longest (so pressing it
/// again and again goes round all of them); with Shift, the one just behind the front window
/// (going back). Minimized windows count and are restored.
fn next_app_window(back: bool) {
    let front = unsafe { GetForegroundWindow() };
    let Some(key) = bar::app_key(front) else { return };
    // Windows are listed front to back.
    let windows: Vec<HWND> = bar::task_windows().into_iter().filter(|&h| bar::app_key(h).as_deref() == Some(key.as_str())).collect();
    if windows.len() < 2 {
        return;
    }
    let target = if back { windows.iter().find(|&&h| h != front) } else { windows.last() };
    if let Some(&h) = target {
        unsafe {
            if IsIconic(h).as_bool() {
                let _ = ShowWindow(h, SW_RESTORE);
            }
        }
        bar::bring_to_front(h);
    }
}

/// Spotlight (Alt+Space): open it on the primary monitor, or close it if it is open.
/// The logo menu at the far left of the menu bar: about this PC, settings, the Store, power,
/// then MyDock's own settings and quit.
fn logo_menu(owner: HWND, anchor: POINT) {
    let cmd = unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let item = |id: usize, label: &'static str| {
            let _ = AppendMenuW(menu, MF_STRING, id, &crate::i18n::h(label));
        };
        let sep = || {
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        };
        item(ID_LOGO_ABOUT, "关于本机");
        sep();
        item(ID_LOGO_SETTINGS, "系统设置…");
        item(ID_LOGO_STORE, "Microsoft Store…");
        sep();
        item(ID_TASKMGR, "强制退出…");
        sep();
        item(ID_LOGO_SLEEP, "睡眠");
        item(ID_LOGO_RESTART, "重新启动…");
        item(ID_LOGO_SHUTDOWN, "关机…");
        sep();
        item(ID_LOGO_LOCK, "锁定屏幕");
        item(ID_LOGO_SIGNOUT, "退出登录");
        sep();
        item(ID_SETTINGS, "MyDock 设置…");
        let update = crate::util::wide(update_label());
        let _ = AppendMenuW(menu, MF_STRING, ID_UPDATE, PCWSTR(update.as_ptr()));
        item(ID_EXIT, "退出 MyDock");
        let _ = SetForegroundWindow(owner);
        let cmd = crate::menu::track_popup_menu(menu, TPM_RETURNCMD | TPM_TOPALIGN | TPM_LEFTALIGN, anchor.x, anchor.y, 0, owner, None);
        let _ = PostMessageW(owner, WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        cmd.0 as usize
    };
    let run = |args: &[&str]| {
        let _ = std::process::Command::new("shutdown.exe").args(args).spawn();
    };
    unsafe {
        match cmd {
            0 => {}
            ID_LOGO_ABOUT => bar::launch_target("ms-settings:about"),
            ID_LOGO_SETTINGS => bar::launch_target("ms-settings:"),
            ID_LOGO_STORE => bar::launch_target("ms-windows-store:"),
            ID_LOGO_LOCK => {
                let _ = windows::Win32::System::Shutdown::LockWorkStation();
            }
            ID_LOGO_SLEEP => {
                let _ = windows::Win32::System::Power::SetSuspendState(false, false, false);
            }
            ID_LOGO_SIGNOUT => run(&["/l"]),
            ID_LOGO_RESTART => run(&["/r", "/t", "0"]),
            ID_LOGO_SHUTDOWN => run(&["/s", "/t", "0"]),
            c => handle_command(HOST.with(|h| h.get()), c),
        }
    }
}

/// "Check for Updates…", or "Update Available (v…)…" once one is known.
fn update_label() -> String {
    match UPDATE.lock().ok().and_then(|u| u.clone()).flatten() {
        Some(r) if crate::update::is_newer(&r.tag) => crate::i18n::fill(crate::i18n::tr("更新可用（{}）…"), &[&r.tag]),
        _ => crate::i18n::tr("检查 MyDock 更新…").to_string(),
    }
}

/// Ask GitHub for the latest release in the background; the answer comes as WM_UPDATE.
fn check_update(host: HWND, asked: bool) {
    let host = host.0 as isize;
    std::thread::spawn(move || {
        let r = crate::update::latest();
        if let Ok(mut u) = UPDATE.lock() {
            *u = Some(r);
        }
        unsafe {
            let _ = PostMessageW(HWND(host as *mut _), WM_UPDATE, WPARAM(asked as usize), LPARAM(0));
        }
    });
}

/// Check at start (after a while) and every 6 hours.
fn schedule_update_checks(host: HWND) {
    let host = host.0 as isize;
    std::thread::spawn(move || loop {
        std::thread::sleep(std::time::Duration::from_secs(30));
        check_update(HWND(host as *mut _), false);
        std::thread::sleep(std::time::Duration::from_secs(6 * 3600 - 30));
    });
}

/// An update check finished: show the dot, and when asked, offer to install.
fn on_update_checked(host: HWND, asked: bool) {
    use crate::i18n::{fill, tr};
    let latest = UPDATE.lock().ok().and_then(|u| u.clone()).flatten();
    let newer = latest.as_ref().filter(|r| crate::update::is_newer(&r.tag)).cloned();
    with_app(|a| a.bars.set_update(newer.is_some()));
    if !asked {
        return;
    }
    let current = env!("CARGO_PKG_VERSION");
    let msg = |text: String, flags: MESSAGEBOX_STYLE| unsafe {
        let t = crate::util::wide(text);
        MessageBoxW(host, PCWSTR(t.as_ptr()), w!("MyDock"), flags)
    };
    match (latest, newer) {
        (None, _) => {
            msg(tr("无法连接 GitHub 检查更新。").to_string(), MB_OK | MB_ICONWARNING);
        }
        (Some(_), None) => {
            msg(fill(tr("MyDock 已是最新版本（{}）。"), &[&current]), MB_OK | MB_ICONINFORMATION);
        }
        (Some(_), Some(r)) => {
            if r.exe.is_none() || r.sha256.is_none() {
                if msg(fill(tr("MyDock {} 已发布（当前 {}）。要打开下载页面吗？"), &[&r.tag, &current]), MB_YESNO | MB_ICONINFORMATION) == IDYES {
                    bar::launch_target(&r.page);
                }
                return;
            }
            let text = format!("{}\n\n{}\n{}", fill(tr("MyDock {} 已发布（当前 {}）。"), &[&r.tag, &current]), tr("现在下载并更新吗？更新后 MyDock 会自动重新启动。"), tr("选「否」打开发布页面。"));
            let answer = msg(text, MB_YESNOCANCEL | MB_ICONINFORMATION);
            if answer == IDYES {
                let host = host.0 as isize;
                std::thread::spawn(move || {
                    let ok = match crate::update::install(&r) {
                        Ok(()) => true,
                        Err(e) => {
                            if let Ok(mut err) = UPDATE_ERROR.lock() {
                                *err = e;
                            }
                            false
                        }
                    };
                    unsafe {
                        let _ = PostMessageW(HWND(host as *mut _), WM_UPDATE_READY, WPARAM(ok as usize), LPARAM(0));
                    }
                });
            } else if answer == IDNO {
                bar::launch_target(&r.page);
            }
        }
    }
}

/// The island's player watch saw a change: tell the desktop widgets (posted, as the island
/// handles its messages while the app is borrowed).
pub fn notify_media() {
    unsafe {
        let _ = PostMessageW(HOST.with(|h| h.get()), WM_DESK_MEDIA, WPARAM(0), LPARAM(0));
    }
}

/// Add a widget of `kind` at its usual size, and show the desktop with it.
/// A change made in the widget editor (Settings › Widgets). False if `v` is not one.
fn widget_edit(v: &serde_json::Value) -> bool {
    if let Some(kind) = v.get("wadd").and_then(|x| x.as_str()) {
        if let Some((k, _)) = crate::desk::KINDS.iter().find(|(k, _)| *k == kind) {
            add_widget(k);
        }
        return true;
    }
    let mut weather = false;
    let handled = with_app(|a| {
        a.pull_desk();
        let d = &mut a.cfg.desk;
        let id_of = |o: &serde_json::Value| o.get("id").and_then(|x| x.as_u64()).map(|x| x as u32);
        if let Some(o) = v.get("wset") {
            let Some(id) = id_of(o) else { return true };
            let Some(w) = d.items.iter_mut().find(|w| w.id == id) else { return true };
            let key = o.get("key").and_then(|x| x.as_str()).unwrap_or("");
            let text = o.get("value").and_then(|x| x.as_str()).unwrap_or("").to_string();
            match key {
                "size" if crate::desk::SIZES.iter().any(|(k, _)| *k == text) => w.size = text,
                "style" if crate::desk::STYLES.iter().any(|(k, _)| *k == text) => w.style = text,
                "color" => w.color = o.get("value").and_then(|x| x.as_u64()).unwrap_or(0).min(crate::desk::COLORS.len() as u64 - 1) as u8,
                "title" => w.title = text.chars().take(40).collect(),
                "date" => w.date = text,
                "text" => w.text = text.chars().take(2000).collect(),
                _ => {}
            }
        } else if let Some(o) = v.get("wmove") {
            let Some(id) = id_of(o) else { return true };
            let dir = o.get("dir").and_then(|x| x.as_i64()).unwrap_or(0);
            if let Some(k) = d.items.iter().position(|w| w.id == id) {
                let to = (k as i64 + dir).clamp(0, d.items.len() as i64 - 1) as usize;
                d.items.swap(k, to);
            }
        } else if let Some(id) = v.get("wdel").and_then(|x| x.as_u64()) {
            d.items.retain(|w| w.id != id as u32);
            d.positions.remove(&format!("w:{id}"));
        } else if let Some(o) = v.get("wtask") {
            let Some(id) = id_of(o) else { return true };
            let Some(w) = d.items.iter_mut().find(|w| w.id == id) else { return true };
            let index = o.get("index").and_then(|x| x.as_u64()).map(|x| x as usize);
            let text: String = o.get("text").and_then(|x| x.as_str()).unwrap_or("").chars().take(80).collect();
            match o.get("op").and_then(|x| x.as_str()) {
                Some("add") if !text.trim().is_empty() && w.tasks.len() < 20 => w.tasks.push(crate::config::Task { text, done_on: String::new() }),
                Some("del") => {
                    if let Some(k) = index.filter(|&k| k < w.tasks.len()) {
                        w.tasks.remove(k);
                    }
                }
                Some("edit") => {
                    if let Some(t) = index.and_then(|k| w.tasks.get_mut(k)) {
                        t.text = text;
                    }
                }
                _ => {}
            }
        } else if let Some(k) = v.get("wscale").and_then(|x| x.as_f64()) {
            d.widget_scale = (k as f32).clamp(0.7, 1.5);
        } else if let Some(city) = v.get("wcity").and_then(|x| x.as_str()) {
            if city.trim() != d.weather_city.trim() {
                d.weather_city = city.trim().to_string();
                d.weather_place = None;
                weather = true;
            }
        } else if let Some(o) = v.get("warrange") {
            let corner = o.get("corner").and_then(|x| x.as_str()).unwrap_or("tr").to_string();
            let cols = o.get("cols").and_then(|x| x.as_u64()).unwrap_or(2) as usize;
            if let Some(desk) = &mut a.desk {
                desk.arrange_widgets(&corner, cols);
            }
            a.save_desk();
            return true;
        } else {
            return false;
        }
        a.cfg.save();
        if let Some(desk) = &mut a.desk {
            desk.cfg.weather_city = a.cfg.desk.weather_city.clone();
            desk.cfg.weather_place = a.cfg.desk.weather_place.clone();
            desk.cfg.positions = a.cfg.desk.positions.clone();
            desk.set_widgets(a.cfg.desk.items.clone(), a.cfg.desk.widget_scale);
        }
        if !a.cfg.desk.any() {
            a.sync_desk();
        } else {
            a.sync_media();
        }
        true
    })
    .unwrap_or(false);
    if weather {
        refresh_weather();
    }
    handled
}

/// Send the settings window its state now (when it is open).
fn push_settings() {
    if crate::settings::is_open() {
        if let Some(state) = settings_state() {
            crate::settings::push_state(&state);
        }
    }
}

fn add_widget(kind: &str) {
    let size = match kind {
        "calendar" => "large",
        "system" | "music" | "weather" => "wide",
        _ => "small",
    };
    with_app(|a| {
        a.pull_desk();
        a.cfg.desk.add_widget(kind, size);
        a.cfg.save();
        a.sync_desk();
    });
    refresh_weather();
    if crate::settings::is_open() {
        if let Some(state) = settings_state() {
            crate::settings::push_state(&state);
        }
    }
}

/// The dock's battery tile is on (the watch skips its reads while it is off).
static BATTERIES_ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
/// Battery levels read off the UI thread, waiting for WM_BATTERIES.
static BATTERIES: std::sync::Mutex<Option<Vec<crate::devices::Device>>> = std::sync::Mutex::new(None);

/// Read the wireless devices' batteries on a thread of their own: soon after start, then once
/// a minute (every two on battery power). The dock hears only of changes.
fn watch_batteries(host: HWND) {
    let host = host.0 as isize;
    let _ = std::thread::Builder::new().name("batteries".into()).spawn(move || {
        let mut last: Vec<crate::devices::Device> = Vec::new();
        std::thread::sleep(std::time::Duration::from_secs(3));
        loop {
            if BATTERIES_ON.load(Ordering::Relaxed) {
                let now = crate::devices::read_all(&last);
                if now != last {
                    last = now.clone();
                    if let Ok(mut b) = BATTERIES.lock() {
                        *b = Some(now);
                    }
                    unsafe {
                        if PostMessageW(HWND(host as *mut _), WM_BATTERIES, WPARAM(0), LPARAM(0)).is_err() {
                            return;
                        }
                    }
                }
            }
            let on_battery = unsafe {
                let mut st = windows::Win32::System::Power::SYSTEM_POWER_STATUS::default();
                windows::Win32::System::Power::GetSystemPowerStatus(&mut st).is_ok() && st.ACLineStatus == 0
            };
            std::thread::sleep(std::time::Duration::from_secs(if on_battery { 120 } else { 60 }));
        }
    });
}

/// The town name last found for Windows' location (latitude, longitude, name).
static PLACE_NAME: std::sync::Mutex<Option<(f64, f64, String)>> = std::sync::Mutex::new(None);

/// Weather fetched off the UI thread: (weather, no place to ask for, the place found).
static WEATHER: std::sync::Mutex<Option<(Option<crate::weather::Weather>, bool, Option<(f64, f64, String)>)>> = std::sync::Mutex::new(None);

/// Fetch the weather for the desktop widgets (when one shows it): for the city set in the
/// editor, else where Windows says this PC is.
fn refresh_weather() {
    let Some((wanted, city, place)) = with_app(|a| (a.desk.as_ref().is_some_and(|d| d.shows("weather")), a.cfg.desk.weather_city.clone(), a.cfg.desk.weather_place.clone())) else { return };
    let host = HOST.with(|h| h.get()).0 as isize;
    unsafe {
        let _ = KillTimer(HWND(host as *mut _), TIMER_WEATHER);
        if !wanted {
            return;
        }
        SetTimer(HWND(host as *mut _), TIMER_WEATHER, 30 * 60 * 1000, None);
    }
    let lang = crate::i18n::tag().to_string();
    std::thread::spawn(move || {
        let found = if city.trim().is_empty() {
            // Where Windows says this PC is, named by a reverse lookup (kept while it stays
            // within a few kilometres, so it is asked rarely).
            crate::weather::locate().map(|(la, lo)| {
                let cached = PLACE_NAME.lock().ok().and_then(|c| c.clone()).filter(|(a, b, _)| (a - la).abs() < 0.05 && (b - lo).abs() < 0.05);
                let name = match cached {
                    Some((_, _, n)) => n,
                    None => {
                        let n = crate::weather::place_name(la, lo, &lang).unwrap_or_default();
                        if !n.is_empty() {
                            if let Ok(mut c) = PLACE_NAME.lock() {
                                *c = Some((la, lo, n.clone()));
                            }
                        }
                        n
                    }
                };
                (la, lo, name)
            })
        } else {
            place.clone().or_else(|| crate::weather::geocode(city.trim(), &lang))
        };
        let result = match &found {
            Some((la, lo, name)) => (crate::weather::fetch(*la, *lo, name), false, (!city.trim().is_empty()).then(|| found.clone()).flatten()),
            None => (None, true, None),
        };
        if let Ok(mut w) = WEATHER.lock() {
            *w = Some(result);
        }
        unsafe {
            let _ = PostMessageW(HWND(host as *mut _), WM_WEATHER, WPARAM(0), LPARAM(0));
        }
    });
}

fn on_weather() {
    let Some((weather, missing, place)) = WEATHER.lock().ok().and_then(|mut w| w.take()) else { return };
    with_app(|a| {
        if place.is_some() && a.cfg.desk.weather_place != place {
            a.cfg.desk.weather_place = place.clone();
            if let Some(d) = &mut a.desk {
                d.cfg.weather_place = place;
            }
            a.cfg.save();
        }
        if let Some(d) = &mut a.desk {
            d.set_weather(weather, missing);
        }
    });
}

fn open_spotlight() {
    with_app(|a| {
        if matches!(a.popup, Some(ActivePopup::Spotlight(_))) {
            post_close_popup();
            return;
        }
        a.popup = None;
        a.catalog.refresh();
        let (monitor, scale) = primary_monitor();
        let rect = crate::spotlight::rect_for(monitor, scale);
        match Popup::new(&a.comp, a.hinstance, rect, scale, a.bars.look(), crate::spotlight::radius()) {
            Ok(popup) => match crate::spotlight::Spotlight::new(popup, a.comp.clone()) {
                Ok(sp) => {
                    sp.draw(&a.gfx, &mut a.catalog);
                    a.popup = Some(ActivePopup::Spotlight(sp));
                }
                Err(e) => log!("spotlight failed: {e}"),
            },
            Err(e) => log!("spotlight failed: {e}"),
        }
    });
}

/// Mouse and timer messages for the Alt+Tab switcher's window.
pub fn switcher_event(hwnd: HWND, msg: u32, _wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
    let x = (lp.0 & 0xFFFF) as i16 as f32;
    match msg {
        WM_TIMER => {
            with_app(|a| {
                let App { switcher, comp, .. } = a;
                if let Some(s) = switcher.as_mut().filter(|s| s.hwnd == hwnd) {
                    s.show(comp);
                }
            });
            Some(LRESULT(0))
        }
        WM_MOUSEMOVE => {
            with_app(|a| {
                let App { switcher, gfx, .. } = a;
                if let Some(s) = switcher.as_mut().filter(|s| s.hwnd == hwnd) {
                    s.hover(gfx, x);
                }
            });
            Some(LRESULT(0))
        }
        WM_LBUTTONUP => {
            with_app(|a| {
                let App { switcher, gfx, .. } = a;
                if let Some(s) = switcher.as_mut().filter(|s| s.hwnd == hwnd) {
                    s.pick(gfx, x);
                }
                if let Some(s) = a.switcher.take() {
                    s.commit();
                }
            });
            Some(LRESULT(0))
        }
        _ => None,
    }
}

/// The Wallpaper Engine library popup, centered on the primary monitor.
fn open_wallpaper_library() {
    with_app(|a| {
        if matches!(a.popup, Some(ActivePopup::Library(_))) {
            a.popup = None;
            return;
        }
        a.popup = None;
        let items = crate::we::scan();
        let (monitor, scale) = primary_monitor();
        let rect = crate::walllib::rect_for(monitor, scale);
        match Popup::new(&a.comp, a.hinstance, rect, scale, a.bars.look(), crate::walllib::radius()) {
            Ok(popup) => {
                let lib = crate::walllib::WallLib::new(popup, &a.gfx, items, a.cfg.wallpaper.clone());
                lib.draw(&a.gfx);
                a.popup = Some(ActivePopup::Library(lib));
            }
            Err(e) => log!("wallpaper library failed: {e}"),
        }
    });
}

/// The menu bar clock's calendar (a second click closes it).
fn open_calendar(anchor: POINT, scale: f32) {
    with_app(|a| {
        if matches!(a.popup, Some(ActivePopup::Calendar(_))) {
            a.popup = None;
            return;
        }
        a.popup = None;
        let rect = crate::calendar::rect_for(anchor, scale);
        match Popup::new(&a.comp, a.hinstance, rect, scale, a.bars.look(), 14.0) {
            Ok(popup) => {
                let mut c = crate::calendar::Calendar::new(popup);
                c.christmas = bar::Settings::from(&a.cfg.bar).christmas_now();
                c.draw(&a.gfx);
                a.popup = Some(ActivePopup::Calendar(c));
            }
            Err(e) => log!("calendar failed: {e}"),
        }
    });
}

/// The AI usage flyout below the menu bar (a second click closes it).
fn open_ai(anchor: POINT, scale: f32) {
    let summary = AI.with(|a| a.borrow().as_ref().map(|w| w.latest())).unwrap_or_default();
    with_app(|a| {
        if matches!(a.popup, Some(ActivePopup::Ai(_))) {
            a.popup = None;
            return;
        }
        a.popup = None;
        let rect = crate::aiusage::panel::rect_for(anchor, scale, &summary);
        match Popup::new(&a.comp, a.hinstance, rect, scale, a.bars.look(), 16.0) {
            Ok(popup) => {
                let p = crate::aiusage::panel::AiPanel::new(popup, summary);
                p.draw(&a.gfx);
                a.popup = Some(ActivePopup::Ai(p));
            }
            Err(e) => log!("ai usage failed: {e}"),
        }
    });
}

/// Control Center below the menu bar (a second click closes it).
fn open_control(anchor: POINT, scale: f32) {
    let Some((open, media)) = with_app(|a| (matches!(a.popup, Some(ActivePopup::Control(_))), a.island.as_ref().map(|i| i.media()))) else { return };
    if open {
        with_app(|a| a.popup = None);
        return;
    }
    // Radios and brightness are read before borrowing the app (they take a moment).
    let (rect, prepared) = crate::control::prepare(anchor, scale, media);
    with_app(|a| {
        a.popup = None;
        match Popup::new(&a.comp, a.hinstance, rect, scale, a.bars.look(), 16.0) {
            Ok(popup) => {
                let c = crate::control::ControlCenter::new(popup, prepared);
                c.draw(&a.gfx);
                a.popup = Some(ActivePopup::Control(c));
            }
            Err(e) => log!("control center failed: {e}"),
        }
    });
}

fn open_tray_overflow(anchor: POINT, scale: f32) {
    with_app(|a| {
        if matches!(a.popup, Some(ActivePopup::Overflow(_))) {
            a.popup = None;
            return;
        }
        let (_, hidden) = bar::tray_partition();
        if hidden.is_empty() {
            return;
        }
        let rect = crate::overflow::rect_for(anchor, hidden.len(), scale);
        match Popup::new(&a.comp, a.hinstance, rect, scale, a.bars.look(), 12.0) {
            Ok(popup) => {
                let o = Overflow::new(popup, hidden);
                o.draw(&a.gfx);
                a.popup = Some(ActivePopup::Overflow(o));
            }
            Err(e) => log!("overflow failed: {e}"),
        }
    });
}

/// Run the open popup's transition, a frame per screen refresh (see TIMER_POPUP_ANIM).
fn start_popup_anim() {
    crate::frames::start(HOST.with(|h| h.get()), TIMER_POPUP_ANIM);
}

fn post_close_popup() {
    unsafe {
        let _ = PostMessageW(HOST.with(|h| h.get()), WM_CLOSE_POPUP, WPARAM(0), LPARAM(0));
    }
}

/// Input for our popup windows.
pub fn popup_event(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
    let pos = || ((lp.0 & 0xFFFF) as i16 as f32, ((lp.0 >> 16) & 0xFFFF) as i16 as f32);
    match msg {
        WM_ACTIVATE => {
            if (wp.0 & 0xFFFF) as u32 == WA_INACTIVE {
                post_close_popup();
            }
            None
        }
        WM_MOUSEACTIVATE => Some(LRESULT(MA_ACTIVATE as isize)),
        // An IME starts composing in Spotlight: show it at the caret.
        WM_IME_STARTCOMPOSITION => {
            with_app(|a| {
                if let Some(ActivePopup::Spotlight(sp)) = &a.popup {
                    if sp.popup.hwnd == hwnd {
                        sp.place_ime();
                    }
                }
            });
            None
        }
        // Text cursor over the start menu's search field.
        WM_SETCURSOR if (lp.0 & 0xFFFF) as u32 == HTCLIENT => {
            let mut pt = POINT::default();
            unsafe {
                let _ = GetCursorPos(&mut pt);
                let _ = windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut pt);
            }
            let text = with_app(|a| match &a.popup {
                Some(ActivePopup::Start(m)) if m.popup.hwnd == hwnd => m.wants_text_cursor(pt.x as f32, pt.y as f32),
                _ => false,
            })
            .unwrap_or(false);
            unsafe {
                if let Ok(c) = LoadCursorW(HINSTANCE::default(), if text { IDC_IBEAM } else { IDC_ARROW }) {
                    SetCursor(c);
                }
            }
            Some(LRESULT(1))
        }
        WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONUP | WM_MOUSEWHEEL | WM_CHAR | WM_KEYDOWN | WM_TIMER => {
            let mut power = false;
            let mut app_menu: Option<crate::apps::AppEntry> = None;
            let mut picked: Option<PathBuf> = None;
            let handled = with_app(|a| {
                let App { popup, gfx, catalog, island, .. } = a;
                let Some(p) = popup.as_mut() else { return };
                if p.hwnd() != hwnd {
                    return;
                }
                match p {
                    ActivePopup::Start(m) => {
                        let action = match msg {
                            WM_MOUSEMOVE => {
                                let (x, y) = pos();
                                m.on_mouse_move(x, y)
                            }
                            WM_LBUTTONUP => {
                                let (x, y) = pos();
                                m.on_click(x, y, catalog)
                            }
                            WM_RBUTTONUP => {
                                let (x, y) = pos();
                                m.on_right_click(x, y)
                            }
                            WM_MOUSEWHEEL => m.on_wheel((wp.0 >> 16) as u16 as i16),
                            WM_CHAR => char::from_u32(wp.0 as u32).map(|c| m.on_char(c, catalog)).unwrap_or(startmenu::Action::Nothing),
                            WM_KEYDOWN if wp.0 as u16 == 0x1B => startmenu::Action::Close,
                            WM_TIMER if wp.0 == startmenu::TIMER_ROWS => {
                                m.tick(gfx, catalog);
                                startmenu::Action::Nothing
                            }
                            _ => startmenu::Action::Nothing,
                        };
                        match action {
                            startmenu::Action::Redraw => m.draw(gfx),
                            startmenu::Action::Close => post_close_popup(),
                            startmenu::Action::PowerMenu => power = true,
                            startmenu::Action::AppMenu(e) => app_menu = Some(e),
                            startmenu::Action::Nothing => {}
                        }
                    }
                    ActivePopup::Ai(_) => {
                        if msg == WM_KEYDOWN && wp.0 as u16 == 0x1B {
                            post_close_popup();
                        }
                    }
                    ActivePopup::Control(c) => {
                        use crate::control::Action;
                        let action = match msg {
                            WM_LBUTTONDOWN => {
                                let (x, y) = pos();
                                c.on_mouse_down(hwnd, x, y)
                            }
                            WM_MOUSEMOVE => {
                                let (x, y) = pos();
                                c.on_mouse_move(x, y)
                            }
                            WM_LBUTTONUP => {
                                let (x, y) = pos();
                                c.on_click(x, y)
                            }
                            WM_MOUSEWHEEL => c.on_wheel((wp.0 >> 16) as u16 as i16),
                            WM_KEYDOWN if wp.0 as u16 == 0x1B => Action::Close,
                            _ => Action::Nothing,
                        };
                        match action {
                            Action::Redraw => {
                                if c.animate(gfx) {
                                    start_popup_anim();
                                }
                            }
                            Action::Close => post_close_popup(),
                            Action::Media(cmd) => {
                                if let Some(i) = island.as_ref() {
                                    i.media_cmd(cmd);
                                }
                                c.draw(gfx);
                            }
                            Action::Nothing => {}
                        }
                    }
                    ActivePopup::Calendar(c) => {
                        use crate::calendar::Action;
                        let action = match msg {
                            WM_MOUSEMOVE => {
                                let (x, y) = pos();
                                if c.on_mouse_move(x, y) {
                                    Action::Redraw
                                } else {
                                    Action::Nothing
                                }
                            }
                            WM_LBUTTONUP => {
                                let (x, y) = pos();
                                c.on_click(x, y)
                            }
                            WM_MOUSEWHEEL => c.on_wheel((wp.0 >> 16) as u16 as i16),
                            WM_KEYDOWN if wp.0 as u16 == 0x1B => Action::Close,
                            _ => Action::Nothing,
                        };
                        match action {
                            Action::Redraw => {
                                if c.animate(gfx) {
                                    start_popup_anim();
                                }
                            }
                            Action::Close => post_close_popup(),
                            Action::Nothing => {}
                        }
                    }
                    ActivePopup::Library(l) => {
                        use crate::walllib::Action;
                        let action = match msg {
                            WM_MOUSEMOVE => {
                                let (x, y) = pos();
                                l.on_mouse_move(gfx, x, y)
                            }
                            WM_TIMER if wp.0 == crate::walllib::TIMER_PREVIEW => l.tick(gfx),
                            WM_LBUTTONUP => {
                                let (x, y) = pos();
                                l.on_click(x, y)
                            }
                            WM_MOUSEWHEEL => l.on_wheel((wp.0 >> 16) as u16 as i16),
                            WM_KEYDOWN if wp.0 as u16 == 0x1B => Action::Close,
                            _ => Action::Nothing,
                        };
                        match action {
                            Action::Redraw => l.draw(gfx),
                            Action::Close => post_close_popup(),
                            Action::Pick(p) => {
                                picked = Some(p);
                                post_close_popup();
                            }
                            Action::Nothing => {}
                        }
                    }
                    ActivePopup::Spotlight(sp) => {
                        use crate::spotlight::Action;
                        let action = match msg {
                            WM_MOUSEMOVE => {
                                let (x, y) = pos();
                                sp.on_mouse_move(x, y)
                            }
                            WM_LBUTTONUP => {
                                let (x, y) = pos();
                                sp.on_click(x, y)
                            }
                            WM_CHAR => char::from_u32(wp.0 as u32).map(|c| sp.on_char(c, catalog)).unwrap_or(Action::Nothing),
                            WM_KEYDOWN => sp.on_key(wp.0 as u16),
                            _ => Action::Nothing,
                        };
                        match action {
                            Action::Redraw => sp.draw(gfx, catalog),
                            Action::Close => post_close_popup(),
                            Action::Nothing => {}
                        }
                    }
                    ActivePopup::Overflow(o) => match msg {
                        WM_MOUSEMOVE => {
                            let (x, y) = pos();
                            if o.on_mouse_move(x, y) {
                                o.draw(gfx);
                            }
                        }
                        WM_LBUTTONUP | WM_RBUTTONUP => {
                            let (x, y) = pos();
                            let mut pt = POINT::default();
                            unsafe {
                                let _ = GetCursorPos(&mut pt);
                            }
                            if o.on_click(x, y, msg == WM_RBUTTONUP, pt) {
                                post_close_popup();
                            }
                        }
                        WM_KEYDOWN if wp.0 as u16 == 0x1B => post_close_popup(),
                        _ => {}
                    },
                }
            });
            if power {
                show_power_menu(hwnd);
            }
            if let Some(p) = picked {
                with_app(|a| a.set_wallpaper(Some(p)));
            }
            if let Some(entry) = app_menu {
                show_app_menu(hwnd, &entry);
            }
            handled.map(|_| LRESULT(0))
        }
        _ => None,
    }
}

/// Right-click menu for an app in the start menu.
/// Right-click on an app in the start menu: the system's own menu (Pin to Start, Open file
/// location, Run as administrator, Uninstall, Properties…).
fn show_app_menu(owner: HWND, entry: &crate::apps::AppEntry) {
    let mut pt = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut pt);
    }
    let name = entry.parsing_name();
    let pinned = with_app(|a| a.catalog.is_pinned(&name));
    use crate::shellmenu::Choice;
    let pin = match crate::shellmenu::show_pins(owner, &name, pt, false, pinned) {
        Choice::Nothing | Choice::Extra(_) => return,
        Choice::UnpinOwn => Some(false),
        Choice::Verb(v) if v.eq_ignore_ascii_case("pintostartscreen") => Some(true),
        Choice::Verb(v) if v.eq_ignore_ascii_case("unpinfromstart") => Some(false),
        Choice::Verb(_) => None,
    };
    if let Some(on) = pin {
        with_app(|a| a.set_start_pin(&name, on));
    }
    post_close_popup();
}

const PWR_LOCK: usize = 1;
const PWR_SLEEP: usize = 2;
const PWR_SIGNOUT: usize = 3;
const PWR_RESTART: usize = 4;
const PWR_SHUTDOWN: usize = 5;

fn show_power_menu(owner: HWND) {
    let cmd = unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let _ = AppendMenuW(menu, MF_STRING, PWR_LOCK, &crate::i18n::h("锁定"));
        let _ = AppendMenuW(menu, MF_STRING, PWR_SLEEP, &crate::i18n::h("睡眠"));
        let _ = AppendMenuW(menu, MF_STRING, PWR_SIGNOUT, &crate::i18n::h("注销"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, PWR_RESTART, &crate::i18n::h("重启"));
        let _ = AppendMenuW(menu, MF_STRING, PWR_SHUTDOWN, &crate::i18n::h("关机"));
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let cmd = crate::menu::track_popup_menu(menu, TPM_RETURNCMD | TPM_BOTTOMALIGN | TPM_RIGHTALIGN, pt.x, pt.y, 0, owner, None);
        let _ = DestroyMenu(menu);
        cmd.0 as usize
    };
    if cmd == 0 {
        return;
    }
    post_close_popup();
    let run = |args: &[&str]| {
        let _ = std::process::Command::new("shutdown.exe").args(args).spawn();
    };
    unsafe {
        match cmd {
            PWR_LOCK => {
                let _ = windows::Win32::System::Shutdown::LockWorkStation();
            }
            PWR_SLEEP => {
                let _ = windows::Win32::System::Power::SetSuspendState(false, false, false);
            }
            PWR_SIGNOUT => run(&["/l"]),
            PWR_RESTART => run(&["/r", "/t", "0"]),
            PWR_SHUTDOWN => run(&["/s", "/t", "0"]),
            _ => {}
        }
    }
}

/// Low-level keyboard hook: a Win key pressed and released on its own opens our start menu
/// instead of Windows'. Win+<key> shortcuts are untouched.
/// The host window, for hooks running on other threads.
static HOST_FOR_HOOKS: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

unsafe extern "system" fn keyboard_hook(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let host = HWND(HOST_FOR_HOOKS.load(Ordering::Relaxed) as *mut _);
    use std::cell::Cell;
    use windows::Win32::UI::Input::KeyboardAndMouse::*;
    thread_local! {
        static WIN_DOWN: Cell<bool> = const { Cell::new(false) };
        static COMBO: Cell<bool> = const { Cell::new(false) };
    }
    if code >= 0 {
        let k = &*(lp.0 as *const KBDLLHOOKSTRUCT);
        if k.flags.0 & LLKHF_INJECTED.0 == 0 {
            let down = wp.0 as u32 == WM_KEYDOWN || wp.0 as u32 == WM_SYSKEYDOWN;
            if alt_keys(host, k.vkCode, down) {
                return LRESULT(1);
            }
        }
    }
    if code >= 0 && BAR_ON.load(Ordering::Relaxed) {
        let k = &*(lp.0 as *const KBDLLHOOKSTRUCT);
        let injected = k.flags.0 & LLKHF_INJECTED.0 != 0;
        let is_win = k.vkCode == VK_LWIN.0 as u32 || k.vkCode == VK_RWIN.0 as u32;
        let down = wp.0 as u32 == WM_KEYDOWN || wp.0 as u32 == WM_SYSKEYDOWN;
        if !injected {
            if is_win && down {
                if !WIN_DOWN.with(|w| w.get()) {
                    WIN_DOWN.with(|w| w.set(true));
                    COMBO.with(|c| c.set(false));
                }
            } else if is_win {
                if WIN_DOWN.with(|w| w.get()) && !COMBO.with(|c| c.get()) {
                    // A dummy key makes Windows see "Win+<something>", so its own Start
                    // menu stays closed; the Win key-up then passes through normally.
                    let dummy = |up: bool| INPUT {
                        r#type: INPUT_KEYBOARD,
                        Anonymous: INPUT_0 {
                            ki: KEYBDINPUT {
                                wVk: VIRTUAL_KEY(0xE8),
                                dwFlags: if up { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) },
                                ..Default::default()
                            },
                        },
                    };
                    SendInput(&[dummy(false), dummy(true)], std::mem::size_of::<INPUT>() as i32);
                    // Spotlight instead of Start when chosen (not over a fullscreen game:
                    // there the Win key brings the dock up with Start, as before).
                    let spot = WIN_SPOTLIGHT.load(Ordering::Relaxed) && crate::bar::fullscreen_monitor(GetForegroundWindow()).is_none();
                    let _ = PostMessageW(host, WM_OPEN_START, WPARAM(spot as usize), LPARAM(0));
                }
                WIN_DOWN.with(|w| w.set(false));
            } else if down && WIN_DOWN.with(|w| w.get()) {
                COMBO.with(|c| c.set(true));
            }
            // Keys that switch the input method or its mode: Shift, Ctrl/Win+Space, Caps Lock.
            let vk = k.vkCode;
            let toggles = vk == VK_LSHIFT.0 as u32 || vk == VK_RSHIFT.0 as u32 || vk == VK_SHIFT.0 as u32 || vk == VK_SPACE.0 as u32 || vk == VK_CAPITAL.0 as u32;
            if !down && toggles {
                let _ = PostMessageW(host, WM_IME_CHECK, WPARAM(0), LPARAM(0));
            }
        }
    }
    CallNextHookEx(HHOOK::default(), code, wp, lp)
}

/// Alt+Tab (our switcher) and Alt+Space (Spotlight), from the keyboard hook. True = swallow
/// the key. Nothing happens while a fullscreen app (a game) is in front: Windows' own
/// switcher works there.
unsafe fn alt_keys(host: HWND, vk: u32, down: bool) -> bool {
    use std::cell::Cell;
    use windows::Win32::UI::Input::KeyboardAndMouse::*;
    thread_local! {
        static ALT: Cell<bool> = const { Cell::new(false) };
        static SWITCHING: Cell<bool> = const { Cell::new(false) };
        /// Alt was used for one of ours: its release must not open the app's menu bar.
        static USED: Cell<bool> = const { Cell::new(false) };
    }
    let post = |m: u32, w: usize| {
        let _ = PostMessageW(host, m, WPARAM(w), LPARAM(0));
    };
    if vk == VK_LMENU.0 as u32 || vk == VK_RMENU.0 as u32 || vk == VK_MENU.0 as u32 {
        if down {
            ALT.with(|a| a.set(true));
        } else {
            ALT.with(|a| a.set(false));
            let switching = SWITCHING.with(|s| s.replace(false));
            if switching || USED.with(|u| u.replace(false)) {
                // A dummy key between: the app sees "Alt+<key>", not a lone Alt (menu bar).
                let dummy = |up: bool| INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: VIRTUAL_KEY(0xE8), dwFlags: if up { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) }, ..Default::default() } },
                };
                SendInput(&[dummy(false), dummy(true)], std::mem::size_of::<INPUT>() as i32);
            }
            if switching {
                post(WM_SWITCH, 0);
            }
        }
        return false;
    }
    if !ALT.with(|a| a.get()) {
        return false;
    }
    let held = |k: VIRTUAL_KEY| GetAsyncKeyState(k.0 as i32) < 0;
    if SWITCHING.with(|s| s.get()) {
        let cmd = match vk {
            v if v == VK_TAB.0 as u32 => Some(if held(VK_SHIFT) { 2 } else { 1 }),
            v if v == VK_RIGHT.0 as u32 => Some(1),
            v if v == VK_LEFT.0 as u32 => Some(2),
            v if v == VK_ESCAPE.0 as u32 => Some(3),
            v if v == b'Q' as u32 => Some(4),
            v if v == b'H' as u32 => Some(5),
            v if v == VK_RETURN.0 as u32 => Some(0),
            _ => None,
        };
        let Some(cmd) = cmd else { return false };
        if down {
            if cmd == 3 || cmd == 0 {
                SWITCHING.with(|s| s.set(false));
                USED.with(|u| u.set(true));
            }
            post(WM_SWITCH, cmd);
        }
        return true;
    }
    if held(VK_CONTROL) || held(VK_LWIN) || held(VK_RWIN) {
        return false;
    }
    let fullscreen = || crate::bar::fullscreen_monitor(GetForegroundWindow()).is_some();
    if vk == VK_TAB.0 as u32 && down && SWITCHER_ON.load(Ordering::Relaxed) && !fullscreen() {
        SWITCHING.with(|s| s.set(true));
        post(WM_SWITCH, if held(VK_SHIFT) { 2 } else { 1 });
        return true;
    }
    // Alt+` (the key above Tab): the front app's other windows, like Cmd+` on a Mac.
    if vk == VK_OEM_3.0 as u32 && SWITCHER_ON.load(Ordering::Relaxed) && !fullscreen() {
        if down {
            USED.with(|u| u.set(true));
            post(WM_APP_WINDOW, held(VK_SHIFT) as usize);
        }
        return true;
    }
    if vk == VK_SPACE.0 as u32 && SPOTLIGHT_ON.load(Ordering::Relaxed) && !fullscreen() {
        if down {
            USED.with(|u| u.set(true));
            post(WM_SPOTLIGHT, 0);
        }
        return true;
    }
    false
}

/// The island's music button: open the music app chosen in the menu.
pub fn post_music_button() {
    unsafe {
        let _ = PostMessageW(HOST.with(|h| h.get()), WM_MUSIC_TOGGLE, WPARAM(1), LPARAM(0));
    }
}

/// Ask the host to show / hide the YouTube Music panel (from the island etc.).
pub fn post_music_toggle() {
    unsafe {
        let _ = PostMessageW(HOST.with(|h| h.get()), WM_MUSIC_TOGGLE, WPARAM(0), LPARAM(0));
    }
}

/// Messages for the wallpaper windows (video ready).
pub fn wallpaper_event(msg: u32) -> bool {
    with_app(|a| {
        let handled = a.wallpaper.handle(msg);
        // The video background is now available for the cards' frosted glass.
        if handled {
            let screens = a.wallpaper.screens();
            if let Some(d) = &mut a.desk {
                d.attach(screens);
            }
        }
        handled
    })
    .unwrap_or(false)
}

/// Messages for the island window.
pub fn island_event(msg: u32, wp: WPARAM, lp: LPARAM) -> bool {
    with_app(|a| {
        let App { island, comp, gfx, .. } = a;
        island.as_mut().map(|i| i.handle(comp, gfx, msg, wp, lp)).unwrap_or(false)
    })
    .unwrap_or(false)
}

/// Primary monitor rect and its DPI scale.
fn primary_monitor() -> (RECT, f32) {
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTOPRIMARY};
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    unsafe {
        let mon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(mon, &mut info);
        let (mut dx, mut dy) = (96u32, 96u32);
        let _ = GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
        (info.rcMonitor, dx as f32 / 96.0)
    }
}
