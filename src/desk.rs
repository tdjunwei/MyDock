//! Desktop boxes (Fences-style) and widgets, drawn on the wallpaper layer.
//!
//! * Boxes group the desktop's items by type (应用 / 文件夹 / 文档 / 图片 / 媒体 / 压缩包 / 其他).
//!   Nothing is moved: a box is a view of the Desktop folders; the desktop icon view is just
//!   hidden while boxes are on (shown again when they are turned off, or by Explorer restarting).
//!   Double-click opens an item, right-click gives its system menu, the header drags the box
//!   and a click on it folds the box; the wheel scrolls.
//! * Widgets: clocks, date and calendar, battery, system, countdown, music, AI usage, notes, daily
//!   tasks and weather, in three sizes and three styles (see `widgets`).
//!
//! Cards live in the wallpaper windows' DirectComposition trees, so they stay under every
//! window and survive "Show desktop". Their frosted glass is a blurred copy of the actual
//! background (image or video) behind them, plus the shared material tint and glass rim. The
//! desktop gets no clicks for them, so a low-level mouse hook routes the mouse to us — only
//! while the pointer is over a card on the desktop itself.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use windows::core::{w, Interface, Result, HSTRING, PCWSTR};
use windows::Foundation::Numerics::Matrix3x2;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectComposition::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM};
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::{GetSystemTimes, WaitForMultipleObjects};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::comp::{Look, Material};
use crate::config::DeskConfig;
use crate::gfx::Gfx;
use crate::iconloader::{IconLoader, Source, ICON_PX};
use crate::util::log;
use crate::wallpaper::DeskScreen;

#[path = "widgets.rs"]
mod widgets;
#[path = "deskdrag.rs"]
mod drag;

/// Mouse event routed from the hook: wParam = message, lParam = packed screen point.
pub const WM_DESK_MOUSE: u32 = WM_APP + 60;
/// Wheel routed from the hook: wParam = delta, lParam = packed screen point.
pub const WM_DESK_WHEEL: u32 = WM_APP + 61;
/// Background icon decodes are ready.
pub const WM_DESK_ICONS: u32 = WM_APP + 62;
/// A Desktop folder changed.
pub const WM_DESK_CHANGED: u32 = WM_APP + 63;
/// Host timers.
pub const TIMER_DESK_TICK: usize = 8;
pub const TIMER_DESK_RESCAN: usize = 9;
/// Fold / unfold animation finished: settle final sizes.
pub const TIMER_DESK_ANIM: usize = 10;
/// Drop the visuals of removed cards once they have faded out.
pub const TIMER_DESK_REAP: usize = 11;
/// New cards fade in, removed ones fade out (instead of popping).
const FADE_IN_MS: f32 = 220.0;
const FADE_OUT_MS: f32 = 160.0;
/// Fold / unfold animation length.
/// Wallpaper brightness sample size.
const SAMPLE_W: u32 = 48;
const SAMPLE_H: u32 = 27;
const ANIM_MS: f32 = 240.0;
/// Hover highlight glide length.
const GLIDE_MS: f32 = 120.0;

/// A music widget button (wParam: 0 previous, 1 play / pause, 2 next).
pub const WM_DESK_MEDIA_CMD: u32 = WM_APP + 68;
/// A box item is being pulled out (wParam = its index in the items): run the shell drag.
pub const WM_DESK_DRAG: u32 = WM_APP + 69;
/// A drag from elsewhere moved (lParam = packed point; wParam 0 over the desktop, 2 off it,
/// 1 the button was let go).
pub const WM_DESK_DROP_HOVER: u32 = WM_APP + 70;
/// Files were dropped on a box (see `drag::take_drop`).
pub const WM_DESK_DROP: u32 = WM_APP + 71;
/// A widget asks to be edited in Settings (wParam = its id).
pub const WM_DESK_EDIT: u32 = WM_APP + 64;
pub use widgets::{today, COLORS, KINDS, SIZES, STYLES};
pub use drag::{drag_item, take_drop};

// Layout in DIPs.
const HEADER: f32 = 36.0;
const PAD: f32 = 10.0;
const CELL_W: f32 = 80.0;
const CELL_H: f32 = 86.0;
const ICON: f32 = 40.0;
const COLS: f32 = 4.0;
const MAX_ROWS: f32 = 3.0;
const RADIUS: f32 = 16.0;
const GAP: f32 = 18.0;
const MARGIN: f32 = 24.0;
/// Shadow reach around a card.
const SHADOW: f32 = 18.0;
/// Drag snapping distance.
const SNAP: f32 = 12.0;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Cat {
    /// This PC, Recycle Bin… (virtual shell items).
    System,
    Apps,
    Folders,
    Docs,
    Images,
    Media,
    Archives,
    Other,
}

impl Cat {
    const ALL: [Cat; 8] = [Cat::System, Cat::Apps, Cat::Folders, Cat::Docs, Cat::Images, Cat::Media, Cat::Archives, Cat::Other];

    /// Also the card's config id ("box:系统"): keep these as they are; [`crate::i18n::tr`] for display.
    fn name(self) -> &'static str {
        match self {
            Cat::System => "系统",
            Cat::Apps => "应用",
            Cat::Folders => "文件夹",
            Cat::Docs => "文档",
            Cat::Images => "图片",
            Cat::Media => "媒体",
            Cat::Archives => "压缩包",
            Cat::Other => "其他",
        }
    }

    fn of(path: &Path, is_dir: bool) -> Cat {
        if is_dir {
            return Cat::Folders;
        }
        let ext = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
        match ext.as_str() {
            "lnk" | "exe" | "appref-ms" | "url" => Cat::Apps,
            "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "txt" | "md" | "rtf" | "csv" | "odt" | "ods" | "odp" | "json" | "xml" | "log" => Cat::Docs,
            "jpg" | "jpeg" | "png" | "gif" | "bmp" | "webp" | "heic" | "svg" | "psd" | "tif" | "tiff" | "ico" | "jxr" => Cat::Images,
            "mp4" | "mkv" | "mov" | "avi" | "wmv" | "webm" | "mp3" | "flac" | "wav" | "m4a" | "aac" | "ogg" => Cat::Media,
            "zip" | "rar" | "7z" | "tar" | "gz" | "iso" | "xz" | "bz2" => Cat::Archives,
            _ => Cat::Other,
        }
    }
}

/// A box: one of the built-in ones (by type) or one the user made.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum BoxId {
    Cat(Cat),
    Custom(u32),
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    Box(BoxId),
    /// A widget (its id in the config).
    Widget(u32),
}

impl Kind {
    fn id(self) -> String {
        match self {
            Kind::Box(BoxId::Cat(c)) => format!("box:{}", c.name()),
            Kind::Box(BoxId::Custom(n)) => format!("custom:{n}"),
            Kind::Widget(n) => format!("w:{n}"),
        }
    }
}

struct Item {
    name: String,
    /// File path, or a shell parsing name ("shell:::{CLSID}") for system items.
    path: PathBuf,
    key: String,
    cat: Cat,
}

/// The visuals of a card on its monitor's overlay.
struct View {
    screen: usize,
    /// Soft shadow under the card (a pre-blurred rounded rect, redrawn on resize).
    shadow: IDCompositionVisual2,
    shadow_surface: Option<IDCompositionSurface>,
    shadow_size: (u32, u32),
    root: IDCompositionVisual2,
    clip: IDCompositionRectangleClip,
    /// Blurred copy of the background behind the card: (blur host, shift, shift clip).
    /// `shift` is offset by minus the card position so the copy lines up with the real
    /// background; it moves opposite to the card while the card animates.
    copy: Option<(IDCompositionVisual2, IDCompositionVisual2, IDCompositionRectangleClip)>,
    /// Hover highlight (one cell, glides between items).
    hl: IDCompositionVisual2,
    hl_surface: Option<IDCompositionSurface>,
    hl_pos: (f32, f32),
    hl_on: bool,
    fg: IDCompositionVisual2,
    surface: Option<IDCompositionSurface>,
    size: (u32, u32),
}

struct Card {
    kind: Kind,
    /// Screen position (physical px) and size.
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    scroll: f32,
    collapsed: bool,
    /// Box contents (indices into `Desk::items`).
    items: Vec<usize>,
    view: Option<View>,
}

/// What the pointer is over inside a card.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Part {
    /// Box header, or anywhere on a widget.
    Header,
    /// A box item (index into the card's items).
    Item(usize),
    /// Gaps / empty space in a box body.
    Body,
}

struct Drag {
    card: usize,
    from: POINT,
    origin: (i32, i32),
    moved: bool,
}

// Shared with the mouse hook, which runs on its own thread (see util::HookThread).
/// Card rectangles (screen px).
static HIT: std::sync::Mutex<Vec<RECT>> = std::sync::Mutex::new(Vec::new());
static HOOK_HOST: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);
/// A press/drag is in progress: route every mouse event to us.
static CAPTURE: AtomicBool = AtomicBool::new(false);
/// Something is hovered: keep sending moves so we notice leaving.
static HOVERING: AtomicBool = AtomicBool::new(false);

pub struct Desk {
    gfx: Rc<Gfx>,
    host: HWND,
    s: f32,
    look: Look,
    pub cfg: DeskConfig,
    dirty: bool,
    /// Cards whose contents changed size: they glide to it after the next `refresh_all`.
    resizing: Vec<usize>,
    /// Height kept free at the top of every screen (the menu bar), in points.
    top_inset: f32,
    screens: Vec<DeskScreen>,
    /// Per screen: the wallpaper image pre-blurred at reduced size, and the scale from
    /// monitor pixels to it. Cards paint their frosted glass from it (anti-aliased corners).
    backdrops: Vec<Option<(ID2D1Bitmap1, f32)>>,
    /// Removed cards fading out (dropped by `reap`).
    dying: Vec<View>,
    /// Per screen: the wallpaper at 48×27 (BGRA), to judge how bright it is behind a card.
    brightness: Vec<Option<Vec<u8>>>,
    items: Vec<Item>,
    cards: Vec<Card>,
    loader: IconLoader,
    icons: HashMap<String, Option<ID2D1Bitmap>>,
    requested: HashSet<String>,
    hover: Option<(usize, Part)>,
    selected: Option<(usize, usize)>,
    drag: Option<Drag>,
    press: Option<(usize, Option<usize>)>,
    /// Where that press went down (an item pulled further than a few pixels is dragged).
    press_at: POINT,
    last_click: Option<(usize, usize, Instant)>,
    cpu_last: Option<(u64, u64)>,
    cpu: f32,
    /// What the widgets show besides the time (music, AI usage, weather…).
    feeds: widgets::Feeds,
    /// Widgets were not redrawn while a fullscreen app was in front: catch up after.
    behind: bool,
    /// The day, to reset daily tasks and turn the countdowns over.
    day: u16,
    /// Last seen Recycle Bin state (full?), to refresh its icon.
    bin_full: Option<bool>,
    minute: (u16, u16),
    ticks: u32,
    icons_hidden: Option<HWND>,
    stop: Arc<AtomicBool>,
    /// The mouse hook (unhooked on drop).
    _hook: crate::util::HookThread,
}

impl Desk {
    pub fn new(gfx: Rc<Gfx>, host: HWND, cfg: DeskConfig, look: Look, s: f32) -> Self {
        let notify_host = host.0 as isize;
        let loader = IconLoader::start(move || unsafe {
            let _ = PostMessageW(HWND(notify_host as *mut _), WM_DESK_ICONS, WPARAM(0), LPARAM(0));
        });
        HOOK_HOST.store(host.0 as isize, Ordering::Relaxed);
        let hook = crate::util::HookThread::start(WH_MOUSE_LL, Some(mouse_hook));
        let stop = Arc::new(AtomicBool::new(false));
        watch_desktop(host, stop.clone());
        unsafe {
            SetTimer(host, TIMER_DESK_TICK, 1000, None);
        }
        let mut desk = Self {
            gfx,
            host,
            s,
            look,
            cfg,
            dirty: false,
            resizing: Vec::new(),
            top_inset: 0.0,
            screens: Vec::new(),
            backdrops: Vec::new(),
            dying: Vec::new(),
            brightness: Vec::new(),
            items: Vec::new(),
            cards: Vec::new(),
            loader,
            icons: HashMap::new(),
            requested: HashSet::new(),
            hover: None,
            selected: None,
            drag: None,
            press: None,
            press_at: POINT::default(),
            last_click: None,
            cpu_last: None,
            cpu: 0.0,
            feeds: widgets::Feeds::default(),
            behind: false,
            day: 0,
            bin_full: None,
            minute: (99, 99),
            ticks: 0,
            icons_hidden: None,
            stop,
            _hook: hook,
        };
        desk.sample_cpu();
        desk.scan();
        desk.build_cards();
        desk
    }

    /// Move every card to monitor `index` (menu order), laid out afresh.
    pub fn move_to_monitor(&mut self, index: usize) {
        self.cfg.monitor = index;
        self.cfg.positions.clear();
        for card in &mut self.cards {
            card.x = i32::MIN;
        }
        self.dirty = true;
        self.refresh_all();
    }

    /// Whether the config changed (positions, folding…); clears the flag.
    pub fn take_dirty(&mut self) -> bool {
        std::mem::take(&mut self.dirty)
    }

    /// (Re)attach to the wallpaper windows (after the wallpaper was rebuilt).
    /// Whether `screens` are the ones the cards already live on (then a config change needs
    /// no rebuild — rebuilding every card is what made them flash).
    pub fn same_screens(&self, screens: &[DeskScreen]) -> bool {
        let raw = |u: &Option<windows::core::IUnknown>| u.as_ref().map(|x| x.as_raw());
        self.screens.len() == screens.len()
            && self.screens.iter().zip(screens).all(|(a, b)| {
                a.monitor == b.monitor && a.overlay.as_raw() == b.overlay.as_raw() && a.image == b.image && a.thumbnail == b.thumbnail && raw(&a.background) == raw(&b.background)
            })
    }

