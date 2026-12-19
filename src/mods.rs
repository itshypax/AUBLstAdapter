//! Installs, updates and repairs a mod from the AUBLst mod server. A version is a
//! target manifest: every file of the mod folder with its SHA-256, either copied from
//! the player's own AUBMP ("base") or downloaded ("mod"). Nothing downloaded is ever run.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use serde_json::{Value, json};

pub const SERVER: &str = "https://game.aublst.de/backend/adapter.php/v1";
/// Written into the mod folder after an install; says which version is there.
pub const MARKER: &str = "aublst-version.json";
/// Never published and never deleted: the author's working files and what the game
/// or the hub write into a mod folder. The hub may sit in 4_LST and keeps its hash cache
/// and update leftovers beside itself.
pub const LOCAL_ONLY: &[&str] = &[
    ".git/**",
    ".gitignore",
    MARKER,
    "LST.sync",
    "4_LST/*.exe",
    "4_LST/*.new",
    "4_LST/*.old",
    // Tools in the mod write logs, e.g. the FMS client beside its exe.
    "**/*.log",
    "**/hashcache.json",
    "**/hashcache.tmp",
    "**/absturz-logfile.txt",
    "Scripts/**/*.py",
    "Scripts/Source/**",
    // EM4's editor/debug mode copies loaded models to <model>.__em4debug_<pid>_<n>.v3o.
    "**/*.__em4debug_*",
];
/// Mod folders that got a new name, (old, new). An update moves the player's copy over,
/// so only what changed is loaded.
const RENAMED: &[(&str, &str)] = &[("AUBMP Hypax Submod", "AUBPlus")];
/// Inside a backup folder the hub made, so pruning never touches backups of the mod's own scripts.
const BACKUP_MARK: &str = "aublst-hub-backup.txt";
const TEMP_SUFFIX: &str = ".aublst-tmp";

/// A local test server via `AUBLST_MOD_SERVER`, otherwise game.aublst.de.
pub fn server() -> String {
    std::env::var("AUBLST_MOD_SERVER").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| SERVER.into())
}

// ------------------------------------------------------------------ paths

/// The server's rules again: relative, "/" only, no "..", no drive, nothing Windows
/// would store under another name. A manifest breaking them is refused as a whole.
pub fn safe_rel(rel: &str) -> bool {
    if rel.is_empty() || rel.len() > 400 || rel.chars().any(|c| c.is_control() || "\\:*?\"<>|".contains(c)) {
        return false;
    }
    rel.split('/').all(|part| {
        let stem = part.split('.').next().unwrap_or_default().to_ascii_lowercase();
        let reserved = ["con", "prn", "aux", "nul"].contains(&stem.as_str())
            || (stem.len() == 4 && (stem.starts_with("com") || stem.starts_with("lpt")) && stem.as_bytes()[3].is_ascii_digit());
        !part.is_empty() && part != "." && part != ".." && !part.ends_with(['.', ' ']) && !reserved
    })
}

fn join(root: &Path, rel: &str) -> PathBuf {
    rel.split('/').fold(root.to_path_buf(), |p, part| p.join(part))
}

/// `*` stays inside one folder, `**` crosses folders, `**/` may also match nothing.
/// Case-insensitive like Windows.
pub fn glob(pattern: &str, path: &str) -> bool {
    fn m(p: &[u8], s: &[u8]) -> bool {
        match p {
            [] => s.is_empty(),
            [b'*', b'*', b'/', rest @ ..] => m(rest, s) || (0..s.len()).any(|i| s[i] == b'/' && m(rest, &s[i + 1..])),
            [b'*', b'*', rest @ ..] => (0..=s.len()).any(|i| m(rest, &s[i..])),
            [b'*', rest @ ..] => (0..=s.len()).take_while(|&i| i == 0 || s[i - 1] != b'/').any(|i| m(rest, &s[i..])),
            [c, rest @ ..] => s.first().is_some_and(|d| d.eq_ignore_ascii_case(c)) && m(rest, &s[1..]),
        }
    }
    m(pattern.as_bytes(), path.as_bytes())
}

fn matches_any(patterns: &[impl AsRef<str>], rel: &str) -> bool {
    patterns.iter().any(|p| glob(p.as_ref(), rel))
}

/// Every file below `root` as a relative "/" path, without LOCAL_ONLY and without links.
pub fn walk(root: &Path) -> Vec<String> {
    fn go(dir: &Path, prefix: &str, out: &mut Vec<String>) {
        let Ok(entries) = fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else { continue };
            let name = entry.file_name().to_string_lossy().into_owned();
            let rel = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
            if kind.is_dir() {
                if !matches_any(LOCAL_ONLY, &format!("{rel}/x")) {
                    go(&entry.path(), &rel, out);
                }
            } else if kind.is_file() && !matches_any(LOCAL_ONLY, &rel) {
                out.push(rel);
            }
        }
    }
    let mut out = Vec::new();
    go(root, "", &mut out);
    out.sort();
    out
}

// ------------------------------------------------------------------ hashing

pub fn sha256_reader(mut reader: impl Read) -> io::Result<String> {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buf = vec![0; 1 << 20];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        ctx.update(&buf[..n]);
    }
    Ok(hex(ctx.finish().as_ref()))
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Hashes by path, size and modification time. Hashing 2 GB takes minutes, a lookup
/// seconds; a file changed in place gets a new time and is hashed again.
pub struct HashCache {
    file: PathBuf,
    map: HashMap<String, (u64, u64, String)>,
}

