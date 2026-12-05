//! HUD roster name management & multi-player color support.

use crate::game::{self, rva, OdinSlice};
use crate::state;

/// Safely update `g_coop.peer_name` (`0x733f70`) to show all connected co-op players (e.g. `Ryla, Alex (3P)`),
/// saving Odin's original heap-allocated slice so `restore_hud_peer_name()` puts it back before `coop_leave` frees it!
pub unsafe fn set_hud_peer_name(display: &str) {
    let mut st = state::lock();
    let peer_name_ptr = unsafe { game::ptr_at::<OdinSlice<u8>>(rva::COOP_PEER_NAME) };
    let cur = unsafe { *peer_name_ptr };

    // Save Odin's original pointer the first time we replace it (only if not already pointing at our buffer).
    let our_ptr = st.roster_display_buf.as_ptr() as usize;
    if st.saved_vanilla_peer_name.is_none() && (cur.data as usize) != our_ptr {
        st.saved_vanilla_peer_name = Some((cur.data as usize, cur.len));
    }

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

/// Restore Odin's original `peer_name` pointer right before vanilla frees or reallocates it.
pub unsafe fn restore_hud_peer_name() {
    let mut st = state::lock();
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

/// Re-apply our formatted multi-player roster label after vanilla finishes updating `peer_name`.
pub unsafe fn reapply_hud_peer_name() {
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