    /// Drop the visuals of cards that finished fading out.
    pub fn reap(&mut self) {
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::KillTimer(self.host, TIMER_DESK_REAP);
        }
        for v in std::mem::take(&mut self.dying) {
            self.drop_view(Some(v));
        }
        self.commit();
    }

    /// Fade a card's visuals (card + shadow) between opacities.
    fn fade_view(&self, v: &View, from: f32, to: f32, ms: f32) {
        for visual in [&v.root, &v.shadow] {
            if let (Ok(v3), Some(a)) = (visual.cast::<IDCompositionVisual3>(), self.ease(from, to, ms)) {
                unsafe {
                    let _ = v3.SetOpacity(&a);
                }
            }
        }
    }

    pub fn attach(&mut self, screens: Vec<DeskScreen>) {
        // Take the old visuals out of the old overlays (the windows may still exist: leaving
        // them would leave frozen copies of the cards behind the new ones).
        let old: Vec<Option<View>> = self.cards.iter_mut().map(|c| c.view.take()).collect();
        for v in old {
            self.drop_view(v);
        }
        self.commit();
        self.screens = screens;
        self.backdrops = (0..self.screens.len()).map(|i| self.make_backdrop(i)).collect();
        self.brightness = (0..self.screens.len()).map(|i| self.wallpaper_sample(i)).collect();
        self.refresh_all();
        log!(
            "desk: {} card(s) on {} screen(s), background: {:?}, items: {}",
            self.cards.len(),
            self.screens.len(),
            self.screens.iter().map(|s| s.background.is_some()).collect::<Vec<_>>(),
            self.items.len()
        );
    }

    /// The screen's wallpaper shrunk to 48×27 BGRA pixels (for brightness under a card). For
    /// a video wallpaper: its thumbnail frame.
    fn wallpaper_sample(&self, screen: usize) -> Option<Vec<u8>> {
        let sc = self.screens.get(screen)?;
        if sc.image.is_none() {
            let thumb = sc.thumbnail.as_ref()?;
            return unsafe { crate::iconloader::thumbnail_pixels(&self.gfx.wic, thumb, SAMPLE_W, SAMPLE_H).ok() };
        }
        let path = sc.image.as_ref()?;
        unsafe {
            let src = self.gfx.load_cover(path, SAMPLE_W, SAMPLE_H).ok()?;
            let mut px = vec![0u8; (SAMPLE_W * SAMPLE_H * 4) as usize];
            src.CopyPixels(std::ptr::null(), SAMPLE_W * 4, &mut px).ok()?;
            Some(px)
        }
    }

    /// How much to darken card `i`'s glass for the wallpaper behind it.
    fn card_dim(&self, i: usize, w: f32, h: f32) -> f32 {
        let card = &self.cards[i];
        let Some(v) = &card.view else { return 0.0 };
        let (Some(Some(px)), Some(sc)) = (self.brightness.get(v.screen), self.screens.get(v.screen)) else { return 0.0 };
        let m = sc.monitor;
        let (mw, mh) = ((m.right - m.left).max(1) as f32, (m.bottom - m.top).max(1) as f32);
        let cell = |x: f32, y: f32| (((x / mw) * SAMPLE_W as f32) as i32, ((y / mh) * SAMPLE_H as f32) as i32);
        let (x0, y0) = cell((card.x - m.left) as f32, (card.y - m.top) as f32);
        let (x1, y1) = cell((card.x - m.left) as f32 + w, (card.y - m.top) as f32 + h);
        let mut sub = Vec::new();
        for y in y0.max(0)..=y1.min(SAMPLE_H as i32 - 1) {
            for x in x0.max(0)..=x1.min(SAMPLE_W as i32 - 1) {
                let k = ((y as u32 * SAMPLE_W + x as u32) * 4) as usize;
                sub.extend_from_slice(&px[k..k + 4]);
            }
        }
        crate::comp::dim_for(crate::comp::luminance(&sub))
    }

    /// Blur the screen's wallpaper image once (at half size: cheaper and smoother).
    fn make_backdrop(&self, screen: usize) -> Option<(ID2D1Bitmap1, f32)> {
        let sc = self.screens.get(screen)?;
        let path = sc.image.as_ref()?;
        let m = sc.monitor;
        let (w, h) = (((m.right - m.left) / 2).max(1) as u32, ((m.bottom - m.top) / 2).max(1) as u32);
        unsafe {
            let src = self.gfx.load_cover(path, w, h).ok()?;
            let dc = self.gfx.d2d.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE).ok()?;
            dc.SetDpi(96.0, 96.0);
            let image = dc.CreateBitmapFromWicBitmap(&src, None).ok()?;
            let props = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
                dpiX: 96.0,
                dpiY: 96.0,
                bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET,
                ..Default::default()
            };
            let target = dc.CreateBitmap(D2D_SIZE_U { width: w, height: h }, None, 0, &props).ok()?;
            let blur = dc.CreateEffect(&CLSID_D2D1GaussianBlur).ok()?;
            blur.SetInput(0, &image, true);
            let sigma = 13.0 * self.s;
            blur.SetValue(D2D1_GAUSSIANBLUR_PROP_STANDARD_DEVIATION.0 as u32, D2D1_PROPERTY_TYPE_FLOAT, &sigma.to_le_bytes()).ok()?;
            blur.SetValue(D2D1_GAUSSIANBLUR_PROP_BORDER_MODE.0 as u32, D2D1_PROPERTY_TYPE_ENUM, &(D2D1_BORDER_MODE_HARD.0 as u32).to_le_bytes()).ok()?;
            dc.SetTarget(&target);
            dc.BeginDraw();
            dc.Clear(Some(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 1.0 }));
            let out = blur.GetOutput().ok()?;
            dc.DrawImage(&out, None, None, D2D1_INTERPOLATION_MODE_LINEAR, D2D1_COMPOSITE_MODE_SOURCE_OVER);
            dc.EndDraw(None, None).ok()?;
            dc.SetTarget(None);
            Some((target, w as f32 / (m.right - m.left) as f32))
        }
    }

    /// The top of the free area on a monitor (below the menu bar, when there is one).
    fn top_of(&self, m: &RECT) -> i32 {
        m.top + (self.top_inset * self.s).round() as i32
    }

    /// The gap kept from a screen's top edge: the usual margin, or the gap between cards
    /// below the menu bar (it already sets the cards apart from the edge).
    fn top_margin(&self) -> i32 {
        ((if self.top_inset > 0.0 { GAP } else { MARGIN }) * self.s) as i32
    }

    /// The menu bar came or went: keep the cards clear of it.
    pub fn set_top_inset(&mut self, points: f32) {
        if self.top_inset == points {
            return;
        }
        self.top_inset = points;
        let moved = self.clear_top();
        for (i, (fx, fy)) in moved {
            self.ensure_view(i);
            self.slide_card(i, fx, fy);
        }
        self.update_hit();
        self.commit();
    }

    /// Move the cards of each screen down together (keeping their layout) when the top one
    /// reaches into the menu bar. Returns the moved cards and where they were.
    fn clear_top(&mut self) -> Vec<(usize, (i32, i32))> {
        let mut moved = Vec::new();
        if self.top_inset <= 0.0 {
            return moved;
        }
        let monitors: Vec<RECT> = self.screens.iter().map(|s| s.monitor).collect();
        for m in monitors {
            let on: Vec<usize> = (0..self.cards.len())
                .filter(|&i| {
                    let c = &self.cards[i];
                    let cx = c.x + c.w / 2;
                    c.x != i32::MIN && cx >= m.left && cx < m.right && c.y + c.h / 2 >= m.top && c.y + c.h / 2 < m.bottom
                })
                .collect();
            // Column by column (cards whose spans overlap sideways): only a column reaching
            // under the bar moves down, as a whole, so other columns keep their line.
            let mut columns: Vec<Vec<usize>> = Vec::new();
            for &i in &on {
                let (l, r) = (self.cards[i].x, self.cards[i].x + self.cards[i].w);
                let touching: Vec<usize> = (0..columns.len())
                    .filter(|&k| columns[k].iter().any(|&j| l < self.cards[j].x + self.cards[j].w && r > self.cards[j].x))
                    .collect();
                let mut merged = vec![i];
                for &k in touching.iter().rev() {
                    merged.extend(columns.remove(k));
                }
                columns.push(merged);
            }
            let limit = self.top_of(&m) + self.top_margin();
            for column in columns {
                let Some(min_y) = column.iter().map(|&i| self.cards[i].y).min() else { continue };
                let shift = limit - min_y;
                if shift <= 0 {
                    continue;
                }
                for i in column {
                    let c = &mut self.cards[i];
                    moved.push((i, (c.x, c.y)));
                    c.y += shift;
                    let id = c.kind.id();
                    self.cfg.positions.insert(id, [c.x, c.y]);
                }
                self.dirty = true;
            }
        }
        moved
    }

    /// Place, (re)create where needed and redraw every card.
    fn refresh_all(&mut self) {
        self.layout_defaults();
        self.clear_top();
        for i in 0..self.cards.len() {
            self.ensure_view(i);
            self.draw(i);
        }
        self.update_hit();
        self.commit();
        for k in std::mem::take(&mut self.resizing) {
            if k < self.cards.len() {
                self.resize_card(k);
            }
        }
    }

    pub fn set_look(&mut self, look: Look) {
        self.look = look;
        let m = Material::of(look);
        for card in &self.cards {
            if let Some((host, _, _)) = card.view.as_ref().and_then(|v| v.copy.as_ref()) {
                if let Ok(v3) = host.cast::<IDCompositionVisual3>() {
                    unsafe {
                        let _ = v3.SetOpacity2(m.backdrop_opacity);
                    }
                }
            }
        }
        for i in 0..self.cards.len() {
            self.draw(i);
        }
        self.commit();
    }

    /// Paint every card again (the UI language changed).
    pub fn redraw(&mut self) {
        for i in 0..self.cards.len() {
            self.draw(i);
        }
        self.commit();
    }

    /// Apply a changed config (menu toggles): rebuild the cards.
    pub fn set_config(&mut self, cfg: DeskConfig) {
        self.cfg = cfg;
        self.build_cards();
        self.refresh_all();
    }

    // ---------------------------------------------------------------- contents

    /// Read the user's and the public Desktop folders.
    fn scan(&mut self) {
        let mut items = Vec::new();
        for dir in desktop_dirs() {
            let Ok(rd) = std::fs::read_dir(&dir) else { continue };
            for e in rd.flatten() {
                let path = e.path();
                let name = e.file_name().to_string_lossy().into_owned();
                if name.eq_ignore_ascii_case("desktop.ini") || name.starts_with("~$") {
                    continue;
                }
                let attrs = e.metadata().map(|m| std::os::windows::fs::MetadataExt::file_attributes(&m)).unwrap_or(0);
                if attrs & (FILE_ATTRIBUTE_HIDDEN.0 | FILE_ATTRIBUTE_SYSTEM.0) != 0 {
                    continue;
                }
                let is_dir = path.is_dir();
                let ext = path.extension().map(|x| x.to_string_lossy().to_lowercase()).unwrap_or_default();
                let display = if !is_dir && matches!(ext.as_str(), "lnk" | "url" | "appref-ms") {
                    path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or(name)
                } else {
                    name
                };
                let key = format!("desk:{}", path.display());
                let cat = Cat::of(&path, is_dir);
                items.push(Item { name: display, path, key, cat });
            }
        }
        items.sort_by_key(|i| i.name.to_lowercase());
        items.splice(0..0, system_items());
        self.items = items;
    }

    fn build_cards(&mut self) {
        let mut old: Vec<Card> = std::mem::take(&mut self.cards);
        let s = self.s;
        let mut cards = Vec::new();
        if self.cfg.boxes {
            let homes: Vec<BoxId> = (0..self.items.len()).map(|i| self.home_of(i)).collect();
            let collapsed_ids = self.cfg.collapsed.clone();
            let mut push = |b: BoxId, keep_empty: bool| {
                let items: Vec<usize> = (0..homes.len()).filter(|&i| homes[i] == b).collect();
                if items.is_empty() && !keep_empty {
                    return;
                }
                let kind = Kind::Box(b);
                let collapsed = collapsed_ids.contains(&kind.id());
                cards.push(Card { kind, x: i32::MIN, y: 0, w: 0, h: 0, scroll: 0.0, collapsed, items, view: None });
            };
            for cat in Cat::ALL {
                push(BoxId::Cat(cat), false);
            }
            // The user's boxes show even when empty (so things can be moved in).
            for b in self.cfg.custom_boxes.clone() {
                push(BoxId::Custom(b.id), true);
            }
        }
        for wg in &self.cfg.items {
            cards.push(Card { kind: Kind::Widget(wg.id), x: i32::MIN, y: 0, w: 0, h: 0, scroll: 0.0, collapsed: false, items: Vec::new(), view: None });
        }
        // Cards that come back at a remembered spot (not already on screen).
        let mut restored = Vec::new();
        for (k, card) in cards.iter_mut().enumerate() {
            let (w, h) = size_of(card, s, &self.cfg);
            card.w = w;
            card.h = h;
            // Keep the place (and visuals: no flicker) of cards that existed before (rescan).
            if let Some(prev) = old.iter_mut().find(|c| c.kind == card.kind) {
                card.x = prev.x;
                card.y = prev.y;
                card.scroll = prev.scroll;
                card.view = prev.view.take();
                // Items came or went: start at the old size and glide (see `refresh_all`).
                if card.view.is_some() && prev.h != card.h && !card.collapsed {
                    card.h = prev.h;
                    self.resizing.push(k);
                }
            } else if let Some([x, y]) = self.cfg.positions.get(&card.kind.id()) {
                card.x = *x;
                card.y = *y;
                restored.push(k);
            }
        }
        // Cards never overlap: a card coming back whose remembered spot is now taken (another
        // card was moved there meanwhile) gets a free spot instead (layout_defaults). Cards
        // already on screen keep theirs; among the returning ones, the first wins.
        for (n, &k) in restored.iter().enumerate() {
            let c = &cards[k];
            let taken = cards.iter().enumerate().any(|(j, o)| {
                j != k && o.x != i32::MIN && (!restored.contains(&j) || restored[..n].contains(&j)) && rects_overlap((c.x, c.y, c.w, c.h), (o.x, o.y, o.w, o.h))
            });
            if taken {
                cards[k].x = i32::MIN;
            }
        }
        // Removed cards fade out, then their visuals are dropped.
        let mut fading = false;
        for card in old {
            if let Some(v) = card.view {
                self.fade_view(&v, 1.0, 0.0, FADE_OUT_MS);
                self.dying.push(v);
                fading = true;
            }
        }
        if fading {
            self.commit();
            unsafe {
                windows::Win32::UI::WindowsAndMessaging::SetTimer(self.host, TIMER_DESK_REAP, (FADE_OUT_MS + 60.0) as u32, None);
            }
        }
        self.cards = cards;
        self.hover = None;
        self.selected = None;
        self.request_icons();
        self.show_desktop_icons(!(self.cfg.boxes || self.cfg.hide_icons));
    }

    /// The box item `i` goes in: a user's box it was moved to, else its type's box (or
    /// "其他" when that box was removed).
    fn home_of(&self, i: usize) -> BoxId {
        let it = &self.items[i];
        if let Some(b) = self.cfg.custom_boxes.iter().find(|b| b.items.iter().any(|k| *k == it.key)) {
            return BoxId::Custom(b.id);
        }
        if it.cat != Cat::Other && self.cfg.removed_boxes.iter().any(|r| r == it.cat.name()) {
            return BoxId::Cat(Cat::Other);
        }
        BoxId::Cat(it.cat)
    }

    /// A box's title.
    fn box_title(&self, b: BoxId) -> String {
        match b {
            BoxId::Cat(c) => crate::i18n::tr(c.name()).to_string(),
            BoxId::Custom(n) => self.cfg.custom_boxes.iter().find(|c| c.id == n).map(|c| c.name.clone()).unwrap_or_default(),
        }
    }

    /// Put desktop item `key` in box `to` (a user's box, or back to its own type's box).
    fn move_item(&mut self, key: &str, to: BoxId) {
        for b in &mut self.cfg.custom_boxes {
            b.items.retain(|k| k != key);
        }
        if let BoxId::Custom(n) = to {
            if let Some(b) = self.cfg.custom_boxes.iter_mut().find(|b| b.id == n) {
                b.items.push(key.to_string());
            }
        }
        self.dirty = true;
        self.build_cards();
        self.refresh_all();
    }

    /// Make a box (asking for its name); its id.
    fn new_box(&mut self) -> Option<u32> {
        let n = self.cfg.custom_boxes.len() + 1;
        let initial = crate::i18n::fill(crate::i18n::tr("收纳盒 {}"), &[&n]);
        let name = crate::menu::prompt(crate::i18n::tr("新收纳盒的名称"), &initial)?;
        let id = self.cfg.custom_boxes.iter().map(|b| b.id).max().unwrap_or(0) + 1;
        self.cfg.custom_boxes.push(crate::config::CustomBox { id, name, items: Vec::new() });
        self.dirty = true;
        Some(id)
    }

    /// Right-click on item `n` of box `i`: the shell's menu with "Move to" our boxes on top.
    fn item_menu(&mut self, i: usize, n: usize, pt: POINT) {
        const NEW: u32 = 0;
        let item = self.cards[i].items[n];
        let key = self.items[item].key.clone();
        let path = self.items[item].path.to_string_lossy().into_owned();
        let here = match self.cards[i].kind {
            Kind::Box(b) => Some(b),
            _ => None,
        };
        let own = BoxId::Cat(if self.cfg.removed_boxes.iter().any(|r| r == self.items[item].cat.name()) { Cat::Other } else { self.items[item].cat });
        // Other boxes it can go to: the user's boxes, and back to its own type's box.
        let mut targets: Vec<(BoxId, String)> = self.cfg.custom_boxes.iter().map(|b| (BoxId::Custom(b.id), b.name.clone())).collect();
        targets.insert(0, (own, self.box_title(own)));
        targets.retain(|(b, _)| Some(*b) != here);
        let mut entries: Vec<(u32, String)> = targets.iter().enumerate().map(|(k, (_, name))| (k as u32 + 1, name.clone())).collect();
        entries.push((NEW, crate::i18n::tr("新建收纳盒…").to_string()));
        match crate::shellmenu::show_with_extra(self.host, &path, pt, crate::i18n::tr("移到"), &entries) {
            crate::shellmenu::Choice::Extra(NEW) => {
                if let Some(id) = self.new_box() {
                    self.move_item(&key, BoxId::Custom(id));
                }
            }
            crate::shellmenu::Choice::Extra(k) => {
                if let Some((b, _)) = targets.get(k as usize - 1) {
                    self.move_item(&key, *b);
                }
            }
            _ => {}
        }
    }

    /// Place cards without a saved position: boxes in columns from the primary monitor's
    /// top-left, widgets down its right edge.
    fn layout_defaults(&mut self) {
        if self.cards.iter().all(|c| c.x != i32::MIN) {
            return;
        }
        // New cards go to the monitor chosen in the menu (default: the primary one).
        let monitors = ordered_monitors(self.screens.iter().map(|s| s.monitor).collect());
        let Some(primary) = monitors.get(self.cfg.monitor).or(monitors.first()).copied() else {
            return;
        };
        let s = self.s;
        let (margin, gap) = ((MARGIN * s) as i32, (GAP * s) as i32);
        for i in 0..self.cards.len() {
            if self.cards[i].x != i32::MIN {
                continue;
            }
            let (w, h) = (self.cards[i].w, self.cards[i].h);
            let is_box = matches!(self.cards[i].kind, Kind::Box(_));
            // Boxes fill columns from the left edge, widgets from the right edge; within a
            // column, take the first free spot below the cards already there.
            let step = w + gap;
            let columns = ((primary.right - primary.left - 2 * margin) / step.max(1)).max(1);
            let mut spot = None;
            'search: for col in 0..columns {
                let x = if is_box { primary.left + margin + col * step } else { primary.right - margin - w - col * step };
                let mut y = self.top_of(&primary) + self.top_margin();
                while y + h <= primary.bottom - margin {
                    let hit = self.cards.iter().enumerate().find(|(k, c)| {
                        *k != i && c.x != i32::MIN && x < c.x + c.w + gap && x + w + gap > c.x && y < c.y + c.h + gap && y + h + gap > c.y
                    });
                    match hit {
                        Some((_, c)) => y = c.y + c.h + gap,
                        None => {
                            spot = Some((x, y));
                            break 'search;
                        }
                    }
                }
            }
            let (x, y) = spot.unwrap_or((primary.left + margin, self.top_of(&primary) + self.top_margin()));
            self.cards[i].x = x;
            self.cards[i].y = y;
            // Remember it, so cards don't move between runs.
            let id = self.cards[i].kind.id();
            self.cfg.positions.insert(id, [x, y]);
            self.dirty = true;
        }
    }

    fn request_icons(&mut self) {
        for card in &self.cards {
            for &i in &card.items {
                let it = &self.items[i];
                if self.requested.insert(it.key.clone()) {
                    self.loader.request(it.key.clone(), Source::Shell(it.path.to_string_lossy().into_owned()));
                }
            }
        }
    }

    /// Decoded icons arrived: make bitmaps and redraw the boxes.
    pub fn icons_arrived(&mut self) {
        let done: Vec<_> = self.loader.done.lock().map(|mut d| std::mem::take(&mut *d)).unwrap_or_default();
        if done.is_empty() {
            return;
        }
        for d in done {
            let bmp = d.pixels.as_deref().and_then(|px| self.gfx.bitmap_from_pixels(px, ICON_PX, ICON_PX));
            self.icons.insert(d.key, bmp);
        }
        for i in 0..self.cards.len() {
            if matches!(self.cards[i].kind, Kind::Box(_)) {
                self.draw(i);
            }
        }
        self.commit();
    }

    /// The Desktop folders changed: rescan and rebuild the boxes (positions kept).
    pub fn rescan(&mut self) {
        if !self.cfg.boxes {
            return;
        }
        self.scan();
        self.build_cards();
        self.refresh_all();
    }

    /// Once a second: clock / calendar on minute change, system monitor every 2 s.
    pub fn tick(&mut self) {
        self.ticks += 1;
        let st = unsafe { GetLocalTime() };
        let minute = (st.wHour, st.wMinute);
        let new_minute = minute != self.minute;
        self.minute = minute;
        let sample = self.ticks % 2 == 0;
        if sample {
            self.sample_cpu();
            self.check_recycle_bin();
        }
        let new_day = st.wDay != self.day;
        self.day = st.wDay;
        // Nobody sees the desktop under a fullscreen game or video: catch up afterwards.
        if fullscreen_in_front() {
            self.behind |= new_minute || sample;
            return;
        }
        let catch_up = std::mem::take(&mut self.behind);
        let mut changed = false;
        for i in 0..self.cards.len() {
            let Kind::Widget(id) = self.cards[i].kind else { continue };
            let Some(kind) = self.widget(id).map(|w| w.kind.clone()) else { continue };
            let redraw = catch_up
                || match kind.as_str() {
                    "system" => sample,
                    "battery" => self.ticks % 20 == 0 || new_minute,
                    "countdown" | "tasks" | "date" => new_day || new_minute,
                    "music" | "ai" | "weather" | "notes" => false,
                    _ => new_minute,
                };
            if redraw {
                self.draw(i);
                changed = true;
            }
        }
        if changed {
            self.commit();
        }
    }

    /// The Recycle Bin icon shows full / empty: re-fetch it when that changes.
    fn check_recycle_bin(&mut self) {
        const BIN: &str = "desk:shell:::{645FF040-5081-101B-9F08-00AA002F954E}";
        let full = unsafe {
            let mut info = SHQUERYRBINFO { cbSize: std::mem::size_of::<SHQUERYRBINFO>() as u32, ..Default::default() };
            SHQueryRecycleBinW(PCWSTR::null(), &mut info).is_ok() && info.i64NumItems > 0
        };
        if self.bin_full == Some(full) {
            return;
        }
        let first = self.bin_full.is_none();
        self.bin_full = Some(full);
        if first {
            return;
        }
        if let Some(item) = self.items.iter().find(|i| i.key == BIN) {
            self.icons.remove(BIN);
            self.loader.request(BIN.to_string(), Source::Shell(item.path.to_string_lossy().into_owned()));
        }
    }

    fn sample_cpu(&mut self) {
        unsafe {
            let (mut idle, mut kernel, mut user) = (FILETIME::default(), FILETIME::default(), FILETIME::default());
            if GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)).is_err() {
                return;
            }
            let v = |f: FILETIME| ((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64;
            let (idle, total) = (v(idle), v(kernel) + v(user));
            if let Some((pi, pt)) = self.cpu_last {
                let dt = total.saturating_sub(pt);
                if dt > 0 {
                    self.cpu = 1.0 - (idle.saturating_sub(pi) as f32 / dt as f32);
                    self.feeds.cpu = self.cpu;
                }
            }
            self.cpu_last = Some((idle, total));
        }
    }

    // ---------------------------------------------------------------- visuals

    fn screen_of(&self, card: &Card) -> usize {
        let (cx, cy) = (card.x + card.w / 2, card.y + card.h / 2);
        self.screens
            .iter()
            .position(|s| cx >= s.monitor.left && cx < s.monitor.right && cy >= s.monitor.top && cy < s.monitor.bottom)
            .unwrap_or(0)
    }

    fn drop_view(&self, view: Option<View>) {
        if let Some(v) = view {
            if let Some(sc) = self.screens.get(v.screen) {
                unsafe {
                    let _ = sc.overlay.RemoveVisual(&v.root);
                    let _ = sc.overlay.RemoveVisual(&v.shadow);
                }
            }
        }
    }

    /// Create (or move to another monitor) the card's visuals and position them.
    fn ensure_view(&mut self, i: usize) {
        if self.screens.is_empty() {
            return;
        }
        let screen = self.screen_of(&self.cards[i]);
        if self.cards[i].view.as_ref().is_some_and(|v| v.screen != screen) {
            let old = self.cards[i].view.take();
            self.drop_view(old);
        }
        if self.cards[i].view.is_none() {
            match self.make_view(screen) {
                Ok(v) => {
                    // Appear softly.
                    self.fade_view(&v, 0.0, 1.0, FADE_IN_MS);
                    self.cards[i].view = Some(v);
                }
                Err(e) => {
                    log!("desk view failed: {e}");
                    return;
                }
            }
        }
        self.position(i);
    }

    fn make_view(&self, screen: usize) -> Result<View> {
        let dev = &self.gfx.dcomp;
        let sc = &self.screens[screen];
        unsafe {
            let root = dev.CreateVisual()?;
            let clip = dev.CreateRectangleClip()?;
            root.SetClip(&clip)?;
            let painted = self.backdrops.get(screen).is_some_and(|b| b.is_some());
            let copy = match &sc.background {
                Some(bg) if !painted => {
                    let host = dev.CreateVisual()?;
                    let blur = dev.cast::<IDCompositionDevice3>()?.CreateGaussianBlurEffect()?;
                    blur.SetStandardDeviation2(26.0 * self.s)?;
                    blur.SetBorderMode(D2D1_BORDER_MODE_HARD)?;
                    host.SetEffect(&blur)?;
                    if let Ok(v3) = host.cast::<IDCompositionVisual3>() {
                        v3.SetOpacity2(Material::of(self.look).backdrop_opacity)?;
                    }
                    let shift = dev.CreateVisual()?;
                    let shift_clip = dev.CreateRectangleClip()?;
                    shift.SetClip(&shift_clip)?;
                    let copy = dev.CreateVisual()?;
                    copy.SetContent(bg)?;
                    let (sx, sy) = sc.scale;
                    copy.SetTransform2(&Matrix3x2 { M11: sx, M12: 0.0, M21: 0.0, M22: sy, M31: 0.0, M32: 0.0 })?;
                    shift.AddVisual(&copy, false, None)?;
                    host.AddVisual(&shift, false, None)?;
                    root.AddVisual(&host, false, None)?;
                    Some((host, shift, shift_clip))
                }
                _ => None,
            };
            // insertAbove = FALSE with no reference visual means "on top" in DirectComposition.
            let hl = dev.CreateVisual()?;
            root.AddVisual(&hl, false, None)?;
            if let Ok(v3) = hl.cast::<IDCompositionVisual3>() {
                v3.SetOpacity2(0.0)?;
            }
            let fg = dev.CreateVisual()?;
            root.AddVisual(&fg, false, None)?;
            let shadow = dev.CreateVisual()?;
            sc.overlay.AddVisual(&shadow, false, None)?;
            sc.overlay.AddVisual(&root, false, None)?;
            Ok(View {
                screen,
                shadow,
                shadow_surface: None,
                shadow_size: (0, 0),
                root,
                clip,
                copy,
                hl,
                hl_surface: None,
                hl_pos: (0.0, 0.0),
                hl_on: false,
                fg,
                surface: None,
                size: (0, 0),
            })
        }
    }

    /// Position the card's visuals (also the background copy, which must stay aligned
    /// with the real background).
    fn position(&self, i: usize) {
        let card = &self.cards[i];
        let Some(v) = &card.view else { return };
        let Some(sc) = self.screens.get(v.screen) else { return };
        let (lx, ly) = ((card.x - sc.monitor.left) as f32, (card.y - sc.monitor.top) as f32);
        let (w, h) = (card.w as f32, card.h as f32);
        // A rounded DirectComposition clip is not anti-aliased: only use it when the glass
        // comes from the composition blur (video); painted glass has smooth corners itself.
        let r = if v.copy.is_some() { RADIUS * self.s } else { 0.0 };
        let m = SHADOW * self.s;
        unsafe {
            let _ = v.shadow.SetOffsetX2(lx - m);
            let _ = v.shadow.SetOffsetY2(ly - m + 5.0 * self.s);
            let _ = v.root.SetOffsetX2(lx);
            let _ = v.root.SetOffsetY2(ly);
            let c = &v.clip;
            let _ = c.SetLeft2(0.0);
            let _ = c.SetTop2(0.0);
            let _ = c.SetRight2(w);
            let _ = c.SetBottom2(h);
            for set in [
                IDCompositionRectangleClip::SetTopLeftRadiusX2,
                IDCompositionRectangleClip::SetTopLeftRadiusY2,
                IDCompositionRectangleClip::SetTopRightRadiusX2,
                IDCompositionRectangleClip::SetTopRightRadiusY2,
                IDCompositionRectangleClip::SetBottomLeftRadiusX2,
                IDCompositionRectangleClip::SetBottomLeftRadiusY2,
                IDCompositionRectangleClip::SetBottomRightRadiusX2,
                IDCompositionRectangleClip::SetBottomRightRadiusY2,
            ] {
                let _ = set(c, r);
            }
            if let Some((_, shift, shift_clip)) = &v.copy {
                let _ = shift.SetOffsetX2(-lx);
                let _ = shift.SetOffsetY2(-ly);
                // Only blur what is behind the card (plus the blur's reach).
                let reach = 60.0 * self.s;
                let _ = shift_clip.SetLeft2(lx - reach);
                let _ = shift_clip.SetTop2(ly - reach);
                let _ = shift_clip.SetRight2(lx + w + reach);
                let _ = shift_clip.SetBottom2(ly + h + reach);
            }
        }
    }

    fn commit(&self) {
        unsafe {
            let _ = self.gfx.dcomp.Commit();
        }
    }

    /// A DirectComposition animation from `from` to `to` over `ms` (cubic ease-out).
    fn ease(&self, from: f32, to: f32, ms: f32) -> Option<IDCompositionAnimation> {
        unsafe {
            let a = self.gfx.dcomp.CreateAnimation().ok()?;
            let t = ms / 1000.0;
            let d = to - from;
            a.AddCubic(0.0, from, 3.0 * d / t, -3.0 * d / (t * t), d / (t * t * t)).ok()?;
            a.End(t as f64, to).ok()?;
            Some(a)
        }
    }

    /// Animate card `i` from (old y, old height) to its current y / height: the clip grows or
    /// shrinks, the card (and its shadow) slides, and the background copy slides opposite
    /// so the frosted glass stays aligned with the real background.
    fn animate_card(&self, i: usize, old_y: i32, old_h: i32) {
        let card = &self.cards[i];
        let Some(v) = &card.view else { return };
        let Some(sc) = self.screens.get(v.screen) else { return };
        let (y0, y1) = ((old_y - sc.monitor.top) as f32, (card.y - sc.monitor.top) as f32);
        let (h0, h1) = (old_h as f32, card.h as f32);
        let m = SHADOW * self.s;
        unsafe {
            if h0 != h1 {
                if let Some(a) = self.ease(h0, h1, ANIM_MS) {
                    let _ = v.clip.SetBottom(&a);
                }
            }
            if y0 != y1 {
                if let Some(a) = self.ease(y0, y1, ANIM_MS) {
                    let _ = v.root.SetOffsetY(&a);
                }
                if let Some(a) = self.ease(y0 - m + 5.0 * self.s, y1 - m + 5.0 * self.s, ANIM_MS) {
                    let _ = v.shadow.SetOffsetY(&a);
                }
                if let Some((_, shift, shift_clip)) = &v.copy {
                    if let Some(a) = self.ease(-y0, -y1, ANIM_MS) {
                        let _ = shift.SetOffsetY(&a);
                    }
                    // Cover both the start and the end position while moving.
                    let reach = 60.0 * self.s;
                    let _ = shift_clip.SetTop2(y0.min(y1) - reach);
                    let _ = shift_clip.SetBottom2(y0.max(y1) + h0.max(h1) + reach);
                }
            }
        }
    }

    /// The fold animation ended: settle every card at its final geometry and redraw.
    pub fn finish_animation(&mut self) {
        unsafe {
            let _ = KillTimer(self.host, TIMER_DESK_ANIM);
        }
        for i in 0..self.cards.len() {
            if let Some(v) = &self.cards[i].view {
                unsafe {
                    let _ = v.root.SetTransform2(&Matrix3x2::identity());
                    let _ = v.shadow.SetTransform2(&Matrix3x2::identity());
                }
            }
            self.position(i);
            self.draw(i);
        }
        self.commit();
    }

    /// Show the hover highlight on item `n` of card `i` (gliding from the previous item), or
    /// hide it (`None`). No redraw of the card is involved.
    fn highlight(&mut self, i: usize, n: Option<usize>) {
        let s = self.s;
        let Some(card) = self.cards.get(i) else { return };
        let target = n.and_then(|n| {
            let (cw, ch) = (CELL_W * s, CELL_H * s);
            let cols = ((card.w as f32 - 2.0 * PAD * s) / cw).floor().max(1.0) as usize;
            let (row, col) = (n / cols, n % cols);
            let x = PAD * s + col as f32 * cw + 2.0 * s;
            let y = HEADER * s + 4.0 * s + row as f32 * ch - card.scroll + 2.0 * s;
            (y >= HEADER * s - 1.0).then_some((x, y))
        });
        let (cw, ch) = ((CELL_W * s - 4.0 * s).round() as u32, (CELL_H * s - 4.0 * s).round() as u32);
        let gfx = self.gfx.clone();
        let fade_in = self.ease(0.0, 1.0, GLIDE_MS);
        let fade_out = self.ease(1.0, 0.0, GLIDE_MS);
        let glide = target.and_then(|(x, y)| {
            let v = self.cards[i].view.as_ref()?;
            Some((self.ease(v.hl_pos.0, x, GLIDE_MS), self.ease(v.hl_pos.1, y, GLIDE_MS)))
        });
        let Some(v) = self.cards[i].view.as_mut() else { return };
        unsafe {
            let Ok(v3) = v.hl.cast::<IDCompositionVisual3>() else { return };
            match target {
                Some((x, y)) => {
                    if v.hl_surface.is_none() {
                        if let Ok(sf) = gfx.dcomp.CreateSurface(cw, ch, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_ALPHA_MODE_PREMULTIPLIED) {
                            let mut offset = POINT::default();
                            if let Ok(dc) = sf.BeginDraw::<ID2D1DeviceContext>(None, &mut offset) {
                                dc.SetDpi(96.0, 96.0);
                                dc.SetTransform(&Matrix3x2::translation(offset.x as f32, offset.y as f32));
                                dc.Clear(Some(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.0 }));
                                if let Ok(b) = dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 0.14 }, None) {
                                    let r = rect(0.0, 0.0, cw as f32, ch as f32);
                                    dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: r, radiusX: 8.0 * s, radiusY: 8.0 * s }, &b);
                                }
                                drop(dc);
                                let _ = sf.EndDraw();
                                let _ = v.hl.SetContent(&sf);
                                v.hl_surface = Some(sf);
                            }
                        }
                    }
                    match (v.hl_on, glide) {
                        (true, Some((Some(ax), Some(ay)))) => {
                            let _ = v.hl.SetOffsetX(&ax);
                            let _ = v.hl.SetOffsetY(&ay);
                        }
                        _ => {
                            let _ = v.hl.SetOffsetX2(x);
                            let _ = v.hl.SetOffsetY2(y);
                            if let Some(a) = &fade_in {
                                let _ = v3.SetOpacity(a);
                            }
                        }
                    }
                    v.hl_pos = (x, y);
                    v.hl_on = true;
                }
                None => {
                    if v.hl_on {
                        if let Some(a) = &fade_out {
                            let _ = v3.SetOpacity(a);
                        }
                        v.hl_on = false;
                    }
                }
            }
        }
    }

    fn update_hit(&self) {
        let rects: Vec<RECT> = self.cards.iter().map(|c| RECT { left: c.x, top: c.y, right: c.x + c.w, bottom: c.y + c.h }).collect();
        if let Ok(mut h) = HIT.lock() {
            *h = rects;
        }
    }

    // ---------------------------------------------------------------- drawing

    fn draw(&mut self, i: usize) {
        self.draw_ex(i, true);
    }

    fn draw_ex(&mut self, i: usize, with_shadow: bool) {
        let (w, h) = (self.cards[i].w.max(1) as u32, self.cards[i].h.max(1) as u32);
        let s = self.s;
        let Some(view) = self.cards[i].view.as_mut() else { return };
        unsafe {
            let m = (SHADOW * s).ceil() as u32;
            let (sw, sh) = (w + 2 * m, h + 2 * m);
            if with_shadow && view.shadow_size != (sw, sh) {
                if let Ok(sf) = self.gfx.dcomp.CreateSurface(sw, sh, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_ALPHA_MODE_PREMULTIPLIED) {
                    let mut offset = POINT::default();
                    if let Ok(dc) = sf.BeginDraw::<ID2D1DeviceContext>(None, &mut offset) {
                        dc.SetDpi(96.0, 96.0);
                        dc.SetTransform(&Matrix3x2::translation(offset.x as f32, offset.y as f32));
                        dc.Clear(Some(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.0 }));
                        draw_shadow(&dc, w as f32, h as f32, m as f32, RADIUS * s);
                        drop(dc);
                        let _ = sf.EndDraw();
                        let _ = view.shadow.SetContent(&sf);
                        view.shadow_surface = Some(sf);
                        view.shadow_size = (sw, sh);
                    }
                }
            }
            if view.surface.is_none() || view.size != (w, h) {
                let Ok(sf) = self.gfx.dcomp.CreateSurface(w, h, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_ALPHA_MODE_PREMULTIPLIED) else { return };
                let _ = view.fg.SetContent(&sf);
                view.surface = Some(sf);
                view.size = (w, h);
            }
            let Some(sf) = view.surface.clone() else { return };
            let mut offset = POINT::default();
            let Ok(dc) = sf.BeginDraw::<ID2D1DeviceContext>(None, &mut offset) else { return };
            dc.SetDpi(96.0, 96.0);
            dc.SetTransform(&Matrix3x2::translation(offset.x as f32, offset.y as f32));
            dc.Clear(Some(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.0 }));
            self.paint(&dc, i, w as f32, h as f32);
            drop(dc);
            let _ = sf.EndDraw();
        }
    }

    unsafe fn paint(&self, dc: &ID2D1DeviceContext, i: usize, w: f32, h: f32) {
        let s = self.s;
        let card = &self.cards[i];
        let widget = match card.kind {
            Kind::Widget(id) => self.widget(id),
            Kind::Box(_) => None,
        };
        // A vivid widget is a card in its own colour, no glass.
        if let Some(c) = widget.and_then(|wg| widgets::vivid_fill(wg, &self.feeds)) {
            widgets::paint_vivid(dc, w, h, RADIUS * s, s, c);
        } else {
            self.paint_glass(dc, i, w, h);
            if let Some(wg) = widget {
                widgets::paint_tint(dc, w, h, RADIUS * s, wg);
            }
        }
        let p = Painter { dc, gfx: &self.gfx, s };
        // Hover / drag feedback: widgets light up as a whole, boxes on their header.
        let dragging = self.drag.as_ref().is_some_and(|d| d.card == i && d.moved);
        let hovered = self.hover == Some((i, Part::Header)) || dragging;
        if hovered {
            let a = if dragging { 0.12 } else { 0.07 };
            match card.kind {
                Kind::Box(_) => p.round(rect(3.0 * s, 3.0 * s, w - 3.0 * s, HEADER * s - 1.0 * s), (RADIUS - 3.0) * s, a),
                _ => p.round(rect(0.0, 0.0, w, h), RADIUS * s, a),
            }
        }
        match card.kind {
            Kind::Box(b) => self.paint_box(&p, i, &self.box_title(b), w, h),
            Kind::Widget(_) => {
                if let Some(wg) = widget {
                    widgets::paint(&p, wg, &self.feeds, &self.cfg.hidden_drives, w, h);
                }
            }
        }
    }

    /// The card's frosted glass: the blurred wallpaper behind it, darkened over a bright
    /// one, with the shared tint and rim.
    unsafe fn paint_glass(&self, dc: &ID2D1DeviceContext, i: usize, w: f32, h: f32) {
        let s = self.s;
        let card = &self.cards[i];
        // Frosted glass: the blurred wallpaper behind the card, in an anti-aliased shape.
        if let Some(v) = &card.view {
            let m = Material::of(self.look);
            if let (Some(Some((bmp, scale))), Some(sc), true) = (self.backdrops.get(v.screen), self.screens.get(v.screen), m.backdrop) {
                let (lx, ly) = ((card.x - sc.monitor.left) as f32, (card.y - sc.monitor.top) as f32);
                let props = D2D1_BITMAP_BRUSH_PROPERTIES1 {
                    extendModeX: D2D1_EXTEND_MODE_CLAMP,
                    extendModeY: D2D1_EXTEND_MODE_CLAMP,
                    interpolationMode: D2D1_INTERPOLATION_MODE_LINEAR,
                };
                if let Ok(brush) = dc.CreateBitmapBrush(bmp, Some(&props), None) {
                    let k = 1.0 / scale;
                    brush.SetTransform(&Matrix3x2 { M11: k, M12: 0.0, M21: 0.0, M22: k, M31: -lx, M32: -ly });
                    brush.SetOpacity(m.backdrop_opacity);
                    dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: rect(0.0, 0.0, w, h), radiusX: RADIUS * s, radiusY: RADIUS * s }, &brush);
                }
            }
        }
        // A bright wallpaper behind: darken so the white labels stay readable.
        let dim = self.card_dim(i, w, h);
        if dim > 0.0 {
            if let Ok(b) = dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: dim }, None) {
                dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: rect(0.0, 0.0, w, h), radiusX: RADIUS * s, radiusY: RADIUS * s }, &b);
            }
        }
        glass(dc, w, h, RADIUS * s, s, self.look);
    }

    unsafe fn paint_box(&self, p: &Painter, i: usize, title: &str, w: f32, h: f32) {
        let s = self.s;
        let card = &self.cards[i];
        let header = HEADER * s;
        p.text(title, "Segoe UI Variable Text", 13.5, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_LEADING, rect(16.0 * s, 0.0, w - 70.0 * s, header), 0.97);
        p.text(&format!("{}", card.items.len()), "Segoe UI Variable Text", 12.0, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_TRAILING, rect(w - 90.0 * s, 0.0, w - 40.0 * s, header), 0.6);
        p.text(if card.collapsed { "\u{E70D}" } else { "\u{E70E}" }, "Segoe Fluent Icons", 11.0, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER, rect(w - 36.0 * s, 0.0, w - 10.0 * s, header), 0.8);
        if card.collapsed {
            return;
        }
        p.fill(rect(12.0 * s, header - 1.0, w - 12.0 * s, header), 0.14);
        let body = rect(0.0, header, w, h - 4.0 * s);
        p.dc.PushAxisAlignedClip(&body, D2D1_ANTIALIAS_MODE_ALIASED);
        let (cw, ch, icon) = (CELL_W * s, CELL_H * s, ICON * s);
        let cols = ((w - 2.0 * PAD * s) / cw).floor().max(1.0) as usize;
        let selected = self.selected.and_then(|(c, it)| (c == i).then_some(it));
        for (n, &idx) in card.items.iter().enumerate() {
            let (row, col) = (n / cols, n % cols);
            let x = PAD * s + col as f32 * cw;
            let y = header + 4.0 * s + row as f32 * ch - card.scroll;
            if y + ch < header || y > h {
                continue;
            }
            let cell = rect(x + 2.0 * s, y + 2.0 * s, x + cw - 2.0 * s, y + ch - 2.0 * s);
            if selected == Some(n) {
                p.round(cell, 8.0 * s, 0.2);
            }
            let item = &self.items[idx];
            if let Some(Some(bmp)) = self.icons.get(&item.key) {
                let r = rect(x + (cw - icon) / 2.0, y + 8.0 * s, x + (cw + icon) / 2.0, y + 8.0 * s + icon);
                p.dc.DrawBitmap(bmp, Some(&r), 1.0, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, None, None);
            }
            p.label(&item.name, rect(x + 4.0 * s, y + 12.0 * s + icon, x + cw - 4.0 * s, y + ch - 2.0 * s));
        }
        // Scroll indicator.
        let rows = card.items.len().div_ceil(cols) as f32;
        let content = rows * ch + 8.0 * s;
        let view_h = h - header - 4.0 * s;
        if content > view_h {
            let bar_h = (view_h * view_h / content).max(18.0 * s);
            let top = header + (view_h - bar_h) * (card.scroll / (content - view_h));
            p.round(rect(w - 6.0 * s, top + 2.0 * s, w - 3.0 * s, top + bar_h - 2.0 * s), 1.5 * s, 0.35);
        }
        p.dc.PopAxisAlignedClip();
    }

    // ---------------------------------------------------------------- input

    fn card_at(&self, pt: POINT) -> Option<usize> {
        self.cards.iter().rposition(|c| pt.x >= c.x && pt.x < c.x + c.w && pt.y >= c.y && pt.y < c.y + c.h)
    }

    /// The box item under `pt` (index into the card's items), or None (header / gap).
    fn item_at(&self, i: usize, pt: POINT) -> Option<usize> {
        let card = &self.cards[i];
        if !matches!(card.kind, Kind::Box(_)) || card.collapsed {
            return None;
        }
        let s = self.s;
        let (x, y) = ((pt.x - card.x) as f32, (pt.y - card.y) as f32);
        let header = HEADER * s;
        if y < header {
            return None;
        }
        let (cw, ch) = (CELL_W * s, CELL_H * s);
        let cols = ((card.w as f32 - 2.0 * PAD * s) / cw).floor().max(1.0) as usize;
        let col = ((x - PAD * s) / cw).floor();
        let row = ((y - header - 4.0 * s + card.scroll) / ch).floor();
        if col < 0.0 || col as usize >= cols || row < 0.0 {
            return None;
        }
        let n = row as usize * cols + col as usize;
        (n < card.items.len()).then_some(n)
    }

    fn in_header(&self, i: usize, pt: POINT) -> bool {
        let card = &self.cards[i];
        !matches!(card.kind, Kind::Box(_)) || ((pt.y - card.y) as f32) < HEADER * self.s
    }

    /// The file (or shell path) of item `item`.
    pub fn item_path(&self, item: usize) -> Option<PathBuf> {
        self.items.get(item).map(|it| it.path.clone())
    }

    /// A pulled-out item's drag ended; `on_card`: let go over one of our cards (else a drop
    /// target took it, or it was cancelled). On another box: filed there.
    pub fn item_dragged(&mut self, item: usize, on_card: Option<POINT>) {
        CAPTURE.store(false, Ordering::Relaxed);
        let Some(pt) = on_card else { return };
        let Some(key) = self.items.get(item).map(|it| it.key.clone()) else { return };
        let Some(i) = self.card_at(pt) else { return };
        let Kind::Box(to) = self.cards[i].kind else { return };
        if self.cards[i].items.contains(&item) {
            return;
        }
        self.move_item(&key, to);
    }

    /// A drag from elsewhere is over the desktop at `pt` (mode 0), off it (2) or was let go
    /// (1): over a box, the catcher window goes under the pointer to take the drop.
    pub fn drop_hover(&mut self, pt: POINT, mode: usize) {
        if mode == 1 {
            drag::released();
            return;
        }
        let over_box = mode == 0 && self.card_at(pt).is_some_and(|i| matches!(self.cards[i].kind, Kind::Box(_)));
        drag::show_catcher(over_box.then_some((self.host, pt, (48.0 * self.s) as i32)));
    }

    /// Files were dropped on the box at `pt`: they go to the Desktop (moved or copied, like
    /// Explorer) and into that box. Files already on the Desktop are only filed.
    pub fn files_dropped(&mut self, pt: POINT, files: Vec<String>, moving: bool) {
        let Some(i) = self.card_at(pt) else { return };
        let Kind::Box(to) = self.cards[i].kind else { return };
        let dirs = desktop_dirs();
        let Some(desk) = dirs.first().cloned() else { return };
        let lower = |p: &Path| p.to_string_lossy().to_lowercase();
        let mut keys = Vec::new();
        let mut ops: Vec<(PathBuf, PathBuf)> = Vec::new();
        for f in files {
            let src = PathBuf::from(&f);
            let on_desk = src.parent().is_some_and(|d| dirs.iter().any(|x| lower(x) == lower(d)));
            let dest = if on_desk {
                src.clone()
            } else {
                let Some(name) = src.file_name() else { continue };
                let mut dest = desk.join(name);
                // Taken (or being copied in this drop): "name (2).ext", like Explorer.
                let stem = Path::new(name).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                let ext = Path::new(name).extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
                let mut k = 2;
                while dest.exists() || ops.iter().any(|(_, d)| lower(d) == lower(&dest)) {
                    dest = desk.join(format!("{stem} ({k}){ext}"));
                    k += 1;
                }
                ops.push((src, dest.clone()));
                dest
            };
            keys.push(format!("desk:{}", dest.display()));
        }
        // File them (before the files arrive, so they appear in this box straight away).
        for key in &keys {
            for b in &mut self.cfg.custom_boxes {
                b.items.retain(|k| k != key);
            }
            if let BoxId::Custom(n) = to {
                if let Some(b) = self.cfg.custom_boxes.iter_mut().find(|b| b.id == n) {
                    b.items.push(key.clone());
                }
            }
        }
        self.dirty = true;
        self.build_cards();
        self.refresh_all();
        if ops.is_empty() {
            return;
        }
        // Copy / move with Explorer's own progress, undo and conflict handling, off this thread.
        let host = self.host.0 as isize;
        std::thread::spawn(move || {
            for (src, dest) in ops {
                let from = crate::util::wide(src.to_string_lossy().as_ref());
                let to = crate::util::wide(dest.to_string_lossy().as_ref());
                // Double-NUL terminated lists.
                let (mut from, mut to) = (from, to);
                from.push(0);
                to.push(0);
                let mut op = SHFILEOPSTRUCTW {
                    hwnd: HWND(host as *mut _),
                    wFunc: if moving { FO_MOVE } else { FO_COPY },
                    pFrom: PCWSTR(from.as_ptr()),
                    pTo: PCWSTR(to.as_ptr()),
                    fFlags: (FOF_ALLOWUNDO.0 | FOF_NOCONFIRMMKDIR.0) as u16,
                    ..Default::default()
                };
                unsafe {
                    let _ = SHFileOperationW(&mut op);
                }
            }
        });
    }

    /// The music widget button at `pt` (widget id, button), while something plays.
    fn music_hot(&self, pt: POINT) -> Option<(u32, usize)> {
        let i = self.card_at(pt)?;
        let Kind::Widget(id) = self.cards[i].kind else { return None };
        let wg = self.widget(id)?;
        if wg.kind != "music" || self.feeds.media.as_ref().is_none_or(|m| m.title.is_empty()) {
            return None;
        }
        let c = &self.cards[i];
        match widgets::click(wg, (pt.x - c.x) as f32, (pt.y - c.y) as f32, c.w as f32, c.h as f32, self.s) {
            widgets::Click::Media(k) => Some((id, k)),
            _ => None,
        }
    }

    /// Show a music button as hovered / pressed (None: none), redrawing the cards involved.
    fn set_music_hot(&mut self, hot: Option<(u32, usize, bool)>) {
        if hot == self.feeds.hot {
            return;
        }
        let old = self.feeds.hot;
        self.feeds.hot = hot;
        let ids: HashSet<u32> = [old.map(|h| h.0), hot.map(|h| h.0)].into_iter().flatten().collect();
        for id in ids {
            if let Some(i) = self.cards.iter().position(|c| matches!(c.kind, Kind::Widget(w) if w == id)) {
                self.draw(i);
            }
        }
        self.commit();
    }

    pub fn mouse(&mut self, msg: u32, pt: POINT) {
        match msg {
            WM_MOUSEMOVE => {
                // Music buttons: hovered, or pressed while the press stays on them.
                let hot = match &self.drag {
                    Some(d) if d.moved => None,
                    d => {
                        let pressed = d.is_some();
                        self.music_hot(pt).map(|(id, k)| (id, k, pressed))
                    }
                };
                self.set_music_hot(hot);
                // An item pulled away from where it was pressed: a shell drag (run by the host,
                // outside this borrow).
                if let Some((i, Some(n))) = self.press {
                    let (dx, dy) = (pt.x - self.press_at.x, pt.y - self.press_at.y);
                    if dx.abs() + dy.abs() >= (6.0 * self.s) as i32 {
                        self.press = None;
                        if let Some(&item) = self.cards[i].items.get(n) {
                            unsafe {
                                let _ = PostMessageW(self.host, WM_DESK_DRAG, WPARAM(item), LPARAM(0));
                            }
                        }
                        return;
                    }
                }
                if let Some(d) = &mut self.drag {
                    let (dx, dy) = (pt.x - d.from.x, pt.y - d.from.y);
                    if !d.moved && dx.abs() + dy.abs() < (4.0 * self.s) as i32 {
                        return;
                    }
                    let first_move = !d.moved;
                    d.moved = true;
                    let (i, (ox, oy)) = (d.card, d.origin);
                    let (x, y) = self.snap(i, ox + dx, oy + dy);
                    let moved = (x, y) != (self.cards[i].x, self.cards[i].y);
                    self.cards[i].x = x;
                    self.cards[i].y = y;
                    // Painted glass shows the wallpaper behind the card: repaint as it moves.
                    let painted = self.cards[i].view.as_ref().is_some_and(|v| self.backdrops.get(v.screen).is_some_and(|b| b.is_some()));
                    if first_move || (moved && painted) {
                        self.draw_content(i);
                    }
                    self.ensure_view(i);
                    if self.cards[i].view.as_ref().is_some_and(|v| v.surface.is_none()) {
                        self.draw(i);
                    }
                    self.update_hit();
                    self.commit();
                    return;
                }
                let hover = self.card_at(pt).map(|c| {
                    let part = match self.item_at(c, pt) {
                        Some(n) => Part::Item(n),
                        None if self.in_header(c, pt) => Part::Header,
                        None => Part::Body,
                    };
                    (c, part)
                });
                if hover != self.hover {
                    let old = self.hover;
                    self.hover = hover;
                    // Item highlight: a gliding layer, kept while crossing the gaps.
                    match hover {
                        Some((c, Part::Item(n))) => {
                            if let Some((o, _)) = old.filter(|(o, _)| *o != c) {
                                self.highlight(o, None);
                            }
                            self.highlight(c, Some(n));
                        }
                        Some((c, Part::Body)) => {
                            if let Some((o, _)) = old.filter(|(o, _)| *o != c) {
                                self.highlight(o, None);
                            }
                        }
                        _ => {
                            if let Some((o, _)) = old {
                                self.highlight(o, None);
                            }
                        }
                    }
                    // Header highlight needs a redraw, only when entering / leaving a header.
                    let header = |h: Option<(usize, Part)>| h.and_then(|(c, p)| (p == Part::Header).then_some(c));
                    if header(old) != header(hover) {
                        for c in [header(old), header(hover)].into_iter().flatten().collect::<HashSet<_>>() {
                            if c < self.cards.len() {
                                self.draw(c);
                            }
                        }
                    }
                    self.commit();
                }
                HOVERING.store(self.hover.is_some(), Ordering::Relaxed);
            }
            WM_LBUTTONDOWN => {
                let Some(i) = self.card_at(pt) else { return };
                let hot = self.music_hot(pt).map(|(id, k)| (id, k, true));
                self.set_music_hot(hot);
                let item = self.item_at(i, pt);
                self.press = Some((i, item));
                self.press_at = pt;
                CAPTURE.store(true, Ordering::Relaxed);
                if item.is_none() && self.in_header(i, pt) {
                    self.drag = Some(Drag { card: i, from: pt, origin: (self.cards[i].x, self.cards[i].y), moved: false });
                } else if let Some(n) = item {
                    let old = self.selected.map(|s| s.0);
                    self.selected = Some((i, n));
                    if let Some(o) = old.filter(|o| *o != i) {
                        self.draw(o);
                    }
                    self.draw(i);
                    self.commit();
                }
            }
            WM_LBUTTONUP => {
                CAPTURE.store(false, Ordering::Relaxed);
                let hot = self.music_hot(pt).map(|(id, k)| (id, k, false));
                self.set_music_hot(hot);
                if let Some(d) = self.drag.take() {
                    let i = d.card;
                    if d.moved {
                        // Dropped onto another card: slide to the nearest free spot (or back).
                        let (x, y) = (self.cards[i].x, self.cards[i].y);
                        if self.overlaps(i, x, y) {
                            let (tx, ty) = self.free_spot_near(i, x, y).unwrap_or(d.origin);
                            self.cards[i].x = tx;
                            self.cards[i].y = ty;
                            self.slide_card(i, x, y);
                        }
                        let id = self.cards[i].kind.id();
                        self.cfg.positions.insert(id, [self.cards[i].x, self.cards[i].y]);
                        self.dirty = true;
                    } else if matches!(self.cards[i].kind, Kind::Box(_)) {
                        self.toggle_fold(i);
                    } else if let Kind::Widget(id) = self.cards[i].kind {
                        self.widget_click(i, id, pt);
                    }
                    self.press = None;
                    return;
                }
                if let Some((i, Some(n))) = self.press.take() {
                    if self.item_at(i, pt) == Some(n) {
                        let double = unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetDoubleClickTime() } as u128;
                        let is_double = self.last_click.is_some_and(|(c, m, t)| c == i && m == n && t.elapsed().as_millis() <= double);
                        if is_double {
                            self.last_click = None;
                            self.open(i, n);
                        } else {
                            self.last_click = Some((i, n, Instant::now()));
                        }
                    }
                }
            }
            WM_RBUTTONUP => {
                CAPTURE.store(false, Ordering::Relaxed);
                let Some(i) = self.card_at(pt) else { return };
                if let Some(n) = self.item_at(i, pt) {
                    self.item_menu(i, n, pt);
                } else {
                    self.card_menu(i, pt);
                }
            }
            _ => {}
        }
    }

    pub fn wheel(&mut self, delta: i16, pt: POINT) {
        let Some(i) = self.card_at(pt) else { return };
        let s = self.s;
        let card = &self.cards[i];
        if !matches!(card.kind, Kind::Box(_)) || card.collapsed {
            return;
        }
        let cols = ((card.w as f32 - 2.0 * PAD * s) / (CELL_W * s)).floor().max(1.0) as usize;
        let content = card.items.len().div_ceil(cols) as f32 * CELL_H * s + 8.0 * s;
        let view_h = card.h as f32 - HEADER * s - 4.0 * s;
        let max = (content - view_h).max(0.0);
        let scroll = (card.scroll - delta as f32 / 120.0 * CELL_H * s * 0.6).clamp(0.0, max);
        if scroll != card.scroll {
            self.cards[i].scroll = scroll;
            self.hover = None;
            self.highlight(i, None);
            self.draw(i);
            self.commit();
        }
    }

    /// Whether card `i` placed at (x, y) would overlap another card.
    fn overlaps(&self, i: usize, x: i32, y: i32) -> bool {
        let me = (x, y, self.cards[i].w, self.cards[i].h);
        self.cards.iter().enumerate().any(|(k, c)| k != i && c.x != i32::MIN && rects_overlap(me, (c.x, c.y, c.w, c.h)))
    }

    /// The free spot for card `i` closest to (x, y): beside / above / below the other cards
    /// (one gap apart) or at the monitor's margins, on the monitor it was dropped on.
    fn free_spot_near(&self, i: usize, x: i32, y: i32) -> Option<(i32, i32)> {
        let s = self.s;
        let (w, h) = (self.cards[i].w, self.cards[i].h);
        let (margin, gap) = ((MARGIN * s) as i32, (GAP * s) as i32);
        let center = (x + w / 2, y + h / 2);
        let m = self
            .screens
            .iter()
            .map(|s| s.monitor)
            .find(|m| center.0 >= m.left && center.0 < m.right && center.1 >= m.top && center.1 < m.bottom)
            .or_else(|| self.screens.first().map(|s| s.monitor))?;
        let mut xs = vec![x, m.left + margin, m.right - margin - w];
        let mut ys = vec![y, self.top_of(&m) + self.top_margin(), m.bottom - margin - h];
        for (k, c) in self.cards.iter().enumerate() {
            if k == i || c.x == i32::MIN {
                continue;
            }
            xs.extend([c.x, c.x + c.w - w, c.x + c.w + gap, c.x - gap - w]);
            ys.extend([c.y, c.y + c.h - h, c.y + c.h + gap, c.y - gap - h]);
        }
        let inside = |cx: i32, cy: i32| cx >= m.left + margin && cy >= m.top + margin && cx + w <= m.right - margin && cy + h <= m.bottom - margin;
        let mut best: Option<(i64, (i32, i32))> = None;
        for &cx in &xs {
            for &cy in &ys {
                if !inside(cx, cy) || self.overlaps(i, cx, cy) {
                    continue;
                }
                let d = ((cx - x) as i64).pow(2) + ((cy - y) as i64).pow(2);
                if best.map_or(true, |(bd, _)| d < bd) {
                    best = Some((d, (cx, cy)));
                }
            }
        }
        best.map(|(_, p)| p)
    }

    /// Animate card `i` from window position (fx, fy) to where it is now.
    fn slide_card(&self, i: usize, fx: i32, fy: i32) {
        let card = &self.cards[i];
        let Some(v) = &card.view else { return };
        let Some(sc) = self.screens.get(v.screen) else { return };
        let (x0, y0) = ((fx - sc.monitor.left) as f32, (fy - sc.monitor.top) as f32);
        let (x1, y1) = ((card.x - sc.monitor.left) as f32, (card.y - sc.monitor.top) as f32);
        let m = SHADOW * self.s;
        let ms = 240.0;
        unsafe {
            if let (Some(ax), Some(ay)) = (self.ease(x0, x1, ms), self.ease(y0, y1, ms)) {
                let _ = v.root.SetOffsetX(&ax);
                let _ = v.root.SetOffsetY(&ay);
            }
            if let (Some(ax), Some(ay)) = (self.ease(x0 - m, x1 - m, ms), self.ease(y0 - m + 5.0 * self.s, y1 - m + 5.0 * self.s, ms)) {
                let _ = v.shadow.SetOffsetX(&ax);
                let _ = v.shadow.SetOffsetY(&ay);
            }
            if let Some((_, shift, _)) = &v.copy {
                if let (Some(ax), Some(ay)) = (self.ease(-x0, -x1, ms), self.ease(-y0, -y1, ms)) {
                    let _ = shift.SetOffsetX(&ax);
                    let _ = shift.SetOffsetY(&ay);
                }
            }
        }
        self.update_hit();
        self.commit();
        // Settle exactly (and re-clip the background copy) once the slide ends.
        unsafe {
            SetTimer(self.host, TIMER_DESK_ANIM, ms as u32 + 30, None);
        }
    }

    /// Snap a dragged card to the monitor margins and to other cards' edges / gaps.
    fn snap(&self, i: usize, x: i32, y: i32) -> (i32, i32) {
        let s = self.s;
        let (w, h) = (self.cards[i].w, self.cards[i].h);
        let (margin, gap, reach) = ((MARGIN * s) as i32, (GAP * s) as i32, (SNAP * s) as i32);
        let center = (x + w / 2, y + h / 2);
        let mut xs = Vec::new();
        let mut ys = Vec::new();
        if let Some(m) = self.screens.iter().map(|s| s.monitor).find(|m| center.0 >= m.left && center.0 < m.right && center.1 >= m.top && center.1 < m.bottom) {
            xs.extend([m.left + margin, m.right - margin - w]);
            ys.extend([self.top_of(&m) + self.top_margin(), m.bottom - margin - h]);
        }
        for (k, c) in self.cards.iter().enumerate() {
            if k == i {
                continue;
            }
            xs.extend([c.x, c.x + c.w - w, c.x + c.w + gap, c.x - gap - w]);
            ys.extend([c.y, c.y + c.h - h, c.y + c.h + gap, c.y - gap - h]);
        }
        let pick = |v: i32, cands: &[i32]| cands.iter().copied().filter(|c| (c - v).abs() <= reach).min_by_key(|c| (c - v).abs()).unwrap_or(v);
        (pick(x, &xs), pick(y, &ys))
    }

    fn toggle_fold(&mut self, i: usize) {
        let card = &mut self.cards[i];
        card.collapsed = !card.collapsed;
        let id = card.kind.id();
        self.cfg.collapsed.retain(|c| *c != id);
        if card.collapsed {
            self.cfg.collapsed.push(id);
        }
        self.dirty = true;
        self.highlight(i, None);
        self.resize_card(i);
    }

    /// Animate card `i` to its current natural size; cards stacked below it in the same
    /// column move along so nothing overlaps.
    fn resize_card(&mut self, i: usize) {
        let (w, h) = size_of(&self.cards[i], self.s, &self.cfg);
        let card = &mut self.cards[i];
        let (old_h, (x, y)) = (card.h, (card.x, card.y));
        card.w = w;
        card.h = h;
        // Unfolding: draw the full content now and let the clip reveal it. Folding: keep the
        // current content while the clip closes; the final redraw happens when it ends.
        if h > old_h {
            self.draw_content(i);
        }
        self.animate_card(i, y, old_h);
        // Cards stacked below in the same column move with it, so nothing overlaps.
        let delta = h - old_h;
        for k in 0..self.cards.len() {
            let c = &self.cards[k];
            if k != i && c.x == x && c.y >= y + old_h - 2 {
                let old_y = c.y;
                self.cards[k].y += delta;
                let id = self.cards[k].kind.id();
                self.cfg.positions.insert(id, [self.cards[k].x, self.cards[k].y]);
                self.animate_card(k, old_y, self.cards[k].h);
            }
        }
        self.update_hit();
        self.commit();
        unsafe {
            SetTimer(self.host, TIMER_DESK_ANIM, ANIM_MS as u32 + 30, None);
        }
    }

    /// Redraw card `i`'s content at its size without touching the shadow (mid-animation).
    fn draw_content(&mut self, i: usize) {
        self.draw_ex(i, false);
    }

    fn open(&self, i: usize, n: usize) {
        let path = HSTRING::from(self.items[self.cards[i].items[n]].path.as_os_str());
        unsafe {
            if !crate::launch::unelevated(&path.to_string(), "", "") {
                let dir = HSTRING::from(crate::launch::work_dir(&path.to_string()));
                let _ = ShellExecuteW(self.host, w!("open"), &path, PCWSTR::null(), &dir, SW_SHOWNORMAL);
            }
        }
    }

    fn card_menu(&mut self, i: usize, pt: POINT) {
        const FOLD: usize = 1;
        const CLOSE_BOXES: usize = 2;
        const CLOSE_WIDGET: usize = 3;
        const NEW_BOX: usize = 4;
        const RENAME: usize = 5;
        const DELETE: usize = 6;
        const RESTORE: usize = 7;
        const EDIT: usize = 8;
        const SIZE_BASE: usize = 10;
        const STYLE_BASE: usize = 20;
        const COLOR_BASE: usize = 30;
        const DRIVE_BASE: usize = 100;
        let kind = self.cards[i].kind;
        let widget_now = match kind {
            Kind::Widget(id) => self.widget(id).cloned(),
            Kind::Box(_) => None,
        };
        let cmd = unsafe {
            let Ok(menu) = CreatePopupMenu() else { return };
            if let Kind::Box(b) = kind {
                let _ = AppendMenuW(menu, MF_STRING, FOLD, &crate::i18n::h(if self.cards[i].collapsed { "展开" } else { "折叠" }));
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
                let _ = AppendMenuW(menu, MF_STRING, NEW_BOX, &crate::i18n::h("新建收纳盒…"));
                if matches!(b, BoxId::Custom(_)) {
                    let _ = AppendMenuW(menu, MF_STRING, RENAME, &crate::i18n::h("重命名…"));
                }
                // "其他" stays: it takes what removed boxes held.
                if b != BoxId::Cat(Cat::Other) {
                    let _ = AppendMenuW(menu, MF_STRING, DELETE, &crate::i18n::h("删除此收纳盒"));
                }
                if !self.cfg.removed_boxes.is_empty() {
                    let _ = AppendMenuW(menu, MF_STRING, RESTORE, &crate::i18n::h("恢复默认收纳盒"));
                }
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
                let _ = AppendMenuW(menu, MF_STRING, CLOSE_BOXES, &crate::i18n::h("关闭桌面收纳"));
            } else {
                if let Some(wg) = widget_now.as_ref() {
                    let sizes = CreatePopupMenu().unwrap_or_default();
                    for (k, (id, label)) in SIZES.iter().enumerate() {
                        let _ = AppendMenuW(sizes, if wg.size == *id { MF_STRING | MF_CHECKED } else { MF_STRING }, SIZE_BASE + k, &crate::i18n::h(label));
                    }
                    let _ = AppendMenuW(menu, MF_POPUP, sizes.0 as usize, &crate::i18n::h("大小"));
                    let styles = CreatePopupMenu().unwrap_or_default();
                    for (k, (id, label)) in STYLES.iter().enumerate() {
                        let _ = AppendMenuW(styles, if wg.style == *id { MF_STRING | MF_CHECKED } else { MF_STRING }, STYLE_BASE + k, &crate::i18n::h(label));
                    }
                    let _ = AppendMenuW(menu, MF_POPUP, styles.0 as usize, &crate::i18n::h("样式"));
                    if wg.style != "glass" {
                        let colors = CreatePopupMenu().unwrap_or_default();
                        for (k, (_, label)) in COLORS.iter().enumerate() {
                            let _ = AppendMenuW(colors, if wg.color as usize == k { MF_STRING | MF_CHECKED } else { MF_STRING }, COLOR_BASE + k, &crate::i18n::h(label));
                        }
                        let _ = AppendMenuW(menu, MF_POPUP, colors.0 as usize, &crate::i18n::h("颜色"));
                    }
                    let _ = AppendMenuW(menu, MF_STRING, EDIT, &crate::i18n::h("编辑小组件…"));
                    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
                }
                if widget_now.as_ref().is_some_and(|w| w.kind == "system") {
                    // Which disks to list.
                    for (k, (letter, label)) in fixed_drives().iter().enumerate() {
                        let text = if label.is_empty() { crate::i18n::fill(crate::i18n::tr("显示 {}"), &[&letter]) } else { crate::i18n::fill(crate::i18n::tr("显示 {} ({})"), &[label, &letter]) };
                        let text = HSTRING::from(text);
                        let shown = !self.cfg.hidden_drives.iter().any(|d| d.eq_ignore_ascii_case(letter));
                        let flags = if shown { MF_STRING | MF_CHECKED } else { MF_STRING };
                        let _ = AppendMenuW(menu, flags, DRIVE_BASE + k, &text);
                    }
                    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
                }
                let _ = AppendMenuW(menu, MF_STRING, CLOSE_WIDGET, &crate::i18n::h("关闭此组件"));
            }
            let _ = SetForegroundWindow(self.host);
            let cmd = crate::menu::track_popup_menu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, pt.x, pt.y, 0, self.host, None);
            let _ = DestroyMenu(menu);
            let _ = PostMessageW(self.host, WM_NULL, WPARAM(0), LPARAM(0));
            cmd.0 as usize
        };
        match cmd {
            FOLD => self.toggle_fold(i),
            NEW_BOX => {
                if self.new_box().is_some() {
                    self.build_cards();
                    self.refresh_all();
                }
            }
            RENAME => {
                if let Kind::Box(BoxId::Custom(n)) = kind {
                    let old = self.box_title(BoxId::Custom(n));
                    if let Some(name) = crate::menu::prompt(crate::i18n::tr("重命名收纳盒"), &old) {
                        if let Some(b) = self.cfg.custom_boxes.iter_mut().find(|b| b.id == n) {
                            b.name = name;
                        }
                        self.dirty = true;
                        self.draw(i);
                        self.commit();
                    }
                }
            }
            DELETE => {
                match kind {
                    // Its items go back to their own boxes.
                    Kind::Box(BoxId::Custom(n)) => self.cfg.custom_boxes.retain(|b| b.id != n),
                    // Its items go to "其他".
                    Kind::Box(BoxId::Cat(c)) => self.cfg.removed_boxes.push(c.name().to_string()),
                    _ => {}
                }
                self.cfg.positions.remove(&kind.id());
                self.dirty = true;
                self.build_cards();
                self.refresh_all();
            }
            RESTORE => {
                self.cfg.removed_boxes.clear();
                self.dirty = true;
                self.build_cards();
                self.refresh_all();
            }
            CLOSE_BOXES => {
                let mut cfg = self.cfg.clone();
                cfg.boxes = false;
                self.set_config(cfg);
                self.dirty = true;
            }
            CLOSE_WIDGET => {
                if let Kind::Widget(id) = kind {
                    let mut cfg = self.cfg.clone();
                    cfg.items.retain(|w| w.id != id);
                    cfg.positions.remove(&kind.id());
                    self.set_config(cfg);
                    self.dirty = true;
                }
            }
            EDIT => {
                if let Kind::Widget(id) = kind {
                    unsafe {
                        let _ = PostMessageW(self.host, WM_DESK_EDIT, WPARAM(id as usize), LPARAM(0));
                    }
                }
            }
            c if (SIZE_BASE..SIZE_BASE + SIZES.len()).contains(&c) => {
                if let Kind::Widget(id) = kind {
                    if let Some(wg) = self.cfg.items.iter_mut().find(|w| w.id == id) {
                        wg.size = SIZES[c - SIZE_BASE].0.to_string();
                    }
                    self.dirty = true;
                    self.resize_widget(i);
                }
            }
            c if (STYLE_BASE..STYLE_BASE + STYLES.len()).contains(&c) => {
                if let Kind::Widget(id) = kind {
                    if let Some(wg) = self.cfg.items.iter_mut().find(|w| w.id == id) {
                        wg.style = STYLES[c - STYLE_BASE].0.to_string();
                    }
                    self.dirty = true;
                    self.draw(i);
                    self.commit();
                }
            }
            c if (COLOR_BASE..COLOR_BASE + COLORS.len()).contains(&c) => {
                if let Kind::Widget(id) = kind {
                    if let Some(wg) = self.cfg.items.iter_mut().find(|w| w.id == id) {
                        wg.color = (c - COLOR_BASE) as u8;
                    }
                    self.dirty = true;
                    self.draw(i);
                    self.commit();
                }
            }
            c if c >= DRIVE_BASE => {
                if let Some((letter, _)) = fixed_drives().get(c - DRIVE_BASE) {
                    let hidden = &mut self.cfg.hidden_drives;
                    if let Some(pos) = hidden.iter().position(|d| d.eq_ignore_ascii_case(letter)) {
                        hidden.remove(pos);
                    } else {
                        hidden.push(letter.clone());
                    }
                    self.dirty = true;
                    self.draw(i);
                    self.commit();
                }
            }
            _ => {}
        }
    }

    // ---------------------------------------------------------------- widgets

    fn widget(&self, id: u32) -> Option<&crate::config::Widget> {
        self.cfg.items.iter().find(|w| w.id == id)
    }

    /// A widget changed size: its card glides to it (and the width follows at once).
    fn resize_widget(&mut self, i: usize) {
        let before = self.geometry(i);
        let (w, h) = size_of(&self.cards[i], self.s, &self.cfg);
        self.cards[i].w = w;
        self.cards[i].h = h;
        self.fit_on_screen(i, before);
        self.settle(&[(i, before)]);
    }

    /// Card `i`'s place and size: (x, y, w, h).
    fn geometry(&self, i: usize) -> (i32, i32, i32, i32) {
        let c = &self.cards[i];
        (c.x, c.y, c.w, c.h)
    }

    /// Card `i` changed size from `before`: keep it to the edge of the screen it sat near
    /// (right half: its right edge stays, lower half: its bottom), inside the screen, and off
    /// other cards (sliding to the nearest free spot).
    fn fit_on_screen(&mut self, i: usize, before: (i32, i32, i32, i32)) {
        let (bx, by, bw, bh) = before;
        let (w, h) = (self.cards[i].w, self.cards[i].h);
        let center = (bx + bw / 2, by + bh / 2);
        let Some(m) = self
            .screens
            .iter()
            .map(|s| s.monitor)
            .find(|m| center.0 >= m.left && center.0 < m.right && center.1 >= m.top && center.1 < m.bottom)
            .or_else(|| self.screens.first().map(|s| s.monitor))
        else {
            return;
        };
        let margin = (MARGIN * self.s) as i32;
        let right_half = center.0 > (m.left + m.right) / 2;
        let lower_half = center.1 > (m.top + m.bottom) / 2;
        let mut x = if right_half { bx + bw - w } else { bx };
        let mut y = if lower_half { by + bh - h } else { by };
        let (top, bottom) = (self.top_of(&m) + self.top_margin(), m.bottom - margin);
        x = x.clamp(m.left + margin, (m.right - margin - w).max(m.left + margin));
        y = y.clamp(top, (bottom - h).max(top));
        if self.overlaps(i, x, y) {
            if let Some((fx, fy)) = self.free_spot_near(i, x, y) {
                x = fx;
                y = fy;
            }
        }
        self.cards[i].x = x;
        self.cards[i].y = y;
        let id = self.cards[i].kind.id();
        self.cfg.positions.insert(id, [x, y]);
        self.dirty = true;
    }

    /// Cards changed place and size (from the given geometry): draw them at the new size and
    /// let each grow or shrink from the old one while it glides over (≈260 ms).
    fn settle(&mut self, moved: &[(usize, (i32, i32, i32, i32))]) {
        const MS: f32 = 260.0;
        for &(i, (bx, by, bw, bh)) in moved {
            self.ensure_view(i);
            self.position(i);
            self.draw(i);
            let card = &self.cards[i];
            let (w, h) = (card.w.max(1) as f32, card.h.max(1) as f32);
            let Some(v) = &card.view else { continue };
            unsafe {
                // Grow from the old size about the card's top-left (the slide moves it).
                if let Ok(scale) = self.gfx.dcomp.CreateScaleTransform() {
                    if let (Some(sx), Some(sy)) = (self.ease(bw as f32 / w, 1.0, MS), self.ease(bh as f32 / h, 1.0, MS)) {
                        let _ = scale.SetScaleX(&sx);
                        let _ = scale.SetScaleY(&sy);
                        let _ = v.root.SetTransform(&scale);
                    }
                }
                let m = SHADOW * self.s;
                if let Ok(scale) = self.gfx.dcomp.CreateScaleTransform() {
                    if let (Some(sx), Some(sy)) = (self.ease(bw as f32 / w, 1.0, MS), self.ease(bh as f32 / h, 1.0, MS)) {
                        let _ = scale.SetCenterX2(m);
                        let _ = scale.SetCenterY2(m);
                        let _ = scale.SetScaleX(&sx);
                        let _ = scale.SetScaleY(&sy);
                        let _ = v.shadow.SetTransform(&scale);
                    }
                }
            }
            if (bx, by) != (self.cards[i].x, self.cards[i].y) {
                self.slide_card(i, bx, by);
            }
        }
        self.update_hit();
        self.commit();
        unsafe {
            SetTimer(self.host, TIMER_DESK_ANIM, MS as u32 + 40, None);
        }
    }

    fn widget_click(&mut self, i: usize, id: u32, pt: POINT) {
        let Some(wg) = self.widget(id) else { return };
        let card = &self.cards[i];
        let (x, y) = ((pt.x - card.x) as f32, (pt.y - card.y) as f32);
        match widgets::click(wg, x, y, card.w as f32, card.h as f32, self.s) {
            widgets::Click::Nothing => {}
            widgets::Click::Open(target) => crate::bar::launch_target(target),
            widgets::Click::Player => {
                if let Some(m) = &self.feeds.media {
                    crate::bar::activate_app(&m.app);
                }
            }
            widgets::Click::Edit => unsafe {
                let _ = PostMessageW(self.host, WM_DESK_EDIT, WPARAM(id as usize), LPARAM(0));
            },
            widgets::Click::Media(k) => {
                unsafe {
                    let _ = PostMessageW(self.host, WM_DESK_MEDIA_CMD, WPARAM(k), LPARAM(0));
                }
                // Show the new state at once; the player confirms it a moment later.
                if k == 1 {
                    if let Some(m) = &mut self.feeds.media {
                        m.playing = !m.playing;
                    }
                    self.draw(i);
                    self.commit();
                }
            }
            widgets::Click::Task(k) => {
                let today = widgets::today();
                if let Some(t) = self.cfg.items.iter_mut().find(|w| w.id == id).and_then(|w| w.tasks.get_mut(k)) {
                    t.done_on = if t.done_on == today { String::new() } else { today };
                }
                self.dirty = true;
                self.draw(i);
                self.commit();
            }
        }
    }

    /// Redraw the widgets of one kind.
    fn redraw_kind(&mut self, kind: &str) {
        let mut any = false;
        for i in 0..self.cards.len() {
            if let Kind::Widget(id) = self.cards[i].kind {
                if self.widget(id).is_some_and(|w| w.kind == kind) {
                    self.draw(i);
                    any = true;
                }
            }
        }
        if any {
            self.commit();
        }
    }

    /// Some widget shows this kind.
    pub fn shows(&self, kind: &str) -> bool {
        self.cfg.items.iter().any(|w| w.kind == kind)
    }

    /// The music playing changed.
    pub fn set_media(&mut self, info: Option<crate::media::MediaInfo>) {
        if !self.shows("music") {
            self.feeds.media = info;
            return;
        }
        let hash = info.as_ref().map_or(0, |m| m.art_hash);
        if self.feeds.art.as_ref().map(|(h, _)| *h) != Some(hash) {
            let px = crate::media::ART_PX;
            self.feeds.art = info.as_ref().and_then(|m| m.art.as_ref()).and_then(|a| self.gfx.bitmap_from_pixels(a, px, px)).map(|b| (hash, b));
        }
        let changed = match (&self.feeds.media, &info) {
            (Some(a), Some(b)) => a.title != b.title || a.artist != b.artist || a.playing != b.playing || a.art_hash != b.art_hash,
            (None, None) => false,
            _ => true,
        };
        self.feeds.media = info;
        if changed {
            self.redraw_kind("music");
        }
    }

    /// New AI usage numbers.
    pub fn set_ai(&mut self, summary: crate::aiusage::Summary) {
        if self.feeds.ai.as_ref() == Some(&summary) {
            return;
        }
        self.feeds.ai = Some(summary);
        self.redraw_kind("ai");
    }

    /// New weather (None with `missing`: no place to ask for).
    pub fn set_weather(&mut self, weather: Option<crate::weather::Weather>, missing: bool) {
        self.feeds.weather_missing = missing && weather.is_none();
        if weather.is_some() || missing {
            self.feeds.weather = weather;
        }
        self.redraw_kind("weather");
    }

    /// The widgets were edited in Settings: redraw or resize what changed, rebuild when
    /// widgets came or went (or the size setting changed).
    pub fn set_widgets(&mut self, items: Vec<crate::config::Widget>, scale: f32) {
        let same_set = items.len() == self.cfg.items.len() && items.iter().zip(&self.cfg.items).all(|(a, b)| a.id == b.id && a.kind == b.kind);
        if same_set && (scale - self.cfg.widget_scale).abs() > 0.001 {
            // All widgets to a new size: each keeps to its screen edge and grows or shrinks
            // there, smoothly.
            let k = widget_scale(&DeskConfig { widget_scale: scale, ..Default::default() }) / widget_scale(&self.cfg);
            self.cfg.items = items;
            self.cfg.widget_scale = scale;
            let margin = (MARGIN * self.s) as i32;
            let mut moved = Vec::new();
            for i in 0..self.cards.len() {
                if !matches!(self.cards[i].kind, Kind::Widget(_)) || self.cards[i].x == i32::MIN {
                    continue;
                }
                let before = self.geometry(i);
                let (bx, by, bw, bh) = before;
                let (w, h) = size_of(&self.cards[i], self.s, &self.cfg);
                // Scale the layout about the screen corner the card is nearest, so a grid of
                // widgets stays a grid (gaps scale too) and keeps to its corner.
                let center = (bx + bw / 2, by + bh / 2);
                if let Some(m) = self.screens.iter().map(|s| s.monitor).find(|m| center.0 >= m.left && center.0 < m.right && center.1 >= m.top && center.1 < m.bottom) {
                    let top = self.top_of(&m) + self.top_margin();
                    let scale_from = |edge: i32, d: i32| edge + ((d - edge) as f32 * k).round() as i32;
                    let x = if center.0 > (m.left + m.right) / 2 {
                        let right = m.right - margin;
                        right - scale_from(0, right - (bx + bw)) - w
                    } else {
                        scale_from(m.left + margin, bx)
                    };
                    let y = if center.1 > (m.top + m.bottom) / 2 {
                        let bottom = m.bottom - margin;
                        bottom - scale_from(0, bottom - (by + bh)) - h
                    } else {
                        scale_from(top, by)
                    };
                    self.cards[i].x = x;
                    self.cards[i].y = y;
                }
                self.cards[i].w = w;
                self.cards[i].h = h;
                moved.push((i, before));
            }
            // Then keep each on its screen and off the others.
            for &(i, _) in &moved {
                let now = self.geometry(i);
                self.fit_on_screen(i, now);
            }
            self.settle(&moved);
            return;
        }
        if !same_set || (scale - self.cfg.widget_scale).abs() > 0.001 {
            let mut cfg = self.cfg.clone();
            cfg.items = items;
            cfg.widget_scale = scale;
            self.set_config(cfg);
            return;
        }
        let old = std::mem::replace(&mut self.cfg.items, items);
        for i in 0..self.cards.len() {
            let Kind::Widget(id) = self.cards[i].kind else { continue };
            let (Some(a), Some(b)) = (old.iter().find(|w| w.id == id), self.cfg.items.iter().find(|w| w.id == id)) else { continue };
            if a.size != b.size {
                self.resize_widget(i);
            } else if a != b {
                self.draw(i);
            }
        }
        self.commit();
    }

    /// Lay the widgets out in a grid in a corner of the screen they are on ("tl", "tr",
    /// "bl", "br"), `cols` per row, in their order.
    pub fn arrange_widgets(&mut self, corner: &str, cols: usize) {
        let monitors = ordered_monitors(self.screens.iter().map(|s| s.monitor).collect());
        let Some(m) = monitors.get(self.cfg.monitor).or(monitors.first()).copied() else { return };
        let s = self.s;
        let (margin, gap) = ((MARGIN * s) as i32, (widgets::UNIT_GAP * s * widget_scale(&self.cfg)) as i32);
        let unit = (widgets::UNIT * s * widget_scale(&self.cfg)) as i32;
        let cols = cols.clamp(1, 6) as i32;
        let right = corner.ends_with('r');
        let bottom = corner.starts_with('b');
        let top = self.top_of(&m) + self.top_margin();
        // Place by grid units: wide and large widgets take two columns.
        let mut taken: Vec<(i32, i32, i32, i32)> = Vec::new();
        let order: Vec<usize> = (0..self.cards.len()).filter(|&i| matches!(self.cards[i].kind, Kind::Widget(_))).collect();
        for &i in &order {
            let (w, h) = (self.cards[i].w, self.cards[i].h);
            let span_c = if w > unit + gap / 2 { 2 } else { 1 };
            let span_r = if h > unit + gap / 2 { 2 } else { 1 };
            let mut spot = (0, 0);
            'find: for row in 0..64 {
                for col in 0..cols {
                    if col + span_c > cols.max(span_c) {
                        continue;
                    }
                    let free = !taken.iter().any(|&(c, r, sc, sr)| col < c + sc && c < col + span_c && row < r + sr && r < row + span_r);
                    if free {
                        spot = (col, row);
                        break 'find;
                    }
                }
            }
            taken.push((spot.0, spot.1, span_c, span_r));
            let gx = spot.0 * (unit + gap);
            let gy = spot.1 * (unit + gap);
            let x = if right { m.right - margin - gx - w } else { m.left + margin + gx };
            let y = if bottom { m.bottom - margin - gy - h - (110.0 * s) as i32 } else { top + gy };
            let (fx, fy) = (self.cards[i].x, self.cards[i].y);
            self.cards[i].x = x;
            self.cards[i].y = y;
            if fx != i32::MIN {
                self.slide_card(i, fx, fy);
            }
            let id = self.cards[i].kind.id();
            self.cfg.positions.insert(id, [x, y]);
        }
        self.dirty = true;
        self.refresh_all();
    }

    // ---------------------------------------------------------------- desktop icons

    /// Hide the desktop icon view while boxes show the items (not a setting: it comes back
    /// when boxes are turned off, MyDock exits, or Explorer restarts).
    fn show_desktop_icons(&mut self, show: bool) {
        unsafe {
            if show {
                if let Some(lv) = self.icons_hidden.take() {
                    let _ = ShowWindow(lv, SW_SHOWNA);
                }
            } else if self.icons_hidden.is_none() {
                if let Some(lv) = desktop_list_view() {
                    let _ = ShowWindow(lv, SW_HIDE);
                    self.icons_hidden = Some(lv);
                }
            }
        }
    }
}

