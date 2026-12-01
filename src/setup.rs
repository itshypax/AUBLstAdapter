//! Finds game folder and config on its own, so a new player only presses "Code anfordern".

use std::fs;
use std::path::{Path, PathBuf};

use winreg::RegKey;
use winreg::enums::HKEY_CURRENT_USER;

const INSTALL_DIRS: [&str; 4] = [
    r"C:\Program Files\sixteentons entertainment\Emergency4",
    r"C:\Program Files (x86)\sixteentons entertainment\Emergency4",
    r"C:\Program Files\sixteen tons entertainment\Emergency 4 Deluxe",
    r"C:\Program Files (x86)\sixteen tons entertainment\Emergency 4 Deluxe",
];

/// The Deluxe edition ships its exe as Em4Deluxe.exe and won't start under another name.
pub const GAME_EXES: [&str; 2] = ["Em4.exe", "Em4Deluxe.exe"];

pub fn game_exe(dir: &Path) -> Option<PathBuf> {
    GAME_EXES.iter().map(|name| dir.join(name)).find(|exe| exe.is_file())
}

/// What the exe's PE header says about the 4 GB patch.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct ExeInfo {
    /// LARGE_ADDRESS_AWARE: the 32-bit game may use 4 GB instead of 2.
    pub large_address: bool,
    /// Steam's DRM wrapper (a `.bind` section); patched exes come without it.
    pub steam_drm: bool,
}

pub fn exe_info(exe: &Path) -> Option<ExeInfo> {
    use std::io::Read;
    let mut head = Vec::new();
    fs::File::open(exe).ok()?.take(4096).read_to_end(&mut head).ok()?;
    pe_info(&head)
}

fn pe_info(b: &[u8]) -> Option<ExeInfo> {
    let u16_at = |at: usize| Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?) as usize);
    let pe = u16_at(0x3C)? | u16_at(0x3E)? << 16;
    if b.get(pe..pe + 4)? != b"PE\0\0" {
        return None;
    }
    let (sections, optional) = (u16_at(pe + 6)?, u16_at(pe + 20)?);
    let table = pe + 24 + optional;
    let steam_drm = (0..sections).any(|i| b.get(table + i * 40..table + i * 40 + 8) == Some(b".bind\0\0\0"));
    Some(ExeInfo { large_address: u16_at(pe + 22)? & 0x20 != 0, steam_drm })
}

pub fn is_game_dir(dir: &Path) -> bool {
    game_exe(dir).is_some()
}

/// The interface files AUBMP's `2_GUI\gui_installer_11.exe` writes into `Data`, with the hashes of
/// its copies. `gui_deinstaller.exe` puts the game's own back.
/// shortcut: pinned to installer 11, a new AUBMP GUI needs its hashes here.
const GUI_FILES: [(&str, &str); 5] = [
    (r"UI\Game\BaseWindow\basewindow.xml", "b1397a89475e623a582580f48bcf693a22b00ae67077f08df8bb16c213cdb4a0"),
    (r"UI\Game\InfoBar\infobar.xml", "a04c012dfaea6c4a056caf9f46a71f666a08bc89a0280f96fed9a8bca4106b51"),
    (r"UI\Game\Navigator\navigator.xml", "b704ff8cdea3c8300021b6d04c7ca955b4980ae12a1858af8e33e259e622e6b8"),
    (r"UI\Game\Radar\radar.xml", "642ba5fad4a8f4f7ba24591f55c5ec36ff79449559364d8c25bc98c0f434c38c"),
    (r"UI\Game\Supervisor\supervisor.xml", "4ee7b3d1cdc4d707b153db1550349b64c67987a96f6d005af61a97c430fff0aa"),
];

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Gui {
    Installed,
    Missing,
    /// Some files are the installer's, others not: an install that broke off or got overwritten.
    Partial,
}

