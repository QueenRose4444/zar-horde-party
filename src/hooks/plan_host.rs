//! Per-player planning on the host (Track 2: T2-02..T2-05, T2-08, T2-11, T2-12, T2-16).
//!
//! Vanilla keeps one "partner" record (ack, refused list, cash and loadout mirrors, gift/took,
//! reprice) and one guest-owned line list, and broadcasts one Plan. The host here:
//! - holds guest edits back and lets vanilla process one sender's batch per coop tick, with that
//!   guest's own copy of the partner record swapped into vanilla's slots ("resident");
//! - keeps vanilla's owned list as the union of every guest's lines and records who built each
//!   line (`OwnerBook`);
//! - sends every Plan and START_BATTLE per guest: only the recipient's own lines are `g `, and the
//!   ack, refused list, gift and reprice (and battle-start cash and loadout) are the recipient's.
//!
//! Every function here runs on the game's main thread (inside hooked game functions).

use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};

use minhook::MinHook;

use crate::config::OwnershipMode;
use crate::game::{self, rva, OdinDynArray, OdinSlice, LOADOUT_BYTES};
use crate::hooks::{planning, transport};
use crate::mod_log;
use crate::plan::{self, EditDecision, PlanMsg, PlannerSlot, RecipientVals, SaleBase, StartMsg, Transfer, HOST, ORPHAN};
use crate::protocol::BattleTable;
use crate::state::{self, HostTickSnap, ModState, PlanBatch};

type FnCoopTick = unsafe extern "C" fn(f32, *mut c_void);
type FnLocalTick = unsafe extern "C" fn(u8, *mut c_void);
type FnCtxOnly = unsafe extern "C" fn(*mut c_void);
type FnShareCheck = unsafe extern "C" fn(u8, *mut c_void);
type FnSettingsHash = unsafe extern "C" fn() -> u64;
type FnRepriceCalc = unsafe extern "C" fn(u8, *mut c_void) -> f32;
type FnOwnUnitsValue = unsafe extern "C" fn(*mut c_void) -> f64;

static ORIG_COOP_TICK: AtomicUsize = AtomicUsize::new(0);
static ORIG_LOCAL_TICK: AtomicUsize = AtomicUsize::new(0);
static ORIG_HOST_START: AtomicUsize = AtomicUsize::new(0);
static ORIG_SHARE_CHECK: AtomicUsize = AtomicUsize::new(0);
static ORIG_REFUND_ALL: AtomicUsize = AtomicUsize::new(0);
static ORIG_REPRICE_CALC: AtomicUsize = AtomicUsize::new(0);

/// Owner key for owned-list lines whose builder is not known (a restored save, a cut of two
/// builders' lines), used only when splitting a reprice.
const UNKNOWN_OWNER: u8 = 0xFE;

fn is_host() -> bool {
    unsafe { *game::ptr_at::<u8>(rva::COOP_SIDE) == 0 }
}

fn in_coop() -> bool {
    unsafe { *game::ptr_at::<u8>(rva::COOP_PHASE) == 2 }
}

fn shared(st: &ModState) -> bool {
    st.session_config.ownership_mode == OwnershipMode::Shared
}

/// The game's own settings hash (what a READY carries in `[1..9]`).
pub fn settings_hash() -> u64 {
    let f: FnSettingsHash = unsafe { std::mem::transmute(game::base() + rva::FN_SETTINGS_HASH) };
    unsafe { f() }
}

// ---------------------------------------------------------------- vanilla partner slots

unsafe fn rd<T: Copy>(r: usize) -> T {
    unsafe { *game::ptr_at::<T>(r) }
}

unsafe fn wr<T>(r: usize, v: T) {
    unsafe { *game::ptr_at::<T>(r) = v }
}

/// Copy vanilla's partner slots into `s` (the refused list is handled per batch, see `take_live_refused`).
unsafe fn live_into(s: &mut PlannerSlot) {
    unsafe {
        s.ack = rd::<u32>(rva::COOP_ACK_EDIT);
        s.cash = rd::<f32>(rva::GUEST_CASH_MIRROR);
        s.cash_known = rd::<u8>(rva::GUEST_CASH_KNOWN) != 0;
        std::ptr::copy_nonoverlapping(game::ptr_at::<u8>(rva::GUEST_LOADOUT_MIRROR), s.loadout.as_mut_ptr(), LOADOUT_BYTES);
        s.gift = rd::<f32>(rva::COOP_GIFT);
        s.gtook = rd::<f32>(rva::COOP_GTOOK);
        s.partner_gtook = rd::<f32>(rva::COOP_PARTNER_GTOOK);
        s.rgift = rd::<f32>(rva::COOP_RGIFT);
        s.rgift_took = rd::<f32>(rva::COOP_RGIFT_TOOK);
        s.reprice = rd::<f32>(rva::COOP_REPRICE);
        s.reprice_ack = rd::<f32>(rva::COOP_REPRICE_ACK);
    }
}

unsafe fn slot_into_live(s: &PlannerSlot) {
    unsafe {
        wr::<u32>(rva::COOP_ACK_EDIT, s.ack);
        wr::<f32>(rva::GUEST_CASH_MIRROR, s.cash);
        wr::<u8>(rva::GUEST_CASH_KNOWN, u8::from(s.cash_known));
        std::ptr::copy_nonoverlapping(s.loadout.as_ptr(), game::ptr_at::<u8>(rva::GUEST_LOADOUT_MIRROR), LOADOUT_BYTES);
        wr::<f32>(rva::COOP_GIFT, s.gift);
        wr::<f32>(rva::COOP_GTOOK, s.gtook);
        wr::<f32>(rva::COOP_PARTNER_GTOOK, s.partner_gtook);
        wr::<f32>(rva::COOP_RGIFT, s.rgift);
        wr::<f32>(rva::COOP_RGIFT_TOOK, s.rgift_took);
        wr::<f32>(rva::COOP_REPRICE, s.reprice);
        wr::<f32>(rva::COOP_REPRICE_ACK, s.reprice_ack);
    }
}