impl Drop for Desk {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        unsafe {
            let _ = KillTimer(self.host, TIMER_DESK_TICK);
        }
        if let Ok(mut h) = HIT.lock() {
            h.clear();
        }
        CAPTURE.store(false, Ordering::Relaxed);
        HOVERING.store(false, Ordering::Relaxed);
        self.show_desktop_icons(true);
        for card in std::mem::take(&mut self.cards) {
            self.drop_view(card.view);
        }
        self.commit();
    }
}

/// Card size. `drives`: how many disks the system monitor lists.
fn size_of(card: &Card, s: f32, cfg: &DeskConfig) -> (i32, i32) {
    match card.kind {
        Kind::Box(_) => {
            let w = (COLS * CELL_W + 2.0 * PAD) * s;
            if card.collapsed {
                return (w as i32, (HEADER * s) as i32);
            }
            let rows = (card.items.len() as f32 / COLS).ceil().clamp(1.0, MAX_ROWS);
            (w as i32, ((HEADER + 4.0 + rows * CELL_H + 6.0) * s) as i32)
        }
        Kind::Widget(id) => {
            let size = cfg.items.iter().find(|w| w.id == id).map_or("small", |w| w.size.as_str());
            widgets::size_px(size, s, widget_scale(cfg))
        }
    }
}

