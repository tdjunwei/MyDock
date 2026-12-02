//! UI language: English, Simplified or Traditional Chinese.
//!
//! The code is written with the Simplified Chinese text; [`tr`] looks it up in
//! assets/lang.json for the other two. The default follows the Windows display language
//! (Chinese regions pick their script, anything else gets English); the user can override it
//! in the settings.

use std::collections::HashMap;
use std::fmt::Display;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::OnceLock;

use windows::core::HSTRING;

const TABLE: &str = include_str!("../assets/lang.json");

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Lang {
    En = 0,
    Hans = 1,
    Hant = 2,
}

static CURRENT: AtomicU8 = AtomicU8::new(Lang::En as u8);

/// The choices offered in the settings, as stored in the config ("" = follow Windows).
pub const CHOICES: [(&str, &str); 4] = [("", "跟随系统"), ("en", "English"), ("zh-Hans", "简体中文"), ("zh-Hant", "繁體中文")];

/// Apply the configured choice ("", "en", "zh-Hans", "zh-Hant").
pub fn set(choice: &str) {
    let lang = match choice {
        "en" => Lang::En,
        "zh-Hans" => Lang::Hans,
        "zh-Hant" => Lang::Hant,
        _ => system(),
    };
    CURRENT.store(lang as u8, Ordering::Relaxed);
}

pub fn current() -> Lang {
    match CURRENT.load(Ordering::Relaxed) {
        1 => Lang::Hans,
        2 => Lang::Hant,
        _ => Lang::En,
    }
}

/// BCP-47 tag of the current language (for the settings page).
pub fn tag() -> &'static str {
    match current() {
        Lang::En => "en",
        Lang::Hans => "zh-Hans",
        Lang::Hant => "zh-Hant",
    }
}

/// DirectWrite locale for text: picks the CJK fallback font (Microsoft JhengHei for
/// Traditional, YaHei otherwise — app names are often Chinese even in English).
pub fn font_locale() -> windows::core::PCWSTR {
    match current() {
        Lang::Hant => windows::core::w!("zh-TW"),
        _ => windows::core::w!("zh-CN"),
    }
}

/// The Windows display language, reduced to what we have.
fn system() -> Lang {
    let id = unsafe { windows::Win32::Globalization::GetUserDefaultUILanguage() };
    from_langid(id)
}

fn from_langid(id: u16) -> Lang {
    const LANG_CHINESE: u16 = 0x04;
    if id & 0x3FF != LANG_CHINESE {
        return Lang::En;
    }
    match id >> 10 {
        // Taiwan, Hong Kong, Macao (and zh-Hant itself, 0x7C04).
        0x01 | 0x03 | 0x05 | 0x1F => Lang::Hant,
        _ => Lang::Hans,
    }
}

/// Simplified Chinese text → [English, Traditional].
fn table() -> &'static HashMap<String, [String; 2]> {
    static T: OnceLock<HashMap<String, [String; 2]>> = OnceLock::new();
    T.get_or_init(|| {
        let raw: HashMap<String, serde_json::Value> = serde_json::from_str(TABLE).unwrap_or_default();
        raw.into_iter()
            .filter_map(|(k, v)| {
                let a = v.as_array()?;
                Some((k, [a.first()?.as_str()?.to_string(), a.get(1)?.as_str()?.to_string()]))
            })
            .collect()
    })
}

/// The table as JSON for the settings page.
pub fn table_json() -> &'static str {
    TABLE
}

