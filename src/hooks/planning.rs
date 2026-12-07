//! Planning sync, configurable N-player money scaling, multi-player Ready barrier,
//! and multi-guest wire message dispatch (`coop_handle_msg`).

use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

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
type FnMoneyDelta = unsafe extern "C" fn(f32, *mut c_void);
type FnStageCash = unsafe extern "C" fn(*mut c_void) -> f32;
type FnPartnerCarry = unsafe extern "C" fn() -> f32;

static ORIG_CALC_STAGE_MONEY: AtomicUsize = AtomicUsize::new(0);
static ORIG_COOP_HANDLE_MSG: AtomicUsize = AtomicUsize::new(0);
static ORIG_STAGE_RESET: AtomicUsize = AtomicUsize::new(0);
static ORIG_STAGE_CASH: AtomicUsize = AtomicUsize::new(0);
static ORIG_PARTNER_CARRY: AtomicUsize = AtomicUsize::new(0);
static LAST_PARTNER_CARRY_LOGGED: AtomicU32 = AtomicU32::new(u32::MAX);
/// `(campaign stage, savings bits)` and the player count its carry was split for.
static CARRY_SPLIT: std::sync::Mutex<Option<((i64, u32), usize)>> = std::sync::Mutex::new(None);
/// `(campaign stage, solo stage grant)` recorded from vanilla's `calc_stage_money` in `detour_stage_cash`,
/// used to show the dollar estimate on the Mods page while in a stage (D-23).
static SOLO_STAGE_GRANT: std::sync::Mutex<Option<(i64, f64)>> = std::sync::Mutex::new(None);

