//! `AUBPlusHub.exe --publish`: a small window of its own for the mod author. It works out
//! the delta of a mod folder against the local AUBMP, uploads only the files the
//! server lacks and publishes the version. Players never see it.

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use eframe::egui::{self, RichText, vec2};
use serde_json::{Value, json};

use crate::mods::{self, Entry, HashCache, Origin};
use crate::{REG_GAME_DIR, adapter, read_setting, theme, write_setting};

/// Players' saves and the dispatch config with their own server_path stay theirs.
const KEEP: &[&str] = &["Save/**", "4_LST/*.cfg"];
const CRED_TARGET: &str = "AUBLst Hub/Betreiberschluessel";
/// Set by hand in the publisher's registry, beside the other Publish* values.
const REG_WEBHOOK: &str = "PublishWebhook";
const ANNOUNCED_CHANNEL: &str = "Stabil";

#[derive(Debug, Default)]
pub struct Delta {
    pub base: Vec<Entry>,
    pub files: Vec<Entry>,
    pub changed: usize,
    pub added: usize,
    pub removed: usize,
    pub same: usize,
    /// One path per hash the server has to get.
    pub upload: Vec<(String, u64, String)>,
}

impl Delta {
    pub fn upload_bytes(&self) -> u64 {
        self.upload.iter().map(|u| u.1).sum()
    }
}

/// Uploaded even when the AUBMP has the same bytes: some AUBMP downloads come without
/// these mod-root files, and a missing base file blocks the whole install.
const ALWAYS_UPLOAD: &[&str] = &["e4mod.*"];
/// Tool leftovers in the author's copy. Unlike LOCAL_ONLY they are not spared on players'
/// disks, so the next update removes the ones older versions shipped. No "* - Kopie*":
/// Bahn6.e4p uses "_gradientlight - Kopie.tga".
const NOT_SHIPPED: &[&str] = &["**/Texture Studio Sicherung/**", "**/*.bak", "**/__pycache__/**"];

/// A file counts as "base" when the AUBMP holds the same bytes anywhere, so a moved
/// file isn't uploaded again.
pub fn delta(mod_dir: &Path, base_dir: &Path, cache: &mut HashCache, progress: &dyn Fn(usize, usize)) -> std::io::Result<Delta> {
    let mod_files: Vec<String> = mods::walk(mod_dir).into_iter().filter(|rel| !NOT_SHIPPED.iter().any(|p| mods::glob(p, rel))).collect();
    let base_files = mods::walk(base_dir);
    let total = mod_files.len() + base_files.len();
    let mut hashed = 0;
    let mut list = |root: &Path, files: &[String], origin: Origin| -> std::io::Result<Vec<Entry>> {
        files
            .iter()
            .map(|rel| {
                progress(hashed, total);
                hashed += 1;
                let path = rel.split('/').fold(root.to_path_buf(), |p, part| p.join(part));
                let size = fs::metadata(&path)?.len();
                Ok(Entry { path: rel.clone(), size, sha256: cache.hash(&path, true)?, origin, url: None })
            })
            .collect()
    };
    let base = list(base_dir, &base_files, Origin::Base)?;
    let mut files = list(mod_dir, &mod_files, Origin::Mod)?;
    let base_hashes: std::collections::HashSet<&str> = base.iter().map(|e| e.sha256.as_str()).collect();
    let base_paths: HashMap<String, &str> = base.iter().map(|e| (e.path.to_lowercase(), e.sha256.as_str())).collect();
    let mut d = Delta::default();
    let mut queued = std::collections::HashSet::new();
    for f in &mut files {
        match base_paths.get(&f.path.to_lowercase()) {
            Some(&sha) if sha == f.sha256 => d.same += 1,
            Some(_) => d.changed += 1,
            None => d.added += 1,
        }
        if base_hashes.contains(f.sha256.as_str()) && !ALWAYS_UPLOAD.iter().any(|p| mods::glob(p, &f.path)) {
            f.origin = Origin::Base;
        } else if queued.insert(f.sha256.clone()) {
            d.upload.push((f.path.clone(), f.size, f.sha256.clone()));
        }
    }
    let in_mod: std::collections::HashSet<String> = files.iter().map(|f| f.path.to_lowercase()).collect();
    d.removed = base.iter().filter(|b| !in_mod.contains(&b.path.to_lowercase())).count();
    (d.base, d.files) = (base, files);
    Ok(d)
}

/// Where players install: the working copy "X WIP" ships as "X".
fn default_target(folder: &str) -> String {
    folder.strip_suffix(" WIP").unwrap_or(folder).to_string()
}

