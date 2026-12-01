//! Wallpaper Engine library: the wallpapers the user downloaded from the Steam Workshop
//! (`<library>\steamapps\workshop\content\431960\<id>\project.json`) and their own projects
//! (`...\common\wallpaper_engine\projects\myprojects`).
//!
//! MyDock plays two of Wallpaper Engine's types itself: `video` (an mp4 → the video wallpaper)
//! and `web` (an HTML page → WebView2, with Wallpaper Engine's audio / property API). `scene`
//! wallpapers use Wallpaper Engine's own renderer; for those MyDock shows the preview image.

use std::path::{Path, PathBuf};

use serde_json::Value;
use windows::core::w;
use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_SZ};

/// Wallpaper Engine's Steam app id.
const APP_ID: &str = "431960";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Video,
    Web,
    Scene,
    Other,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Kind::Video => crate::i18n::tr("视频"),
            Kind::Web => crate::i18n::tr("网页"),
            Kind::Scene => crate::i18n::tr("场景 · 静态"),
            Kind::Other => crate::i18n::tr("其他 · 静态预览"),
        }
    }

    /// MyDock plays it (not just its preview).
    pub fn animated(self) -> bool {
        matches!(self, Kind::Video | Kind::Web)
    }
}

#[derive(Clone, Debug)]
pub struct Item {
    pub title: String,
    pub kind: Kind,
    /// The project folder.
    pub dir: PathBuf,
    /// The project's main file (mp4 / index.html / scene.json).
    pub file: Option<PathBuf>,
    pub preview: Option<PathBuf>,
}

impl Item {
    /// What MyDock sets as wallpaper: the video or page itself; for a scene its full-size
    /// still (once made), else the preview image.
    pub fn wallpaper_path(&self) -> Option<PathBuf> {
        match self.kind {
            Kind::Video | Kind::Web => self.file.clone().filter(|f| f.is_file()),
            Kind::Scene => crate::we_scene::cached(&self.dir).or_else(|| self.preview.clone().filter(|f| f.is_file())),
            Kind::Other => self.preview.clone().filter(|f| f.is_file()),
        }
    }
}

/// Every Wallpaper Engine wallpaper on this PC, sorted: playable first, then by title.
pub fn scan() -> Vec<Item> {
    let mut out = Vec::new();
    for lib in steam_libraries() {
        let apps = lib.join("steamapps");
        for root in [apps.join("workshop").join("content").join(APP_ID), apps.join("common").join("wallpaper_engine").join("projects").join("myprojects")] {
            let Ok(entries) = std::fs::read_dir(&root) else { continue };
            for e in entries.flatten() {
                if let Some(item) = read_project(&e.path()) {
                    out.push(item);
                }
            }
        }
    }
    out.sort_by(|a, b| b.kind.animated().cmp(&a.kind.animated()).then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase())));
    out
}

fn read_project(dir: &Path) -> Option<Item> {
    let text = std::fs::read_to_string(dir.join("project.json")).ok()?;
    let json: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    let kind = match json.get("type").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase().as_str() {
        "video" => Kind::Video,
        "web" => Kind::Web,
        "scene" => Kind::Scene,
        _ => Kind::Other,
    };
    let title = json.get("title").and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty()).map(str::to_string).unwrap_or_else(|| dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
    let file = json.get("file").and_then(Value::as_str).map(|f| dir.join(f));
    let preview = json.get("preview").and_then(Value::as_str).map(|p| dir.join(p)).filter(|p| p.is_file());
    Some(Item { title, kind, dir: dir.to_path_buf(), file, preview })
}

/// The user's settings for a web wallpaper as Wallpaper Engine hands them to the page
/// (`general.properties` of its project.json: `{ key: { value, ... } }`), or `{}`.
pub fn properties_json(page: &Path) -> String {
    let props = page
        .parent()
        .and_then(|dir| std::fs::read_to_string(dir.join("project.json")).ok())
        .and_then(|t| serde_json::from_str::<Value>(t.trim_start_matches('\u{feff}')).ok())
        .and_then(|j| j.get("general").and_then(|g| g.get("properties")).cloned());
    match props {
        Some(p @ Value::Object(_)) => p.to_string(),
        _ => "{}".into(),
    }
}

/// The preview image of the project a wallpaper file belongs to (for brightness etc.).
pub fn preview_of(file: &Path) -> Option<PathBuf> {
    let dir = file.parent()?;
    let text = std::fs::read_to_string(dir.join("project.json")).ok()?;
    let json: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    json.get("preview").and_then(Value::as_str).map(|p| dir.join(p)).filter(|p| p.is_file())
}

/// Steam library folders: Steam's own folder plus those in libraryfolders.vdf.
fn steam_libraries() -> Vec<PathBuf> {
    let mut libs: Vec<PathBuf> = Vec::new();
    let Some(steam) = steam_path() else { return libs };
    libs.push(steam.clone());
    if let Ok(vdf) = std::fs::read_to_string(steam.join("steamapps").join("libraryfolders.vdf")) {
        for line in vdf.lines() {
            let t = line.trim();
            if !t.starts_with("\"path\"") {
                continue;
            }
            // "path"		"D:\\SteamLibrary"
            let parts: Vec<&str> = t.split('"').collect();
            if let Some(p) = parts.get(3) {
                libs.push(PathBuf::from(p.replace("\\\\", "\\")));
            }
        }
    }
    let mut seen = Vec::new();
    libs.retain(|l| {
        let key = l.to_string_lossy().to_lowercase().replace('/', "\\");
        let new = !seen.contains(&key);
        seen.push(key);
        new
    });
    libs
}

fn steam_path() -> Option<PathBuf> {
    let mut buf = [0u16; 520];
    let mut len = (buf.len() * 2) as u32;
    unsafe {
        RegGetValueW(HKEY_CURRENT_USER, w!("Software\\Valve\\Steam"), w!("SteamPath"), RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr() as *mut _), Some(&mut len)).ok().ok()?;
    }
    let n = buf.iter().position(|&c| c == 0).unwrap_or(0);
    Some(PathBuf::from(String::from_utf16_lossy(&buf[..n]).replace('/', "\\")))
}

/// Whether `path` is a web wallpaper page.
pub fn is_web(path: &Path) -> bool {
    path.extension().is_some_and(|e| e.eq_ignore_ascii_case("html") || e.eq_ignore_ascii_case("htm"))
}
