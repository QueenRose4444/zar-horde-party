//! N-Player Deterministic Battle Lockstep & Per-Player Battle Ability Stock Hooks.
//!
//! Verified mechanisms:
//! - `CmdEntry.side` (`+0x08`, u32) holds canonical `player_id` (`0..N-1`) identically on every machine
//!   so battle command sorting (`sub_14003d0b0`) is 100% deterministic across all N players.
//! - `lockstep_runnable_ticks` advances only up to `min(local_sealed, min_remote_sealed)` and honors
//!   per-player `menu_unpaused_tick[0..N-1]`.
//! - `swap_partner_stock` + `apply_battle_cmd` + `tick_cooldowns` swap `PlayerStock[player_id]`
//!   (`0x98` loadout + `0x184` cooldowns) cleanly for all N players with zero in-body code caves!

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use minhook::MinHook;

use crate::config::MAX_SUPPORTED_PLAYERS;
use crate::game::{self, rva, CmdEntry, OdinDynArray, OdinSlice, PlayerStockSnapshot};
use crate::mod_log;
use crate::state;

type FnLockstepPushRem = unsafe extern "C" fn(i64, i32, *const OdinSlice<u8>, *mut c_void);
type FnLockstepPushLoc = unsafe extern "C" fn(u8, *const OdinSlice<u8>, i64, *mut c_void) -> u64;
type FnLockstepRemHash = unsafe extern "C" fn(i64, u64, *mut c_void);
type FnSwapPartnerStk = unsafe extern "C" fn();
type FnApplyBattleCmd = unsafe extern "C" fn(*mut c_void, *mut c_void);
type FnTickCooldowns = unsafe extern "C" fn(*mut c_void);

static ORIG_LOCKSTEP_RUNNABLE: AtomicUsize = AtomicUsize::new(0);
static ORIG_LOCKSTEP_PUSH_REM: AtomicUsize = AtomicUsize::new(0);
static ORIG_LOCKSTEP_PUSH_LOC: AtomicUsize = AtomicUsize::new(0);
static ORIG_LOCKSTEP_REM_HASH: AtomicUsize = AtomicUsize::new(0);
static ORIG_SWAP_PARTNER_STK: AtomicUsize = AtomicUsize::new(0);
static ORIG_APPLY_BATTLE_CMD: AtomicUsize = AtomicUsize::new(0);
static ORIG_TICK_COOLDOWNS: AtomicUsize = AtomicUsize::new(0);

static IN_MULTI_COOLDOWN_LOOP: AtomicBool = AtomicBool::new(false);

/// Detour for `sub_140427aa0` (`lockstep_runnable_ticks`).
unsafe extern "C" fn detour_lockstep_runnable() -> i64 {
    let in_battle = unsafe { *game::ptr_at::<u8>(rva::COOP_IN_BATTLE) };
    if in_battle == 0 {
        return i64::MAX;
    }

    let sealed_local = unsafe { *game::ptr_at::<i64>(rva::LOCKSTEP_SEALED_LOCAL) };
    let battle_tick = unsafe { *game::ptr_at::<i64>(rva::COOP_TICK) };
    let resume_tick = unsafe { *game::ptr_at::<i64>(rva::COOP_RESUME_TICK) };
    let half_tick = unsafe { *game::ptr_at::<u8>(rva::SIM_HALF_TICK) };

    let st = state::lock();
    let min_rem = st.min_remote_sealed_tick();
    let mut limit = if min_rem < sealed_local {
        min_rem
    } else {
        sealed_local
    };

    // Walk queued battle commands to respect Pause (`payload[0] == 1`) and MenuPause (`payload[0] == 2`).
    let queue = unsafe { &*game::ptr_at::<OdinDynArray<CmdEntry>>(rva::LOCKSTEP_CMD_QUEUE) };
    if !queue.data.is_null() && queue.len > 0 {
        let entries = unsafe { std::slice::from_raw_parts(queue.data, queue.len as usize) };
        for e in entries {
            if e.tick > limit || e.payload_len == 0 || e.payload_ptr.is_null() {
                continue;
            }
            let first = unsafe { *e.payload_ptr };
            if first == 1 {
                if e.tick < resume_tick {
                    limit = e.tick;
                }
            } else if first == 2 {
                let pid = (e.side as usize).min(MAX_SUPPORTED_PLAYERS - 1);
                let unpaused = st.peers[pid].menu_unpaused_tick;
                if e.tick < unpaused {
                    limit = e.tick;
                }
            }
        }
    }
    drop(st);

    let steps = (limit - battle_tick) * 2 - 1 + i64::from(half_tick == 0);
    steps.max(0)
}