/// The mod name in e4mod.info when it still says WIP, which players would see in the game.
fn wip_name(mod_dir: &Path) -> Option<String> {
    let text = crate::gamecfg::decode(&fs::read(mod_dir.join("e4mod.info")).ok()?).ok()?;
    let start = text.find("<mod name=\"")? + "<mod name=\"".len();
    let name = &text[start..start + text[start..].find('"')?];
    name.to_lowercase().contains("wip").then(|| name.to_string())
}

pub fn manifest_json(d: &Delta, folder: &str, base_folder: &str, base_label: &str) -> Value {
    let entry = |e: &Entry, origin: bool| {
        let mut v = json!({ "path": e.path, "size": e.size, "sha256": e.sha256 });
        if origin {
            v["origin"] = json!(if e.origin == Origin::Base { "base" } else { "mod" });
        }
        v
    };
    json!({
        "folder": folder,
        "base": { "folder": base_folder, "label": base_label, "files": d.base.iter().map(|e| entry(e, false)).collect::<Vec<_>>() },
        "files": d.files.iter().map(|e| entry(e, true)).collect::<Vec<_>>(),
        "keep": KEEP,
    })
}

/// A published version as the Zentrale lists it.
#[derive(Clone, Debug, PartialEq)]
pub struct Published {
    pub mod_id: String,
    pub channel: String,
    pub version: String,
    pub at: String,
}

/// The published versions of every channel in the Zentrale's `admin_mod_releases`, newest first.
pub fn published(releases: &Value) -> Vec<Published> {
    let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
    let mut list: Vec<Published> = releases["channels"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|c| {
            c["versions"].as_array().into_iter().flatten().filter(|v| v["status"] == "published").map(|v| Published {
                mod_id: text(&c["mod_id"]),
                channel: text(&c["name"]),
                version: text(&v["version"]),
                at: text(&v["published_at"]),
            })
        })
        .collect();
    list.sort_by(|a, b| b.at.cmp(&a.at));
    list
}

/// One more than the highest version by number, not the newest: the server takes a
/// version number only once per mod, whichever channel it went to.
pub fn next_version<'a>(versions: impl Iterator<Item = &'a str>) -> Option<String> {
    let parse = |v: &str| v.trim().split('.').map(|p| p.parse::<u64>().ok()).collect::<Option<Vec<u64>>>();
    let mut top = versions.filter_map(parse).max()?;
    *top.last_mut()? += 1;
    Some(top.iter().map(u64::to_string).collect::<Vec<_>>().join("."))
}

// ------------------------------------------------------------------ operator key

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// The key lives in the Windows Credential Manager, not in the registry.
pub fn load_key() -> Option<String> {
    use windows_sys::Win32::Security::Credentials::{CREDENTIALW, CRED_TYPE_GENERIC, CredFree, CredReadW};
    let target = wide(CRED_TARGET);
    let mut cred: *mut CREDENTIALW = std::ptr::null_mut();
    // SAFETY: target is NUL-terminated; on success CredReadW hands out a buffer that
    // stays valid until CredFree.
    unsafe {
        if CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut cred) == 0 {
            return None;
        }
        let c = &*cred;
        let key = String::from_utf8(std::slice::from_raw_parts(c.CredentialBlob, c.CredentialBlobSize as usize).to_vec()).ok();
        CredFree(cred as *const _);
        key.filter(|k| !k.is_empty())
    }
}

pub fn store_key(key: &str) -> Result<(), String> {
    use windows_sys::Win32::Security::Credentials::{CREDENTIALW, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CredWriteW};
    let (mut target, mut user) = (wide(CRED_TARGET), wide("AUBLst"));
    let mut blob = key.as_bytes().to_vec();
    let cred = CREDENTIALW {
        Type: CRED_TYPE_GENERIC,
        TargetName: target.as_mut_ptr(),
        CredentialBlobSize: blob.len() as u32,
        CredentialBlob: blob.as_mut_ptr(),
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        UserName: user.as_mut_ptr(),
        ..Default::default()
    };
    // SAFETY: every pointer in `cred` points into a buffer that lives until the call returns.
    if unsafe { CredWriteW(&cred, 0) } == 0 {
        return Err(format!("Schlüssel nicht gespeichert: {}", std::io::Error::last_os_error()));
    }
    Ok(())
}

pub fn forget_key() {
    use windows_sys::Win32::Security::Credentials::{CRED_TYPE_GENERIC, CredDeleteW};
    // SAFETY: NUL-terminated target, nothing handed back.
    unsafe { CredDeleteW(wide(CRED_TARGET).as_ptr(), CRED_TYPE_GENERIC, 0) };
}