impl HashCache {
    pub fn load(file: PathBuf) -> Self {
        let map = fs::read_to_string(&file)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| v.as_object().cloned())
            .map(|o| {
                o.into_iter()
                    .filter_map(|(k, v)| Some((k, (v[0].as_u64()?, v[1].as_u64()?, v[2].as_str()?.to_string()))))
                    .collect()
            })
            .unwrap_or_default();
        HashCache { file, map }
    }

    pub fn save(&self) -> io::Result<()> {
        let v: serde_json::Map<String, Value> = self.map.iter().map(|(k, (s, t, h))| (k.clone(), json!([s, t, h]))).collect();
        write_atomic(&self.file, Value::Object(v).to_string().as_bytes())
    }

    fn stamp(path: &Path) -> io::Result<(String, u64, u64)> {
        let meta = fs::metadata(path)?;
        let time = meta.modified()?.duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos() as u64;
        Ok((path.to_string_lossy().to_lowercase(), meta.len(), time))
    }

    /// `trust` off is "Reparieren": every file read again.
    pub fn hash(&mut self, path: &Path, trust: bool) -> io::Result<String> {
        let (key, size, time) = Self::stamp(path)?;
        if trust && let Some((s, t, h)) = self.map.get(&key) && (*s, *t) == (size, time) {
            return Ok(h.clone());
        }
        let hash = sha256_reader(fs::File::open(path)?)?;
        self.map.insert(key, (size, time, hash.clone()));
        Ok(hash)
    }

    fn remember(&mut self, path: &Path, hash: &str) {
        if let Ok((key, size, time)) = Self::stamp(path) {
            self.map.insert(key, (size, time, hash.to_string()));
        }
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let temp = path.with_extension("tmp");
    fs::write(&temp, bytes)?;
    fs::rename(&temp, path)
}

// ------------------------------------------------------------------ manifest

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Origin {
    Base,
    Mod,
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub path: String,
    pub size: u64,
    pub sha256: String,
    pub origin: Origin,
    pub url: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Manifest {
    pub mod_id: String,
    pub version: String,
    pub channel: String,
    pub folder: String,
    pub base_folder: String,
    pub base_label: String,
    pub base: Vec<Entry>,
    pub files: Vec<Entry>,
    pub keep: Vec<String>,
}

pub fn folder_name(name: &str) -> bool {
    safe_rel(name) && !name.contains('/')
}

fn entries(list: &Value, with_origin: bool) -> Result<Vec<Entry>, String> {
    let list = list.as_array().ok_or("Dateiliste fehlt")?;
    let mut seen = HashSet::new();
    list.iter()
        .map(|e| {
            let path = e["path"].as_str().unwrap_or_default();
            if !safe_rel(path) {
                return Err(format!("Unzulässiger Pfad im Manifest: {path}"));
            }
            if !seen.insert(path.to_lowercase()) {
                return Err(format!("Doppelter Pfad im Manifest: {path}"));
            }
            let sha = e["sha256"].as_str().filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
            let (Some(sha256), Some(size)) = (sha, e["size"].as_u64()) else {
                return Err(format!("Größe oder SHA-256 fehlt bei {path}"));
            };
            let origin = match (with_origin, e["origin"].as_str()) {
                (false, _) | (true, Some("base")) => Origin::Base,
                (true, Some("mod")) => Origin::Mod,
                _ => return Err(format!("Unbekannte Herkunft bei {path}")),
            };
            let url = e["url"].as_str().map(str::to_string);
            if origin == Origin::Mod && !url.as_deref().is_some_and(|u| u.starts_with("https://") || u.starts_with("http://")) {
                return Err(format!("Kein Link für {path}"));
            }
            Ok(Entry { path: path.into(), size, sha256: sha256.into(), origin, url })
        })
        .collect()
}

pub fn parse_manifest(v: &Value) -> Result<Manifest, String> {
    let text = |key: &str| v[key].as_str().unwrap_or_default().to_string();
    let (folder, base_folder) = (text("folder"), v["base"]["folder"].as_str().unwrap_or_default().to_string());
    if !folder_name(&folder) || !folder_name(&base_folder) || folder.eq_ignore_ascii_case(&base_folder) {
        return Err("Mod- oder Basis-Ordner im Manifest ist unzulässig".into());
    }
    let keep = v["keep"].as_array().map(|a| a.iter().filter_map(|p| p.as_str().map(str::to_string)).collect()).unwrap_or_default();
    Ok(Manifest {
        mod_id: text("mod_id"),
        version: text("version"),
        channel: text("channel"),
        folder,
        base_folder,
        base_label: v["base"]["label"].as_str().unwrap_or_default().to_string(),
        base: entries(&v["base"]["files"], false)?,
        files: entries(&v["files"], true)?,
        keep,
    })
}

// ------------------------------------------------------------------ installed version

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Installed {
    pub version: String,
    pub channel: String,
}

pub fn installed(mod_dir: &Path) -> Option<Installed> {
    let v: Value = serde_json::from_str(&fs::read_to_string(mod_dir.join(MARKER)).ok()?).ok()?;
    Some(Installed { version: v["version"].as_str()?.to_string(), channel: v["channel"].as_str().unwrap_or_default().to_string() })
}

/// The installed version in `folder`, or in the folder it had before RENAMED, which the next
/// install moves; otherwise the hub would offer a full install instead of the update.
pub fn installed_in(mods_dir: &Path, folder: &str) -> Option<Installed> {
    installed(&mods_dir.join(folder)).or_else(|| installed(&old_folder(mods_dir, folder)?))
}

/// A catalog entry still pointing at a folder name the mod gave up.
pub fn renamed_away(folder: &str) -> bool {
    RENAMED.iter().any(|(old, _)| old.eq_ignore_ascii_case(folder))
}

/// Only a folder the hub installed (with MARKER): the author's own copies stay put.
fn old_folder(mods_dir: &Path, folder: &str) -> Option<PathBuf> {
    RENAMED.iter().filter(|(_, n)| n.eq_ignore_ascii_case(folder)).map(|(o, _)| mods_dir.join(o)).find(|o| o.join(MARKER).is_file())
}

/// Renames an installed mod folder to `folder` when RENAMED says it had another name.
pub fn move_renamed(mods_dir: &Path, folder: &str) -> Result<(), String> {
    let new = mods_dir.join(folder);
    if new.exists() {
        return Ok(());
    }
    let Some(old) = old_folder(mods_dir, folder) else { return Ok(()) };
    // Any open file inside blocks the rename; a virus scanner lets go after a moment.
    let mut result = fs::rename(&old, &new);
    for _ in 0..10 {
        if result.is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(300));
        result = fs::rename(&old, &new);
    }
    result.map_err(|e| {
        format!("{} ließ sich nicht umbenennen ({e}), {folder} ist deshalb neu angelegt. Den alten Ordner kannst du löschen.", old.display())
    })
}

