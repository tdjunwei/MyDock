use embed_manifest::{embed_manifest, new_manifest};

fn main() {
    // The manifest declares Windows 10/11 compatibility (required for layered *child*
    // windows, which the Win11 24H2 wallpaper path relies on) and per-monitor-v2 DPI awareness.
    if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
        // Runs with normal rights by default (asInvoker). If the user runs it as administrator,
        // apps it starts still get normal rights (src/launch.rs).
        embed_manifest(new_manifest("MyDock")).expect("unable to embed manifest");
        // App icon (resource id 1) and version info for Explorer / Task Manager.
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/mydock.ico");
        res.set("FileDescription", "MyDock");
        res.set("ProductName", "MyDock");
        res.compile().expect("unable to compile the icon resource");
    }
    println!("cargo:rerun-if-changed=assets/mydock.ico");
    println!("cargo:rerun-if-changed=build.rs");
}
