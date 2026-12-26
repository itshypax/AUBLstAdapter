#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod adapter;
mod cred;
mod discord;
mod gamecfg;
mod mods;
mod notes;
mod publish;
mod setup;
mod theme;
mod update;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{self, Align, Color32, Layout, Margin, RichText, Stroke, Ui, Vec2, vec2};
use serde_json::Value;
use winreg::RegKey;
use winreg::enums::HKEY_CURRENT_USER;

use adapter::{Api, Level, Session, Shared, log_error};
use gamecfg::{GameCfg, Settings};
use theme::{icon, with_icon};

// Same key and value names as the C# adapter, so a switch keeps the chosen paths.
const REG_KEY: &str = r"Software\EMLst";
const REG_GAME_DIR: &str = "SelectedFolderPath";
/// Not the C# adapter's name, see `REG_EMLST_CONFIG`.
const REG_CONFIG: &str = "HubConfigPath";
/// AUBMP's own EmLst.exe keeps its config here. The hub used to write it too, which pointed
/// EmLst at the submod's config, so it is only read to take over a player's old choice.
const REG_EMLST_CONFIG: &str = "SelectedConfigPath";
/// The submod's mod ids, today's and the one before its renaming.
const SUBMOD_IDS: [&str; 2] = ["AUBPlus", "AUBMP_Hypax_Submod"];
const REG_MOD_CODES: &str = "ModAccessCodes";
const REG_MOD_CHANNEL: &str = "ModChannel";
const REG_NEWS_SEEN: &str = "NewsSeen";
const REG_DISCORD_JOIN: &str = "DiscordJoin";
const DEFAULT_GAME_DIR: &str = r"C:\Program Files\sixteentons entertainment\Emergency4";
const DEFAULT_SYNC_FILE: &str = "input.txt";
const BIG_BUTTON: Vec2 = vec2(150.0, 40.0);
const LOGO: &[u8] = include_bytes!("../assets/logo.png");
// The submod's multiplayer loading screen (UI/Game/Loading/bg_multiplayer.dds).
const BACKGROUND: &[u8] = include_bytes!("../assets/background.png");
const EM4P: &str = "https://github.com/annabelsandford/em4_mem_patch";
// Swap in a new invite here when this one expires.
const DISCORD: &str = "https://discord.gg/GwDf2mdtpY";
const SUBMOD_FOLDER: &str = "AUBPlus";
/// AUBMP ships its interface installer and deinstaller here.
const GUI_FOLDER: &str = r"Mods\AUBMP\2_GUI";
// From steamapps\appmanifest_757210.acf and the game's steam_appid.txt.
const STEAM_VALIDATE: &str = "steam://validate/757210";
/// Where the hub keeps logfile.txt of the last crash: the next game start overwrites the original.
const CRASH_LOG: &str = "absturz-logfile.txt";
const RECHECK: Duration = Duration::from_secs(15 * 60);
const REPAIR_HINT: &str = "Prüft jede Datei neu, ohne gemerkte Hashes, und ersetzt, was abweicht.";

struct Config {
    api: String,
    mod_id: Value,
    raw: Value,
}

fn load_config(path: &Path) -> Result<Config, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("Lässt sich nicht lesen: {e}"))?;
    let raw: Value =
        serde_json::from_str(text.trim_start_matches('\u{feff}')).map_err(|e| format!("Kein gültiges JSON: {e}"))?;
    let api = raw["server_path"].as_str().ok_or("In der Config fehlt server_path")?.to_string();
    Ok(Config { api, mod_id: raw["mod_id"].clone(), raw })
}

fn read_setting(name: &str, default: &str) -> String {
    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(REG_KEY)
        .and_then(|k| k.get_value::<String, _>(name))
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn write_setting(name: &str, value: &str) {
    let result = RegKey::predef(HKEY_CURRENT_USER)
        .create_subkey(REG_KEY)
        .and_then(|(k, _)| k.set_value(name, &value.to_string()));
    if let Err(e) = result {
        log_error(&format!("Einstellung {name} nicht gespeichert: {e}"));
    }
}

/// The mod id as the game and the sync payload expect it: a JSON string without quotes.
fn plain(v: &Value) -> String {
    v.as_str().map_or_else(|| v.to_string(), str::to_string)
}

fn config_mod_id(path: &Path) -> Option<String> {
    load_config(path).ok().map(|c| plain(&c.mod_id))
}

/// AUBMP's config, when EmLst.exe was left with the submod's.
fn emlst_config(current: &Path, mods: &Path) -> Option<PathBuf> {
    let submod = config_mod_id(current).is_some_and(|id| SUBMOD_IDS.contains(&id.as_str()));
    submod.then(|| setup::config_of_mod(mods, "AUBMP", config_mod_id)).flatten()
}

/// The sync files of every other mod with a config, each once.
fn other_syncs(game_dir: &Path, own: &Path) -> Vec<PathBuf> {
    let norm = |p: &Path| p.to_string_lossy().replace('\\', "/").to_lowercase();
    let mut files: Vec<PathBuf> = Vec::new();
    for (_, config) in setup::mod_configs(&game_dir.join("Mods"), |_| true, &config_mod_id) {
        let file = load_config(&config).ok().and_then(|c| c.raw["sync_path"].as_str().map(|p| game_dir.join(p)));
        if let Some(file) = file.filter(|f| norm(f) != norm(own) && files.iter().all(|o| norm(o) != norm(f))) {
            files.push(file);
        }
    }
    files
}

/// "7f3c9a1e5b2d4c86" as "7f3c 9a1e 5b2d 4c86", easier to read out and compare.
fn grouped(code: &str) -> String {
    code.chars().collect::<Vec<_>>().chunks(4).map(|c| c.iter().collect::<String>()).collect::<Vec<_>>().join(" ")
}

/// What a folder or config box shows.
enum Pick {
    Ok,
    Missing,
    Broken(String),
}

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    Dispatch,
    Submod,
    Game,
    News,
}

impl Tab {
    const ALL: [(Tab, &'static str, &'static str); 4] = [
        (Tab::Dispatch, icon::HEADSET, "Leitstelle"),
        (Tab::Submod, icon::PACKAGE, "Submod"),
        (Tab::Game, icon::GAME, "Spiel"),
        (Tab::News, icon::NEWS, "News"),
    ];

    /// Heading and one line under it, shown above the page.
    fn heading(self) -> (&'static str, &'static str) {
        match self {
            Tab::Dispatch => ("Leitstelle", "Spiel mit der Web-Leitstelle verbinden"),
            Tab::Submod => ("Submod", "Auenburg+ installieren und aktuell halten"),
            Tab::Game => ("Spiel", "Ordner, Config und Einstellungen von EM4"),
            Tab::News => ("Neuigkeiten", "Was sich in Auenburg+ und im Hub geändert hat"),
        }
    }
}

