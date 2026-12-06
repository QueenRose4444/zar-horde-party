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
use crate::game::{self, rva, OdinDynArray, LOADOUT_BYTES};
use crate::hooks::{planning, transport};
use crate::mod_log;
use crate::plan::{self, PlanMsg, PlannerSlot, RecipientVals, StartMsg};
use crate::protocol::BattleTable;
use crate::state::{self, HostTickSnap, ModState};

type FnCoopTick = unsafe extern "C" fn(f32, *mut c_void);
type FnLocalTick = unsafe extern "C" fn(u8, *mut c_void);
type FnCtxOnly = unsafe extern "C" fn(*mut c_void);
type FnShareCheck = unsafe extern "C" fn(u8, *mut c_void);
type FnSettingsHash = unsafe extern "C" fn() -> u64;

static ORIG_COOP_TICK: AtomicUsize = AtomicUsize::new(0);
static ORIG_LOCAL_TICK: AtomicUsize = AtomicUsize::new(0);
static ORIG_HOST_START: AtomicUsize = AtomicUsize::new(0);
static ORIG_SHARE_CHECK: AtomicUsize = AtomicUsize::new(0);
static ORIG_REFUND_ALL: AtomicUsize = AtomicUsize::new(0);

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

/// Take the oldest sender's queued edits (in order), unless vanilla still has a batch pending.
unsafe fn take_batch(st: &mut ModState) -> Option<(u8, Vec<Vec<u8>>)> {
    let queued = unsafe { (*game::ptr_at::<OdinDynArray<u8>>(rva::EDIT_QUEUE)).len };
    let pending = unsafe { rd::<u8>(rva::COOP_EDITS_PENDING) } != 0;
    if queued > 0 || pending {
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

/// Work out each edit's money moves (and strip `owed` that belongs to another guest).
fn preprocess_batch(st: &mut ModState, sender: u8, edits: &mut [Vec<u8>], cash: Option<f32>) {
    let shared = shared(st);
    let mut running = cash;
    st.plan_transfers.clear();
    for e in edits.iter_mut() {
        let Some(mut m) = PlanMsg::decode(e) else { continue };
        let text = m.text_str();
        let info = plan::parse_edit_text(&text);
        let (t, strip) = plan::plan_transfer(m.a, sender, &info, &st.owners, running, shared);
        if strip {
            m.text = plan::strip_owed(&text).into_bytes();
            *e = m.encode();
        }
        if let Some(t) = t {
            mod_log!("Plan: edit #{} from player {sender} moves money: {:?}", m.a, t);
            st.plan_transfers.push(t);
        }
        if info.money.is_some() {
            running = info.money;
        }
    }
}

/// After vanilla processed `sender`'s batch: record ownership, refused seqs and money moves.
unsafe fn finish_batch(st: &mut ModState, sender: u8, before: &[String]) {
    let after = unsafe { game::read_string_list(rva::OWNED_LINES) };
    let removed = st.owners.apply_change(before, &after, sender);
    let refused = unsafe { live_refused() };
    unsafe { clear_live_refused() };
    st.planners[sender as usize].add_refused(&refused);
    let transfers = std::mem::take(&mut st.plan_transfers);
    let mut moved = false;
    for t in transfers {
        if refused.contains(&t.seq) {
            mod_log!("Plan: edit #{} from player {sender} was refused; its money move is dropped.", t.seq);
            continue;
        }
        if let Some((p, amt)) = t.charge {
            unsafe { add_to(st, p, Field::Reprice, amt) };
        }
        for (o, amt) in t.credit {
            if st.peers.get(o as usize).is_some_and(|p| p.active) {
                unsafe { add_to(st, o, Field::Gift, amt) };
            }
        }
        moved = true;
    }
    if moved {
        // The Plan for this batch is already out: send a fresh one with the new gift/reprice.
        unsafe { wr::<u8>(rva::COOP_RESEND_PLAN, 1) };
    }
    if !refused.is_empty() || !removed.is_empty() || before.len() != after.len() {
        mod_log!(
            "Plan: batch from player {sender} done: ack {}, refused {:?}, owned lines {} -> {}, removed {:?}; player {sender} owns {}.",
            unsafe { rd::<u32>(rva::COOP_ACK_EDIT) },
            refused,
            before.len(),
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
/// of guest builds the host's edit removed go to those builds' owners (T2-11).
unsafe fn finish_host_tick(st: &mut ModState, snap: HostTickSnap) {
    let (gift, rgift, reprice) = unsafe {
        (rd::<f32>(rva::COOP_GIFT), rd::<f32>(rva::COOP_RGIFT), rd::<f32>(rva::COOP_REPRICE))
    };
    let after = unsafe { game::read_string_list(rva::OWNED_LINES) };
    let removed = st.owners.apply_change(&snap.owned, &after, 0);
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
    let mut owners: Vec<u8> = removed
        .iter()
        .filter_map(|(_, o)| *o)
        .filter(|o| guests.contains(o))
        .collect();
    if owners.is_empty() && guests.len() == 1 {
        owners.push(guests[0]);
    }
    if dg != 0.0 || dr != 0.0 {
        if owners.is_empty() {
            mod_log!("WARN: host refund of guest builds (gift {dg}) has no known owner; not given.");
        } else {
            let n = owners.len() as f32;
            for o in &owners {
                let resident = st.plan_resident == Some(*o);
                if resident {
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
        if guests.len() == 1 {
            unsafe { add_to(st, guests[0], Field::Reprice, dp) };
        } else {
            // The reprice total covers every guest's units together; vanilla cannot say whose.
            mod_log!("Plan: reprice {dp} of guest units after a host edit not charged ({} guests).", guests.len());
        }
    }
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
    if st.plan_processing == Some(pid) {
        let live = unsafe { live_refused() };
        for r in live {
            if !v.refused.contains(&r) {
                v.refused.push(r);
            }
        }
        v.batch_refused = vanilla_flag != 0;
    }
    v
}

/// One guest's copy of a host Plan payload.
unsafe fn plan_for(st: &ModState, msg: &PlanMsg, pid: u8) -> Vec<u8> {
    let v = unsafe { recipient_vals(st, pid, msg.flag) };
    let text = plan::rewrite_plan_text(&msg.text_str(), pid, &st.owners, shared(st), &v);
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
/// per tick with that guest's planning values swapped in.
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
    let batch = {
        let mut st = state::lock();
        match unsafe { take_batch(&mut st) } {
            Some((sender, mut edits)) => {
                unsafe { make_resident(&mut st, sender) };
                let cash = {
                    let s = unsafe { current_slot(&st, sender) };
                    s.cash_known.then_some(s.cash)
                };
                preprocess_batch(&mut st, sender, &mut edits, cash);
                unsafe { clear_live_refused() };
                st.plan_processing = Some(sender);
                let before = unsafe { game::read_string_list(rva::OWNED_LINES) };
                Some((sender, edits, before))
            }
            None => {
                // One guest: keep it resident, so vanilla's 2-player paths (refund all, share
                // check) see that guest, exactly like vanilla 2P.
                let guests = st.active_guests();
                if guests.len() == 1 {
                    unsafe { make_resident(&mut st, guests[0]) };
                }
                None
            }
        }
    };
    let Some((sender, edits, before)) = batch else {
        unsafe { orig(dt, ctx) };
        return;
    };
    for e in edits {
        unsafe { feed_edit(sender, e, ctx) };
    }
    unsafe { orig(dt, ctx) };
    let mut st = state::lock();
    unsafe { finish_batch(&mut st, sender, &before) };
    st.plan_processing = None;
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
/// partner. On a host with several guests "the partner" is whichever guest is resident, so the host
/// skips that step there (the refund itself is unchanged).
unsafe extern "C" fn detour_refund_all(ctx: *mut c_void) {
    let orig: FnCtxOnly = unsafe { std::mem::transmute(ORIG_REFUND_ALL.load(Ordering::Relaxed)) };
    let many = is_host() && in_coop() && !state::vanilla_session() && state::lock().active_guests().len() > 1;
    if !many {
        unsafe { orig(ctx) };
        return;
    }
    let known = unsafe { rd::<u8>(rva::GUEST_CASH_KNOWN) };
    unsafe { wr::<u8>(rva::GUEST_CASH_KNOWN, 0) };
    unsafe { orig(ctx) };
    unsafe { wr::<u8>(rva::GUEST_CASH_KNOWN, known) };
}

pub unsafe fn install() -> Result<usize, String> {
    let pairs: &[(&str, usize, *mut c_void, &AtomicUsize)] = &[
        ("coop_tick", rva::FN_COOP_TICK, detour_coop_tick as *mut c_void, &ORIG_COOP_TICK),
        ("plan_local_tick", rva::FN_PLAN_LOCAL_TICK, detour_local_tick as *mut c_void, &ORIG_LOCAL_TICK),
        ("host_start", rva::FN_HOST_START, detour_host_start as *mut c_void, &ORIG_HOST_START),
        ("coop_share_check", rva::FN_COOP_SHARE_CHECK, detour_share_check as *mut c_void, &ORIG_SHARE_CHECK),
        ("refund_all", rva::FN_REFUND_ALL, detour_refund_all as *mut c_void, &ORIG_REFUND_ALL),
    ];
    for &(name, fn_rva, detour, slot) in pairs {
        let target = unsafe { game::ptr_at::<c_void>(fn_rva) };
        let orig = unsafe { MinHook::create_hook(target, detour).map_err(|e| format!("{name} hook: {e:?}"))? };
        slot.store(orig as usize, Ordering::SeqCst);
    }
    Ok(pairs.len())
}