/// Entries vanilla pushed onto its refused list (0x734150) during the current batch.
unsafe fn live_refused() -> Vec<u32> {
    let arr = unsafe { &*game::ptr_at::<OdinDynArray<u32>>(rva::REFUSED_LIST) };
    if arr.data.is_null() || arr.len <= 0 || arr.len > 10_000 {
        return Vec::new();
    }
    unsafe { std::slice::from_raw_parts(arr.data, arr.len as usize) }.to_vec()
}

unsafe fn clear_live_refused() {
    unsafe { (*game::ptr_at::<OdinDynArray<u32>>(rva::REFUSED_LIST)).len = 0 };
}

/// Put `pid`'s values into vanilla's partner slots (saving the previous resident's first).
unsafe fn make_resident(st: &mut ModState, pid: u8) {
    if st.plan_resident == Some(pid) {
        return;
    }
    if let Some(r) = st.plan_resident {
        let mut s = std::mem::take(&mut st.planners[r as usize]);
        unsafe { live_into(&mut s) };
        st.planners[r as usize] = s;
    }
    unsafe { slot_into_live(&st.planners[pid as usize]) };
    st.plan_resident = Some(pid);
}

/// Save the resident's values and leave vanilla's partner slots neutral (nothing owed, no cash).
unsafe fn evict_resident(st: &mut ModState) {
    if let Some(r) = st.plan_resident.take() {
        let mut s = std::mem::take(&mut st.planners[r as usize]);
        unsafe { live_into(&mut s) };
        st.planners[r as usize] = s;
    }
    unsafe { slot_into_live(&PlannerSlot::default()) };
}

/// A guest's current values (live if resident).
unsafe fn current_slot(st: &ModState, pid: u8) -> PlannerSlot {
    let mut s = st.planners[pid as usize].clone();
    if st.plan_resident == Some(pid) {
        unsafe { live_into(&mut s) };
    }
    s
}

#[derive(Clone, Copy)]
enum Field {
    Gift,
    Reprice,
}

/// Add `delta` to one of `pid`'s values (live if resident). Gifts are refunds of the guest's own
/// builds, so they count as `rgift` too (the guest shows "refunded").
unsafe fn add_to(st: &mut ModState, pid: u8, field: Field, delta: f32) {
    let resident = st.plan_resident == Some(pid);
    match field {
        Field::Gift => {
            if resident {
                unsafe {
                    wr(rva::COOP_GIFT, rd::<f32>(rva::COOP_GIFT) + delta);
                    wr(rva::COOP_RGIFT, rd::<f32>(rva::COOP_RGIFT) + delta);
                }
            } else {
                st.planners[pid as usize].gift += delta;
                st.planners[pid as usize].rgift += delta;
            }
        }
        Field::Reprice => {
            if resident {
                unsafe { wr(rva::COOP_REPRICE, rd::<f32>(rva::COOP_REPRICE) + delta) };
            } else {
                st.planners[pid as usize].reprice += delta;
            }
        }
    }
}

/// Host: every guest's cash just moved by `delta` without an edit (a planning rescale on a join or
/// leave, which each guest applies itself): keep the cash mirror (battle-start `gmoney`, the
/// minimum-cash check) and the sale base in step until the guest's next edit reports it.
pub unsafe fn guests_cash_moved(delta: f32) {
    let mut st = state::lock();
    for g in st.active_guests() {
        if st.plan_resident == Some(g) {
            if unsafe { rd::<u8>(rva::GUEST_CASH_KNOWN) } != 0 {
                unsafe { wr(rva::GUEST_CASH_MIRROR, rd::<f32>(rva::GUEST_CASH_MIRROR) + delta) };
            }
        } else if st.planners[g as usize].cash_known {
            st.planners[g as usize].cash += delta;
        }
        if let Some(b) = st.planners[g as usize].sale_base.as_mut() {
            *b += delta;
        }
    }
}

// ---------------------------------------------------------------- edits

/// Host: hold a guest's PLAN_EDIT back; vanilla gets one sender's batch per coop tick.
pub fn queue_edit(sender: u8, payload: &[u8]) {
    let mut st = state::lock();
    st.plan_edits.push_back((sender, payload.to_vec()));
}

/// Host: a guest asked for the plan again (PLAN_WANT): vanilla clears its refused list, so clear
/// that guest's.
pub fn on_plan_want(sender: u8) {
    let mut st = state::lock();
    if (sender as usize) < st.planners.len() {
        st.planners[sender as usize].refused.clear();
    }
}

/// Vanilla's edit queue (0x734128) is empty and no edits are flagged pending (0x7345a8).
unsafe fn vanilla_queue_drained() -> bool {
    let queued = unsafe { (*game::ptr_at::<OdinDynArray<u8>>(rva::EDIT_QUEUE)).len };
    let pending = unsafe { rd::<u8>(rva::COOP_EDITS_PENDING) } != 0;
    queued <= 0 && !pending
}

