pub mod lockstep;
pub mod plan_host;
pub mod planning;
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

    // Phase B: atomically enable all hooks at once.
    unsafe {
        minhook::MinHook::enable_all_hooks()
            .map_err(|e| format!("enable_all_hooks: {e:?}"))?;
    }
    Ok(total)
}