/// One entry of the news page: where it comes from, the release, and whether it's newer
/// than what runs here.
type News = (&'static str, mods::Release, bool);

/// (colour, name, detail, what the folded status says when this row is the problem)
type StatusRow = (Color32, &'static str, String, &'static str);

type LoginSlot = Arc<Mutex<Option<Result<discord::Login, String>>>>;

struct AdapterApp {
    pin: String,
    token: String,
    game_dir: String,
    game_dir_state: Pick,
    config_path: String,
    config: Option<Config>,
    config_state: Pick,
    session: Option<Session>,
    http: ureq::Agent,
    shared: Arc<Mutex<Shared>>,
    // One guard for every session: threads of a session just disconnected may still
    // be finishing a write to the sync file.
    sync: Arc<Mutex<bool>>,
    game_running: bool,
    game_checked: Option<Instant>,
    show_game_log: bool,
    follow_log: bool,
    copied: Option<(&'static str, Instant)>,
    logo: Option<egui::TextureHandle>,
    background: Option<egui::TextureHandle>,
    update: Arc<Mutex<Option<update::Ready>>>,
    update_busy: Arc<AtomicBool>,
    // What the startup check finds installs on its own; later finds wait for a click.
    update_auto: bool,
    update_waiting: bool,
    /// When the hub and the catalog were last asked, for the next round and the hint.
    checked: (Instant, String),
    // The hub always opens on the dispatch tab: running a round is what it's for.
    tab: Tab,
    game_cfg: Result<GameCfg, String>,
    /// The edited copy of `game_cfg`'s settings; saved only on "Speichern".
    settings: Option<Settings>,
    exe_info: Option<setup::ExeInfo>,
    gui: Option<setup::Gui>,
    // Submod tab. Everything that talks to the mod server runs in a thread, so the
    // dispatch tab never waits on it.
    catalog: Arc<Mutex<Option<Result<mods::Catalog, String>>>>,
    catalog_busy: Arc<AtomicBool>,
    codes: Vec<String>,
    channel: String,
    code_input: Option<String>,
    code_note: Option<String>,
    job: Option<Arc<Mutex<mods::Job>>>,
    job_result: Option<Result<String, String>>,
    installed: Option<mods::Installed>,
    installed_checked: Option<Instant>,
    /// The hub's own releases from GitHub; the submod's come with the catalog.
    hub_news: Arc<Mutex<Vec<mods::Release>>>,
    /// "Auenburg+ 0.3.0" or "Hub 2.6.6", the entry open on the news page.
    news_pick: Option<String>,
    /// Date of the newest entry the news page has shown, for the dot in the rail.
    news_seen: String,
    /// The Discord login token; it lives in the Credential Manager, never in a log or text.
    login: Option<String>,
    login_name: Option<String>,
    join_guild: bool,
    login_job: Option<(Arc<AtomicBool>, LoginSlot)>,
    login_note: Option<String>,
}

impl AdapterApp {
    fn new(ctx: &egui::Context) -> Self {
        let texture = |name: &str, png: &[u8]| {
            eframe::icon_data::from_png_bytes(png).ok().map(|icon| {
                let image = egui::ColorImage::from_rgba_unmultiplied([icon.width as usize, icon.height as usize], &icon.rgba);
                ctx.load_texture(name, image, egui::TextureOptions::LINEAR)
            })
        };
        let (logo, background) = (texture("logo", LOGO), texture("background", BACKGROUND));
        let mut app = AdapterApp {
            pin: String::new(),
            token: String::new(),
            game_dir: read_setting(REG_GAME_DIR, DEFAULT_GAME_DIR),
            game_dir_state: Pick::Missing,
            config_path: read_setting(REG_CONFIG, &read_setting(REG_EMLST_CONFIG, "config.cfg")),
            config: None,
            config_state: Pick::Missing,
            session: None,
            http: ureq::Agent::config_builder()
                .timeout_global(Some(Duration::from_secs(10)))
                // AUBLst explains a 4xx in the body; `adapter::reply` reads it.
                .http_status_as_error(false)
                .build()
                .into(),
            shared: Arc::new(Mutex::new(Shared::default())),
            sync: Arc::new(Mutex::new(false)),
            game_running: false,
            game_checked: None,
            show_game_log: false,
            follow_log: true,
            copied: None,
            logo,
            background,
            update: Arc::new(Mutex::new(None)),
            update_busy: Arc::default(),
            update_auto: false,
            update_waiting: false,
            checked: (Instant::now(), String::new()),
            tab: Tab::Dispatch,
            game_cfg: Err(String::new()),
            settings: None,
            exe_info: None,
            gui: None,
            catalog: Arc::default(),
            catalog_busy: Arc::default(),
            codes: read_setting(REG_MOD_CODES, "").lines().map(str::to_string).filter(|c| !c.is_empty()).collect(),
            channel: read_setting(REG_MOD_CHANNEL, ""),
            code_input: None,
            code_note: None,
            job: None,
            job_result: None,
            installed: None,
            installed_checked: None,
            hub_news: Arc::default(),
            news_pick: None,
            news_seen: read_setting(REG_NEWS_SEEN, ""),
            login: cred::load(discord::CRED_TARGET),
            login_name: None,
            join_guild: read_setting(REG_DISCORD_JOIN, "1") != "0",
            login_job: None,
            login_note: None,
        };
        app.check_game_dir();
        app.reload_config();
        app.auto_setup();
        app.leave_emlst_config();
        app.check_updates();
        app.update_auto = true;
        app
    }

    /// Once, on the first start with a setting of the hub's own: later EmLst.exe's config is
    /// the player's choice.
    fn leave_emlst_config(&self) {
        if !read_setting(REG_CONFIG, "").is_empty() || self.config.is_none() {
            return;
        }
        write_setting(REG_CONFIG, &self.config_path);
        let current = read_setting(REG_EMLST_CONFIG, "");
        if let Some(file) = emlst_config(Path::new(&current), &Path::new(&self.game_dir).join("Mods")) {
            write_setting(REG_EMLST_CONFIG, &file.display().to_string());
        }
    }

    /// Asks GitHub for a new hub and the mod server for new submod versions.
    fn check_updates(&mut self) {
        self.load_catalog();
        let news = self.hub_news.clone();
        std::thread::spawn(move || match update::history() {
            Ok(list) => *news.lock().unwrap() = list,
            Err(e) => log_error(&format!("Hub-Neuigkeiten: {e}")),
        });
        let idle = self.update.lock().unwrap().is_none() && !self.update_busy.swap(true, Ordering::SeqCst);
        if idle {
            self.update_auto = false;
            let (shared, slot, busy) = (self.shared.clone(), self.update.clone(), self.update_busy.clone());
            std::thread::spawn(move || {
                *slot.lock().unwrap() = update::fetch(&shared);
                busy.store(false, Ordering::SeqCst);
            });
        }
        self.checked = (Instant::now(), chrono::Local::now().format("%H:%M").to_string());
    }

    /// Why a downloaded update can't go in right now: the restart would drop the session
    /// or cut the submod download.
    fn update_blocked(&self) -> Option<&'static str> {
        if self.session.is_some() {
            Some("wird nach dem Trennen installiert")
        } else if self.job_running() {
            Some("wird nach der Submod-Installation installiert")
        } else {
            None
        }
    }

    fn apply_update(&mut self, clicked: bool) {
        let Some(ready) = self.update.lock().unwrap().clone() else { return };
        if self.session.is_some() {
            if !self.update_waiting {
                self.note(Level::Info, &format!("Version {} geladen, wird nach dem Trennen installiert", ready.version));
                self.update_waiting = true;
            }
            return;
        }
        if self.update_blocked().is_some() || !(clicked || self.update_auto || self.update_waiting) {
            return;
        }
        *self.update.lock().unwrap() = None;
        match update::install(&ready) {
            Ok(()) => std::process::exit(0),
            Err(e) => self.fail(format!("Update auf {} fehlgeschlagen: {e}", ready.version)),
        }
    }

    fn fail(&self, text: String) {
        adapter::fail(&self.shared, text);
    }

    fn note(&self, level: Level, text: &str) {
        self.shared.lock().unwrap().push(level, text.into());
    }

    /// First start, or the game moved: look where a mod or Steam puts things before asking.
    /// A config that is there but broken stays, so its error stays visible.
    fn auto_setup(&mut self) {
        let Ok(exe) = std::env::current_exe() else { return };
        if !matches!(self.game_dir_state, Pick::Ok)
            && let Some(dir) = setup::find_game_dir(&exe)
        {
            self.game_dir = dir.display().to_string();
            write_setting(REG_GAME_DIR, &self.game_dir);
            self.check_game_dir();
            self.note(Level::Good, &format!("Spielordner gefunden: {}", self.game_dir));
        }
        if matches!(self.config_state, Pick::Missing) {
            let game = matches!(self.game_dir_state, Pick::Ok).then(|| PathBuf::from(&self.game_dir));
            if let Some(file) = setup::find_config(&exe, game.as_deref(), config_mod_id) {
                self.config_path = file.display().to_string();
                write_setting(REG_CONFIG, &self.config_path);
                self.reload_config();
                self.note(Level::Good, &format!("Config gefunden: {}", self.config_path));
            }
        }
    }

    fn check_game_dir(&mut self) {
        let dir = Path::new(&self.game_dir);
        self.game_dir_state = if !dir.is_dir() {
            Pick::Missing
        } else if !setup::is_game_dir(dir) {
            Pick::Broken("Hier liegt keine Em4.exe oder Em4Deluxe.exe".into())
        } else {
            Pick::Ok
        };
        self.load_game();
    }

    /// Reads em4.cfg and the exe header again: after a new folder, and after the game
    /// quits, because it writes its config on the way out.
    fn load_game(&mut self) {
        let dir = Path::new(&self.game_dir);
        self.exe_info = setup::game_exe(dir).and_then(|exe| setup::exe_info(&exe));
        self.gui = setup::is_game_dir(dir).then(|| setup::gui_state(dir));
        self.game_cfg = if matches!(self.game_dir_state, Pick::Ok) && !dir.join(gamecfg::FILE).is_file() {
            Err("Noch keine em4.cfg. Das Spiel legt sie beim ersten Start an.".into())
        } else {
            GameCfg::load(dir)
        };
        self.settings = self.game_cfg.as_ref().ok().map(GameCfg::settings);
    }

    fn reload_config(&mut self) {
        let path = adapter::beside_exe(&self.config_path);
        self.config = None;
        if !path.is_file() {
            self.config_state = Pick::Missing;
            return;
        }
        match load_config(&path) {
            Ok(c) => {
                self.config = Some(c);
                self.config_state = Pick::Ok;
            }
            Err(e) => {
                log_error(&format!("Config {}: {e}", path.display()));
                self.config_state = Pick::Broken(e);
            }
        }
    }

    fn ready(&self) -> bool {
        matches!(self.game_dir_state, Pick::Ok) && self.config.is_some()
    }

    // shortcut: runs on the UI thread, the window freezes for up to the 10 s timeout
    // when the server hangs. Move it to a thread if that turns out to happen.
    fn request_token(&mut self, resume: Option<adapter::Resume>) {
        let Some(config) = &self.config else { return };
        let mut body = config.raw["request_data"].clone();
        if !body.is_object() {
            return self.fail("In der Config fehlt request_data".into());
        }
        if !self.pin.is_empty() {
            body["pin"] = Value::String(self.pin.clone());
        }
        let api = Api::detect(&self.http, &config.api, &plain(&config.mod_id));
        match api.call(&self.http, "session_create", "", Some(&body)) {
            Ok(res) => match res["session_token"].as_str() {
                Some(token) => {
                    self.token = token.to_string();
                    self.start(api, resume);
                }
                None => self.fail(format!("Kein Code erhalten: {res}")),
            },
            Err(e) => self.fail(format!("Code anfordern fehlgeschlagen: {e}")),
        }
    }

    fn start(&mut self, api: Api, resume: Option<adapter::Resume>) {
        let Some(config) = &self.config else { return };
        self.shared.lock().unwrap().reset();
        *self.sync.lock().unwrap() = false;
        let game_dir = PathBuf::from(&self.game_dir);
        let sync_name = config.raw["sync_path"].as_str().unwrap_or(DEFAULT_SYNC_FILE);
        let sync_file = game_dir.join(sync_name);
        let session = Session {
            api,
            other_syncs: other_syncs(&game_dir, &sync_file),
            sync_file,
            resume,
            game_dir,
            token: self.token.clone(),
            mod_id: plain(&config.mod_id),
            http: self.http.clone(),
            stop: Arc::new(AtomicBool::new(false)),
            sync: self.sync.clone(),
            shared: self.shared.clone(),
        };
        self.note(Level::Good, "Code erhalten");

        if let Some(initial) = config.raw.get("initial_data").filter(|v| v.is_object()) {
            let mut initial = initial.clone();
            initial["mod_id"] = config.mod_id.clone();
            if let Err(e) = session.api.sync(&self.http, &self.token, &initial) {
                self.fail(format!("Startdaten senden fehlgeschlagen: {e}"));
            }
        }
        if session.resume.is_some() {
            session.set_round(true);
        }
        if let Err(e) = session.write_sync(&[], false) {
            self.fail(format!("Sync-Datei {}: {e}", session.sync_file.display()));
        }

        let log_session = session.clone();
        std::thread::spawn(move || adapter::run_log_monitor(log_session));
        // With v2 the log monitor's tick fetches commands and sends the log as well.
        if !matches!(session.api, Api::V2(_)) {
            let command_session = session.clone();
            std::thread::spawn(move || adapter::run_command_poller(command_session));
            let log_upload_session = session.clone();
            std::thread::spawn(move || adapter::run_log_uploader(log_upload_session));
        }
        self.session = Some(session);
    }

    /// The game runs another mod than the config's. The server fixes a session's mod and
    /// each config has its own sync file, so that mod's config needs a new code. The round
    /// itself goes on: its handshake was in that mod's sync file already.
    fn poll_wrong_mod(&mut self) {
        let Some(wrong) = self.shared.lock().unwrap().wrong_mod.take() else { return };
        let Some((old, server)) = self.config.as_ref().map(|c| (plain(&c.mod_id), c.api.clone())) else { return };
        let running = wrong.running;
        let mods = Path::new(&self.game_dir).join("Mods");
        let Some(file) = setup::config_of_mod(&mods, &running, config_mod_id) else {
            return self.fail(format!("Im Spiel läuft {running}, die Config gehört zu {old}. Für {running} ist keine Config zu finden, bitte selbst wählen."));
        };
        self.config_path = file.display().to_string();
        write_setting(REG_CONFIG, &self.config_path);
        self.reload_config();
        // The player connected to this server; a mod's own config may name another.
        if let Some(c) = &mut self.config {
            c.api = server;
        }
        self.disconnect();
        let late = wrong.resume.is_none();
        self.request_token(wrong.resume);
        if self.session.is_none() {
            return;
        }
        let switched = format!("Im Spiel läuft {running}, die Config gehörte zu {old}. Config umgestellt, neuer Code: {}", self.token);
        if late {
            self.note(Level::Warn, &format!("{switched}. Bitte die Runde neu starten, die Mod sucht die Leitstelle nur beim Rundenstart."));
        } else {
            self.note(Level::Good, &switched);
        }
    }

    fn disconnect(&mut self) {
        if let Some(s) = self.session.take() {
            s.stop.store(true, Ordering::Relaxed);
            // A command poll still running must not write into a round that is gone.
            *self.sync.lock().unwrap() = false;
            self.note(Level::Info, "Getrennt");
        }
        self.token.clear();
    }

    fn dispatch_url(&self) -> Option<String> {
        let config = self.config.as_ref().filter(|_| !self.token.is_empty())?;
        Some(format!("{}frontend?session_token={}", config.api.replace("backend/api.php", ""), self.token))
    }

    /// Starts `folder`, or without one the mod the dispatch config belongs to.
    fn run_game(&self, folder: Option<&str>) {
        let Some(exe) = setup::game_exe(Path::new(&self.game_dir)) else { return };
        let folder = match (folder, &self.config) {
            (Some(folder), _) => folder.to_string(),
            (None, Some(config)) => {
                setup::mod_folder(&adapter::beside_exe(&self.config_path)).unwrap_or_else(|| plain(&config.mod_id))
            }
            (None, None) => return,
        };
        let result = std::process::Command::new(&exe)
            .args(["-game", "-mod", &folder])
            .current_dir(&self.game_dir)
            .spawn();
        if let Err(e) = result {
            self.fail(format!("{} lässt sich nicht starten: {e}", exe.display()));
        }
    }

    /// Swaps the label for `done` for a moment instead of showing a separate notice.
    fn copy_button(&mut self, ui: &mut Ui, key: &'static str, label: String, done: String, text: String, enabled: bool) {
        let shown = match self.copied {
            Some((k, at)) if k == key && at.elapsed() < Duration::from_millis(1500) => done,
            _ => label,
        };
        if ui.add_enabled(enabled, egui::Button::new(shown)).on_hover_text("Kopieren").clicked() {
            ui.ctx().copy_text(text);
            self.copied = Some((key, Instant::now()));
            ui.ctx().request_repaint_after(Duration::from_millis(1600));
        }
    }

    fn status_rows(&self) -> [StatusRow; 4] {
        let sh = self.shared.lock().unwrap();
        let game = if self.game_running { (theme::GOOD, "Läuft") } else { (theme::OFF, "Nicht gestartet") };
        let game = (game.0, "Spiel", game.1.to_string(), "Spiel nicht gestartet");
        if self.session.is_none() {
            return [
                (theme::OFF, "Server", "Nicht verbunden".into(), "Nicht verbunden"),
                game,
                (theme::OFF, "Mod", "Keine Runde".into(), ""),
                (theme::OFF, "Befehle", "Keine".into(), ""),
            ];
        }
        let server = if let Some(t) = &sh.server_down_since {
            (theme::BAD, format!("Antwortet seit {t} nicht"), "Server antwortet nicht")
        } else if sh.rejecting {
            (theme::BAD, "Lehnt die Spieldaten ab".into(), "Server lehnt Daten ab")
        } else if let Some(t) = &sh.last_sent {
            (theme::GOOD, format!("Daten zuletzt {t} gesendet"), "")
        } else {
            (theme::GOOD, "Noch keine Spieldaten".into(), "")
        };
        let round = match &sh.round_since {
            Some(t) => (theme::GOOD, format!("Seit {t} in der Runde"), ""),
            None => (theme::WARN, "Wartet auf den Rundenstart".into(), "Wartet auf die Mod"),
        };
        let commands = if sh.unacked > 0 {
            let verb = if sh.unacked == 1 { "wartet" } else { "warten" };
            (theme::WARN, format!("{} {verb} auf Bestätigung", sh.unacked), "Befehle unbestätigt")
        } else if sh.round_since.is_none() {
            (theme::WARN, "Bleiben auf dem Server".into(), "Befehle warten")
        } else if sh.delivered > 0 {
            (theme::GOOD, format!("{} ans Spiel übergeben", sh.delivered), "")
        } else {
            (theme::GOOD, "Noch keine".into(), "")
        };
        [
            (server.0, "Server", server.1, server.2),
            game,
            (round.0, "Mod", round.1, round.2),
            (commands.0, "Befehle", commands.1, commands.2),
        ]
    }

    /// Lets whatever isn't a button in `ui` move the window, as a title bar would.
    fn drag_window(ui: &mut Ui) {
        let drag = ui.interact(ui.max_rect(), ui.scope_id().with("drag"), egui::Sense::click_and_drag());
        if drag.drag_started_by(egui::PointerButton::Primary) {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
        }
    }

    /// The pages as a narrow column of icons, as in a game launcher.
    fn rail(&mut self, ui: &mut Ui) {
        Self::drag_window(ui);
        let edge = ui.max_rect().left();
        let behind = self.update_available().then(|| self.versions_behind());
        let news_dot = self.tab != Tab::News && self.news().first().is_some_and(|n| n.1.published_at > self.news_seen);
        ui.vertical_centered(|ui| {
            ui.spacing_mut().item_spacing.y = 4.0;
            ui.add_space(12.0);
            if let Some(logo) = &self.logo {
                ui.add(egui::Image::from_texture((logo.id(), vec2(30.0, 30.0))).corner_radius(4));
            }
            ui.add_space(14.0);
            for (tab, glyph, label) in Tab::ALL {
                let (rect, item) = ui.allocate_exact_size(vec2(58.0, 54.0), egui::Sense::click());
                let on = self.tab == tab;
                let painter = ui.painter();
                if on {
                    painter.rect_filled(rect, 6, theme::BOX);
                    let bar = egui::Rect::from_min_size(egui::pos2(edge, rect.top() + 12.0), vec2(3.0, rect.height() - 24.0));
                    painter.rect_filled(bar, 0, theme::ACCENT);
                } else if item.hovered() {
                    painter.rect_filled(rect, 6, theme::BOX.gamma_multiply(0.6));
                }
                let color = if on { theme::STRONG } else if item.hovered() { theme::TEXT } else { theme::DIM };
                painter.text(rect.center_top() + vec2(0.0, 19.0), egui::Align2::CENTER_CENTER, glyph, egui::FontId::proportional(20.0), color);
                painter.text(rect.center_top() + vec2(0.0, 41.0), egui::Align2::CENTER_CENTER, label, egui::FontId::proportional(10.5), color);
                let corner = rect.center_top() + vec2(13.0, 9.0);
                match (tab, behind) {
                    (Tab::Submod, Some(Some(n))) => {
                        let text = if n > 9 { "9+".to_string() } else { n.to_string() };
                        let galley = painter.layout_no_wrap(text, egui::FontId::new(10.0, theme::bold()), Color32::WHITE);
                        let size = vec2((galley.size().x + 8.0).max(16.0), 16.0);
                        let badge = egui::Rect::from_center_size(corner, size);
                        painter.rect_filled(badge, 8.0, theme::ACCENT);
                        painter.galley(badge.center() - galley.size() / 2.0, galley, Color32::WHITE);
                    }
                    (Tab::Submod, Some(None)) => {
                        painter.circle_filled(corner, 3.5, theme::ACCENT);
                    }
                    (Tab::News, _) if news_dot => {
                        painter.circle_filled(corner, 3.5, theme::ACCENT);
                    }
                    _ => {}
                }
                if item.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                    self.tab = tab;
                }
            }
        });
    }

    /// Above the page: its name, the connection and the window buttons.
    fn header(&mut self, ui: &mut Ui, rows: &[StatusRow; 4]) {
        Self::drag_window(ui);
        // Like the connection note in the AUBLst top bar: icon and coloured text, no frame.
        let (color, text) = if self.session.is_none() {
            (theme::DIM, "Getrennt")
        } else if rows.iter().any(|r| r.0 == theme::BAD) {
            (theme::BAD_TEXT, "Störung")
        } else if rows[2].0 != theme::GOOD {
            (theme::WARN_TEXT, "Wartet aufs Spiel")
        } else {
            (if rows.iter().all(|r| r.0 == theme::GOOD) { theme::GOOD_TEXT } else { theme::WARN_TEXT }, "Verbunden")
        };
        let wifi = if color == theme::GOOD_TEXT { icon::WIFI } else { icon::WIFI_OFF };
        let hub_update = self.update.lock().unwrap().as_ref().map(|r| r.version.clone());
        let (title, subtitle) = self.tab.heading();
        let bar = ui.max_rect();
        ui.horizontal(|ui| {
            ui.set_min_height(bar.height());
            ui.label(RichText::new(title).size(18.0).family(theme::semibold()).color(theme::STRONG));
            ui.add_space(4.0);
            ui.label(RichText::new(subtitle).size(12.0).color(theme::DIM));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                let bar_button = |ui: &mut Ui, glyph: &str, hover: &str| {
                    ui.add(egui::Button::new(RichText::new(glyph).size(15.0)).frame_when_inactive(false).min_size(vec2(36.0, 30.0)))
                        .on_hover_text(hover)
                        .clicked()
                };
                if bar_button(ui, icon::CLOSE, "Schließen") {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
                if bar_button(ui, icon::MINIMIZE, "Minimieren") {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                }
                ui.add_space(12.0);
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.label(RichText::new(text).size(12.0).color(color));
                ui.label(RichText::new(wifi).size(14.0).color(color));
                if let Some(version) = hub_update {
                    ui.add_space(6.0);
                    let blocked = self.update_blocked();
                    let (glyph, hover) = match blocked {
                        Some(why) => (theme::DIM, format!("Version {version} ist geladen und {why}.")),
                        None => (theme::GOOD, format!("Version {version} installieren. Der Hub startet neu.")),
                    };
                    let button = egui::Button::new(RichText::new(icon::DOWNLOAD).size(18.0).color(glyph))
                        .frame_when_inactive(false)
                        .min_size(vec2(36.0, 30.0));
                    if ui.add(button).on_hover_text(hover).clicked() && blocked.is_none() {
                        self.apply_update(true);
                    }
                }
            });
        });
    }

    /// The same on every tab, like a launcher's: the game starts from here.
    fn bottom_bar(&mut self, ui: &mut Ui) {
        let bar = ui.max_rect();
        ui.horizontal(|ui| {
            ui.set_min_height(BIG_BUTTON.y);
            let folder = ui.add_enabled(Path::new(&self.game_dir).is_dir(), egui::Button::new(with_icon(icon::FOLDER, "Spielordner")));
            if folder.on_hover_text("Im Explorer öffnen").clicked() {
                shell_open(&self.game_dir);
            }
            if ui.button(with_icon(icon::DISCORD, "Discord")).on_hover_text(DISCORD).clicked() && !shell_open(DISCORD) {
                self.fail("Browser öffnen fehlgeschlagen".into());
            }
            ui.with_layout(Layout::right_to_left(Align::Max), |ui| {
                ui.label(RichText::new(format!("v{}", env!("CARGO_PKG_VERSION"))).size(11.0).color(theme::HINT));
            });
        });
        let can_start = matches!(self.game_dir_state, Pick::Ok) && self.config.is_some() && !self.game_running && !self.job_running();
        let hover = if self.game_running {
            "Das Spiel läuft schon"
        } else if self.job_running() {
            "Der Submod wird gerade installiert"
        } else {
            "Erst Spielordner und Config wählen"
        };
        let label = RichText::new(with_icon(icon::PLAY, "Spiel starten")).size(16.0).family(theme::semibold()).color(theme::STRONG);
        let side = |left: u8, right: u8| egui::CornerRadius { nw: left, sw: left, ne: right, se: right };
        let button = egui::Button::new(label).fill(theme::LAUNCH).corner_radius(side(5, 0));
        let start = egui::Rect::from_center_size(bar.center(), vec2(210.0, BIG_BUTTON.y));
        let (main, arrow) = start.split_left_right_at_x(start.right() - 34.0);
        if ui.add_enabled_ui(can_start, |ui| ui.put(main, button).on_disabled_hover_text(hover).clicked()).inner {
            self.run_game(None);
        }
        // The menu stays open without a config: its entries don't need one.
        let caret = RichText::new(icon::CARET_DOWN).size(15.0).color(theme::STRONG);
        let arrow = ui.put(arrow, egui::Button::new(caret).fill(theme::LAUNCH).corner_radius(side(0, 5)));
        ui.painter().vline(arrow.rect.left(), arrow.rect.y_range().shrink(8.0), Stroke::new(1.0, theme::CHROME.gamma_multiply(0.6)));
        egui::Popup::menu(&arrow.on_hover_text("Weitere Startarten")).align(egui::RectAlign::TOP_START).show(|ui| self.start_menu(ui));
    }

    fn start_menu(&mut self, ui: &mut Ui) {
        ui.set_min_width(230.0);
        let busy = if self.game_running {
            Some("Das Spiel läuft schon.".to_string())
        } else if !matches!(self.game_dir_state, Pick::Ok) {
            Some("Erst den Spielordner im Reiter Spiel wählen.".into())
        } else {
            None
        };

        let submod = Path::new(&self.game_dir).join("Mods").join(SUBMOD_FOLDER);
        let why = busy.clone().or_else(|| (!submod.is_dir()).then(|| format!("{SUBMOD_FOLDER} ist nicht installiert.")));
        let start = ui
            .add_enabled(why.is_none() && !self.job_running(), egui::Button::new(with_icon(icon::PLAY, "Submod starten")))
            .on_hover_text(format!("Startet {SUBMOD_FOLDER}, auch wenn die Leitstellen-Config auf einen anderen Mod-Ordner zeigt."))
            .on_disabled_hover_text(why.unwrap_or_else(|| "Der Submod wird gerade installiert.".into()));
        if start.clicked() {
            self.run_game(Some(SUBMOD_FOLDER));
        }

        let channel = self.selected_channel();
        let why = match &channel {
            None => Some("Der Mod-Server hat keine Version genannt.".to_string()),
            Some(c) => self.submod_lock(c),
        }
        .or_else(|| self.installed.is_none().then(|| "Der Submod ist nicht installiert.".into()))
        .or_else(|| self.job_running().then(|| "Der Submod wird gerade installiert.".into()));
        let repair = ui
            .add_enabled(why.is_none(), egui::Button::new(with_icon(icon::WRENCH, "Submod reparieren")))
            .on_hover_text(REPAIR_HINT)
            .on_disabled_hover_text(why.unwrap_or_default());
        if repair.clicked()
            && let Some(channel) = channel
        {
            self.start_job(channel, false);
            // The progress bar lives there.
            self.tab = Tab::Submod;
        }

        ui.separator();
        let hint = "Lässt Steam die Dateien von EMERGENCY 4 Deluxe prüfen und fehlerhafte neu laden. Prüft nur das Grundspiel, \
                    nicht AUBMP und nicht den Submod. Eine gepatchte Em4.exe (4-GB-Patch) ersetzt Steam dabei durch die Originaldatei.";
        let validate = ui
            .add_enabled(!self.game_running, egui::Button::new(with_icon(icon::SHIELD_CHECK, "Steam-Dateien prüfen")))
            .on_hover_text(hint)
            .on_disabled_hover_text("Erst das Spiel beenden.");
        if validate.clicked() && !shell_open(STEAM_VALIDATE) {
            self.fail("Steam lässt sich nicht öffnen".into());
        }
    }

    /// Without folder and config there is no code; the dispatch tab says where to fix that.
    fn setup_hint(&mut self, ui: &mut Ui) {
        if self.ready() || self.session.is_some() {
            return;
        }
        ui.horizontal(|ui| {
            ui.label(RichText::new(icon::WARN).color(theme::WARN));
            ui.label(RichText::new("Spielordner oder Config fehlt.").color(theme::WARN_TEXT));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button("Im Reiter Spiel wählen").clicked() {
                    self.tab = Tab::Game;
                }
            });
        });
    }

    fn game_settings(&mut self, ui: &mut Ui) {
        let stored = match &self.game_cfg {
            Ok(cfg) => cfg.settings(),
            Err(e) => {
                ui.label(RichText::new(e).color(theme::DIM));
                return;
            }
        };
        let Some(s) = &mut self.settings else { return };
        let running = self.game_running;
        if running {
            ui.label(RichText::new("Das Spiel schreibt die Datei beim Beenden neu, ändern geht erst danach.").color(theme::DIM));
        }
        let changed = *s != stored;
        let (mut save, mut reset) = (false, false);
        ui.add_enabled_ui(!running, |ui| {
            ui.spacing_mut().slider_width = 220.0;
            egui::Grid::new("game_settings").num_columns(2).spacing(vec2(18.0, 10.0)).show(ui, |ui| {
                ui.label(with_icon(icon::MONITOR, "Auflösung"));
                resolution_combo(ui, s);
                ui.end_row();
                ui.label("");
                ui.horizontal(|ui| {
                    ui.checkbox(&mut s.fullscreen, "Vollbild");
                    ui.checkbox(&mut s.shadows, "Schatten");
                });
                ui.end_row();
                for ((_, label, max), v) in gamecfg::DETAILS.iter().zip(&mut s.details) {
                    ui.label(*label);
                    ui.add(egui::Slider::new(v, 0..=*max).custom_formatter(|n, _| gamecfg::level_name(n as u8, *max).into()));
                    ui.end_row();
                }
                for (i, ((_, label), v)) in gamecfg::VOLUMES.iter().zip(&mut s.volumes).enumerate() {
                    ui.label(if i == 0 { with_icon(icon::SPEAKER, label) } else { format!("      {label}") });
                    ui.add(egui::Slider::new(v, 0.0..=1.0).custom_formatter(|n, _| format!("{:.0} %", n * 100.0)));
                    ui.end_row();
                }
            });
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let flash = matches!(self.copied, Some(("cfg", at)) if at.elapsed() < Duration::from_millis(1500));
                    let label = if flash && !changed { with_icon(icon::CHECK, "Gespeichert") } else { with_icon(icon::SAVE, "Speichern") };
                    save = ui.add_enabled(changed, egui::Button::new(label)).clicked();
                    reset = ui.add_enabled(changed, egui::Button::new("Verwerfen")).clicked();
                });
            });
        });
        if reset {
            self.settings = Some(stored);
        } else if save
            && let (Ok(cfg), Some(s)) = (&mut self.game_cfg, &self.settings)
        {
            cfg.apply(s);
            match cfg.save() {
                Ok(()) => {
                    self.copied = Some(("cfg", Instant::now()));
                    ui.ctx().request_repaint_after(Duration::from_millis(1600));
                }
                Err(e) => self.fail(e),
            }
        }
    }

    fn logs(&mut self, ui: &mut Ui) {
        let log = adapter::last_game_log(Path::new(&self.game_dir));
        let crash = adapter::beside_exe(CRASH_LOG);
        let crashed_at = std::fs::metadata(&crash).and_then(|m| m.modified()).ok();
        ui.horizontal(|ui| {
            let open_log = ui
                .add_enabled(log.is_some(), egui::Button::new(with_icon(icon::FILE, adapter::LOG_FILE)))
                .on_hover_text("Das Log des laufenden oder letzten Spiels. Der nächste Start überschreibt es.");
            if open_log.clicked()
                && let Some(log) = &log
            {
                shell_open(&log.display().to_string());
            }
            let open_crash = ui
                .add_enabled(crashed_at.is_some(), egui::Button::new(with_icon(icon::WARN, "Letzter Absturz")))
                .on_hover_text("Das Log des Spiels, das zuletzt abgestürzt ist. Läuft eine Sitzung, geht es ohne Namen und IP-Adressen auch an die Leitstelle.")
                .on_disabled_hover_text("Noch kein Absturz. Stürzt das Spiel ab, während der Hub offen ist, hebt er das Log auf.");
            if open_crash.clicked() {
                shell_open(&crash.display().to_string());
            }
            if let Some(at) = crashed_at {
                let at = chrono::DateTime::<chrono::Local>::from(at).format("vom %d.%m.%Y, %H:%M");
                ui.label(RichText::new(at.to_string()).size(11.5).color(theme::HINT));
            }
        });
    }

    /// EM4 writes no crash report of its own, only the end of logfile.txt knows.
    fn keep_crash_log(&self) {
        let Some(log) = adapter::last_game_log(Path::new(&self.game_dir)).and_then(|p| std::fs::read(p).ok()) else { return };
        if !gamecfg::crashed(&log) {
            return;
        }
        match std::fs::write(adapter::beside_exe(CRASH_LOG), &log) {
            Ok(()) => self.note(Level::Warn, "Das Spiel ist abgestürzt. Das Log liegt im Reiter Spiel unter Letzter Absturz."),
            Err(e) => self.fail(format!("Absturz-Log nicht gesichert: {e}")),
        }
        if let Some(session) = self.session.clone() {
            std::thread::spawn(move || adapter::send_crash_log(&session, &log));
        }
    }

    /// Only tells: patching would mean shipping a modified game exe, and the GUI installer is
    /// AUBMP's, the player runs it. A warning's title opens where the fix is.
    fn game_checks(&self, ui: &mut Ui) {
        use setup::Gui;
        let no_exe = (theme::OFF, "Keine Spiel-Exe", "Erst den Spielordner wählen.");
        let patch = match self.exe_info {
            None => no_exe,
            Some(info) if info.large_address => (theme::GOOD, "4-GB-Patch aktiv", "Das Spiel darf bis zu 4 GB Speicher nutzen."),
            Some(info) if info.steam_drm => {
                (theme::WARN, "4-GB-Patch fehlt", "Steam-Fassung ohne Patch, das Spiel nutzt höchstens 2 GB Speicher.")
            }
            Some(_) => (theme::WARN, "4-GB-Patch fehlt", "Das Spiel nutzt höchstens 2 GB Speicher."),
        };
        let gui = match self.gui {
            None => no_exe,
            Some(Gui::Installed) => (theme::GOOD, "GUI installiert", "Das Spiel zeigt die Oberfläche von Auenburg."),
            Some(Gui::Missing) => {
                (theme::WARN, "GUI fehlt", "Das Spiel zeigt die Original-Oberfläche. In 2_GUI gui_installer_11.exe ausführen.")
            }
            Some(Gui::Partial) => {
                (theme::WARN, "GUI unvollständig", "Einige Dateien sind nicht die des Installers. gui_installer_11.exe noch einmal ausführen.")
            }
        };
        let folder = Path::new(&self.game_dir).join(GUI_FOLDER).display().to_string();
        let items = [(icon::MEMORY, patch, EM4P.to_string(), "EM4P öffnen"), (icon::MONITOR, gui, folder, "2_GUI öffnen")];
        ui.columns(2, |cols| {
            for (ui, (glyph, (color, title, detail), target, action)) in cols.iter_mut().zip(items) {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(glyph).size(20.0).color(color));
                    let warn = color == theme::WARN;
                    let label = ui.add(egui::Label::new(RichText::new(title).size(14.5).color(theme::STRONG)).sense(egui::Sense::click()).selectable(false));
                    let hover = if warn { format!("{detail}\nKlick: {action}") } else { detail.to_string() };
                    let label = label.on_hover_text(hover);
                    if warn && label.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() && !shell_open(&target) {
                        self.fail(format!("{target} lässt sich nicht öffnen"));
                    }
                });
            }
        });
    }

    /// The last answer stays on screen while the server is asked again, unless it was an error.
    fn load_catalog(&self) {
        let (slot, codes, busy, login) = (self.catalog.clone(), self.codes.clone(), self.catalog_busy.clone(), self.login.clone());
        if matches!(*slot.lock().unwrap(), Some(Err(_))) {
            *slot.lock().unwrap() = None;
        }
        busy.store(true, Ordering::SeqCst);
        std::thread::spawn(move || {
            *slot.lock().unwrap() = Some(mods::fetch_catalog(&mods::server(), &codes, login.as_deref()));
            busy.store(false, Ordering::SeqCst);
        });
    }

    /// The channels of the first mod in the catalog. shortcut: one mod only, the server
    /// knows just the submod today; list them side by side once there is a second.
    /// The submod's old mod id sorts before AUBPlus and may keep channels, so it's skipped.
    fn channels(&self) -> Vec<mods::Channel> {
        let catalog = self.catalog.lock().unwrap();
        let Some(Ok(catalog)) = catalog.as_ref() else { return Vec::new() };
        let current: Vec<_> = catalog.channels.iter().filter(|c| !mods::renamed_away(&c.folder)).collect();
        let first = current.first().map(|c| c.mod_id.clone()).unwrap_or_default();
        current.into_iter().filter(|c| c.mod_id == first).cloned().collect()
    }

    /// The chosen channel, else the one with the newest version: a tester who just
    /// entered a code lands on the test channel.
    fn selected_channel(&self) -> Option<mods::Channel> {
        let channels = self.channels();
        let newest = channels.iter().max_by(|a, b| a.published_at.cmp(&b.published_at)).cloned();
        channels.into_iter().find(|c| c.name == self.channel).or(newest)
    }

    fn update_available(&self) -> bool {
        match (&self.installed, self.selected_channel()) {
            (Some(i), Some(c)) => i.version != c.version,
            _ => false,
        }
    }

    /// Versions published since the installed one; None when the server doesn't say.
    fn versions_behind(&self) -> Option<usize> {
        self.selected_channel()?.behind(&self.installed.as_ref()?.version)
    }

    /// By number, not by place in the history: builds from other channels sit in between.
    fn release_is_new(&self, release: &mods::Release) -> bool {
        self.installed.as_ref().is_some_and(|i| update::newer(&release.version, &i.version))
    }

    fn job_running(&self) -> bool {
        self.job.is_some()
    }

    /// Picks up what worker threads finished: unknown codes, the end of an install.
    fn poll_submod(&mut self) {
        let unknown = match self.catalog.lock().unwrap().as_mut() {
            Some(Ok(c)) => std::mem::take(&mut c.unknown_codes),
            _ => Vec::new(),
        };
        if !unknown.is_empty() {
            self.codes.retain(|c| !unknown.contains(c));
            write_setting(REG_MOD_CODES, &self.codes.join("\n"));
            self.code_note = Some(format!("Der Code {} gehört zu keinem Kanal.", unknown.join(", ")));
        }
        // Taken once, so a verdict is not acted on every frame.
        let check = match self.catalog.lock().unwrap().as_mut() {
            Some(Ok(c)) => {
                let sent = c.sent_with.as_deref();
                mods::current_verdict(std::mem::replace(&mut c.login, mods::LoginCheck::NotSent), sent, self.login.as_deref())
            }
            _ => mods::LoginCheck::NotSent,
        };
        match check {
            mods::LoginCheck::Valid(name) => self.login_name = Some(name),
            mods::LoginCheck::Rejected => {
                cred::forget(discord::CRED_TARGET);
                self.login = None;
                self.login_name = None;
                self.login_note = Some("Die Discord-Anmeldung ist abgelaufen. Bitte neu anmelden.".into());
            }
            _ => {}
        }
        let done = self.login_job.as_ref().and_then(|(_, slot)| slot.lock().unwrap().take());
        if let Some(result) = done {
            self.login_job = None;
            match result {
                Ok(l) => match cred::store(discord::CRED_TARGET, &l.token) {
                    Ok(()) => {
                        self.login = Some(l.token);
                        self.login_name = Some(l.name);
                        self.login_note = None;
                        self.load_catalog();
                    }
                    Err(e) => self.login_note = Some(e),
                },
                Err(e) => self.login_note = Some(e),
            }
        }
        let finished = self.job.as_ref().and_then(|j| j.lock().unwrap().result.clone());
        if let Some(result) = finished {
            self.job = None;
            match &result {
                Ok(text) => self.note(Level::Good, text),
                Err(e) => self.note(Level::Bad, &format!("Submod: {e}")),
            }
            self.job_result = Some(result);
            self.installed_checked = None;
            if let Some(moved) = mods::moved_path(Path::new(&self.config_path)) {
                self.config_path = moved.display().to_string();
                write_setting(REG_CONFIG, &self.config_path);
                self.reload_config();
            }
            // A hub kept in the moved folder still points at the old one for updates and
            // its files beside the exe, so it starts again from where it now lies.
            if let Some(exe) = std::env::current_exe().ok().and_then(|e| mods::moved_path(&e))
                && std::process::Command::new(&exe).spawn().is_ok()
            {
                std::process::exit(0);
            }
            // A fresh install brings its dispatch config; take it if none is chosen yet.
            self.auto_setup();
        }
        let stale = self.installed_checked.is_none_or(|t| t.elapsed() > Duration::from_secs(2));
        if stale && let Some(channel) = self.selected_channel() {
            self.installed = mods::installed_in(&Path::new(&self.game_dir).join("Mods"), &channel.folder);
            self.installed_checked = Some(Instant::now());
        }
    }

    fn start_job(&mut self, channel: mods::Channel, trust: bool) {
        let job = Arc::new(Mutex::new(mods::Job::default()));
        let (codes, game_dir, slot, login) = (self.codes.clone(), PathBuf::from(&self.game_dir), job.clone(), self.login.clone());
        let cache = adapter::beside_exe("hashcache.json");
        std::thread::spawn(move || mods::run(mods::server(), codes, channel, game_dir, cache, trust, login, slot));
        self.job = Some(job);
        self.job_result = None;
    }

    /// Why installing is not possible right now, if it isn't.
    fn submod_lock(&self, channel: &mods::Channel) -> Option<String> {
        if self.session.is_some() {
            Some("Während einer Leitstellen-Sitzung gesperrt. Erst trennen.".into())
        } else if self.game_running {
            Some("Erst das Spiel beenden.".into())
        } else if !matches!(self.game_dir_state, Pick::Ok) {
            Some("Erst den Spielordner im Reiter Spiel wählen.".into())
        } else if !Path::new(&self.game_dir).join("Mods").join(&channel.base_folder).is_dir() {
            Some(format!("{} fehlt. Nötig ist {} {}.", channel.base_folder, channel.base_folder, channel.base_label))
        } else {
            None
        }
    }

    fn mod_server(&mut self, ui: &mut Ui) {
        let loaded = self.catalog.lock().unwrap().as_ref().map(|r| r.as_ref().map(|_| ()).map_err(Clone::clone));
        let channels = self.channels();
        match loaded {
            None => {
                ui.label(RichText::new("Frage den Server nach Versionen.").color(theme::DIM));
            }
            Some(Err(e)) => {
                ui.label(RichText::new(format!("Server nicht erreichbar: {e}")).color(theme::DIM));
                if ui.button("Erneut versuchen").clicked() {
                    self.load_catalog();
                }
            }
            Some(Ok(())) if channels.is_empty() => {
                ui.label(RichText::new("Auf dem Server liegt noch keine Version.").color(theme::DIM));
            }
            Some(Ok(())) => self.mod_version(ui, &channels),
        }
        self.add_code(ui);
        ui.add_space(2.0);
        ui.separator();
        self.discord_login(ui);
    }

    fn mod_version(&mut self, ui: &mut Ui, channels: &[mods::Channel]) {
        let Some(channel) = self.selected_channel() else { return };
        let title = if channel.mod_name == channel.mod_id { channel.folder.clone() } else { channel.mod_name.clone() };
        let running = self.job_running();
        ui.horizontal(|ui| {
            ui.label(RichText::new(title).size(16.0).family(theme::semibold()).color(theme::STRONG));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                for c in channels.iter().rev() {
                    let label = if c.public { c.name.clone() } else { format!("{} (privat)", c.name) };
                    if ui.add_enabled(!running, egui::Button::selectable(c.name == channel.name, label)).clicked() {
                        self.channel = c.name.clone();
                        write_setting(REG_MOD_CHANNEL, &self.channel);
                        self.installed_checked = None;
                    }
                }
            });
        });

        let size = format!("{:.0} MB", channel.download_bytes as f64 / 1048576.0);
        let (text, action) = match &self.installed {
            None => (format!("Nicht installiert, neu ist {} ({size})", channel.version), Some("Installieren")),
            Some(i) if i.version != channel.version => {
                let news = match channel.behind(&i.version) {
                    Some(1) => "1 neue Version, ".to_string(),
                    Some(n) => format!("{n} neue Versionen, "),
                    None => String::new(),
                };
                (format!("Installiert {}, neu ist {} ({news}{size} höchstens)", i.version, channel.version), Some("Aktualisieren"))
            }
            Some(i) => (format!("Installiert {}, aktuell", i.version), None),
        };
        let lock = self.submod_lock(&channel);
        ui.horizontal(|ui| {
            // The button keeps its room, a long line wraps instead of running under it.
            let room = vec2(ui.available_width() - 150.0, 0.0);
            ui.allocate_ui(room, |ui| ui.add(egui::Label::new(RichText::new(text).color(theme::TEXT)).wrap()));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| match action {
                Some(action) => {
                    let label = RichText::new(action).size(14.0).color(theme::ON_PRIMARY);
                    let button = egui::Button::new(label).fill(theme::PRIMARY).min_size(vec2(130.0, 32.0));
                    let hover = lock.clone().unwrap_or_default();
                    if ui.add_enabled(lock.is_none() && !running, button).on_disabled_hover_text(hover).clicked() {
                        self.start_job(channel.clone(), true);
                    }
                }
                None => {
                    ui.label(RichText::new(with_icon(icon::CHECK, "Aktuell")).color(theme::GOOD_TEXT));
                }
            });
        });
        if let Some(lock) = &lock {
            ui.horizontal(|ui| {
                ui.label(RichText::new(icon::WARN).color(theme::WARN));
                ui.label(RichText::new(lock).color(theme::WARN_TEXT));
            });
        }

        if let Some(job) = &self.job {
            let j = job.lock().unwrap().clone();
            let share = if j.total > 0 { j.done as f32 / j.total as f32 } else { 0.0 };
            let detail = match j.phase.as_str() {
                _ if j.total == 0 => j.phase.clone(),
                "Prüfe Dateien" => format!("{}: {} von {}", j.phase, j.done, j.total),
                _ => format!("{}: {:.0} von {:.0} MB", j.phase, j.done as f64 / 1048576.0, j.total as f64 / 1048576.0),
            };
            ui.add(theme::progress(share, detail).desired_height(22.0));
            ui.ctx().request_repaint_after(Duration::from_millis(200));
        } else if let Some(result) = &self.job_result {
            let (color, text) = match result {
                Ok(t) => (theme::GOOD_TEXT, t.as_str()),
                Err(e) => (theme::BAD_TEXT, e.as_str()),
            };
            ui.add(egui::Label::new(RichText::new(text).color(color)).wrap());
        }

        ui.horizontal_wrapped(|ui| {
            let can_repair = self.installed.is_some() && lock.is_none() && !running;
            if ui.add_enabled(can_repair, egui::Button::new("Reparieren")).on_hover_text(REPAIR_HINT).clicked() {
                self.start_job(channel.clone(), false);
            }
            let dir = Path::new(&self.game_dir).join("Mods").join(&channel.folder);
            if ui.add_enabled(dir.is_dir(), egui::Button::new(with_icon(icon::FOLDER, "Mod-Ordner"))).clicked() {
                shell_open(&dir.display().to_string());
            }
            let busy = self.catalog_busy.load(Ordering::SeqCst) || self.update_busy.load(Ordering::SeqCst);
            // The card is narrow: the last check goes in the tooltip, not beside the button.
            let label = if busy { "Suche …" } else { "Nach Updates suchen" };
            let hover = format!(
                "Fragt den Server nach neuen Submod-Versionen und GitHub nach einem neuen Hub. Zuletzt geprüft {}.",
                self.checked.1
            );
            let check = egui::Button::new(with_icon(icon::REFRESH, label));
            if ui.add_enabled(!busy, check).on_hover_text(&hover).on_disabled_hover_text(&hover).clicked() {
                self.check_updates();
            }
        });
    }

    /// Testers get a code for a private channel; it stays in the registry.
    fn add_code(&mut self, ui: &mut Ui) {
        let mut submit = false;
        ui.horizontal(|ui| match &mut self.code_input {
            None => {
                if ui.button("Mit Code hinzufügen").clicked() {
                    self.code_input = Some(String::new());
                    self.code_note = None;
                }
                if let Some(note) = &self.code_note {
                    ui.label(RichText::new(note).color(theme::WARN_TEXT));
                }
            }
            Some(code) => {
                let field = ui.add(egui::TextEdit::singleline(code).hint_text("Zugangscode").char_limit(40).desired_width(170.0));
                field.request_focus();
                submit = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                submit |= ui.add_enabled(!code.trim().is_empty(), egui::Button::new("Hinzufügen")).clicked();
                if ui.button("Abbrechen").clicked() {
                    self.code_input = None;
                }
            }
        });
        if submit && let Some(code) = self.code_input.take().map(|c| c.trim().to_uppercase()).filter(|c| !c.is_empty()) {
            if !self.codes.contains(&code) {
                self.codes.push(code);
                write_setting(REG_MOD_CODES, &self.codes.join("\n"));
            }
            // The newest channel wins, which is usually the one the code just opened.
            self.channel.clear();
            self.load_catalog();
        }
    }

    fn discord_login(&mut self, ui: &mut Ui) {
        if let Some((cancel, _)) = &self.login_job {
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new());
                ui.label(RichText::new("Warte auf die Anmeldung im Browser").color(theme::DIM));
                if ui.button("Abbrechen").clicked() {
                    cancel.store(true, Ordering::SeqCst);
                }
            });
            ui.ctx().request_repaint_after(Duration::from_millis(200));
        } else if let Some(token) = self.login.clone() {
            ui.horizontal(|ui| {
                // The name arrives with the catalog; offline it may never come.
                match &self.login_name {
                    Some(name) => {
                        ui.label(RichText::new("Mit Discord angemeldet als").color(theme::TEXT));
                        ui.label(RichText::new(name).family(theme::semibold()).color(theme::STRONG));
                    }
                    None => {
                        ui.label(RichText::new("Mit Discord angemeldet").color(theme::TEXT));
                    }
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.button(with_icon(icon::DISCONNECT, "Abmelden")).clicked() {
                        cred::forget(discord::CRED_TARGET);
                        self.login = None;
                        self.login_name = None;
                        std::thread::spawn(move || discord::logout(&mods::server(), &token));
                        self.load_catalog();
                    }
                });
            });
        } else {
            ui.horizontal_wrapped(|ui| {
                if ui.button(with_icon(icon::DISCORD, "Mit Discord anmelden")).clicked() {
                    let (cancel, slot) = (Arc::new(AtomicBool::new(false)), LoginSlot::default());
                    let (c, s, join) = (cancel.clone(), slot.clone(), self.join_guild);
                    std::thread::spawn(move || *s.lock().unwrap() = Some(discord::login(&mods::server(), join, c, shell_open)));
                    self.login_job = Some((cancel, slot));
                    self.login_note = None;
                }
                if ui.checkbox(&mut self.join_guild, "Dem AUBLst-Discord beitreten").changed() {
                    write_setting(REG_DISCORD_JOIN, if self.join_guild { "1" } else { "0" });
                }
            });
            if let Some(note) = &self.login_note {
                ui.add(egui::Label::new(RichText::new(note).color(theme::WARN_TEXT)).wrap());
            }
        }
    }

    fn release_notes(&self, ui: &mut Ui) {
        let Some(channel) = self.selected_channel() else {
            ui.label(RichText::new("Keine Version gewählt.").color(theme::DIM));
            return;
        };
        egui::ScrollArea::vertical().id_salt("notes").auto_shrink([false, true]).show(ui, |ui| {
            for (n, release) in channel.history.iter().enumerate() {
                if n > 0 {
                    ui.add_space(6.0);
                    ui.separator();
                    ui.add_space(4.0);
                }
                ui.horizontal(|ui| {
                    let date = german_date(&release.published_at).map(|d| format!(", {d}"));
                    let head = format!("{}{}", release.version, date.unwrap_or_default());
                    ui.label(RichText::new(head).family(theme::semibold()).color(theme::STRONG));
                    if !release.from.is_empty() {
                        ui.label(RichText::new(&release.from).size(11.0).color(theme::DIM));
                    }
                    if self.release_is_new(release) {
                        ui.label(RichText::new("Neu").size(11.0).family(theme::bold()).color(theme::ACCENT));
                    }
                });
                if release.notes.trim().is_empty() {
                    ui.label(RichText::new("Keine Hinweise zu dieser Version.").color(theme::DIM));
                } else {
                    notes_view(ui, &release.notes);
                }
            }
        });
    }

    /// Submod and hub releases in one list, newest first.
    fn news(&self) -> Vec<News> {
        let submod = self.selected_channel().map(|c| c.history).unwrap_or_default();
        let mut list: Vec<News> = submod.into_iter().map(|r| (self.release_is_new(&r), r)).map(|(new, r)| ("Auenburg+", r, new)).collect();
        for r in self.hub_news.lock().unwrap().iter() {
            let newer = update::newer(&r.version, env!("CARGO_PKG_VERSION"));
            list.push(("Hub", r.clone(), newer));
        }
        // GitHub and the mod server both write ISO dates, so the text sorts by time.
        list.sort_by(|a, b| b.1.published_at.cmp(&a.1.published_at));
        list
    }

    fn news_page(&mut self, ui: &mut Ui, list_rect: egui::Rect, body_rect: egui::Rect) {
        let news = self.news();
        if let Some(first) = news.first().filter(|n| n.1.published_at > self.news_seen) {
            self.news_seen = first.1.published_at.clone();
            write_setting(REG_NEWS_SEEN, &self.news_seen);
        }
        let key = |n: &News| format!("{} {}", n.0, n.1.version);
        let pick = self.news_pick.clone().filter(|k| news.iter().any(|n| key(n) == *k));
        let pick = pick.or_else(|| news.first().map(key));
        ui.scope_builder(egui::UiBuilder::new().max_rect(list_rect), |ui| {
            card(ui, "Versionen", |ui| {
                if news.is_empty() {
                    ui.label(RichText::new("Noch nichts geladen.").color(theme::DIM));
                }
                egui::ScrollArea::vertical().id_salt("news_list").auto_shrink([false, true]).show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    for n in &news {
                        let on = pick.as_deref() == Some(key(n).as_str());
                        let (rect, item) = ui.allocate_exact_size(vec2(ui.available_width(), 40.0), egui::Sense::click());
                        let painter = ui.painter();
                        if on || item.hovered() {
                            painter.rect_filled(rect, 5, if on { theme::BUTTON } else { theme::BOX });
                        }
                        let left = rect.left_top() + vec2(10.0, 6.0);
                        let version = painter.text(left, egui::Align2::LEFT_TOP, &n.1.version, egui::FontId::new(13.0, theme::semibold()), theme::STRONG);
                        let tag_color = if n.0 == "Hub" { theme::LINK } else { theme::ACCENT };
                        let mut tag = painter.text(version.right_top() + vec2(7.0, 2.0), egui::Align2::LEFT_TOP, n.0, egui::FontId::proportional(10.5), tag_color);
                        if !n.1.from.is_empty() {
                            tag = painter.text(tag.right_top() + vec2(7.0, 0.0), egui::Align2::LEFT_TOP, &n.1.from, egui::FontId::proportional(10.5), theme::DIM);
                        }
                        if n.2 {
                            painter.text(tag.right_top() + vec2(7.0, 0.0), egui::Align2::LEFT_TOP, "Neu", egui::FontId::new(10.5, theme::bold()), theme::ACCENT);
                        }
                        let date = german_date(&n.1.published_at).unwrap_or_default();
                        painter.text(left + vec2(0.0, 18.0), egui::Align2::LEFT_TOP, date, egui::FontId::proportional(11.0), theme::DIM);
                        if item.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                            self.news_pick = Some(key(n));
                        }
                    }
                });
            });
        });
        let Some(open) = news.iter().find(|n| Some(key(n)) == pick) else { return };
        ui.scope_builder(egui::UiBuilder::new().max_rect(body_rect), |ui| {
            card(ui, &key(open), |ui| {
                egui::ScrollArea::vertical().id_salt("news_body").auto_shrink([false, true]).show(ui, |ui| {
                    if let Some(date) = german_date(&open.1.published_at) {
                        let from = Some(&open.1.from).filter(|f| !f.is_empty()).map(|f| format!(", aus {f}"));
                        ui.label(RichText::new(format!("Version {}, {date}{}", open.1.version, from.unwrap_or_default())).family(theme::semibold()).color(theme::STRONG));
                    }
                    if open.1.notes.trim().is_empty() {
                        ui.label(RichText::new("Keine Hinweise zu dieser Version.").color(theme::DIM));
                    } else {
                        notes_view(ui, &open.1.notes);
                    }
                });
            });
        });
    }

    fn submod_config(&mut self, ui: &mut Ui) {
        let Some(config) = &self.config else {
            ui.label(RichText::new("Noch keine Config gewählt.").color(theme::DIM));
            if ui.button("Im Reiter Spiel wählen").clicked() {
                self.tab = Tab::Game;
            }
            return;
        };
        let config_file = adapter::beside_exe(&self.config_path);
        let folder = self.config_mod().unwrap_or_default();
        egui::Grid::new("submod").num_columns(2).spacing(vec2(18.0, 8.0)).show(ui, |ui| {
            for (key, value) in [("Mod-Ordner", folder.clone()), ("Mod-ID", plain(&config.mod_id)), ("Config", config_file.display().to_string())] {
                ui.label(RichText::new(key).color(theme::DIM));
                ui.add(egui::Label::new(value).truncate());
                ui.end_row();
            }
        });
        let dir = Path::new(&self.game_dir).join("Mods").join(&folder);
        ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
            if ui.add_enabled(dir.is_dir(), egui::Button::new(with_icon(icon::FOLDER, "Mod-Ordner öffnen"))).clicked() {
                shell_open(&dir.display().to_string());
            }
        });
    }

    /// The mod folder the dispatch config belongs to, which is what the game has to run.
    fn config_mod(&self) -> Option<String> {
        let config = self.config.as_ref()?;
        Some(setup::mod_folder(&adapter::beside_exe(&self.config_path)).unwrap_or_else(|| plain(&config.mod_id)))
    }

    fn connection(&mut self, ui: &mut Ui) {
        let connected = self.session.is_some();
        ui.horizontal(|ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if connected {
                    let label = RichText::new(with_icon(icon::DISCONNECT, "Trennen")).size(15.0).color(theme::STRONG);
                    if ui.add(egui::Button::new(label).fill(theme::DANGER_FILL).min_size(BIG_BUTTON)).clicked() {
                        self.disconnect();
                    }
                } else {
                    let label = RichText::new(with_icon(icon::CONNECT, "Code anfordern")).size(15.0).color(theme::ON_PRIMARY);
                    let button = egui::Button::new(label).fill(theme::PRIMARY).min_size(BIG_BUTTON);
                    let hover = "Für einen Code braucht es Spielordner und Config.";
                    if ui.add_enabled(self.ready(), button).on_disabled_hover_text(hover).clicked() {
                        // the .cfg may have changed since the hub started; poll_wrong_mod skips this to keep its server
                        self.reload_config();
                        self.request_token(None);
                    }
                }
                ui.add_enabled(
                    !connected,
                    egui::TextEdit::singleline(&mut self.pin)
                        .hint_text(
                            RichText::new(if connected { "Keine PIN" } else { "PIN (optional)" }).size(17.0).color(theme::HINT),
                        )
                        .font(egui::FontId::proportional(17.0))
                        .char_limit(10)
                        .margin(Margin::symmetric(10, 9))
                        .desired_width(f32::INFINITY),
                );
            });
        });

        // AUBLst's four characters get a box each, like a PIN field. Older servers may hand
        // out longer codes, those stay one grouped line.
        let code = match &self.session {
            // AUBLst lowercases every code it reads, so capitals are safe there and can't
            // be misread; other servers may compare as is.
            Some(s) if !matches!(s.api, Api::Legacy(_)) => self.token.to_uppercase(),
            _ => self.token.clone(),
        };
        if !connected || code.chars().count() <= 8 {
            ui.horizontal(|ui| {
                if connected {
                    code_boxes(ui, code.chars(), true);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let token = self.token.clone();
                        self.copy_button(ui, "code", icon::COPY.into(), icon::CHECK.into(), token, true);
                    });
                } else {
                    code_boxes(ui, "····".chars(), false);
                    ui.add_space(4.0);
                    ui.label(RichText::new("Noch kein Code").size(15.0).color(theme::HINT));
                }
            });
        } else {
            egui::Frame::new()
                .fill(theme::FIELD)
                .stroke(Stroke::new(1.0, theme::BORDER))
                .corner_radius(4)
                .inner_margin(Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.set_min_height(28.0);
                        ui.label(RichText::new(grouped(&code)).monospace().size(19.0).color(theme::GOOD));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let token = self.token.clone();
                            self.copy_button(ui, "code", icon::COPY.into(), icon::CHECK.into(), token, true);
                        });
                    });
                });
        }

        // The hub can't see which mod the game runs; a config of the other mod shows its vehicles.
        if let Some(folder) = self.config_mod() {
            ui.label(RichText::new(format!("Config für {folder}")).color(theme::DIM)).on_hover_text(format!(
                "Die Leitstelle zeigt die Fahrzeuge von {folder}. Im Spiel muss derselbe Mod laufen. Die Config wählst du im Reiter Spiel."
            ));
        }

        if let Some(url) = self.dispatch_url().filter(|_| connected) {
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.button(with_icon(icon::OPEN, "Öffnen")).clicked()
                        && !shell_open(&url)
                    {
                        self.fail("Browser öffnen fehlgeschlagen".into());
                    }
                    let (label, done) = (with_icon(icon::LINK, "Link kopieren"), with_icon(icon::CHECK, "Kopiert"));
                    self.copy_button(ui, "link", label, done, url.clone(), true);
                    ui.add(egui::Label::new(RichText::new(&url).color(theme::LINK)).truncate()).on_hover_text(&url);
                });
            });
        }
    }

    /// A folder or config box: name large, full path below. Yellow while nothing is
    /// chosen, red when the choice is unusable.
    fn pick_box(ui: &mut Ui, title: &str, icons: (&str, &str), path: &str, state: &Pick, enabled: bool) -> bool {
        let name = Path::new(path).file_name().map_or_else(|| path.to_string(), |n| n.to_string_lossy().into_owned());
        let (accent, fill, big, small) = match state {
            Pick::Ok => (theme::DIM, theme::BOX, (name, theme::STRONG), Some((path.to_string(), theme::DIM))),
            Pick::Missing => (theme::WARN, theme::WARN_BG, (format!("{title} nicht gewählt"), theme::WARN), None),
            Pick::Broken(e) => (theme::BAD, theme::BAD_BG, (name, theme::STRONG), Some((e.clone(), theme::BAD))),
        };
        let stroke = if matches!(state, Pick::Ok) { theme::BORDER } else { accent };
        let mut clicked = false;
        egui::Frame::new()
            .fill(fill)
            .stroke(Stroke::new(1.0, stroke))
            .corner_radius(4)
            .inner_margin(Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(icons.0).size(20.0).color(accent));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let mut button = egui::Button::new(with_icon(icons.1, "Wählen"));
                        if !matches!(state, Pick::Ok) {
                            button = button.fill(theme::WARN_FILL);
                        }
                        clicked = ui.add_enabled(enabled, button).on_disabled_hover_text("Erst trennen").clicked();
                        ui.with_layout(Layout::top_down(Align::Min), |ui| {
                            ui.spacing_mut().item_spacing.y = 1.0;
                            ui.add(egui::Label::new(RichText::new(big.0).size(14.5).color(big.1)).truncate())
                                .on_hover_text(path);
                            if let Some((text, color)) = small {
                                ui.add(egui::Label::new(RichText::new(text).size(11.5).color(color)).truncate());
                            }
                        });
                    });
                });
            });
        clicked
    }

    fn paths(&mut self, ui: &mut Ui) {
        let connected = self.session.is_some();
        let folder = (icon::FOLDER, icon::FOLDER);
        if Self::pick_box(ui, "Spielordner", folder, &self.game_dir, &self.game_dir_state, !connected)
            && let Some(dir) = rfd::FileDialog::new().set_directory(&self.game_dir).pick_folder()
        {
            self.game_dir = dir.display().to_string();
            write_setting(REG_GAME_DIR, &self.game_dir);
            self.check_game_dir();
        }
        let shown = adapter::beside_exe(&self.config_path).display().to_string();
        // The configs live in the mod folders, so without one yet the game folder is the better start.
        let start = match Path::new(&shown).parent() {
            Some(dir) if !self.config_path.is_empty() => dir.to_path_buf(),
            _ => PathBuf::from(&self.game_dir),
        };
        if Self::pick_box(ui, "Config", (icon::FILE, icon::FILE), &shown, &self.config_state, !connected)
            && let Some(file) = rfd::FileDialog::new().add_filter("Config", &["cfg"]).set_directory(start).pick_file()
        {
            self.config_path = file.display().to_string();
            write_setting(REG_CONFIG, &self.config_path);
            self.reload_config();
        }
        let note = if connected {
            "Zum Ändern erst trennen."
        } else if !self.ready() {
            "Für einen Code braucht es Spielordner und Config."
        } else {
            return;
        };
        ui.label(RichText::new(note).color(theme::DIM));
    }

    fn status(&mut self, ui: &mut Ui, rows: &[StatusRow; 4]) {
        // The most pressing problem in a few words, then every row.
        let worst = rows.iter().find(|r| r.0 == theme::BAD).or_else(|| rows.iter().find(|r| r.0 != theme::GOOD));
        let (color, summary) = match worst {
            _ if self.session.is_none() => (theme::OFF, "Nicht verbunden"),
            Some(&(color, _, _, short)) => (if color == theme::BAD { theme::BAD } else { theme::WARN }, short),
            None => (theme::GOOD, "Alles läuft"),
        };
        ui.horizontal(|ui| {
            dot(ui, color);
            ui.add(egui::Label::new(RichText::new(summary).size(14.5).color(theme::STRONG)).truncate().selectable(false));
        });
        // Fixed columns: a frame only knows its width after drawing, so a wrapping row can't break before it.
        for pair in rows.chunks(2) {
            ui.columns(2, |cols| {
                for (ui, (color, key, value, _)) in cols.iter_mut().zip(pair) {
                    egui::Frame::new()
                        .fill(theme::FIELD)
                        .stroke(Stroke::new(1.0, theme::BORDER))
                        .corner_radius(12)
                        .inner_margin(Margin::symmetric(9, 3))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                dot(ui, *color);
                                ui.label(RichText::new(*key).color(theme::DIM));
                                ui.add(egui::Label::new(value).truncate()).on_hover_text(value);
                            });
                        });
                }
            });
        }
    }

    fn log(&mut self, ui: &mut Ui) {
        let style = |level: Level| match level {
            Level::Info => (icon::INFO, theme::TEXT),
            Level::Good => (icon::GOOD, theme::GOOD),
            Level::Warn => (icon::WARN, theme::WARN),
            Level::Bad => (icon::BAD, theme::BAD),
        };
        // (shown, colour, copied)
        let lines: Vec<(String, Color32, String)> = {
            let sh = self.shared.lock().unwrap();
            let entry = |e: &adapter::Entry| {
                let (icon, color) = style(e.level);
                (format!("{}  {icon}  {}", e.time, e.text), color, format!("{} {}", e.time, e.text))
            };
            if self.show_game_log {
                sh.game_log.iter().map(|l| (l.clone(), theme::DIM, l.clone())).collect()
            } else {
                sh.log.iter().map(entry).collect()
            }
        };
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.show_game_log, false, "Adapter");
            ui.selectable_value(&mut self.show_game_log, true, "Spiel-Log");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let all = lines.iter().map(|(_, _, plain)| plain.as_str()).collect::<Vec<_>>().join("\r\n");
                let (label, done) = (with_icon(icon::COPY, "Kopieren"), with_icon(icon::CHECK, "Kopiert"));
                self.copy_button(ui, "log", label, done, all, !lines.is_empty());
                ui.checkbox(&mut self.follow_log, "Mitscrollen");
            });
        });
        let row_height = ui.text_style_height(&egui::TextStyle::Monospace) + 3.0;
        egui::Frame::new()
            .fill(theme::FIELD)
            .stroke(Stroke::new(1.0, theme::BORDER))
            .corner_radius(4)
            .inner_margin(Margin::same(8))
            .show(ui, |ui| {
                if lines.is_empty() {
                    ui.centered_and_justified(|ui| ui.label(RichText::new("Noch keine Einträge").color(theme::HINT)));
                    return;
                }
                egui::ScrollArea::both()
                    .auto_shrink(false)
                    .stick_to_bottom(self.follow_log)
                    .show_rows(ui, row_height, lines.len(), |ui, range| {
                        ui.spacing_mut().item_spacing.y = 3.0;
                        for (text, color, _) in &lines[range] {
                            ui.add(egui::Label::new(RichText::new(text).monospace().color(*color)).extend());
                        }
                    });
            });
    }
}

