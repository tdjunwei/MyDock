# MyDock

**English** | [简体中文](README.zh-CN.md) | [繁體中文](README.zh-TW.md)

A lightweight, all-in-one Windows desktop customization tool, self-drawn with Rust + Win32 + DirectComposition / Windows.UI.Composition. Background research: [RESEARCH.md](RESEARCH.md).

## Download and use
1. Open [Releases](https://github.com/tdjunwei/MyDock/releases) and download the latest `MyDock-vX.Y.Z-win-x64.zip`.
2. Unzip it into any folder and double-click `mydock.exe`.
3. If Windows SmartScreen says "Windows protected your PC" on first run, click "More info" → "Run anyway" (the exe has no paid code signature).
4. Right-click an empty spot on the dock to open the MyDock menu. "Settings…" opens the settings window (taskbar, Dynamic Island, wallpaper, desktop, language); most options can also be toggled right in the menu. "Start with Windows" is off until you turn it on.
5. To quit: MyDock menu → "Quit MyDock". The Windows taskbar comes back automatically.

Requirements: Windows 10/11, 64-bit. The built-in YouTube Music panel, the settings window and web wallpapers need the Microsoft Edge WebView2 runtime (included with Windows 11).

## Build from source

```powershell
cargo build --release
.\target\release\mydock.exe
```
- Config file: `%APPDATA%\MyDock\config.json` (written safely: a crash while saving can't leave it half written, and the previous copy is kept as `config.json.bak`)
- If MyDock stops answering for 2 s it writes the message it was handling and its call stack to `%APPDATA%\MyDock\hang.log`

## Features
- **Settings window**: Taskbar & look / Dynamic Island / Wallpaper / Desktop / Widgets / General, always in sync with the right-click menu (WebView2; it only uses resources while open). General → *Reset to defaults* (click twice) puts every setting back, keeping kept apps, icons, the wallpaper and the desktop layout.
- **UI language**: English / 简体中文 / 繁體中文. Follows the Windows display language by default (English for any other language); change it under Settings → General, it applies instantly. The translations live in `assets/lang.json`.
- **Wallpaper Engine library**: finds the Wallpaper Engine wallpapers you downloaded from the Steam Workshop. Video and web wallpapers play animated (web wallpapers get the audio visualizer API), scene wallpapers are rendered to an HD still, and hovering a card eases into a live preview. Secondary screens can play the animated wallpaper too, or show a still to save CPU and memory.
- **Wallpaper**: images or videos (mp4 / mkv / webm / mov…), filled and center-cropped, compatible with the new desktop layering in Windows 11 24H2. Videos are hardware-decoded with Media Foundation and their swap chain is handed straight to DWM for composition (almost no CPU), muted and looped. They pause automatically while a fullscreen app is in front, while every screen is covered by maximized windows, or on battery.
- **Dock taskbar** (replaces the Windows taskbar, reserves its space as an AppBar; the dock and island hide on a screen while a fullscreen or borderless-fullscreen app is in front)
  - Liquid Glass material: DWM blur + adjustable transparency + double highlight edge + shadow. Styles: Liquid Glass / Gradient (borderless) / Dark acrylic / Blur / Transparent
  - macOS-style magnification on hover (anchored at the cursor, eased, can be turned off, scale set by `bar.magnify_scale`); with it off, icons still react to hover and press
  - **One icon per app**, as on macOS: an app's windows share its icon, a click minimizes or restores all of them together (each with its own genie, cascading), and unread counts add up (Settings → One icon per app turns it off)
  - **Window fan**: rest the pointer on an app with several windows and pictures of them fan out above its icon like a hand of cards; hovering a card lifts it and shows its title, clicking it brings that window up (Settings → Fan out windows on hover)
  - Window state: open = dot, foreground = short bar, minimized = faded icon; the dots turn dark over light glass (a white window behind the dock) so they stay visible
  - Right-click a task = the Windows jump list (the app's own categories, recent / frequent, tasks, with icons) + the app name (new window; right-click it for the system menu: pin to Start, properties…) + Keep in Dock / Remove from Dock + Show in Explorer + close window (and close all of the app's windows); an app with several windows lists each of them, a click brings it up. Shift+right-click = restore / minimize / maximize. Windows running as administrator can be switched too. Right-click the Start button = the Win+X menu
  - **Kept apps**: apps stay in the dock when closed (File Explorer, Edge and Settings at first); drag icons to reorder, drag one up off the dock to remove it, right-click → Keep in Dock / Remove from Dock
  - **Genie**: clicking the window in front minimizes it into its icon like macOS, and clicking its icon pours it back out (the window is snapshotted and animated as thin strips on the GPU; Windows' own animation is paused just for that moment)
  - Launch **bounce**, and an attention bounce when an app flashes for you
  - After a divider: the last three **apps you quit**, then a **Downloads stack** (click for the newest downloads) and the **Trash** (click opens it, right-click empties it)
  - **Wireless device batteries**: a tile before the Downloads stack with a ring per mouse, keyboard, headset or game pad (green, orange at 20 %, red at 10 %, grey while asleep, a bolt while charging). Resting on it shows each device's name and level, a click lists them all. It reads Bluetooth devices (the level Settings shows), standard HID batteries, Logitech HID++ (Unifying, Bolt, Lightspeed) and Xbox pads, once a minute on its own thread
  - **Drop files** on an app icon to open them with that app, or on the Trash to recycle them
  - **Change Icon…** (right-click) picks your own image for an app; red **unread badges** show the count an app puts in its title, like "(3) Discord"
  - **Auto-hide** (menu or settings): the dock slides away and comes back when the mouse touches the screen edge; icons shrink when there are too many to fit
  - Sharp icons (shared by the dock, Start menu and desktop boxes): the icon source is resolved the way Explorer does it and extracted at 256 px (not the system-rendered thumbnail, which gives "small icon in a frame"). Start menu AppID / exe / steam:// entries take the icon of their target program or .url. Transparent borders are trimmed; Store apps use their package logo
- **Clock**: shows seconds. Pressing Win in a fullscreen game shows the dock together with the Start menu; it hides again when you go back to the game.
- **Input method indicator**: the tray shows 中 / 英 (or the keyboard language, e.g. EN). Left-click toggles Chinese / English (Shift), right-click opens the input method switcher (Win+Space).
- **System tray**: takes over the `Shell_TrayWnd` messages and forwards them to Explorer (the same approach as ManagedShell). Left / right clicks go to the icon's own program, which shows its own menu. The hover highlight glides between icons and dims on press. "^" shows hidden icons; network / volume → Quick Settings; clock → Notification Center
- **Start menu**: a Liquid Glass popup laid out like Windows 11: "Pinned" (read from your Windows Start menu pins, `Export-StartLayout`) ↔ "All apps" (`shell:AppsFolder`, including Store apps), laid out like macOS 26's Apps: category chips (Productivity, Creativity, Developer, Entertainment, Social, Games, Utilities) over the grid and, under "All", the apps you started last. Instant search (I-beam pointer, blinking caret, focus / hover styles, Ctrl+Backspace clears), smooth scrolling (compositor animation + icons loaded on a background thread), right-click = the native system menu (pin to Start, open file location, run as administrator, uninstall, properties), power menu. A single Win key press opens it (Win+key shortcuts are unaffected)
- **Alt+Tab, the macOS way**: one icon per app, most recently used first, on a frosted panel with the app's name under the selection. A quick tap switches to the previous app without showing the panel; Shift+Tab / arrows go back, Esc cancels, Q quits the selected app, H minimizes it, the mouse picks on hover / click. Not taken over while a fullscreen app is in front; can be turned off
- **Spotlight** (Alt+Space): a glass search bar that grows into results as you type, apps first, then a web search; Up / Down pick, Enter opens, Esc closes. Input methods (Chinese, Japanese…) compose at the caret
- **Menu bar** (on by default; menu or Settings → Menu bar on top): a frosted macOS-style bar on top of every screen, reserving its strip like the dock. On the left: the logo menu (About This PC, System Settings, Force Quit, sleep / restart / shut down, lock, log out, MyDock settings, updates, quit), the app in front in bold and its File / Edit / View / Window / Help menus, whose items send that app the usual shortcuts (Ctrl+S, Ctrl+Z…) or minimize, zoom, hide, quit it. On the right: the tray icons, the input method, battery (laptops) and Wi‑Fi (lists nearby networks, joins known ones, a refresh button that turns while it scans and a fresh scan every 15 s while open; a "!" when the network has no internet), AI usage, Spotlight, Control Center and the clock, which opens a month calendar. The Dynamic Island sits in the middle like a notch, and the dock below floats as a capsule
- **Control Center**: Wi‑Fi, Bluetooth, dark mode and power mode tiles, display brightness (DDC/CI monitors) and volume sliders, and the music that is playing with its controls
- **Christmas theme** (through December, or on / off in Settings → General): snow drifting through the menu bar in three depths with a few turning ice crystals, soft snow lying on the dock that the pointer ploughs aside into banks (it snows over again by itself), fairy-light running dots, and a countdown to Christmas in the calendar. The snow stays off with Windows' animations turned off and pauses with fullscreen apps
- **AI usage**: how fast Claude Code and Codex burn tokens (5 / 30 minutes, the last day per hour), Codex's own limits, and the sessions active in the last 30 minutes, read from their local logs (`~/.claude/projects`, `~/.codex/sessions`); nothing is sent anywhere
- **Updates**: MyDock asks GitHub for the latest release at start and every 6 hours (only `api.github.com`); a blue dot on the logo means a new one is out. Installing downloads `mydock.exe`, checks its SHA-256, swaps it in and restarts
- **Dynamic Island**: the same liquid glass as the dock (with a soft shadow that follows its shape), its shape driven by compositor animations (morphs with a slight bounce). Collapsed, it shows the cover art and sound bars that move with the real volume (tinted with the cover's main color). On hover it expands into a card washed in the cover's color: title / artist, a clickable seek bar, playback controls; click the cover to switch to the player. The session that is actually playing wins. Volume change indicator (scroll on the island to change the system volume); hidden in fullscreen. Notifications from other apps (Discord, browsers…) appear on the island with the notification sound; click one to open the app
- **YouTube Music** (menu "YouTube Music", or the music note button on the expanded island; the button can also open another music app): a rounded panel below the island with music.youtube.com inside (system WebView2; sign-in is kept in `%APPDATA%\MyDock\WebView2`). It opens with the system window animation and slides out of the island, and slides up and fades when hidden. It doesn't close when you click elsewhere; the title bar drags it, it has a volume slider (the wheel works too, the volume is remembered) and a hide button (music keeps playing), and the edges resize it. It still shows on the island as usual
- **Music visualizer**: WASAPI loopback capture + FFT real-time spectrum (idle while silent). The island's sound bars follow the real frequency bands and its glow breathes with the bass. At the bottom of the desktop: a mirrored spectrum + reflection + bass glow (menu "Desktop music visualizer"; pauses while covered by windows)
- **Desktop boxes** (turn on in the menu): desktop items are grouped by type into glass boxes (System / Apps / Folders / Documents / Images / Media / Archives / Other; the "System" box always holds This PC, the Recycle Bin, and whichever of user files / network / Control Panel are turned on in the Windows desktop icon settings). **No files are moved**; the Windows desktop icons are hidden while it's on. Double-click opens, right-click shows the system menu, drag the header to move (snaps to the screen margins and other cards), click the header to fold, scroll with the wheel; positions are saved. Changes in the desktop folders update the boxes (without flicker).
- **Desktop widgets**: twelve kinds — analog and digital clock, date, calendar, battery, system (CPU / memory / disks; right-click to choose the disks), countdown, now playing, AI usage, notes, daily tasks and weather (Open-Meteo, for a city you set or where Windows says you are; it says when rain is likely in the next hours) — each small, wide or large, in glass, tinted glass or a vivid colour card (the weather card takes the colour of the sky). Settings → Widgets adds, orders, sizes and colours them, edits notes, tasks and countdowns, scales them all and lines them up in a corner; right-click a card for its size and style. Click a task to tick it for today. Widgets pause while a fullscreen app is in front. They are draggable (with the same snapping); the menu item "Show boxes, widgets and visualizer on" picks the screen. Cards never overlap: new or resized cards find a free spot, and a card dropped onto another slides to a free spot. Boxes and widgets are drawn on the wallpaper layer (still there after Win+D), and their glass is a live blur of the wallpaper behind them (video included).
- **Safety**: the Windows taskbar settings are backed up first; if MyDock is killed, a watchdog process restores them

## Project layout
- `src/app.rs`: host window, menu, popup routing, Win key hook, message loop
- `src/gfx.rs` / `src/comp.rs`: GPU objects, composition helpers, the shared `Glass` material
- `src/bar/`: the dock (`panel.rs` visuals and layout, `tasks.rs` windows and icons, `tray.rs` tray, `system.rs` Windows taskbar)
- `src/bar/stacks.rs`: Downloads stack, Trash and files dropped on the dock; `src/genie.rs`: the genie effect; `src/bar/fan.rs`: the window fan
- `src/switcher.rs`: Alt+Tab switcher; `src/spotlight.rs`: Spotlight search
- `src/bar/menubar.rs`: menu bar; `src/bar/net.rs`: Wi‑Fi and battery; `src/calendar.rs`, `src/control.rs`: calendar and Control Center
- `src/aiusage.rs`: AI usage; `src/update.rs`: updates
- `src/startmenu.rs`, `src/apps.rs`, `src/overflow.rs`, `src/popup.rs`: Start menu and popups
- `src/island.rs`, `src/media.rs`, `src/notify.rs`: Dynamic Island (media read on a background thread) and notifications
- `src/bar/jumplist.rs`: jump lists for tasks; `src/shellmenu.rs`: native system context menus; `src/bar/ime.rs`: input method indicator
- `src/widgets.rs`, `src/weather.rs`: what each widget shows, and the weather; `src/devices.rs`, `src/bar/batteries.rs`: wireless device batteries and their dock tile; `src/bar/snow.rs`, `src/bar/snowcap.rs`: Christmas snow; `src/hang.rs`: the hang log
- `src/desk.rs`: desktop boxes and widgets; `src/wallpaper/video.rs`: video wallpaper
- `src/audio.rs`: real-time spectrum; `src/viz.rs`: desktop visualizer; `src/musicpanel.rs`: YouTube Music panel
- `src/wallpaper/`: wallpaper (`web.rs` web wallpapers); `src/we.rs`, `src/we_scene.rs`, `src/walllib.rs`, `src/wallpreview.rs`: Wallpaper Engine library
- `src/settings.rs` + `assets/settings.html`: settings window; `src/i18n.rs` + `assets/lang.json`: UI language
- `src/autostart.rs`: start with Windows and the watchdog
- `assets/`: app icon (`mydock.ico` is generated by `make_icon.py` and embedded in the exe at build time) and MyDock's own wallpaper (`wallpaper.jpg`, built in: used on the first run, and from the menu → MyDock Wallpaper)

## To do
- Desktop boxes: drag files in and out
