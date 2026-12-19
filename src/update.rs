//! Replaces the running exe with the one from the latest GitHub release.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use serde_json::Value;

use crate::adapter::{Level, Shared, log_error};
use crate::mods::Release;

const LATEST: &str = "https://api.github.com/repos/itshypax/AUBLstAdapter/releases/latest";
const RELEASES: &str = "https://api.github.com/repos/itshypax/AUBLstAdapter/releases?per_page=10";
pub const EXE_NAME: &str = "AUBPlusHub.exe";
/// Names the hub had before; a self-update keeps the file name, so the new version renames itself.
const OLD_NAMES: [&str; 3] = ["AUBLstHub.exe", "AUBLstAdapter.exe", "emlst-adapter.exe"];

#[derive(Clone)]
pub struct Ready {
    pub version: String,
    pub file: PathBuf,
}

fn version(tag: &str) -> Option<Vec<u32>> {
    tag.trim_start_matches('v').split('.').map(|part| part.parse().ok()).collect()
}

pub fn newer(tag: &str, current: &str) -> bool {
    matches!((version(tag), version(current)), (Some(tag), Some(current)) if tag > current)
}

/// Runs at startup and every 15 minutes: tidies up after the last update, then downloads a newer
/// release next to the exe. Failures only go to error.log, offline is normal.
pub fn fetch(shared: &Mutex<Shared>) -> Option<Ready> {
    let exe = std::env::current_exe().ok()?;
    if remove_old(&exe) {
        let text = format!("Auf Version {} aktualisiert", env!("CARGO_PKG_VERSION"));
        shared.lock().unwrap().push(Level::Good, text);
    }
    // A dev build would swap itself for the release.
    if cfg!(debug_assertions) {
        return None;
    }
    download(&exe, shared).map_err(|e| log_error(&format!("Update: {e}"))).ok().flatten()
}

fn download(exe: &Path, shared: &Mutex<Shared>) -> Result<Option<Ready>, String> {
    let http: ureq::Agent = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(300))).build().into();
    let release: Value = http
        .get(LATEST)
        .header("User-Agent", "AUBLstAdapter")
        .header("Accept", "application/vnd.github+json")
        .call()
        .and_then(|mut res| res.body_mut().read_json())
        .map_err(|e| format!("{LATEST}: {e}"))?;
    let tag = release["tag_name"].as_str().unwrap_or_default();
    if !newer(tag, env!("CARGO_PKG_VERSION")) {
        return Ok(None);
    }
    let asset = release["assets"]
        .as_array()
        .and_then(|a| a.iter().find(|a| a["name"].as_str().is_some_and(|n| n.ends_with(".exe"))))
        .ok_or(format!("Release {tag} hat keine Exe"))?;
    let url = asset["browser_download_url"].as_str().ok_or("Exe ohne Download-Link")?;
    let version = tag.trim_start_matches('v').to_string();
    shared.lock().unwrap().push(Level::Info, format!("Version {version} gefunden, wird geladen"));

    let file = exe.with_extension("new");
    let mut out = fs::File::create(&file).map_err(|e| format!("{}: {e}", file.display()))?;
    let res = http.get(url).header("User-Agent", "AUBLstAdapter").call().map_err(|e| format!("{url}: {e}"))?;
    let written = io::copy(&mut res.into_body().into_reader(), &mut out).map_err(|e| format!("{url}: {e}"));
    drop(out);
    // A cut connection leaves a short file; GitHub states the size, and TLS covers the rest.
    if written.as_ref().ok() != asset["size"].as_u64().as_ref() {
        let _ = fs::remove_file(&file);
        let error = written.err().unwrap_or_else(|| "Download unvollständig".into());
        shared.lock().unwrap().push(Level::Warn, format!("Update auf {version} nicht geladen"));
        return Err(error);
    }
    Ok(Some(Ready { version, file }))
}

/// The previous exe stays locked until its process ends, which may take a moment
/// after it started this one.
fn remove_old(exe: &Path) -> bool {
    let old = exe.with_extension("old");
    for _ in 0..20 {
        match fs::remove_file(&old) {
            Ok(()) => return true,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return false,
            Err(_) => std::thread::sleep(Duration::from_millis(250)),
        }
    }
    false
}

/// The hub's last releases for the news page, newest first.
pub fn history() -> Result<Vec<Release>, String> {
    let http: ureq::Agent = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(15))).build().into();
    let list: Value = http
        .get(RELEASES)
        .header("User-Agent", "AUBLstAdapter")
        .header("Accept", "application/vnd.github+json")
        .call()
        .and_then(|mut res| res.body_mut().read_json())
        .map_err(|e| format!("{RELEASES}: {e}"))?;
    let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
    Ok(list
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| r["draft"] != true && r["prerelease"] != true)
        .map(|r| Release {
            version: text(&r["tag_name"]).trim_start_matches('v').to_string(),
            notes: changelog(r["body"].as_str().unwrap_or_default()),
            published_at: text(&r["published_at"]),
            from: String::new(),
        })
        .collect())
}