/// The submod's picture behind every tab, filling the panel like a launcher's: cut rather
/// than stretched, the bottom kept (bridge and tram), shaded so the panels stay readable
/// and faded out into the bottom bar.
fn backdrop(ui: &Ui, bg: &egui::TextureHandle) {
    let rect = ui.max_rect();
    let (picture, window) = (bg.aspect_ratio(), rect.aspect_ratio());
    let uv = if window > picture {
        egui::Rect::from_x_y_ranges(0.0..=1.0, 1.0 - picture / window..=1.0)
    } else {
        let visible = window / picture;
        egui::Rect::from_x_y_ranges((1.0 - visible) / 2.0..=(1.0 + visible) / 2.0, 0.0..=1.0)
    };
    let painter = ui.painter();
    painter.image(bg.id(), rect, uv, Color32::WHITE);
    // (height share, shade) from top to bottom; the last stop is the bottom bar's colour.
    let stops = [(0.0, theme::BG.gamma_multiply(0.8)), (0.55, theme::BG.gamma_multiply(0.35)), (1.0, theme::CHROME)];
    let mut shade = egui::Mesh::default();
    for (share, color) in stops {
        let y = rect.top() + rect.height() * share;
        shade.colored_vertex(egui::pos2(rect.left(), y), color);
        shade.colored_vertex(egui::pos2(rect.right(), y), color);
    }
    for band in 0..stops.len() as u32 - 1 {
        let i = band * 2;
        shade.add_triangle(i, i + 1, i + 3);
        shade.add_triangle(i, i + 3, i + 2);
    }
    painter.add(shade);
}