// ------------------------------------------------------------------ upload

#[derive(Default)]
struct Status {
    text: String,
    done: u64,
    total: u64,
    result: Option<Result<String, String>>,
    /// A published release whose Discord post failed, for the resend button.
    unsent: Option<Release>,
}

#[derive(Clone)]
struct Release {
    server: String,
    key: String,
    /// Discord webhook of the news channel; empty: no announcement.
    webhook: String,
    mod_id: String,
    channel: String,
    version: String,
    notes: String,
    manifest: Value,
    mod_dir: PathBuf,
}

fn put_chunk(http: &ureq::Agent, url: &str, key: &str, bytes: &[u8]) -> Result<(), String> {
    let mut res = http
        .put(url)
        .header("User-Agent", "AUBLstHub")
        .header("X-Operator-Key", key)
        .header("Content-Type", "application/octet-stream")
        .send(bytes)
        .map_err(|e| format!("{url}: {e}"))?;
    if res.status().as_u16() >= 400 {
        let v: Value = res.body_mut().read_json().unwrap_or(Value::Null);
        return Err(v["error"].as_str().map_or_else(|| format!("Server antwortet {}", res.status()), str::to_string));
    }
    Ok(())
}

/// Hash list, missing files in chunks (an aborted upload goes on where it stopped),
/// then the version as a draft, and only then published.
fn upload(r: &Release, files: &[(String, u64, String)], status: &Mutex<Status>) -> Result<String, String> {
    let set = |text: String, done: u64, total: u64| {
        let mut s = status.lock().unwrap();
        (s.text, s.done, s.total) = (text, done, total);
    };
    let http = mods::agent(Duration::from_secs(900));
    let key = Some(r.key.as_str());
    set("Frage den Server, was ihm fehlt".into(), 0, 0);
    let list: Vec<Value> = files.iter().map(|(_, size, sha)| json!({ "sha256": sha, "size": size })).collect();
    let start = mods::post_json(&http, &format!("{}/uploads", r.server), key, &json!({ "files": list }))?;
    let chunk = start["chunk_size"].as_u64().filter(|c| *c > 0).ok_or("Server nennt keine Stückgröße")?;
    let by_hash: HashMap<&str, &str> = files.iter().map(|(path, _, sha)| (sha.as_str(), path.as_str())).collect();
    let missing = start["missing"].as_array().cloned().unwrap_or_default();
    let total: u64 = missing.iter().filter_map(|m| m["size"].as_u64()).sum();
    let mut done = 0;
    for (i, m) in missing.iter().enumerate() {
        let (sha, size) = (m["sha256"].as_str().unwrap_or_default(), m["size"].as_u64().unwrap_or(0));
        let rel = by_hash.get(sha).ok_or("Server fragt nach einer unbekannten Datei")?;
        let path = rel.split('/').fold(r.mod_dir.clone(), |p, part| p.join(part));
        let received: Vec<u64> = m["received"].as_array().into_iter().flatten().filter_map(Value::as_u64).collect();
        let mut file = fs::File::open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        for index in 0..size.div_ceil(chunk) {
            let len = chunk.min(size - index * chunk);
            if !received.contains(&index) {
                set(format!("Lade {rel} hoch ({} von {})", i + 1, missing.len()), done, total);
                let mut buf = vec![0; len as usize];
                file.seek(SeekFrom::Start(index * chunk)).and_then(|_| file.read_exact(&mut buf)).map_err(|e| format!("{rel}: {e}"))?;
                put_chunk(&http, &format!("{}/uploads/{sha}/{index}", r.server), &r.key, &buf)?;
            }
            done += len;
        }
        mods::post_json(&http, &format!("{}/uploads/{sha}/complete", r.server), key, &json!({}))?;
    }
    set("Lege die Version an".into(), total, total);
    let body = json!({ "channel": r.channel, "version": r.version, "notes": r.notes, "manifest": r.manifest });
    mods::post_json(&http, &format!("{}/mods/{}/versions", r.server, r.mod_id), key, &body)?;
    mods::post_json(&http, &format!("{}/mods/{}/versions/{}/publish", r.server, r.mod_id, r.version), key, &json!({}))?;
    let count = if missing.len() == 1 { "1 Datei".to_string() } else { format!("{} Dateien", missing.len()) };
    let mut done = format!("{} {} ist im Kanal {} veröffentlicht, {count} hochgeladen", r.mod_id, r.version, r.channel);
    // The version is out either way; a failed post gets logged and can be sent again.
    if let Err(e) = announce(r) {
        adapter::log_error(&format!("Discord-Meldung zu {} {} fehlgeschlagen: {e}", r.mod_id, r.version));
        done += &format!(". Discord-Meldung fehlgeschlagen: {e}");
        status.lock().unwrap().unsent = Some(r.clone());
    }
    Ok(done)
}