/// The widget size setting (1.0 = normal), kept sensible.
fn widget_scale(cfg: &DeskConfig) -> f32 {
    if cfg.widget_scale > 0.0 {
        cfg.widget_scale.clamp(0.7, 1.5)
    } else {
        1.0
    }
}

/// A fullscreen game, video or presentation is in front.
fn fullscreen_in_front() -> bool {
    use windows::Win32::UI::Shell::{SHQueryUserNotificationState, QUNS_BUSY, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN};
    unsafe { matches!(SHQueryUserNotificationState(), Ok(q) if q == QUNS_BUSY || q == QUNS_RUNNING_D3D_FULL_SCREEN || q == QUNS_PRESENTATION_MODE) }
}

/// Fixed (local) disks: ("C:", volume label).
fn fixed_drives() -> Vec<(String, String)> {
    let mut out = Vec::new();
    unsafe {
        let mask = GetLogicalDrives();
        for k in 0..26u32 {
            if mask & (1 << k) == 0 {
                continue;
            }
            let letter = format!("{}:", (b'A' + k as u8) as char);
            let root = HSTRING::from(format!("{letter}\\"));
            if GetDriveTypeW(&root) != 3 {
                // DRIVE_FIXED only (no optical / network / removable).
                continue;
            }
            let mut label = [0u16; 128];
            let _ = GetVolumeInformationW(&root, Some(&mut label), None, None, None, None);
            let n = label.iter().position(|&c| c == 0).unwrap_or(0);
            out.push((letter, String::from_utf16_lossy(&label[..n])));
        }
    }
    out
}

