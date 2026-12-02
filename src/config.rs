use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BarStyle {
    /// iOS-style liquid glass: see-through, specular rim, adjustable transparency.
    Glass,
    Acrylic,
    Blur,
    Transparent,
    /// No capsules or border: the bar's upper half is clear, the lower half fades in from the
    /// screen edge (blur + shade, strongest at the bottom). The default.
    #[default]
    Gradient,
}

impl BarStyle {
    pub const ALL: [(BarStyle, &'static str); 5] = [
        (BarStyle::Glass, "液态玻璃 (Liquid Glass)"),
        (BarStyle::Gradient, "渐变（无边框）"),
        (BarStyle::Acrylic, "深色亚克力"),
        (BarStyle::Blur, "模糊"),
        (BarStyle::Transparent, "全透明"),
    ];
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct BarConfig {
    pub enabled: bool,
    pub style: BarStyle,
    /// macOS-style icon magnification on hover.
    pub magnify: bool,
    /// Maximum icon scale while magnifying.
    pub magnify_scale: f32,
    /// 0.0 = fully frosted … 1.0 = clear glass.
    pub transparency: f32,
    /// Apps kept in the dock (shown even when not running), in dock order.
    pub pinned: Vec<DockPin>,
    /// The default pins were added once (so removing them all sticks).
    pub pins_seeded: bool,
    /// Recently quit apps (the dock shows up to three after a divider).
    pub recent: Vec<DockPin>,
    /// Slide the dock away until the mouse touches the bottom edge.
    pub autohide: bool,
    /// macOS-style Alt+Tab (one icon per app); off = the Windows switcher.
    pub app_switcher: bool,
    /// Alt+Space opens the Spotlight search.
    pub spotlight: bool,
    /// The macOS-style menu bar on top (it takes the tray and clock; the dock floats).
    pub menubar: bool,
    /// Custom dock icons: app id (lowercase) -> image file.
    pub icons: std::collections::BTreeMap<String, String>,
    /// One dock icon per app (its windows together), as on macOS; off = one per window.
    pub group_apps: bool,
    /// Resting on an app with several windows fans out pictures of them above its icon.
    pub window_fan: bool,
}

/// An app kept in the dock.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DockPin {
    /// What identifies its windows: the AppUserModelID the shell uses for them.
    pub id: String,
    /// What starts it: `shell:AppsFolder\<id>` or an exe / shortcut path.
    pub launch: String,
    pub name: String,
}

/// Transparency presets offered in the menu.
pub const TRANSPARENCY_LEVELS: [(f32, &str); 5] =
    [(0.9, "清透"), (0.7, "较透"), (0.5, "适中"), (0.3, "磨砂"), (0.1, "浓磨砂")];

impl Default for BarConfig {
    fn default() -> Self {
        // A fresh install starts with MyDock's own taskbar, in the gradient style.
        Self {
            enabled: true,
            style: BarStyle::default(),
            magnify: true,
            magnify_scale: 1.8,
            transparency: 0.7,
            pinned: Vec::new(),
            pins_seeded: false,
            recent: Vec::new(),
            autohide: false,
            menubar: true,
            icons: std::collections::BTreeMap::new(),
            app_switcher: true,
            spotlight: true,
            group_apps: true,
            window_fan: true,
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub wallpaper: Option<PathBuf>,
    pub bar: BarConfig,
    pub island: IslandConfig,
    pub desk: DeskConfig,
    /// Video / web wallpapers also play on the secondary screens (else they show a still).
    pub wallpaper_secondary_animated: bool,
    /// Start menu pins kept by MyDock itself (Windows 11 refuses "Pin to Start" from other
    /// apps): parsing names added to / removed from the Windows pins.
    pub start_pins_added: Vec<String>,
    pub start_pins_removed: Vec<String>,
    /// The user's original "auto-hide taskbar" setting, saved while our bar replaces the
    /// system taskbar. `Some` means it still has to be restored (also after a crash).
    pub taskbar_autohide_backup: Option<bool>,
    /// UI language: "" follows Windows, else "en", "zh-Hans" or "zh-Hant".
    pub language: String,
}

impl Config {
    fn path() -> Option<PathBuf> {
        std::env::var_os("APPDATA").map(|p| PathBuf::from(p).join("MyDock").join("config.json"))
    }

    /// The saved settings. On the very first run (no settings yet) MyDock starts with its own
    /// wallpaper.
    pub fn load() -> Self {
        let Some(path) = Self::path() else { return Self::default() };
        let parse = |p: &Path| std::fs::read(p).ok().map(|b| serde_json::from_slice::<Self>(&b));
        match parse(&path) {
            Some(Ok(cfg)) => cfg,
            // Unreadable (a save cut off by a crash or power loss before saves were atomic):
            // fall back to the copy kept from the save before.
            Some(Err(_)) => match parse(&path.with_extension("json.bak")) {
                Some(Ok(cfg)) => cfg,
                _ => Self::default(),
            },
            None => Self { wallpaper: default_wallpaper(), ..Self::default() },
        }
    }

    pub fn save(&self) {
        let Some(path) = Self::path() else { return };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(bytes) = serde_json::to_vec_pretty(self) {
            let _ = write_atomic(&path, &bytes);
        }
    }
}

/// Write `bytes` to `path` so that a crash or power cut never leaves a half-written file:
/// write a temporary file next to it, flush it to disk, keep the old file as `.bak` and
/// swap the new one in (a rename on the same volume replaces the file in one step).
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    let tmp = path.with_extension(format!("{ext}.tmp"));
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    if path.exists() {
        let _ = std::fs::copy(path, path.with_extension(format!("{ext}.bak")));
    }
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// MyDock's own wallpaper (built in), written next to the settings so it can be shown like
/// any picture; its path, or None if it can't be written.
pub fn default_wallpaper() -> Option<PathBuf> {
    const IMAGE: &[u8] = include_bytes!("../assets/wallpaper.jpg");
    let path = PathBuf::from(std::env::var_os("APPDATA")?).join("MyDock").join("wallpaper.jpg");
    let current = std::fs::metadata(&path).map(|m| m.len() == IMAGE.len() as u64).unwrap_or(false);
    if !current {
        std::fs::create_dir_all(path.parent()?).ok()?;
        std::fs::write(&path, IMAGE).ok()?;
    }
    Some(path)
}

/// Desktop boxes (auto-sorted by type) and widgets.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct DeskConfig {
    /// Show desktop items in boxes by type (desktop icons are hidden meanwhile).
    pub boxes: bool,
    /// Hide the desktop icons for a clean desktop (not with `boxes`, which shows them).
    pub hide_icons: bool,
    /// The user's own boxes.
    pub custom_boxes: Vec<CustomBox>,
    /// Built-in boxes the user removed (their names, "文档"…); their items go to "其他".
    pub removed_boxes: Vec<String>,
    /// Enabled widgets: "clock", "calendar", "system".
    pub widgets: Vec<String>,
    /// Card positions (screen pixels) by id ("box:文档", "clock"…).
    pub positions: std::collections::HashMap<String, [i32; 2]>,
    /// Collapsed boxes by id.
    pub collapsed: Vec<String>,
    /// Monitor for new cards: 0 = primary, then the others left to right.
    pub monitor: usize,
    /// Disks the system monitor does not list ("D:"…).
    pub hidden_drives: Vec<String>,
    /// The desktop music visualizer is turned off (on by default).
    pub visualizer_off: bool,
}

impl DeskConfig {
    pub fn any(&self) -> bool {
        self.boxes || self.hide_icons || !self.widgets.is_empty()
    }
}

/// A box the user made: its name and what was moved into it (desktop item keys).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CustomBox {
    pub id: u32,
    pub name: String,
    pub items: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct IslandConfig {
    pub enabled: bool,
    /// What the island's music button opens: empty = the built-in YouTube Music panel,
    /// otherwise an installed app (shell parsing name, e.g. `shell:AppsFolder\<id>`).
    pub music_app: String,
    /// Show system notifications (Discord, browsers, …) on the island.
    pub notifications: bool,
}

impl Default for IslandConfig {
    fn default() -> Self {
        Self { enabled: true, music_app: String::new(), notifications: true }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn write_atomic_keeps_previous_copy() {
        let dir = std::env::temp_dir().join(format!("mydock-atomic-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        super::write_atomic(&path, b"one").unwrap();
        super::write_atomic(&path, b"two").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"two");
        assert_eq!(std::fs::read(dir.join("config.json.bak")).unwrap(), b"one");
        assert!(!dir.join("config.json.tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