/// Only the stable channel goes to the news channel: test versions are for testers with a code.
fn announce(r: &Release) -> Result<(), String> {
    if r.webhook.is_empty() || r.channel != ANNOUNCED_CHANNEL {
        return Ok(());
    }
    let mut res = mods::agent(Duration::from_secs(20))
        .post(&r.webhook)
        .send_json(announcement(&r.version, &r.notes))
        .map_err(|e| e.to_string())?;
    match res.status().as_u16() {
        200..=299 => Ok(()),
        s => Err(format!("Discord antwortet {s} {}", res.body_mut().read_to_string().unwrap_or_default().trim())),
    }
}

fn announcement(version: &str, notes: &str) -> Value {
    // An embed description holds 4096 characters.
    let notes: String = notes.chars().take(3900).collect();
    json!({ "embeds": [{
        "title": format!("Auenburg+ {version}"),
        "description": format!("**Changelog**\n{notes}"),
        "color": 0xC8102E,
    }] })
}

// ------------------------------------------------------------------ window

/// What a worker thread hands back: None while it runs.
type Slot<T> = Arc<Mutex<Option<Result<T, String>>>>;

struct PublishApp {
    game_dir: String,
    folders: Vec<String>,
    folder: String,
    /// The folder name in the manifest, so players never get the working copy's name.
    target: String,
    wip_name: Option<String>,
    base_folder: String,
    base_label: String,
    mod_id: String,
    channel: String,
    version: String,
    notes: String,
    key: Option<String>,
    key_input: String,
    delta: Slot<Delta>,
    counting: Arc<Mutex<(usize, usize)>>,
    busy: bool,
    status: Arc<Mutex<Status>>,
    versions: Slot<Vec<Published>>,
    /// The version field was filled from the list once; later the author's text stays.
    suggested: bool,
}

impl PublishApp {
    fn new() -> Self {
        let game_dir = read_setting(REG_GAME_DIR, "");
        let folder = read_setting("PublishFolder", "AUBPlus WIP");
        let mut app = PublishApp {
            folders: Vec::new(),
            target: read_setting("PublishTarget", &default_target(&folder)),
            wip_name: wip_name(&Path::new(&game_dir).join("Mods").join(&folder)),
            folder,
            base_folder: read_setting("PublishBase", "AUBMP"),
            base_label: read_setting("PublishBaseLabel", ""),
            mod_id: read_setting("PublishModId", "AUBPlus"),
            channel: read_setting("PublishChannel", "Test"),
            version: String::new(),
            notes: String::new(),
            key: load_key(),
            key_input: String::new(),
            delta: Arc::default(),
            counting: Arc::default(),
            busy: false,
            status: Arc::default(),
            versions: Arc::default(),
            suggested: false,
            game_dir,
        };
        app.list_folders();
        app.load_versions();
        app
    }

    fn load_versions(&mut self) {
        let Some(key) = self.key.clone() else { return };
        let slot = self.versions.clone();
        *slot.lock().unwrap() = None;
        self.suggested = false;
        std::thread::spawn(move || {
            // shortcut: the adapter API has no version list, so this asks the Zentrale's
            // action on api.php beside it; give the API its own route once a second client needs one.
            let url = format!("{}?action=admin_mod_releases", mods::server().replace("adapter.php/v1", "api.php"));
            let result = mods::post_json(&mods::agent(Duration::from_secs(15)), &url, Some(&key), &json!({}));
            *slot.lock().unwrap() = Some(result.map(|v| published(&v)));
        });
    }