/// "2026-12-04T10:00:00Z" as "04.12.2026".
fn german_date(iso: &str) -> Option<String> {
    let p: Vec<&str> = iso.get(..10)?.split('-').collect();
    (p.len() == 3).then(|| format!("{}.{}.{}", p[2], p[1], p[0]))
}

/// Left and right column of `rect` with a gap between, `share` of the width on the left.
fn columns(rect: egui::Rect, share: f32) -> (egui::Rect, egui::Rect) {
    const GAP: f32 = 14.0;
    let split = rect.left() + (rect.width() - GAP) * share;
    (rect.with_max_x(split), rect.with_min_x(split + GAP))
}

/// A see-through panel over the picture, with a small heading.
fn card(ui: &mut Ui, title: &str, add: impl FnOnce(&mut Ui)) {
    egui::Frame::new()
        .fill(theme::GLASS)
        .stroke(Stroke::new(1.0, theme::GLASS_EDGE))
        .corner_radius(6)
        .inner_margin(Margin::same(14))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 9.0;
            ui.label(RichText::new(title.to_uppercase()).size(11.0).family(theme::semibold()).color(theme::DIM));
            add(ui);
        });
}

/// Release notes with their sections and points, see notes.rs.
fn notes_view(ui: &mut Ui, text: &str) {
    let size = egui::TextStyle::Body.resolve(ui.style()).size;
    let rich = |line: &str| {
        let mut job = egui::text::LayoutJob::default();
        for (part, bold) in notes::spans(line) {
            let (family, color) = if bold { (theme::semibold(), theme::STRONG) } else { (egui::FontFamily::Proportional, theme::TEXT) };
            job.append(part, 0.0, egui::TextFormat { font_id: egui::FontId::new(size, family), color, ..Default::default() });
        }
        egui::Label::new(job).wrap()
    };
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = 4.0;
        for (n, block) in notes::parse(text).into_iter().enumerate() {
            match block {
                notes::Block::Heading(title) => {
                    if n > 0 {
                        ui.add_space(6.0);
                    }
                    ui.label(RichText::new(title).family(theme::semibold()).color(theme::STRONG));
                }
                notes::Block::Point(line) => {
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        ui.label(RichText::new("•").color(theme::ACCENT));
                        ui.vertical(|ui| ui.add(rich(&line)));
                    });
                }
                notes::Block::Text(line) => {
                    ui.add(rich(&line));
                }
            }
        }
    });
}

