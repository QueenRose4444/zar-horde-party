pub mod build_check;
pub mod charges;
pub mod config;
pub mod coop_book;
pub mod coop_save;
pub mod early_init;
pub mod game;
pub mod hashbook;
pub mod hooks;
pub mod ini_edit;
pub mod logger;
pub mod modkit;
pub mod mods_page;
pub mod paths;
pub mod plan;
pub mod players;
pub mod protocol;
pub mod proxy;
pub mod state;

use std::ffi::c_void;
use std::path::PathBuf;
use windows_sys::Win32::Foundation::{BOOL, HMODULE, TRUE};
use windows_sys::Win32::System::LibraryLoader::{
    DisableThreadLibraryCalls, GetModuleFileNameW, GetModuleHandleW,
};
use windows_sys::Win32::System::SystemInformation::GetTickCount64;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateThread(
        lp_thread_attributes: *const c_void,
        dw_stack_size: usize,
        lp_start_address: Option<unsafe extern "system" fn(*mut c_void) -> u32>,
        lp_parameter: *mut c_void,
        dw_creation_flags: u32,
        lp_thread_id: *mut u32,
    ) -> *mut c_void;
}

const DLL_PROCESS_ATTACH: u32 = 1;

fn exe_path() -> PathBuf {
    let mut buf = [0u16; 1024];
    let len = unsafe { GetModuleFileNameW(std::ptr::null_mut(), buf.as_mut_ptr(), buf.len() as u32) }
        as usize;
    if len == 0 {
        return PathBuf::from("zombies-arent-real.exe");
    }
    PathBuf::from(String::from_utf16_lossy(&buf[..len]))
}

fn get_exe_dir() -> PathBuf {
    exe_path()
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."))
}

/// How the mod was started, for the log.
static STARTED_AT_ENTRY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

unsafe extern "system" fn init_thread(_param: *mut c_void) -> u32 {
    unsafe { start_mod() };
    0
}

unsafe fn spawn_init_thread() {
    unsafe {
        CreateThread(std::ptr::null(), 0, Some(init_thread), std::ptr::null_mut(), 0, std::ptr::null_mut());
    }
}

/// On the game's main thread at its entry point, before any game code (`early_init`): start the
/// mod here, or on its own thread when `[advanced] early_start = false`.
unsafe fn start_at_entry() {
    let game_dir = get_exe_dir();
    paths::prepare(&game_dir);
    if config::ModConfig::load_or_create(&game_dir).early_start {
        STARTED_AT_ENTRY.store(true, std::sync::atomic::Ordering::SeqCst);
        unsafe { start_mod() };
    } else {
        unsafe { spawn_init_thread() };
    }
}

/// Config, log, hooks, then the shared loader (`mods/*.dll`, `scripts/*.asi`).
unsafe fn start_mod() {
    let t0 = unsafe { GetTickCount64() };
    let game_dir = get_exe_dir();
    paths::prepare(&game_dir);
    let cfg = config::ModConfig::load_or_create(&game_dir);
    logger::init(&game_dir, cfg.debug_log);

    let exe_base = unsafe { GetModuleHandleW(std::ptr::null()) } as usize;
    game::set_base(exe_base);

    mod_log!(
        "=== Zombies Aren't Real More Players v{} initializing (base=0x{:x}, dir={}) ===",
        env!("CARGO_PKG_VERSION"),
        exe_base,
        game_dir.display()
    );
    mod_log!(
        "{}",
        if STARTED_AT_ENTRY.load(std::sync::atomic::Ordering::SeqCst) {
            format!(
                "Started on the game's main thread at its entry point (0x{:x}), before the game's own code.",
                early_init::hooked_entry()
            )
        } else {
            "Started on its own thread beside the game (dynamic load, or early_start = false).".to_string()
        }
    );
    mod_log!(
        "Config: max_players={}, money_mode={:?}, coop_bonus={}%, sp_bonus={}%, extra_player_bonus={:.2}, money_mult={:.2}, ownership={:?}, absent_builds={:?}, absent_money={:?}",
        cfg.max_players,
        cfg.money_mode,
        cfg.coop_bonus_percent,
        cfg.sp_coop_bonus_percent,
        cfg.extra_player_bonus,
        cfg.money_multiplier,
        cfg.ownership_mode,
        cfg.absent_builds,
        cfg.absent_money
    );
    if let Some(note) = config::take_migration_note() {
        mod_log!("{note}");
    }

    let cfg_allow_unknown = cfg.allow_unknown_build;
    state::init(cfg, game_dir.clone());
    modkit::registry::add(modkit::more_players::entry());
    modkit::registry::add(modkit::more_players::saves_entry());

    unsafe { install_more_players(&exe_path(), cfg_allow_unknown, t0) };

    // 3. The shared loader (D-09): mods/*.dll and scripts/*.asi, after our own hooks so a mod that
    //    patches the same functions cannot switch More Players off. Runs on every build: each mod
    //    checks the game build itself.
    modkit::loader::load_all(&game_dir);
}

