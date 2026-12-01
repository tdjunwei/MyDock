//! Wallpaper module: one child window per monitor, embedded behind the desktop icons.

mod desktop;
mod render;
mod video;
mod web;

use std::path::PathBuf;
use std::rc::Rc;

use windows::core::{w, Error, Interface, Result, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::{BeginPaint, EndPaint, PAINTSTRUCT};
use windows::Win32::UI::WindowsAndMessaging::*;

use windows::Win32::Graphics::DirectComposition::{IDCompositionTarget, IDCompositionVisual2};
use windows::Win32::System::Power::GetSystemPowerStatus;
use windows::Win32::UI::Shell::{SHQueryUserNotificationState, QUNS_BUSY, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN};

use crate::gfx::Gfx;
use crate::util::log;
pub use desktop::monitors;
use render::Surface;
pub use video::is_video;
use video::{Video, WM_VIDEO_READY};
use web::{WebWall, WM_WEB_LOADED};

/// A still frame for the secondary screens is ready (see `animate_secondary`).
const WM_STILL_READY: u32 = WM_APP + 51;
/// Delayed capture of a loaded web wallpaper (lets its intro animation settle).
const TIMER_CAPTURE: usize = 1;
const WM_WEB_CAPTURE: u32 = WM_APP + 53;

/// One wallpaper window (per monitor) and what it shows.
struct Screen {
    hwnd: HWND,
    monitor: RECT,
    w: u32,
    h: u32,
    content: Content,
    /// Visual above the background for desktop boxes / widgets.
    overlay: IDCompositionVisual2,
    /// The image shown (None for video).
    image: Option<PathBuf>,
    /// A secondary screen showing a still of an animated wallpaper.
    still: bool,
}

enum Content {
    /// The drawn image layer.
    Image { surface: Surface },
    /// `video` shows the swap chain once ready (scaled to the monitor).
    Video { _target: IDCompositionTarget, video: IDCompositionVisual2, bg: Option<windows::core::IUnknown>, scale: (f32, f32) },
    /// A web page (WebView2 child window); our target is topmost so the overlay stays above it.
    Web { _target: IDCompositionTarget, _root: IDCompositionVisual2 },
}

/// What the desktop overlay (boxes, widgets) needs from one wallpaper window.
pub struct DeskScreen {
    pub monitor: RECT,
    /// Add visuals here (window-local pixels).
    pub overlay: IDCompositionVisual2,
    /// The background content (for frosted copies), and its scale to the monitor.
    pub background: Option<windows::core::IUnknown>,
    pub scale: (f32, f32),
    /// The wallpaper image (cards blur it themselves, with anti-aliased corners).
    pub image: Option<PathBuf>,
    /// For a video / web wallpaper: a file whose thumbnail tells how bright it is (the video
    /// itself, or the page's preview image) — cards adapt their tint to it.
    pub thumbnail: Option<PathBuf>,
}

const CLASS: PCWSTR = w!("MyDock.Wallpaper");

pub struct Wallpaper {
    hinstance: HINSTANCE,
    gfx: Rc<Gfx>,
    path: Option<PathBuf>,
    screens: Vec<Screen>,
    video: Option<Video>,
    web: Option<WebWall>,
    /// Play video / web wallpapers on the secondary screens too (otherwise they show a still,
    /// which spares a second page or decoder).
    animate_secondary: bool,
    /// The desktop overlay needs our windows even without a custom wallpaper (then the
    /// system wallpaper image is drawn).
    overlay_wanted: bool,
}

impl Wallpaper {
    pub fn new(hinstance: HINSTANCE, gfx: Rc<Gfx>) -> Result<Self> {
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
        }
        Ok(Self { hinstance, gfx, path: None, screens: Vec::new(), video: None, web: None, animate_secondary: false, overlay_wanted: false })
    }

    /// Show `path` as wallpaper, or `None` to hand the desktop back to Windows.
    pub fn set(&mut self, path: Option<PathBuf>) {
        self.path = path;
        self.rebuild();
    }

    /// Whether secondary screens play video / web wallpapers too (rebuilds if it changed).
    pub fn set_animate_secondary(&mut self, on: bool) {
        if self.animate_secondary != on {
            self.animate_secondary = on;
            if self.path.as_deref().is_some_and(animated) {
                self.rebuild();
            }
        }
    }

    /// Keep wallpaper windows for the desktop overlay even without a custom wallpaper.
    pub fn set_overlay_wanted(&mut self, on: bool) {
        if self.overlay_wanted != on {
            self.overlay_wanted = on;
            self.rebuild();
        }
    }

    /// Per-monitor overlay info for desktop boxes / widgets.
    pub fn screens(&self) -> Vec<DeskScreen> {
        self.screens
            .iter()
            .map(|s| {
                let (background, scale, thumbnail) = match &s.content {
                    Content::Image { surface } => (surface.layer.surface().and_then(|x| x.cast().ok()), (1.0, 1.0), None),
                    Content::Video { bg, scale, .. } => (bg.clone(), *scale, self.path.clone()),
                    Content::Web { .. } => (None, (1.0, 1.0), self.path.as_deref().and_then(crate::we::preview_of)),
                };
                DeskScreen { monitor: s.monitor, overlay: s.overlay.clone(), background, scale, image: s.image.clone(), thumbnail }
            })
            .collect()
    }

    /// Recreate all windows (after monitor changes or an Explorer restart).
    pub fn rebuild(&mut self) {
        self.teardown();
        if let Err(e) = self.build() {
            log!("wallpaper build failed: {e}");
            self.teardown();
        }
    }

    fn build(&mut self) -> Result<()> {
        let path = match self.path.clone() {
            Some(p) => p,
            None if self.overlay_wanted => match desktop::system_wallpaper() {
                Some(p) => p,
                None => return Ok(()),
            },
            None => return Ok(()),
        };
        let host = desktop::find_host().ok_or_else(|| Error::from(E_FAIL))?;
        let parent = host.parent();

        unsafe {
            // Child coordinates are relative to the host, which spans the virtual screen.
            let mut origin = RECT::default();
            GetWindowRect(parent, &mut origin)?;

            let still_file = still_path(&path);
            for m in desktop::monitors() {
                let (w, h) = (m.right - m.left, m.bottom - m.top);
                // The primary screen is the one at the virtual-screen origin.
                let primary = m.left <= 0 && m.right > 0 && m.top <= 0 && m.bottom > 0;
                let still = animated(&path) && !self.animate_secondary && !primary;
                let hwnd = CreateWindowExW(
                    host.ex_style(),
                    CLASS,
                    w!(""),
                    WS_CHILD | WS_VISIBLE | WS_CLIPSIBLINGS,
                    m.left - origin.left,
                    m.top - origin.top,
                    w,
                    h,
                    parent,
                    HMENU::default(),
                    self.hinstance,
                    None,
                )?;
                host.place(hwnd);
                let built = (|| -> Result<(Content, IDCompositionVisual2)> {
                    let overlay = self.gfx.dcomp.CreateVisual()?;
                    if still {
                        // The still once made; until then the page's preview (or black).
                        let image = still_file.clone().filter(|p| p.is_file()).or_else(|| crate::we::preview_of(&path)).unwrap_or_default();
                        let surface = Surface::new(&self.gfx, hwnd, w as u32, h as u32, &image)?;
                        surface.layer.visual().AddVisual(&overlay, true, None)?;
                        Ok((Content::Image { surface }, overlay))
                    } else if crate::we::is_web(&path) {
                        // root (topmost, above the WebView2 child) ─ overlay
                        let target = self.gfx.dcomp.CreateTargetForHwnd(hwnd, true)?;
                        let root = self.gfx.dcomp.CreateVisual()?;
                        target.SetRoot(&root)?;
                        root.AddVisual(&overlay, true, None)?;
                        Ok((Content::Web { _target: target, _root: root }, overlay))
                    } else if is_video(&path) {
                        // root ─┬─ video (scaled swap chain)
                        //       └─ overlay
                        let target = self.gfx.dcomp.CreateTargetForHwnd(hwnd, true)?;
                        let root = self.gfx.dcomp.CreateVisual()?;
                        target.SetRoot(&root)?;
                        let video = self.gfx.dcomp.CreateVisual()?;
                        root.AddVisual(&video, true, None)?;
                        root.AddVisual(&overlay, true, &video)?;
                        Ok((Content::Video { _target: target, video, bg: None, scale: (1.0, 1.0) }, overlay))
                    } else {
                        let surface = Surface::new(&self.gfx, hwnd, w as u32, h as u32, &path)?;
                        surface.layer.visual().AddVisual(&overlay, true, None)?;
                        Ok((Content::Image { surface }, overlay))
                    }
                })();
                match built {
                    Ok((content, overlay)) => {
                        let image = if still { still_file.clone().filter(|p| p.is_file()) } else { (!animated(&path)).then(|| path.clone()) };
                        self.screens.push(Screen { hwnd, monitor: m, w: w as u32, h: h as u32, content, overlay, image, still })
                    }
                    Err(e) => {
                        let _ = DestroyWindow(hwnd);
                        return Err(e);
                    }
                }
            }
        }
        if is_video(&path) {
            let notify = self.screens.first().map(|s| s.hwnd).unwrap_or_default();
            self.video = Some(Video::new(&self.gfx, &path, notify)?);
            self.update_pause();
        } else if crate::we::is_web(&path) {
            let hosts: Vec<(HWND, u32, u32)> = self.screens.iter().filter(|s| !s.still).map(|s| (s.hwnd, s.w, s.h)).collect();
            self.web = Some(WebWall::new(&path, &hosts));
            self.update_pause();
        }
        // Make the still for the secondary screens if it doesn't exist yet: a video frame now
        // (on a worker), a web page once it has loaded (WM_WEB_LOADED → capture).
        if let (Some(out), Some(notify)) = (still_path(&path).filter(|p| !p.is_file()), self.screens.iter().find(|s| s.still).map(|s| s.hwnd)) {
            if is_video(&path) {
                let (video, size) = (path.clone(), self.screens.iter().find(|s| !s.still).map(|s| (s.w, s.h)).unwrap_or((1920, 1080)));
                let notify = notify.0 as isize;
                std::thread::spawn(move || {
                    if crate::wallpreview::video_still(&video, size, &out) {
                        unsafe {
                            let _ = PostMessageW(HWND(notify as *mut _), WM_STILL_READY, WPARAM(0), LPARAM(0));
                        }
                    }
                });
            }
        }
        host.redraw();
        log!("wallpaper on {} monitor(s): {:?}", self.screens.len(), path);
        Ok(())
    }

    /// A message for a wallpaper window (the video is ready to be attached, a still is ready…).
    pub fn handle(&mut self, msg: u32) -> bool {
        if msg == WM_WEB_CAPTURE {
            // The page has had time to settle: capture it for the secondary screens.
            let out = self.path.as_deref().and_then(still_path);
            let notify = self.screens.iter().find(|s| s.still).map(|s| s.hwnd);
            if let (Some(web), Some(out), Some(notify)) = (&self.web, out, notify) {
                if !out.is_file() {
                    web.capture(&out, notify, WM_STILL_READY);
                }
            }
            return false;
        }
        if msg == WM_STILL_READY {
            self.show_stills();
            return true;
        }
        if msg != WM_VIDEO_READY {
            return false;
        }
        if let Err(e) = self.attach_video() {
            log!("video wallpaper attach failed: {e}");
        }
        true
    }

    /// Show the video swap chain on every monitor (rendered once at the largest monitor's
    /// size; other monitors scale it).
    fn attach_video(&mut self) -> Result<()> {
        let Some(video) = &self.video else { return Ok(()) };
        let (w, h) = self.screens.iter().map(|s| (s.w, s.h)).max_by_key(|(w, h)| w * h).unwrap_or((1920, 1080));
        let handle = video.swapchain(w, h)?;
        unsafe {
            let surface = self.gfx.dcomp.CreateSurfaceFromHandle(handle)?;
            for screen in &mut self.screens {
                let scale = (screen.w as f32 / w as f32, screen.h as f32 / h as f32);
                if let Content::Video { video, bg, scale: sc, .. } = &mut screen.content {
                    video.SetContent(&surface)?;
                    let m = windows::Foundation::Numerics::Matrix3x2 { M11: scale.0, M22: scale.1, ..Default::default() };
                    video.SetTransform2(&m)?;
                    *bg = Some(surface.clone());
                    *sc = scale;
                }
            }
            self.gfx.dcomp.Commit()?;
        }
        log!("video wallpaper attached at {w}x{h}");
        Ok(())
    }

    /// Put the (now existing) still on the secondary screens.
    fn show_stills(&mut self) {
        let Some(file) = self.path.as_deref().and_then(still_path).filter(|p| p.is_file()) else { return };
        for s in self.screens.iter_mut().filter(|s| s.still) {
            let Ok(surface) = Surface::new(&self.gfx, s.hwnd, s.w, s.h, &file) else { continue };
            unsafe {
                if let Content::Image { surface: old } = &s.content {
                    let _ = old.layer.visual().RemoveVisual(&s.overlay);
                }
                let _ = surface.layer.visual().AddVisual(&s.overlay, true, None);
            }
            s.content = Content::Image { surface };
            s.image = Some(file.clone());
        }
        unsafe {
            let _ = self.gfx.dcomp.Commit();
        }
    }

    /// A web wallpaper is set (playing or paused).
    pub fn has_web(&self) -> bool {
        self.web.is_some()
    }

    /// A web wallpaper plays (it wants the audio spectrum).
    pub fn web_active(&self) -> bool {
        self.web.as_ref().is_some_and(|w| !w.paused())
    }

    /// Feed the spectrum to a web wallpaper's audio listeners.
    pub fn push_audio(&self, spec: &crate::audio::Spectrum) {
        if let Some(w) = &self.web {
            w.push_audio(spec);
        }
    }

    /// Pause the video / web wallpaper while a fullscreen app (game, film) is in front, on
    /// battery power, or when every monitor is covered.
    pub fn update_pause(&mut self) {
        if self.video.is_none() && self.web.is_none() {
            return;
        }
        let fullscreen = unsafe { matches!(SHQueryUserNotificationState(), Ok(q) if q == QUNS_BUSY || q == QUNS_RUNNING_D3D_FULL_SCREEN || q == QUNS_PRESENTATION_MODE) };
        let mut power = Default::default();
        let on_battery = unsafe { GetSystemPowerStatus(&mut power).is_ok() } && power.ACLineStatus == 0;
        let covered = all_monitors_covered();
        let paused = fullscreen || on_battery || covered;
        log!("animated wallpaper paused={paused} (fullscreen={fullscreen}, battery={on_battery}, covered={covered})");
        if let Some(video) = &mut self.video {
            video.set_paused(paused);
        }
        if let Some(web) = &self.web {
            web.set_paused(paused);
        }
    }

    fn teardown(&mut self) {
        self.video = None;
        self.web = None;
        if self.screens.is_empty() {
            return;
        }
        for s in self.screens.drain(..) {
            unsafe {
                let _ = DestroyWindow(s.hwnd);
            }
        }
        desktop::refresh_system_wallpaper();
    }
}