/// Detour for `sub_1400a8440` (`lockstep_push_remote_cmd`).
/// Enforces per-player `expected_seq[sender_id]` and stamps `CmdEntry.side = sender_id`.
unsafe extern "C" fn detour_lockstep_push_rem(
    tick: i64,
    seq: i32,
    payload: *const OdinSlice<u8>,
    ctx: *mut c_void,
) {
    let (sender_id, expected_seq, peer_sealed) = {
        let st = state::lock();
        let sid = st.current_msg_sender;
        let idx = (sid as usize).min(MAX_SUPPORTED_PLAYERS - 1);
        (sid, st.peers[idx].expected_seq, st.peers[idx].sealed_tick)
    };

    if tick <= peer_sealed || seq != expected_seq {
        mod_log!(
            "WARN: out-of-order battle cmd from player {sender_id}: tick={tick} (sealed={peer_sealed}), seq={seq} (expected={expected_seq})"
        );
        unsafe { *game::ptr_at::<u8>(rva::LOCKSTEP_DESYNC) = 1 };
        return;
    }

    // Temporarily align vanilla's single remote seq/sealed fields so vanilla appends the CmdEntry cleanly.
    let saved_sealed_rem = unsafe { *game::ptr_at::<i64>(rva::LOCKSTEP_SEALED_REMOTE) };
    let saved_exp_seq = unsafe { *game::ptr_at::<i32>(rva::LOCKSTEP_EXP_REM_SEQ) };
    unsafe {
        *game::ptr_at::<i64>(rva::LOCKSTEP_SEALED_REMOTE) = peer_sealed;
        *game::ptr_at::<i32>(rva::LOCKSTEP_EXP_REM_SEQ) = expected_seq;
    }

    let orig: FnLockstepPushRem =
        unsafe { std::mem::transmute(ORIG_LOCKSTEP_PUSH_REM.load(Ordering::Relaxed)) };
    unsafe { orig(tick, seq, payload, ctx) };

    // Restore vanilla's aggregate remote sealed tick & bump this sender's expected_seq.
    let min_sealed = {
        let mut st = state::lock();
        let idx = (sender_id as usize).min(MAX_SUPPORTED_PLAYERS - 1);
        st.peers[idx].expected_seq = expected_seq + 1;
        // Track MenuPause (`payload[0] == 2`) per player!
        if !payload.is_null() {
            let bytes = unsafe { (*payload).as_slice() };
            if bytes.first().copied() == Some(2) {
                st.peers[idx].menu_paused = true;
            }
        }
        st.min_remote_sealed_tick()
    };

    unsafe {
        *game::ptr_at::<i64>(rva::LOCKSTEP_SEALED_REMOTE) =
            if min_sealed >= 0 { min_sealed } else { saved_sealed_rem };
        *game::ptr_at::<i32>(rva::LOCKSTEP_EXP_REM_SEQ) = saved_exp_seq;

        // Stamp canonical `player_id` onto the newly appended CmdEntry.
        let queue = &mut *game::ptr_at::<OdinDynArray<CmdEntry>>(rva::LOCKSTEP_CMD_QUEUE);
        if !queue.data.is_null() && queue.len > 0 {
            let last = &mut *queue.data.add((queue.len - 1) as usize);
            last.side = sender_id as u32;
        }
    }
}

