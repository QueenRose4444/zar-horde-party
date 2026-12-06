//! Where the mod keeps its files. One place, so every module agrees.
//!
//! Layout (beside `zombies-arent-real.exe`):
//!   mods/configs/zar-more-players.ini   our settings (migrated from the old `zar_moreplayers.ini`)
//!   mods/logs/zar-more-players-<pid>.log
//!   mods/saves/<progress dir>/<campaign stem>.coop.ini   per-player co-op save sidecars (v0.1.3)
//!
//! The game prunes its own `logs/` folder at startup after a clean exit (I-07), which deleted our
//! log while it was open, so nothing of ours lives there.

use std::fs;
use std::path::{Path, PathBuf};

pub const MOD_ID: &str = "zar-more-players";
const LEGACY_CONFIG: &str = "zar_moreplayers.ini";
const KEEP_LOGS: usize = 10;

pub fn mods_dir(game_dir: &Path) -> PathBuf {
    game_dir.join("mods")
}

pub fn configs_dir(game_dir: &Path) -> PathBuf {
    mods_dir(game_dir).join("configs")
}

pub fn logs_dir(game_dir: &Path) -> PathBuf {
    mods_dir(game_dir).join("logs")
}

pub fn config_path(game_dir: &Path) -> PathBuf {
    configs_dir(game_dir).join(format!("{MOD_ID}.ini"))
}

/// `mods/saves`: the per-player co-op save sidecars (`coop_sidecar_path`).
pub fn saves_dir(game_dir: &Path) -> PathBuf {
    mods_dir(game_dir).join("saves")
}

/// The `steam_cloud` folder a campaign's `.progress` file is written to (`sub_1401a8cc0`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressDir {
    /// `steam_cloud/progress`: normal play.
    Progress,
    /// `steam_cloud/modded/progress`: the game's own "modded" flags.
    Modded,
    /// `steam_cloud/sandbox/progress`: sandbox (infinite) play.
    Sandbox,
}

impl ProgressDir {
    pub const ALL: [ProgressDir; 3] = [ProgressDir::Progress, ProgressDir::Modded, ProgressDir::Sandbox];

    /// The folder below `steam_cloud/` (and below `mods/saves/` for the sidecar).
    pub fn rel(self) -> &'static str {
        match self {
            Self::Progress => "progress",
            Self::Modded => "modded/progress",
            Self::Sandbox => "sandbox/progress",
        }
    }
}

/// The game's own flags that choose the progress folder, read where `sub_1401a8cc0` reads them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProgressDirFlags {
    /// 0x74a5f0 (sandbox play).
    pub sandbox: bool,
    /// 0x6bea6a / 0x6bea6b: an explicit "modded" value is set, and that value.
    pub override_set: bool,
    pub override_value: bool,
    /// 0x733df8 != 0 && 0x733df9 == 1: a co-op guest.
    pub coop_guest: bool,
    /// 0x7346c0 / 0x734688: the host's flags are known, and those flags (bit 4 = modded).
    pub host_flags_known: bool,
    pub host_flags: u8,
    /// 0x741da0 && 0x741da2, and 0x6bf7b8 (the game's own "unmodded" byte, XOR 1 there).
    pub modded_a: bool,
    pub modded_b: bool,
    pub unmodded: bool,
}

/// The folder vanilla's path builder picks for these flags (`sub_1401a8cc0`).
pub fn progress_dir_for(f: &ProgressDirFlags) -> ProgressDir {
    if f.sandbox {
        return ProgressDir::Sandbox;
    }
    let modded = if f.override_set {
        f.override_value
    } else if f.coop_guest && f.host_flags_known {
        (f.host_flags >> 4) & 1 != 0
    } else {
        f.modded_a && f.modded_b && !f.unmodded
    };
    if modded { ProgressDir::Modded } else { ProgressDir::Progress }
}