/// release.yml puts the changelog above the download check, which is no news.
fn changelog(body: &str) -> String {
    body.split("## Download prüfen").next().unwrap_or_default().trim().to_string()
}

/// Windows lets a running exe be renamed but not overwritten, so it moves aside first.
fn swap(exe: &Path, new: &Path) -> io::Result<()> {
    let old = exe.with_extension("old");
    let _ = fs::remove_file(&old);
    fs::rename(exe, &old)?;
    fs::rename(new, exe).inspect_err(|_| {
        let _ = fs::rename(&old, exe);
    })
}

/// Under an old name: renames the exe to EXE_NAME and starts it there, true when the caller
/// should exit. Windows keeps reporting the old path to a renamed running exe, hence the restart.
pub fn take_new_name() -> bool {
    let Ok(exe) = std::env::current_exe() else { return false };
    if cfg!(debug_assertions) {
        return false;
    }
    let Some(new) = renamed(&exe) else { return false };
    // The previous version's leftover moves along, so the restarted hub still cleans it up.
    let _ = fs::rename(exe.with_extension("old"), new.with_extension("old"));
    if fs::rename(&exe, &new).is_err() {
        return false;
    }
    let started = std::process::Command::new(&new).args(std::env::args_os().skip(1)).spawn().is_ok();
    if !started {
        let _ = fs::rename(&new, &exe);
    }
    started
}

/// Where an exe under an old name should go: beside it, unless something already sits there.
fn renamed(exe: &Path) -> Option<PathBuf> {
    let name = exe.file_name()?.to_str()?;
    let new = exe.with_file_name(EXE_NAME);
    (OLD_NAMES.iter().any(|old| old.eq_ignore_ascii_case(name)) && !new.exists()).then_some(new)
}

/// Puts the new exe in place and starts it; the caller exits right after.
pub fn install(ready: &Ready) -> io::Result<()> {
    let exe = std::env::current_exe()?;
    swap(&exe, &ready.file)?;
    std::process::Command::new(&exe).spawn().map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_higher_version_counts_as_newer() {
        assert!(newer("v1.4.0", "1.3.0"));
        assert!(newer("v1.10.0", "1.9.2"));
        assert!(newer("v2.0", "1.9.9"));
        assert!(!newer("v1.3.0", "1.3.0"));
        assert!(!newer("v1.2.9", "1.3.0"));
        assert!(!newer("v1.4.0-beta", "1.3.0"));
        assert!(!newer("", "1.3.0"));
    }

    #[test]
    fn changelog_stops_at_the_download_check() {
        let body = "- Show the news\r\n- Fix the rail\r\n\r\n## Download prüfen\r\n\r\nSHA-256: `abc`";
        assert_eq!(changelog(body), "- Show the news\r\n- Fix the rail");
        assert_eq!(changelog("## Download prüfen\n\nSHA-256: `abc`"), "");
        assert_eq!(changelog(""), "");
    }

    #[test]
    fn swap_moves_the_running_exe_aside() {
        let dir = std::env::temp_dir().join("aublst-adapter-update-test");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let (exe, new) = (dir.join("AUBLstAdapter.exe"), dir.join("AUBLstAdapter.new"));
        fs::write(&exe, "old").unwrap();
        fs::write(&new, "new").unwrap();
        swap(&exe, &new).unwrap();
        assert_eq!(fs::read_to_string(&exe).unwrap(), "new");
        assert_eq!(fs::read_to_string(exe.with_extension("old")).unwrap(), "old");
        assert!(!new.exists());
        assert!(remove_old(&exe));
        assert!(!remove_old(&exe));

        // Without a downloaded file the current exe must stay where it is.
        assert!(swap(&exe, &new).is_err());
        assert_eq!(fs::read_to_string(&exe).unwrap(), "new");

        assert_eq!(renamed(&exe), Some(dir.join(EXE_NAME)));
        assert_eq!(renamed(&dir.join("aublsthub.exe")), Some(dir.join(EXE_NAME)));
        assert_eq!(renamed(&dir.join("Mein Hub.exe")), None);
        fs::write(dir.join(EXE_NAME), "").unwrap();
        assert_eq!(renamed(&exe), None, "a hub already under the new name stays untouched");
        fs::remove_dir_all(&dir).unwrap();
    }
}