/// A path inside a renamed mod folder, moved to the new name once that is there.
pub fn moved_path(path: &Path) -> Option<PathBuf> {
    let parts: Vec<_> = path.components().collect();
    let at = parts.iter().rposition(|c| c.as_os_str().eq_ignore_ascii_case("Mods"))? + 1;
    let (_, new) = RENAMED.iter().find(|(old, _)| parts.get(at).is_some_and(|c| c.as_os_str().eq_ignore_ascii_case(old)))?;
    let moved: PathBuf = parts.iter().enumerate().map(|(i, c)| if i == at { std::ffi::OsStr::new(new) } else { c.as_os_str() }).collect();
    (!path.exists() && moved.exists()).then_some(moved)
}

// ------------------------------------------------------------------ plan and apply

#[derive(Debug, Default)]
pub struct Plan {
    /// (source in the base folder, target)
    pub copy: Vec<(PathBuf, Entry)>,
    pub download: Vec<Entry>,
    pub delete: Vec<String>,
    pub unchanged: usize,
}

impl Plan {
    pub fn is_empty(&self) -> bool {
        self.copy.is_empty() && self.download.is_empty() && self.delete.is_empty()
    }

    pub fn download_bytes(&self) -> u64 {
        self.download.iter().map(|e| e.size).sum()
    }
}

/// What has to happen to turn the mod folder into `m`. Files matching `keep` are only
/// written when missing, except a dispatch config: that one is renewed and keeps the
/// player's server (see `carry_server`).
pub fn plan(m: &Manifest, mods_dir: &Path, cache: &mut HashCache, trust: bool, progress: &dyn Fn(usize, usize)) -> Result<Plan, String> {
    let (mod_dir, base_dir) = (mods_dir.join(&m.folder), mods_dir.join(&m.base_folder));
    if !base_dir.is_dir() {
        return Err(format!("{} fehlt. Nötig ist {} {}.", m.base_folder, m.base_folder, m.base_label));
    }
    let base_by_hash: HashMap<&str, &str> = m.base.iter().map(|e| (e.sha256.as_str(), e.path.as_str())).collect();
    let mut plan = Plan::default();
    let mut base_wrong = Vec::new();
    for (i, entry) in m.files.iter().enumerate() {
        progress(i, m.files.len());
        // Older manifests still list files that are local now.
        if matches_any(LOCAL_ONLY, &entry.path) {
            continue;
        }
        let target = join(&mod_dir, &entry.path);
        let kept = matches_any(&m.keep, &entry.path) && !is_config(&entry.path);
        if target.is_file() && (kept || cache.hash(&target, trust).is_ok_and(|h| h == entry.sha256)) {
            plan.unchanged += 1;
            continue;
        }
        match entry.origin {
            Origin::Mod => plan.download.push(entry.clone()),
            Origin::Base => {
                let source = base_by_hash.get(entry.sha256.as_str()).map(|rel| join(&base_dir, rel));
                match source.filter(|s| cache.hash(s, trust).is_ok_and(|h| h == entry.sha256)) {
                    Some(source) => plan.copy.push((source, entry.clone())),
                    None => base_wrong.push(base_by_hash.get(entry.sha256.as_str()).copied().unwrap_or(&entry.path)),
                }
            }
        }
    }
    if !base_wrong.is_empty() {
        // Players report the message as is, so it has to name the files.
        let mut names = base_wrong.iter().take(5).copied().collect::<Vec<_>>().join(", ");
        if base_wrong.len() > 5 {
            names += &format!(" und {} weitere", base_wrong.len() - 5);
        }
        return Err(format!(
            "{} passt nicht: {} Dateien fehlen oder weichen ab ({names}). Nötig ist {} {}.",
            m.base_folder,
            base_wrong.len(),
            m.base_folder,
            m.base_label
        ));
    }
    let wanted: HashSet<String> = m.files.iter().map(|e| e.path.to_lowercase()).collect();
    plan.delete = walk(&mod_dir).into_iter().filter(|rel| !wanted.contains(&rel.to_lowercase()) && !matches_any(&m.keep, rel)).collect();
    Ok(plan)
}

/// A config kept as it was keeps its vehicles and their names, so the dispatch
/// showed vehicles of a mod version long gone.
fn is_config(rel: &str) -> bool {
    rel.to_lowercase().ends_with(".cfg")
}

/// Puts the server of the player's config at `old` into the new config at `new`.
/// Everything else in it is the release's.
fn carry_server(old: &Path, new: &Path) -> Result<(), String> {
    let read = |p: &Path| -> Option<Value> { serde_json::from_str(fs::read_to_string(p).ok()?.trim_start_matches('\u{feff}')).ok() };
    let Some(server) = read(old).map(|v| v["server_path"].clone()).filter(Value::is_string) else { return Ok(()) };
    let Some(mut config) = read(new).filter(|v| v.is_object() && v["server_path"] != server) else { return Ok(()) };
    config["server_path"] = server;
    let text = serde_json::to_string_pretty(&config).map_err(|e| e.to_string())?;
    fs::write(new, text).map_err(|e| format!("Schreiben {}: {e}", new.display()))
}

/// Fetches one file into the writer. Tests hand in files from memory.
pub type Fetch<'a> = dyn FnMut(&Entry, &mut dyn Write) -> Result<(), String> + 'a;

/// Moves a file, also across drives.
fn move_file(from: &Path, to: &Path) -> io::Result<()> {
    if let Some(dir) = to.parent() {
        fs::create_dir_all(dir)?;
    }
    if to.exists() {
        fs::remove_file(to)?;
    }
    fs::rename(from, to).or_else(|_| fs::copy(from, to).and_then(|_| fs::remove_file(from)))
}

struct Hashing<W> {
    inner: W,
    ctx: ring::digest::Context,
    written: u64,
    limit: u64,
}

