//! Planning sync, configurable N-player money scaling, multi-player Ready barrier,
//! and multi-guest wire message dispatch (`coop_handle_msg`).

use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};

use minhook::MinHook;

use crate::config::MAX_SUPPORTED_PLAYERS;
use crate::game::{self, rva, OdinSlice, PlayerStockSnapshot};
use crate::hooks::{lockstep, transport};
use crate::mod_log;
use crate::protocol::{encode_player_loadout, vanilla_msg, wrap_envelope};
use crate::state;

type FnCalcStageMoney = unsafe extern "C" fn(f32, f32, *mut c_void) -> f32;
type FnCoopHandleMsg = unsafe extern "C" fn(*const OdinSlice<u8>, *mut c_void);
type FnStageReset = unsafe extern "C" fn(*mut c_void);

static ORIG_CALC_STAGE_MONEY: AtomicUsize = AtomicUsize::new(0);
static ORIG_COOP_HANDLE_MSG: AtomicUsize = AtomicUsize::new(0);
static ORIG_STAGE_RESET: AtomicUsize = AtomicUsize::new(0);

/// Announce our current planning loadout (`0x98` bytes at `0x723510`). Guests send it right before
/// every READY (see `transport::detour_link_send`), so the host's battle table always holds the
/// loadout each guest readied with (B3). Battle stocks are never set from this message.
pub unsafe fn broadcast_local_loadout() {
    let local = unsafe { PlayerStockSnapshot::capture_local() };
    let is_host = unsafe { *game::ptr_at::<u8>(rva::COOP_SIDE) == 0 };
    let my_id = {
        let mut st = state::lock();
        let id = lockstep::local_player_id(&st);
        if (id as usize) < MAX_SUPPORTED_PLAYERS {
            st.peers[id as usize].loadout = local.loadout;
            st.peers[id as usize].loadout_known = true;
        }
        id
    };
    let pkt = wrap_envelope(my_id, 0, &encode_player_loadout(my_id, &local.loadout));
    if is_host {
        unsafe { transport::host_broadcast_raw(&pkt, None) };
    } else {
        unsafe { transport::guest_send_raw_to_host(&pkt) };
    }
}

/// Detour for `sub_1401cea90` (`calc_stage_money`).
/// Replaces vanilla's hardcoded `0.5f` 2-player split with our configurable N-player formula!
unsafe extern "C" fn detour_calc_stage_money(a0: f32, a1: f32, ctx: *mut c_void) -> f32 {
    let phase = unsafe { *game::ptr_at::<u8>(rva::COOP_PHASE) };
    let (new_a0, new_a1) = if phase == 2 {
        let st = state::lock();
        let n = st.active_player_count();
        let eff_a0 = if (a0 - 0.5).abs() < 0.01 {
            st.session_config.per_player_grant_share(n)
        } else {
            a0
        };
        let eff_a1 = if (a1 - 0.5).abs() < 0.01 {
            st.session_config.per_player_carry_share(n)
        } else {
            a1
        };
        (eff_a0, eff_a1)
    } else {
        (a0, a1)
    };

    let orig: FnCalcStageMoney =
        unsafe { std::mem::transmute(ORIG_CALC_STAGE_MONEY.load(Ordering::Relaxed)) };
    unsafe { orig(new_a0, new_a1, ctx) }
}

