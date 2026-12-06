//! Every mod the Mods page lists: More Players itself, then each file the loader tried.
//!
//! Entries are only ever added, never removed or edited, so string data handed to the game's widget
//! list (`name_upper`) stays valid for the life of the process.

use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

use super::abi::SettingsChanged;
use super::settings::SettingDef;

#[derive(Debug, Clone, PartialEq)]
pub enum Status {
    /// Part of this DLL.
    Builtin,
    Loaded,
    Failed(String),
}

/// Where a mod's settings live and how a change is applied.
pub enum Backend {
    /// `mods/configs/zar-more-players.ini`, applied through the hot-reload path.
    MorePlayers,
    /// A loaded mod's own ini; `changed` is its `settings_changed` callback.
    Ini { path: PathBuf, changed: Option<SettingsChanged> },
    /// No settings on the page.
    None,
}

pub struct ModEntry {
    pub name: String,
    /// The selector button's label.
    pub name_upper: String,
    pub version: String,
    pub description: String,
    /// As shown: `winhttp.dll`, `mods/foo.dll`, `scripts/bar.asi`.
    pub file: String,
    pub status: Status,
    pub settings: Vec<SettingDef>,
    pub backend: Backend,
}

// SAFETY: `SettingsChanged` is a plain function pointer; entries are only touched under the mutex.
unsafe impl Send for ModEntry {}

static MODS: Mutex<Vec<ModEntry>> = Mutex::new(Vec::new());

pub fn lock() -> MutexGuard<'static, Vec<ModEntry>> {
    MODS.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn add(entry: ModEntry) {
    lock().push(entry);
}

/// `(loaded, failed)` among the files the loader tried.
pub fn load_counts() -> (usize, usize) {
    let mods = lock();
    let loaded = mods.iter().filter(|m| m.status == Status::Loaded).count();
    let failed = mods.iter().filter(|m| matches!(m.status, Status::Failed(_))).count();
    (loaded, failed)
}