/// `zh` (Simplified Chinese source text) in the current language. Unknown text is returned
/// as is.
pub fn tr(zh: &'static str) -> &'static str {
    let i = match current() {
        Lang::Hans => return zh,
        Lang::En => 0,
        Lang::Hant => 1,
    };
    table().get(zh).map(|v| v[i].as_str()).unwrap_or(zh)
}

/// [`tr`] as a wide string, for Win32 menus.
pub fn h(zh: &'static str) -> HSTRING {
    HSTRING::from(tr(zh))
}

/// Fill the `{}` placeholders of a translated template in order.
pub fn fill(template: &str, args: &[&dyn Display]) -> String {
    let mut out = String::with_capacity(template.len() + 16);
    let mut args = args.iter();
    let mut rest = template;
    while let Some(at) = rest.find("{}") {
        out.push_str(&rest[..at]);
        if let Some(a) = args.next() {
            out.push_str(&a.to_string());
        }
        rest = &rest[at + 2..];
    }
    out.push_str(rest);
    out
}

/// "12月1日  星期二" / "Tue, Dec 1" for the clock widget. `dow` 0 = Sunday.
pub fn clock_date(month: u16, day: u16, dow: u16) -> String {
    const ZH: [&str; 7] = ["星期日", "星期一", "星期二", "星期三", "星期四", "星期五", "星期六"];
    const EN: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
    let d = dow as usize % 7;
    match current() {
        Lang::En => format!("{}, {} {}", EN[d], month_name(month, true), day),
        _ => format!("{month}月{day}日  {}", ZH[d]),
    }
}

/// The menu bar clock: "12月2日 周三 12:45" / "Wed Dec 2  12:45". `dow` 0 = Sunday.
pub fn menubar_clock(month: u16, day: u16, dow: u16, hour: u16, minute: u16) -> String {
    const HANS: [&str; 7] = ["周日", "周一", "周二", "周三", "周四", "周五", "周六"];
    const HANT: [&str; 7] = ["週日", "週一", "週二", "週三", "週四", "週五", "週六"];
    const EN: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    let d = dow as usize % 7;
    match current() {
        Lang::En => format!("{} {} {}  {hour}:{minute:02}", EN[d], month_name(month, true), day),
        Lang::Hans => format!("{month}月{day}日 {}  {hour}:{minute:02}", HANS[d]),
        Lang::Hant => format!("{month}月{day}日 {}  {hour}:{minute:02}", HANT[d]),
    }
}

/// "2026年12月" / "December 2026" for the calendar header.
pub fn month_title(year: u16, month: u16) -> String {
    match current() {
        Lang::En => format!("{} {year}", month_name(month, false)),
        _ => format!("{year}年{month}月"),
    }
}

/// Calendar column heads, Sunday first.
pub fn weekday_heads() -> [&'static str; 7] {
    match current() {
        Lang::En => ["S", "M", "T", "W", "T", "F", "S"],
        _ => ["日", "一", "二", "三", "四", "五", "六"],
    }
}

fn month_name(m: u16, short: bool) -> &'static str {
    const FULL: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
    const SHORT: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let i = (m as usize).clamp(1, 12) - 1;
    if short {
        SHORT[i]
    } else {
        FULL[i]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn langids() {
        assert_eq!(from_langid(0x0804), Lang::Hans);
        assert_eq!(from_langid(0x1004), Lang::Hans);
        assert_eq!(from_langid(0x0404), Lang::Hant);
        assert_eq!(from_langid(0x0C04), Lang::Hant);
        assert_eq!(from_langid(0x1404), Lang::Hant);
        assert_eq!(from_langid(0x0409), Lang::En);
        assert_eq!(from_langid(0x0411), Lang::En);
    }

    #[test]
    fn table_parses() {
        assert!(table().len() > 100);
        assert_eq!(fill("Screen {} ({})", &[&2, &"right"]), "Screen 2 (right)");
    }

    /// Every Simplified Chinese literal in the sources wrapped in tr()/h() has an entry.
    #[test]
    fn all_wrapped_text_is_translated() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut missing = Vec::new();
        let mut stack = vec![dir];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(d).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                    continue;
                }
                let src = std::fs::read_to_string(&p).unwrap();
                for start in ["tr(\"", "h(\""] {
                    for (at, _) in src.match_indices(start) {
                        let rest = &src[at + start.len()..];
                        let Some(end) = rest.find("\")") else { continue };
                        let key = rest[..end].replace("\\u{203A}", "\u{203A}").replace("\\u{2039}", "\u{2039}");
                        if key.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)) && !table().contains_key(&key) {
                            missing.push(format!("{}: {key}", p.display()));
                        }
                    }
                }
            }
        }
        assert!(missing.is_empty(), "missing translations:\n{}", missing.join("\n"));
    }
}