/// Detour for `sub_140413ad0` (`lockstep_push_local_cmd`).
/// Stamps canonical `my_player_id` onto local `CmdEntry.side`.
unsafe extern "C" fn detour_lockstep_push_loc(
    flag: u8,
    payload: *const OdinSlice<u8>,
    delay: i64,
    ctx: *mut c_void,
) -> u64 {
    let orig: FnLockstepPushLoc =
        unsafe { std::mem::transmute(ORIG_LOCKSTEP_PUSH_LOC.load(Ordering::Relaxed)) };
    let tick = unsafe { orig(flag, payload, delay, ctx) };

    let is_host = unsafe { *game::ptr_at::<u8>(rva::COOP_SIDE) == 0 };
    let my_id = {
        let st = state::lock();
        if is_host { 0 } else { st.my_player_id.max(1) }
    };

    unsafe {
        let queue = &mut *game::ptr_at::<OdinDynArray<CmdEntry>>(rva::LOCKSTEP_CMD_QUEUE);
        if !queue.data.is_null() && queue.len > 0 {
            let last = &mut *queue.data.add((queue.len - 1) as usize);
            last.side = my_id as u32;
        }
    }
    tick
}

/// Detour for `sub_1400e31f0` (`lockstep_push_remote_hash`).
/// Checks hashes from ALL remote peers rather than mixing them into a single stream.
unsafe extern "C" fn detour_lockstep_rem_hash(tick: i64, hash: u64, ctx: *mut c_void) {
    let sender_id = {
        let mut st = state::lock();
        let sid = st.current_msg_sender;
        st.remote_hashes.insert((tick, sid), hash);
        sid
    };

    // Only forward Guest 1 (or Host on Guest) to vanilla's linear hash queue to avoid duplicate-tick confusion,
    // while checking all other peers directly against local_hashes!
    let is_host = unsafe { *game::ptr_at::<u8>(rva::COOP_SIDE) == 0 };
    if (!is_host && sender_id == 0) || (is_host && sender_id == 1) {
        let orig: FnLockstepRemHash =
            unsafe { std::mem::transmute(ORIG_LOCKSTEP_REM_HASH.load(Ordering::Relaxed)) };
        unsafe { orig(tick, hash, ctx) };
        return;
    }

    // Cross-check extra peer's hash against vanilla's local_hashes array!
    let loc = unsafe { &*game::ptr_at::<OdinDynArray<(i64, u64)>>(rva::LOCKSTEP_LOC_HASHES) };
    if !loc.data.is_null() && loc.len > 0 {
        let items = unsafe { std::slice::from_raw_parts(loc.data, loc.len as usize) };
        for &(ltick, lhash) in items {
            if ltick == tick && lhash != hash {
                mod_log!(
                    "DESYNC detected with player {sender_id} at tick {tick}: local={lhash:#018x}, remote={hash:#018x}"
                );
                unsafe { *game::ptr_at::<u8>(rva::LOCKSTEP_DESYNC) = 1 };
                break;
            }
        }
    }
}