/// A soft shadow: stacked rounded rects fading outwards (cheap stand-in for a blur).
unsafe fn draw_shadow(dc: &ID2D1DeviceContext, w: f32, h: f32, m: f32, radius: f32) {
    const STEPS: usize = 14;
    let Ok(b) = dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.028 }, None) else { return };
    for k in 0..STEPS {
        let grow = m * (1.0 - k as f32 / (STEPS - 1) as f32);
        let r = rect(m - grow, m - grow, m + w + grow, m + h + grow);
        dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: r, radiusX: radius + grow, radiusY: radius + grow }, &b);
    }
}

fn days_in_month(year: i32, month: i32) -> i32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ => {
            if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 {
                29
            } else {
                28
            }
        }
    }
}

fn rect(l: f32, t: f32, r: f32, b: f32) -> D2D_RECT_F {
    D2D_RECT_F { left: l, top: t, right: r, bottom: b }
}

/// Small drawing helpers (white content with a soft shadow, like the dock).
struct Painter<'a> {
    dc: &'a ID2D1DeviceContext,
    gfx: &'a Gfx,
    s: f32,
}

impl Painter<'_> {
    unsafe fn format(&self, family: &str, size: f32, weight: DWRITE_FONT_WEIGHT, align: DWRITE_TEXT_ALIGNMENT, wrap: bool) -> Option<IDWriteTextFormat> {
        let f = self.gfx.text_format(family, size * self.s, weight, align, wrap)?;
        if let Ok(sign) = self.gfx.dwrite.CreateEllipsisTrimmingSign(&f) {
            let t = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 };
            let _ = f.SetTrimming(&t, &sign);
        }
        Some(f)
    }

    unsafe fn draw(&self, text: &str, f: &IDWriteTextFormat, r: D2D_RECT_F, color: D2D1_COLOR_F, shadow: bool) {
        let t: Vec<u16> = text.encode_utf16().collect();
        if shadow {
            if let Ok(b) = self.dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.4 }, None) {
                let d = rect(r.left, r.top + self.s, r.right, r.bottom + self.s);
                self.dc.DrawText(&t, f, &d, &b, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
            }
        }
        if let Ok(b) = self.dc.CreateSolidColorBrush(&color, None) {
            self.dc.DrawText(&t, f, &r, &b, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
        }
    }

    unsafe fn text(&self, text: &str, family: &str, size: f32, weight: DWRITE_FONT_WEIGHT, align: DWRITE_TEXT_ALIGNMENT, r: D2D_RECT_F, alpha: f32) {
        if let Some(f) = self.format(family, size, weight, align, false) {
            self.draw(text, &f, r, D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: alpha }, true);
        }
    }

    /// Text in a colour (with the usual soft shadow).
    unsafe fn text_rgba(&self, text: &str, family: &str, size: f32, weight: DWRITE_FONT_WEIGHT, align: DWRITE_TEXT_ALIGNMENT, r: D2D_RECT_F, color: D2D1_COLOR_F) {
        if let Some(f) = self.format(family, size, weight, align, false) {
            self.draw(text, &f, r, color, true);
        }
    }

    /// Width of one line of text (pixels).
    unsafe fn measure(&self, text: &str, size: f32) -> f32 {
        let Some(f) = self.format("Segoe UI Variable Text", size, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_LEADING, false) else { return 0.0 };
        let t: Vec<u16> = text.encode_utf16().collect();
        let Ok(layout) = self.gfx.dwrite.CreateTextLayout(&t, &f, 10000.0, 100.0) else { return 0.0 };
        let mut m = DWRITE_TEXT_METRICS::default();
        if layout.GetMetrics(&mut m).is_err() {
            return 0.0;
        }
        m.width
    }

    /// Item label: up to two centered lines.
    unsafe fn label(&self, text: &str, r: D2D_RECT_F) {
        if let Some(f) = self.format("Segoe UI Variable Text", 11.5, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER, true) {
            let _ = f.SetWordWrapping(DWRITE_WORD_WRAPPING_EMERGENCY_BREAK);
            self.draw(text, &f, r, D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 0.95 }, true);
        }
    }

    unsafe fn fill(&self, r: D2D_RECT_F, alpha: f32) {
        if let Ok(b) = self.dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: alpha }, None) {
            self.dc.FillRectangle(&r, &b);
        }
    }

    unsafe fn round(&self, r: D2D_RECT_F, radius: f32, alpha: f32) {
        if let Ok(b) = self.dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: alpha }, None) {
            self.dc.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: r, radiusX: radius, radiusY: radius }, &b);
        }
    }
}