/// Take the oldest sender's queued edits (in order), unless a batch is still open.
unsafe fn take_batch(st: &mut ModState) -> Option<(u8, Vec<Vec<u8>>)> {
    if st.plan_batch.is_some() || !unsafe { vanilla_queue_drained() } {
        return None;
    }
    let sender = st.plan_edits.front()?.0;
    let mut out = Vec::new();
    let mut rest = std::collections::VecDeque::new();
    while let Some((s, p)) = st.plan_edits.pop_front() {
        if s == sender {
            out.push(p);
        } else {
            rest.push_back((s, p));
        }
    }
    st.plan_edits = rest;
    Some((sender, out))
}

/// A batch after the host looked at it: what vanilla gets, and what the host decided itself.
struct PreBatch {
    fed: Vec<Vec<u8>>,
    /// Lines the fed edits add and remove.
    adds: Vec<String>,
    removes: Vec<String>,
    transfers: Vec<Transfer>,
    mod_refused: Vec<u32>,
    edit_bases: Vec<(u32, SaleBase)>,
    last: SaleBase,
}

/// Work out each edit's money moves (owed redirect, shared-mode sale) and refuse the edits whose
/// money cannot be told apart (T2-11, T2-16, review finding 7).
fn preprocess_batch(st: &ModState, sender: u8, edits: Vec<Vec<u8>>) -> PreBatch {
    let shared = shared(st);
    let slot = &st.planners[sender as usize];
    let mut base = SaleBase { money: slot.sale_base, gtook: slot.seen_gtook, rtook: slot.seen_rtook };
    let mut out = PreBatch {
        fed: Vec::new(),
        adds: Vec::new(),
        removes: Vec::new(),
        transfers: Vec::new(),
        mod_refused: Vec::new(),
        edit_bases: Vec::new(),
        last: base,
    };
    for e in edits {
        let Some(mut m) = PlanMsg::decode(&e) else {
            out.fed.push(e);
            continue;
        };
        let text = m.text_str();
        let info = plan::parse_edit_text(&text);
        out.edit_bases.push((m.a, base));
        let decision = plan::decide_edit(m.a, sender, &info, &text, &st.owners, base, shared);
        if !matches!(decision, EditDecision::Refuse(_)) {
            out.adds.extend(info.added.iter().cloned());
            out.removes.extend(info.removed.iter().cloned());
        }
        match decision {
            EditDecision::Plain => out.fed.push(e),
            EditDecision::Move { transfer, text } => {
                mod_log!("Plan: edit #{} from player {sender} moves money: {:?}", m.a, transfer);
                out.transfers.push(transfer);
                match text {
                    Some(t) => {
                        m.text = t.into_bytes();
                        out.fed.push(m.encode());
                    }
                    None => out.fed.push(e),
                }
            }
            EditDecision::Refuse(why) => {
                mod_log!("Plan: edit #{} from player {sender} refused by the host: {why}.", m.a);
                out.mod_refused.push(m.a);
            }
        }
        // The guest applied this edit before it heard back, so its next edit's money includes it.
        base = SaleBase::after(&info);
    }
    out.last = base;
    out
}

/// After vanilla processed `b`'s edits: record ownership, refused seqs and money moves.
unsafe fn finish_batch(st: &mut ModState, b: PlanBatch) {
    let sender = b.sender;
    let active = st.peers.get(sender as usize).is_some_and(|p| p.active);
    let after = unsafe { game::read_string_list(rva::OWNED_LINES) };
    let removed = st.owners.apply_change(&b.before, &after, if active { sender } else { ORPHAN });
    // The batch's Plan showed its new lines as the sender's (owners_for_plans); if one went to
    // another builder (a moved or cut line keeps its builder), send the Plan again.
    let reowned = after.iter().any(|l| !b.before.contains(l) && st.owners.get(l) != Some(sender));
    let mut refused = unsafe { live_refused() };
    unsafe { clear_live_refused() };
    for s in &b.mod_refused {
        if !refused.contains(s) {
            refused.push(*s);
        }
    }
    // Vanilla advanced its ack only over the edits it saw; the host-refused ones count as answered.
    if let Some(&m) = b.mod_refused.iter().max() {
        if st.plan_resident == Some(sender) {
            unsafe { wr::<u32>(rva::COOP_ACK_EDIT, rd::<u32>(rva::COOP_ACK_EDIT).max(m)) };
        } else {
            st.planners[sender as usize].ack = st.planners[sender as usize].ack.max(m);
        }
    }
    if active {
        let slot = &mut st.planners[sender as usize];
        slot.add_refused(&refused);
        // The guest undoes a refused edit after it may have sent later ones (review finding 7c).
        let bal = plan::balance_after_batch(&b.edit_bases, b.last, &refused);
        slot.sale_base = bal.money;
        slot.seen_gtook = bal.gtook;
        slot.seen_rtook = bal.rtook;
    }
    let (ok, dropped) = plan::accepted_transfers(b.transfers, &refused);
    for t in &dropped {
        mod_log!("Plan: edit #{} from player {sender} was refused; its money move is dropped.", t.seq);
    }
    let moved = !ok.is_empty();
    let guests = st.active_guests();
    for t in ok {
        if let Some((p, amt)) = t.charge
            && guests.contains(&p)
        {
            unsafe { add_to(st, p, Field::Reprice, amt) };
        }
        for (o, amt) in t.credit {
            if o != HOST && guests.contains(&o) {
                unsafe { add_to(st, o, Field::Gift, amt) };
            }
        }
    }
    if moved || reowned || !b.mod_refused.is_empty() {
        // The Plan for this batch is already out: send a fresh one with the new gift/reprice.
        unsafe { wr::<u8>(rva::COOP_RESEND_PLAN, 1) };
    }
    if !refused.is_empty() || !removed.is_empty() || b.before.len() != after.len() || b.waited > 0 {
        mod_log!(
            "Plan: batch from player {sender} done{}: ack {}, refused {:?}, owned lines {} -> {}, removed {:?}; player {sender} owns {}.",
            if b.waited > 0 { format!(" after waiting {} coop ticks", b.waited) } else { String::new() },
            unsafe { rd::<u32>(rva::COOP_ACK_EDIT) },
            refused,
            b.before.len(),
            after.len(),
            removed.iter().map(|(l, o)| (plan::line_kind(l).to_string(), *o)).collect::<Vec<_>>(),
            st.owners.lines_of(sender).len()
        );
    }
}

