//! HUD roster name management & multi-player color support.

use crate::game::{self, rva, OdinSlice};
use crate::state;

/// Safely update `g_coop.peer_name` (`0x733f70`) to show all connected co-op players (e.g. `Ryla, Alex (3P)`),
/// saving Odin's original heap-allocated slice so `restore_hud_peer_name()` puts it back before `coop_leave` frees it!
pub unsafe fn set_hud_peer_name(display: &str) {
    // Plain vanilla 2P: vanilla owns `peer_name` and frees it itself (review finding 1).
    if state::vanilla_session() {
        return;
    }
    let mut st = state::lock();
    let peer_name_ptr = unsafe { game::ptr_at::<OdinSlice<u8>>(rva::COOP_PEER_NAME) };
    let cur = unsafe { *peer_name_ptr };

    // Save Odin's original pointer the first time we replace it (only if not already pointing at
    // one of our buffers: the roster label or a one-player name).
    if st.saved_vanilla_peer_name.is_none() && !points_at_ours(&st, cur.data) {
        st.saved_vanilla_peer_name = Some((cur.data as usize, cur.len));
    }
    st.name_override_active = false;

    st.roster_display_buf.clear();
    st.roster_display_buf.extend_from_slice(display.as_bytes());

    let new_slice = OdinSlice {
        data: st.roster_display_buf.as_mut_ptr(),
        len: st.roster_display_buf.len() as isize,
    };
    unsafe {
        *peer_name_ptr = new_slice;
    }
}

fn points_at_ours(st: &state::ModState, p: *mut u8) -> bool {
    let p = p as usize;
    p != 0 && (p == st.roster_display_buf.as_ptr() as usize || p == st.name_override_buf.as_ptr() as usize)
}

/// Point `peer_name` at one player's name while vanilla writes a text about that player only
/// ("{name} is ready", "that belongs to {name} - only they can change it", "This safe zone is
/// {name}'s"): vanilla fills `{name}` from `peer_name`, which otherwise holds the roster label
/// ("Ryla, Alex (3P)"). `end_name_override` puts the roster label back. Plain vanilla 2P: no-op.
pub unsafe fn begin_name_override(name: &str) {
    if state::vanilla_session() || name.is_empty() {
        return;
    }
    let mut st = state::lock();
    let peer_name_ptr = unsafe { game::ptr_at::<OdinSlice<u8>>(rva::COOP_PEER_NAME) };
    let cur = unsafe { *peer_name_ptr };
    if st.saved_vanilla_peer_name.is_none() && !points_at_ours(&st, cur.data) {
        st.saved_vanilla_peer_name = Some((cur.data as usize, cur.len));
    }
    st.name_override_buf = name.as_bytes().to_vec();
    let slice = OdinSlice { data: st.name_override_buf.as_mut_ptr(), len: st.name_override_buf.len() as isize };
    st.name_override_active = true;
    unsafe { *peer_name_ptr = slice };
}

/// Undo `begin_name_override`: the roster label again (or vanilla's own name when there is none).
pub unsafe fn end_name_override() {
    let has_label = {
        let mut st = state::lock();
        if !std::mem::replace(&mut st.name_override_active, false) {
            return;
        }
        !st.roster_display_buf.is_empty()
    };
    if has_label {
        unsafe { reapply_hud_peer_name() };
    } else {
        unsafe { restore_hud_peer_name() };
    }
}

/// Restore Odin's original `peer_name` pointer right before vanilla frees or reallocates it.
pub unsafe fn restore_hud_peer_name() {
    let mut st = state::lock();
    st.name_override_active = false;
    if let Some((orig_data, orig_len)) = st.saved_vanilla_peer_name.take() {
        let peer_name_ptr = unsafe { game::ptr_at::<OdinSlice<u8>>(rva::COOP_PEER_NAME) };
        unsafe {
            *peer_name_ptr = OdinSlice {
                data: orig_data as *mut u8,
                len: orig_len,
            };
        }
    }
}

/// Show `text` to the local player the way vanilla shows its co-op messages (menu status line, and
/// "told the player" in the game's co-op log). `ctx` = the Odin context the calling hook received.
pub unsafe fn tell_player(text: &str, ctx: *mut std::ffi::c_void) {
    crate::mod_log!("Told the player: {text}");
    if ctx.is_null() {
        return;
    }
    let mut bytes = text.as_bytes().to_vec();
    let slice = OdinSlice { data: bytes.as_mut_ptr(), len: bytes.len() as isize };
    type FnTell = unsafe extern "C" fn(*const OdinSlice<u8>, *mut std::ffi::c_void);
    let f: FnTell = unsafe { std::mem::transmute(game::base() + rva::FN_TELL_PLAYER) };
    // It copies the text with the context allocator before returning.
    unsafe { f(&slice, ctx) };
}

/// Re-apply our formatted multi-player roster label after vanilla finishes updating `peer_name`.
/// Not after the session ended inside the call (a Hello mismatch runs `coop_leave` from inside
/// `coop_handle_msg`), so the old label never lands in the zeroed `g_coop` (T4-7b).
pub unsafe fn reapply_hud_peer_name() {
    if unsafe { *game::ptr_at::<u8>(rva::COOP_PHASE) } == 0 || state::vanilla_session() {
        return;
    }
    let display = {
        let st = state::lock();
        if st.roster_display_buf.is_empty() {
            return;
        }
        String::from_utf8_lossy(&st.roster_display_buf).into_owned()
    };
    if !display.is_empty() {
        unsafe { set_hud_peer_name(&display) };
    }
}
