//! The game's own settings in em4.cfg (UTF-16 XML, one `<var name=".." value=".." />` per
//! setting). Edits swap only the value text, so every setting the hub doesn't show stays
//! as the game wrote it.

use std::fs;
use std::path::{Path, PathBuf};

pub const FILE: &str = "em4.cfg";
/// `fs_logfile` in em4.cfg, written into the game folder and overwritten on every start.
pub const LOG: &str = "logfile.txt";

pub struct GameCfg {
    pub path: PathBuf,
    text: String,
}

/// What the "Spiel" tab edits. Volumes run from 0 to 1, as the game stores them.
#[derive(Clone, PartialEq)]
pub struct Settings {
    pub xres: u32,
    pub yres: u32,
    pub fullscreen: bool,
    pub shadows: bool,
    pub volumes: [f32; 4],
    pub details: [u8; 3],
}

/// (setting, label) in the order the sliders show them.
pub const VOLUMES: [(&str, &str); 4] =
    [("a_3dvolume", "Geräusche"), ("a_2dvolume", "Oberfläche"), ("a_musicvolume", "Musik"), ("a_videovolume", "Videos")];

/// (setting, label, highest level). The ranges are the ones Em4.exe checks the values
/// against; the highest level is also the game's default.
pub const DETAILS: [(&str, &str, u8); 3] =
    [("e4_detaillevel", "Gesamtdetail", 2), ("r_tex_detail", "Texturen", 2), ("r_obj_detail", "Objekte", 4)];

pub fn level_name(level: u8, max: u8) -> &'static str {
    let names: &[&str] =
        if max == 4 { &["Sehr niedrig", "Niedrig", "Mittel", "Hoch", "Sehr hoch"] } else { &["Niedrig", "Mittel", "Hoch"] };
    names.get(level as usize).copied().unwrap_or("?")
}

/// A clean exit ends logfile.txt with the network shutdown; a crash leaves the log
/// ending wherever the game was.
pub fn crashed(log: &[u8]) -> bool {
    const CLEAN_EXIT: &[u8] = b"Destroy Network...";
    !log.windows(CLEAN_EXIT.len()).any(|w| w == CLEAN_EXIT)
}

impl GameCfg {
    pub fn load(game_dir: &Path) -> Result<Self, String> {
        let path = game_dir.join(FILE);
        let bytes = fs::read(&path).map_err(|e| format!("{FILE} lässt sich nicht lesen: {e}"))?;
        Ok(GameCfg { path, text: decode(&bytes)? })
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        let (start, end) = value_span(&self.text, name)?;
        Some(&self.text[start..end])
    }

    pub fn set(&mut self, name: &str, value: &str) {
        match value_span(&self.text, name) {
            Some((start, end)) => self.text.replace_range(start..end, value),
            None => {
                let at = self.text.rfind("</config>").unwrap_or(self.text.len());
                self.text.insert_str(at, &format!("    <var name=\"{name}\" value=\"{value}\" />\n"));
            }
        }
    }

    /// Through a temp file, so a full disk or a crash can't leave half a config.
    pub fn save(&self) -> Result<(), String> {
        let tmp = self.path.with_extension("cfg.new");
        fs::write(&tmp, encode(&self.text)).and_then(|()| fs::rename(&tmp, &self.path)).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            format!("{FILE} lässt sich nicht speichern: {e}")
        })
    }

    pub fn settings(&self) -> Settings {
        let num = |name: &str| self.get(name).and_then(|v| v.trim_end_matches('.').parse::<f64>().ok());
        Settings {
            xres: num("r_xres").unwrap_or(1024.0) as u32,
            yres: num("r_yres").unwrap_or(768.0) as u32,
            fullscreen: num("r_fullscreen").unwrap_or(1.0) != 0.0,
            shadows: num("e4_shadow").unwrap_or(1.0) != 0.0,
            volumes: VOLUMES.map(|(name, _)| num(name).unwrap_or(1.0).clamp(0.0, 1.0) as f32),
            details: DETAILS.map(|(name, _, max)| num(name).unwrap_or(max as f64).clamp(0.0, max as f64) as u8),
        }
    }

    pub fn apply(&mut self, s: &Settings) {
        self.set("r_xres", &s.xres.to_string());
        self.set("r_yres", &s.yres.to_string());
        self.set("r_fullscreen", if s.fullscreen { "1" } else { "0" });
        self.set("e4_shadow", if s.shadows { "1" } else { "0" });
        for ((name, _), v) in VOLUMES.iter().zip(s.volumes) {
            // Two decimals are what a slider can set; more only looks like noise in the file.
            self.set(name, &format!("{:.2}", v));
        }
        for ((name, ..), v) in DETAILS.iter().zip(s.details) {
            self.set(name, &v.to_string());
        }
    }
}

