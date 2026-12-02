//! Checking for and installing MyDock updates from GitHub releases.
//!
//! The latest release is read from api.github.com (nothing else is sent). Installing downloads
//! the release's `mydock.exe`, checks it against `mydock.exe.sha256`, moves the running exe
//! aside (Windows allows renaming a running exe), puts the new one in its place and starts it;
//! the new process waits for this one to exit before it takes over.

use windows::core::{h, HSTRING};
use windows::Foundation::Uri;
use windows::Storage::Streams::DataReader;
use windows::Web::Http::HttpClient;

const API: &str = "https://api.github.com/repos/tdjunwei/MyDock/releases/latest";

#[derive(Clone, Debug)]
pub struct Release {
    pub tag: String,
    pub page: String,
    /// Download URLs of the exe and its checksum (absent in older releases).
    pub exe: Option<String>,
    pub sha256: Option<String>,
}

fn client() -> windows::core::Result<HttpClient> {
    let c = HttpClient::new()?;
    c.DefaultRequestHeaders()?.UserAgent()?.TryParseAdd(h!("MyDock-updater"))?;
    Ok(c)
}

fn get_string(url: &str) -> windows::core::Result<String> {
    let uri = Uri::CreateUri(&HSTRING::from(url))?;
    Ok(client()?.GetStringAsync(&uri)?.get()?.to_string())
}

fn get_bytes(url: &str) -> windows::core::Result<Vec<u8>> {
    let uri = Uri::CreateUri(&HSTRING::from(url))?;
    let buf = client()?.GetBufferAsync(&uri)?.get()?;
    let mut out = vec![0u8; buf.Length()? as usize];
    DataReader::FromBuffer(&buf)?.ReadBytes(&mut out)?;
    Ok(out)
}

/// (major, minor, patch) of "v0.1.9" / "0.1.9".
fn parse_version(v: &str) -> Option<(u32, u32, u32)> {
    let mut it = v.trim().trim_start_matches(['v', 'V']).split('.').map(|p| p.trim().parse::<u32>().ok());
    Some((it.next()??, it.next().flatten().unwrap_or(0), it.next().flatten().unwrap_or(0)))
}

/// Whether `tag` is newer than this build.
pub fn is_newer(tag: &str) -> bool {
    match (parse_version(tag), parse_version(env!("CARGO_PKG_VERSION"))) {
        (Some(new), Some(cur)) => new > cur,
        _ => false,
    }
}

/// The latest release (blocking: call it off the UI thread).
pub fn latest() -> Option<Release> {
    let body = get_string(API).ok()?;
    let v: serde_json::Value = serde_json::from_str(&body).ok()?;
    let tag = v.get("tag_name")?.as_str()?.to_string();
    let page = v.get("html_url").and_then(|x| x.as_str()).unwrap_or("https://github.com/tdjunwei/MyDock/releases").to_string();
    let asset = |name: &str| {
        v.get("assets")?.as_array()?.iter().find(|a| a.get("name").and_then(|n| n.as_str()).is_some_and(|n| n.eq_ignore_ascii_case(name)))?.get("browser_download_url")?.as_str().map(str::to_string)
    };
    Some(Release { tag, page, exe: asset("mydock.exe"), sha256: asset("mydock.exe.sha256") })
}

fn sha256_hex(data: &[u8]) -> Option<String> {
    use windows::Win32::Security::Cryptography::{BCryptHash, BCRYPT_SHA256_ALG_HANDLE};
    let mut out = [0u8; 32];
    unsafe {
        if BCryptHash(BCRYPT_SHA256_ALG_HANDLE, None, data, &mut out).is_err() {
            return None;
        }
    }
    Some(out.iter().map(|b| format!("{b:02x}")).collect())
}

/// Download and verify the new exe, then swap it in. On success the caller starts it (see
/// `relaunch`) and quits.
pub fn install(r: &Release) -> Result<(), String> {
    let (Some(exe_url), Some(sum_url)) = (&r.exe, &r.sha256) else {
        return Err("this release has no mydock.exe to install".into());
    };
    let data = get_bytes(exe_url).map_err(|e| format!("download failed: {e}"))?;
    let sums = get_string(sum_url).map_err(|e| format!("checksum download failed: {e}"))?;
    let expected = sums.split_whitespace().next().unwrap_or("").to_ascii_lowercase();
    let actual = sha256_hex(&data).ok_or("hashing failed")?;
    if expected.len() != 64 || expected != actual {
        return Err("checksum mismatch: the download was not installed".into());
    }
    let current = std::env::current_exe().map_err(|e| e.to_string())?;
    let old = current.with_extension("exe.old");
    let _ = std::fs::remove_file(&old);
    std::fs::rename(&current, &old).map_err(|e| format!("could not move the running exe aside: {e}"))?;
    if let Err(e) = std::fs::write(&current, &data) {
        // Put the running one back.
        let _ = std::fs::rename(&old, &current);
        return Err(format!("could not write the new exe: {e}"));
    }
    Ok(())
}

/// Start the (new) exe; it waits for this process to exit before taking over.
pub fn relaunch() -> bool {
    let Ok(exe) = std::env::current_exe() else { return false };
    std::process::Command::new(exe).arg("--wait-pid").arg(std::process::id().to_string()).spawn().is_ok()
}

/// At start: wait for the process being replaced (`--wait-pid N`), and remove the old exe an
/// update left behind.
pub fn on_start() {
    let args: Vec<String> = std::env::args().collect();
    if let Some(pid) = args.iter().position(|a| a == "--wait-pid").and_then(|i| args.get(i + 1)).and_then(|p| p.parse::<u32>().ok()) {
        use windows::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE};
        unsafe {
            if let Ok(h) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
                WaitForSingleObject(h, 15_000);
                let _ = windows::Win32::Foundation::CloseHandle(h);
            }
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        let old = exe.with_extension("exe.old");
        if old.exists() {
            // It may still be in use for a moment.
            for _ in 0..10 {
                if std::fs::remove_file(&old).is_ok() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(300));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert_eq!(parse_version("v0.1.9"), Some((0, 1, 9)));
        assert_eq!(parse_version("1.2"), Some((1, 2, 0)));
        assert!(parse_version("x").is_none());
        assert!(is_newer("v99.0.0"));
        assert!(!is_newer("v0.0.1"));
    }
}
