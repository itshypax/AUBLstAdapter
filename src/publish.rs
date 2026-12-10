//! `AUBPlusHub.exe --publish`: a small window of its own for the mod author. It checks the
//! mod folder, works out the delta against the local AUBMP, uploads only the files the
//! server lacks and publishes the version or leaves it as a draft. Players never see it.

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use eframe::egui::{self, RichText, vec2};
use serde_json::{Value, json};

use crate::mods::{self, Entry, HashCache, Origin};
use crate::theme::icon;
use crate::{REG_GAME_DIR, adapter, cred, discord, notes, read_setting, theme, with_icon, write_setting};

/// Players' saves and the dispatch config with their own server_path stay theirs.
const KEEP: &[&str] = &["Save/**", "4_LST/*.cfg"];
const CRED_TARGET: &str = "AUBLst Hub/Betreiberschluessel";
/// The Auenburg+ developer switch; a release with it on shows debug commands to players.
const DEV_FLAG_FILE: &str = "Scripts/Game/Command/FOXBFEINIT.script";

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
    /// Files uploaded from somewhere else than the mod folder, by their path in the mod.
    pub sources: HashMap<String, PathBuf>,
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

fn without_wip(name: &str) -> String {
    name.split_whitespace().filter(|w| !w.eq_ignore_ascii_case("wip")).collect::<Vec<_>>().join(" ")
}

/// The `name` attribute of e4mod.info and where it sits in the text.
fn info_name(text: &str) -> Option<(usize, &str)> {
    let start = text.find("<mod name=\"")? + "<mod name=\"".len();
    Some((start, &text[start..start + text[start..].find('"')?]))
}

/// The mod name in e4mod.info as it is and as players get it, without "WIP".
fn release_name(mod_dir: &Path) -> Option<(String, String)> {
    let text = crate::gamecfg::decode(&fs::read(mod_dir.join("e4mod.info")).ok()?).ok()?;
    let (_, name) = info_name(&text)?;
    Some((name.to_string(), without_wip(name)))
}

/// e4mod.info with "WIP" taken out of the name, in the file's own encoding; None when
/// there is nothing to take out.
fn release_info(bytes: &[u8]) -> Option<Vec<u8>> {
    let text = crate::gamecfg::decode(bytes).ok()?;
    let (start, name) = info_name(&text)?;
    let release = without_wip(name);
    if release == name {
        return None;
    }
    let text = format!("{}{release}{}", &text[..start], &text[start + name.len()..]);
    Some(match bytes {
        [0xFF, 0xFE, ..] => [0xFF, 0xFE].into_iter().chain(text.encode_utf16().flat_map(u16::to_le_bytes)).collect(),
        [0xEF, 0xBB, 0xBF, ..] => [0xEF, 0xBB, 0xBF].into_iter().chain(text.bytes()).collect(),
        _ => text.into_bytes(),
    })
}

/// Ships e4mod.info without "WIP" from a copy at `copy`; the author's folder stays as it is.
fn ship_release_info(d: &mut Delta, mod_dir: &Path, copy: &Path, cache: &mut HashCache) -> std::io::Result<()> {
    let Some(f) = d.files.iter_mut().find(|f| f.path.eq_ignore_ascii_case("e4mod.info")) else { return Ok(()) };
    let Some(bytes) = release_info(&fs::read(mod_dir.join(&f.path))?) else { return Ok(()) };
    fs::write(copy, &bytes)?;
    let old = std::mem::replace(&mut f.sha256, cache.hash(copy, false)?);
    (f.size, f.origin) = (bytes.len() as u64, Origin::Mod);
    let (path, size, sha) = (f.path.clone(), f.size, f.sha256.clone());
    // The upload list holds one path per hash: another file with the old bytes takes the entry over.
    let twin = d.files.iter().find(|o| o.sha256 == old && o.origin == Origin::Mod).map(|o| o.path.clone());
    if let Some(entry) = d.upload.iter_mut().find(|u| u.0.eq_ignore_ascii_case(&path)) {
        match twin {
            Some(other) => entry.0 = other,
            None => entry.0.clear(),
        }
    }
    d.upload.retain(|u| !u.0.is_empty());
    d.upload.push((path.clone(), size, sha));
    d.sources.insert(path, copy.to_path_buf());
    Ok(())
}

/// The version players read in the name, "Auenburg+ V0.4.1" gives "0.4.1".
fn name_version(name: &str) -> Option<&str> {
    name.split_whitespace().find_map(|w| w.strip_prefix(['V', 'v']).filter(|v| v.starts_with(|c: char| c.is_ascii_digit())))
}

fn dev_flag_on(mod_dir: &Path) -> bool {
    let path = DEV_FLAG_FILE.split('/').fold(mod_dir.to_path_buf(), |p, part| p.join(part));
    let text = fs::read(path).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
    text.lines().any(|line| {
        let code = line.split("//").next().unwrap_or_default();
        code.chars().filter(|c| !c.is_whitespace()).collect::<String>().contains("ORGL_DEV=true")
    })
}