    /// The version line under the field: the last five of this mod.
    fn recent(&mut self, ui: &mut egui::Ui) {
        let mod_id = self.mod_id.trim().to_string();
        let slot = self.versions.lock().unwrap();
        let text = match slot.as_ref() {
            None if self.key.is_some() => {
                ui.ctx().request_repaint_after(Duration::from_millis(200));
                "Frage den Server nach Versionen".to_string()
            }
            None => "Mit Schlüssel stehen hier die letzten Versionen.".into(),
            Some(Err(e)) => format!("Versionen nicht geladen: {e}"),
            Some(Ok(list)) => {
                let mine: Vec<&Published> = list.iter().filter(|p| p.mod_id == mod_id).collect();
                if !self.suggested {
                    self.suggested = true;
                    if self.version.trim().is_empty() {
                        self.version = next_version(mine.iter().map(|p| p.version.as_str())).unwrap_or_default();
                    }
                }
                let date = |at: &str| at.get(..10).map(|d| format!("{}.{}.", &d[8..10], &d[5..7])).unwrap_or_default();
                let shown: Vec<String> = mine.iter().take(5).map(|p| format!("{} {}, {}", p.version, p.channel, date(&p.at))).collect();
                if shown.is_empty() { "Noch keine Version veröffentlicht.".into() } else { format!("Zuletzt: {}", shown.join(" · ")) }
            }
        };
        ui.add(egui::Label::new(RichText::new(text).size(11.5).color(theme::DIM)).wrap());
    }