/// The dock's glass look on a card: material tint, top sheen, hairline and specular rim.
unsafe fn glass(dc: &ID2D1DeviceContext, w: f32, h: f32, radius: f32, s: f32, look: Look) {
    let m = Material::of(look);
    let shape = |inset: f32| D2D1_ROUNDED_RECT { rect: rect(inset, inset, w - inset, h - inset), radiusX: (radius - inset).max(0.0), radiusY: (radius - inset).max(0.0) };
    let tint = D2D1_COLOR_F { r: m.tint.R as f32 / 255.0, g: m.tint.G as f32 / 255.0, b: m.tint.B as f32 / 255.0, a: m.tint.A as f32 / 255.0 };
    if let Ok(b) = dc.CreateSolidColorBrush(&tint, None) {
        dc.FillRoundedRectangle(&shape(0.0), &b);
    }
    let rt: &ID2D1RenderTarget = dc;
    let gradient = |stops: &[(f32, f32)], end: (f32, f32)| -> Option<ID2D1LinearGradientBrush> {
        let stops: Vec<D2D1_GRADIENT_STOP> = stops.iter().map(|(p, a)| D2D1_GRADIENT_STOP { position: *p, color: D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: *a } }).collect();
        let coll = rt.CreateGradientStopCollection(&stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP).ok()?;
        let props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES { startPoint: D2D_POINT_2F { x: 0.0, y: 0.0 }, endPoint: D2D_POINT_2F { x: end.0, y: end.1 } };
        rt.CreateLinearGradientBrush(&props, None, &coll).ok()
    };
    if m.rim > 0.0 {
        if let Some(b) = gradient(&[(0.0, 0.22 * m.rim), (0.3, 0.05 * m.rim), (0.5, 0.0)], (0.0, h.min(120.0 * s))) {
            dc.FillRoundedRectangle(&shape(0.0), &b);
        }
        let thin = (1.0 * s).max(1.0);
        if let Ok(b) = dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 0.26 * m.rim }, None) {
            dc.DrawRoundedRectangle(&shape(thin / 2.0), &b, thin, None);
        }
        let stroke = (1.5 * s).max(1.0);
        if let Some(b) = gradient(&[(0.0, 0.9 * m.rim), (0.22, 0.3 * m.rim), (0.5, 0.0), (0.8, 0.1 * m.rim), (1.0, 0.5 * m.rim)], (w.min(h * 3.0), h)) {
            dc.DrawRoundedRectangle(&shape(stroke / 2.0), &b, stroke, None);
        }
    }
}