pub fn gui_state(game_dir: &Path) -> Gui {
    gui_in(&game_dir.join("Data"), &GUI_FILES)
}

fn gui_in(data: &Path, files: &[(&str, &str)]) -> Gui {
    let hash = |rel: &str| fs::File::open(data.join(rel)).and_then(crate::mods::sha256_reader).ok();
    match files.iter().filter(|(rel, sha)| hash(rel).as_deref() == Some(sha)).count() {
        0 => Gui::Missing,
        n if n == files.len() => Gui::Installed,
        _ => Gui::Partial,
    }
}

/// A mod ships the adapter inside the game folder, so the exe's own parents come first,
/// then every Steam library, then the retail install.
pub fn find_game_dir(exe: &Path) -> Option<PathBuf> {
    let parents = exe.ancestors().skip(1).map(Path::to_path_buf);
    let steam = steam_libraries().into_iter().flat_map(|lib| subdirs(&lib.join(r"steamapps\common")));
    parents.chain(steam).chain(INSTALL_DIRS.map(PathBuf::from)).find(|dir| is_game_dir(dir))
}

/// A config beside the exe wins, as a mod ships it. Otherwise one in the mod folders:
/// the game starts a mod by its folder name, so only a config whose mod id names its
/// own mod folder fits. Of those the highest; two at the same height are a guess, so
/// the player picks. `mod_id` reads a config, None when it isn't one.
pub fn find_config(exe: &Path, game_dir: Option<&Path>, mod_id: impl Fn(&Path) -> Option<String>) -> Option<PathBuf> {
    let mut found = Vec::new();
    if let Some(dir) = exe.parent() {
        cfg_files(dir, 0, 0, &mut found);
    }
    found.retain(|(_, p)| mod_id(p).is_some());
    if found.is_empty()
        && let Some(game) = game_dir
    {
        found = mod_configs(&game.join("Mods"), |_| true, &mod_id);
    }
    highest(found)
}

/// The config of the mod the game runs, named by its folder or its mod id.
pub fn config_of_mod(mods: &Path, running: &str, mod_id: impl Fn(&Path) -> Option<String>) -> Option<PathBuf> {
    highest(mod_configs(mods, |folder| names_folder(running, folder), &mod_id))
}

/// Configs in `Mods\<mod>\<folder>` whose mod id names their own mod folder.
pub fn mod_configs(mods: &Path, folder_fits: impl Fn(&str) -> bool, mod_id: &impl Fn(&Path) -> Option<String>) -> Vec<(usize, PathBuf)> {
    let mut found = Vec::new();
    // Mods\<mod>\<folder>\<config> at most: one level deeper means thousands of
    // model and texture folders, and a window that takes seconds to open.
    cfg_files(mods, 0, 2, &mut found);
    found.retain(|(_, p)| {
        let folder = p.strip_prefix(mods).ok().and_then(|rel| rel.components().next());
        let folder = folder.map(|c| c.as_os_str().to_string_lossy().into_owned());
        folder.as_deref().is_some_and(&folder_fits) && mod_id(p).zip(folder).is_some_and(|(id, folder)| names_folder(&id, &folder))
    });
    found
}

/// The highest config; two at the same height are a guess, so none.
fn highest(mut found: Vec<(usize, PathBuf)>) -> Option<PathBuf> {
    found.sort();
    match found.as_slice() {
        [(depth, path), rest @ ..] if rest.first().is_none_or(|(d, _)| d > depth) => Some(path.clone()),
        _ => None,
    }
}

/// Mod ids can't hold spaces (the server takes `[A-Za-z0-9_.-]`), so `AUBMP_Hypax_Submod`
/// names the folder `AUBMP Hypax Submod`.
fn names_folder(id: &str, folder: &str) -> bool {
    id.replace('_', " ").eq_ignore_ascii_case(&folder.replace('_', " "))
}