/// Feed one queued edit to vanilla's case 0xe (appends to 0x734128, sets 0x7345a8).
unsafe fn feed_edit(sender: u8, mut payload: Vec<u8>, ctx: *mut c_void) {
    state::lock().current_msg_sender = sender;
    unsafe { planning::call_orig_handle_msg(&mut payload, ctx) };
}

// ---------------------------------------------------------------- the host's own planning tick

/// Attribute what the host's own planning tick added to the resident's gift/rgift/reprice: refunds
/// of guest builds the host's edit removed go to those builds' owners (T2-11), the reprice of guest
/// units goes to each unit's owner (review finding 6).
unsafe fn finish_host_tick(st: &mut ModState, snap: HostTickSnap) {
    let (gift, rgift, reprice) = unsafe {
        (rd::<f32>(rva::COOP_GIFT), rd::<f32>(rva::COOP_RGIFT), rd::<f32>(rva::COOP_REPRICE))
    };
    let after = unsafe { game::read_string_list(rva::OWNED_LINES) };
    // With a guest batch open, the re-derived owned list can already show the batch's queued
    // edits (vanilla's board holds them before its edit branch runs; seen live: a batch kept
    // waiting by the host's zone drawing ended with its zone owned by nobody). Keep those out of
    // the host's change, and measure the batch from the list after the host's change (review
    // finding 4). Host ticks can run several times while a batch waits.
    let (host_before, host_after) = match st.plan_batch.as_ref() {
        Some(b) => plan::host_change_lists(&snap.owned, &after, &b.adds, &b.removes),
        None => (snap.owned.clone(), after),
    };
    let removed = st.owners.apply_change(&host_before, &host_after, HOST);
    if let Some(old) = st.plan_batch.as_ref().map(|b| b.before.clone()) {
        let base = plan::batch_base_after_host_tick(&old, &host_before, &host_after, &st.owners);
        if let Some(b) = st.plan_batch.as_mut() {
            b.before = base;
        }
    }
    let split = st.reprice_split.take();
    let (dg, dr, dp) = (gift - snap.gift, rgift - snap.rgift, reprice - snap.reprice);
    if dg == 0.0 && dr == 0.0 && dp == 0.0 {
        return;
    }
    unsafe {
        wr(rva::COOP_GIFT, snap.gift);
        wr(rva::COOP_RGIFT, snap.rgift);
        wr(rva::COOP_REPRICE, snap.reprice);
    }
    let guests = st.active_guests();
    // One entry per removed line of an active guest (a guest with two removed lines gets two
    // shares; vanilla gives one total, not the value of each line).
    let owners: Vec<u8> = removed.iter().filter_map(|(_, o)| *o).filter(|o| guests.contains(o)).collect();
    let any_known = removed.iter().any(|(_, o)| o.is_some());
    let owners = if owners.is_empty() && !any_known && guests.len() == 1 {
        // Builder unknown (a restored save) and only one guest: vanilla 2P.
        vec![guests[0]]
    } else {
        owners
    };
    if dg != 0.0 || dr != 0.0 {
        if owners.is_empty() {
            // A departed player's build (ORPHAN) or one nobody knows: nobody is refunded.
            mod_log!("Plan: host's edit removed guest builds worth {dg} with no builder here; not given.");
        } else {
            let n = owners.len() as f32;
            for o in &owners {
                if st.plan_resident == Some(*o) {
                    unsafe {
                        wr(rva::COOP_GIFT, rd::<f32>(rva::COOP_GIFT) + dg / n);
                        wr(rva::COOP_RGIFT, rd::<f32>(rva::COOP_RGIFT) + dr / n);
                    }
                } else {
                    st.planners[*o as usize].gift += dg / n;
                    st.planners[*o as usize].rgift += dr / n;
                }
            }
            mod_log!("Plan: host's edit refunded {dg} of guest builds to players {owners:?}.");
        }
    }
    if dp != 0.0 {
        match split {
            Some(split) => {
                let mut given = Vec::new();
                for (o, v) in split {
                    if v != 0.0 && guests.contains(&o) {
                        unsafe { add_to(st, o, Field::Reprice, v) };
                        given.push((o, v));
                    }
                }
                mod_log!("Plan: reprice {dp} of guest units after a host edit charged per builder: {given:?}.");
            }
            None if guests.len() == 1 => unsafe { add_to(st, guests[0], Field::Reprice, dp) },
            None => mod_log!(
                "WARN: reprice {dp} of guest units after a host edit could not be split by builder; not charged."
            ),
        }
    }
}