/// A session ended: the next session's stages are split for their own players.
pub fn forget_carry_split() {
    *CARRY_SPLIT.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *SOLO_STAGE_GRANT.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Solo stage grant for the current stage, when known and in a stage (for the Mods page summary, D-23).
pub fn solo_stage_grant() -> Option<f64> {
    if game::base() == 0 {
        return None;
    }
    let gs = unsafe { *game::ptr_at::<i64>(rva::GAME_STATE) };
    if !crate::players::is_stage_state(gs) {
        return None;
    }
    let stage = unsafe { *game::ptr_at::<i64>(rva::CAMPAIGN_STAGE) };
    let saved = *SOLO_STAGE_GRANT.lock().unwrap_or_else(|e| e.into_inner());
    saved.and_then(|(s, v)| (s == stage && v > 0.0).then_some(v))
}

/// Detour for `FN_PARTNER_CARRY` (bug B): the solo savings the host gives each guest. Vanilla
/// gives its one partner the half the host does not keep; with more players, or another
/// `carry_share`, each guest gets their share of what the host does not keep
/// (`ModConfig::guest_carry`), so the team gets the savings once. The WHERE message carries the
/// value to every guest, whose stage cash adds it in full (their carry factor is 1.0). The split
/// is for the players there when the stage first asks (`players::carry_split_count`).
/// Only vanilla's own computed case changes; a set value, co-op-earned carry, a guest, plain
/// vanilla 2P and solo keep vanilla's answer.
unsafe extern "C" fn detour_partner_carry() -> f32 {
    let orig: FnPartnerCarry = unsafe { std::mem::transmute(ORIG_PARTNER_CARRY.load(Ordering::Relaxed)) };
    let vanilla = unsafe { orig() };
    let host_solo_carry = unsafe {
        *game::ptr_at::<u8>(rva::COOP_PHASE) == 2
            && *game::ptr_at::<u8>(rva::COOP_SIDE) == 0
            && *game::ptr_at::<u8>(rva::COOP_CARRY_FROM_COOP) == 0
            && *game::ptr_at::<u8>(rva::CARRY_ON) != 0
            && *game::ptr_at::<u8>(rva::PARTNER_CARRY_SET) == 0
    };
    if !host_solo_carry || state::vanilla_session() {
        return vanilla;
    }
    let savings = unsafe { *game::ptr_at::<f32>(rva::CARRY_SAVINGS) };
    let stage = unsafe { *game::ptr_at::<i64>(rva::CAMPAIGN_STAGE) };
    let (out, n, mode) = {
        let st = state::lock();
        let mut memo = CARRY_SPLIT.lock().unwrap_or_else(|e| e.into_inner());
        let n = crate::players::carry_split_count(&mut memo, (stage, savings.to_bits()), st.active_player_count());
        (st.session_config.guest_carry(savings, vanilla, n), n, st.session_config.carry_share)
    };
    if LAST_PARTNER_CARRY_LOGGED.swap(out.to_bits(), Ordering::Relaxed) != out.to_bits() {
        mod_log!(
            "Carried savings {savings:.2}: each guest gets {out:.2} ({mode:?}, {n} players; vanilla's partner share {vanilla:.2})."
        );
    }
    out
}

/// The carried savings vanilla's WHERE builder puts in (`FN_PARTNER_CARRY`, through the detour
/// above). Takes the state lock: call it without holding it.
pub unsafe fn partner_carry_now() -> f32 {
    let f: FnPartnerCarry = unsafe { std::mem::transmute(game::base() + rva::FN_PARTNER_CARRY) };
    unsafe { f() }
}

/// Announce our current planning loadout (`0x98` bytes at `0x723510`). Guests send it right before
/// every READY (see `transport::detour_link_send`), so the host's battle table always holds the
/// loadout each guest readied with (B3). Battle stocks are never set from this message.
pub unsafe fn broadcast_local_loadout() {
    if state::vanilla_session() {
        return;
    }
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

fn is_vanilla_half(x: f32) -> bool {
    (x - 0.5).abs() < 0.01
}

/// Detour for `sub_1401cea90` (`calc_stage_money`).
/// Replaces vanilla's hardcoded `0.5f` 2-player split with our configurable N-player formula!
unsafe extern "C" fn detour_calc_stage_money(a0: f32, a1: f32, ctx: *mut c_void) -> f32 {
    let phase = unsafe { *game::ptr_at::<u8>(rva::COOP_PHASE) };
    let (new_a0, new_a1) = if state::vanilla_session() {
        // Plain 2P with an unmodded game: vanilla's own split on both machines.
        (a0, a1)
    } else if phase == 2 {
        let mut st = state::lock();
        let n = st.active_player_count();
        let grant = st.session_config.per_player_grant_share(n);
        let carry = st.session_config.per_player_carry_share(n);
        st.last_coop_shares = Some((grant, carry));
        (
            if is_vanilla_half(a0) { grant } else { a0 },
            if is_vanilla_half(a1) { carry } else { a1 },
        )
    } else if is_vanilla_half(a0) {
        // Co-op just ended (phase is no longer 2): vanilla removes the old co-op share by calling
        // calc(0.5) before granting calc(1.0). Remove the share that was actually granted (T2-10).
        let mut st = state::lock();
        match st.last_coop_shares.take() {
            Some((grant, carry)) => {
                mod_log!("Co-op ended: removing the granted share {grant:.3} (not vanilla's 0.5).");
                (grant, if is_vanilla_half(a1) { carry } else { a1 })
            }
            None => (a0, a1),
        }
    } else {
        (a0, a1)
    };

    let orig: FnCalcStageMoney =
        unsafe { std::mem::transmute(ORIG_CALC_STAGE_MONEY.load(Ordering::Relaxed)) };
    let r = unsafe { orig(new_a0, new_a1, ctx) };
    if crate::logger::verbose() {
        static SEEN: std::sync::Mutex<Vec<(u8, u32, u32, u32)>> = std::sync::Mutex::new(Vec::new());
        let key = (phase, a0.to_bits(), a1.to_bits(), r.to_bits());
        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        if !seen.contains(&key) {
            seen.push(key);
            mod_log!("DBG calc_stage_money(phase {phase}, {a0}, {a1}) -> ({new_a0}, {new_a1}) = {r}");
        }
    }
    r
}

/// Detour for `sub_140212680` (the stage's starting cash, an inlined copy of `calc_stage_money` with
/// the vanilla 0.5 co-op share). In co-op, swap vanilla's share for the mod's: the difference of
/// two `calc_stage_money` calls cancels everything but the grant and carry terms.
unsafe extern "C" fn detour_stage_cash(ctx: *mut c_void) -> f32 {
    let orig: FnStageCash = unsafe { std::mem::transmute(ORIG_STAGE_CASH.load(Ordering::Relaxed)) };
    let r = unsafe { orig(ctx) };
    // D-23: record this stage's solo grant (works in solo, host and guest) for the Mods page note.
    let calc_addr = ORIG_CALC_STAGE_MONEY.load(Ordering::Relaxed);
    if calc_addr != 0 {
        let calc: FnCalcStageMoney = unsafe { std::mem::transmute(calc_addr) };
        let solo = f64::from(unsafe { calc(1.0, 1.0, ctx) }) - f64::from(unsafe { calc(0.0, 1.0, ctx) });
        if solo.is_finite() && solo > 0.0 {
            let stage = unsafe { *game::ptr_at::<i64>(rva::CAMPAIGN_STAGE) };
            *SOLO_STAGE_GRANT.lock().unwrap_or_else(|e| e.into_inner()) = Some((stage, solo));
        }
    }
    if unsafe { *game::ptr_at::<u8>(rva::COOP_PHASE) } != 2 || state::vanilla_session() {
        return r;
    }
    let (grant, carry, n) = {
        let mut st = state::lock();
        let n = st.active_player_count();
        let g = st.session_config.per_player_grant_share(n);
        let c = st.session_config.per_player_carry_share(n);
        st.last_coop_shares = Some((g, c));
        // The money may become this cash, for `n` players (review finding 12); a retry calls this
        // too but then puts the battle's starting money back (money_rescale_tick decides).
        st.stage_cash_n = Some(n);
        st.stage_cash_stage = Some(unsafe { *game::ptr_at::<i64>(rva::CAMPAIGN_STAGE) });
        st.stage_cash_at_ms = transport::now_ms();
        (g, c, n)
    };
    let side = unsafe { *game::ptr_at::<u8>(rva::COOP_SIDE) };
    let carry_solo = unsafe { *game::ptr_at::<u8>(rva::COOP_CARRY_FROM_COOP) } == 0;
    let (a1_van, a1_mod) = if side == 0 && carry_solo { (0.5, carry) } else { (1.0, 1.0) };
    let calc: FnCalcStageMoney = unsafe { std::mem::transmute(ORIG_CALC_STAGE_MONEY.load(Ordering::Relaxed)) };
    let adj = unsafe { calc(grant, a1_mod, ctx) - calc(0.5, a1_van, ctx) };
    let out = r + adj;
    if crate::logger::verbose() {
        mod_log!("Stage cash ({n} players): vanilla {r} -> {out} (grant share {grant:.3}, carry {a1_mod}).");
    }
    if side == 0 {
        // One player's stage money per count, for the co-op save's rescales (this stage's).
        unsafe { crate::hooks::save_hooks::refresh_stage_terms(ctx) };
    }
    out
}

/// Vanilla's own `calc_stage_money` (not the detour): the money a stage grants for these shares.
///
/// # Safety
/// Game thread only, after the hooks are installed; `ctx` is the game's context pointer.
pub unsafe fn orig_calc_stage_money(grant: f32, carry: f32, ctx: *mut c_void) -> f32 {
    let addr = ORIG_CALC_STAGE_MONEY.load(Ordering::Relaxed);
    if addr == 0 {
        return 0.0;
    }
    let calc: FnCalcStageMoney = unsafe { std::mem::transmute(addr) };
    unsafe { calc(grant, carry, ctx) }
}

/// Every machine, every coop tick: see `money_rescale_tick_inner`. A guest then tells the host
/// when the player count its money is for changed (MONEY_FRAME, in order with its edits), so the
/// host can move the money of edits sent before or after the change into its own count (review
/// finding 2: an edit sent before this guest's rescale but handled after the host's own).
///
/// # Safety
/// Game thread only (the coop tick), after the hooks are installed; `ctx` is the game's context.
pub unsafe fn money_rescale_tick(ctx: *mut c_void) {
    unsafe { money_rescale_tick_inner(ctx) };
    if unsafe { *game::ptr_at::<u8>(rva::COOP_SIDE) } == 0 || state::vanilla_session() {
        return;
    }
    let (n, my_id) = {
        let mut st = state::lock();
        let Some(n) = st.money_n else { return };
        if st.host_modded != Some(true) || st.money_frame_sent == Some(n) {
            return;
        }
        st.money_frame_sent = Some(n);
        (n, lockstep::local_player_id(&st))
    };
    let pkt = wrap_envelope(my_id, 0, &crate::protocol::encode_money_frame(n));
    unsafe { transport::guest_send_raw_to_host(&pkt) };
    mod_log!("Told the host: my stage money is now for {n} players.");
}

/// Guest, every coop tick after vanilla's: tell the host which of its Plans vanilla applied
/// (PLAN_APPLIED), once per newer Plan, so it knows exactly when this guest's board stopped
/// showing a copy it refused (B-DUP, `plan::RefusedCopy`).
///
/// Vanilla's Plan handler (case 0xd of `sub_14033e2e0`) stores a Plan and sets
/// `COOP_EDITS_PENDING` (0x1407345a8, at 0x14033fefd); the coop tick (`sub_1403991b0`) applies the
/// waiting Plan and clears the flag (0x140399454) once this guest's edit seq (`COOP_EDIT_SEQ`,
/// 0x14073411c) is within the Plan's ack, it has waited long enough, or it has no Plan to build on
/// (checks from 0x14039941e). A newer Plan overwrites a waiting one. So with the flag clear the
/// last Plan vanilla took (`plans_taken`, `note_plan_stored`) is the one applied, and
/// `COOP_EDIT_SEQ` read now is at least the seq it was applied at (an edit sent later in the same
/// tick only makes the host judge one more edit with the copy remembered).
///
/// # Safety
/// Game thread only (the coop tick), after the hooks are installed.
pub unsafe fn report_plan_applied() {
    if unsafe { *game::ptr_at::<u8>(rva::COOP_SIDE) } == 0 || state::vanilla_session() {
        return;
    }
    if unsafe { *game::ptr_at::<u8>(rva::COOP_EDITS_PENDING) } != 0 {
        return;
    }
    let seq = unsafe { *game::ptr_at::<u32>(rva::COOP_EDIT_SEQ) };
    let (no, my_id) = {
        let mut st = state::lock();
        if st.host_modded != Some(true) || st.plans_taken == st.plan_applied_sent {
            return;
        }
        st.plan_applied_sent = st.plans_taken;
        (st.plans_taken, lockstep::local_player_id(&st))
    };
    let pkt = wrap_envelope(my_id, 0, &crate::protocol::encode_plan_applied(no, seq));
    unsafe { transport::guest_send_raw_to_host(&pkt) };
    if crate::logger::verbose() {
        mod_log!("Told the host: its Plan no. {no} applied at my edit #{seq}.");
    }
}

/// Guest: vanilla's handler has just been given the host's Plan `msg`: count it if vanilla took it
/// (it stores the Plan's `a` and `b` in `COOP_PLAN_VER` / `COOP_ACK_EDIT` at 0x14033fe9a and
/// 0x14033fea0 and sets `COOP_EDITS_PENDING` at 0x14033fefd; one whose session key does not match
/// is dropped, 0x14033ff09). Counted the way the host counts the Plans it sends this guest
/// (`PlannerSlot::plans_sent`).
unsafe fn note_plan_stored(msg: &crate::plan::PlanMsg) {
    let stored = unsafe {
        *game::ptr_at::<u8>(rva::COOP_EDITS_PENDING) != 0
            && *game::ptr_at::<u32>(rva::COOP_PLAN_VER) == msg.a
            && *game::ptr_at::<u32>(rva::COOP_ACK_EDIT) == msg.b
    };
    if stored {
        let mut st = state::lock();
        st.plans_taken = st.plans_taken.wrapping_add(1);
    }
}

/// Every machine, every coop tick: when the player count changes during planning, rescale this
/// player's stage money to the new count through vanilla's own delta path (`sub_1401e7600`, which
/// also updates the stage totals), so the team total matches the formula (T2-09).
///
/// Only in planning (`players::money_gate`): a player who leaves or joins in battle, or on a lost
/// battle's results, is rescaled for once planning is back (the retry; review finding 12). After
/// a win the stage's money is done: its results screen (still game state 2, battle phase 2) shows
/// the unspent money that carries on, so a count change there is left to the next stage's cash
/// (bug A: a leave on the results screen re-split the stage just won, +259.25 each at L1). Through vanilla's delta path, so the battle's starting money (`0x723940`)
/// moves too, and a retry (`sub_14023e780`, money set from `0x723940` after its own stage-cash
/// call) gets the money for the players there. A new stage's cash is worked out for the players
/// then (`detour_stage_cash`), so the count is taken from it, not rescaled again.
///
/// Only while the money is a stage's money (T-32): outside a stage (vanilla's game state not 1..=2:
/// 0 no scene, 3 the map editor, 4 the main menu; `players::is_stage_state`) there is nothing to
/// rescale. Any of the three clears the gate, not only 0: vanilla sets 4 right after 0 in the same
/// call, so a tick almost never sees 0 (review finding 3). When a stage starts its cash is set
/// a few frames after the state turns to planning (seen live: a rescale in between took
/// "cash 0 -> -125", which showed vanilla's one-time "over budget" hint on a fresh profile). So a
/// count change outside a stage is left to the next stage cash, and after entering a stage
/// nothing is rescaled until that stage's cash was worked out.
unsafe fn money_rescale_tick_inner(ctx: *mut c_void) {
    use crate::players::MoneyGate;
    let game_state = unsafe { *game::ptr_at::<i64>(rva::GAME_STATE) };
    let battle_phase = unsafe { *game::ptr_at::<i64>(rva::BATTLE_PHASE) };
    let in_battle = unsafe { *game::ptr_at::<u8>(rva::COOP_IN_BATTLE) } != 0;
    {
        let mut st = state::lock();
        match crate::players::money_gate(game_state, battle_phase, in_battle) {
            MoneyGate::Live => {}
            MoneyGate::Wait => return,
            gate @ (MoneyGate::OutOfStage | MoneyGate::StageCleared) => {
                st.skip_next_restore_move = false;
                if st.money_live {
                    st.money_live = false;
                    if crate::logger::verbose() {
                        mod_log!(
                            "{} (game state {game_state}, battle phase {battle_phase}): money is rescaled again once a stage's cash is set.",
                            if gate == MoneyGate::StageCleared { "Stage cleared" } else { "Left the stage" }
                        );
                    }
                }
                return;
            }
        }
        if let Some(n_cash) = st.stage_cash_n.take() {
            let money = unsafe { *game::ptr_at::<f32>(rva::LOCAL_MONEY) };
            let start = unsafe { *game::ptr_at::<f32>(rva::BATTLE_START_MONEY) };
            // A retry's money is the battle's starting money, for `money_n` players already.
            if money != start || st.money_n.is_none() {
                st.money_n = Some(n_cash);
            }
            st.money_live = true;
        }
        if !st.money_live {
            // In a stage whose cash is not set yet (or was never worked out in co-op).
            return;
        }
    }
    unsafe { money_rescale_live_tick(ctx) };
    // Clear `skip_next_restore_move` at the end of the planning tick it was meant for so it can
    // never outlive that tick and skip a later real rescale's `restore_cash` move.
    state::lock().skip_next_restore_move = false;
}

unsafe fn money_rescale_live_tick(ctx: *mut c_void) {
    let (n_now, prev, cfg) = {
        let st = state::lock();
        (st.active_player_count(), st.money_n, st.session_config.clone())
    };
    let Some(n_old) = prev else {
        state::lock().money_n = Some(n_now);
        return;
    };
    if n_old == n_now {
        return;
    }
    if cfg.should_rescale() {
        // The arguments vanilla's call sites pass in co-op (T2-14): grant 0.5, carry 0.5 only on the
        // host when the carry was earned solo.
        let side = unsafe { *game::ptr_at::<u8>(rva::COOP_SIDE) };
        let carry_solo = unsafe { *game::ptr_at::<u8>(rva::COOP_CARRY_FROM_COOP) } == 0;
        let a1_old = if side == 0 && carry_solo { cfg.per_player_carry_share(n_old) } else { 1.0 };
        let calc: FnCalcStageMoney =
            unsafe { std::mem::transmute(ORIG_CALC_STAGE_MONEY.load(Ordering::Relaxed)) };
        let old = unsafe { calc(cfg.per_player_grant_share(n_old), a1_old, ctx) };
        let before = unsafe { *game::ptr_at::<f32>(rva::LOCAL_MONEY) };
        // What each guest's own rescale adds (guests pass carry 1.0 both times, so the carry
        // term cancels and only the grant share changes).
        let guest_delta = unsafe {
            calc(cfg.per_player_grant_share(n_now), 1.0, ctx) - calc(cfg.per_player_grant_share(n_old), 1.0, ctx)
        };
        let delta: FnMoneyDelta = unsafe { std::mem::transmute(game::base() + rva::FN_MONEY_DELTA) };
        unsafe { delta(old, ctx) };
        let after = unsafe { *game::ptr_at::<f32>(rva::LOCAL_MONEY) };
        let local_delta = unsafe { calc(cfg.per_player_grant_share(n_now), a1_old, ctx) } - old;
        if after == before && local_delta != 0.0 {
            // Vanilla's delta path works only while planning (sub_1401e7600 checks the game
            // state): not yet, try again next tick.
            return;
        }
        if side == 0 {
            unsafe { crate::hooks::plan_host::guests_cash_moved(guest_delta) };
            // B3: keep any armed away-zone confirm baseline aligned across a host rescale so the
            // rescale delta is never mistaken for a zone refund.
            if let Some(c) = state::lock().pending_zone_confirm.as_mut() {
                c.last_money += after - before;
            }
        }
        mod_log!(
            "Player count {n_old} -> {n_now} during planning: stage money rescaled ({:.3} -> {:.3} of the grant), cash {before} -> {after}.",
            cfg.per_player_grant_share(n_old),
            cfg.per_player_grant_share(n_now)
        );
    } else {
        mod_log!(
            "Player count {n_old} -> {n_now}: no rescale (mode={:?}, rescale={:?}), cash unchanged.",
            cfg.money_mode,
            cfg.money_rescale
        );
    }
    state::lock().money_n = Some(n_now);
}

/// Call vanilla's `coop_handle_msg` directly (used to feed held-back guest edits to case 0xe).
pub unsafe fn call_orig_handle_msg(payload: &mut [u8], ctx: *mut c_void) {
    let orig_addr = ORIG_COOP_HANDLE_MSG.load(Ordering::Acquire);
    if orig_addr == 0 || payload.is_empty() {
        return;
    }
    let slice = OdinSlice { data: payload.as_mut_ptr(), len: payload.len() as isize };
    let orig: FnCoopHandleMsg = unsafe { std::mem::transmute(orig_addr) };
    unsafe {
        crate::hooks::ui::restore_hud_peer_name();
        orig(&slice, ctx);
        crate::hooks::ui::reapply_hud_peer_name();
    }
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

    if state::vanilla_session() {
        // Plain 2P with an unmodded game: vanilla handles every message itself. Its Hello frees
        // `peer_name`, which may still hold the roster label from before the session became
        // vanilla (a refused second joiner): put vanilla's own buffer back first, or vanilla frees
        // ours and `coop_leave`/`reset_session` free it again (review finding 1).
        let orig_addr = ORIG_COOP_HANDLE_MSG.load(Ordering::Acquire);
        if orig_addr != 0 {
            let slice = OdinSlice { data: payload.as_mut_ptr(), len: payload.len() as isize };
            let orig: FnCoopHandleMsg = unsafe { std::mem::transmute(orig_addr) };
            unsafe {
                crate::hooks::ui::restore_hud_peer_name();
                orig(&slice, ctx);
            }
        }
        return;
    }

    if crate::logger::verbose() && matches!(kind, vanilla_msg::PLAN | vanilla_msg::PLAN_EDIT) {
        if let Some(m) = crate::plan::PlanMsg::decode(payload) {
            mod_log!(
                "{} #{} (ack {}, refused flag {}) from player {sender_id}: {}",
                if kind == vanilla_msg::PLAN { "Plan" } else { "Edit" },
                m.a,
                m.b,
                m.flag,
                crate::plan::oneline(&m.text_str())
            );
        }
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
                    // T2-08: every guest's READY gets vanilla's settings check, not only the last
                    // one. A mismatch goes to vanilla, which shows "settings differ" and un-readies.
                    let theirs = u64::from_le_bytes(payload[1..9].try_into().unwrap());
                    let settings_ok = !ready_flag || theirs == crate::hooks::plan_host::settings_hash();
                    let all_ready = {
                        let mut st = state::lock();
                        if (sender_id as usize) < MAX_SUPPORTED_PLAYERS {
                            st.peers[sender_id as usize].ready = ready_flag && settings_ok;
                            st.planners[sender_id as usize].settings_hash = Some(theirs);
                        }
                        st.all_guests_ready()
                    };
                    mod_log!(
                        "Host received Ready={ready_flag} from player {sender_id} (settings match={settings_ok}, all_guests_ready={all_ready})"
                    );
                    unsafe { transport::host_broadcast_roster() };
                    if ready_flag && settings_ok && !all_ready {
                        // Still waiting on other guests to press READY: do not trip vanilla's `peer_ready = 1` yet!
                        return;
                    }
                }
            }
        }

        // Host: guest edits are held back and handed to vanilla one sender per coop tick, with that
        // sender's planning values swapped in (plan_host).
        vanilla_msg::PLAN_EDIT if is_host => {
            crate::hooks::plan_host::queue_edit(sender_id, payload);
            return;
        }
        vanilla_msg::PLAN_WANT if is_host => {
            crate::hooks::plan_host::on_plan_want(sender_id);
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
                    {
                        let me = lockstep::local_player_id(&st);
                        (st.min_remote_sealed_tick(me), st.min_remote_them_at(me))
                    }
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
                unsafe { transport::host_handle_departure(sender_id, "sent Bye") };
                let remaining = {
                    // Connections, not only players: a guest still joining keeps the session.
                    let st = state::lock();
                    st.peers[1..].iter().filter(|p| p.active).count()
                };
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

        // Every player's cursor is the mod's to draw (players_ui), each in its own colour with its
        // own name; vanilla's single partner cursor (0x1406be9b8) would jump between them.
        vanilla_msg::CURSOR => {
            if let Some((active, x, y)) = crate::protocol::decode_vanilla_cursor(payload) {
                let mut st = state::lock();
                if (sender_id as usize) < MAX_SUPPORTED_PLAYERS {
                    let p = &mut st.peers[sender_id as usize];
                    p.cursor_active = active;
                    p.cursor_x = x;
                    p.cursor_y = y;
                    if is_host {
                        st.cursors_changed = true;
                    }
                }
            }
            return;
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
                // Same rule as every other call into vanilla's handler: its own `peer_name` in place.
                unsafe {
                    crate::hooks::ui::restore_hud_peer_name();
                    orig(&slice, ctx);
                    crate::hooks::ui::reapply_hud_peer_name();
                }
                {
                    let mut st = state::lock();
                    st.send_target_override = None;
                }
                return;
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
    if matches!(kind, vanilla_msg::HELLO | vanilla_msg::BYE) {
        // Restore Odin's own heap-allocated `peer_name` before vanilla runs (its Hello frees and
        // replaces it, 0x14033f8f2..0x14033f935), then re-apply the roster label right after.
        unsafe {
            crate::hooks::ui::restore_hud_peer_name();
            orig(&slice, ctx);
            crate::hooks::ui::reapply_hud_peer_name();
        }
    } else {
        // Anything vanilla says about "the partner" while handling this message is about its
        // sender ("{name} is ready", "{name} pressed RETRY"), not the whole roster (T2-19).
        let name = state::lock().name_of(sender_id);
        let plan = (!is_host && kind == vanilla_msg::PLAN).then(|| crate::plan::PlanMsg::decode(payload)).flatten();
        unsafe {
            crate::hooks::ui::begin_name_override(&name);
            orig(&slice, ctx);
            crate::hooks::ui::end_name_override();
        }
        // B-DUP: a Plan vanilla took, for PLAN_APPLIED (`report_plan_applied`).
        if let Some(m) = plan.as_ref() {
            unsafe { note_plan_stored(m) };
        }
        // A ping (MARK) vanilla just added: record who sent it, for its colour (cosmetic).
        if kind == vanilla_msg::MARK {
            unsafe { crate::hooks::players_view::mark_fresh_ping(sender_id) };
        }
    }
}

/// Detour for `sub_140398670` (co-op planning/stage reset): vanilla clears both of its ready bytes
/// here (0x140398685); clear the per-guest READY flags too, so a READY from an earlier round never
/// starts the next battle (T2-07).
unsafe extern "C" fn detour_stage_reset(ctx: *mut c_void) {
    let orig: FnStageReset = unsafe { std::mem::transmute(ORIG_STAGE_RESET.load(Ordering::Relaxed)) };
    unsafe { orig(ctx) };
    if state::vanilla_session() {
        return;
    }
    let is_host = unsafe { *game::ptr_at::<u8>(rva::COOP_SIDE) == 0 };
    // Vanilla keeps the gift while the receiver's took count goes to 0, so a retry would hand the
    // same gift out again (see PlannerSlot::stage_reset): the host's resident copy, and a guest's
    // own gift from REFUND ALL (review finding 11).
    unsafe {
        *game::ptr_at::<f32>(rva::COOP_GIFT) = 0.0;
        *game::ptr_at::<f32>(rva::COOP_RGIFT) = 0.0;
        *game::ptr_at::<f32>(rva::COOP_PARTNER_GTOOK) = 0.0;
    }
    let mut st = state::lock();
    st.stage_reset_planning();
    if !is_host {
        // Vanilla dropped a waiting Plan here without applying it (0x140398713): not one to report.
        st.plan_applied_sent = st.plans_taken;
    }
    if st.clear_ready_all() {
        if is_host {
            st.roster_dirty = true;
        }
        mod_log!("Stage reset: READY flags cleared.");
    }
    if is_host {
        crate::hooks::plan_host::mark_partner_index_dirty();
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

    let t_cash = unsafe { game::ptr_at::<c_void>(rva::FN_STAGE_CASH) };
    let orig_cash = unsafe {
        MinHook::create_hook(t_cash, detour_stage_cash as *mut c_void)
            .map_err(|e| format!("stage_cash hook: {e:?}"))?
    };
    ORIG_STAGE_CASH.store(orig_cash as usize, Ordering::SeqCst);

    let t_carry = unsafe { game::ptr_at::<c_void>(rva::FN_PARTNER_CARRY) };
    let orig_carry = unsafe {
        MinHook::create_hook(t_carry, detour_partner_carry as *mut c_void)
            .map_err(|e| format!("partner_carry hook: {e:?}"))?
    };
    ORIG_PARTNER_CARRY.store(orig_carry as usize, Ordering::SeqCst);

    Ok(5)
}