/// Byte range of the value text of `<var name="{name}" value="..."`.
fn value_span(text: &str, name: &str) -> Option<(usize, usize)> {
    let var = text.find(&format!("name=\"{name}\""))?;
    let start = var + text[var..].find("value=\"")? + "value=\"".len();
    let end = start + text[start..].find('"')?;
    Some((start, end))
}

fn decode(bytes: &[u8]) -> Result<String, String> {
    match bytes {
        [0xFF, 0xFE, rest @ ..] => {
            let units: Vec<u16> = rest.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
            String::from_utf16(&units).map_err(|_| format!("{FILE} ist beschädigt"))
        }
        _ => String::from_utf8(bytes.to_vec())
            .map(|t| t.trim_start_matches('\u{feff}').to_string())
            .map_err(|_| format!("{FILE} ist beschädigt")),
    }
}

/// The game writes UTF-16 with a byte order mark and reads it back the same way.
fn encode(text: &str) -> Vec<u8> {
    [0xFF, 0xFE].into_iter().chain(text.encode_utf16().flat_map(u16::to_le_bytes)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_change_only_their_values() {
        let text = "<?xml version=\"1.0\" ?>\n<config>\n    <var name=\"a_2dvolume\" value=\"5.4506361484527588e-002\" />\n    <var name=\"r_fullscreen\" value=\"1\" />\n    <var name=\"r_xres\" value=\"1920\" />\n    <var name=\"r_yres\" value=\"1080\" />\n    <var name=\"e4_mincamz\" value=\"1400.\" />\n    <var name=\"r_obj_detail\" value=\"9\" />\n    <var name=\"r_tex_detail\" value=\"1\" />\n</config>\n";
        let root = std::env::temp_dir().join("aublst-adapter-gamecfg-test");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join(FILE), encode(text)).unwrap();

        let mut cfg = GameCfg::load(&root).unwrap();
        let mut s = cfg.settings();
        assert_eq!((s.xres, s.yres, s.fullscreen), (1920, 1080, true));
        assert!((s.volumes[1] - 0.0545).abs() < 0.001);
        assert_eq!(s.volumes[2], 1.0, "a missing volume reads as full");
        assert_eq!(s.details, [2, 1, 4], "missing reads as the game's default, out of range is clamped");

        s.details[0] = 0;
        s.fullscreen = false;
        s.xres = 1600;
        s.volumes[2] = 0.5;
        cfg.apply(&s);
        cfg.save().unwrap();

        let saved = GameCfg::load(&root).unwrap();
        assert_eq!(saved.get("r_fullscreen"), Some("0"));
        assert_eq!(saved.get("r_xres"), Some("1600"));
        assert_eq!(saved.get("a_musicvolume"), Some("0.50"));
        assert_eq!(saved.get("e4_mincamz"), Some("1400."));
        assert_eq!((saved.get("e4_detaillevel"), saved.get("r_tex_detail"), saved.get("r_obj_detail")), (Some("0"), Some("1"), Some("4")));
        assert!(saved.text.trim_end().ends_with("</config>"));
        assert_eq!(fs::read(root.join(FILE)).unwrap()[..2], [0xFF, 0xFE]);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_log_without_the_network_shutdown_is_a_crash() {
        assert!(!crashed(b"Init Network...\r\n!GameLoop : 188 seconds\r\nDestroy Network...\r\n!WARNING: listener\r\n"));
        assert!(crashed(b"Init Network...\r\n!GameLoop : 188 seconds\r\n"));
        assert!(crashed(b""));
        assert_eq!((level_name(0, 4), level_name(2, 2), level_name(5, 4)), ("Sehr niedrig", "Hoch", "?"));
    }
}