/// Value of each builder's units on the board, from vanilla's own unit-value sum: with one
/// builder's lines left out of the partner unit index, vanilla counts that builder's units as the
/// host's, so `own(without X) - own(all)` is X's unit value. The owned list is reordered and cut
/// short only for the calls and restored before returning (main thread, no other code runs).
unsafe fn unit_values_by_builder(keys: &[u8], ctx: *mut c_void) -> Vec<(u8, f32)> {
    let arr = unsafe { &mut *game::ptr_at::<OdinDynArray<OdinSlice<u8>>>(rva::OWNED_LINES) };
    if arr.data.is_null() || arr.len <= 0 || arr.len as usize != keys.len() {
        return Vec::new();
    }
    let n = keys.len();
    let rebuild: FnCtxOnly = unsafe { std::mem::transmute(game::base() + rva::FN_PARTNER_INDEX) };
    let own: FnOwnUnitsValue = unsafe { std::mem::transmute(game::base() + rva::FN_OWN_UNITS_VALUE) };
    let orig: Vec<OdinSlice<u8>> = (0..n).map(|i| unsafe { std::ptr::read(arr.data.add(i)) }).collect();
    unsafe { rebuild(ctx) };
    let all = unsafe { own(ctx) };
    let mut distinct: Vec<u8> = keys.to_vec();
    distinct.sort_unstable();
    distinct.dedup();
    let mut out = Vec::with_capacity(distinct.len());
    for k in distinct {
        let order: Vec<usize> = (0..n).filter(|&i| keys[i] != k).chain((0..n).filter(|&i| keys[i] == k)).collect();
        let kept = order.iter().filter(|&&i| keys[i] != k).count();
        for (slot, &i) in order.iter().enumerate() {
            unsafe { std::ptr::write(arr.data.add(slot), std::ptr::read(&orig[i])) };
        }
        arr.len = kept as isize;
        unsafe { rebuild(ctx) };
        let without = unsafe { own(ctx) };
        out.push((k, (without - all) as f32));
    }
    for (i, item) in orig.into_iter().enumerate() {
        unsafe { std::ptr::write(arr.data.add(i), item) };
    }
    arr.len = n as isize;
    unsafe { rebuild(ctx) };
    out
}

/// Owner key of every owned-list line, in list order.
fn owner_keys(st: &ModState) -> Vec<u8> {
    unsafe { game::read_string_list(rva::OWNED_LINES) }
        .iter()
        .map(|l| st.owners.get(l).unwrap_or(UNKNOWN_OWNER))
        .collect()
}

/// Per-builder change of unit value since the last check; `None` when there was no last check.
fn value_deltas(base: &[(u8, f32)], now: &[(u8, f32)]) -> Option<Vec<(u8, f32)>> {
    if base.is_empty() {
        return None;
    }
    let mut out: Vec<(u8, f32)> = now.iter().map(|&(k, v)| (k, v - base.iter().find(|b| b.0 == k).map_or(0.0, |b| b.1))).collect();
    for &(k, v) in base {
        if !now.iter().any(|n| n.0 == k) {
            out.push((k, -v));
        }
    }
    Some(out)
}

/// Host with 2+ guests: re-take every builder's unit value (vanilla re-takes its total in the same
/// places: each `sub_1403ed700` call and after a guest batch, 0x14039c203).
unsafe fn rebase_unit_values(ctx: *mut c_void) -> Option<Vec<(u8, f32)>> {
    let keys = {
        let st = state::lock();
        if st.active_guests().len() < 2 {
            return None;
        }
        owner_keys(&st)
    };
    let now = unsafe { unit_values_by_builder(&keys, ctx) };
    let mut st = state::lock();
    let deltas = value_deltas(&st.reprice_base, &now);
    st.reprice_base = now;
    deltas
}

/// `sub_1403ed700(charge, ctx)`: vanilla's reprice of all guest units after a host edit. With
/// several guests, split it by builder so each pays for its own units (review finding 6).
unsafe extern "C" fn detour_reprice_calc(charge: u8, ctx: *mut c_void) -> f32 {
    let orig: FnRepriceCalc = unsafe { std::mem::transmute(ORIG_REPRICE_CALC.load(Ordering::Relaxed)) };
    let r = unsafe { orig(charge, ctx) };
    if !is_host() || !in_coop() || state::vanilla_session() || charge == 0 {
        return r;
    }
    let deltas = unsafe { rebase_unit_values(ctx) };
    if r != 0.0 {
        let total: f32 = deltas.as_ref().map_or(0.0, |d| d.iter().map(|x| x.1).sum());
        if crate::logger::verbose() {
            mod_log!("Reprice {r} after a host edit; by builder {deltas:?} (sum {total}).");
        }
        // Use the split only when it accounts for vanilla's amount (same board, same sums).
        let ok = deltas.as_ref().is_some_and(|_| (total - r).abs() <= 0.01 * r.abs().max(1.0));
        state::lock().reprice_split = if ok { deltas } else { None };
    }
    r
}

unsafe extern "C" fn detour_local_tick(force: u8, ctx: *mut c_void) {
    let orig: FnLocalTick = unsafe { std::mem::transmute(ORIG_LOCAL_TICK.load(Ordering::Relaxed)) };
    if !is_host() || !in_coop() || state::vanilla_session() {
        unsafe { orig(force, ctx) };
        return;
    }
    let outer = {
        let mut st = state::lock();
        if st.host_tick_snap.is_some() {
            false
        } else {
            st.host_tick_snap = Some(HostTickSnap {
                gift: unsafe { rd(rva::COOP_GIFT) },
                rgift: unsafe { rd(rva::COOP_RGIFT) },
                reprice: unsafe { rd(rva::COOP_REPRICE) },
                owned: unsafe { game::read_string_list(rva::OWNED_LINES) },
            });
            true
        }
    };
    unsafe { orig(force, ctx) };
    if outer {
        let mut st = state::lock();
        if let Some(snap) = st.host_tick_snap.take() {
            unsafe { finish_host_tick(&mut st, snap) };
        }
    }
}

