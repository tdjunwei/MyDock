//! Video wallpaper: Media Foundation's Media Engine decodes (hardware) into a swap chain that
//! DirectComposition presents directly ("windowless swapchain mode") — no per-frame work on our
//! side, so a playing wallpaper costs almost no CPU. Always muted and looping.

use std::path::Path;
use std::sync::Once;

use windows::core::{implement, Interface, Result, BSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

use crate::gfx::Gfx;
use crate::util::log;

/// Posted to the notify window when the video's size is known (attach the swap chain).
pub const WM_VIDEO_READY: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 50;

/// File extensions treated as video wallpapers.
pub fn is_video(path: &Path) -> bool {
    let ext = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    matches!(ext.as_str(), "mp4" | "m4v" | "mkv" | "webm" | "mov" | "avi" | "wmv")
}

#[implement(IMFMediaEngineNotify)]
struct Notify {
    hwnd: isize,
}

impl IMFMediaEngineNotify_Impl for Notify_Impl {
    fn EventNotify(&self, event: u32, param1: usize, param2: u32) -> Result<()> {
        let event = MF_MEDIA_ENGINE_EVENT(event as i32);
        if event == MF_MEDIA_ENGINE_EVENT_LOADEDMETADATA || event == MF_MEDIA_ENGINE_EVENT_FORMATCHANGE {
            unsafe {
                let _ = PostMessageW(HWND(self.hwnd as *mut _), WM_VIDEO_READY, WPARAM(0), LPARAM(0));
            }
        } else if event == MF_MEDIA_ENGINE_EVENT_ERROR {
            log!("video wallpaper error: {param1} {param2:#x}");
        }
        Ok(())
    }
}

pub struct Video {
    engine: IMFMediaEngine,
    _manager: IMFDXGIDeviceManager,
    playing: bool,
}

impl Video {
    /// Start loading `path`; `notify` receives WM_VIDEO_READY once it can be attached.
    pub fn new(gfx: &Gfx, path: &Path, notify: HWND) -> Result<Self> {
        static STARTUP: Once = Once::new();
        STARTUP.call_once(|| unsafe {
            let _ = MFStartup(MF_VERSION, MFSTARTUP_FULL);
        });
        unsafe {
            let mut token = 0u32;
            let mut manager = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.ok_or_else(|| windows::core::Error::from(E_FAIL))?;
            manager.ResetDevice(&gfx.d3d, token)?;

            let mut attrs = None;
            MFCreateAttributes(&mut attrs, 3)?;
            let attrs = attrs.ok_or_else(|| windows::core::Error::from(E_FAIL))?;
            let notify: IMFMediaEngineNotify = Notify { hwnd: notify.0 as isize }.into();
            attrs.SetUnknown(&MF_MEDIA_ENGINE_DXGI_MANAGER, &manager)?;
            attrs.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &notify)?;
            attrs.SetUINT32(&MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM.0 as u32)?;

            let factory: IMFMediaEngineClassFactory = CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER)?;
            let engine = factory.CreateInstance(0, &attrs)?;
            engine.SetMuted(true)?;
            engine.SetLoop(true)?;
            engine.SetAutoPlay(true)?;
            engine.SetSource(&BSTR::from(path.to_string_lossy().as_ref()))?;
            Ok(Self { engine, _manager: manager, playing: true })
        }
    }

    /// The swap chain to present (after WM_VIDEO_READY), rendered at `w`×`h` and cropped so
    /// the video covers that area without distortion.
    pub fn swapchain(&self, w: u32, h: u32) -> Result<HANDLE> {
        unsafe {
            let ex: IMFMediaEngineEx = self.engine.cast()?;
            ex.EnableWindowlessSwapchainMode(true)?;
            let (mut vw, mut vh) = (0u32, 0u32);
            self.engine.GetNativeVideoSize(Some(&mut vw), Some(&mut vh))?;
            let mut src = MFVideoNormalizedRect { left: 0.0, top: 0.0, right: 1.0, bottom: 1.0 };
            if vw > 0 && vh > 0 {
                let screen = w as f32 / h as f32;
                let video = vw as f32 / vh as f32;
                if video > screen {
                    let keep = screen / video;
                    src.left = (1.0 - keep) / 2.0;
                    src.right = 1.0 - src.left;
                } else {
                    let keep = video / screen;
                    src.top = (1.0 - keep) / 2.0;
                    src.bottom = 1.0 - src.top;
                }
            }
            let dst = RECT { left: 0, top: 0, right: w as i32, bottom: h as i32 };
            ex.UpdateVideoStream(Some(&src), Some(&dst), None)?;
            ex.GetVideoSwapchainHandle()
        }
    }

    pub fn set_paused(&mut self, paused: bool) {
        if paused == !self.playing {
            return;
        }
        self.playing = !paused;
        unsafe {
            let _ = if paused { self.engine.Pause() } else { self.engine.Play() };
        }
    }
}

impl Drop for Video {
    fn drop(&mut self) {
        unsafe {
            let _ = self.engine.Shutdown();
        }
    }
}
