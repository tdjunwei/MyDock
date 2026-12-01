//! Logos of packaged (MSIX / Store) apps, read from their AppxManifest — the same source the
//! Windows taskbar uses. The shell's generic icon for these apps is a small glyph on a coloured
//! plate; the manifest points at the real artwork, usually with an "unplated" variant at up to
//! 256 px (approach used by Seelen UI's MSIX icon extractor).

use std::path::{Path, PathBuf};

use windows::core::{HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER;
use windows::Win32::Storage::Packaging::Appx::{GetPackagePathByFullName, GetPackagesByPackageFamily};

/// Logo for an AppUserModelID ("PackageFamilyName!AppId").
pub fn logo_for_aumid(aumid: &str) -> Option<PathBuf> {
    let (family, app_id) = aumid.split_once('!')?;
    let (full_name, root) = package_root(family)?;
    let manifest = std::fs::read_to_string(root.join("AppxManifest.xml")).ok()?;
    let logo = application_logo(&manifest, |id, _| id.eq_ignore_ascii_case(app_id))?;
    best_variant(&root.join(&logo)).or_else(|| from_resources(&full_name, &logo))
}

/// Some packages keep their images outside the package folder (an external location, e.g.
/// OneDrive's Photos app, or a resource pack); resolve the logo through the package resources
/// like the shell does, then pick the best variant next to the file it points at.
fn from_resources(full_name: &str, logo: &str) -> Option<PathBuf> {
    let name = full_name.split('_').next()?;
    let uri = format!("@{{{full_name}?ms-resource://{name}/Files/{}}}", logo.replace('\\', "/"));
    let mut buf = [0u16; 1024];
    unsafe {
        windows::Win32::UI::Shell::SHLoadIndirectString(PCWSTR(HSTRING::from(uri).as_ptr()), &mut buf, None).ok()?;
    }
    let n = buf.iter().position(|&c| c == 0).unwrap_or(0);
    let resolved = PathBuf::from(String::from_utf16_lossy(&buf[..n]));
    let file = Path::new(logo).file_name()?;
    best_variant(&resolved.parent()?.join(file)).or_else(|| resolved.exists().then_some(resolved))
}

/// Logo for a packaged desktop app's executable (e.g. ...\WindowsApps\<pkg>\WhatsApp.Root.exe).
pub fn logo_for_exe(exe: &str) -> Option<PathBuf> {
    let lower = exe.to_ascii_lowercase();
    let idx = lower.find("\\windowsapps\\")?;
    let rest = &exe[idx + "\\windowsapps\\".len()..];
    let package = rest.split('\\').next()?;
    let root = Path::new(&exe[..idx + "\\windowsapps\\".len()]).join(package);
    let file = Path::new(exe).file_name()?.to_string_lossy().to_ascii_lowercase();
    let manifest = std::fs::read_to_string(root.join("AppxManifest.xml")).ok()?;
    let logo = application_logo(&manifest, |_, executable| executable.to_ascii_lowercase().ends_with(&file))
        .or_else(|| application_logo(&manifest, |_, _| true))?;
    best_variant(&root.join(&logo)).or_else(|| from_resources(package, &logo))
}

/// Full name and install folder of the first package in `family` for the current user.
fn package_root(family: &str) -> Option<(String, PathBuf)> {
    unsafe {
        let family_h = HSTRING::from(family);
        let (mut count, mut buf_len) = (0u32, 0u32);
        let r = GetPackagesByPackageFamily(&family_h, &mut count, None, &mut buf_len, PWSTR::null());
        if r != ERROR_INSUFFICIENT_BUFFER || count == 0 {
            return None;
        }
        let mut names = vec![PWSTR::null(); count as usize];
        let mut buf = vec![0u16; buf_len as usize];
        GetPackagesByPackageFamily(&family_h, &mut count, Some(names.as_mut_ptr()), &mut buf_len, PWSTR(buf.as_mut_ptr()))
            .ok()
            .ok()?;
        let full = names.first()?;
        let mut len = 0u32;
        let _ = GetPackagePathByFullName(*full, &mut len, PWSTR::null());
        let mut path = vec![0u16; len as usize];
        GetPackagePathByFullName(*full, &mut len, PWSTR(path.as_mut_ptr())).ok().ok()?;
        let n = path.iter().position(|&c| c == 0).unwrap_or(path.len());
        Some((full.to_string().ok()?, PathBuf::from(String::from_utf16_lossy(&path[..n]))))
    }
}

/// Value of `attr="..."` inside `tag`.
fn attr<'a>(tag: &'a str, attr: &str) -> Option<&'a str> {
    let key = format!("{attr}=\"");
    let start = tag.find(&key)? + key.len();
    let end = tag[start..].find('"')? + start;
    Some(&tag[start..end])
}