/// One box per character. `filled` paints them in the connected green.
fn code_boxes(ui: &mut Ui, chars: impl Iterator<Item = char>, filled: bool) {
    let (fill, stroke, text, size) = if filled {
        (theme::GOOD.gamma_multiply(0.07), theme::GOOD.gamma_multiply(0.55), theme::GOOD, 28.0)
    } else {
        (theme::FIELD, theme::BORDER, theme::HINT, 18.0)
    };
    for c in chars {
        let (rect, _) = ui.allocate_exact_size(vec2(48.0, 56.0), egui::Sense::hover());
        let painter = ui.painter();
        painter.rect(rect, 6, fill, Stroke::new(1.0, stroke), egui::StrokeKind::Inside);
        painter.text(rect.center(), egui::Align2::CENTER_CENTER, c, egui::FontId::monospace(size), text);
    }
}

fn dot(ui: &mut Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(vec2(8.0, 8.0), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), 4.0, color);
}

/// Lists every common size, plus the screen's own and whatever the config holds now.
fn resolution_combo(ui: &mut Ui, s: &mut Settings) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};
    // SAFETY: no arguments to get wrong, returns 0 on failure.
    let screen = unsafe { (GetSystemMetrics(SM_CXSCREEN) as u32, GetSystemMetrics(SM_CYSCREEN) as u32) };
    let mut sizes = vec![(1280, 720), (1366, 768), (1600, 900), (1920, 1080), (2560, 1440), (3840, 2160)];
    for size in [screen, (s.xres, s.yres)] {
        if size.0 > 0 && !sizes.contains(&size) {
            sizes.push(size);
        }
    }
    sizes.sort();
    egui::ComboBox::from_id_salt("resolution").width(200.0).selected_text(format!("{} × {}", s.xres, s.yres)).show_ui(ui, |ui| {
        for (w, h) in sizes {
            let label = if (w, h) == screen { format!("{w} × {h}  (Bildschirm)") } else { format!("{w} × {h}") };
            if ui.selectable_label((s.xres, s.yres) == (w, h), label).clicked() {
                (s.xres, s.yres) = (w, h);
            }
        }
    });
}