// ---------------------------------------------------------------- per-recipient Plan and START

unsafe fn recipient_vals(st: &ModState, pid: u8, vanilla_flag: u8) -> RecipientVals {
    let s = unsafe { current_slot(st, pid) };
    let mut v = RecipientVals::from_slot(&s);
    if let Some(b) = st.plan_batch.as_ref().filter(|b| b.sender == pid) {
        let live = unsafe { live_refused() };
        for r in live {
            if !v.refused.contains(&r) {
                v.refused.push(r);
            }
        }
        if let Some(&m) = b.mod_refused.iter().max() {
            v.ack = v.ack.max(m);
        }
        v.batch_refused = vanilla_flag != 0 || !b.mod_refused.is_empty();
    }
    v
}

/// The owner book as the Plans of an open batch must show it: vanilla sends the batch's Plan inside
/// the coop tick (0x14039c4b2), before `finish_batch` records who built the new lines, so lines the
/// batch added are shown as its sender's already (a guest whose own new zone came back as another
/// player's could not refund it until some later Plan).
fn owners_for_plans(st: &ModState) -> std::borrow::Cow<'_, plan::OwnerBook> {
    let Some(b) = st.plan_batch.as_ref() else { return std::borrow::Cow::Borrowed(&st.owners) };
    let owned = unsafe { game::read_string_list(rva::OWNED_LINES) };
    let new: Vec<&String> = owned.iter().filter(|l| st.owners.get(l).is_none() && !b.before.contains(l)).collect();
    if new.is_empty() {
        return std::borrow::Cow::Borrowed(&st.owners);
    }
    let mut book = st.owners.clone();
    for l in new {
        book.set(l, b.sender);
    }
    std::borrow::Cow::Owned(book)
}

/// One guest's copy of a host Plan payload.
unsafe fn plan_for(st: &ModState, msg: &PlanMsg, pid: u8) -> Vec<u8> {
    let v = unsafe { recipient_vals(st, pid, msg.flag) };
    let owners = owners_for_plans(st);
    let text = plan::rewrite_plan_text(&msg.text_str(), pid, &owners, shared(st), &v);
    let m = PlanMsg { b: v.ack, flag: u8::from(v.batch_refused), text: text.into_bytes(), ..msg.clone() };
    m.encode()
}

/// Host: vanilla is sending a Plan. Send each guest (or only `target`) its own copy.
pub unsafe fn host_send_plan(payload: &[u8], target: Option<u8>) {
    let Some(msg) = PlanMsg::decode(payload) else {
        mod_log!("WARN: undecodable Plan ({} bytes) sent unchanged.", payload.len());
        // The host's own vanilla messages go unwrapped (only relays and mod messages are wrapped).
        match target {
            Some(p) => unsafe { transport::host_send_raw_to_peer(p, payload) },
            None => unsafe { transport::host_broadcast_raw(payload, None) },
        }
        return;
    };
    let pkts: Vec<(u8, Vec<u8>)> = {
        let mut st = state::lock();
        if let Some(snap) = st.host_tick_snap.take() {
            unsafe { finish_host_tick(&mut st, snap) };
        }
        let targets: Vec<u8> = match target {
            Some(p) => vec![p],
            None => st.active_guests(),
        };
        targets
            .into_iter()
            .map(|p| {
                let body = unsafe { plan_for(&st, &msg, p) };
                if crate::logger::verbose() {
                    if let Some(m) = PlanMsg::decode(&body) {
                        mod_log!(
                            "Plan v{} -> player {p}: ack {} flag {}: {}",
                            m.a,
                            m.b,
                            m.flag,
                            plan::oneline(&m.text_str())
                        );
                    }
                }
                (p, body)
            })
            .collect()
    };
    for (p, w) in pkts {
        unsafe { transport::host_send_raw_to_peer(p, &w) };
    }
}

/// Host: the cached Plan rewritten for a guest who just joined.
pub unsafe fn plan_for_new_guest(cached: &[u8], pid: u8) -> Vec<u8> {
    let Some(msg) = PlanMsg::decode(cached) else { return cached.to_vec() };
    let st = state::lock();
    unsafe { plan_for(&st, &msg, pid) }
}

/// Host: one battle member's copy of START_BATTLE: its own `gitem` (the battle table loadout) and
/// `gmoney` (its own cash), and the board ownership as in its Plans (T2-04).
pub fn start_for(start_payload: &[u8], pid: u8, table: &BattleTable) -> Vec<u8> {
    let Some(m) = StartMsg::decode(start_payload) else { return start_payload.to_vec() };
    let st = state::lock();
    let slot = &st.planners[pid as usize];
    let cash = slot.cash_known.then_some(slot.cash);
    let text = plan::rewrite_start_text(
        &String::from_utf8_lossy(&m.text),
        pid,
        &st.owners,
        shared(&st),
        table.loadout_of(pid),
        cash,
    );
    mod_log!(
        "START -> player {pid}: gmoney {:?}, gitem from the battle table: {}",
        cash,
        table.loadout_of(pid).is_some()
    );
    StartMsg { head: m.head, text: text.into_bytes() }.encode()
}