    fn list_folders(&mut self) {
        let mods = Path::new(&self.game_dir).join("Mods");
        self.folders = fs::read_dir(mods)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().is_dir())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        self.folders.sort();
    }

    fn mods_dir(&self) -> PathBuf {
        Path::new(&self.game_dir).join("Mods")
    }

    fn compute(&mut self) {
        *self.delta.lock().unwrap() = None;
        let (mod_dir, base_dir) = (self.mods_dir().join(&self.folder), self.mods_dir().join(&self.base_folder));
        let (slot, counting) = (self.delta.clone(), self.counting.clone());
        std::thread::spawn(move || {
            let mut cache = HashCache::load(adapter::beside_exe("hashcache.json"));
            let result = delta(&mod_dir, &base_dir, &mut cache, &|i, n| *counting.lock().unwrap() = (i, n)).map_err(|e| e.to_string());
            let _ = cache.save();
            *slot.lock().unwrap() = Some(result);
        });
    }

    fn publish(&mut self) {
        let Some(key) = self.key.clone() else { return };
        let guard = self.delta.lock().unwrap();
        let Some(Ok(d)) = guard.as_ref() else { return };
        let release = Release {
            server: mods::server(),
            key,
            webhook: read_setting(REG_WEBHOOK, "").trim().into(),
            mod_id: self.mod_id.trim().into(),
            channel: self.channel.trim().into(),
            version: self.version.trim().into(),
            notes: self.notes.trim().into(),
            manifest: manifest_json(d, self.target.trim(), &self.base_folder, self.base_label.trim()),
            mod_dir: self.mods_dir().join(&self.folder),
        };
        let files = d.upload.clone();
        drop(guard);
        for (name, value) in [
            ("PublishFolder", &self.folder),
            ("PublishTarget", &self.target),
            ("PublishBase", &self.base_folder),
            ("PublishBaseLabel", &self.base_label),
            ("PublishModId", &self.mod_id),
            ("PublishChannel", &self.channel),
        ] {
            write_setting(name, value);
        }
        self.busy = true;
        *self.status.lock().unwrap() = Status::default();
        let status = self.status.clone();
        std::thread::spawn(move || {
            let result = upload(&release, &files, &status);
            status.lock().unwrap().result = Some(result);
        });
    }

    fn form(&mut self, ui: &mut egui::Ui) {
        let before = (self.folder.clone(), self.base_folder.clone());
        let locked = self.busy;
        egui::Grid::new("publish").num_columns(2).spacing(vec2(14.0, 8.0)).show(ui, |ui| {
            ui.label("Spielordner");
            ui.add(egui::Label::new(&self.game_dir).truncate());
            ui.end_row();
            for (label, value, id) in [("Mod-Ordner", &mut self.folder, "folder"), ("Basis", &mut self.base_folder, "base")] {
                ui.label(label);
                ui.add_enabled_ui(!locked, |ui| {
                    egui::ComboBox::from_id_salt(id).width(320.0).selected_text(value.as_str()).show_ui(ui, |ui| {
                        for f in &self.folders {
                            ui.selectable_value(value, f.clone(), f);
                        }
                    });
                });
                ui.end_row();
            }
            ui.label("Zielordner bei Spielern");
            ui.add_enabled(!locked, egui::TextEdit::singleline(&mut self.target).hint_text("Ordner unter Mods").desired_width(320.0));
            ui.end_row();
            for (label, value, hint) in [
                ("AUBMP-Version", &mut self.base_label, "z. B. 2.1"),
                ("Mod-ID", &mut self.mod_id, "wie in der Config"),
            ] {
                ui.label(label);
                ui.add_enabled(!locked, egui::TextEdit::singleline(value).hint_text(hint).desired_width(320.0));
                ui.end_row();
            }
            ui.label("Kanal");
            ui.add_enabled_ui(!locked, |ui| {
                ui.horizontal(|ui| {
                    for name in ["Stabil", "Test"] {
                        ui.selectable_value(&mut self.channel, name.to_string(), name);
                    }
                });
            });
            ui.end_row();
            ui.label("Version");
            ui.vertical(|ui| {
                ui.add_enabled(!locked, egui::TextEdit::singleline(&mut self.version).hint_text("z. B. 0.2.0").desired_width(120.0));
                self.recent(ui);
            });
            ui.end_row();
            ui.label("Hinweise");
            ui.add_enabled(!locked, egui::TextEdit::multiline(&mut self.notes).desired_rows(5).desired_width(320.0));
            ui.end_row();
            ui.label("Schlüssel");
            ui.horizontal(|ui| match &self.key {
                Some(_) => {
                    ui.label(RichText::new("In der Windows-Anmeldeinformationsverwaltung").color(theme::DIM));
                    if ui.add_enabled(!locked, egui::Button::new("Ändern")).clicked() {
                        forget_key();
                        self.key = None;
                        *self.versions.lock().unwrap() = None;
                    }
                }
                None => {
                    ui.add(egui::TextEdit::singleline(&mut self.key_input).password(true).hint_text("Betreiberschlüssel").desired_width(220.0));
                    if ui.add_enabled(!self.key_input.trim().is_empty(), egui::Button::new("Speichern")).clicked() {
                        let key = self.key_input.trim().to_string();
                        match store_key(&key) {
                            Ok(()) => {
                                self.key = Some(key);
                                self.load_versions();
                            }
                            Err(e) => self.status.lock().unwrap().result = Some(Err(e)),
                        }
                        self.key_input.clear();
                    }
                }
            });
            ui.end_row();
        });
        if self.folder != before.0 {
            self.target = default_target(&self.folder);
            self.wip_name = wip_name(&self.mods_dir().join(&self.folder));
        }
        if (self.folder.clone(), self.base_folder.clone()) != before {
            *self.delta.lock().unwrap() = None;
        }
        if let Some(name) = &self.wip_name {
            let text = format!("In e4mod.info heißt der Mod „{name}“. So sehen ihn die Spieler, vor dem Veröffentlichen WIP aus dem Namen nehmen.");
            ui.label(RichText::new(text).color(theme::BAD_TEXT));
        }
        if !self.target_ok() {
            ui.label(RichText::new("Der Zielordner muss ein gültiger Ordnername sein und darf nicht die Basis sein.").color(theme::BAD_TEXT));
        }
    }

    fn target_ok(&self) -> bool {
        let t = self.target.trim();
        mods::folder_name(t) && !t.eq_ignore_ascii_case(&self.base_folder)
    }

    fn summary(&mut self, ui: &mut egui::Ui) {
        let computing = !self.busy && Arc::strong_count(&self.delta) > 1;
        let text = match self.delta.lock().unwrap().as_ref() {
            None if computing => {
                let (i, n) = *self.counting.lock().unwrap();
                Some((theme::DIM, format!("Berechne Hashes, {i} von {n} Dateien")))
            }
            None => None,
            Some(Err(e)) => Some((theme::BAD_TEXT, e.clone())),
            Some(Ok(d)) => Some((
                theme::TEXT,
                format!(
                    "{} Dateien: {} gleich wie {}, {} geändert, {} neu, {} entfernt. Hochzuladen: {} Dateien, {:.1} MB.",
                    d.files.len(),
                    d.same,
                    self.base_folder,
                    d.changed,
                    d.added,
                    d.removed,
                    d.upload.len(),
                    d.upload_bytes() as f64 / 1048576.0
                ),
            )),
        };
        if let Some((color, text)) = text {
            ui.label(RichText::new(text).color(color));
        }
        if computing {
            ui.ctx().request_repaint_after(Duration::from_millis(200));
        }
    }
}

