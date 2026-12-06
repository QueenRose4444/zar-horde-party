//! The shared mod loader (D-09): this `winhttp.dll` loads `mods/*.dll` and `scripts/*.asi`, so
//! players never have to choose between our DLL and an Ultimate ASI Loader one.
//!
//! For each file, in name order (`mods/` first, then `scripts/`): `LoadLibraryExW`, then
//! `InitializeASI()` if exported (the Ultimate ASI Loader convention; not for a file another
//! loader already loaded), then `zar_mod_info()` if
//! exported (settings rows on the Mods page, see `abi.rs`). Every step and failure is written to
//! `mods/logs/mod-loader.log`, whatever `debug_log` says. A file that fails to load is listed on
//! the Mods page as failed and skipped; it does not stop the game or More Players.

use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Foundation::GetLastError;
use windows_sys::Win32::System::LibraryLoader::{
    GetModuleFileNameW, GetModuleHandleExW, GetProcAddress, LoadLibraryExW,
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
    LOAD_WITH_ALTERED_SEARCH_PATH,
};

use super::abi::{self, ZarModInfoFn};
use super::registry::{self, Backend, ModEntry, Status};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    /// `mods/*.dll`
    ModDll,
    /// `scripts/*.asi`
    Asi,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub path: PathBuf,
    /// As shown on the page and in the log: `mods/foo.dll`.
    pub shown: String,
    /// File name without the extension: names the mod's ini in `mods/configs/`.
    pub stem: String,
    pub kind: FileKind,
}

/// Name of the log file in `mods/logs/`.
pub const LOG_NAME: &str = "mod-loader.log";

/// The files to load, in load order: `mods/*.dll` then `scripts/*.asi`, each sorted by name
/// ignoring case. Only the folder itself is searched (`mods/configs/`, `mods/logs/` and any other
/// subfolder are not). `skip` holds lower-case file names that are never loaded (this DLL).
pub fn discover(game_dir: &Path, skip: &[String]) -> Vec<Candidate> {
    let mut out = Vec::new();
    for (folder, ext, kind) in [("mods", "dll", FileKind::ModDll), ("scripts", "asi", FileKind::Asi)] {
        let Ok(rd) = std::fs::read_dir(game_dir.join(folder)) else { continue };
        let mut found: Vec<Candidate> = rd
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .filter_map(|e| {
                let path = e.path();
                let name = e.file_name().to_string_lossy().into_owned();
                let lower = name.to_ascii_lowercase();
                let is_ext = path.extension().is_some_and(|x| x.to_string_lossy().eq_ignore_ascii_case(ext));
                if !is_ext || name.starts_with('.') || skip.contains(&lower) {
                    return None;
                }
                let stem = path.file_stem()?.to_string_lossy().into_owned();
                Some(Candidate { shown: format!("{folder}/{name}"), stem, path, kind })
            })
            .collect();
        found.sort_by_key(|c| c.shown.to_ascii_lowercase());
        out.extend(found);
    }
    out
}

/// `mods/configs/<stem>.ini` for a mod file.
pub fn mod_ini_path(game_dir: &Path, stem: &str) -> PathBuf {
    crate::paths::configs_dir(game_dir).join(format!("{stem}.ini"))
}

struct LoaderLog(Option<File>);

impl LoaderLog {
    fn open(game_dir: &Path) -> Self {
        let dir = crate::paths::logs_dir(game_dir);
        let _ = std::fs::create_dir_all(&dir);
        Self(File::create(dir.join(LOG_NAME)).ok())
    }

    /// One line, flushed at once (a mod that crashes the game still leaves the lines before it).
    fn line(&mut self, msg: &str) {
        crate::mod_log!("Mod loader: {msg}");
        if let Some(f) = self.0.as_mut() {
            let ms = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() % 100_000_000).unwrap_or(0);
            let _ = writeln!(f, "[{ms:08}] {msg}");
            let _ = f.flush();
        }
    }
}

fn wide(p: &Path) -> Vec<u16> {
    p.as_os_str().to_string_lossy().encode_utf16().chain(Some(0)).collect()
}

/// File name of this DLL (normally `winhttp.dll`), lower-cased.
fn own_file_name() -> Option<String> {
    let mut module = std::ptr::null_mut();
    let flags = GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT;
    let ok = unsafe { GetModuleHandleExW(flags, own_file_name as *const u16, &mut module) };
    if ok == 0 {
        return None;
    }
    let mut buf = [0u16; 1024];
    let n = unsafe { GetModuleFileNameW(module, buf.as_mut_ptr(), buf.len() as u32) } as usize;
    let path = PathBuf::from(String::from_utf16_lossy(&buf[..n]));
    Some(path.file_name()?.to_string_lossy().to_ascii_lowercase())
}

fn load_error_text(code: u32) -> String {
    let why = match code {
        126 => "a DLL it needs is missing",
        193 => "not a 64-bit Windows DLL",
        5 => "access denied",
        1114 => "its DllMain failed",
        _ => "",
    };
    if why.is_empty() { format!("LoadLibrary error {code}") } else { format!("LoadLibrary error {code}: {why}") }
}