/// The mod folder a config sits in (`...\Mods\<folder>\...`): what `-mod` has to start,
/// which for a submod isn't its mod id.
pub fn mod_folder(config: &Path) -> Option<String> {
    let parts: Vec<String> = config.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
    let at = parts.iter().rposition(|p| p.eq_ignore_ascii_case("Mods"))?;
    parts.get(at + 1).filter(|_| at + 2 < parts.len()).cloned()
}

fn cfg_files(dir: &Path, depth: usize, max_depth: usize, out: &mut Vec<(usize, PathBuf)>) {
    for path in subdirs_and_files(dir) {
        if path.is_dir() {
            if depth < max_depth {
                cfg_files(&path, depth + 1, max_depth, out);
            }
        } else if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("cfg")) {
            out.push((depth, path));
        }
    }
}

fn subdirs_and_files(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir).map(|entries| entries.flatten().map(|e| e.path()).collect()).unwrap_or_default()
}

fn subdirs(dir: &Path) -> Vec<PathBuf> {
    subdirs_and_files(dir).into_iter().filter(|p| p.is_dir()).collect()
}

fn steam_libraries() -> Vec<PathBuf> {
    let steam = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(r"Software\Valve\Steam")
        .and_then(|k| k.get_value::<String, _>("SteamPath"));
    let Ok(steam) = steam else { return Vec::new() };
    fs::read_to_string(Path::new(&steam).join(r"steamapps\libraryfolders.vdf"))
        .map(|text| library_paths(&text))
        .unwrap_or_default()
}

