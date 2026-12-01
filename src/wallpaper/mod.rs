//! Wallpaper module: one child window per monitor, embedded behind the desktop icons.

mod desktop;
mod render;
mod video;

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
}

enum Content {
    /// The drawn image layer.
    Image { surface: Surface },
    /// `video` shows the swap chain once ready (scaled to the monitor).
    Video { _target: IDCompositionTarget, video: IDCompositionVisual2, bg: Option<windows::core::IUnknown>, scale: (f32, f32) },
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
}

const CLASS: PCWSTR = w!("MyDock.Wallpaper");

pub struct Wallpaper {
    hinstance: HINSTANCE,
    gfx: Rc<Gfx>,
    path: Option<PathBuf>,
    screens: Vec<Screen>,
    video: Option<Video>,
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
        Ok(Self { hinstance, gfx, path: None, screens: Vec::new(), video: None, overlay_wanted: false })
    }

    /// Show `path` as wallpaper, or `None` to hand the desktop back to Windows.
    pub fn set(&mut self, path: Option<PathBuf>) {
        self.path = path;
        self.rebuild();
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
                let (background, scale) = match &s.content {
                    Content::Image { surface } => (surface.layer.surface().and_then(|x| x.cast().ok()), (1.0, 1.0)),
                    Content::Video { bg, scale, .. } => (bg.clone(), *scale),
                };
                DeskScreen { monitor: s.monitor, overlay: s.overlay.clone(), background, scale, image: s.image.clone() }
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

            for m in desktop::monitors() {
                let (w, h) = (m.right - m.left, m.bottom - m.top);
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
                    if is_video(&path) {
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
                        let image = (!is_video(&path)).then(|| path.clone());
                        self.screens.push(Screen { hwnd, monitor: m, w: w as u32, h: h as u32, content, overlay, image })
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
        }
        host.redraw();
        log!("wallpaper on {} monitor(s): {:?}", self.screens.len(), path);
        Ok(())
    }

    /// A message for a wallpaper window (the video is ready to be attached).
    pub fn handle(&mut self, msg: u32) -> bool {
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

    /// Pause the video while a fullscreen app (game, film) is in front or on battery power.
    pub fn update_pause(&mut self) {
        let Some(video) = &mut self.video else { return };
        let fullscreen = unsafe { matches!(SHQueryUserNotificationState(), Ok(q) if q == QUNS_BUSY || q == QUNS_RUNNING_D3D_FULL_SCREEN || q == QUNS_PRESENTATION_MODE) };
        let mut power = Default::default();
        let on_battery = unsafe { GetSystemPowerStatus(&mut power).is_ok() } && power.ACLineStatus == 0;
        let covered = all_monitors_covered();
        log!("video wallpaper paused={} (fullscreen={fullscreen}, battery={on_battery}, covered={covered})", fullscreen || on_battery || covered);
        video.set_paused(fullscreen || on_battery || covered);
    }

    fn teardown(&mut self) {
        self.video = None;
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
        WM_VIDEO_READY => {
            crate::app::wallpaper_event(msg);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}
