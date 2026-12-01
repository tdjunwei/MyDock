//! Web wallpapers (Wallpaper Engine's `web` type): the page runs in WebView2, one view per
//! monitor, inside our wallpaper windows (behind the desktop icons).
//!
//! Wallpaper Engine gives pages a small JavaScript API; we provide the parts pages rely on:
//! `wallpaperRegisterAudioListener` (128 values: 64 left + 64 right channel bands, 0..1,
//! ~30 times a second — fed from our own loopback analyzer), the user properties
//! (`wallpaperPropertyListener.applyUserProperties`, with the project's defaults) and
//! `setPaused`. Pages are served from a virtual host so relative files and fetch() work.

use std::cell::{Cell, RefCell};
use std::path::Path;
use std::rc::Rc;

use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{CapturePreviewCompletedHandler, CreateCoreWebView2ControllerCompletedHandler, CreateCoreWebView2EnvironmentCompletedHandler, NavigationCompletedEventHandler};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
use windows::core::{Interface, HSTRING, PCWSTR};
use windows::Win32::Foundation::*;

use crate::util::log;

const HOST: &str = "wallpaper.mydock.example";

/// Posted to a host window when its page finished loading.
pub const WM_WEB_LOADED: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 52;

/// Injected before the page's own scripts.
const SHIM: &str = r#"(function () {
  // Like Wallpaper Engine's default: animation at 30 fps at most (a wallpaper doesn't need the
  // monitor's full refresh rate, and it halves the work).
  var raf = window.requestAnimationFrame.bind(window), last = 0, step = 1000 / 30;
  window.requestAnimationFrame = function (cb) {
    return raf(function tick(t) {
      if (t - last >= step - 2) { last = t; cb(t); } else { raf(tick); }
    });
  };
  var audio = [];
  var noop = function () {};
  window.wallpaperRegisterAudioListener = function (cb) { if (typeof cb === 'function') audio.push(cb); };
  window.wallpaperRegisterMediaStatusListener = noop;
  window.wallpaperRegisterMediaPropertiesListener = noop;
  window.wallpaperRegisterMediaThumbnailListener = noop;
  window.wallpaperRegisterMediaPlaybackListener = noop;
  window.wallpaperRegisterMediaTimelineListener = noop;
  window.wallpaperRequestRandomFileForProperty = noop;
  window.chrome.webview.addEventListener('message', function (e) {
    var d = e.data;
    if (d && d.audio) { for (var i = 0; i < audio.length; i++) { try { audio[i](d.audio); } catch (x) {} } }
    if (d && typeof d.paused === 'boolean') {
      var l = window.wallpaperPropertyListener;
      if (l && typeof l.setPaused === 'function') { try { l.setPaused(d.paused); } catch (x) {} }
    }
  });
  window.__mydockApplyProps = function (props) {
    var l = window.wallpaperPropertyListener;
    if (!l) return;
    try { if (typeof l.applyGeneralProperties === 'function') l.applyGeneralProperties({ fps: 30 }); } catch (x) {}
    try { if (typeof l.applyUserProperties === 'function') l.applyUserProperties(props); } catch (x) {}
  };
})();"#;

pub struct WebWall {
    views: Rc<RefCell<Vec<ICoreWebView2Controller>>>,
    paused: Rc<Cell<bool>>,
}

impl WebWall {
    /// Load `page` into each host window (`(hwnd, width, height)`); views appear as WebView2
    /// finishes creating them (asynchronously, through the message loop).
    pub fn new(page: &Path, hosts: &[(HWND, u32, u32)]) -> Self {
        let views: Rc<RefCell<Vec<ICoreWebView2Controller>>> = Rc::new(RefCell::new(Vec::new()));
        let paused = Rc::new(Cell::new(false));
        let Some(dir) = page.parent().map(Path::to_path_buf) else { return Self { views, paused } };
        let file = page.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_else(|| "index.html".into());
        let url = format!("https://{HOST}/{}", encode(&file));
        let props = crate::we::properties_json(page);
        let folder = std::env::var_os("APPDATA").map(|d| std::path::PathBuf::from(d).join("MyDock").join("WebView2")).unwrap_or_default();
        let hosts: Vec<(isize, u32, u32)> = hosts.iter().map(|(h, w, hh)| (h.0 as isize, *w, *hh)).collect();
        let (views2, paused2) = (views.clone(), paused.clone());
        let handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(move |result, env: Option<ICoreWebView2Environment>| {
            result?;
            let Some(env) = env else { return Ok(()) };
            for &(hwnd, w, h) in &hosts {
                let (views, paused) = (views2.clone(), paused2.clone());
                let (dir, url, props) = (dir.clone(), url.clone(), props.clone());
                let done = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(move |result, controller: Option<ICoreWebView2Controller>| {
                    result?;
                    let Some(controller) = controller else { return Ok(()) };
                    unsafe {
                        setup(&controller, HWND(hwnd as *mut _), w, h, &dir, &url, &props)?;
                        let _ = controller.SetIsVisible(!paused.get());
                    }
                    views.borrow_mut().push(controller);
                    Ok(())
                }));
                unsafe {
                    env.CreateCoreWebView2Controller(HWND(hwnd as *mut _), &done)?;
                }
            }
            Ok(())
        }));
        let folder = HSTRING::from(folder.as_os_str());
        if let Err(e) = unsafe { CreateCoreWebView2EnvironmentWithOptions(PCWSTR::null(), &folder, None::<&ICoreWebView2EnvironmentOptions>, &handler) } {
            log!("web wallpaper: WebView2 unavailable: {e}");
        }
        Self { views, paused }
    }

    /// Stop rendering (covered, fullscreen app, battery) or resume.
    pub fn set_paused(&self, paused: bool) {
        if self.paused.replace(paused) == paused {
            return;
        }
        for c in self.views.borrow().iter() {
            unsafe {
                let _ = c.SetIsVisible(!paused);
                if let Ok(w) = c.CoreWebView2() {
                    let _ = w.PostWebMessageAsJson(&HSTRING::from(format!("{{\"paused\":{paused}}}")));
                }
            }
        }
    }

    pub fn paused(&self) -> bool {
        self.paused.get()
    }

    /// Save what the first view shows as a JPEG at `out`; `notify` gets `msg` when done.
    pub fn capture(&self, out: &Path, notify: HWND, msg: u32) {
        let Some(c) = self.views.borrow().first().cloned() else { return };
        if let Some(dir) = out.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        unsafe {
            let Ok(web) = c.CoreWebView2() else { return };
            let stream = match windows::Win32::UI::Shell::SHCreateStreamOnFileEx(
                &HSTRING::from(out.as_os_str()),
                (windows::Win32::System::Com::STGM_CREATE | windows::Win32::System::Com::STGM_WRITE).0,
                0,
                true,
                None,
            ) {
                Ok(s) => s,
                Err(e) => {
                    log!("web capture: {e}");
                    return;
                }
            };
            let keep = stream.clone();
            let notify_raw = notify.0 as isize;
            let done = CapturePreviewCompletedHandler::create(Box::new(move |result| {
                drop(keep);
                if result.is_ok() {
                    let _ = PostMessageW(HWND(notify_raw as *mut _), msg, WPARAM(0), LPARAM(0));
                }
                Ok(())
            }));
            if let Err(e) = web.CapturePreview(COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_JPEG, &stream, &done) {
                log!("web capture failed: {e}");
            }
        }
    }

    /// Hand the current spectrum to the pages' audio listeners.
    pub fn push_audio(&self, spec: &crate::audio::Spectrum) {
        if self.paused.get() {
            return;
        }
        let bins = we_bins(spec);
        let mut json = String::with_capacity(1200);
        json.push_str("{\"audio\":[");
        for (i, v) in bins.iter().chain(bins.iter()).enumerate() {
            if i > 0 {
                json.push(',');
            }
            json.push_str(&format!("{:.3}", v));
        }
        json.push_str("]}");
        let msg = HSTRING::from(json);
        for c in self.views.borrow().iter() {
            unsafe {
                if let Ok(w) = c.CoreWebView2() {
                    let _ = w.PostWebMessageAsJson(&msg);
                }
            }
        }
    }
}

