//! N-Player Deterministic Battle Lockstep & Per-Player Battle Ability Stock Hooks.
//!
//! - `CmdEntry` byte `+8` keeps vanilla's machine-relative side (local = `COOP_SIDE`, remote =
//!   `1 - COOP_SIDE`), which is what vanilla compares; byte `+9` holds the canonical player id. The sort
//!   comparator orders by `(+9, seq)`, so execution order is identical on every machine (B6/B7).
//! - `lockstep_runnable` advances only up to `min(local_sealed, min_remote_sealed)` over the battle
//!   members, and holds at pause / menu-pause ticks like vanilla's `CMOVG` (B10).
//! - Every machine resets per-peer lockstep counters inside vanilla's own lockstep reset (B1).
//! - Battle stocks: every machine builds every player's starting stock from the host's battle table
//!   with the ported charge formula (B2/B3/B4); remote commands and cooldown ticks swap that player's
//!   stock into the local slot (`swap_partner_stock`, `apply_battle_cmd`, `tick_cooldowns`).
//! - The battle hash is computed over the canonical stocks of all members in player-id order (B5) and
//!   checked against every remote player (B11/B12).

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use minhook::MinHook;

use crate::charges::{self, CHARGE_BYTES};
use crate::config::MAX_SUPPORTED_PLAYERS;
use crate::game::{self, rva, CmdEntry, OdinDynArray, OdinSlice, PlayerStockSnapshot, LOADOUT_BYTES};
use crate::hashbook::Mismatch;
use crate::mod_log;
use crate::state::{self, ModState};

type FnLockstepPushRem = unsafe extern "C" fn(i64, i32, *const OdinSlice<u8>, *mut c_void);
type FnLockstepPushLoc = unsafe extern "C" fn(u8, *const OdinSlice<u8>, i64, *mut c_void) -> u64;
type FnLockstepRemHash = unsafe extern "C" fn(i64, u64, *mut c_void);
type FnSwapPartnerStk = unsafe extern "C" fn();
type FnApplyBattleCmd = unsafe extern "C" fn(*mut c_void, *mut c_void);
/// `sub_1401c6870` takes no arguments (Track 1 T1-6); the mod never passes one.
type FnTickCooldowns = unsafe extern "C" fn();
type FnLockstepReset = unsafe extern "C" fn(*mut c_void);
type FnBattleLocalInit = unsafe extern "C" fn(*mut c_void);
type FnHashBuild = unsafe extern "C" fn(*mut u64);

static ORIG_LOCKSTEP_RUNNABLE: AtomicUsize = AtomicUsize::new(0);
static ORIG_LOCKSTEP_PUSH_REM: AtomicUsize = AtomicUsize::new(0);
static ORIG_LOCKSTEP_PUSH_LOC: AtomicUsize = AtomicUsize::new(0);
static ORIG_LOCKSTEP_REM_HASH: AtomicUsize = AtomicUsize::new(0);
static ORIG_SWAP_PARTNER_STK: AtomicUsize = AtomicUsize::new(0);
static ORIG_APPLY_BATTLE_CMD: AtomicUsize = AtomicUsize::new(0);
static ORIG_TICK_COOLDOWNS: AtomicUsize = AtomicUsize::new(0);
static ORIG_LOCKSTEP_RESET: AtomicUsize = AtomicUsize::new(0);
static ORIG_BATTLE_LOCAL_INIT: AtomicUsize = AtomicUsize::new(0);
static ORIG_HASH_BUILD: AtomicUsize = AtomicUsize::new(0);
static ORIG_CMD_LESS: AtomicUsize = AtomicUsize::new(0);

static IN_MULTI_COOLDOWN_LOOP: AtomicBool = AtomicBool::new(false);
static CHARGE_INPUTS_LOGGED: AtomicBool = AtomicBool::new(false);

/// Payload kind written over a neutralised command: the battle tick frees it and does nothing
/// (only 0 = ability, 1 = pause and 2 = menu pause act; 0x14042148b..0x140421499).
const NEUTRAL_CMD_KIND: u8 = 0xFE;

#[inline]
fn is_host() -> bool {
    unsafe { *game::ptr_at::<u8>(rva::COOP_SIDE) == 0 }
}

