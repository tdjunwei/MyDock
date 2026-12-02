//! Installed apps and the Start "Pinned" list.
//!
//! * All apps: `shell:AppsFolder` — the same source as Windows' "All apps", so it includes
//!   Store/UWP apps (Settings, Calculator…) as well as desktop programs.
//! * Pinned: the user's own Windows Start pins, via `Export-StartLayout` (run on a background
//!   thread, ~1 s; the result is cached and refreshed at most once a minute).

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::core::{w, Result, HSTRING};
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct2D::ID2D1Bitmap;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

use std::collections::{HashMap, HashSet};

use crate::gfx::Gfx;
use crate::iconloader::{IconLoader, Source, ICON_PX};

#[derive(Clone, PartialEq, Debug)]
enum Target {
    /// Parsing name inside shell:AppsFolder (an AUMID or a path).
    AppsFolder(String),
    /// A file (Start Menu shortcut).
    File(String),
}

#[derive(Clone)]
pub struct AppEntry {
    pub name: String,
    lower: String,
    target: Target,
}

/// One pin as exported by Export-StartLayout.
#[derive(Clone)]
enum Pin {
    App(String),
    Link(String),
}

pub struct Catalog {
    pub apps: Vec<AppEntry>,
    pub pinned: Vec<AppEntry>,
    loader: IconLoader,
    icons: HashMap<String, Option<ID2D1Bitmap>>,
    requested: HashSet<String>,
    loaded: Option<Instant>,
    pins: Arc<Mutex<Option<Vec<Pin>>>>,
    pins_requested: Option<Instant>,
    pins_resolved: bool,
    /// MyDock's own pin changes on top of the Windows pins (parsing names).
    own_added: Vec<String>,
    own_removed: Vec<String>,
}

/// What kind of app, for the chips of the Apps view (in their order there).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Category {
    Productivity,
    Creative,
    Developer,
    Entertainment,
    Social,
    Games,
    Utilities,
    Other,
}

impl Category {
    pub const ALL: [Category; 8] = [Category::Productivity, Category::Creative, Category::Developer, Category::Entertainment, Category::Social, Category::Games, Category::Utilities, Category::Other];

    /// The chip's label (short: they sit in one row).
    pub fn label(self) -> &'static str {
        match self {
            Category::Productivity => "效率",
            Category::Creative => "创意",
            Category::Developer => "开发",
            Category::Entertainment => "娱乐",
            Category::Social => "社交",
            Category::Games => "游戏",
            Category::Utilities => "工具",
            Category::Other => "其他",
        }
    }
}

/// Apps started from MyDock (Start, Spotlight), most recent first (parsing names), kept in
/// `%APPDATA%\MyDock\recent_apps.json` so the Apps view can show them after a restart.
static RECENT: Mutex<Option<Vec<String>>> = Mutex::new(None);
const RECENT_MAX: usize = 12;

fn recent_path() -> Option<std::path::PathBuf> {
    std::env::var_os("APPDATA").map(|p| std::path::PathBuf::from(p).join("MyDock").join("recent_apps.json"))
}

fn with_recent<R>(f: impl FnOnce(&mut Vec<String>) -> R) -> R {
    let mut guard = RECENT.lock().unwrap_or_else(|e| e.into_inner());
    let list = guard.get_or_insert_with(|| recent_path().and_then(|p| std::fs::read(p).ok()).and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default());
    f(list)
}

/// Note that an app was started (for "Recently used").
fn note_launch(parsing_name: &str) {
    let list = with_recent(|list| {
        list.retain(|p| !p.eq_ignore_ascii_case(parsing_name));
        list.insert(0, parsing_name.to_string());
        list.truncate(RECENT_MAX);
        list.clone()
    });
    if let (Some(path), Ok(bytes)) = (recent_path(), serde_json::to_vec(&list)) {
        let _ = crate::config::write_atomic(&path, &bytes);
    }
}

/// Entries that are noise in a launcher.
const SKIP: &[&str] = &["uninstall", "卸载", "uninst", "readme", "release notes", "website", "documentation", "帮助", "help"];

