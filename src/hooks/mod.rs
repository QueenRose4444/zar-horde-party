pub mod lockstep;
pub mod plan_host;
pub mod planning;
pub mod settings_page;
pub mod steam_lobby;
pub mod transport;
pub mod ui;

pub unsafe fn install_all() -> Result<usize, String> {
    // Phase A: create ALL hooks and populate every ORIG_* trampoline BEFORE enabling any detour
    // (eliminates any startup race where one hook triggers another before its trampoline is stored).
    let mut total = 0usize;
    total += unsafe { steam_lobby::install()? };
    total += unsafe { planning::install()? };
    total += unsafe { lockstep::install()? };
    total += unsafe { plan_host::install()? };
    total += unsafe { transport::install()? };
    // The Mods page is not needed for co-op: if its hooks can't be made, co-op still installs.
    match unsafe { settings_page::install() } {
        Ok(n) => total += n,
        Err(e) => crate::mod_log!("Mods page hooks not installed ({e}); no MODS tab in Settings."),
    }

    // Phase B: atomically enable all hooks at once.
    unsafe {
        minhook::MinHook::enable_all_hooks()
            .map_err(|e| format!("enable_all_hooks: {e:?}"))?;
    }
    Ok(total)
}