/// Rust handler called by our asm wrapper on `sub_140385aa0` (`swap_partner_stock`).
#[unsafe(no_mangle)]
extern "C" fn zar_on_swap_partner_stock(ret_addr: usize) {
    let rel = ret_addr.saturating_sub(game::base());

    match rel {
        // Battle start: initialize all remote players' stocks cleanly (let vanilla init its own first).
        rva::RET_BATTLE_START_SWAP_IN => {
            let orig: FnSwapPartnerStk =
                unsafe { std::mem::transmute(ORIG_SWAP_PARTNER_STK.load(Ordering::Relaxed)) };
            unsafe { orig() };
        }
        rva::RET_BATTLE_START_SWAP_OUT => {
            let orig: FnSwapPartnerStk =
                unsafe { std::mem::transmute(ORIG_SWAP_PARTNER_STK.load(Ordering::Relaxed)) };
            unsafe { orig() };
            // Capture vanilla's freshly initialized partner cooldown template (`0x184` bytes)
            // and apply it to every remote player slot (preserving each player's synced `loadout`!).
            let template = unsafe { PlayerStockSnapshot::capture_vanilla_partner() };
            let is_host = unsafe { *game::ptr_at::<u8>(rva::COOP_SIDE) == 0 };
            let mut st = state::lock();
            let my_id = if is_host { 0 } else { st.my_player_id.max(1) };
            for p in &mut st.peers {
                if p.active && p.player_id != my_id {
                    p.stock.cooldowns = template.cooldowns;
                    if !p.stock.initialized {
                        p.stock.loadout = template.loadout;
                        p.stock.initialized = true;
                    }
                }
            }
        }

        // Per-tick partner cooldown update (`0x421222` / `0x42122c`):
        // Skip vanilla's single-partner swap; our `detour_tick_cooldowns` loops over ALL remote players!
        rva::RET_TICK_CD_SWAP_IN => {
            let mut st = state::lock();
            st.in_tick_cooldowns_swap = true;
        }
        rva::RET_TICK_CD_SWAP_OUT => {
            let mut st = state::lock();
            st.in_tick_cooldowns_swap = false;
        }

        // Remote battle Cmd execution (`0x421888` / `0x42189f`):
        // Handled cleanly inside `zar_on_apply_battle_cmd` using exact `cmd.side` (`RBX + 8`)!
        rva::RET_CMD_EXEC_SWAP_IN | rva::RET_CMD_EXEC_SWAP_OUT => {}

        // Any other caller falls back to original vanilla swap.
        _ => {
            let orig: FnSwapPartnerStk =
                unsafe { std::mem::transmute(ORIG_SWAP_PARTNER_STK.load(Ordering::Relaxed)) };
            unsafe { orig() };
        }
    }
}

// Naked asm entry for `swap_partner_stock` passing the return address in `RCX`.
#[cfg(target_arch = "x86_64")]
core::arch::global_asm!(
    ".globl zar_detour_swap_partner_stk",
    "zar_detour_swap_partner_stk:",
    "mov rcx, [rsp]",
    "sub rsp, 40",
    "call zar_on_swap_partner_stock",
    "add rsp, 40",
    "ret",
);

unsafe extern "C" {
    fn zar_detour_swap_partner_stk();
}

/// Detour for `sub_1401c6870` (`tick_cooldowns`).
/// When invoked inside the battle tick's partner cooldown slot, ticks ALL active remote players' stocks!
unsafe extern "C" fn detour_tick_cooldowns(ctx: *mut c_void) {
    let orig: FnTickCooldowns =
        unsafe { std::mem::transmute(ORIG_TICK_COOLDOWNS.load(Ordering::Relaxed)) };

    let in_partner_tick = {
        let st = state::lock();
        st.in_tick_cooldowns_swap
    };

    if !in_partner_tick || IN_MULTI_COOLDOWN_LOOP.swap(true, Ordering::SeqCst) {
        unsafe { orig(ctx) };
        return;
    }

    let is_host = unsafe { *game::ptr_at::<u8>(rva::COOP_SIDE) == 0 };
    let remote_pids: Vec<u8> = {
        let st = state::lock();
        let my_id = if is_host { 0 } else { st.my_player_id.max(1) };
        st.peers
            .iter()
            .filter(|p| p.active && p.player_id != my_id)
            .map(|p| p.player_id)
            .collect()
    };

    for pid in remote_pids {
        let mut stock = {
            let st = state::lock();
            st.peers[pid as usize].stock
        };
        unsafe {
            stock.swap_with_local();
            orig(ctx);
            stock.swap_with_local();
        }
        let mut st = state::lock();
        st.peers[pid as usize].stock = stock;
    }

    IN_MULTI_COOLDOWN_LOOP.store(false, Ordering::SeqCst);
}