/// A video or web wallpaper (plays rather than shows).
fn animated(path: &std::path::Path) -> bool {
    is_video(path) || crate::we::is_web(path)
}

/// Where the still of an animated wallpaper (for screens that don't play it) is cached.
fn still_path(path: &std::path::Path) -> Option<PathBuf> {
    if !animated(path) {
        return None;
    }
    // FNV-1a of the path: stable file name per wallpaper.
    let mut h: u64 = 0xcbf29ce484222325;
    for b in path.to_string_lossy().to_lowercase().bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    std::env::var_os("LOCALAPPDATA").map(|p| PathBuf::from(p).join("MyDock").join("still-cache").join(format!("{h:016x}.jpg")))
}

/// Whether every monitor is hidden behind a maximized or fullscreen window (the wallpaper
/// can't be seen anywhere, so the video may as well stop decoding).
fn all_monitors_covered() -> bool {
    use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, HMONITOR, MONITORINFO, MONITOR_DEFAULTTONULL};
    struct Search {
        covered: Vec<isize>,
    }
    unsafe extern "system" fn each(h: HWND, lp: LPARAM) -> BOOL {
        let search = &mut *(lp.0 as *mut Search);
        if !IsWindowVisible(h).as_bool() || IsIconic(h).as_bool() {
            return TRUE;
        }
        let mut cloaked = 0u32;
        let _ = DwmGetWindowAttribute(h, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut _, 4);
        if cloaked != 0 {
            return TRUE;
        }
        let ex = GetWindowLongW(h, GWL_EXSTYLE) as u32;
        if ex & (WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0) != 0 {
            return TRUE;
        }
        let monitor: HMONITOR = MonitorFromWindow(h, MONITOR_DEFAULTTONULL);
        if monitor.is_invalid() {
            return TRUE;
        }
        let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return TRUE;
        }
        let mut r = RECT::default();
        let _ = GetWindowRect(h, &mut r);
        let w = info.rcWork;
        let covers = IsZoomed(h).as_bool() || (r.left <= w.left && r.top <= w.top && r.right >= w.right && r.bottom >= w.bottom);
        if covers && !search.covered.contains(&(monitor.0 as isize)) {
            search.covered.push(monitor.0 as isize);
        }
        TRUE
    }
    let mut search = Search { covered: Vec::new() };
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut search as *mut Search as isize));
    }
    search.covered.len() >= monitors().len()
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            // Content is retained by DirectComposition; just validate.
            let mut ps = PAINTSTRUCT::default();
            BeginPaint(hwnd, &mut ps);
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        // Let clicks fall through to the desktop.
        WM_NCHITTEST => LRESULT(-1), // HTTRANSPARENT
        WM_VIDEO_READY | WM_STILL_READY => {
            crate::app::wallpaper_event(msg);
            LRESULT(0)
        }
        WM_WEB_LOADED => {
            let _ = SetTimer(hwnd, TIMER_CAPTURE, 4000, None);
            LRESULT(0)
        }
        WM_TIMER if wp.0 == TIMER_CAPTURE => {
            let _ = KillTimer(hwnd, TIMER_CAPTURE);
            crate::app::wallpaper_event(WM_WEB_CAPTURE);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}