/// Load one file; add its entry to the registry.
unsafe fn load_one(c: &Candidate, game_dir: &Path, log: &mut LoaderLog) {
    log.line(&format!("loading {}", c.shown));
    // Already in the process (another ASI loader, such as Ultimate ASI Loader under another proxy
    // name, loaded the same file): use it as it is and do not call InitializeASI a second time
    // (review finding 2).
    let mut existing = std::ptr::null_mut();
    let already = unsafe {
        GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, wide(&c.path).as_ptr(), &mut existing)
    } != 0
        && !existing.is_null();
    let h = if already {
        log.line(&format!("{} is already loaded (by another loader): not initialised again", c.shown));
        existing
    } else {
        unsafe { LoadLibraryExW(wide(&c.path).as_ptr(), std::ptr::null_mut(), LOAD_WITH_ALTERED_SEARCH_PATH) }
    };
    if h.is_null() {
        let why = load_error_text(unsafe { GetLastError() });
        log.line(&format!("FAILED {}: {why}", c.shown));
        registry::add(ModEntry {
            name: c.stem.clone(),
            name_upper: c.stem.to_uppercase(),
            version: String::new(),
            description: String::new(),
            file: c.shown.clone(),
            status: Status::Failed(why),
            settings: Vec::new(),
            backend: Backend::None,
        });
        return;
    }
    if let Some(init) = unsafe { GetProcAddress(h, c"InitializeASI".as_ptr().cast()) }.filter(|_| !already) {
        log.line(&format!("{}: calling InitializeASI", c.shown));
        let init: unsafe extern "C" fn() = unsafe { std::mem::transmute(init) };
        unsafe { init() };
        log.line(&format!("{}: InitializeASI returned", c.shown));
    }
    let mut entry = ModEntry {
        name: c.stem.clone(),
        name_upper: String::new(),
        version: String::new(),
        description: String::new(),
        file: c.shown.clone(),
        status: Status::Loaded,
        settings: Vec::new(),
        backend: Backend::None,
    };
    if let Some(f) = unsafe { GetProcAddress(h, abi::EXPORT_NAME.as_ptr()) } {
        let f: ZarModInfoFn = unsafe { std::mem::transmute(f) };
        match unsafe { abi::read_info(f()) } {
            Ok(info) => {
                for s in &info.skipped {
                    log.line(&format!("{}: skipped {s}", c.shown));
                }
                if !info.name.is_empty() {
                    entry.name = info.name;
                }
                entry.version = info.version;
                entry.description = info.description;
                if !info.settings.is_empty() {
                    let path = mod_ini_path(game_dir, &c.stem);
                    log.line(&format!(
                        "{}: {} setting(s) on the Mods page, saved in {}",
                        c.shown,
                        info.settings.len(),
                        path.display()
                    ));
                    entry.settings = info.settings;
                    entry.backend = Backend::Ini { path, changed: info.changed };
                }
            }
            Err(e) => log.line(&format!("{}: zar_mod_info ignored: {e}", c.shown)),
        }
    }
    entry.name_upper = entry.name.to_uppercase();
    log.line(&format!(
        "loaded {} as \"{}\"{}",
        c.shown,
        entry.name,
        if entry.version.is_empty() { String::new() } else { format!(" v{}", entry.version) }
    ));
    registry::add(entry);
}

/// Load every mod file. Safe to call once, from the init thread, after More Players' own hooks.
pub fn load_all(game_dir: &Path) {
    let mut log = LoaderLog::open(game_dir);
    let mut skip = vec!["winhttp.dll".to_string()];
    if let Some(own) = own_file_name() {
        if !skip.contains(&own) {
            skip.push(own);
        }
    }
    let found = discover(game_dir, &skip);
    log.line(&format!(
        "More Players v{} mod loader: {} file(s) in mods/*.dll and scripts/*.asi",
        env!("CARGO_PKG_VERSION"),
        found.len()
    ));
    for c in &found {
        unsafe { load_one(c, game_dir, &mut log) };
    }
    let (ok, failed) = registry::load_counts();
    log.line(&format!("done: {ok} loaded, {failed} failed"));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_game_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let d = std::env::temp_dir().join(format!("zar-loader-test-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn touch(p: &Path) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, b"x").unwrap();
    }

    #[test]
    fn discovers_mod_dlls_then_asis_in_name_order() {
        let g = temp_game_dir("order");
        for f in [
            "mods/b-mod.dll",
            "mods/A-Mod.DLL",
            "mods/readme.txt",
            "mods/winhttp.dll",
            "mods/.hidden.dll",
            "mods/old.dll.off",
            "mods/configs/b-mod.ini",
            "mods/sub/c.dll",
            "scripts/z.asi",
            "scripts/Y.ASI",
            "scripts/w.dll",
            "x.asi",
        ] {
            touch(&g.join(f));
        }
        std::fs::create_dir_all(g.join("mods/folder.dll")).unwrap();
        let got = discover(&g, &["winhttp.dll".to_string()]);
        let shown: Vec<&str> = got.iter().map(|c| c.shown.as_str()).collect();
        assert_eq!(shown, ["mods/A-Mod.DLL", "mods/b-mod.dll", "scripts/Y.ASI", "scripts/z.asi"]);
        assert_eq!(got[0].stem, "A-Mod");
        assert_eq!(got[0].kind, FileKind::ModDll);
        assert_eq!(got[2].kind, FileKind::Asi);
        assert_eq!(mod_ini_path(&g, "b-mod"), g.join("mods").join("configs").join("b-mod.ini"));
        let _ = std::fs::remove_dir_all(&g);
    }

    #[test]
    fn missing_folders_find_nothing() {
        let g = temp_game_dir("empty");
        assert!(discover(&g, &[]).is_empty());
        touch(&g.join("scripts/only.asi"));
        let got = discover(&g, &[]);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].shown, "scripts/only.asi");
        let _ = std::fs::remove_dir_all(&g);
    }
}