/// Dispatch a vanilla message received from `sender_id` directly into `coop_handle_msg`.
pub unsafe fn dispatch_vanilla_msg(sender_id: u8, payload: &mut [u8], ctx: *mut c_void) {
    if payload.is_empty() {
        return;
    }

    let is_host = unsafe { *game::ptr_at::<u8>(rva::COOP_SIDE) == 0 };
    let kind = payload[0];

    {
        let mut st = state::lock();
        st.current_msg_sender = sender_id;
    }

    match kind {
        vanilla_msg::HELLO => {
            if is_host {
                let already_connected = unsafe { *game::ptr_at::<u8>(rva::COOP_PEER_CONNECTED) != 0 };
                unsafe { broadcast_local_loadout() };
                if already_connected {
                    // Guest 2..N saying Hello: vanilla already ran initial 1-peer setup; just update roster.
                    mod_log!("Host handled Hello from extra guest slot {sender_id} (preserving existing session).");
                    unsafe { transport::host_broadcast_roster() };
                    return;
                }
            } else {
                unsafe { broadcast_local_loadout() };
            }
        }

        vanilla_msg::READY => {
            if payload.len() >= 18 {
                let ready_flag = payload[17] != 0;
                if is_host {
                    let all_ready = {
                        let mut st = state::lock();
                        if (sender_id as usize) < MAX_SUPPORTED_PLAYERS {
                            st.peers[sender_id as usize].ready = ready_flag;
                        }
                        st.all_guests_ready()
                    };
                    mod_log!(
                        "Host received Ready={ready_flag} from player {sender_id} (all_guests_ready={all_ready})"
                    );
                    unsafe { transport::host_broadcast_roster() };
                    if ready_flag && !all_ready {
                        // Still waiting on other guests to press READY: do not trip vanilla's `peer_ready = 1` yet!
                        return;
                    }
                }
            }
        }

        vanilla_msg::SEAL => {
            if payload.len() >= 17 {
                let tick = i64::from_le_bytes(payload[1..9].try_into().unwrap());
                let them_at = i64::from_le_bytes(payload[9..17].try_into().unwrap());
                let (min_sealed, min_them) = {
                    let mut st = state::lock();
                    if (sender_id as usize) < MAX_SUPPORTED_PLAYERS {
                        let p = &mut st.peers[sender_id as usize];
                        if tick > p.sealed_tick {
                            p.sealed_tick = tick;
                        }
                        if them_at > p.them_at {
                            p.them_at = them_at;
                        }
                    }
                    (st.min_remote_sealed_tick(), st.min_remote_them_at())
                };
                // Feed the minimum over all remote battle members into vanilla (it keeps a running max of
                // both fields: 0x733ec8 sealed, 0x733ed0 remote tick for the catch-up speed sub_140427b80).
                match min_sealed {
                    Some(m) if m >= 0 => payload[1..9].copy_from_slice(&m.to_le_bytes()),
                    _ => return,
                }
                if let Some(t) = min_them {
                    payload[9..17].copy_from_slice(&t.to_le_bytes());
                }
            }
        }

        vanilla_msg::BYE => {
            if is_host {
                // Every frame from this guest before the BYE was relayed and dispatched already, so
                // its sealed tick is final (B8).
                let close_sock = unsafe { transport::host_handle_departure(sender_id, "sent Bye") };
                let remaining = {
                    let st = state::lock();
                    st.peers[1..].iter().filter(|p| p.active).count()
                };
                if let Some(sock) = close_sock {
                    unsafe { transport::close_socket(sock) };
                }
                mod_log!("Host received Bye from player {sender_id}; {remaining} guest(s) still connected.");
                if remaining > 0 {
                    // Keep the session alive for the remaining players!
                    return;
                }
            }
        }

        vanilla_msg::START_BATTLE => {
            mod_log!("Battle starting (START_BATTLE received).");
        }

        vanilla_msg::RETRY_OR_CONTINUE => {
            let mut st = state::lock();
            if st.clear_ready_all() && is_host {
                st.roster_dirty = true;
            }
        }

        vanilla_msg::CURSOR => {
            if payload.len() >= 10 {
                let active = payload[1] != 0;
                let x = f32::from_le_bytes(payload[2..6].try_into().unwrap());
                let y = f32::from_le_bytes(payload[6..10].try_into().unwrap());
                let mut st = state::lock();
                if (sender_id as usize) < MAX_SUPPORTED_PLAYERS {
                    let p = &mut st.peers[sender_id as usize];
                    p.cursor_active = active;
                    p.cursor_x = x;
                    p.cursor_y = y;
                }
            }
        }

        vanilla_msg::MENU_OFF => {
            if payload.len() >= 9 {
                let tick = i64::from_le_bytes(payload[1..9].try_into().unwrap());
                let any_remote_paused = {
                    let mut st = state::lock();
                    if (sender_id as usize) < MAX_SUPPORTED_PLAYERS {
                        let p = &mut st.peers[sender_id as usize];
                        p.menu_paused = false;
                        if tick > p.menu_unpaused_tick {
                            p.menu_unpaused_tick = tick;
                        }
                    }
                    let my_id = lockstep::local_player_id(&st);
                    st.peers
                        .iter()
                        .any(|p| p.active && p.player_id != my_id && p.menu_paused)
                };
                if any_remote_paused {
                    // Vanilla keeps one shared slot for "the remote side" (1 - COOP_SIDE, B6). Another
                    // remote player is still in the menu, so keep the freeze, but still raise the slot's
                    // unpause tick (what vanilla's MENU_OFF does at 0x14033e87f): this player's own pause
                    // command, if not yet run, must not freeze anyone after they closed the menu.
                    let in_battle = unsafe { *game::ptr_at::<u8>(rva::COOP_IN_BATTLE) } != 0;
                    if in_battle {
                        let side = unsafe { *game::ptr_at::<u8>(rva::COOP_SIDE) } as usize;
                        let slot = if side == 0 { 1 } else { 0 };
                        unsafe {
                            let unp = game::ptr_at::<i64>(rva::COOP_MENU_UNPAUSED + slot * 8);
                            if *unp < tick {
                                *unp = tick;
                            }
                        }
                    }
                    return;
                }
            }
        }

        vanilla_msg::PING | vanilla_msg::MAP_WANT | vanilla_msg::MAP_ACK => {
            // Replies to these messages should only go back to the requesting guest!
            if is_host {
                {
                    let mut st = state::lock();
                    st.send_target_override = Some(sender_id);
                }
                let slice = OdinSlice {
                    data: payload.as_mut_ptr(),
                    len: payload.len() as isize,
                };
                let orig: FnCoopHandleMsg =
                    unsafe { std::mem::transmute(ORIG_COOP_HANDLE_MSG.load(Ordering::Relaxed)) };
                unsafe { orig(&slice, ctx) };
                {
                    let mut st = state::lock();
                    st.send_target_override = None;
                }
                return;
            }
        }

        vanilla_msg::PLAN => {
            // On Guest: if Host broadcast a Plan because *another* guest edited the board,
            // keep our local ack aligned if our own edits were already acked so we don't roll back cleanly.
            if !is_host && payload.len() >= 9 {
                let local_edit = unsafe { *game::ptr_at::<i32>(rva::COOP_EDIT_SEQ) };
                let pkt_ack = i32::from_le_bytes(payload[5..9].try_into().unwrap());
                if pkt_ack > local_edit {
                    payload[5..9].copy_from_slice(&local_edit.to_le_bytes());
                }
            }
        }

        _ => {}
    }

    let orig_addr = ORIG_COOP_HANDLE_MSG.load(Ordering::Acquire);
    if orig_addr == 0 {
        return;
    }
    let slice = OdinSlice {
        data: payload.as_mut_ptr(),
        len: payload.len() as isize,
    };
    let orig: FnCoopHandleMsg = unsafe { std::mem::transmute(orig_addr) };
    // Always restore Odin's own heap-allocated `peer_name` before vanilla runs (it may free it on Hello/Bye),
    // then re-apply our formatted multi-player roster label right after!
    unsafe {
        crate::hooks::ui::restore_hud_peer_name();
        orig(&slice, ctx);
        crate::hooks::ui::reapply_hud_peer_name();
    }
}