impl eframe::App for PublishApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::CentralPanel::default().frame(egui::Frame::new().fill(theme::BG).inner_margin(16)).show(ui, |ui| {
            ui.spacing_mut().item_spacing = vec2(8.0, 10.0);
            ui.label(RichText::new("Version veröffentlichen").size(18.0).color(theme::STRONG));
            ui.label(RichText::new(format!("Server: {}", mods::server())).size(11.5).color(theme::DIM));
            self.form(ui);
            self.summary(ui);
            let has_delta = matches!(self.delta.lock().unwrap().as_ref(), Some(Ok(_)));
            let computing = Arc::strong_count(&self.delta) > 1;
            let ready = has_delta
                && self.key.is_some()
                && !self.busy
                && self.target_ok()
                && [&self.version, &self.channel, &self.mod_id, &self.base_label].iter().all(|v| !v.trim().is_empty());
            ui.horizontal(|ui| {
                let can_compute = !self.busy && !computing && self.folder != self.base_folder;
                if ui.add_enabled(can_compute, egui::Button::new("Delta berechnen")).clicked() {
                    self.compute();
                }
                let label = RichText::new("Hochladen und veröffentlichen").color(theme::ON_PRIMARY);
                let hover = "Erst das Delta berechnen und Version, Kanal, AUBMP-Version und Schlüssel angeben.";
                if ui.add_enabled(ready, egui::Button::new(label).fill(theme::PRIMARY)).on_disabled_hover_text(hover).clicked() {
                    self.publish();
                }
            });
            let mut s = self.status.lock().unwrap();
            if self.busy && s.result.is_none() {
                let share = if s.total > 0 { s.done as f32 / s.total as f32 } else { 0.0 };
                ui.add(theme::progress(share, s.text.as_str()));
                ui.ctx().request_repaint_after(Duration::from_millis(200));
            }
            if let Some(result) = &s.result {
                let (color, text) = match result {
                    Ok(t) => (theme::GOOD_TEXT, t.as_str()),
                    Err(e) => (theme::BAD_TEXT, e.as_str()),
                };
                ui.label(RichText::new(text).color(color));
            }
            let resend = s.unsent.clone().filter(|_| !self.busy);
            if let Some(release) = resend
                && ui.button("Discord-Meldung erneut senden").clicked()
            {
                self.busy = true;
                (s.result, s.text, s.done, s.total) = (None, "Sende die Discord-Meldung".into(), 0, 0);
                let status = self.status.clone();
                std::thread::spawn(move || {
                    let result = announce(&release)
                        .map(|()| format!("Discord-Meldung zu {} gesendet", release.version))
                        .map_err(|e| {
                            adapter::log_error(&format!("Discord-Meldung zu {} {} fehlgeschlagen: {e}", release.mod_id, release.version));
                            format!("Discord-Meldung fehlgeschlagen: {e}")
                        });
                    let mut s = status.lock().unwrap();
                    if result.is_ok() {
                        s.unsent = None;
                    }
                    s.result = Some(result);
                });
            }
            let finished = self.busy && s.result.is_some();
            let published = matches!(s.result, Some(Ok(_)));
            drop(s);
            if finished {
                self.busy = false;
                if published {
                    // Suggests the number after the one just published.
                    self.version.clear();
                    self.load_versions();
                }
            }
        });
    }
}