/// The dispatch configs in 4_LST whose server_path doesn't name `host`, by file name.
fn foreign_configs(mod_dir: &Path, host: &str) -> (usize, Vec<String>) {
    let mut configs: Vec<(String, String)> = fs::read_dir(mod_dir.join("4_LST"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.to_lowercase().ends_with(".cfg"))
        .map(|name| {
            let text = fs::read(mod_dir.join("4_LST").join(&name)).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
            let server = serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')).ok().and_then(|v| v["server_path"].as_str().map(str::to_string));
            (name, server.unwrap_or_default())
        })
        .collect();
    configs.sort();
    let foreign = configs.iter().filter(|(_, server)| !host_of(server).eq_ignore_ascii_case(host)).map(|(name, _)| name.clone()).collect();
    (configs.len(), foreign)
}

fn host_of(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    rest.split(['/', ':']).next().unwrap_or_default()
}

/// The Zentrale's Downloads tab on the server the hub publishes to.
fn zentrale_url(server: &str) -> String {
    let root = server.split_once("/backend/").map_or_else(
        || server.split_once("://").map_or_else(|| server.to_string(), |(scheme, rest)| format!("{scheme}://{}", rest.split('/').next().unwrap_or_default())),
        |(root, _)| root.to_string(),
    );
    format!("{root}/admin/#downloads")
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

/// Every version of the mod on the server, drafts and withdrawn ones too, as (version, status).
fn mod_versions(releases: &Value, mod_id: &str) -> Vec<(String, String)> {
    releases["channels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| c["mod_id"] == mod_id)
        .flat_map(|c| c["versions"].as_array().into_iter().flatten())
        .map(|v| (v["version"].as_str().unwrap_or_default().to_string(), v["status"].as_str().unwrap_or_default().to_string()))
        .collect()
}

/// The mod's channels on the server, public ones first, as (name, public).
fn server_channels(releases: &Value, mod_id: &str) -> Vec<(String, bool)> {
    let mut list: Vec<(String, bool)> = releases["channels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| c["mod_id"] == mod_id)
        .map(|c| (c["name"].as_str().unwrap_or_default().to_string(), c["public"] == true))
        .collect();
    list.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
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

// ------------------------------------------------------------------ upload

/// Who publishes: an operator signed in with Discord, or the operator key as a fallback.
#[derive(Clone, Debug, PartialEq)]
enum Auth {
    Login(String),
    Key(String),
}

impl Auth {
    fn header(&self) -> (&'static str, &str) {
        match self {
            Auth::Login(token) => ("X-Hub-Login", token),
            Auth::Key(key) => ("X-Operator-Key", key),
        }
    }
}

#[derive(Default)]
struct Status {
    text: String,
    done: u64,
    total: u64,
    result: Option<Result<String, String>>,
}

struct Release {
    server: String,
    auth: Auth,
    mod_id: String,
    mod_name: String,
    channel: String,
    version: String,
    notes: String,
    manifest: Value,
    mod_dir: PathBuf,
    sources: HashMap<String, PathBuf>,
    draft: bool,
}

fn put_chunk(http: &ureq::Agent, url: &str, auth: &Auth, bytes: &[u8]) -> Result<(), String> {
    let (name, value) = auth.header();
    let mut res = http
        .put(url)
        .header("User-Agent", "AUBLstHub")
        .header(name, value)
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
/// then the version as a draft, and only then published unless it stays a draft.
fn upload(r: &Release, files: &[(String, u64, String)], status: &Mutex<Status>) -> Result<String, String> {
    let set = |text: String, done: u64, total: u64| {
        let mut s = status.lock().unwrap();
        (s.text, s.done, s.total) = (text, done, total);
    };
    let http = mods::agent(Duration::from_secs(900));
    let auth = Some(r.auth.header());
    set("Frage den Server, was ihm fehlt".into(), 0, 0);
    let list: Vec<Value> = files.iter().map(|(_, size, sha)| json!({ "sha256": sha, "size": size })).collect();
    let start = mods::post_json(&http, &format!("{}/uploads", r.server), auth, &json!({ "files": list }))?;
    let chunk = start["chunk_size"].as_u64().filter(|c| *c > 0).ok_or("Server nennt keine Stückgröße")?;
    let by_hash: HashMap<&str, &str> = files.iter().map(|(path, _, sha)| (sha.as_str(), path.as_str())).collect();
    let missing = start["missing"].as_array().cloned().unwrap_or_default();
    let total: u64 = missing.iter().filter_map(|m| m["size"].as_u64()).sum();
    let mut done = 0;
    for (i, m) in missing.iter().enumerate() {
        let (sha, size) = (m["sha256"].as_str().unwrap_or_default(), m["size"].as_u64().unwrap_or(0));
        let rel = by_hash.get(sha).ok_or("Server fragt nach einer unbekannten Datei")?;
        let path = r.sources.get(*rel).cloned().unwrap_or_else(|| rel.split('/').fold(r.mod_dir.clone(), |p, part| p.join(part)));
        let received: Vec<u64> = m["received"].as_array().into_iter().flatten().filter_map(Value::as_u64).collect();
        let mut file = fs::File::open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        for index in 0..size.div_ceil(chunk) {
            let len = chunk.min(size - index * chunk);
            if !received.contains(&index) {
                set(format!("Lade {rel} hoch ({} von {})", i + 1, missing.len()), done, total);
                let mut buf = vec![0; len as usize];
                file.seek(SeekFrom::Start(index * chunk)).and_then(|_| file.read_exact(&mut buf)).map_err(|e| format!("{rel}: {e}"))?;
                put_chunk(&http, &format!("{}/uploads/{sha}/{index}", r.server), &r.auth, &buf)?;
            }
            done += len;
        }
        mods::post_json(&http, &format!("{}/uploads/{sha}/complete", r.server), auth, &json!({}))?;
    }
    set("Lege die Version an".into(), total, total);
    let body = json!({ "channel": r.channel, "version": r.version, "notes": r.notes, "manifest": r.manifest });
    mods::post_json(&http, &format!("{}/mods/{}/versions", r.server, r.mod_id), auth, &body)?;
    let count = if missing.len() == 1 { "1 Datei".to_string() } else { format!("{} Dateien", missing.len()) };
    if r.draft {
        return Ok(format!("{} {} liegt als Entwurf in {}. {count} hochgeladen. Freigeben geht in der Zentrale.", r.mod_name, r.version, r.channel));
    }
    let published = mods::post_json(&http, &format!("{}/mods/{}/versions/{}/publish", r.server, r.mod_id, r.version), auth, &json!({}))?;
    let mut done = format!("{} {} ist in {} veröffentlicht. {count} hochgeladen.", r.mod_name, r.version, r.channel);
    // The server posts the changelog to Discord; the version is out even when that fails.
    if let Some(e) = published["discord_error"].as_str() {
        adapter::log_error(&format!("Discord-Meldung zu {} {} fehlgeschlagen: {e}", r.mod_id, r.version));
        done += &format!(" Discord-Meldung fehlgeschlagen: {e}. Erneut senden geht in der Zentrale unter Downloads.");
    }
    Ok(done)
}

// ------------------------------------------------------------------ window

/// What a worker thread hands back: None while it runs.
type Slot<T> = Arc<Mutex<Option<Result<T, String>>>>;

/// What the server says about the publisher: the Discord name and the Zentrale's releases.
struct ServerInfo {
    name: Option<String>,
    releases: Value,
}

#[derive(Clone, Copy, PartialEq)]
enum Step {
    Check,
    Version,
    Upload,
    Done,
}

/// The state of the mod folder, read when the window opens or the folder changes.
#[derive(Default)]
struct Checks {
    game_running: bool,
    configs: usize,
    foreign_configs: Vec<String>,
    /// (in e4mod.info, for players)
    name: Option<(String, String)>,
    dev_flag: bool,
    /// The base folder exists and holds files; an empty base would upload the whole mod.
    base_ok: bool,
}

struct PublishApp {
    game_dir: String,
    folders: Vec<String>,
    folder: String,
    /// The folder name in the manifest, so players never get the working copy's name.
    target: String,
    base_folder: String,
    base_label: String,
    mod_id: String,
    channel: String,
    version: String,
    notes: String,
    preview: bool,
    draft: bool,
    step: Step,
    checks: Checks,
    dev_flag_ok: bool,
    login: Option<String>,
    login_job: Option<(Arc<AtomicBool>, Slot<discord::Login>)>,
    login_note: Option<String>,
    key: Option<String>,
    key_input: String,
    /// The author picked the key over Discord.
    use_key: bool,
    delta: Slot<Delta>,
    counting: Arc<Mutex<(usize, usize)>>,
    busy: bool,
    status: Arc<Mutex<Status>>,
    server: Slot<ServerInfo>,
    /// Who the server answer above was asked as.
    server_auth: Option<Auth>,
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
            folder,
            base_folder: read_setting("PublishBase", "AUBMP"),
            base_label: read_setting("PublishBaseLabel", ""),
            mod_id: read_setting("PublishModId", "AUBPlus"),
            channel: read_setting("PublishChannel", "Test"),
            version: String::new(),
            notes: String::new(),
            preview: false,
            draft: false,
            step: Step::Check,
            checks: Checks::default(),
            dev_flag_ok: false,
            login: cred::load(discord::CRED_TARGET),
            login_job: None,
            login_note: None,
            key: cred::load(CRED_TARGET),
            key_input: String::new(),
            use_key: false,
            delta: Arc::default(),
            counting: Arc::default(),
            busy: false,
            status: Arc::default(),
            server: Arc::default(),
            server_auth: None,
            suggested: false,
            game_dir,
        };
        app.list_folders();
        app.refresh();
        app.load_server();
        app
    }

    fn auth(&self) -> Option<Auth> {
        match (&self.login, &self.key) {
            (Some(token), _) if !self.use_key => Some(Auth::Login(token.clone())),
            (_, Some(key)) => Some(Auth::Key(key.clone())),
            _ => None,
        }
    }

    fn load_server(&mut self) {
        self.server_auth = self.auth();
        let slot = self.server.clone();
        *slot.lock().unwrap() = None;
        self.suggested = false;
        let Some(auth) = self.server_auth.clone() else { return };
        std::thread::spawn(move || {
            let server = mods::server();
            let name = match &auth {
                Auth::Login(token) => match mods::fetch_catalog(&server, &[], Some(token)).map(|c| c.login) {
                    Ok(mods::LoginCheck::Valid(name)) => Some(name),
                    _ => None,
                },
                Auth::Key(_) => None,
            };
            // shortcut: the adapter API has no version list, so this asks the Zentrale's
            // action on api.php beside it; give the API its own route once a second client needs one.
            let url = format!("{}?action=admin_mod_releases", server.replace("adapter.php/v1", "api.php"));
            let result = mods::post_json(&mods::agent(Duration::from_secs(15)), &url, Some(auth.header()), &json!({}));
            *slot.lock().unwrap() = Some(result.map(|releases| ServerInfo { name, releases }));
        });
    }

    /// The server's releases once it has answered, an empty list before.
    fn releases(&self) -> Value {
        match self.server.lock().unwrap().as_ref() {
            Some(Ok(info)) => info.releases.clone(),
            _ => Value::Null,
        }
    }

    fn mod_name(&self) -> String {
        let id = self.mod_id.trim();
        self.releases()["mod_names"][id].as_str().unwrap_or(id).to_string()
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

    /// Reads the folder's state again and starts the delta.
    fn refresh(&mut self) {
        let mod_dir = self.mods_dir().join(&self.folder);
        let (configs, foreign_configs) = foreign_configs(&mod_dir, host_of(&mods::server()));
        let base_ok = fs::read_dir(self.mods_dir().join(&self.base_folder)).is_ok_and(|mut d| d.next().is_some());
        self.checks = Checks { game_running: adapter::game_running(), configs, foreign_configs, name: release_name(&mod_dir), dev_flag: dev_flag_on(&mod_dir), base_ok };
        self.dev_flag_ok = false;
        *self.delta.lock().unwrap() = None;
        if self.folder != self.base_folder {
            self.compute();
        }
    }

    fn compute(&mut self) {
        // Fresh slots: a run for the folder picked before writes into one nobody reads any more.
        (self.delta, self.counting) = (Arc::default(), Arc::default());
        let (mod_dir, base_dir) = (self.mods_dir().join(&self.folder), self.mods_dir().join(&self.base_folder));
        let (slot, counting) = (self.delta.clone(), self.counting.clone());
        std::thread::spawn(move || {
            let mut cache = HashCache::load(adapter::beside_exe("hashcache.json"));
            static RUN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let run = RUN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let copy = std::env::temp_dir().join(format!("AUBLst Publish {} {run} e4mod.info", std::process::id()));
            let result = delta(&mod_dir, &base_dir, &mut cache, &|i, n| *counting.lock().unwrap() = (i, n))
                .and_then(|mut d| ship_release_info(&mut d, &mod_dir, &copy, &mut cache).map(|()| d))
                .map_err(|e| e.to_string());
            let _ = cache.save();
            *slot.lock().unwrap() = Some(result);
        });
    }

    fn publish(&mut self) {
        let Some(auth) = self.auth() else { return };
        let guard = self.delta.lock().unwrap();
        let Some(Ok(d)) = guard.as_ref() else { return };
        let release = Release {
            server: mods::server(),
            auth,
            mod_id: self.mod_id.trim().into(),
            mod_name: self.mod_name(),
            channel: self.channel.trim().into(),
            version: self.version.trim().into(),
            notes: self.notes.trim().into(),
            manifest: manifest_json(d, self.target.trim(), &self.base_folder, self.base_label.trim()),
            mod_dir: self.mods_dir().join(&self.folder),
            sources: d.sources.clone(),
            draft: self.draft,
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

    fn target_ok(&self) -> bool {
        let t = self.target.trim();
        mods::folder_name(t) && !t.eq_ignore_ascii_case(&self.base_folder)
    }

    fn steps(&self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 18.0;
            for (n, (step, name)) in [(Step::Check, "Stand prüfen"), (Step::Version, "Version"), (Step::Upload, "Hochladen")].into_iter().enumerate() {
                let current = self.step == step || (self.step == Step::Done && step == Step::Upload);
                let color = if current { theme::STRONG } else { theme::DIM };
                let text = RichText::new(format!("{} {name}", n + 1)).color(color);
                ui.label(if current { text.family(theme::semibold()) } else { text });
            }
        });
        ui.separator();
    }

    // ------------------------------------------------------------- sign-in

    fn signed_in(&mut self, ui: &mut egui::Ui) {
        let done = self.login_job.as_ref().and_then(|(_, slot)| slot.lock().unwrap().take());
        if let Some(result) = done {
            self.login_job = None;
            match result.and_then(|l| cred::store(discord::CRED_TARGET, &l.token).map(|()| l.token)) {
                Ok(token) => {
                    self.login = Some(token);
                    self.use_key = false;
                    self.load_server();
                }
                Err(e) => self.login_note = Some(e),
            }
        }
        let answer = match self.server.lock().unwrap().as_ref() {
            None => None,
            Some(Ok(info)) => Some(Ok(info.name.clone())),
            Some(Err(e)) => Some(Err(e.clone())),
        };
        let line = |ui: &mut egui::Ui, color, text: String| ui.label(RichText::new(text).color(color));
        match (&self.server_auth, answer) {
            (_, _) if self.login_job.is_some() => {
                line(ui, theme::DIM, "Warte auf die Anmeldung im Browser".into());
                ui.ctx().request_repaint_after(Duration::from_millis(200));
                if ui.button("Abbrechen").clicked()
                    && let Some((cancel, _)) = self.login_job.take()
                {
                    cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                return;
            }
            (Some(_), None) => {
                line(ui, theme::DIM, "Frage den Server nach deinen Rechten".into());
                ui.ctx().request_repaint_after(Duration::from_millis(200));
                return;
            }
            (Some(Auth::Login(_)), Some(Ok(name))) => {
                let who = name.map_or_else(|| "Mit Discord angemeldet".to_string(), |n| format!("Mit Discord angemeldet als {n}"));
                line(ui, theme::GOOD_TEXT, format!("{who}, Betreiber"));
                return;
            }
            (Some(Auth::Key(_)), Some(Ok(_))) => {
                ui.horizontal(|ui| {
                    line(ui, theme::TEXT, "Mit Betreiberschlüssel".into());
                    if ui.add_enabled(!self.busy, egui::Button::new("Schlüssel vergessen")).clicked() {
                        cred::forget(CRED_TARGET);
                        self.key = None;
                        self.use_key = false;
                        self.load_server();
                    }
                });
                return;
            }
            (Some(Auth::Login(_)), Some(Err(e))) => {
                line(ui, theme::BAD_TEXT, e);
            }
            (Some(Auth::Key(_)), Some(Err(e))) => {
                line(ui, theme::BAD_TEXT, e);
                if ui.button("Anderen Schlüssel eingeben").clicked() {
                    cred::forget(CRED_TARGET);
                    self.key = None;
                    self.load_server();
                }
                return;
            }
            (None, _) => {}
        }
        if let Some(note) = &self.login_note {
            line(ui, theme::BAD_TEXT, note.clone());
        }
        ui.horizontal_wrapped(|ui| {
            let again = if self.login.is_some() { "Mit anderem Discord-Konto anmelden" } else { "Mit Discord anmelden" };
            if ui.button(with_icon(icon::DISCORD, again)).clicked() {
                let (cancel, slot): (Arc<AtomicBool>, Slot<discord::Login>) = (Arc::default(), Arc::default());
                let (c, s) = (cancel.clone(), slot.clone());
                std::thread::spawn(move || *s.lock().unwrap() = Some(discord::login(&mods::server(), false, c, crate::shell_open)));
                self.login_job = Some((cancel, slot));
                self.login_note = None;
            }
        });
        if self.key.is_none() {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Oder mit Betreiberschlüssel").color(theme::DIM));
                ui.add(egui::TextEdit::singleline(&mut self.key_input).password(true).hint_text("Betreiberschlüssel").desired_width(200.0));
                if ui.add_enabled(!self.key_input.trim().is_empty(), egui::Button::new("Speichern")).clicked() {
                    let key = self.key_input.trim().to_string();
                    match cred::store(CRED_TARGET, &key) {
                        Ok(()) => {
                            self.key = Some(key);
                            self.use_key = true;
                            self.load_server();
                        }
                        Err(e) => self.login_note = Some(e),
                    }
                    self.key_input.clear();
                }
            });
        } else if matches!(self.server_auth, Some(Auth::Login(_))) && ui.button("Mit Betreiberschlüssel weiter").clicked() {
            self.use_key = true;
            self.load_server();
        }
    }

    // ------------------------------------------------------------- step 1

    fn check_page(&mut self, ui: &mut egui::Ui) {
        self.signed_in(ui);
        ui.add_space(4.0);
        ui.label(RichText::new("Was soll raus?").size(15.0).color(theme::STRONG));
        let before = (self.folder.clone(), self.base_folder.clone());
        egui::Grid::new("what").num_columns(2).spacing(vec2(14.0, 8.0)).show(ui, |ui| {
            ui.label("Spielordner");
            ui.add(egui::Label::new(&self.game_dir).truncate());
            ui.end_row();
            ui.label("Mod-Ordner");
            ui.vertical(|ui| {
                egui::ComboBox::from_id_salt("folder").width(320.0).selected_text(self.folder.as_str()).show_ui(ui, |ui| {
                    for f in &self.folders {
                        ui.selectable_value(&mut self.folder, f.clone(), f);
                    }
                });
                let base = format!("{} {}", self.base_folder, self.base_label.trim());
                let text = format!("Spieler bekommen ihn als „{}“, gegen {}.", self.target.trim(), base.trim());
                ui.label(RichText::new(text).size(11.5).color(theme::DIM));
            });
            ui.end_row();
        });
        egui::CollapsingHeader::new("Weitere Einstellungen (Zielordner, Basis, AUBMP-Version, Mod-ID)").show(ui, |ui| {
            egui::Grid::new("more").num_columns(2).spacing(vec2(14.0, 8.0)).show(ui, |ui| {
                ui.label("Zielordner bei Spielern");
                ui.add(egui::TextEdit::singleline(&mut self.target).hint_text("Ordner unter Mods").desired_width(300.0));
                ui.end_row();
                ui.label("Basis");
                egui::ComboBox::from_id_salt("base").width(300.0).selected_text(self.base_folder.as_str()).show_ui(ui, |ui| {
                    for f in &self.folders {
                        ui.selectable_value(&mut self.base_folder, f.clone(), f);
                    }
                });
                ui.end_row();
                ui.label("AUBMP-Version");
                ui.add(egui::TextEdit::singleline(&mut self.base_label).hint_text("z. B. 1.1").desired_width(300.0));
                ui.end_row();
                ui.label("Mod-ID");
                ui.add(egui::TextEdit::singleline(&mut self.mod_id).hint_text("wie in der Config").desired_width(300.0));
                ui.end_row();
            });
        });
        if self.folder != before.0 {
            self.target = default_target(&self.folder);
        }
        if (self.folder.clone(), self.base_folder.clone()) != before {
            self.refresh();
        }

        ui.add_space(4.0);
        let check = |ui: &mut egui::Ui, ok: bool, title: String, detail: Option<String>| {
            ui.horizontal_top(|ui| {
                let (glyph, color) = if ok { (icon::GOOD, theme::GOOD_TEXT) } else { (icon::WARN, theme::BAD_TEXT) };
                ui.label(RichText::new(glyph).color(color));
                ui.vertical(|ui| {
                    ui.label(RichText::new(title).color(if ok { theme::TEXT } else { theme::BAD_TEXT }));
                    if let Some(detail) = detail {
                        ui.label(RichText::new(detail).size(11.5).color(theme::DIM));
                    }
                });
            });
        };
        let c = &self.checks;
        let game = if c.game_running { "Emergency 4 läuft noch, bitte schließen" } else { "Emergency 4 ist geschlossen" };
        check(ui, !c.game_running, game.into(), None);
        if c.configs > 0 {
            let host = host_of(&mods::server()).to_string();
            if c.foreign_configs.is_empty() {
                check(ui, true, format!("Leitstellen-Config zeigt auf {host}"), Some(format!("4_LST, {} Datei(en)", c.configs)));
            } else {
                check(ui, false, format!("Leitstellen-Config zeigt nicht auf {host}"), Some(c.foreign_configs.iter().map(|n| format!("4_LST/{n}")).collect::<Vec<_>>().join(", ")));
            }
        }
        if let Some((file, release)) = &c.name {
            if release.to_lowercase().contains("wip") {
                check(ui, false, format!("Name im Spiel enthält noch WIP: „{release}“"), Some("Der Hub nimmt nur ein freistehendes WIP heraus, bitte e4mod.info anpassen.".into()));
            } else {
                let detail = (file != release).then(|| format!("In e4mod.info steht „{file}“. Das WIP nimmt der Hub beim Hochladen heraus."));
                check(ui, true, format!("Name im Spiel wird „{release}“"), detail);
            }
        } else {
            check(ui, false, format!("In {} fehlt e4mod.info oder sie lässt sich nicht lesen.", self.folder), None);
        }
        if c.dev_flag {
            check(ui, self.dev_flag_ok, "Entwickler-Schalter ist an: ORGL_DEV = true".into(), Some(DEV_FLAG_FILE.into()));
            ui.checkbox(&mut self.dev_flag_ok, "Absichtlich so veröffentlichen");
        }
        if !self.target_ok() {
            check(ui, false, "Der Zielordner muss ein gültiger Ordnername sein und darf nicht die Basis sein.".into(), None);
        }
        if self.folder == self.base_folder {
            check(ui, false, "Mod-Ordner und Basis sind derselbe Ordner.".into(), None);
        } else if !c.base_ok {
            check(ui, false, format!("Die Basis {} fehlt oder ist leer.", self.base_folder), None);
        }

        let computing = Arc::strong_count(&self.delta) > 1;
        match self.delta.lock().unwrap().as_ref() {
            None if computing => {
                let (i, n) = *self.counting.lock().unwrap();
                ui.add(theme::progress(if n > 0 { i as f32 / n as f32 } else { 0.0 }, format!("Vergleiche mit {}, {i} von {n} Dateien", self.base_folder)));
                ui.ctx().request_repaint_after(Duration::from_millis(200));
            }
            Some(Err(e)) => {
                ui.label(RichText::new(e).color(theme::BAD_TEXT));
            }
            _ => {}
        }
        let has_delta = matches!(self.delta.lock().unwrap().as_ref(), Some(Ok(_)));
        let named = self.checks.name.as_ref().is_some_and(|(_, release)| !release.to_lowercase().contains("wip"));
        let checks_ok = !self.checks.game_running
            && named
            && self.checks.base_ok
            && self.folder != self.base_folder
            && self.checks.foreign_configs.is_empty()
            && (!self.checks.dev_flag || self.dev_flag_ok)
            && self.target_ok()
            && !self.mod_id.trim().is_empty()
            && !self.base_label.trim().is_empty();
        let ready = has_delta && checks_ok && matches!(self.server.lock().unwrap().as_ref(), Some(Ok(_)));
        ui.horizontal(|ui| {
            if ui.add_enabled(!computing, egui::Button::new(with_icon(icon::REFRESH, "Erneut prüfen"))).clicked() {
                self.refresh();
            }
            let hover = "Erst muss die Prüfung durch sein, die AUBMP-Version gesetzt und die Anmeldung als Betreiber geklappt haben.";
            let next = egui::Button::new(RichText::new("Weiter").color(theme::ON_PRIMARY)).fill(theme::PRIMARY);
            if ui.add_enabled(ready, next).on_disabled_hover_text(hover).clicked() {
                self.step = Step::Version;
            }
        });
    }

    // ------------------------------------------------------------- step 2

    fn version_page(&mut self, ui: &mut egui::Ui) {
        let releases = self.releases();
        let mod_id = self.mod_id.trim().to_string();
        let mine: Vec<Published> = published(&releases).into_iter().filter(|p| p.mod_id == mod_id).collect();
        let all = mod_versions(&releases, &mod_id);
        if !self.suggested {
            self.suggested = true;
            if self.version.trim().is_empty() {
                // Drafts and withdrawn versions count: the server takes a number once.
                self.version = next_version(all.iter().map(|(v, _)| v.as_str())).unwrap_or_default();
            }
        }
        let taken = all.iter().filter(|(v, _)| v == self.version.trim()).map(|(_, s)| s.as_str()).collect::<Vec<_>>();
        let blocked = taken.iter().any(|s| *s != "draft");
        let channels = server_channels(&releases, &mod_id);
        if !channels.is_empty() && !channels.iter().any(|(name, _)| *name == self.channel) {
            // A private channel when the saved one is gone, so a mix-up doesn't go out to everyone.
            self.channel = channels.iter().find(|(_, public)| !public).unwrap_or(&channels[0]).0.clone();
        }
        ui.label(RichText::new(format!("{} {}", self.mod_name(), self.version.trim())).size(17.0).color(theme::STRONG));
        if let Some(Ok(d)) = self.delta.lock().unwrap().as_ref() {
            let text = format!("{} Dateien, davon {} neu oder geändert, {:.1} MB zum Hochladen.", d.files.len(), d.upload.len(), d.upload_bytes() as f64 / 1048576.0);
            ui.label(RichText::new(text).color(theme::DIM));
        }
        egui::Grid::new("version").num_columns(2).spacing(vec2(14.0, 10.0)).show(ui, |ui| {
            ui.label("Kanal");
            ui.vertical(|ui| {
                if channels.is_empty() {
                    ui.add(egui::TextEdit::singleline(&mut self.channel).hint_text("z. B. Test").desired_width(160.0));
                    ui.label(RichText::new("Den ersten Kanal legt das Hochladen privat an.").size(11.5).color(theme::DIM));
                } else {
                    ui.horizontal(|ui| {
                        for (name, public) in &channels {
                            let text = format!("{name} {}", if *public { "öffentlich" } else { "privat" });
                            ui.selectable_value(&mut self.channel, name.clone(), text);
                        }
                    });
                    ui.label(RichText::new("Kanäle legst du in der Zentrale an.").size(11.5).color(theme::DIM));
                }
            });
            ui.end_row();
            ui.label("Version");
            ui.vertical(|ui| {
                ui.add(egui::TextEdit::singleline(&mut self.version).hint_text("z. B. 0.4.2").desired_width(120.0));
                let date = |at: &str| at.get(..10).map(|d| format!("{}.{}.", &d[8..10], &d[5..7])).unwrap_or_default();
                let shown: Vec<String> = mine.iter().take(3).map(|p| format!("{} {}, {}", p.version, p.channel, date(&p.at))).collect();
                let mut text = if shown.is_empty() { "Noch keine Version veröffentlicht.".to_string() } else { format!("Zuletzt: {}", shown.join(" · ")) };
                if let Some(v) = self.checks.name.as_ref().and_then(|(_, release)| name_version(release)) {
                    text += &format!(" In e4mod.info steht V{v}.");
                }
                ui.add(egui::Label::new(RichText::new(text).size(11.5).color(theme::DIM)).wrap());
                if blocked {
                    ui.label(RichText::new(format!("Version {} gibt es schon.", self.version.trim())).color(theme::BAD_TEXT));
                } else if !taken.is_empty() {
                    let text = format!("Ein Entwurf {} liegt schon auf dem Server, Hochladen ersetzt ihn.", self.version.trim());
                    ui.label(RichText::new(text).color(theme::WARN_TEXT));
                }
            });
            ui.end_row();
            ui.label("Hinweise");
            ui.vertical(|ui| {
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut self.preview, false, "Schreiben");
                    ui.selectable_value(&mut self.preview, true, "Vorschau");
                });
                if self.preview {
                    egui::Frame::new().fill(theme::FIELD).inner_margin(8).corner_radius(4).show(ui, |ui| {
                        ui.set_min_size(vec2(360.0, 150.0));
                        crate::notes_view(ui, &self.notes);
                    });
                } else {
                    ui.add(egui::TextEdit::multiline(&mut self.notes).desired_rows(8).desired_width(360.0));
                }
                ui.label(RichText::new("# Abschnitt, - Punkt, **fett**. Später in der Zentrale änderbar.").size(11.0).color(theme::HINT));
            });
            ui.end_row();
        });
        let ready = !self.version.trim().is_empty() && !self.channel.trim().is_empty() && !blocked;
        ui.horizontal(|ui| {
            if ui.button("Zurück").clicked() {
                self.step = Step::Check;
            }
            let next = egui::Button::new(RichText::new("Weiter").color(theme::ON_PRIMARY)).fill(theme::PRIMARY);
            if ui.add_enabled(ready, next).on_disabled_hover_text("Kanal und Version angeben.").clicked() {
                self.step = Step::Upload;
            }
        });
    }

    // ------------------------------------------------------------- step 3

    fn upload_page(&mut self, ui: &mut egui::Ui) {
        let channel = self.channel.trim().to_string();
        let version = self.version.trim().to_string();
        ui.label(RichText::new(format!("{} {version} in {channel}", self.mod_name())).size(17.0).color(theme::STRONG));
        let (count, mb) = match self.delta.lock().unwrap().as_ref() {
            Some(Ok(d)) => (d.upload.len(), d.upload_bytes() as f64 / 1048576.0),
            _ => (0, 0.0),
        };
        let blocks = notes::parse(&self.notes);
        let sections = blocks.iter().filter(|b| matches!(b, notes::Block::Heading(_))).count();
        let points = blocks.iter().filter(|b| matches!(b, notes::Block::Point(_))).count();
        egui::Grid::new("summary").num_columns(2).spacing(vec2(14.0, 6.0)).show(ui, |ui| {
            ui.label(RichText::new("Hochzuladen").color(theme::DIM));
            ui.label(format!("{count} Dateien, {mb:.1} MB"));
            ui.end_row();
            ui.label(RichText::new("Bei Spielern").color(theme::DIM));
            ui.label(format!("Mods\\{}, braucht {} {}", self.target.trim(), self.base_folder, self.base_label.trim()));
            ui.end_row();
            ui.label(RichText::new("Hinweise").color(theme::DIM));
            ui.label(if blocks.is_empty() { "keine".to_string() } else { format!("{sections} Abschnitte, {points} Punkte") });
            ui.end_row();
        });
        let public = server_channels(&self.releases(), self.mod_id.trim()).iter().any(|(name, public)| *name == channel && *public);
        let who = if public { format!("Jeder Hub sieht {version} sofort.") } else { format!("Tester mit Code oder Tester-Rolle sehen {version} sofort.") };
        ui.add_enabled_ui(!self.busy, |ui| {
            for (draft, title, detail) in [
                (false, "Gleich veröffentlichen", who.as_str()),
                (true, "Nur als Entwurf hochladen", "Niemand sieht ihn. Freigeben, Hinweise ändern oder löschen geht in der Zentrale."),
            ] {
                ui.radio_value(&mut self.draft, draft, title);
                ui.indent(title, |ui| ui.label(RichText::new(detail).size(11.5).color(theme::DIM)));
            }
        });
        let s = self.status.lock().unwrap();
        if self.busy && s.result.is_none() {
            let share = if s.total > 0 { s.done as f32 / s.total as f32 } else { 0.0 };
            ui.add(theme::progress(share, s.text.as_str()));
            ui.ctx().request_repaint_after(Duration::from_millis(200));
        }
        let failed = match &s.result {
            Some(Err(e)) => Some(e.clone()),
            _ => None,
        };
        let finished = self.busy && s.result.is_some();
        let ok = matches!(s.result, Some(Ok(_)));
        drop(s);
        if let Some(e) = failed {
            ui.label(RichText::new(format!("{e} Ein neuer Versuch macht dort weiter, wo es aufgehört hat.")).color(theme::BAD_TEXT));
        }
        if finished {
            self.busy = false;
            if ok {
                self.step = Step::Done;
            }
        }
        ui.horizontal(|ui| {
            if ui.add_enabled(!self.busy, egui::Button::new("Zurück")).clicked() {
                self.step = Step::Version;
            }
            let go = egui::Button::new(RichText::new(with_icon(icon::DOWNLOAD, "Hochladen")).color(theme::ON_PRIMARY)).fill(theme::PRIMARY);
            if ui.add_enabled(!self.busy, go).clicked() {
                self.publish();
            }
        });
    }

    fn done_page(&mut self, ui: &mut egui::Ui) {
        if let Some(Ok(text)) = &self.status.lock().unwrap().result {
            ui.label(RichText::new(text).size(15.0).color(theme::GOOD_TEXT));
        }
        if let Some((file, release)) = &self.checks.name
            && file != release
        {
            ui.label(RichText::new(format!("Dein Ordner {} ist unverändert, das WIP bleibt drin.", self.folder)).color(theme::DIM));
        }
        ui.horizontal(|ui| {
            if ui.button(with_icon(icon::OPEN, "In der Zentrale öffnen")).clicked() {
                crate::shell_open(&zentrale_url(&mods::server()));
            }
            if ui.button("Nächste Version").clicked() {
                self.step = Step::Check;
                self.version.clear();
                self.notes.clear();
                self.draft = false;
                *self.status.lock().unwrap() = Status::default();
                self.refresh();
                self.load_server();
            }
        });
    }
}

impl eframe::App for PublishApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::CentralPanel::default().frame(egui::Frame::new().fill(theme::BG).inner_margin(16)).show(ui, |ui| {
            // Long release notes push the buttons below the window edge.
            egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                ui.spacing_mut().item_spacing = vec2(8.0, 10.0);
                self.steps(ui);
                match self.step {
                    Step::Check => self.check_page(ui),
                    Step::Version => self.version_page(ui),
                    Step::Upload => self.upload_page(ui),
                    Step::Done => self.done_page(ui),
                }
            });
        });
    }
}