/// Detour for `sub_140398670` (co-op planning/stage reset): vanilla clears both of its ready bytes
/// here (0x140398685); clear the per-guest READY flags too, so a READY from an earlier round never
/// starts the next battle (T2-07).
unsafe extern "C" fn detour_stage_reset(ctx: *mut c_void) {
    let orig: FnStageReset = unsafe { std::mem::transmute(ORIG_STAGE_RESET.load(Ordering::Relaxed)) };
    unsafe { orig(ctx) };
    let is_host = unsafe { *game::ptr_at::<u8>(rva::COOP_SIDE) == 0 };
    let mut st = state::lock();
    if st.clear_ready_all() {
        if is_host {
            st.roster_dirty = true;
        }
        mod_log!("Stage reset: READY flags cleared.");
    }
}

/// Detour for `sub_14033e2e0` (`coop_handle_msg`): catches any direct/loopback invocations.
unsafe extern "C" fn detour_coop_handle_msg(slice: *const OdinSlice<u8>, ctx: *mut c_void) {
    let orig_addr = ORIG_COOP_HANDLE_MSG.load(Ordering::Acquire);
    if orig_addr == 0 {
        return;
    }
    let orig: FnCoopHandleMsg = unsafe { std::mem::transmute(orig_addr) };
    unsafe {
        crate::hooks::ui::restore_hud_peer_name();
        orig(slice, ctx);
        crate::hooks::ui::reapply_hud_peer_name();
    }
}

pub unsafe fn install() -> Result<usize, String> {
    let t_money = unsafe { game::ptr_at::<c_void>(rva::FN_CALC_STAGE_MONEY) };
    let orig_m = unsafe {
        MinHook::create_hook(t_money, detour_calc_stage_money as *mut c_void)
            .map_err(|e| format!("calc_stage_money hook: {e:?}"))?
    };
    ORIG_CALC_STAGE_MONEY.store(orig_m as usize, Ordering::SeqCst);

    let t_msg = unsafe { game::ptr_at::<c_void>(rva::FN_COOP_HANDLE_MSG) };
    let orig_msg = unsafe {
        MinHook::create_hook(t_msg, detour_coop_handle_msg as *mut c_void)
            .map_err(|e| format!("coop_handle_msg hook: {e:?}"))?
    };
    ORIG_COOP_HANDLE_MSG.store(orig_msg as usize, Ordering::SeqCst);

    let t_reset = unsafe { game::ptr_at::<c_void>(rva::FN_STAGE_RESET) };
    let orig_reset = unsafe {
        MinHook::create_hook(t_reset, detour_stage_reset as *mut c_void)
            .map_err(|e| format!("stage_reset hook: {e:?}"))?
    };
    ORIG_STAGE_RESET.store(orig_reset as usize, Ordering::SeqCst);

    Ok(3)
}