/// Start of the next `<Application` element (followed by any whitespace; not `<Applications>`).
fn find_application(s: &str) -> Option<usize> {
    let mut from = 0;
    while let Some(i) = s[from..].find("<Application") {
        let at = from + i;
        if s[at + "<Application".len()..].starts_with(|c: char| c.is_whitespace()) {
            return Some(at);
        }
        from = at + 1;
    }
    None
}

/// The Square44x44Logo (or Square150x150Logo) of the first <Application> matching `pick(id, executable)`.
fn application_logo(manifest: &str, pick: impl Fn(&str, &str) -> bool) -> Option<String> {
    let mut rest = manifest;
    while let Some(pos) = find_application(rest) {
        rest = &rest[pos..];
        let end = rest.find("</Application>").unwrap_or(rest.len());
        let block = &rest[..end];
        let head_end = block.find('>').unwrap_or(block.len());
        let head = &block[..head_end];
        let id = attr(head, "Id").unwrap_or("");
        let exe = attr(head, "Executable").unwrap_or("");
        if pick(id, exe) {
            if let Some(v) = block.find("VisualElements") {
                let tag = &block[v..block[v..].find('>').map(|e| v + e).unwrap_or(block.len())];
                if let Some(logo) = attr(tag, "Square44x44Logo").or_else(|| attr(tag, "Square150x150Logo")) {
                    return Some(logo.replace('/', "\\"));
                }
            }
        }
        rest = &rest[end.min(rest.len())..];
        if end == rest.len() && find_application(rest).is_none() {
            break;
        }
    }
    None
}

/// Pick the best file for a manifest logo reference like `Assets\AppList.png`: the actual files
/// carry qualifiers (`AppList.targetsize-256_altform-unplated.png`, `AppList.scale-200.png`…).
fn best_variant(logo: &Path) -> Option<PathBuf> {
    let dir = logo.parent()?;
    let stem = logo.file_stem()?.to_string_lossy().to_ascii_lowercase();
    let ext = logo.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_else(|| "png".into());
    let mut best: Option<(i32, PathBuf)> = None;
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if !name.starts_with(&format!("{stem}.")) || !name.ends_with(&format!(".{ext}")) {
            continue;
        }
        if name.contains("contrast-") || name.contains("altform-colorful") {
            continue;
        }
        let number = |key: &str| -> i32 {
            name.find(key)
                .map(|i| name[i + key.len()..].chars().take_while(|c| c.is_ascii_digit()).collect::<String>())
                .and_then(|n| n.parse().ok())
                .unwrap_or(0)
        };
        let unplated = name.contains("unplated");
        // Prefer unplated art, then the largest size (targetsize px, or scale% of 44 px).
        let size = if name.contains("targetsize-") { number("targetsize-") } else { number("scale-") * 44 / 100 };
        let mut score = size.min(256) + if unplated { 1000 } else { 0 };
        if name.contains("lightunplated") {
            score -= 1; // dark-taskbar variant first; light one as a close second
        }
        if best.as_ref().map(|(b, _)| score > *b).unwrap_or(true) {
            best = Some((score, entry.path()));
        }
    }
    best.map(|(_, p)| p).or_else(|| logo.exists().then(|| logo.to_path_buf()))
}

#[cfg(test)]
mod tests {
    /// Audit: every packaged app in Start (AUMIDs listed one per line in the file named by
    /// MYDOCK_AUMIDS) must resolve to a logo file. Run: cargo test audit_logos -- --ignored --nocapture
    #[test]
    #[ignore]
    fn audit_logos() {
        let list = std::fs::read_to_string(std::env::var("MYDOCK_AUMIDS").unwrap()).unwrap();
        let mut missing = 0;
        for aumid in list.lines().map(str::trim).filter(|l| l.contains('!')) {
            match super::logo_for_aumid(aumid) {
                Some(p) => println!("ok   {aumid} -> {}", p.display()),
                None => {
                    missing += 1;
                    println!("MISS {aumid}");
                }
            }
        }
        println!("missing: {missing}");
    }
}