/// Rust handler called by our asm wrapper on `sub_1402388e0` (`apply_battle_cmd`).
/// Receives `(cmd: *mut c_void, ctx: *mut c_void, ret_addr: usize, rbx_cmd_entry: usize)`.
#[unsafe(no_mangle)]
extern "C" fn zar_on_apply_battle_cmd(
    cmd: *mut c_void,
    ctx: *mut c_void,
    ret_addr: usize,
    rbx_cmd_entry: usize,
) {
    let orig: FnApplyBattleCmd =
        unsafe { std::mem::transmute(ORIG_APPLY_BATTLE_CMD.load(Ordering::Relaxed)) };
    let rel = ret_addr.saturating_sub(game::base());

    if (rel == rva::RET_CMD_LOCAL_APPLY || rel == rva::RET_CMD_REMOTE_APPLY) && rbx_cmd_entry != 0 {
        let cmd_pid = unsafe { *((rbx_cmd_entry + 8) as *const u8) };
        let is_host = unsafe { *game::ptr_at::<u8>(rva::COOP_SIDE) == 0 };
        let my_id = {
            let st = state::lock();
            if is_host { 0 } else { st.my_player_id.max(1) }
        };

        if cmd_pid != my_id && (cmd_pid as usize) < MAX_SUPPORTED_PLAYERS {
            let mut stock = {
                let st = state::lock();
                st.peers[cmd_pid as usize].stock
            };
            unsafe {
                stock.swap_with_local();
                orig(cmd, ctx);
                stock.swap_with_local();
            }
            let mut st = state::lock();
            st.peers[cmd_pid as usize].stock = stock;
            return;
        }
    }

    unsafe { orig(cmd, ctx) };
}

// Naked asm entry for `apply_battle_cmd(rcx=cmd, rdx=ctx)` capturing `[rsp]` (ret_addr) and `rbx` (`CmdEntry*`).
#[cfg(target_arch = "x86_64")]
core::arch::global_asm!(
    ".globl zar_detour_apply_battle_cmd",
    "zar_detour_apply_battle_cmd:",
    "mov r8, [rsp]",
    "mov r9, rbx",
    "sub rsp, 40",
    "call zar_on_apply_battle_cmd",
    "add rsp, 40",
    "ret",
);

unsafe extern "C" {
    fn zar_detour_apply_battle_cmd();
}

pub unsafe fn install() -> Result<usize, String> {
    let pairs: &[(&str, usize, *mut c_void, &AtomicUsize)] = &[
        (
            "lockstep_runnable",
            rva::FN_LOCKSTEP_RUNNABLE,
            detour_lockstep_runnable as *mut c_void,
            &ORIG_LOCKSTEP_RUNNABLE,
        ),
        (
            "lockstep_push_rem",
            rva::FN_LOCKSTEP_PUSH_REM,
            detour_lockstep_push_rem as *mut c_void,
            &ORIG_LOCKSTEP_PUSH_REM,
        ),
        (
            "lockstep_push_loc",
            rva::FN_LOCKSTEP_PUSH_LOC,
            detour_lockstep_push_loc as *mut c_void,
            &ORIG_LOCKSTEP_PUSH_LOC,
        ),
        (
            "lockstep_rem_hash",
            rva::FN_LOCKSTEP_REM_HASH,
            detour_lockstep_rem_hash as *mut c_void,
            &ORIG_LOCKSTEP_REM_HASH,
        ),
        (
            "swap_partner_stk",
            rva::FN_SWAP_PARTNER_STK,
            zar_detour_swap_partner_stk as *mut c_void,
            &ORIG_SWAP_PARTNER_STK,
        ),
        (
            "apply_battle_cmd",
            rva::FN_APPLY_BATTLE_CMD,
            zar_detour_apply_battle_cmd as *mut c_void,
            &ORIG_APPLY_BATTLE_CMD,
        ),
        (
            "tick_cooldowns",
            rva::FN_TICK_COOLDOWNS,
            detour_tick_cooldowns as *mut c_void,
            &ORIG_TICK_COOLDOWNS,
        ),
    ];

    for &(name, fn_rva, detour, slot) in pairs {
        let target = unsafe { game::ptr_at::<c_void>(fn_rva) };
        let orig = unsafe {
            MinHook::create_hook(target, detour).map_err(|e| format!("{name} hook: {e:?}"))?
        };
        slot.store(orig as usize, Ordering::SeqCst);
    }
    Ok(pairs.len())
}