/// This machine's canonical player id.
#[inline]
pub fn local_player_id(st: &ModState) -> u8 {
    // AssignSlot ids are range-checked at decode; the clamp only keeps indexing safe regardless.
    if is_host() { 0 } else { st.my_player_id.clamp(1, (MAX_SUPPORTED_PLAYERS - 1) as u8) }
}

/// FNV-1a, for short log digests and the extra-player hash fold.
fn fnv1a(seed: u64, bytes: &[u8]) -> u64 {
    let mut h = seed;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;

/// Detour for `sub_140427aa0` (`lockstep_runnable_ticks`).
unsafe extern "C" fn detour_lockstep_runnable() -> i64 {
    if state::vanilla_session() {
        let orig: unsafe extern "C" fn() -> i64 =
            unsafe { std::mem::transmute(ORIG_LOCKSTEP_RUNNABLE.load(Ordering::Relaxed)) };
        return unsafe { orig() };
    }
    let in_battle = unsafe { *game::ptr_at::<u8>(rva::COOP_IN_BATTLE) };
    if in_battle == 0 {
        return i64::MAX;
    }

    let sealed_local = unsafe { *game::ptr_at::<i64>(rva::LOCKSTEP_SEALED_LOCAL) };
    let battle_tick = unsafe { *game::ptr_at::<i64>(rva::COOP_TICK) };
    let resume_tick = unsafe { *game::ptr_at::<i64>(rva::COOP_RESUME_TICK) };
    let half_tick = unsafe { *game::ptr_at::<u8>(rva::SIM_HALF_TICK) };
    let coop_side = unsafe { *game::ptr_at::<u8>(rva::COOP_SIDE) } as usize;
    // The local player's own unpause tick is kept by vanilla (pause_sync close, 0x140357d7e).
    let local_unpaused = unsafe { *game::ptr_at::<i64>(rva::COOP_MENU_UNPAUSED + coop_side.min(1) * 8) };

    let st = state::lock();
    let my_id = local_player_id(&st);
    let mut limit = match st.min_remote_sealed_tick(local_player_id(&st)) {
        Some(m) if m < sealed_local => m,
        _ => sealed_local,
    };

    // Hold at queued Pause (`payload[0] == 1`) and MenuPause (`payload[0] == 2`) ticks exactly like
    // vanilla 0x140427b2c..0x140427b3e: `limit = tick` when `tick > resume / unpaused` (CMOVG).
    let queue = unsafe { &*game::ptr_at::<OdinDynArray<CmdEntry>>(rva::LOCKSTEP_CMD_QUEUE) };
    if !queue.data.is_null() && queue.len > 0 {
        let entries = unsafe { std::slice::from_raw_parts(queue.data, queue.len as usize) };
        for e in entries {
            if e.tick > limit || e.payload_len == 0 || e.payload_ptr.is_null() {
                continue;
            }
            let first = unsafe { *e.payload_ptr };
            if first == 1 {
                if e.tick > resume_tick {
                    limit = e.tick;
                }
            } else if first == 2 {
                let pid = e.player as usize;
                let unpaused = if e.player == my_id {
                    local_unpaused
                } else if pid < MAX_SUPPORTED_PLAYERS {
                    st.peers[pid].menu_unpaused_tick
                } else {
                    i64::MAX
                };
                if e.tick > unpaused {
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
/// Enforces per-player `expected_seq[sender_id]` and stamps the canonical player id at `+9`.
unsafe extern "C" fn detour_lockstep_push_rem(
    tick: i64,
    seq: i32,
    payload: *const OdinSlice<u8>,
    ctx: *mut c_void,
) {
    if state::vanilla_session() {
        let orig: FnLockstepPushRem =
            unsafe { std::mem::transmute(ORIG_LOCKSTEP_PUSH_REM.load(Ordering::Relaxed)) };
        unsafe { orig(tick, seq, payload, ctx) };
        return;
    }
    let (sender_id, expected_seq, peer_sealed, member, left_final) = {
        let st = state::lock();
        let sid = st.current_msg_sender;
        let idx = (sid as usize).min(MAX_SUPPORTED_PLAYERS - 1);
        let p = &st.peers[idx];
        (sid, p.expected_seq, p.sealed_tick, p.battle_member, p.left_final)
    };

    if let Some(fin) = left_final {
        if tick > fin {
            // Sent after the last tick this player sealed before leaving: every machine drops it.
            mod_log!("Dropped battle cmd from departed player {sender_id} (tick={tick} > final={fin}).");
            return;
        }
    }
    if !member {
        mod_log!("Ignored battle cmd from player {sender_id}, who is not in this battle (tick={tick}).");
        return;
    }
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
    let queue_len_before = unsafe { (*game::ptr_at::<OdinDynArray<CmdEntry>>(rva::LOCKSTEP_CMD_QUEUE)).len };
    unsafe {
        *game::ptr_at::<i64>(rva::LOCKSTEP_SEALED_REMOTE) = peer_sealed;
        *game::ptr_at::<i32>(rva::LOCKSTEP_EXP_REM_SEQ) = expected_seq;
    }

    let orig: FnLockstepPushRem =
        unsafe { std::mem::transmute(ORIG_LOCKSTEP_PUSH_REM.load(Ordering::Relaxed)) };
    unsafe { orig(tick, seq, payload, ctx) };

    let min_sealed = {
        let mut st = state::lock();
        let idx = (sender_id as usize).min(MAX_SUPPORTED_PLAYERS - 1);
        st.peers[idx].expected_seq = expected_seq + 1;
        if !payload.is_null() {
            let bytes = unsafe { (*payload).as_slice() };
            if bytes.first().copied() == Some(2) {
                st.peers[idx].menu_paused = true;
            }
        }
        st.min_remote_sealed_tick(local_player_id(&st))
    };

    unsafe {
        *game::ptr_at::<i64>(rva::LOCKSTEP_SEALED_REMOTE) = match min_sealed {
            Some(m) if m >= 0 => m,
            _ => saved_sealed_rem,
        };
        *game::ptr_at::<i32>(rva::LOCKSTEP_EXP_REM_SEQ) = saved_exp_seq;

        // Stamp the canonical player id on the entry vanilla just appended (+8 stays machine-relative).
        let queue = &mut *game::ptr_at::<OdinDynArray<CmdEntry>>(rva::LOCKSTEP_CMD_QUEUE);
        if !queue.data.is_null() && queue.len > queue_len_before && queue.len > 0 {
            let last = &mut *queue.data.add((queue.len - 1) as usize);
            if last.tick == tick && last.seq == seq {
                last.player = sender_id;
            }
        }
    }
}

/// Detour for `sub_140413ad0` (`lockstep_push_local_cmd`).
/// Stamps the canonical local player id at `+9` of the appended entry.
unsafe extern "C" fn detour_lockstep_push_loc(
    flag: u8,
    payload: *const OdinSlice<u8>,
    delay: i64,
    ctx: *mut c_void,
) -> u64 {
    let queue_len_before = unsafe { (*game::ptr_at::<OdinDynArray<CmdEntry>>(rva::LOCKSTEP_CMD_QUEUE)).len };
    let orig: FnLockstepPushLoc =
        unsafe { std::mem::transmute(ORIG_LOCKSTEP_PUSH_LOC.load(Ordering::Relaxed)) };
    let tick = unsafe { orig(flag, payload, delay, ctx) };
    if state::vanilla_session() {
        return tick;
    }

    let my_id = {
        let st = state::lock();
        local_player_id(&st)
    };

    unsafe {
        let queue = &mut *game::ptr_at::<OdinDynArray<CmdEntry>>(rva::LOCKSTEP_CMD_QUEUE);
        if !queue.data.is_null() && queue.len > queue_len_before && queue.len > 0 {
            let last = &mut *queue.data.add((queue.len - 1) as usize);
            if last.tick as u64 == tick {
                last.player = my_id;
            }
        }
    }
    tick
}

/// Log a hash mismatch once per player per battle and raise vanilla's desync tick (0x733f58).
fn report_mismatches(st: &mut ModState, list: &[Mismatch]) {
    for m in list {
        let bit = 1u8 << (m.player.min(7));
        if st.desync_reported & bit == 0 {
            st.desync_reported |= bit;
            mod_log!(
                "DESYNC detected with player {} at tick {}: local={:#018x}, remote={:#018x}",
                m.player,
                m.tick,
                m.local,
                m.remote
            );
        }
        unsafe {
            let t = game::ptr_at::<i64>(rva::LOCKSTEP_DESYNC_TICK);
            if *t < 0 {
                *t = m.tick;
            }
        }
    }
}

/// The local battle hash, captured from the outgoing HASH message (`sub_140422cf0` sends it right
/// after pushing it to vanilla's local list).
pub fn record_local_hash(tick: i64, hash: u64) {
    if state::vanilla_session() {
        return;
    }
    let mut st = state::lock();
    if !st.battle_active {
        return;
    }
    let list = st.hash_book.push_local(tick, hash);
    if !list.is_empty() {
        report_mismatches(&mut st, &list);
    }
}

/// Detour for `sub_1400e31f0` (`lockstep_push_remote_hash`).
/// Checks hashes from every remote member; one of them also feeds vanilla's single-partner checker.
unsafe extern "C" fn detour_lockstep_rem_hash(tick: i64, hash: u64, ctx: *mut c_void) {
    let forward = state::vanilla_session() || {
        let mut st = state::lock();
        let sid = st.current_msg_sender;
        let idx = (sid as usize).min(MAX_SUPPORTED_PLAYERS - 1);
        if st.battle_active && st.peers[idx].battle_member {
            if let Some(m) = st.hash_book.push_remote(tick, sid, hash) {
                report_mismatches(&mut st, &[m]);
            }
        }
        st.hash_primary == Some(sid) || !st.battle_active
    };
    if forward {
        let orig: FnLockstepRemHash =
            unsafe { std::mem::transmute(ORIG_LOCKSTEP_REM_HASH.load(Ordering::Relaxed)) };
        unsafe { orig(tick, hash, ctx) };
    }
}

/// Starting stock for a remote player with `loadout`.
fn stock_from_loadout(loadout: &[u8; LOADOUT_BYTES], inp: &charges::ChargeInputs) -> PlayerStockSnapshot {
    let c = charges::compute_stock_cooldowns(loadout, inp);
    PlayerStockSnapshot { loadout: *loadout, cooldowns: c.cooldowns, initialized: true }
}

/// Battle start, right after vanilla's swap-out: set membership and every remote member's stock from
/// the battle table, identically on every machine (B2/B3/B4, B9).
unsafe fn apply_battle_start_stocks() {
    let inputs = unsafe { game::read_charge_inputs() };
    if !CHARGE_INPUTS_LOGGED.swap(true, Ordering::Relaxed) {
        let kinds: Vec<u8> = inputs.kind_table.iter().map(|k| *k as u8).collect();
        let items: Vec<u8> = inputs.item_table.iter().map(|k| *k as u8).collect();
        mod_log!(
            "Charge formula inputs: infinite={}, A={}, flat={}, kinds={:?}, items={:?}, kind_of_item={:?}, item_mult={:?}, item_flat={:?}",
            inputs.infinite,
            inputs.mult_a,
            inputs.flat_charge,
            kinds,
            items,
            inputs.kind_of_item,
            inputs.item_mult,
            inputs.item_flat_flag
        );
    }

    // Check the port against vanilla's own local computation done moments ago in sub_14027cfd0.
    let local = unsafe { PlayerStockSnapshot::capture_local() };
    let port = charges::compute_stock_cooldowns(&local.loadout, &inputs);
    let vanilla_ch = &local.cooldowns[..CHARGE_BYTES];
    if vanilla_ch == &port.cooldowns[..CHARGE_BYTES] {
        mod_log!("Charge port check: matches vanilla's local charges (digest {:016x}).", fnv1a(FNV_OFFSET, vanilla_ch));
    } else {
        let diff: Vec<usize> = (0..CHARGE_BYTES / 4)
            .filter(|k| vanilla_ch[k * 4..k * 4 + 4] != port.cooldowns[k * 4..k * 4 + 4])
            .collect();
        mod_log!("WARN: charge port differs from vanilla's local charges at kinds {diff:?}.");
    }
    if port.out_of_range_item || port.out_of_range_kind {
        mod_log!(
            "WARN: charge tables index outside the loadout/charges (item={}, kind={}).",
            port.out_of_range_item,
            port.out_of_range_kind
        );
    }

    let partner = unsafe { PlayerStockSnapshot::capture_vanilla_partner() };
    let mut st = state::lock();
    let my_id = local_player_id(&st);
    let table = st.pending_table.take();
    let mut summary = String::new();
    match table {
        Some(t) => {
            for pid in 0..MAX_SUPPORTED_PLAYERS {
                let p = &mut st.peers[pid];
                p.left_final = None;
                match t.loadout_of(pid as u8) {
                    Some(l) => {
                        p.battle_member = true;
                        if pid as u8 != my_id {
                            p.stock = stock_from_loadout(l, &inputs);
                        }
                        let ch = if pid as u8 == my_id { local.charges() } else { p.stock.charges() };
                        summary.push_str(&format!(
                            " p{pid}[loadout {:08x} charges {:08x}]",
                            fnv1a(FNV_OFFSET, l) as u32,
                            fnv1a(FNV_OFFSET, ch) as u32
                        ));
                    }
                    None => p.battle_member = false,
                }
            }
            mod_log!("Battle #{} started from the host's table; members:{summary}", t.battle_seq);
        }
        None => {
            // No table (older host mod or a loopback link): best effort, same rule on every machine
            // that also has no table. Members = connected players; loadout = last announced one.
            for pid in 0..MAX_SUPPORTED_PLAYERS {
                let p = &mut st.peers[pid];
                p.left_final = None;
                p.battle_member = p.active || pid as u8 == my_id;
                if p.battle_member && pid as u8 != my_id {
                    let l = if p.loadout_known { p.loadout } else { partner.loadout };
                    p.stock = stock_from_loadout(&l, &inputs);
                }
            }
            let members = st.battle_members();
            mod_log!("WARN: battle started without a battle table; using last known loadouts for {members:?}.");
        }
    }
    st.peers[my_id as usize].battle_member = true;
    st.battle_active = true;
    st.battle_start_in_progress = true;
    st.hash_primary = st.peers.iter().find(|p| p.battle_member && p.player_id != my_id).map(|p| p.player_id);
}

/// Rust handler called by our asm wrapper on `sub_140385aa0` (`swap_partner_stock`).
#[unsafe(no_mangle)]
extern "C" fn zar_on_swap_partner_stock(ret_addr: usize) {
    let rel = ret_addr.saturating_sub(game::base());
    let orig: FnSwapPartnerStk =
        unsafe { std::mem::transmute(ORIG_SWAP_PARTNER_STK.load(Ordering::Relaxed)) };
    if state::vanilla_session() {
        unsafe { orig() };
        return;
    }

    match rel {
        // Battle start: vanilla computes its single partner inline between the two swaps; keep that,
        // then build every remote member's stock from the battle table.
        rva::RET_BATTLE_START_SWAP_IN => unsafe { orig() },
        rva::RET_BATTLE_START_SWAP_OUT => unsafe {
            orig();
            let coop = *game::ptr_at::<u8>(rva::COOP_PHASE) == 2;
            if coop {
                apply_battle_start_stocks();
            }
        },

        // Per-tick partner cooldown update (`0x421222` / `0x42122c`):
        // Skip vanilla's single-partner swap; `detour_tick_cooldowns` loops over every remote member.
        rva::RET_TICK_CD_SWAP_IN => {
            let mut st = state::lock();
            st.in_tick_cooldowns_swap = true;
        }
        rva::RET_TICK_CD_SWAP_OUT => {
            let mut st = state::lock();
            st.in_tick_cooldowns_swap = false;
        }

        // Remote battle Cmd execution (`0x421888` / `0x42189f`):
        // Handled inside `zar_on_apply_battle_cmd` using the player id at `RBX + 9`.
        rva::RET_CMD_EXEC_SWAP_IN | rva::RET_CMD_EXEC_SWAP_OUT => {}

        // Any other caller falls back to original vanilla swap.
        _ => unsafe { orig() },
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
/// When invoked inside the battle tick's partner cooldown slot, ticks every remote member's stock.
unsafe extern "C" fn detour_tick_cooldowns() {
    let orig: FnTickCooldowns =
        unsafe { std::mem::transmute(ORIG_TICK_COOLDOWNS.load(Ordering::Relaxed)) };

    if state::vanilla_session() {
        unsafe { orig() };
        return;
    }
    let (in_partner_tick, remotes, n) = {
        let st = state::lock();
        let (r, n) = st.remote_members(local_player_id(&st));
        (st.in_tick_cooldowns_swap && st.battle_active, r, n)
    };

    if !in_partner_tick || IN_MULTI_COOLDOWN_LOOP.swap(true, Ordering::SeqCst) {
        unsafe { orig() };
        return;
    }

    for &pid in &remotes[..n] {
        let mut stock = {
            let st = state::lock();
            st.peers[pid as usize].stock
        };
        unsafe {
            stock.swap_with_local();
            orig();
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

    if (rel == rva::RET_CMD_LOCAL_APPLY || rel == rva::RET_CMD_REMOTE_APPLY)
        && rbx_cmd_entry != 0
        && !state::vanilla_session()
    {
        // RBX = the batch entry being executed (0x14042146f); +9 = canonical player id.
        let cmd_pid = unsafe { *((rbx_cmd_entry + 9) as *const u8) };
        let my_id = {
            let st = state::lock();
            local_player_id(&st)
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

/// Detour for `sub_1400685e0` (vanilla lockstep reset): reset the per-peer counters on *every*
/// machine whenever vanilla resets its own (battle start, battle end, leave) (B1), and clear the
/// READY flags like vanilla clears its two ready bytes (T2-07).
unsafe extern "C" fn detour_lockstep_reset(ctx: *mut c_void) {
    let orig: FnLockstepReset =
        unsafe { std::mem::transmute(ORIG_LOCKSTEP_RESET.load(Ordering::Relaxed)) };
    unsafe { orig(ctx) };
    if state::vanilla_session() {
        return;
    }

    let host = is_host();
    let (starting, cleared, hashes) = {
        let mut st = state::lock();
        let starting = std::mem::replace(&mut st.battle_start_in_progress, false);
        // The cross-check result of the battle that is ending, before the reset clears it.
        let hashes = (!starting && st.battle_active).then(|| {
            (
                st.hash_book.matched,
                st.hash_book.unverifiable,
                st.hash_book.pending_len(),
                st.desync_reported,
            )
        });
        st.reset_battle(starting);
        if starting {
            // The battle-stall timeout (transport) counts from the battle start.
            let now = unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount64() };
            for p in &mut st.peers {
                if p.active {
                    p.last_rx_ms = now;
                }
            }
        }
        // Vanilla clears its ready bytes in the battle start (0x14036de08), not at battle end or
        // leave (the stage reset clears them too, see planning::detour_stage_reset).
        let cleared = starting && st.clear_ready_all();
        if starting {
            // The stage cash worked out for the battle start is not a new stage's money
            // (planning::money_rescale_tick).
            st.stage_cash_n = None;
        }
        if cleared && host {
            st.roster_dirty = true;
        }
        (starting, cleared, hashes)
    };
    if !starting && host {
        crate::hooks::plan_host::mark_partner_index_dirty();
    }
    mod_log!(
        "Lockstep reset ({}): per-player counters cleared{}.",
        if starting { "battle start" } else { "battle end / leave" },
        if cleared { ", READY flags cleared" } else { "" }
    );
    if let Some((matched, unverifiable, pending, desynced)) = hashes {
        mod_log!(
            "Battle hash check: {matched} remote hashes matched, {unverifiable} too old to check, \
             {pending} still waiting, desync with players mask {desynced:#04x}."
        );
    }
}

/// Rust handler behind the asm wrapper on `sub_14027cfd0` (battle init). In the co-op battle start
/// (return 0x14036e7d5) vanilla has just written the plan's single `gitem` (guest) or `item` (host)
/// set into the local loadout; put this player's own agreed loadout there first, so vanilla derives
/// local charges, the HUD and everything else from it (B4).
#[unsafe(no_mangle)]
extern "C" fn zar_on_battle_local_init(ctx: *mut c_void, ret_addr: usize) {
    let rel = ret_addr.saturating_sub(game::base());
    if rel == rva::RET_BATTLE_LOCAL_INIT
        && unsafe { *game::ptr_at::<u8>(rva::COOP_PHASE) } == 2
        && !state::vanilla_session()
    {
        let st = state::lock();
        let my_id = local_player_id(&st);
        if let Some(l) = st.pending_table.as_ref().and_then(|t| t.loadout_of(my_id)) {
            let dst = unsafe { std::slice::from_raw_parts_mut(game::ptr_at::<u8>(rva::LOCAL_LOADOUT), LOADOUT_BYTES) };
            if dst != &l[..] {
                mod_log!(
                    "Battle start: local loadout {:08x} replaced by this player's agreed loadout {:08x}.",
                    fnv1a(FNV_OFFSET, dst) as u32,
                    fnv1a(FNV_OFFSET, l) as u32
                );
                dst.copy_from_slice(l);
            }
        }
    }
    let orig: FnBattleLocalInit =
        unsafe { std::mem::transmute(ORIG_BATTLE_LOCAL_INIT.load(Ordering::Relaxed)) };
    unsafe { orig(ctx) };
}

#[cfg(target_arch = "x86_64")]
core::arch::global_asm!(
    ".globl zar_detour_battle_local_init",
    "zar_detour_battle_local_init:",
    "mov rdx, [rsp]",
    "sub rsp, 40",
    "call zar_on_battle_local_init",
    "add rsp, 40",
    "ret",
);

unsafe extern "C" {
    fn zar_detour_battle_local_init();
}

/// Detour for `sub_140423be0` (battle hash builder). Vanilla hashes the local charges and the partner
/// slot, host first (it branches on `COOP_SIDE == 1` at 0x140424469). Put player 0's live charges in the
/// host position and the second member's in the guest position on every machine, then fold the other
/// members' charges in player-id order into the result (B5). With two players this equals vanilla's
/// hash with a partner slot that is kept current.
unsafe extern "C" fn detour_hash_build(out: *mut u64) {
    let orig: FnHashBuild = unsafe { std::mem::transmute(ORIG_HASH_BUILD.load(Ordering::Relaxed)) };
    let in_battle = unsafe { *game::ptr_at::<u8>(rva::COOP_IN_BATTLE) } != 0;
    let coop = unsafe { *game::ptr_at::<u8>(rva::COOP_PHASE) } == 2;

    let local_ptr = unsafe { game::ptr_at::<u8>(rva::LOCAL_COOLDOWNS) };
    let partner_ptr = unsafe { game::ptr_at::<u8>(rva::PARTNER_CHARGES) };
    let mut saved_local = [0u8; CHARGE_BYTES];
    let mut saved_partner = [0u8; CHARGE_BYTES];
    unsafe {
        std::ptr::copy_nonoverlapping(local_ptr, saved_local.as_mut_ptr(), CHARGE_BYTES);
        std::ptr::copy_nonoverlapping(partner_ptr, saved_partner.as_mut_ptr(), CHARGE_BYTES);
    }

    // Canonical charges of every member, in player-id order.
    let mut members: [(u8, [u8; CHARGE_BYTES]); MAX_SUPPORTED_PLAYERS] = [(0, [0u8; CHARGE_BYTES]); MAX_SUPPORTED_PLAYERS];
    let mut n = 0usize;
    if in_battle && coop && !state::vanilla_session() {
        let st = state::lock();
        if st.battle_active {
            let my_id = local_player_id(&st);
            for p in &st.peers {
                if p.battle_member {
                    let mut c = [0u8; CHARGE_BYTES];
                    if p.player_id == my_id {
                        c.copy_from_slice(&saved_local);
                    } else {
                        c.copy_from_slice(p.stock.charges());
                    }
                    members[n] = (p.player_id, c);
                    n += 1;
                }
            }
        }
    }

    if n == 0 {
        unsafe { orig(out) };
        return;
    }

    let zero = [0u8; CHARGE_BYTES];
    let host_pos = &members[0].1;
    let guest_pos = if n > 1 { &members[1].1 } else { &zero };
    let side = unsafe { *game::ptr_at::<u8>(rva::COOP_SIDE) };
    let (local_src, partner_src) = if side == 1 { (guest_pos, host_pos) } else { (host_pos, guest_pos) };
    unsafe {
        std::ptr::copy_nonoverlapping(local_src.as_ptr(), local_ptr, CHARGE_BYTES);
        std::ptr::copy_nonoverlapping(partner_src.as_ptr(), partner_ptr, CHARGE_BYTES);
        orig(out);
        std::ptr::copy_nonoverlapping(saved_local.as_ptr(), local_ptr, CHARGE_BYTES);
        std::ptr::copy_nonoverlapping(saved_partner.as_ptr(), partner_ptr, CHARGE_BYTES);
    }

    if n > 2 && !out.is_null() {
        let mut h = FNV_OFFSET;
        for (pid, c) in &members[2..n] {
            h = fnv1a(h, &[*pid]);
            h = fnv1a(h, c);
        }
        unsafe {
            let v = *out;
            *out = (v ^ h).wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(31);
        }
    }
}

/// Detour for `sub_1404e4e80`, the battle command sort comparator: order by canonical player id
/// (`+9`) then seq, the same on every machine (vanilla used the machine-relative side byte `+8`).
unsafe extern "C" fn detour_cmd_less(a: *const CmdEntry, b: *const CmdEntry, ctx: *mut c_void) -> bool {
    if state::vanilla_session() {
        let orig: unsafe extern "C" fn(*const CmdEntry, *const CmdEntry, *mut c_void) -> bool =
            unsafe { std::mem::transmute(ORIG_CMD_LESS.load(Ordering::Relaxed)) };
        return unsafe { orig(a, b, ctx) };
    }
    let (a, b) = unsafe { (&*a, &*b) };
    if a.player != b.player {
        a.player < b.player
    } else {
        (a.seq as u32) < (b.seq as u32)
    }
}

/// A battle member left: neutralise their queued commands that no machine may run (ticks after their
/// final seal) and their menu pauses, and release vanilla's shared remote menu-pause slot if no other
/// remote player is paused. Runs at the same stream point on every machine.
pub unsafe fn on_member_departed(pid: u8, final_sealed: i64) {
    let mut neutralised = 0usize;
    unsafe {
        let queue = &mut *game::ptr_at::<OdinDynArray<CmdEntry>>(rva::LOCKSTEP_CMD_QUEUE);
        if !queue.data.is_null() && queue.len > 0 {
            let entries = std::slice::from_raw_parts_mut(queue.data, queue.len as usize);
            for e in entries {
                if e.player != pid || e.payload_ptr.is_null() || e.payload_len == 0 {
                    continue;
                }
                let kind = *e.payload_ptr;
                if e.tick > final_sealed || kind == 2 {
                    *e.payload_ptr = NEUTRAL_CMD_KIND;
                    neutralised += 1;
                }
            }
        }
    }

    let in_battle = unsafe { *game::ptr_at::<u8>(rva::COOP_IN_BATTLE) } != 0;
    let any_other_paused = {
        let mut st = state::lock();
        if (pid as usize) < MAX_SUPPORTED_PLAYERS {
            st.peers[pid as usize].menu_paused = false;
            st.peers[pid as usize].menu_unpaused_tick = i64::MAX;
        }
        let my_id = local_player_id(&st);
        st.peers.iter().any(|p| p.active && p.player_id != my_id && p.menu_paused)
    };
    if in_battle {
        let side = unsafe { *game::ptr_at::<u8>(rva::COOP_SIDE) } as usize;
        let remote_slot = if side == 0 { 1 } else { 0 };
        unsafe {
            let unp = game::ptr_at::<i64>(rva::COOP_MENU_UNPAUSED + remote_slot * 8);
            if *unp < final_sealed {
                *unp = final_sealed;
            }
            if !any_other_paused {
                *game::ptr_at::<u8>(rva::COOP_MENU_PAUSED + remote_slot) = 0;
            }
        }
    }
    mod_log!(
        "Player {pid} left mid-battle: final sealed tick {final_sealed}, {neutralised} queued command(s) neutralised."
    );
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
        (
            "lockstep_reset",
            rva::FN_LOCKSTEP_RESET,
            detour_lockstep_reset as *mut c_void,
            &ORIG_LOCKSTEP_RESET,
        ),
        (
            "battle_local_init",
            rva::FN_BATTLE_LOCAL_INIT,
            zar_detour_battle_local_init as *mut c_void,
            &ORIG_BATTLE_LOCAL_INIT,
        ),
        (
            "hash_build",
            rva::FN_HASH_BUILD,
            detour_hash_build as *mut c_void,
            &ORIG_HASH_BUILD,
        ),
        (
            "cmd_less",
            rva::FN_CMD_LESS,
            detour_cmd_less as *mut c_void,
            &ORIG_CMD_LESS,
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