/// Without a title bar from Windows the edges don't resize on their own.
fn resize_edges(ctx: &egui::Context) {
    use egui::{CursorIcon as C, ResizeDirection as R};
    const EDGE: f32 = 5.0;
    let Some(pos) = ctx.pointer_hover_pos() else { return };
    let rect = ctx.content_rect();
    let (w, e) = (pos.x < rect.left() + EDGE, pos.x > rect.right() - EDGE);
    let (n, s) = (pos.y < rect.top() + EDGE, pos.y > rect.bottom() - EDGE);
    let (dir, cursor) = match (n, s, w, e) {
        (true, _, true, _) => (R::NorthWest, C::ResizeNorthWest),
        (true, _, _, true) => (R::NorthEast, C::ResizeNorthEast),
        (_, true, true, _) => (R::SouthWest, C::ResizeSouthWest),
        (_, true, _, true) => (R::SouthEast, C::ResizeSouthEast),
        (true, ..) => (R::North, C::ResizeNorth),
        (_, true, ..) => (R::South, C::ResizeSouth),
        (.., true, _) => (R::West, C::ResizeWest),
        (.., true) => (R::East, C::ResizeEast),
        _ => return,
    };
    ctx.set_cursor_icon(cursor);
    if ctx.input(|i| i.pointer.primary_pressed()) {
        ctx.send_viewport_cmd(egui::ViewportCommand::BeginResize(dir));
    }
}