/// Build check, prologue check, hooks. False when the game runs unmodified.
unsafe fn install_more_players(exe_path: &std::path::Path, cfg_allow_unknown: bool, t0: u64) -> bool {
    // 1. Only patch a game build whose addresses we verified (the game updates about weekly).
    let known = match build_check::identify(exe_path) {
        build_check::Verdict::Known(k) => {
            mod_log!("Game build {} recognised.", k.version);
            true
        }
        build_check::Verdict::Unknown(sha) => {
            mod_log!("Unknown game build (exe SHA-256 {sha}); this mod version was made for a different build.");
            false
        }
        build_check::Verdict::Unreadable(e) => {
            mod_log!("Could not read the game exe to identify the build: {e}");
            false
        }
    };

    // 2. Every patched function must still start with the bytes we expect.
    let mut all_ok = true;
    for spec in game::HOOK_SPECS {
        if !unsafe { game::verify_prologue(spec) } {
            mod_log!("Prologue mismatch for {} at RVA 0x{:x}.", spec.name, spec.rva);
            all_ok = false;
        }
    }
    if all_ok {
        mod_log!("All {} binary prologue signatures verified OK.", game::HOOK_SPECS.len());
    }

    let allow_unknown = cfg_allow_unknown;
    if !all_ok || (!known && !allow_unknown) {
        mod_log!("Mod NOT installed: the game is running unmodified (solo and 2-player co-op work as normal).");
        build_check::notify_player(
            "Zombies Aren't Real has updated, and this version of the More Players mod was made for an \
             older build, so it has switched itself off. The game runs normally (solo and 2-player co-op).\n\n\
             Update the mod to play with 3 or more players."
                .to_string(),
        );
        return false;
    }
    if !known {
        mod_log!("allow_unknown_build = true and every signature matches: installing on an unlisted build.");
    }

    match unsafe { hooks::install_all() } {
        Ok(count) => {
            let dt = unsafe { GetTickCount64() }.saturating_sub(t0);
            mod_log!("Installed {count} hooks cleanly in {dt} ms.");
            true
        }
        Err(e) => {
            mod_log!("ERROR installing hooks: {e}");
            false
        }
    }
}

/// Loader lock held: nothing here may load a library of its own (the real winhttp.dll is a known
/// system DLL). A static load (the game imports winhttp.dll; `reserved` non-null) routes the game's
/// entry point through `early_init` so the mod and its plugins start before the game's code; a
/// dynamic load, or a failed patch, starts the mod on its own thread as before.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllMain(
    hinst: HMODULE,
    reason: u32,
    reserved: *mut c_void,
) -> BOOL {
    if reason == DLL_PROCESS_ATTACH {
        unsafe {
            DisableThreadLibraryCalls(hinst);
            proxy::load_real_winhttp();
            let static_load = !reserved.is_null();
            if !(static_load && early_init::hook_entry_point(start_at_entry)) {
                spawn_init_thread();
            }
        }
    }
    TRUE
}