/// The file stem the game gives a campaign key (`sub_14031f2e0`): every byte outside
/// `[0-9A-Za-z_-]` becomes `_`, and an empty key is `_` ("Miami, FL" -> `Miami__FL`).
pub fn progress_stem(key: &[u8]) -> String {
    if key.is_empty() {
        return "_".to_string();
    }
    key.iter()
        .map(|&b| if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' { b as char } else { '_' })
        .collect()
}

/// `<root>/steam_cloud/<dir>/<stem>.progress`: the campaign file the game writes (relative to
/// its working folder, `root`).
pub fn progress_file_path(root: &Path, dir: ProgressDir, key: &[u8]) -> PathBuf {
    root.join("steam_cloud").join(dir.rel()).join(format!("{}.progress", progress_stem(key)))
}

/// `mods/saves/<dir>/<stem>.coop.ini`: the per-player record beside a campaign's progress file.
/// The three progress folders stay apart, like the game's own.
pub fn coop_sidecar_path(game_dir: &Path, dir: ProgressDir, key: &[u8]) -> PathBuf {
    saves_dir(game_dir).join(dir.rel()).join(format!("{}.coop.ini", progress_stem(key)))
}

/// Create the folders and move a v0.1.0 `zar_moreplayers.ini` into `mods/configs/` once.
pub fn prepare(game_dir: &Path) {
    let _ = fs::create_dir_all(configs_dir(game_dir));
    let _ = fs::create_dir_all(logs_dir(game_dir));
    let legacy = game_dir.join(LEGACY_CONFIG);
    let target = config_path(game_dir);
    if legacy.exists() && !target.exists() && fs::copy(&legacy, &target).is_ok() {
        let _ = fs::remove_file(&legacy);
    }
}

/// Keep only the newest `KEEP_LOGS` of our log files.
pub fn prune_logs(game_dir: &Path) {
    let Ok(rd) = fs::read_dir(logs_dir(game_dir)) else { return };
    let mut logs: Vec<(std::time::SystemTime, PathBuf)> = rd
        .filter_map(|e| e.ok())
        .filter(|e| {
            let n = e.file_name();
            let n = n.to_string_lossy();
            n.starts_with(MOD_ID) && n.ends_with(".log")
        })
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    if logs.len() <= KEEP_LOGS {
        return;
    }
    logs.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, p) in logs.into_iter().skip(KEEP_LOGS) {
        let _ = fs::remove_file(p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stem_matches_the_games_rule() {
        assert_eq!(progress_stem(b"Miami, FL"), "Miami__FL");
        assert_eq!(progress_stem(b"Boston, MA"), "Boston__MA");
        assert_eq!(progress_stem(b"a-b_c9"), "a-b_c9");
        assert_eq!(progress_stem(b""), "_");
        // Byte-wise: a two-byte UTF-8 letter becomes two underscores.
        assert_eq!(progress_stem("S\u{e3}o Paulo".as_bytes()), "S__o_Paulo");
    }

    #[test]
    fn sidecar_and_progress_paths_keep_the_three_folders_apart() {
        let g = Path::new("G");
        let key = b"Miami, FL";
        assert_eq!(coop_sidecar_path(g, ProgressDir::Progress, key), Path::new("G/mods/saves/progress/Miami__FL.coop.ini"));
        assert_eq!(
            coop_sidecar_path(g, ProgressDir::Modded, key),
            Path::new("G/mods/saves/modded/progress/Miami__FL.coop.ini")
        );
        assert_eq!(
            coop_sidecar_path(g, ProgressDir::Sandbox, key),
            Path::new("G/mods/saves/sandbox/progress/Miami__FL.coop.ini")
        );
        assert_eq!(progress_file_path(g, ProgressDir::Progress, key), Path::new("G/steam_cloud/progress/Miami__FL.progress"));
    }

    #[test]
    fn progress_dir_follows_the_games_flags() {
        let none = ProgressDirFlags::default();
        assert_eq!(progress_dir_for(&none), ProgressDir::Progress);
        // Sandbox wins over everything.
        let sb = ProgressDirFlags { sandbox: true, override_set: true, override_value: true, ..none };
        assert_eq!(progress_dir_for(&sb), ProgressDir::Sandbox);
        // An explicit value is used as it is.
        let ov = ProgressDirFlags { override_set: true, override_value: true, ..none };
        assert_eq!(progress_dir_for(&ov), ProgressDir::Modded);
        let ov0 = ProgressDirFlags { override_set: true, override_value: false, modded_a: true, modded_b: true, ..none };
        assert_eq!(progress_dir_for(&ov0), ProgressDir::Progress);
        // A co-op guest follows the host's flags (bit 4).
        let g = ProgressDirFlags { coop_guest: true, host_flags_known: true, host_flags: 0x10, ..none };
        assert_eq!(progress_dir_for(&g), ProgressDir::Modded);
        let g0 = ProgressDirFlags { coop_guest: true, host_flags_known: true, host_flags: 0x0f, ..none };
        assert_eq!(progress_dir_for(&g0), ProgressDir::Progress);
        // Otherwise both "modded" bytes and not the game's own "unmodded" byte.
        let m = ProgressDirFlags { modded_a: true, modded_b: true, ..none };
        assert_eq!(progress_dir_for(&m), ProgressDir::Modded);
        let m1 = ProgressDirFlags { modded_a: true, modded_b: true, unmodded: true, ..none };
        assert_eq!(progress_dir_for(&m1), ProgressDir::Progress);
        let m2 = ProgressDirFlags { modded_a: true, ..none };
        assert_eq!(progress_dir_for(&m2), ProgressDir::Progress);
    }
}