impl Drop for WebWall {
    fn drop(&mut self) {
        for c in self.views.borrow_mut().drain(..) {
            unsafe {
                let _ = c.Close();
            }
        }
    }
}

unsafe fn setup(controller: &ICoreWebView2Controller, host: HWND, w: u32, h: u32, dir: &Path, url: &str, props: &str) -> windows::core::Result<()> {
    controller.SetBounds(RECT { left: 0, top: 0, right: w as i32, bottom: h as i32 })?;
    if let Ok(c2) = controller.cast::<ICoreWebView2Controller2>() {
        let _ = c2.SetDefaultBackgroundColor(COREWEBVIEW2_COLOR { A: 255, R: 0, G: 0, B: 0 });
    }
    let webview = controller.CoreWebView2()?;
    if let Ok(settings) = webview.Settings() {
        let _ = settings.SetAreDefaultContextMenusEnabled(false);
        let _ = settings.SetAreDevToolsEnabled(false);
        let _ = settings.SetIsStatusBarEnabled(false);
        let _ = settings.SetIsZoomControlEnabled(false);
    }
    // A wallpaper is silent (its visualiser reacts to what the user plays instead).
    if let Ok(w8) = webview.cast::<ICoreWebView2_8>() {
        let _ = w8.SetIsMuted(true);
    }
    let w3: ICoreWebView2_3 = webview.cast()?;
    w3.SetVirtualHostNameToFolderMapping(&HSTRING::from(HOST), &HSTRING::from(dir.as_os_str()), COREWEBVIEW2_HOST_RESOURCE_ACCESS_KIND_ALLOW)?;
    webview.AddScriptToExecuteOnDocumentCreated(&HSTRING::from(SHIM), None)?;
    // After load: the user properties with the project's defaults, like Wallpaper Engine.
    let apply = HSTRING::from(format!("window.__mydockApplyProps && window.__mydockApplyProps({props});"));
    let host_raw = host.0 as isize;
    let handler = NavigationCompletedEventHandler::create(Box::new(move |sender: Option<ICoreWebView2>, _args| {
        if let Some(w) = sender {
            unsafe {
                let _ = w.ExecuteScript(&apply, None);
                let _ = PostMessageW(HWND(host_raw as *mut _), WM_WEB_LOADED, WPARAM(0), LPARAM(0));
            }
        }
        Ok(())
    }));
    let mut token = Default::default();
    webview.add_NavigationCompleted(&handler, &mut token)?;
    webview.Navigate(&HSTRING::from(url))?;
    Ok(())
}

/// Our 24 log-spaced bands → Wallpaper Engine's 64 per channel (low → high, 0..1).
fn we_bins(spec: &crate::audio::Spectrum) -> [f32; 64] {
    let src = &spec.bands;
    let n = src.len();
    let mut out = [0f32; 64];
    for (i, v) in out.iter_mut().enumerate() {
        let x = i as f32 / 63.0 * (n - 1) as f32;
        let (a, t) = (x.floor() as usize, x.fract());
        let b = (a + 1).min(n - 1);
        *v = (src[a] * (1.0 - t) + src[b] * t).clamp(0.0, 1.0);
    }
    out
}

/// Percent-encode a file name for the URL path.
fn encode(name: &str) -> String {
    let mut out = String::new();
    for b in name.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}