/// Opens a URL in the browser or a folder in Explorer. explorer.exe itself drops URLs
/// with a query string and opens Documents instead.
fn shell_open(url: &str) -> bool {
    use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};
    let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let (verb, file) = (wide("open"), wide(url));
    // SAFETY: both strings are NUL-terminated and outlive the call.
    let result = unsafe {
        ShellExecuteW(std::ptr::null_mut(), verb.as_ptr(), file.as_ptr(), std::ptr::null(), std::ptr::null(), SW_SHOWNORMAL)
    };
    result as usize > 32
}

impl eframe::App for AdapterApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        // Worker threads only update shared state; repaint now and then to show it.
        ui.ctx().request_repaint_after(Duration::from_secs(1));
        if self.game_checked.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
            let was_running = self.game_running;
            self.game_running = adapter::game_running();
            self.game_checked = Some(Instant::now());
            if was_running && !self.game_running {
                self.load_game();
                self.keep_crash_log();
            }
            // Catches the installer run while the hub is open.
            if self.gui.is_some_and(|g| g != setup::Gui::Installed) {
                self.gui = Some(setup::gui_state(Path::new(&self.game_dir)));
            }
        }
        if self.checked.0.elapsed() >= RECHECK {
            self.check_updates();
        }
        self.apply_update(false);
        self.poll_submod();
        self.poll_wrong_mod();
        let rows = self.status_rows();
        ui.spacing_mut().item_spacing = vec2(8.0, 10.0);
        ui.spacing_mut().button_padding = vec2(10.0, 5.0);
        let bar = |m: Margin| egui::Frame::new().fill(theme::CHROME).inner_margin(m);
        egui::Panel::left("rail")
            .frame(bar(Margin::ZERO))
            .exact_size(72.0)
            .resizable(false)
            .show_separator_line(false)
            .show(ui, |ui| self.rail(ui));
        egui::Panel::top("title")
            .frame(bar(Margin { left: 18, right: 6, top: 0, bottom: 0 }))
            .exact_size(48.0)
            .show_separator_line(false)
            .show(ui, |ui| self.header(ui, &rows));
        // No line above the bottom bar: the picture fades into it.
        egui::Panel::bottom("bar")
            .frame(bar(Margin::symmetric(14, 10)))
            .show_separator_line(false)
            .show(ui, |ui| self.bottom_bar(ui));
        egui::CentralPanel::default().frame(egui::Frame::new().fill(theme::BG)).show(ui, |ui| {
            if let Some(bg) = &self.background {
                backdrop(ui, bg);
            }
            let page = ui.max_rect().shrink(18.0);
            let share = match self.tab {
                Tab::Game => 0.5,
                Tab::News => 230.0 / page.width(),
                _ => 0.46,
            };
            let (left, right) = columns(page, share);
            let in_rect = |rect| egui::UiBuilder::new().max_rect(rect);
            match self.tab {
                Tab::Dispatch => {
                    ui.scope_builder(in_rect(left), |ui| {
                        card(ui, "Verbindung", |ui| {
                            self.setup_hint(ui);
                            self.connection(ui);
                        });
                        card(ui, "Status", |ui| self.status(ui, &rows));
                    });
                    ui.scope_builder(in_rect(right), |ui| card(ui, "Log", |ui| self.log(ui)));
                }
                Tab::Submod => {
                    ui.scope_builder(in_rect(left), |ui| {
                        egui::ScrollArea::vertical().id_salt("submod_left").show(ui, |ui| {
                            card(ui, "Submod", |ui| self.mod_server(ui));
                            card(ui, "Leitstellen-Config", |ui| self.submod_config(ui));
                        });
                    });
                    ui.scope_builder(in_rect(right), |ui| card(ui, "Versionshinweise", |ui| self.release_notes(ui)));
                }
                Tab::Game => {
                    ui.scope_builder(in_rect(left), |ui| {
                        egui::ScrollArea::vertical().id_salt("game_left").show(ui, |ui| {
                            card(ui, "Ordner und Config", |ui| self.paths(ui));
                            card(ui, "Speicher-Patch und GUI", |ui| self.game_checks(ui));
                            card(ui, "Logs und Absturz", |ui| self.logs(ui));
                        });
                    });
                    ui.scope_builder(in_rect(right), |ui| {
                        egui::ScrollArea::vertical().id_salt("game_right").show(ui, |ui| {
                            card(ui, "Grafik und Ton (em4.cfg)", |ui| self.game_settings(ui));
                        });
                    });
                }
                Tab::News => self.news_page(ui, left, right),
            }
        });
        let ctx = ui.ctx().clone();
        resize_edges(&ctx);
        // Windows draws no frame around an undecorated window.
        ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::unique("frame"))).rect_stroke(
            ctx.content_rect(),
            0,
            Stroke::new(1.0, theme::BORDER),
            egui::StrokeKind::Inside,
        );
    }
}