impl<W: Write> Write for Hashing<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.written += buf.len() as u64;
        if self.written > self.limit {
            return Err(io::Error::other("Datei größer als angegeben"));
        }
        self.ctx.update(buf);
        self.inner.write_all(buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Carries out the plan. Every file is written to a temp file first and only takes
/// its place once its hash is right; whatever it replaces or deletes goes to
/// `Backups/<folder>/<old version>/` in the game folder. Only the newest such backup stays.
pub fn apply(
    m: &Manifest,
    plan: &Plan,
    game_dir: &Path,
    old_version: &str,
    cache: &mut HashCache,
    fetch: &mut Fetch,
    progress: &dyn Fn(u64, u64),
) -> Result<(), String> {
    let mod_dir = game_dir.join("Mods").join(&m.folder);
    let backups = game_dir.join("Backups").join(&m.folder);
    let label: String = old_version.chars().map(|c| if c.is_ascii_alphanumeric() || ".-_".contains(c) { c } else { '_' }).collect();
    let backup = backups.join(if label.is_empty() { "ohne Version".to_string() } else { label });
    let err = |what: &str, path: &Path, e: io::Error| format!("{what} {}: {e}", path.display());

    let mut backed_up = false;
    let mut set_aside = |rel: &str| -> Result<(), String> {
        let current = join(&mod_dir, rel);
        if !current.is_file() {
            return Ok(());
        }
        if !backed_up {
            // Only now: a run that replaces nothing must not cost the last backup.
            for entry in fs::read_dir(&backups).into_iter().flatten().flatten() {
                if entry.path() != backup && entry.path().join(BACKUP_MARK).is_file() {
                    let _ = fs::remove_dir_all(entry.path());
                }
            }
            fs::create_dir_all(&backup).map_err(|e| err("Sicherung", &backup, e))?;
            let note = format!("Vom Auenburg+ Hub vor dem Wechsel auf {} gesichert.\r\n", m.version);
            fs::write(backup.join(BACKUP_MARK), note).map_err(|e| err("Sicherung", &backup, e))?;
            backed_up = true;
        }
        move_file(&current, &join(&backup, rel)).map_err(|e| err("Sicherung", &current, e))
    };

    let total = plan.copy.iter().map(|(_, e)| e.size).sum::<u64>() + plan.download_bytes();
    let mut done = 0;
    let steps = plan.copy.iter().map(|(s, e)| (Some(s), e)).chain(plan.download.iter().map(|e| (None, e)));
    for (source, entry) in steps {
        let target = join(&mod_dir, &entry.path);
        let temp = PathBuf::from(format!("{}{TEMP_SUFFIX}", target.display()));
        if let Some(dir) = target.parent() {
            fs::create_dir_all(dir).map_err(|e| err("Ordner", dir, e))?;
        }
        let file = fs::File::create(&temp).map_err(|e| err("Schreiben", &temp, e))?;
        let mut out = Hashing { inner: io::BufWriter::new(file), ctx: ring::digest::Context::new(&ring::digest::SHA256), written: 0, limit: entry.size };
        let written = match source {
            Some(source) => fs::File::open(source).and_then(|mut f| io::copy(&mut f, &mut out)).map(drop).map_err(|e| err("Kopieren", source, e)),
            None => fetch(entry, &mut out),
        }
        .and_then(|()| out.flush().map_err(|e| err("Schreiben", &temp, e)));
        let ok = written.is_ok() && out.written == entry.size && hex(out.ctx.finish().as_ref()) == entry.sha256;
        drop(out.inner);
        if !ok {
            let _ = fs::remove_file(&temp);
            return Err(written.err().unwrap_or_else(|| format!("{} kam beschädigt an, nichts ersetzt", entry.path)));
        }
        if is_config(&entry.path) && matches_any(&m.keep, &entry.path) && target.is_file() {
            // Remembered below under the release's hash, so the next check doesn't fetch
            // it again; a repair ignores the cache and renews it once more.
            carry_server(&target, &temp).inspect_err(|_| drop(fs::remove_file(&temp)))?;
        }
        set_aside(&entry.path)?;
        fs::rename(&temp, &target).map_err(|e| err("Ersetzen", &target, e))?;
        cache.remember(&target, &entry.sha256);
        done += entry.size;
        progress(done, total);
    }
    for rel in &plan.delete {
        set_aside(rel)?;
    }
    let marker = json!({ "mod_id": m.mod_id, "version": m.version, "channel": m.channel });
    write_atomic(&mod_dir.join(MARKER), marker.to_string().as_bytes()).map_err(|e| err("Schreiben", &mod_dir, e))
}

// ------------------------------------------------------------------ server

pub fn agent(timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder().timeout_global(Some(timeout)).http_status_as_error(false).build().into()
}

/// POST with JSON, the server's error text on a 4xx or 5xx.
pub fn post_json(http: &ureq::Agent, url: &str, auth: Option<(&str, &str)>, body: &Value) -> Result<Value, String> {
    let mut req = http.post(url).header("User-Agent", "AUBLstHub");
    if let Some((name, value)) = auth {
        req = req.header(name, value);
    }
    let mut res = req.send_json(body).map_err(|e| format!("{url}: {e}"))?;
    let status = res.status().as_u16();
    let value: Value = res.body_mut().with_config().limit(64 << 20).read_json().unwrap_or(Value::Null);
    if status >= 400 {
        return Err(value["error"].as_str().map_or_else(|| format!("Server antwortet {status}"), str::to_string));
    }
    Ok(value)
}

#[derive(Clone, Debug)]
pub struct Channel {
    pub mod_id: String,
    pub mod_name: String,
    pub name: String,
    pub public: bool,
    pub version: String,
    pub folder: String,
    pub base_folder: String,
    pub base_label: String,
    pub published_at: String,
    pub download_bytes: u64,
    /// Every published version, newest first; empty from a server before 2026-11-29.
    pub versions: Vec<String>,
    /// The last few versions with their notes, newest first; at least the current one.
    pub history: Vec<Release>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    pub version: String,
    pub notes: String,
    pub published_at: String,
    /// The other channel the version came out in, e.g. a Testing build Stabil skipped; empty for its own.
    pub from: String,
}

impl Channel {
    /// How many versions came out after `installed`, if the server lists it.
    pub fn behind(&self, installed: &str) -> Option<usize> {
        self.versions.iter().position(|v| v == installed)
    }
}

#[derive(Clone, Debug, Default)]
pub struct Catalog {
    pub channels: Vec<Channel>,
    pub unknown_codes: Vec<String>,
    pub login: LoginCheck,
    /// The token the request went out with, to drop a verdict that outlived a logout.
    pub sent_with: Option<String>,
}

/// What the server made of the login token sent along with the catalog request.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum LoginCheck {
    /// No token was sent, or an older server does not know the field.
    #[default]
    NotSent,
    Valid(String),
    Rejected,
}