impl Catalog {
    /// `notify` is called (from the loader thread) whenever decoded icons are ready.
    pub fn new(notify: impl Fn() + Send + 'static) -> Self {
        Self {
            apps: Vec::new(),
            pinned: Vec::new(),
            loader: IconLoader::start(notify),
            icons: HashMap::new(),
            requested: HashSet::new(),
            loaded: None,
            pins: Arc::new(Mutex::new(None)),
            pins_requested: None,
            pins_resolved: false,
            own_added: Vec::new(),
            own_removed: Vec::new(),
        }
    }

    /// MyDock's own pin changes (from the config); re-resolves the pinned list.
    pub fn set_own_pins(&mut self, added: &[String], removed: &[String]) {
        self.own_added = added.to_vec();
        self.own_removed = removed.to_vec();
        self.pins_resolved = false;
        self.resolve_pins();
    }

    /// Whether `parsing_name` is in the pinned list as MyDock shows it.
    pub fn is_pinned(&mut self, parsing_name: &str) -> bool {
        self.resolve_pins();
        self.pinned.iter().any(|e| e.parsing_name().eq_ignore_ascii_case(parsing_name))
    }

    /// The cached icon of `e`; if not loaded yet, queue it for the background loader.
    pub fn icon(&mut self, e: &AppEntry) -> Option<ID2D1Bitmap> {
        let key = e.key();
        if let Some(b) = self.icons.get(&key) {
            return b.clone();
        }
        if self.requested.insert(key.clone()) {
            self.loader.request(key, e.source());
        }
        None
    }

    /// Whether `e`'s icon is settled (loaded, or known to be missing).
    pub fn icon_settled(&self, e: &AppEntry) -> bool {
        self.icons.contains_key(&e.key())
    }

    /// Turn finished background decodes into bitmaps. Returns how many arrived.
    pub fn accept_icons(&mut self, gfx: &Gfx) -> usize {
        let done: Vec<_> = self.loader.done.lock().map(|mut d| std::mem::take(&mut *d)).unwrap_or_default();
        let n = done.len();
        for d in done {
            let bmp = d.pixels.as_deref().and_then(|px| gfx.bitmap_from_pixels(px, ICON_PX, ICON_PX));
            self.icons.insert(d.key, bmp);
        }
        n
    }

    /// Preload the pinned icons (the start menu's first view) in the background. "All apps"
    /// icons load on demand as rows scroll into view — preloading all of them would pull many
    /// shell icon handlers into memory for icons that may never be shown.
    pub fn warm_icons(&mut self) {
        self.resolve_pins();
        let pinned: Vec<AppEntry> = self.pinned.clone();
        for e in &pinned {
            let _ = self.icon(e);
        }
    }

    /// Reload all apps if older than a minute; refresh pins in the background.
    pub fn refresh(&mut self) {
        if !self.loaded.is_some_and(|t| t.elapsed() < Duration::from_secs(60)) {
            if let Ok(apps) = enumerate() {
                self.apps = apps;
                self.loaded = Some(Instant::now());
                self.pins_resolved = false;
            }
        }
        self.request_pins();
        self.resolve_pins();
    }

    /// Start (at most once a minute) a background Export-StartLayout.
    pub fn request_pins(&mut self) {
        if self.pins_requested.is_some_and(|t| t.elapsed() < Duration::from_secs(60)) {
            return;
        }
        self.pins_requested = Some(Instant::now());
        let out = self.pins.clone();
        std::thread::spawn(move || {
            if let Some(pins) = export_pins() {
                if let Ok(mut slot) = out.lock() {
                    *slot = Some(pins);
                }
            }
        });
    }

    /// Turn exported pins into entries (names/targets), once they have arrived.
    fn resolve_pins(&mut self) {
        let Some(pins) = self.pins.lock().ok().and_then(|p| p.clone()) else { return };
        if self.pins_resolved && !self.pinned.is_empty() {
            return;
        }
        self.pinned = pins
            .iter()
            .filter_map(|pin| match pin {
                Pin::App(id) => self
                    .apps
                    .iter()
                    .find(|a| a.target == Target::AppsFolder(id.clone()))
                    .cloned()
                    .or_else(|| AppEntry::from_target(Target::AppsFolder(id.clone()))),
                Pin::Link(path) => AppEntry::from_target(Target::File(path.clone())),
            })
            .filter(|e: &AppEntry| !self.own_removed.iter().any(|r| r.eq_ignore_ascii_case(&e.parsing_name())))
            .collect();
        for name in &self.own_added {
            if self.pinned.iter().any(|e| e.parsing_name().eq_ignore_ascii_case(name)) {
                continue;
            }
            let entry = self.apps.iter().find(|a| a.parsing_name().eq_ignore_ascii_case(name)).cloned().or_else(|| {
                let target = match name.strip_prefix("shell:AppsFolder\\") {
                    Some(id) => Target::AppsFolder(id.to_string()),
                    None => Target::File(name.clone()),
                };
                AppEntry::from_target(target)
            });
            if let Some(e) = entry {
                self.pinned.push(e);
            }
        }
        self.pins_resolved = true;
    }