// ---------------------------------------------------------------- hooks

/// Coop tick (`sub_1403991b0`): money rescale on every machine; on the host, one guest's edit batch
/// at a time with that guest's planning values swapped in. A batch stays open until vanilla's edit
/// queue is empty: the tick returns before its edit branch while the host's UI is busy (drawing a
/// zone, a menu; 0x1403992f5..0x14039931c), and then nothing of the batch was processed yet.
unsafe extern "C" fn detour_coop_tick(dt: f32, ctx: *mut c_void) {
    let orig: FnCoopTick = unsafe { std::mem::transmute(ORIG_COOP_TICK.load(Ordering::Relaxed)) };
    if !in_coop() || state::vanilla_session() {
        unsafe { orig(dt, ctx) };
        return;
    }
    unsafe { planning::money_rescale_tick(ctx) };
    if !is_host() {
        unsafe { orig(dt, ctx) };
        return;
    }
    let fed = {
        let mut st = state::lock();
        match unsafe { take_batch(&mut st) } {
            Some((sender, edits)) => {
                unsafe { make_resident(&mut st, sender) };
                let pre = preprocess_batch(&st, sender, edits);
                unsafe { clear_live_refused() };
                // In the Plan vanilla sends for this batch (inside the tick) already.
                st.planners[sender as usize].add_refused(&pre.mod_refused);
                if pre.fed.is_empty() {
                    // Vanilla sees nothing to answer: have it send the Plan anyway.
                    unsafe { wr::<u8>(rva::COOP_RESEND_PLAN, 1) };
                }
                st.plan_batch = Some(PlanBatch {
                    sender,
                    before: unsafe { game::read_string_list(rva::OWNED_LINES) },
                    adds: pre.adds,
                    removes: pre.removes,
                    transfers: pre.transfers,
                    mod_refused: pre.mod_refused,
                    edit_bases: pre.edit_bases,
                    last: pre.last,
                    waited: 0,
                });
                Some((sender, pre.fed))
            }
            None => {
                // One guest: keep it resident, so vanilla's 2-player paths (refund all, share
                // check) see that guest, exactly like vanilla 2P.
                let guests = st.active_guests();
                if st.plan_batch.is_none() && guests.len() == 1 {
                    unsafe { make_resident(&mut st, guests[0]) };
                }
                None
            }
        }
    };
    if let Some((sender, edits)) = fed {
        for e in edits {
            unsafe { feed_edit(sender, e, ctx) };
        }
    }
    unsafe { orig(dt, ctx) };
    let finished = {
        let mut st = state::lock();
        match st.plan_batch.as_mut() {
            Some(b) if !unsafe { vanilla_queue_drained() } => {
                b.waited += 1;
                if b.waited == 1 {
                    mod_log!("Plan: player {}'s edits wait: vanilla skipped its edit branch this tick (host UI busy).", b.sender);
                }
                false
            }
            Some(_) => {
                let b = st.plan_batch.take().unwrap();
                unsafe { finish_batch(&mut st, b) };
                true
            }
            None => false,
        }
    };
    if finished {
        // Vanilla re-takes its guest unit total after a batch (0x14039c203); so does the split.
        unsafe { rebase_unit_values(ctx) };
    }
    let try_start = {
        let mut st = state::lock();
        let go = st.start_deferred && st.plan_batch.is_none() && st.plan_edits.is_empty();
        if go {
            st.start_deferred = false;
        }
        go
    };
    if try_start {
        // Vanilla asks for the battle start after every batch (0x14039c4ba) and on READY; a start
        // put off for pending edits (or a guest leaving) is asked again here.
        unsafe { detour_host_start(ctx) };
    }
}