pub fn run() -> eframe::Result {
    let viewport = egui::ViewportBuilder::default().with_title("Auenburg+ Hub: Veröffentlichen").with_inner_size([560.0, 640.0]);
    eframe::run_native(
        "AUBLst Publish",
        eframe::NativeOptions { viewport, ..Default::default() },
        Box::new(|cc| {
            cc.egui_ctx.set_theme(egui::Theme::Dark);
            cc.egui_ctx.set_visuals_of(egui::Theme::Dark, theme::visuals());
            cc.egui_ctx.set_fonts(theme::fonts());
            Ok(Box::new(PublishApp::new()))
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_announcement_carries_version_and_changelog_and_stays_in_discords_limit() {
        let v = announcement("0.2.3", "- Neuer AB-AS");
        assert_eq!(v["embeds"][0]["title"], "Auenburg+ 0.2.3");
        assert_eq!(v["embeds"][0]["description"], "**Changelog**\n- Neuer AB-AS");
        let long = announcement("1", &"ä".repeat(5000));
        assert!(long["embeds"][0]["description"].as_str().unwrap().chars().count() <= 4096);
    }

    #[test]
    fn the_next_version_follows_the_highest_published_one() {
        let releases = json!({ "channels": [
            { "mod_id": "Sub", "name": "Test", "versions": [
                { "version": "0.1.10", "status": "published", "published_at": "2026-11-28 20:00:00" },
                { "version": "0.2.0", "status": "draft", "published_at": null },
            ]},
            { "mod_id": "Sub", "name": "Stabil", "versions": [
                { "version": "0.1.9", "status": "published", "published_at": "2026-11-29 01:00:00" },
            ]},
            { "mod_id": "Other", "name": "Test", "versions": [
                { "version": "3.0", "status": "published", "published_at": "2026-11-27 00:00:00" },
            ]},
        ]});
        let list = published(&releases);
        let sub: Vec<&str> = list.iter().filter(|p| p.mod_id == "Sub").map(|p| p.version.as_str()).collect();
        assert_eq!(sub, ["0.1.9", "0.1.10"], "newest first, drafts left out");
        assert_eq!(list[0].channel, "Stabil");
        assert_eq!(next_version(sub.into_iter()).as_deref(), Some("0.1.11"), "by number, not by date or text");
        assert_eq!(next_version(["1.0-beta", "0.4"].into_iter()).as_deref(), Some("0.5"));
        assert_eq!(next_version(std::iter::empty()), None);
    }

    #[test]
    fn the_working_copy_ships_under_its_release_folder() {
        assert_eq!(default_target("AUBMP Hypax Submod WIP"), "AUBMP Hypax Submod");
        assert_eq!(default_target("AUBMP Hypax Submod"), "AUBMP Hypax Submod");
        assert_eq!(default_target("WIP Tools"), "WIP Tools", "only the suffix");

        let root = std::env::temp_dir().join(format!("aublst-wip-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let info = |name: &str| {
            let text = format!("<e4mod>\n    <mod name=\"{name}\" author=\"hypax\" major=\"1\"/>\n</e4mod>");
            let bytes: Vec<u8> = [0xFF, 0xFE].into_iter().chain(text.encode_utf16().flat_map(u16::to_le_bytes)).collect();
            fs::write(root.join("e4mod.info"), bytes).unwrap();
        };
        info("Auenburg Hypax Submod WIP");
        assert_eq!(wip_name(&root).as_deref(), Some("Auenburg Hypax Submod WIP"));
        info("Auenburg Hypax Submod");
        assert_eq!(wip_name(&root), None);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn delta_uploads_only_what_aubmp_lacks() {
        let root = std::env::temp_dir().join(format!("aublst-publish-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let put = |rel: &str, text: &str| {
            let path = root.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        put("AUBMP/Maps/karte.e4m", "karte");
        put("AUBMP/Units/rtw.e4p", "rtw");
        put("AUBMP/Units/alt.txt", "alt");
        put("Sub/Maps/karte.e4m", "karte");
        put("Sub/Units/rtw.e4p", "rtw neu");
        put("Sub/Units/kopie.e4p", "rtw");
        put("Sub/Units/neu.txt", "neu");
        put("Sub/Units/neu2.txt", "neu");
        put("Sub/.git/HEAD", "ref");
        put("Sub/LST.sync", "läuft");
        put("AUBMP/e4mod.key", "key");
        put("Sub/e4mod.key", "key");
        put("Sub/Models/RTW/Texture Studio Sicherung/Aufbau 1796.png", "alt");
        put("Sub/Models/Misc/streuer.bak", "alt");
        put("Sub/Scripts/__pycache__/build.cpython-312.pyc", "pyc");
        put("Sub/Textures/_gradient - Kopie.tga", "licht");

        let mut cache = HashCache::load(root.join("cache.json"));
        let d = delta(&root.join("Sub"), &root.join("AUBMP"), &mut cache, &|_, _| {}).unwrap();
        assert_eq!((d.same, d.changed, d.added, d.removed), (2, 1, 4, 1));
        assert_eq!(d.files.len(), 7, "no .git, no LST.sync, no tool leftovers, but the Kopie a prototype uses");
        let mut uploads: Vec<&str> = d.upload.iter().map(|u| u.0.as_str()).collect();
        uploads.sort();
        assert_eq!(
            uploads,
            ["Textures/_gradient - Kopie.tga", "Units/neu.txt", "Units/rtw.e4p", "e4mod.key"],
            "moved AUBMP files and duplicates go up once or not at all, e4mod files always"
        );

        let m = mods::parse_manifest(&{
            let mut v = manifest_json(&d, "Sub Release", "AUBMP", "2.1");
            // The server adds the links before a hub sees the manifest.
            for f in v["files"].as_array_mut().unwrap() {
                if f["origin"] == "mod" {
                    f["url"] = json!("https://dl.example/x");
                }
            }
            v
        })
        .unwrap();
        assert_eq!(m.files.iter().filter(|f| f.origin == Origin::Base).count(), 2);
        assert_eq!(m.folder, "Sub Release", "players install where the manifest says, not where it was built");
        assert_eq!(m.keep, KEEP);
        fs::remove_dir_all(&root).unwrap();
    }
}