    /// Whether the pinned list is available (pins may still be loading on first start).
    pub fn has_pins(&mut self) -> bool {
        self.resolve_pins();
        !self.pinned.is_empty()
    }

    /// Installed music players (Spotify, NetEase Cloud Music, QQ Music, Apple Music, …),
    /// sorted by name.
    pub fn music_apps(&mut self) -> Vec<AppEntry> {
        self.refresh();
        const KEYS: [&str; 26] = [
            "spotify", "网易云", "cloudmusic", "netease", "qq音乐", "qqmusic", "酷狗", "kugou", "酷我",
            "kuwo", "汽水音乐", "apple music", "itunes", "amazon music", "deezer", "tidal", "pandora",
            "soundcloud", "youtube music", "foobar2000", "aimp", "musicbee", "media player", "groove",
            "vlc", "potplayer",
        ];
        let mut found: Vec<AppEntry> = self
            .apps
            .iter()
            .filter(|a| KEYS.iter().any(|k| a.lower.contains(k)))
            // Helper shortcuts next to the player ("… reset preferences", "… skinned", uninstall).
            .filter(|a| !["uninstall", "卸载", "reset", "skinned", "readme", "help", "documentation", "website", "safe mode"].iter().any(|w| a.lower.contains(w)))
            .cloned()
            .collect();
        found.sort_by(|a, b| a.lower.cmp(&b.lower));
        found.dedup_by(|a, b| a.lower == b.lower);
        found
    }

    /// The installed app with this parsing name.
    pub fn find(&mut self, parsing_name: &str) -> Option<AppEntry> {
        self.refresh();
        self.apps.iter().find(|a| a.parsing_name().eq_ignore_ascii_case(parsing_name)).cloned()
    }

    /// Apps whose name contains `query` (case-insensitive).
    /// The apps started last from MyDock, most recent first (those still installed).
    pub fn recent(&mut self) -> Vec<AppEntry> {
        if self.apps.is_empty() {
            self.refresh();
        }
        let names = with_recent(|list| list.clone());
        names.iter().filter_map(|n| self.apps.iter().find(|a| a.parsing_name().eq_ignore_ascii_case(n)).cloned()).collect()
    }

    pub fn search(&self, query: &str) -> Vec<AppEntry> {
        let q = query.trim().to_lowercase();
        self.apps.iter().filter(|a| q.is_empty() || a.lower.contains(&q)).cloned().collect()
    }
}

/// Run Export-StartLayout (hidden) and parse its JSON.
fn export_pins() -> Option<Vec<Pin>> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let file = std::env::temp_dir().join("mydock_start_layout.json");
    let command = format!("Export-StartLayout -Path '{}'", file.display().to_string().replace('\'', "''"));
    let status = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &command])
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .ok()?;
    if !status.success() {
        return None;
    }
    let text = std::fs::read_to_string(&file).ok()?;
    let json: serde_json::Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    let pins = json.get("pinnedList")?.as_array()?;
    Some(
        pins.iter()
            .filter_map(|p| {
                if let Some(id) = p.get("packagedAppId").or_else(|| p.get("desktopAppId")).and_then(|v| v.as_str()) {
                    Some(Pin::App(id.to_string()))
                } else {
                    p.get("desktopAppLink").and_then(|v| v.as_str()).map(|l| Pin::Link(expand_env(l)))
                }
            })
            .collect(),
    )
}