impl Drop for AdapterApp {
    fn drop(&mut self) {
        if let Some(s) = &self.session {
            s.stop.store(true, Ordering::Relaxed);
            // Leaves the file ending in the "+" marker so the game doesn't wait on a half batch.
            let _ = s.write_sync(&[], false);
        }
    }
}

fn main() -> eframe::Result {
    if update::take_new_name() {
        return Ok(());
    }
    if std::env::args().any(|a| a == "--publish") {
        return publish::run();
    }
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("Auenburg+ Hub")
        .with_decorations(false)
        // 960 for the pages plus the rail.
        .with_inner_size([1032.0, 600.0])
        .with_min_inner_size([820.0, 520.0]);
    if let Ok(icon) = eframe::icon_data::from_png_bytes(LOGO) {
        viewport = viewport.with_icon(icon);
    }
    let options = eframe::NativeOptions { viewport, ..Default::default() };
    eframe::run_native(
        "AUBLst Adapter",
        options,
        Box::new(|cc| {
            cc.egui_ctx.set_theme(egui::Theme::Dark);
            cc.egui_ctx.set_visuals_of(egui::Theme::Dark, theme::visuals());
            cc.egui_ctx.set_fonts(theme::fonts());
            Ok(Box::new(AdapterApp::new(&cc.egui_ctx)))
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aubmp_keeps_its_own_config_and_sync_file_beside_the_submod() {
        let game = std::env::temp_dir().join(format!("aublst-both-mods-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&game);
        let mods = game.join("Mods");
        let put = |folder: &str, id: &str| {
            let file = mods.join(folder).join(r"4_LST\AUBMP.cfg");
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            let config = format!(r#"{{"server_path":"https://x/api.php","mod_id":"{id}","sync_path":"mods/{id}/LST.sync"}}"#);
            std::fs::write(&file, config).unwrap();
            file
        };
        let (aubmp, submod, wip) = (put("AUBMP", "AUBMP"), put("AUBPlus", "AUBPlus"), put("AUBPlus WIP", "AUBPlus"));
        let other = put("Other", "Other");

        assert_eq!(emlst_config(&submod, &mods), Some(aubmp.clone()));
        assert_eq!(emlst_config(&wip, &mods), Some(aubmp.clone()));
        assert_eq!(emlst_config(&aubmp, &mods), None);
        assert_eq!(emlst_config(&other, &mods), None, "the player's own choice");

        let sync = |id: &str| game.join(format!("mods/{id}/LST.sync"));
        let mut others = other_syncs(&game, &game.join(r"Mods\aubplus\LST.sync"));
        others.sort();
        assert_eq!(others, [sync("AUBMP"), sync("Other")]);
        std::fs::remove_dir_all(&game).unwrap();
    }
}