pub fn parse_catalog(v: &Value) -> Catalog {
    let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
    let mut channels = Vec::new();
    for m in v["mods"].as_array().into_iter().flatten() {
        for c in m["channels"].as_array().into_iter().flatten() {
            let ver = &c["version"];
            let own = text(&c["name"]);
            let release = |v: &Value| Release {
                version: text(&v["version"]),
                notes: text(&v["notes"]),
                published_at: text(&v["published_at"]),
                from: Some(text(&v["channel"])).filter(|from| !from.is_empty() && *from != own).unwrap_or_default(),
            };
            let mut history: Vec<Release> = c["history"].as_array().into_iter().flatten().map(release).collect();
            // A server before 2026-11-29 only sends the current version's notes.
            if history.is_empty() {
                history.push(release(ver));
            }
            channels.push(Channel {
                mod_id: text(&m["mod_id"]),
                mod_name: text(&m["name"]),
                name: text(&c["name"]),
                public: c["public"].as_bool().unwrap_or(false),
                version: text(&ver["version"]),
                folder: text(&ver["folder"]),
                base_folder: text(&ver["base_folder"]),
                base_label: text(&ver["base_label"]),
                published_at: text(&ver["published_at"]),
                download_bytes: ver["download_bytes"].as_u64().unwrap_or(0),
                versions: c["versions"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(str::to_string)).collect(),
                history,
            });
        }
    }
    channels.retain(|c| folder_name(&c.folder) && !c.version.is_empty());
    let unknown_codes = v["unknown_codes"].as_array().into_iter().flatten().filter_map(|c| c.as_str().map(str::to_string)).collect();
    let login = match &v["login_name"] {
        Value::String(name) => LoginCheck::Valid(name.clone()),
        Value::Null if v.get("login_name").is_some() => LoginCheck::Rejected,
        _ => LoginCheck::NotSent,
    };
    Catalog { channels, unknown_codes, login, sent_with: None }
}

/// The login token rides in the body like the codes; without one the field stays out.
fn with_login(mut body: Value, login: Option<&str>) -> Value {
    if let Some(token) = login {
        body["login"] = json!(token);
    }
    body
}

pub fn fetch_catalog(server: &str, codes: &[String], login: Option<&str>) -> Result<Catalog, String> {
    let body = with_login(json!({ "codes": codes }), login);
    let mut catalog = post_json(&agent(Duration::from_secs(15)), &format!("{server}/mods/catalog"), None, &body).map(|v| parse_catalog(&v))?;
    catalog.sent_with = login.map(str::to_string);
    Ok(catalog)
}

/// A verdict only counts for the token it was asked about.
pub fn current_verdict(check: LoginCheck, sent_with: Option<&str>, current: Option<&str>) -> LoginCheck {
    if sent_with == current { check } else { LoginCheck::NotSent }
}

/// Progress of an install or repair, read by the Submod tab.
#[derive(Clone, Debug, Default)]
pub struct Job {
    pub phase: String,
    pub done: u64,
    pub total: u64,
    pub result: Option<Result<String, String>>,
}

fn fetch_http(http: &ureq::Agent) -> impl FnMut(&Entry, &mut dyn Write) -> Result<(), String> + '_ {
    move |entry, out| {
        let url = entry.url.as_deref().unwrap_or_default();
        let res = http.get(url).header("User-Agent", "AUBLstHub").call().map_err(|e| format!("{}: {e}", entry.path))?;
        match res.status().as_u16() {
            200 => {}
            403 => return Err("Der Download-Link ist abgelaufen. Bitte noch einmal starten.".into()),
            s => return Err(format!("{}: Server antwortet {s}", entry.path)),
        }
        io::copy(&mut res.into_body().into_reader(), out).map(drop).map_err(|e| format!("{}: {e}", entry.path))
    }
}