/// Expand %VAR% references.
fn expand_env(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(a) = rest.find('%') {
        out.push_str(&rest[..a]);
        let after = &rest[a + 1..];
        match after.find('%') {
            Some(b) => {
                let name = &after[..b];
                out.push_str(&std::env::var(name).unwrap_or_else(|_| format!("%{name}%")));
                rest = &after[b + 1..];
            }
            None => {
                out.push_str(&rest[a..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

fn enumerate() -> Result<Vec<AppEntry>> {
    unsafe {
        let folder: IShellItem = SHCreateItemFromParsingName(w!("shell:AppsFolder"), None)?;
        let items: IEnumShellItems = folder.BindToHandler(None, &BHID_EnumItems)?;
        let mut out = Vec::new();
        loop {
            let mut batch = [None];
            let mut fetched = 0u32;
            if items.Next(&mut batch, Some(&mut fetched)).is_err() || fetched == 0 {
                break;
            }
            let Some(item) = batch[0].take() else { break };
            let (Ok(name), Ok(parse)) = (display_name(&item, SIGDN_NORMALDISPLAY), display_name(&item, SIGDN_PARENTRELATIVEPARSING)) else {
                continue;
            };
            let lower = name.to_lowercase();
            let target = parse.to_lowercase();
            // Skip uninstallers/docs and web links ("Homepage on the Web", .url shortcuts).
            if SKIP.iter().any(|s| lower.contains(s))
                || lower.ends_with("on the web")
                || target.starts_with("http")
                || target.ends_with(".url")
                || target.ends_with(".chm")
                || target.ends_with(".pdf")
                || target.ends_with(".txt")
                || target.ends_with(".html")
            {
                continue;
            }
            out.push(AppEntry { name, lower, target: Target::AppsFolder(parse) });
        }
        out.sort_by(|a, b| a.lower.cmp(&b.lower));
        out.dedup_by(|a, b| a.lower == b.lower);
        Ok(out)
    }
}

unsafe fn display_name(item: &IShellItem, kind: SIGDN) -> Result<String> {
    let p = item.GetDisplayName(kind)?;
    let s = p.to_string().unwrap_or_default();
    CoTaskMemFree(Some(p.0 as *const _));
    Ok(s)
}

impl AppEntry {
    fn from_target(target: Target) -> Option<Self> {
        let mut e = AppEntry { name: String::new(), lower: String::new(), target };
        let item = e.item().ok()?;
        e.name = unsafe { display_name(&item, SIGDN_NORMALDISPLAY).ok()? };
        e.lower = e.name.to_lowercase();
        Some(e)
    }

    /// Stable identity (cache key).
    pub fn key(&self) -> String {
        match &self.target {
            Target::AppsFolder(p) => format!("app:{p}"),
            Target::File(p) => format!("file:{p}"),
        }
    }

    fn source(&self) -> Source {
        match &self.target {
            Target::AppsFolder(p) if p.contains('!') => Source::Package(p.clone()),
            Target::AppsFolder(p) => Source::Shell(format!("shell:AppsFolder\\{p}")),
            Target::File(p) => Source::Shell(p.clone()),
        }
    }

    /// Shell parsing name (for the system context menu).
    /// What identifies the app's windows: its AppUserModelID, or the exe file name.
    pub fn window_id(&self) -> String {
        match &self.target {
            Target::AppsFolder(p) => p.clone(),
            Target::File(p) => std::path::Path::new(p).file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default(),
        }
    }

    pub fn parsing_name(&self) -> String {
        match &self.target {
            Target::AppsFolder(p) => format!("shell:AppsFolder\\{p}"),
            Target::File(p) => p.clone(),
        }
    }

    fn item(&self) -> Result<IShellItem> {
        let path = match &self.target {
            Target::AppsFolder(p) => HSTRING::from(format!("shell:AppsFolder\\{p}")),
            Target::File(p) => HSTRING::from(p.as_str()),
        };
        unsafe { SHCreateItemFromParsingName(&path, None) }
    }

    /// What kind of app it is (from its name and what it starts), for the Apps view.
    pub fn category(&self) -> Category {
        let hay = format!("{} {}", self.lower, self.parsing_name().to_lowercase());
        let has = |words: &[&str]| words.iter().any(|w| hay.contains(w));
        // Not a bare "steam": it hides inside "MSTeams".
        if self.lower == "steam" || has(&["steam://", "steam.exe", "steamapps", "epic games", "battle.net", "riot", "ubisoft", "ea app", "gog galaxy", "xbox", "minecraft", "roblox", "genshin", "valorant", "league of legends", "playnite", "game", "游戏", "遊戲"]) {
            Category::Games
        } else if has(&["discord", "whatsapp", "telegram", "wechat", "微信", "qq", "line messenger", "skype", "teams", "zoom", "slack", "messenger", "signal", "dingtalk", "钉钉", "釘釘", "lark", "飞书", "飛書", "kakaotalk", "viber"]) {
            Category::Social
        } else if has(&["visual studio", "vs code", "code.exe", "vscode", "cursor", "github", "git bash", "gitkraken", "sourcetree", "terminal", "powershell", "command prompt", "命令提示", "python", "node.js", "docker", "android studio", "intellij", "pycharm", "webstorm", "rider", "clion", "goland", "jetbrains", "postman", "sublime", "notepad++", "unity", "unreal", "wsl", "ubuntu", "sql", "dbeaver", "claude", "windsurf", "fiddler", "wireshark", "putty", "winscp"]) {
            Category::Developer
        } else if has(&["photoshop", "illustrator", "premiere", "after effects", "lightroom", "blender", "gimp", "krita", "figma", "paint", "画图", "小畫家", "clipchamp", "obs studio", "davinci", "capcut", "剪映", "canva", "photos", "照片", "相片", "camera", "相机", "相機", "snipping", "截图", "剪取", "inkscape", "audacity", "affinity", "sketchbook"]) {
            Category::Creative
        } else if has(&["spotify", "netflix", "music", "音乐", "音樂", "video", "视频", "影片", "media player", "vlc", "potplayer", "youtube", "twitch", "网易云", "bilibili", "哔哩", " tv", "movies", "prime video", "disney", "kodi", "plex", "iqiyi", "爱奇艺", "腾讯视频", "优酷"]) {
            Category::Entertainment
        } else if has(&["word", "excel", "powerpoint", "outlook", "onenote", "office", "notion", "obsidian", "evernote", "acrobat", "pdf", "calendar", "日历", "行事曆", "mail", "邮件", "郵件", "to do", "todo", "wps", "365", "onedrive", "dropbox", "google drive", "edge", "chrome", "firefox", "brave", "opera", "vivaldi", "browser", "浏览器", "瀏覽器", "finance", "bank", "money", "quicken", "translate", "翻译", "翻譯", "deepl"]) {
            Category::Productivity
        } else if has(&["settings", "设置", "設定", "control panel", "控制面板", "控制台", "calculator", "计算器", "小算盤", "notepad", "记事本", "記事本", "explorer", "资源管理器", "檔案總管", "task manager", "任务管理器", "工作管理員", "7-zip", "winrar", "bandizip", "cleaner", "driver", "驱动", "驅動", "nvidia", "amd", "radeon", "logitech", "g hub", "razer", "msi", "asus", "armoury", "cpu-z", "hwinfo", "crystal", "everything", "powertoys", "defender", "security", "安全", "backup", "store", "商店", "clock", "时钟", "時鐘", "weather", "天气", "天氣", "magnifier", "放大镜", "remote", "远程", "遠端", "mydock"]) {
            Category::Utilities
        } else {
            Category::Other
        }
    }

    /// Execute the shell item exactly as Explorer would.
    pub fn launch(&self) {
        note_launch(&self.parsing_name());
        if crate::launch::unelevated(&self.parsing_name(), "", "") {
            return;
        }
        unsafe {
            let Ok(item) = self.item() else { return };
            let Ok(pidl) = SHGetIDListFromObject(&item) else { return };
            // A plain exe starts in its own folder (shortcuts carry their own).
            let dir = crate::util::wide(crate::launch::work_dir(&self.parsing_name()));
            let mut info = SHELLEXECUTEINFOW {
                cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
                fMask: SEE_MASK_INVOKEIDLIST,
                hwnd: HWND::default(),
                lpIDList: pidl as *mut _,
                lpDirectory: windows::core::PCWSTR(dir.as_ptr()),
                nShow: SW_SHOWNORMAL.0,
                ..Default::default()
            };
            let _ = ShellExecuteExW(&mut info);
            CoTaskMemFree(Some(pidl as *const _));
        }
    }
}
