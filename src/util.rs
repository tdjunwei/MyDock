use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;

/// Null-terminated UTF-16 string.
pub fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(Some(0)).collect()
}

/// Debug-only logging (release builds have no console).
macro_rules! log {
    ($($t:tt)*) => {{
        #[cfg(debug_assertions)]
        eprintln!("[mydock] {}", format!($($t)*));
        #[cfg(not(debug_assertions))]
        let _ = format_args!($($t)*);
    }};
}
pub(crate) use log;

/// A low-level (WH_MOUSE_LL / WH_KEYBOARD_LL) hook on a thread of its own.
///
/// Windows silently and permanently removes a low-level hook whose thread doesn't answer in
/// time. On the UI thread any busy moment (building a wallpaper, scanning apps) would do that,
/// so the hook gets a thread that does nothing but pump messages. Dropping it unhooks.
pub struct HookThread {
    thread: u32,
}

impl HookThread {
    pub fn start(kind: windows::Win32::UI::WindowsAndMessaging::WINDOWS_HOOK_ID, proc: windows::Win32::UI::WindowsAndMessaging::HOOKPROC) -> Self {
        use windows::Win32::UI::WindowsAndMessaging::*;
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || unsafe {
            let module: windows::Win32::Foundation::HINSTANCE = windows::Win32::System::LibraryLoader::GetModuleHandleW(None).map(Into::into).unwrap_or_default();
            let hook = SetWindowsHookExW(kind, proc, module, 0).ok();
            let _ = tx.send(windows::Win32::System::Threading::GetCurrentThreadId());
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, windows::Win32::Foundation::HWND::default(), 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            if let Some(h) = hook {
                let _ = UnhookWindowsHookEx(h);
            }
        });
        Self { thread: rx.recv().unwrap_or(0) }
    }
}

impl Drop for HookThread {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::PostThreadMessageW(self.thread, windows::Win32::UI::WindowsAndMessaging::WM_QUIT, windows::Win32::Foundation::WPARAM(0), windows::Win32::Foundation::LPARAM(0));
        }
    }
}

/// Cubic ease-out of `x` (0..1).
pub fn ease_out(x: f32) -> f32 {
    1.0 - (1.0 - x.clamp(0.0, 1.0)).powi(3)
}