/// This PC and Recycle Bin (always: with the desktop icons hidden they would be out of
/// reach), plus User files / Network / Control Panel when turned on in Windows' desktop icon
/// settings.
fn system_items() -> Vec<Item> {
    use windows::Win32::System::Registry::*;
    const ITEMS: [(&str, bool); 5] = [
        ("{20D04FE0-3AEA-1069-A2D8-08002B30309D}", true),  // This PC
        ("{59031a47-3f72-44a7-89c5-5595fe6b30ee}", false), // User files
        ("{F02C1A0D-BE21-4350-88B0-7367FC96EF3C}", false), // Network
        ("{5399E694-6CE5-4D6C-8FCE-1D8870FDCBA0}", false), // Control Panel
        ("{645FF040-5081-101B-9F08-00AA002F954E}", true),  // Recycle Bin
    ];
    let mut out = Vec::new();
    for (guid, always) in ITEMS {
        // HideDesktopIcons\NewStartPanel: 0 = shown, 1 = hidden.
        let shown = always || unsafe {
            let mut value = 1u32;
            let mut size = 4u32;
            RegGetValueW(
                HKEY_CURRENT_USER,
                w!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\HideDesktopIcons\\NewStartPanel"),
                &HSTRING::from(guid),
                RRF_RT_REG_DWORD,
                None,
                Some(&mut value as *mut u32 as *mut _),
                Some(&mut size),
            )
            .is_ok()
                && value == 0
        };
        if !shown {
            continue;
        }
        let parse = format!("shell:::{guid}");
        let name = unsafe {
            SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(parse.as_str()), None)
                .ok()
                .and_then(|i| i.GetDisplayName(SIGDN_NORMALDISPLAY).ok())
                .map(|p| {
                    let s = p.to_string().unwrap_or_default();
                    windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const _));
                    s
                })
        };
        let Some(name) = name.filter(|n| !n.is_empty()) else { continue };
        out.push(Item { name, key: format!("desk:{parse}"), path: PathBuf::from(parse), cat: Cat::System });
    }
    out
}