pub fn run() -> eframe::Result {
    let viewport = egui::ViewportBuilder::default().with_title("Auenburg+ Hub: Veröffentlichen").with_inner_size([600.0, 680.0]);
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
        info("Auenburg+ V0.4.1 WIP");
        assert_eq!(release_name(&root), Some(("Auenburg+ V0.4.1 WIP".into(), "Auenburg+ V0.4.1".into())));
        assert_eq!(name_version("Auenburg+ V0.4.1"), Some("0.4.1"));
        assert_eq!(name_version("Wache Vier"), None);
        info("Auenburg+ V0.4.1");
        assert_eq!(release_name(&root), Some(("Auenburg+ V0.4.1".into(), "Auenburg+ V0.4.1".into())));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn players_get_e4mod_info_without_wip_and_the_folder_stays() {
        let root = std::env::temp_dir().join(format!("aublst-strip-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for dir in ["Base", "Sub"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        let utf16 = |text: &str| -> Vec<u8> { [0xFF, 0xFE].into_iter().chain(text.encode_utf16().flat_map(u16::to_le_bytes)).collect() };
        let original = utf16("<e4mod>\n    <mod name=\"Auenburg+ V0.4.1 WIP\" author=\"hypax\"/>\n</e4mod>");
        fs::write(root.join("Sub/e4mod.info"), &original).unwrap();
        fs::write(root.join("Sub/a.txt"), "a").unwrap();
        fs::create_dir_all(root.join("Sub/old")).unwrap();
        fs::write(root.join("Sub/old/e4mod.info"), &original).unwrap();

        let mut cache = HashCache::load(root.join("cache.json"));
        let mut d = delta(&root.join("Sub"), &root.join("Base"), &mut cache, &|_, _| {}).unwrap();
        let before = d.upload.iter().find(|u| u.0 == "e4mod.info").unwrap().2.clone();
        let copy = root.join("release.info");
        ship_release_info(&mut d, &root.join("Sub"), &copy, &mut cache).unwrap();

        assert_eq!(fs::read(root.join("Sub/e4mod.info")).unwrap(), original, "the author's file is untouched");
        let shipped = fs::read(&copy).unwrap();
        assert_eq!(shipped, utf16("<e4mod>\n    <mod name=\"Auenburg+ V0.4.1\" author=\"hypax\"/>\n</e4mod>"));
        let up: Vec<_> = d.upload.iter().filter(|u| u.0 == "e4mod.info").collect();
        assert_eq!(up.len(), 1);
        assert_ne!(up[0].2, before);
        assert_eq!(up[0].1, shipped.len() as u64);
        assert_eq!(d.sources.get("e4mod.info"), Some(&copy));
        assert!(d.upload.contains(&("old/e4mod.info".to_string(), original.len() as u64, before.clone())), "a file with the old bytes still goes up");
        let entry = d.files.iter().find(|f| f.path == "e4mod.info").unwrap();
        assert_eq!((entry.sha256.as_str(), entry.size), (up[0].2.as_str(), up[0].1), "the manifest names the shipped bytes");

        assert_eq!(release_info(b"<mod name=\"Fertig\"/>"), None, "nothing to take out, nothing to ship");
        assert_eq!(release_info(b"<mod name=\"wip Test\"/>").as_deref(), Some(&b"<mod name=\"Test\"/>"[..]));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_checks_find_the_dev_switch_and_foreign_servers() {
        let root = std::env::temp_dir().join(format!("aublst-checks-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let put = |rel: &str, text: &str| {
            let path = root.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        assert!(!dev_flag_on(&root), "no file, no switch");
        put(DEV_FLAG_FILE, "// const bool ORGL_DEV = true;\nconst bool ORGL_DEV = false;\n");
        assert!(!dev_flag_on(&root), "a comment doesn't count");
        put(DEV_FLAG_FILE, "const bool  ORGL_DEV =true; // dev\n");
        assert!(dev_flag_on(&root));

        assert_eq!(foreign_configs(&root, "game.aublst.de"), (0, vec![]));
        put("4_LST/AUBMP.cfg", "\u{feff}{\"server_path\":\"https://game.aublst.de/backend/api.php\"}");
        put("4_LST/notes.txt", "x");
        assert_eq!(foreign_configs(&root, "game.aublst.de"), (1, vec![]));
        put("4_LST/Lokal.cfg", "{\"server_path\":\"http://localhost:8080/backend/api.php\"}");
        assert_eq!(foreign_configs(&root, "game.aublst.de"), (2, vec!["Lokal.cfg".to_string()]));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn channels_and_links_come_from_the_server() {
        let releases = json!({ "channels": [
            { "mod_id": "AUBPlus", "name": "Testing", "public": false },
            { "mod_id": "AUBPlus", "name": "Stabil", "public": true },
            { "mod_id": "Other", "name": "Alpha", "public": true },
        ]});
        assert_eq!(server_channels(&releases, "AUBPlus"), [("Stabil".to_string(), true), ("Testing".to_string(), false)]);
        assert!(server_channels(&Value::Null, "AUBPlus").is_empty());
        let releases = json!({ "channels": [
            { "mod_id": "AUBPlus", "versions": [{ "version": "0.4.1", "status": "published" }, { "version": "0.4.3", "status": "withdrawn" }] },
            { "mod_id": "AUBPlus", "versions": [{ "version": "0.4.4", "status": "draft" }] },
            { "mod_id": "Other", "versions": [{ "version": "9.0", "status": "published" }] },
        ]});
        let all = mod_versions(&releases, "AUBPlus");
        assert_eq!(all.len(), 3);
        assert_eq!(next_version(all.iter().map(|(v, _)| v.as_str())).as_deref(), Some("0.4.5"), "a draft or withdrawn number is taken too");
        assert_eq!(zentrale_url("https://game.aublst.de/backend/adapter.php/v1"), "https://game.aublst.de/admin/#downloads");
        assert_eq!(zentrale_url("http://localhost:8080/x/v1"), "http://localhost:8080/admin/#downloads");
        assert_eq!(host_of("http://localhost:8080/backend"), "localhost");
        assert_eq!(Auth::Login("t".into()).header(), ("X-Hub-Login", "t"));
        assert_eq!(Auth::Key("k".into()).header(), ("X-Operator-Key", "k"));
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
