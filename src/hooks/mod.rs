pub mod lockstep;
pub mod plan_host;
pub mod planning;
pub mod players_net;
pub mod players_ui;
pub mod players_view;
pub mod save_hooks;
pub mod settings_page;
pub mod skill_points;
pub mod steam_lobby;
pub mod transport;
pub mod ui;

use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};

use minhook::MinHook;

/// One function-entry hook of a group: `(rva, detour, slot for the original, name)`.
pub type HookDef<'a> = (usize, *mut c_void, &'a AtomicUsize, &'a str);

/// Create every hook of a group (not enabled yet), storing each original in its slot. All or
/// nothing: when one fails, the ones already created are removed again and their slots cleared,
/// so `enable_all_hooks` never switches on half a group (review finding 4: a group whose hooks
/// work only together, such as the cursor projection and the text pass that draws for it).
pub unsafe fn create_group(hooks: &[HookDef<'_>]) -> Result<usize, String> {
    for (i, &(rva, detour, slot, name)) in hooks.iter().enumerate() {
        let target = unsafe { crate::game::ptr_at::<c_void>(rva) };
        match unsafe { MinHook::create_hook(target, detour) } {
            Ok(orig) => slot.store(orig as usize, Ordering::SeqCst),
            Err(e) => {
                for &(done_rva, _, done_slot, done_name) in hooks[..i].iter().rev() {
                    let t = unsafe { crate::game::ptr_at::<c_void>(done_rva) };
                    if let Err(r) = unsafe { MinHook::remove_hook(t) } {
                        crate::mod_log!("WARN: could not remove the {done_name} hook again: {r:?}");
                    }
                    done_slot.store(0, Ordering::SeqCst);
                }
                return Err(format!("{name} hook: {e:?}"));
            }
        }
    }
    Ok(hooks.len())
}

pub unsafe fn install_all() -> Result<usize, String> {
    // Phase A: create ALL hooks and populate every ORIG_* trampoline BEFORE enabling any detour
    // (eliminates any startup race where one hook triggers another before its trampoline is stored).
    let mut total = 0usize;
    total += unsafe { steam_lobby::install()? };
    total += unsafe { planning::install()? };
    total += unsafe { lockstep::install()? };
    total += unsafe { plan_host::install()? };
    total += unsafe { transport::install()? };
    // Per-player co-op saves: without them co-op still works, with the saves of v0.1.2.
    match unsafe { save_hooks::install() } {
        Ok(n) => total += n,
        Err(e) => crate::mod_log!("Co-op save hooks not installed ({e}); co-op saves keep one guest record as before."),
    }
    // The Mods page is not needed for co-op: if its hooks can't be made, co-op still installs.
    match unsafe { settings_page::install() } {
        Ok(n) => total += n,
        Err(e) => crate::mod_log!("Mods page hooks not installed ({e}); no MODS tab in Settings."),
    }

    // Names, colours and cursors per player are cosmetic: co-op still installs without them.
    match unsafe { players_ui::install() } {
        Ok(n) => total += n,
        Err(e) => crate::mod_log!("Player cursor/name hooks not installed ({e}); vanilla's partner cursor and names stay."),
    }
    match unsafe { players_view::install() } {
        Ok(n) => total += n,
        Err(e) => crate::mod_log!("Player colour hooks not installed ({e}); pings, the Ownership View and the stats panel keep vanilla's two colours."),
    }

    // Phase B: atomically enable all hooks at once.
    unsafe {
        minhook::MinHook::enable_all_hooks()
            .map_err(|e| format!("enable_all_hooks: {e:?}"))?;
    }

    // Phase C: the skill-point split (a jump inside a function, not a MinHook entry hook). Only
    // once every hook is on, so a vanilla peer is always recognised before it can matter. Without
    // it co-op still works, with vanilla's half each.
    match unsafe { skill_points::install() } {
        Ok(true) => total += 1,
        Ok(false) => {}
        Err(e) => crate::mod_log!("Skill-point split not patched ({e}); SP stay vanilla (half each)."),
    }
    Ok(total)
}
