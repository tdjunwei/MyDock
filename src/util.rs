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
