//! Where the mod keeps its files. One place, so every module agrees.
//!
//! Layout (beside `zombies-arent-real.exe`):
//!   mods/configs/zar-more-players.ini   our settings (migrated from the old `zar_moreplayers.ini`)
//!   mods/logs/zar-more-players-<pid>.log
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