/// Host battle start (`sub_140363e80`): vanilla checks one partner record; check every guest's
/// (cash not below the minimum, gifts taken, reprice acknowledged), then run vanilla with neutral
/// partner slots and send each member its own START (T2-04, T2-11).
unsafe extern "C" fn detour_host_start(ctx: *mut c_void) {
    let orig: FnCtxOnly = unsafe { std::mem::transmute(ORIG_HOST_START.load(Ordering::Relaxed)) };
    if !is_host() || !in_coop() || state::vanilla_session() {
        unsafe { orig(ctx) };
        return;
    }
    {
        let mut st = state::lock();
        if !st.all_guests_ready() {
            // The mod's per-guest READY is the authority: vanilla's single peer_ready must not
            // start a battle a guest has not readied for (it would sit it out as a spectator).
            if unsafe { rd::<u8>(rva::COOP_PEER_READY) } != 0 {
                mod_log!("Battle start blocked: vanilla peer_ready is set but not every guest is ready.");
            }
            return;
        }
        // The host has not pressed start: vanilla's first gate returns, so do nothing here either
        // (no eviction, no gate write). Its own start press asks again.
        if unsafe { rd::<u8>(rva::COOP_LOCAL_READY) } == 0 {
            return;
        }
        // Guest edits not yet processed (or processed but not yet settled: their gift/reprice
        // are applied after vanilla's own start call in the tick, 0x14039c4ba): start after them
        // (review findings 2 and 3).
        if st.plan_batch.is_some() || !st.plan_edits.is_empty() {
            if !st.start_deferred {
                mod_log!(
                    "Battle start waits for guest edits ({} queued, batch of player {:?} open).",
                    st.plan_edits.len(),
                    st.plan_batch.as_ref().map(|b| b.sender)
                );
            }
            st.start_deferred = true;
            return;
        }
        let min_cash = unsafe { rd::<f32>(rva::CONST_MIN_START_CASH) };
        let eps = unsafe { rd::<f32>(rva::CONST_GIFT_EPS) };
        let mut blockers = Vec::new();
        for g in st.active_guests() {
            let s = unsafe { current_slot(&st, g) };
            if s.cash_known && s.cash < min_cash {
                blockers.push(format!("player {g} cash {}", s.cash));
            }
            if s.partner_gtook + eps < s.gift {
                blockers.push(format!("player {g} has not taken gift {} (took {})", s.gift, s.partner_gtook));
            }
            if s.reprice != s.reprice_ack {
                blockers.push(format!("player {g} has not acknowledged reprice {} ({})", s.reprice, s.reprice_ack));
            }
        }
        if !blockers.is_empty() {
            mod_log!("Battle start waits: {}", blockers.join("; "));
            return;
        }
        unsafe { evict_resident(&mut st) };
        for g in st.active_guests() {
            let s = &mut st.planners[g as usize];
            s.start_cash = s.cash_known.then_some(s.cash);
        }
        // Vanilla copies the partner loadout mirror into its partner stock; give it the first guest's.
        if let Some(g) = st.active_guests().first() {
            let l = st.planners[*g as usize].loadout;
            unsafe { std::ptr::copy_nonoverlapping(l.as_ptr(), game::ptr_at::<u8>(rva::GUEST_LOADOUT_MIRROR), LOADOUT_BYTES) };
        }
        // Every guest is ready with matching settings: put vanilla's single partner gate in that
        // state. A mismatching READY handed to vanilla earlier cleared it, and the matching READYs
        // were not handed on (review finding 10).
        unsafe {
            wr::<u8>(rva::COOP_PEER_READY, 1);
            wr::<u64>(rva::COOP_PEER_SETTINGS, settings_hash());
        }
    }
    unsafe { orig(ctx) };
}

/// `coop_share` (`sub_140403370`) compares this machine with one partner and offers half the
/// difference: meaningless with 3+ players, so it is marked done (T2-12).
unsafe extern "C" fn detour_share_check(force: u8, ctx: *mut c_void) {
    let orig: FnShareCheck = unsafe { std::mem::transmute(ORIG_SHARE_CHECK.load(Ordering::Relaxed)) };
    let n = state::lock().active_player_count();
    if in_coop() && n > 2 && !state::vanilla_session() {
        unsafe { wr::<u8>(rva::COOP_SHARE_DONE, 1) };
        let mut st = state::lock();
        if !st.logged_share_skip {
            st.logged_share_skip = true;
            mod_log!("coop_share check skipped: {n} players (it only knows one partner).");
        }
        return;
    }
    unsafe { orig(force, ctx) };
}

/// REFUND ALL (`sub_14038ebe0`): in co-op vanilla then gives half the cash difference to the
/// partner. On a host with several guests "the partner" is whichever guest is resident, and on a
/// guest with 3+ players it is only the host, so that step is skipped there (the refund itself is
/// unchanged).
unsafe extern "C" fn detour_refund_all(ctx: *mut c_void) {
    let orig: FnCtxOnly = unsafe { std::mem::transmute(ORIG_REFUND_ALL.load(Ordering::Relaxed)) };
    // A guest with 3+ players would even out with the host only (review finding 11).
    let many = in_coop() && !state::vanilla_session() && {
        let st = state::lock();
        if is_host() { st.active_guests().len() > 1 } else { st.active_player_count() > 2 }
    };
    if !many {
        unsafe { orig(ctx) };
        return;
    }
    // The "partner cash known" flag the evening-out step needs (0x14038ec9x: host 0x7342e4,
    // guest 0x734578), cleared for the call only.
    let flag = if is_host() { rva::GUEST_CASH_KNOWN } else { rva::HOST_CASH_KNOWN_ON_GUEST };
    let known = unsafe { rd::<u8>(flag) };
    unsafe { wr::<u8>(flag, 0) };
    unsafe { orig(ctx) };
    unsafe { wr::<u8>(flag, known) };
}

pub unsafe fn install() -> Result<usize, String> {
    let pairs: &[(&str, usize, *mut c_void, &AtomicUsize)] = &[
        ("coop_tick", rva::FN_COOP_TICK, detour_coop_tick as *mut c_void, &ORIG_COOP_TICK),
        ("plan_local_tick", rva::FN_PLAN_LOCAL_TICK, detour_local_tick as *mut c_void, &ORIG_LOCAL_TICK),
        ("host_start", rva::FN_HOST_START, detour_host_start as *mut c_void, &ORIG_HOST_START),
        ("coop_share_check", rva::FN_COOP_SHARE_CHECK, detour_share_check as *mut c_void, &ORIG_SHARE_CHECK),
        ("refund_all", rva::FN_REFUND_ALL, detour_refund_all as *mut c_void, &ORIG_REFUND_ALL),
        ("reprice_calc", rva::FN_REPRICE_CALC, detour_reprice_calc as *mut c_void, &ORIG_REPRICE_CALC),
    ];
    for &(name, fn_rva, detour, slot) in pairs {
        let target = unsafe { game::ptr_at::<c_void>(fn_rva) };
        let orig = unsafe { MinHook::create_hook(target, detour).map_err(|e| format!("{name} hook: {e:?}"))? };
        slot.store(orig as usize, Ordering::SeqCst);
    }
    Ok(pairs.len())
}
