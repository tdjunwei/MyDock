#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod apps;
mod audio;
mod appx;
mod autostart;
mod bar;
mod comp;
mod config;
mod desk;
mod devices;
mod gfx;
mod i18n;
mod iconloader;
mod island;
mod launch;
mod media;
mod musicpanel;
mod notify;
mod overflow;
mod popup;
mod menu;
mod settings;
mod shellmenu;
mod spotlight;
mod genie;
mod frames;
mod hang;
mod calendar;
mod control;
mod update;
mod aiusage;
mod startmenu;
mod switcher;
mod util;
mod viz;
mod walllib;
mod weather;
mod we;
mod we_scene;
mod wallpreview;
mod wallpaper;

use windows::core::{w, Result};
use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--watchdog") {
        if let Some(pid) = args.get(2).and_then(|p| p.parse().ok()) {
            autostart::run_watchdog(pid);
        }
        return Ok(());
    }

    // Replacing an older MyDock (update): let it exit first.
    update::on_start();
    unsafe {
        // Single instance.
        let _mutex = CreateMutexW(None, true, w!("Local\\MyDock.SingleInstance"))?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            return Ok(());
        }
        // Manifest already sets this; harmless if it fails.
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        // Drag and drop of files onto the dock.
        let _ = windows::Win32::System::Ole::OleInitialize(None);
    }
    autostart::spawn_watchdog();
    app::run()
}
