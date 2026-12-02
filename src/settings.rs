//! The settings window: an HTML page (assets/settings.html) in WebView2 on a system acrylic
//! backdrop. It exists only while open, so it costs nothing otherwise.
//!
//! The page never changes anything itself. It posts commands — mostly the same command ids the
//! right-click menu uses — and the app runs them through the same handlers, then sends the page
//! the new state. So the menu and the window always agree.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;

use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{take_pwstr, CreateCoreWebView2ControllerCompletedHandler, CreateCoreWebView2EnvironmentCompletedHandler, WebMessageReceivedEventHandler};
use windows::core::{w, Interface, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::{DwmExtendFrameIntoClientArea, DwmSetWindowAttribute, DWMWINDOWATTRIBUTE};
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::util::log;

const CLASS: PCWSTR = w!("MyDock.Settings");
const PAGE: &str = include_str!("../assets/settings.html");
/// The app's logo, shown in the page's sidebar and About.
const LOGO: &[u8] = include_bytes!("../assets/mydock_256.png");

/// Standard base64 (for the logo's data URL).
fn base64(bytes: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (chunk[0] as u32) << 16 | (*chunk.get(1).unwrap_or(&0) as u32) << 8 | *chunk.get(2).unwrap_or(&0) as u32;
        for k in 0..4 {
            if k <= chunk.len() {
                out.push(A[(n >> (18 - 6 * k) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}
const W: f32 = 920.0;
const H: f32 = 660.0;

/// Posted to the app's host window when the page sent something (see [`take_messages`]).
pub const WM_SETTINGS_MSG: u32 = WM_APP + 36;

thread_local! {
    static WINDOW: Cell<HWND> = const { Cell::new(HWND(std::ptr::null_mut())) };
    static HOST: Cell<HWND> = const { Cell::new(HWND(std::ptr::null_mut())) };
    static CONTROLLER: RefCell<Option<ICoreWebView2Controller>> = const { RefCell::new(None) };
    static INBOX: RefCell<VecDeque<String>> = const { RefCell::new(VecDeque::new()) };
    static SCALE: Cell<f32> = const { Cell::new(1.0) };
    /// The page to show next time the state is sent ("widgets", "widgets:<id>"), once.
    static TAB: RefCell<String> = const { RefCell::new(String::new()) };
}

/// The UI language changed: the window title follows.
pub fn retitle() {
    let hwnd = WINDOW.with(|w| w.get());
    if !hwnd.0.is_null() {
        unsafe {
            let _ = SetWindowTextW(hwnd, &crate::i18n::h("MyDock 设置"));
        }
    }
}

/// Show this page (and widget) the next time the window gets its state.
pub fn show_tab(tab: &str) {
    TAB.with(|t| *t.borrow_mut() = tab.to_string());
}

/// The page asked for with `show_tab` (empty when none), once.
pub fn take_tab() -> String {
    TAB.with(|t| std::mem::take(&mut *t.borrow_mut()))
}

pub fn is_open() -> bool {
    WINDOW.with(|w| !w.get().0.is_null())
}

/// Open (or bring forward) the settings window, centered on `monitor`. Messages from the page
/// are announced to `host` with [`WM_SETTINGS_MSG`].
pub fn open(hinstance: HINSTANCE, host: HWND, monitor: RECT, scale: f32, icon: HICON) {
    unsafe {
        let existing = WINDOW.with(|w| w.get());
        if !existing.0.is_null() {
            if IsIconic(existing).as_bool() {
                let _ = ShowWindow(existing, SW_RESTORE);
            }
            let _ = SetForegroundWindow(existing);
            return;
        }
        HOST.with(|h| h.set(host));
        SCALE.with(|c| c.set(scale));
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinstance,
            lpszClassName: CLASS,
            hIcon: icon,
            hCursor: LoadCursorW(HINSTANCE::default(), IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let (w, h) = ((W * scale).round() as i32, (H * scale).round() as i32);
        let left = monitor.left + ((monitor.right - monitor.left) - w) / 2;
        let top = monitor.top + ((monitor.bottom - monitor.top) - h) / 2;
        let Ok(hwnd) = CreateWindowExW(WINDOW_EX_STYLE(0), CLASS, &crate::i18n::h("MyDock 设置"), WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN, left, top, w, h, HWND::default(), HMENU::default(), hinstance, None) else {
            return;
        };
        WINDOW.with(|c| c.set(hwnd));
        // Dark title bar + system acrylic behind the whole window (the page is transparent).
        let on: i32 = 1;
        let _ = DwmSetWindowAttribute(hwnd, DWMWINDOWATTRIBUTE(20), &on as *const _ as *const _, 4);
        // Title bar in the page's colors instead of the Windows accent color.
        let caption: u32 = 0x0024_1A1F; // COLORREF 0x00BBGGRR
        let _ = DwmSetWindowAttribute(hwnd, DWMWINDOWATTRIBUTE(35), &caption as *const _ as *const _, 4);
        let caption_text: u32 = 0x00F0_F0F0;
        let _ = DwmSetWindowAttribute(hwnd, DWMWINDOWATTRIBUTE(36), &caption_text as *const _ as *const _, 4);
        let backdrop: i32 = 3; // DWMSBT_TRANSIENTWINDOW (acrylic)
        let _ = DwmSetWindowAttribute(hwnd, DWMWINDOWATTRIBUTE(38), &backdrop as *const _ as *const _, 4);
        let margins = MARGINS { cxLeftWidth: -1, cxRightWidth: -1, cyTopHeight: -1, cyBottomHeight: -1 };
        let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        create_webview(hwnd);
    }
}

/// Messages the page sent since the last call (JSON strings).
pub fn take_messages() -> Vec<String> {
    INBOX.with(|q| q.borrow_mut().drain(..).collect())
}

/// Send the page the current state (JSON).
pub fn push_state(json: &str) {
    CONTROLLER.with(|c| {
        if let Some(c) = c.borrow().as_ref() {
            unsafe {
                if let Ok(w) = c.CoreWebView2() {
                    let _ = w.PostWebMessageAsJson(&HSTRING::from(json));
                }
            }
        }
    });
}

fn create_webview(hwnd: HWND) {
    let folder = std::env::var_os("APPDATA").map(|d| std::path::PathBuf::from(d).join("MyDock").join("WebView2")).unwrap_or_default();
    let folder = HSTRING::from(folder.as_os_str());
    let hwnd_raw = hwnd.0 as isize;
    let handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(move |result, env: Option<ICoreWebView2Environment>| {
        result?;
        let Some(env) = env else { return Ok(()) };
        let hwnd = HWND(hwnd_raw as *mut _);
        let done = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(move |result, controller: Option<ICoreWebView2Controller>| {
            result?;
            let Some(controller) = controller else { return Ok(()) };
            // Closed before WebView2 came up.
            if WINDOW.with(|w| w.get()) != hwnd {
                unsafe {
                    let _ = controller.Close();
                }
                return Ok(());
            }
            unsafe {
                let mut r = RECT::default();
                let _ = GetClientRect(hwnd, &mut r);
                let _ = controller.SetBounds(r);
                if let Ok(c2) = controller.cast::<ICoreWebView2Controller2>() {
                    let _ = c2.SetDefaultBackgroundColor(COREWEBVIEW2_COLOR { A: 0, R: 0, G: 0, B: 0 });
                }
                let webview = controller.CoreWebView2()?;
                if let Ok(settings) = webview.Settings() {
                    let _ = settings.SetAreDefaultContextMenusEnabled(false);
                    let _ = settings.SetAreDevToolsEnabled(false);
                    let _ = settings.SetIsStatusBarEnabled(false);
                    let _ = settings.SetIsZoomControlEnabled(false);
                }
                let received = WebMessageReceivedEventHandler::create(Box::new(|_sender, args: Option<ICoreWebView2WebMessageReceivedEventArgs>| {
                    if let Some(args) = args {
                        let mut text = PWSTR::null();
                        if args.TryGetWebMessageAsString(&mut text).is_ok() {
                            let msg = take_pwstr(text);
                            INBOX.with(|q| q.borrow_mut().push_back(msg));
                            let host = HOST.with(|h| h.get());
                            let _ = PostMessageW(host, WM_SETTINGS_MSG, WPARAM(0), LPARAM(0));
                        }
                    }
                    Ok(())
                }));
                let mut token = Default::default();
                webview.add_WebMessageReceived(&received, &mut token)?;
                // The page translates itself with the same table as the rest of the app.
                let page = PAGE.replace("/*LANG_TABLE*/null", crate::i18n::table_json()).replace("__LOGO__", &format!("data:image/png;base64,{}", base64(LOGO)));
                webview.NavigateToString(&HSTRING::from(page))?;
                let _ = controller.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC);
            }
            CONTROLLER.with(|c| *c.borrow_mut() = Some(controller));
            Ok(())
        }));
        unsafe { env.CreateCoreWebView2Controller(hwnd, &done) }
    }));
    if let Err(e) = unsafe { CreateCoreWebView2EnvironmentWithOptions(PCWSTR::null(), &folder, None::<&ICoreWebView2EnvironmentOptions>, &handler) } {
        log!("settings: WebView2 unavailable: {e}");
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_SIZE => {
            CONTROLLER.with(|c| {
                if let Some(c) = c.borrow().as_ref() {
                    let mut r = RECT::default();
                    let _ = GetClientRect(hwnd, &mut r);
                    let _ = c.SetBounds(r);
                }
            });
            LRESULT(0)
        }
        WM_GETMINMAXINFO => {
            let s = SCALE.with(|c| c.get());
            if let Some(info) = (lp.0 as *mut MINMAXINFO).as_mut() {
                info.ptMinTrackSize = POINT { x: (760.0 * s) as i32, y: (520.0 * s) as i32 };
            }
            LRESULT(0)
        }
        WM_ACTIVATE => {
            // Keyboard focus to the page when the window is activated.
            if (wp.0 & 0xFFFF) != 0 {
                CONTROLLER.with(|c| {
                    if let Some(c) = c.borrow().as_ref() {
                        let _ = c.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC);
                    }
                });
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            // Free the page (and its memory) right away.
            if let Some(c) = CONTROLLER.with(|c| c.borrow_mut().take()) {
                let _ = c.Close();
            }
            WINDOW.with(|w| w.set(HWND(std::ptr::null_mut())));
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn base64_matches_the_standard() {
        assert_eq!(super::base64(b""), "");
        assert_eq!(super::base64(b"f"), "Zg==");
        assert_eq!(super::base64(b"fo"), "Zm8=");
        assert_eq!(super::base64(b"foo"), "Zm9v");
        assert_eq!(super::base64(b"foobar"), "Zm9vYmFy");
    }
}