/// Install, update or repair (`trust` off) in a worker thread; `job` carries the progress.
pub fn run(server: String, codes: Vec<String>, channel: Channel, game_dir: PathBuf, cache_file: PathBuf, trust: bool, login: Option<String>, job: Arc<Mutex<Job>>) {
    let set = |phase: &str, done: u64, total: u64| {
        let mut j = job.lock().unwrap();
        (j.phase, j.done, j.total) = (phase.into(), done, total);
    };
    let result = (|| -> Result<String, String> {
        set("Lade das Manifest", 0, 0);
        let http = agent(Duration::from_secs(600));
        let url = format!("{server}/mods/{}/versions/{}/manifest", channel.mod_id, channel.version);
        let manifest = parse_manifest(&post_json(&http, &url, None, &with_login(json!({ "codes": codes }), login.as_deref()))?)?;
        if manifest.folder != channel.folder {
            return Err("Das Manifest nennt einen anderen Mod-Ordner als der Katalog".into());
        }
        let mods_dir = game_dir.join("Mods");
        // Started by double-click from the mod's 4_LST, the hub's working directory would
        // keep Windows from renaming the folder.
        let _ = std::env::set_current_dir(&game_dir);
        // Still blocked, the folder is installed fresh and the old one stays where it is.
        let note = move_renamed(&mods_dir, &manifest.folder).err();
        let old = installed(&mods_dir.join(&manifest.folder)).map(|i| i.version).unwrap_or_default();
        let mut cache = HashCache::load(cache_file);
        let checked = |i: usize, n: usize| set("Prüfe Dateien", i as u64, n as u64);
        let plan = plan(&manifest, &mods_dir, &mut cache, trust, &checked);
        let _ = cache.save();
        let plan = plan?;
        let mut fetch = fetch_http(&http);
        let result = apply(&manifest, &plan, &game_dir, &old, &mut cache, &mut fetch, &|d, t| set("Lade und kopiere", d, t));
        let _ = cache.save();
        result?;
        let done = if plan.is_empty() && trust {
            format!("{} {} ist schon aktuell", channel.mod_name, manifest.version)
        } else if plan.is_empty() {
            format!("{} {} geprüft, alles in Ordnung", channel.mod_name, manifest.version)
        } else {
            format!(
                "{} {} installiert: {} geladen, {} aus {} kopiert, {} entfernt",
                channel.mod_name,
                manifest.version,
                plan.download.len(),
                plan.copy.len(),
                manifest.base_folder,
                plan.delete.len()
            )
        };
        Ok(match note {
            Some(note) => format!("{done}. {note}"),
            None => done,
        })
    })();
    job.lock().unwrap().result = Some(result);
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_catalog_tells_what_became_of_the_login() {
        use super::{LoginCheck, parse_catalog};
        assert_eq!(parse_catalog(&serde_json::json!({ "mods": [], "login_name": "Hypax" })).login, LoginCheck::Valid("Hypax".into()));
        assert_eq!(parse_catalog(&serde_json::json!({ "mods": [], "login_name": null })).login, LoginCheck::Rejected);
        assert_eq!(parse_catalog(&serde_json::json!({ "mods": [] })).login, LoginCheck::NotSent);
    }

    #[test]
    fn a_verdict_for_an_old_token_is_dropped() {
        use super::{LoginCheck, current_verdict};
        assert_eq!(current_verdict(LoginCheck::Rejected, Some("A"), Some("B")), LoginCheck::NotSent);
        assert_eq!(current_verdict(LoginCheck::Rejected, Some("A"), None), LoginCheck::NotSent);
        assert_eq!(current_verdict(LoginCheck::Rejected, Some("A"), Some("A")), LoginCheck::Rejected);
    }

    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("aublst-mods-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sha(text: &str) -> String {
        sha256_reader(text.as_bytes()).unwrap()
    }

    fn put(root: &Path, rel: &str, text: &str) {
        let path = join(root, rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn read(root: &Path, rel: &str) -> Option<String> {
        fs::read_to_string(join(root, rel)).ok()
    }

    fn file(path: &str, text: &str, origin: &str) -> Value {
        let mut v = json!({ "path": path, "size": text.len(), "sha256": sha(text), "origin": origin });
        if origin == "mod" {
            v["url"] = json!(format!("https://dl.example/{}", sha(text)));
        }
        v
    }

    fn manifest(files: Vec<Value>) -> Value {
        json!({
            "mod_id": "SUB", "version": "2.0", "channel": "Test", "folder": "Sub",
            "base": { "folder": "AUBMP", "label": "2.1", "files": [file("Maps/karte.e4m", "karte", "base"), file("Units/rtw.e4p", "rtw alt", "base")] },
            "files": files,
            "keep": ["Save/**", "4_LST/*.cfg"],
        })
    }

    #[test]
    fn manifest_paths_stay_inside_the_mod_folder() {
        for ok in ["Save/a.sav", "Ä Ö/ß.txt", "4_LST/AUBMP.cfg", ".gitignore"] {
            assert!(safe_rel(ok), "{ok}");
        }
        for bad in ["", "/abs", "C:/x", "C:x", "../x", "a/../b", "a/./b", "a//b", "a\\b", "a/", "name.", "name ", "nul", "Con.txt", "com1", "a\u{1}b"] {
            assert!(!safe_rel(bad), "{bad:?}");
        }
        assert!(safe_rel("console.txt") && safe_rel("com10"));

        let mut bad = manifest(vec![file("../../Em4.exe", "x", "mod")]);
        assert!(parse_manifest(&bad).unwrap_err().contains("Em4.exe"));
        bad = manifest(vec![file("a.txt", "x", "mod"), file("A.TXT", "y", "mod")]);
        assert!(parse_manifest(&bad).unwrap_err().contains("Doppelter"));
        bad = manifest(vec![]);
        bad["folder"] = json!("aubmp");
        assert!(parse_manifest(&bad).is_err());
        bad = manifest(vec![file("a.txt", "x", "mod")]);
        bad["files"][0]["url"] = json!("file:///C:/x");
        assert!(parse_manifest(&bad).is_err());
    }

    #[test]
    fn glob_patterns() {
        assert!(glob("Save/**", "Save/a/b.sav"));
        assert!(glob("save/**", "Save/x"));
        assert!(!glob("Save/**", "Saves/x"));
        assert!(glob("4_LST/*.cfg", "4_LST/AUBMP.cfg"));
        assert!(!glob("4_LST/*.cfg", "4_LST/DE/AUBMP.cfg"));
        assert!(glob("**/error.log", "error.log"));
        assert!(glob("**/error.log", "4_LST/error.log"));
        assert!(glob(".git/**", ".git/x"));
        let found = {
            let dir = temp("walk");
            for rel in [
                ".git/HEAD",
                ".gitignore",
                "LST.sync",
                "4_LST/AUBLstHub.exe",
                "4_LST/AUBLstHub.old",
                "4_LST/hashcache.json",
                "4_LST/absturz-logfile.txt",
                "3_FMS/Client/EmergencyXFMSClient.log",
                "4_LST/AUBMP.cfg",
                "Scripts/build.py",
                "Scripts/Tools/x.py",
                "Scripts/Source/Command/a.script",
                "Scripts/Game/Command/a.script",
                "Units/a.txt",
                "Models/Vehicles/X/RTW_WAS.v3o",
                "Models/Vehicles/X/RTW_WAS.__em4debug_0564_0001.v3o",
            ] {
                put(&dir, rel, "x");
            }
            let found = walk(&dir);
            fs::remove_dir_all(&dir).unwrap();
            found
        };
        assert_eq!(found, ["4_LST/AUBMP.cfg", "Models/Vehicles/X/RTW_WAS.v3o", "Scripts/Game/Command/a.script", "Units/a.txt"]);
    }

    #[test]
    fn the_cache_trusts_size_and_time_until_repair() {
        let dir = temp("cache");
        let file = dir.join("a.txt");
        fs::write(&file, "inhalt").unwrap();
        let mut cache = HashCache::load(dir.join("cache.json"));
        assert_eq!(cache.hash(&file, true).unwrap(), sha("inhalt"));
        cache.save().unwrap();

        let mut cache = HashCache::load(dir.join("cache.json"));
        let key = file.to_string_lossy().to_lowercase();
        cache.map.get_mut(&key).unwrap().2 = "gemerkt".into();
        assert_eq!(cache.hash(&file, true).unwrap(), "gemerkt", "same size and time: no reading");
        assert_eq!(cache.hash(&file, false).unwrap(), sha("inhalt"), "repair reads every file");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn install_copies_downloads_backs_up_and_deletes() {
        const NEW_CFG: &str = r#"{"server_path":"https://game/api.php","name":"1-RTW-1"}"#;
        let game = temp("install");
        let mods = game.join("Mods");
        put(&mods.join("AUBMP"), "Maps/karte.e4m", "karte");
        put(&mods.join("AUBMP"), "Units/rtw.e4p", "rtw alt");
        // An older install: one file changed, one gone from the new version, a save and a config of the player.
        let sub = mods.join("Sub");
        put(&sub, "Units/rtw.e4p", "rtw alt");
        put(&sub, "Units/weg.txt", "alt");
        put(&sub, "Save/spiel.sav", "meins");
        put(&sub, "4_LST/AUBMP.cfg", r#"{"server_path":"https://eigen/api.php","name":"1-RTW-A"}"#);
        put(&sub, "LST.sync", "läuft");
        fs::write(sub.join(MARKER), r#"{"version":"1.0"}"#).unwrap();
        // A backup of the mod's own scripts must survive, an old one of the hub must not.
        put(&game.join("Backups").join("Sub"), "orgl_weste/x.txt", "eigene Sicherung");
        put(&game.join("Backups/Sub/0.9"), BACKUP_MARK, "x");

        let m = parse_manifest(&manifest(vec![
            file("Maps/karte.e4m", "karte", "base"),
            file("Units/rtw.e4p", "rtw neu", "mod"),
            file("Units/neu.txt", "neu", "mod"),
            file("Save/spiel.sav", "vorgabe", "mod"),
            file("4_LST/AUBMP.cfg", NEW_CFG, "mod"),
        ]))
        .unwrap();
        let mut cache = HashCache::load(game.join("cache.json"));
        let plan = plan(&m, &mods, &mut cache, true, &|_, _| {}).unwrap();
        assert_eq!(plan.copy.len(), 1);
        assert_eq!(plan.download.iter().map(|e| e.path.as_str()).collect::<Vec<_>>(), ["Units/rtw.e4p", "Units/neu.txt", "4_LST/AUBMP.cfg"]);
        assert_eq!(plan.delete, ["Units/weg.txt"]);
        assert_eq!(plan.unchanged, 1, "the save of the player stays");

        let served: HashMap<String, &str> = [("rtw neu"), ("neu"), (NEW_CFG)].into_iter().map(|t| (sha(t), t)).collect();
        let mut fetch = |e: &Entry, out: &mut dyn Write| out.write_all(served[&e.sha256].as_bytes()).map_err(|e| e.to_string());
        apply(&m, &plan, &game, "1.0", &mut cache, &mut fetch, &|_, _| {}).unwrap();

        assert_eq!(read(&sub, "Maps/karte.e4m").as_deref(), Some("karte"));
        assert_eq!(read(&sub, "Units/rtw.e4p").as_deref(), Some("rtw neu"));
        assert_eq!(read(&sub, "Units/neu.txt").as_deref(), Some("neu"));
        assert_eq!(read(&sub, "Units/weg.txt"), None);
        assert_eq!(read(&sub, "Save/spiel.sav").as_deref(), Some("meins"));
        let cfg: Value = serde_json::from_str(&read(&sub, "4_LST/AUBMP.cfg").unwrap()).unwrap();
        assert_eq!(cfg, json!({"server_path": "https://eigen/api.php", "name": "1-RTW-1"}), "new vehicles, own server");
        assert_eq!(read(&sub, "LST.sync").as_deref(), Some("läuft"));
        let backup = game.join("Backups/Sub/1.0");
        assert_eq!(read(&backup, "Units/rtw.e4p").as_deref(), Some("rtw alt"));
        assert_eq!(read(&backup, "Units/weg.txt").as_deref(), Some("alt"));
        assert!(!game.join("Backups/Sub/0.9").exists(), "only the newest backup of the hub stays");
        assert!(game.join("Backups/Sub/orgl_weste/x.txt").is_file());
        assert_eq!(installed(&sub), Some(Installed { version: "2.0".into(), channel: "Test".into() }));

        // Right after, nothing is left to do, and the cache answers without reading.
        let again = super::plan(&m, &mods, &mut cache, true, &|_, _| {}).unwrap();
        assert!(again.is_empty(), "{again:?}");
        apply(&m, &again, &game, "2.0", &mut cache, &mut fetch, &|_, _| {}).unwrap();
        assert!(backup.is_dir(), "a run that replaces nothing keeps the backup");
        fs::remove_dir_all(&game).unwrap();
    }

    #[test]
    fn a_broken_download_or_a_foreign_aubmp_changes_nothing() {
        let game = temp("broken");
        let mods = game.join("Mods");
        put(&mods.join("AUBMP"), "Maps/karte.e4m", "andere karte");
        let sub = mods.join("Sub");
        put(&sub, "Units/rtw.e4p", "rtw alt");

        let m = parse_manifest(&manifest(vec![file("Maps/karte.e4m", "karte", "base")])).unwrap();
        let mut cache = HashCache::load(game.join("cache.json"));
        let error = plan(&m, &mods, &mut cache, true, &|_, _| {}).unwrap_err();
        assert!(error.contains("Nötig ist AUBMP 2.1"), "{error}");
        assert!(error.contains("(Maps/karte.e4m)"), "the player must see which file is off: {error}");

        // Manifests published before logs were local still list them; a tool's own log always differs.
        let m = parse_manifest(&manifest(vec![file("3_FMS/Client/EmergencyXFMSClient.log", "alter lauf", "base")])).unwrap();
        assert!(plan(&m, &mods, &mut cache, true, &|_, _| {}).is_ok());

        let m = parse_manifest(&manifest(vec![file("Units/rtw.e4p", "rtw neu", "mod")])).unwrap();
        let plan = plan(&m, &mods, &mut cache, true, &|_, _| {}).unwrap();
        let mut fetch = |_: &Entry, out: &mut dyn Write| out.write_all(b"rtw nix").map_err(|e| e.to_string());
        let error = apply(&m, &plan, &game, "1.0", &mut cache, &mut fetch, &|_, _| {}).unwrap_err();
        assert!(error.contains("beschädigt"), "{error}");
        assert_eq!(read(&sub, "Units/rtw.e4p").as_deref(), Some("rtw alt"));
        assert!(walk(&sub).iter().all(|f| !f.ends_with(TEMP_SUFFIX)));
        assert_eq!(installed(&sub), None);
        fs::remove_dir_all(&game).unwrap();
    }

    #[test]
    fn the_catalog_drops_channels_with_a_bad_folder() {
        let v = json!({ "mods": [{ "mod_id": "SUB", "name": "Hypax", "channels": [
            { "name": "Stabil", "public": true, "version": { "version": "1.0", "folder": "Sub", "base_folder": "AUBMP", "download_bytes": 5 } },
            { "name": "Böse", "public": true, "version": { "version": "1.0", "folder": "../Sub" } },
        ]}], "unknown_codes": ["X"] });
        let catalog = parse_catalog(&v);
        assert_eq!(catalog.channels.len(), 1);
        assert_eq!(catalog.channels[0].download_bytes, 5);
        assert_eq!(catalog.unknown_codes, ["X"]);
    }

    #[test]
    fn a_channel_counts_the_versions_since_the_installed_one() {
        let v = json!({ "mods": [{ "mod_id": "SUB", "channels": [
            { "name": "Stabil", "version": { "version": "1.2", "folder": "Sub" }, "versions": ["1.2", "1.1", "1.0"] },
            { "name": "Alt", "version": { "version": "1.2", "folder": "Sub" } },
        ]}] });
        let catalog = parse_catalog(&v);
        let (stable, old_server) = (&catalog.channels[0], &catalog.channels[1]);
        assert_eq!(stable.behind("1.0"), Some(2));
        assert_eq!(stable.behind("1.2"), Some(0));
        // Withdrawn or from another channel: the count is unknown, the tab shows a dot.
        assert_eq!(stable.behind("0.9"), None);
        assert_eq!(old_server.behind("1.0"), None);
    }

    #[test]
    fn a_channel_keeps_the_notes_of_recent_versions() {
        let v = json!({ "mods": [{ "mod_id": "SUB", "channels": [
            { "name": "Stabil", "version": { "version": "1.1", "folder": "Sub", "notes": "neu" },
              "history": [{ "version": "1.1", "notes": "neu", "published_at": "2026-11-20 10:00:00", "channel": "Stabil" },
                          { "version": "1.0.5", "notes": "Test", "channel": "Testing" }, { "version": "1.0", "notes": "alt" }] },
            { "name": "Alt", "version": { "version": "1.1", "folder": "Sub", "notes": "neu", "published_at": "2026-11-20 10:00:00" } },
        ]}] });
        let catalog = parse_catalog(&v);
        let notes = |c: &Channel| c.history.iter().map(|r| (r.version.clone(), r.notes.clone())).collect::<Vec<_>>();
        assert_eq!(notes(&catalog.channels[0]), [("1.1".into(), "neu".into()), ("1.0.5".into(), "Test".into()), ("1.0".into(), "alt".into())]);
        let from: Vec<&str> = catalog.channels[0].history.iter().map(|r| r.from.as_str()).collect();
        assert_eq!(from, ["", "Testing", ""], "only a build from another channel is marked");
        // An older server: only the current version, taken from its version block.
        assert_eq!(catalog.channels[1].history, [Release { version: "1.1".into(), notes: "neu".into(), published_at: "2026-11-20 10:00:00".into(), from: String::new() }]);
    }

    #[test]
    fn an_installed_folder_moves_to_its_new_name() {
        let mods = temp("renamed").join("Mods");
        let config = mods.join(r"AUBMP Hypax Submod\4_LST\AUBMP.cfg");
        put(&mods, "AUBMP Hypax Submod/4_LST/AUBMP.cfg", "{}");
        put(&mods, "AUBMP Hypax Submod WIP/4_LST/AUBMP.cfg", "{}");
        assert_eq!(moved_path(&config), None, "nothing moved yet");

        // Without a marker the folder isn't the hub's: the author's copies stay.
        move_renamed(&mods, "AUBPlus WIP").unwrap();
        move_renamed(&mods, "AUBPlus").unwrap();
        assert!(!mods.join("AUBPlus").exists());

        assert_eq!(installed_in(&mods, "AUBPlus"), None);
        put(&mods, &format!("AUBMP Hypax Submod/{MARKER}"), r#"{"version":"0.1.9"}"#);
        assert_eq!(installed_in(&mods, "AUBPlus").map(|i| i.version).as_deref(), Some("0.1.9"), "the update is offered before the move");
        assert!(renamed_away("aubmp hypax submod") && !renamed_away("AUBPlus"));
        move_renamed(&mods, "aubplus").unwrap();
        assert_eq!(read(&mods, "aubplus/4_LST/AUBMP.cfg").as_deref(), Some("{}"));
        assert!(!mods.join("AUBMP Hypax Submod").exists());
        assert!(mods.join("AUBMP Hypax Submod WIP").is_dir());
        assert_eq!(moved_path(&config), Some(mods.join(r"AUBPlus\4_LST\AUBMP.cfg")));
        assert_eq!(moved_path(&mods.join(r"AUBMP\4_LST\AUBMP.cfg")), None);

        // Once there, the new folder is left alone.
        put(&mods, &format!("AUBMP Hypax Submod/{MARKER}"), "{}");
        move_renamed(&mods, "AUBPlus").unwrap();
        assert!(mods.join("AUBMP Hypax Submod").is_dir());
        fs::remove_dir_all(mods.parent().unwrap()).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn an_open_file_keeps_the_folder_in_place() {
        let mods = temp("held").join("Mods");
        put(&mods, &format!("AUBMP Hypax Submod/{MARKER}"), "{}");
        put(&mods, "AUBMP Hypax Submod/Map/map.dds", "x");
        let held = fs::File::open(mods.join(r"AUBMP Hypax Submod\Map\map.dds")).unwrap();
        let err = move_renamed(&mods, "AUBPlus").unwrap_err();
        assert!(err.contains("os error 5"), "{err}");
        assert!(mods.join("AUBMP Hypax Submod").is_dir() && !mods.join("AUBPlus").exists());
        drop(held);
        fs::remove_dir_all(mods.parent().unwrap()).unwrap();
    }
}