/// The user's and the public Desktop folders.
fn desktop_dirs() -> Vec<PathBuf> {
    let mut out = Vec::new();
    for id in [FOLDERID_Desktop, FOLDERID_PublicDesktop] {
        unsafe {
            if let Ok(p) = SHGetKnownFolderPath(&id, KNOWN_FOLDER_FLAG(0), None) {
                if let Ok(s) = p.to_string() {
                    out.push(PathBuf::from(s));
                }
                windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const _));
            }
        }
    }
    out
}

/// Post WM_DESK_CHANGED whenever a Desktop folder's contents change (background thread).
fn watch_desktop(host: HWND, stop: Arc<AtomicBool>) {
    let host = host.0 as isize;
    let dirs = desktop_dirs();
    std::thread::spawn(move || unsafe {
        let handles: Vec<HANDLE> = dirs
            .iter()
            .filter_map(|d| FindFirstChangeNotificationW(&HSTRING::from(d.as_os_str()), false, FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME).ok())
            .collect();
        if handles.is_empty() {
            return;
        }
        while !stop.load(Ordering::Relaxed) {
            let r = WaitForMultipleObjects(&handles, false, 1000).0 as usize;
            if r < handles.len() {
                let _ = PostMessageW(HWND(host as *mut _), WM_DESK_CHANGED, WPARAM(0), LPARAM(0));
                let _ = FindNextChangeNotification(handles[r]);
            }
        }
        for h in handles {
            let _ = FindCloseChangeNotification(h);
        }
    });
}

/// The desktop's icon list view (SysListView32 inside SHELLDLL_DefView).
fn desktop_list_view() -> Option<HWND> {
    unsafe extern "system" fn find(h: HWND, lp: LPARAM) -> BOOL {
        if let Ok(defview) = FindWindowExW(h, HWND::default(), w!("SHELLDLL_DefView"), PCWSTR::null()) {
            if let Ok(lv) = FindWindowExW(defview, HWND::default(), w!("SysListView32"), PCWSTR::null()) {
                *(lp.0 as *mut HWND) = lv;
                return FALSE;
            }
        }
        TRUE
    }
    let mut lv = HWND::default();
    unsafe {
        let _ = EnumWindows(Some(find), LPARAM(&mut lv as *mut HWND as isize));
    }
    (!lv.0.is_null()).then_some(lv)
}

/// Monitors in menu order: the primary one first, then left to right.
pub fn ordered_monitors(mut monitors: Vec<RECT>) -> Vec<RECT> {
    let primary = |m: &RECT| m.left <= 0 && m.top <= 0 && m.right > 0 && m.bottom > 0;
    monitors.sort_by_key(|m| (!primary(m), m.left, m.top));
    monitors
}

/// Whether `pt` is on the desktop itself (not on some window above it).
fn on_desktop(pt: POINT) -> bool {
    unsafe {
        let h = WindowFromPoint(pt);
        if h.0.is_null() {
            return false;
        }
        let root = GetAncestor(h, GA_ROOT);
        let mut class = [0u16; 32];
        let n = GetClassNameW(root, &mut class) as usize;
        let class = String::from_utf16_lossy(&class[..n]);
        class == "Progman" || class == "WorkerW" || class == drag::CATCHER_CLASS
    }
}

/// The desktop is what shows at `pt`: no window above it there (the catcher, click-through
/// and cloaked windows don't count). For drags, while the catcher sits under the pointer.
fn desktop_under(pt: POINT) -> bool {
    unsafe {
        let catcher = FindWindowW(&HSTRING::from(drag::CATCHER_CLASS), PCWSTR::null()).unwrap_or_default();
        let mut h = GetTopWindow(HWND::default()).unwrap_or_default();
        while !h.0.is_null() {
            let mut r = RECT::default();
            let ex = GetWindowLongW(h, GWL_EXSTYLE) as u32;
            let mut cloaked = 0u32;
            let _ = windows::Win32::Graphics::Dwm::DwmGetWindowAttribute(h, windows::Win32::Graphics::Dwm::DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut _, 4);
            // Overlays (game / GPU overlays, our own snow) are layered tool windows the
            // pointer goes through: not in the way.
            // So are our own windows (the island's is mostly see-through; dock and menu bar
            // never sit over a box).
            let mut pid = 0u32;
            GetWindowThreadProcessId(h, Some(&mut pid));
            let overlay = pid == std::process::id() || (ex & WS_EX_LAYERED.0 != 0 && ex & (WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0 | WS_EX_TRANSPARENT.0) != 0);
            if h != catcher
                && IsWindowVisible(h).as_bool()
                && !overlay
                && ex & WS_EX_TRANSPARENT.0 == 0
                && cloaked == 0
                && GetWindowRect(h, &mut r).is_ok()
                && pt.x >= r.left
                && pt.x < r.right
                && pt.y >= r.top
                && pt.y < r.bottom
            {
                let mut class = [0u16; 32];
                let n = GetClassNameW(h, &mut class) as usize;
                let class = String::from_utf16_lossy(&class[..n]);
                return class == "Progman" || class == "WorkerW";
            }
            h = GetWindow(h, GW_HWNDNEXT).unwrap_or_default();
        }
        false
    }
}

/// `pt` is on one of our cards, on the desktop (not under a window).
fn over_card(pt: POINT) -> bool {
    HIT.lock().is_ok_and(|h| h.iter().any(|r| pt.x >= r.left && pt.x < r.right && pt.y >= r.top && pt.y < r.bottom)) && on_desktop(pt)
}

fn pack(pt: POINT) -> LPARAM {
    LPARAM(((pt.y as u16 as u32) << 16 | (pt.x as u16 as u32)) as isize)
}

/// Inverse of `pack` (screen coordinates may be negative).
pub fn unpack(lp: LPARAM) -> POINT {
    POINT { x: (lp.0 & 0xFFFF) as i16 as i32, y: ((lp.0 >> 16) & 0xFFFF) as i16 as i32 }
}

unsafe extern "system" fn mouse_hook(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code >= 0 {
        let info = &*(lp.0 as *const MSLLHOOKSTRUCT);
        let pt = info.pt;
        let msg = wp.0 as u32;
        // Our own press for a shell drag: Windows' to see.
        if info.dwExtraInfo == drag::MARK {
            return CallNextHookEx(HHOOK::default(), code, wp, lp);
        }
        // The release matching the press we handed Windows for a shell drag: Windows' too.
        if msg == WM_LBUTTONUP && drag::PRESS_SENT.swap(false, Ordering::Relaxed) {
            drag::HELD.store(false, Ordering::Relaxed);
            return CallNextHookEx(HHOOK::default(), code, wp, lp);
        }
        if msg == WM_LBUTTONUP && drag::SHELL_DRAG.load(Ordering::Relaxed) {
            drag::HELD.store(false, Ordering::Relaxed);
            return LRESULT(1);
        }
        let capture = CAPTURE.load(Ordering::Relaxed);
        let inside = HIT.lock().is_ok_and(|h| h.iter().any(|r| pt.x >= r.left && pt.x < r.right && pt.y >= r.top && pt.y < r.bottom));
        let mut route = capture || (inside && on_desktop(pt));
        let host = HWND(HOOK_HOST.load(Ordering::Relaxed) as *mut _);
        if msg == WM_LBUTTONDOWN && route {
            drag::HELD.store(true, Ordering::Relaxed);
        }
        if msg == WM_LBUTTONUP {
            // Only the release of a press we took is ours: a drag from elsewhere let go over
            // a box must reach its source (else it never ends).
            let ours = drag::HELD.swap(false, Ordering::Relaxed);
            if !ours && !capture {
                route = false;
                if drag::CATCHING.load(Ordering::Relaxed) {
                    let _ = PostMessageW(host, WM_DESK_DROP_HOVER, WPARAM(1), pack(pt));
                }
            }
        }
        // A drag from elsewhere (the button is down, not for us) over a box, or leaving one.
        if msg == WM_MOUSEMOVE && !capture && !drag::HELD.load(Ordering::Relaxed) {
            use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
            let dragging = GetAsyncKeyState(VK_LBUTTON.0 as i32) < 0;
            let catching = drag::CATCHING.load(Ordering::Relaxed);
            if dragging && (inside || catching) {
                // Over a box only where the desktop itself is under the pointer (not a window).
                let here = inside && desktop_under(pt);
                if here || catching {
                    let _ = PostMessageW(host, WM_DESK_DROP_HOVER, WPARAM(if here { 0 } else { 2 }), pack(pt));
                }
            }
        }
        if route || (msg == WM_MOUSEMOVE && HOVERING.load(Ordering::Relaxed)) {
            if msg == WM_MOUSEWHEEL {
                let delta = (info.mouseData >> 16) as u16 as i16;
                let _ = PostMessageW(host, WM_DESK_WHEEL, WPARAM(delta as u16 as usize), pack(pt));
            } else {
                let _ = PostMessageW(host, WM_DESK_MOUSE, WPARAM(msg as usize), pack(pt));
            }
            // Clicks and wheel on a card are ours; the desktop must not see them.
            if route && msg != WM_MOUSEMOVE {
                return LRESULT(1);
            }
        }
    }
    CallNextHookEx(HHOOK::default(), code, wp, lp)
}

/// Two rectangles (x, y, w, h) overlap (touching edges don't count).
fn rects_overlap(a: (i32, i32, i32, i32), b: (i32, i32, i32, i32)) -> bool {
    a.0 < b.0 + b.2 && a.0 + a.2 > b.0 && a.1 < b.1 + b.3 && a.1 + a.3 > b.1
}

