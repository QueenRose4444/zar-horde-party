pub mod config;
pub mod game;
pub mod hooks;
pub mod logger;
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

fn get_exe_dir() -> PathBuf {
    let mut buf = [0u16; 1024];
    let len = unsafe { GetModuleFileNameW(std::ptr::null_mut(), buf.as_mut_ptr(), buf.len() as u32) }
        as usize;
    if len == 0 {
        return PathBuf::from(".");
    }
    let s = String::from_utf16_lossy(&buf[..len]);
    PathBuf::from(s)
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."))
}

unsafe extern "system" fn init_thread(_param: *mut c_void) -> u32 {
    let t0 = unsafe { GetTickCount64() };
    let game_dir = get_exe_dir();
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
        "Config: max_players={}, money_mode={:?}, extra_player_bonus={:.2}, money_mult={:.2}, ownership={:?}",
        cfg.max_players,
        cfg.money_mode,
        cfg.extra_player_bonus,
        cfg.money_multiplier,
        cfg.ownership_mode
    );

    state::init(cfg, game_dir);

    // Verify executable prologue signatures before installing hooks.
    let mut all_ok = true;
    for spec in game::HOOK_SPECS {
        let ok = unsafe { game::verify_prologue(spec) };
        if !ok {
            mod_log!(
                "WARN: prologue mismatch for {} at RVA 0x{:x} (game update?)",
                spec.name,
                spec.rva
            );
            all_ok = false;
        }
    }
    if all_ok {
        mod_log!("All {} binary prologue signatures verified OK.", game::HOOK_SPECS.len());
    }

    match unsafe { hooks::install_all() } {
        Ok(count) => {
            let dt = unsafe { GetTickCount64() }.saturating_sub(t0);
            mod_log!("Installed {count} hooks cleanly in {dt} ms.");
        }
        Err(e) => {
            mod_log!("ERROR installing hooks: {e}");
        }
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllMain(
    hinst: HMODULE,
    reason: u32,
    _reserved: *mut c_void,
) -> BOOL {
    if reason == DLL_PROCESS_ATTACH {
        unsafe {
            DisableThreadLibraryCalls(hinst);
            proxy::load_real_winhttp();
            CreateThread(
                std::ptr::null(),
                0,
                Some(init_thread),
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
            );
        }
    }
    TRUE
}
