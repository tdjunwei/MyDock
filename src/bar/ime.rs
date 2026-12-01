//! Input method indicator ("中" / "英", or the layout's language like "EN").
//!
//! The foreground window's keyboard layout gives the language; for Chinese IMEs the
//! conversion mode (asked from the window's default IME window, which works across processes
//! for both IMM and most TSF input methods) tells native ("中") from alphanumeric ("英").

use windows::Win32::Foundation::*;
use windows::Win32::Globalization::{GetLocaleInfoW, LOCALE_SISO639LANGNAME};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::Input::Ime::ImmGetDefaultIMEWnd;
use windows::Win32::UI::Input::KeyboardAndMouse::GetKeyboardLayout;
use windows::Win32::UI::WindowsAndMessaging::*;

const WM_IME_CONTROL: u32 = 0x0283;
const IMC_GETCONVERSIONMODE: usize = 0x0001;
const IMC_GETOPENSTATUS: usize = 0x0005;
const IME_CMODE_NATIVE: isize = 0x0001;
const LANG_CHINESE: u16 = 0x04;
const LANG_JAPANESE: u16 = 0x11;
const LANG_KOREAN: u16 = 0x12;

/// The indicator text for the current foreground window, or None if the foreground window is
/// one of ours (keep showing the previous state).
pub fn state() -> Option<String> {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.0.is_null() {
            return None;
        }
        let mut pid = 0u32;
        let thread = GetWindowThreadProcessId(fg, Some(&mut pid));
        if pid == GetCurrentProcessId() {
            return None;
        }
        let hkl = GetKeyboardLayout(thread);
        let lang = (hkl.0 as usize & 0xFFFF) as u16;
        let primary = lang & 0x3FF;
        if matches!(primary, LANG_CHINESE | LANG_JAPANESE | LANG_KOREAN) {
            let native = ime_native(fg).unwrap_or(true);
            return Some(match primary {
                LANG_CHINESE => if native { "中" } else { "英" },
                LANG_JAPANESE => if native { "あ" } else { "A" },
                _ => if native { "한" } else { "A" },
            }
            .to_string());
        }
        Some(language_code(lang))
    }
}

/// Whether the IME of `hwnd` is on and in native (e.g. Chinese) mode.
fn ime_native(hwnd: HWND) -> Option<bool> {
    unsafe {
        let ime = ImmGetDefaultIMEWnd(hwnd);
        if ime.0.is_null() {
            return None;
        }
        let ask = |what: usize| -> Option<isize> {
            let mut out = 0usize;
            let ok = SendMessageTimeoutW(ime, WM_IME_CONTROL, WPARAM(what), LPARAM(0), SMTO_ABORTIFHUNG, 100, Some(&mut out));
            (ok.0 != 0).then_some(out as isize)
        };
        if ask(IMC_GETOPENSTATUS)? == 0 {
            return Some(false);
        }
        Some(ask(IMC_GETCONVERSIONMODE)? & IME_CMODE_NATIVE != 0)
    }
}

/// Two-letter language code of a layout ("EN", "DE", …).
fn language_code(lang: u16) -> String {
    let mut buf = [0u16; 9];
    let n = unsafe { GetLocaleInfoW(lang as u32, LOCALE_SISO639LANGNAME, Some(&mut buf)) };
    if n > 1 {
        String::from_utf16_lossy(&buf[..n as usize - 1]).to_uppercase()
    } else {
        "EN".to_string()
    }
}