/// The `"path"` lines of Steam's libraryfolders.vdf, backslashes unescaped.
fn library_paths(vdf: &str) -> Vec<PathBuf> {
    vdf.lines()
        .filter_map(|line| line.trim().strip_prefix("\"path\""))
        .map(|value| PathBuf::from(value.trim().trim_matches('"').replace(r"\\", r"\")))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_4gb_flag_and_steam_wrapper_come_from_the_pe_header() {
        let mut b = vec![0u8; 0x200];
        b[0x3C] = 0x80;
        b[0x80..0x84].copy_from_slice(b"PE\0\0");
        b[0x86] = 2; // sections
        b[0x94] = 0xE0; // optional header size
        let table = 0x80 + 24 + 0xE0;
        b[table..table + 5].copy_from_slice(b".text");
        b[table + 40..table + 45].copy_from_slice(b".bind");
        assert_eq!(pe_info(&b), Some(ExeInfo { large_address: false, steam_drm: true }));
        b[0x96] = 0x22;
        b[table + 40..table + 45].copy_from_slice(b".data");
        assert_eq!(pe_info(&b), Some(ExeInfo { large_address: true, steam_drm: false }));
        assert_eq!(pe_info(b"MZ"), None);
    }

    #[test]
    fn the_gui_counts_only_when_every_file_is_the_installers() {
        let data = std::env::temp_dir().join("aublst-adapter-gui-test");
        let _ = fs::remove_dir_all(&data);
        fs::create_dir_all(&data).unwrap();
        let sha = |text: &str| crate::mods::sha256_reader(text.as_bytes()).unwrap();
        let (a, b) = (sha("gui a"), sha("gui b"));
        let files = [("a.xml", a.as_str()), ("b.xml", b.as_str())];
        assert_eq!(gui_in(&data, &files), Gui::Missing);
        fs::write(data.join("a.xml"), "gui a").unwrap();
        fs::write(data.join("b.xml"), "original b").unwrap();
        assert_eq!(gui_in(&data, &files), Gui::Partial);
        fs::write(data.join("b.xml"), "gui b").unwrap();
        assert_eq!(gui_in(&data, &files), Gui::Installed);
        fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn steam_libraries_come_from_the_path_lines() {
        let vdf = "\"libraryfolders\"\n{\n\t\"0\"\n\t{\n\t\t\"path\"\t\t\"C:\\\\Program Files (x86)\\\\Steam\"\n\t\t\"label\"\t\t\"\"\n\t}\n\t\"1\"\n\t{\n\t\t\"path\"\t\t\"G:\\\\SteamLibrary\"\n\t}\n}\n";
        assert_eq!(library_paths(vdf), [PathBuf::from(r"C:\Program Files (x86)\Steam"), PathBuf::from(r"G:\SteamLibrary")]);
    }

    #[test]
    fn the_game_and_its_config_are_found_from_the_mod_folder() {
        let root = std::env::temp_dir().join("aublst-adapter-setup-test");
        let _ = fs::remove_dir_all(&root);
        let lst = root.join(r"Game\Mods\AUBMP\4_LST");
        fs::create_dir_all(lst.join("DE")).unwrap();
        fs::write(root.join(r"Game\Em4.exe"), "").unwrap();
        fs::write(lst.join("AUBMP.cfg"), "AUBMP").unwrap();
        fs::write(lst.join(r"DE\AUBMP.cfg"), "AUBMP").unwrap();
        let mod_id = |p: &Path| fs::read_to_string(p).ok().filter(|t| !t.is_empty());

        let exe = lst.join("AUBLstAdapter.exe");
        assert_eq!(find_game_dir(&exe), Some(root.join("Game")));
        fs::create_dir_all(root.join("Deluxe")).unwrap();
        fs::write(root.join(r"Deluxe\Em4Deluxe.exe"), "").unwrap();
        assert_eq!(game_exe(&root.join("Deluxe")), Some(root.join(r"Deluxe\Em4Deluxe.exe")));
        assert_eq!(find_config(&exe, None, mod_id), Some(lst.join("AUBMP.cfg")));

        // Started from elsewhere: the config in Mods wins, the language copies sit too
        // deep, and a copied mod whose config still names AUBMP doesn't count.
        let copy = root.join(r"Game\Mods\AUBMP Edited\4_LST");
        fs::create_dir_all(&copy).unwrap();
        fs::write(copy.join("AUBMP.cfg"), "AUBMP").unwrap();
        let elsewhere = root.join(r"Downloads\AUBLstAdapter.exe");
        assert_eq!(find_config(&elsewhere, Some(&root.join("Game")), mod_id), Some(lst.join("AUBMP.cfg")));
        assert_eq!(mod_folder(&lst.join("AUBMP.cfg")).as_deref(), Some("AUBMP"));
        assert_eq!(mod_folder(&elsewhere.with_file_name("config.cfg")), None);

        // A submod's id spells its folder with underscores.
        let submod = root.join(r"Game\Mods\AUBMP Hypax Submod\4_LST");
        fs::create_dir_all(&submod).unwrap();
        fs::write(submod.join("AUBMP.cfg"), "AUBMP_Hypax_Submod").unwrap();
        fs::remove_dir_all(root.join(r"Game\Mods\AUBMP")).unwrap();
        assert_eq!(find_config(&elsewhere, Some(&root.join("Game")), mod_id), Some(submod.join("AUBMP.cfg")));
        assert_eq!(mod_folder(&submod.join("AUBMP.cfg")).as_deref(), Some("AUBMP Hypax Submod"));

        // Two fitting mods at the same height: no guess.
        fs::create_dir_all(root.join(r"Game\Mods\Other\4_LST")).unwrap();
        fs::write(root.join(r"Game\Mods\Other\4_LST\Other.cfg"), "Other").unwrap();
        assert_eq!(find_config(&elsewhere, Some(&root.join("Game")), mod_id), None);

        // The mod the game runs, by folder or by mod id.
        let mods = root.join(r"Game\Mods");
        assert_eq!(config_of_mod(&mods, "AUBMP_Hypax_Submod", mod_id), Some(submod.join("AUBMP.cfg")));
        assert_eq!(config_of_mod(&mods, "AUBMP", mod_id), None);
        fs::remove_dir_all(&root).unwrap();
    }
}
