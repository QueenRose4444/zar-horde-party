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
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

use minhook::MinHook;

use crate::config::{AbsentBuildsMode, OwnershipMode};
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
/// `sub_14029dac0(plot, type, ctx)`: returns a bool in AL; the whole RAX is passed back.
type FnPlotPick = unsafe extern "C" fn(i64, u8, *mut c_void) -> u64;
type FnSyncOwnedLines =
    unsafe extern "C" fn(*const OdinSlice<OdinSlice<u8>>, *const OdinSlice<u8>, *mut c_void);

static ORIG_COOP_TICK: AtomicUsize = AtomicUsize::new(0);
static ORIG_LOCAL_TICK: AtomicUsize = AtomicUsize::new(0);
static ORIG_HOST_START: AtomicUsize = AtomicUsize::new(0);
static ORIG_SHARE_CHECK: AtomicUsize = AtomicUsize::new(0);
static ORIG_REFUND_ALL: AtomicUsize = AtomicUsize::new(0);
static ORIG_REPRICE_CALC: AtomicUsize = AtomicUsize::new(0);
static ORIG_PARTNER_INDEX: AtomicUsize = AtomicUsize::new(0);
/// Bypass the D-24 parked-line filter inside `detour_partner_index` while measuring unit values or
/// drawing the stats panel's "Owned by ... (away)" row.
static PARTNER_INDEX_RAW: AtomicBool = AtomicBool::new(false);
/// `rva::PLAN_INPUT_EDIT` as the running `FN_PLAN_LOCAL_TICK` read it (recorded on entry, before the
/// tick clears it): which of the tick's two `FN_TOUCH_GUARD` calls is running, the one whose nonzero
/// answer undoes the change (input) or the one that only logs it (no input).
static LOCAL_TICK_INPUT: AtomicBool = AtomicBool::new(false);
/// Set whenever the set of parked builds, reassigned lines, or `absent_builds` changes so the next
/// coop/local tick (or board resume) rebuilds vanilla's partner index with the updated view.
static PARTNER_INDEX_DIRTY: AtomicBool = AtomicBool::new(false);
/// Set whenever `st.owners` may hold live non-host lines missing from vanilla's real `OWNED_LINES`
/// (`0x7341a8`, e.g. after a D-24 host upgrade/move of an away build or a slot reclaim/rejoin) so
/// `sync_owned_lines_if_needed` pushes them back into real `OWNED_LINES` via `sub_1403b9fa0`.
static OWNED_LINES_DIRTY: AtomicBool = AtomicBool::new(false);
/// Set while `detour_host_start` is preparing and starting a battle so `detour_partner_index`
/// keeps all away builds as partner units (matching v0.1.2 battle state and hash).
static PARTNER_INDEX_FOR_BATTLE: AtomicBool = AtomicBool::new(false);
/// Last planning state observed in `detour_coop_tick` so returning from a battle/results screen to
/// planning marks the partner index dirty.
static LAST_COOP_TICK_PLANNING: AtomicBool = AtomicBool::new(false);

pub fn mark_partner_index_dirty() {
    PARTNER_INDEX_DIRTY.store(true, Ordering::SeqCst);
}

pub fn mark_owned_lines_dirty() {
    OWNED_LINES_DIRTY.store(true, Ordering::SeqCst);
}

/// Reset module-level partner-index flags when leaving a co-op session.
pub fn reset_session() {
    PARTNER_INDEX_RAW.store(false, Ordering::SeqCst);
    PARTNER_INDEX_DIRTY.store(false, Ordering::SeqCst);
    OWNED_LINES_DIRTY.store(false, Ordering::SeqCst);
    PARTNER_INDEX_FOR_BATTLE.store(false, Ordering::SeqCst);
    LAST_COOP_TICK_PLANNING.store(false, Ordering::SeqCst);
    *UNSPLIT_DELTAS.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// True while the stage is actively in planning (not in battle and not on results).
pub(crate) fn in_planning_now() -> bool {
    unsafe { rd::<u8>(rva::COOP_IN_BATTLE) == 0 && rd::<i64>(rva::BATTLE_PHASE) == 0 }
}

unsafe fn raw_partner_index_fn() -> FnCtxOnly {
    let addr = ORIG_PARTNER_INDEX.load(Ordering::Relaxed);
    let ptr = if addr != 0 { addr } else { game::base() + rva::FN_PARTNER_INDEX };
    unsafe { std::mem::transmute(ptr) }
}

/// Call vanilla's `FN_PARTNER_INDEX` directly without hiding parked builds.
pub unsafe fn call_orig_partner_index(ctx: *mut c_void) {
    let f = unsafe { raw_partner_index_fn() };
    let prev = PARTNER_INDEX_RAW.swap(true, Ordering::SeqCst);
    unsafe { f(ctx) };
    PARTNER_INDEX_RAW.store(prev, Ordering::SeqCst);
}

/// Rebuild vanilla's partner index using the active D-24 filter.
pub unsafe fn rebuild_partner_index(ctx: *mut c_void) {
    if ORIG_PARTNER_INDEX.load(Ordering::Relaxed) != 0 {
        unsafe { detour_partner_index(ctx) };
    } else {
        let f = unsafe { raw_partner_index_fn() };
        unsafe { f(ctx) };
    }
}

pub unsafe fn rebuild_partner_index_if_needed(ctx: *mut c_void) {
    if PARTNER_INDEX_DIRTY.swap(false, Ordering::SeqCst) {
        unsafe { rebuild_partner_index(ctx) };
    }
}

/// Host (B2b / D-24): if `st.owners` tracks any live non-host build line that vanilla dropped from
/// real `OWNED_LINES` (`0x7341a8`, e.g. a host-upgraded/moved away build), push it back into real
/// `OWNED_LINES` via vanilla's own `sub_1403b9fa0` (`FN_SYNC_OWNED_LINES`). That makes the line
/// genuinely owned in vanilla's host edit-apply (`sub_1403991b0`, which checks only `OWNED_LINES`)
/// and in all snapshot modes (`sub_1403c5880`), while `detour_partner_index` (tail-called by
/// `sub_1403b9fa0`) continues to hide parked lines during planning under `host_controls`.
///
/// Must be called on the main thread with no `state::lock()` held.
pub unsafe fn sync_owned_lines_if_needed(ctx: *mut c_void) {
    if ctx.is_null() || !is_host() || !in_coop() || state::vanilla_session() || !in_planning_now() {
        return;
    }
    if !OWNED_LINES_DIRTY.load(Ordering::SeqCst) {
        return;
    }
    if state::lock().owners.is_empty() {
        // Nothing to sync: never spin on an empty book.
        OWNED_LINES_DIRTY.store(false, Ordering::SeqCst);
        return;
    }
    let last_board = unsafe { *game::ptr_at::<OdinSlice<u8>>(rva::LAST_BOARD) };
    if last_board.data.is_null() || last_board.len <= 0 || last_board.len > 0x100_0000 {
        // `LAST_BOARD` not populated yet (e.g. first frame after battle/stage load): keep
        // `OWNED_LINES_DIRTY` set so we sync as soon as `LAST_BOARD` is written.
        return;
    }
    let board_text = String::from_utf8_lossy(unsafe { last_board.as_slice() }).into_owned();
    let board_live = plan::board_lines_of_text(&board_text);
    if board_live.is_empty() {
        return;
    }
    let owned_now = unsafe { game::read_string_list(rva::OWNED_LINES) };
    let desired = {
        let st = state::lock();
        st.owners.desired_vanilla_owned_lines(&owned_now, &board_live)
    };
    let Some((desired, added)) = desired else {
        OWNED_LINES_DIRTY.store(false, Ordering::SeqCst);
        state::lock().owners.clear_board_tracked_in(&owned_now);
        return;
    };
    // This attempt is used up either way: a later board change, rejoin or battle start marks the
    // flag again (no per-tick spin).
    OWNED_LINES_DIRTY.store(false, Ordering::SeqCst);
    // Vanilla's sync keeps only lines it finds verbatim on LAST_BOARD: if any line owned now is
    // not on the raw board text (stale board, zone drift), calling it would silently drop that
    // line from the real OWNED_LINES. Skip this attempt and say so.
    let raw_board: Vec<&str> = board_text.lines().map(|l| l.trim_end_matches('\r')).collect();
    let missing: Vec<&String> = owned_now
        .iter()
        .filter(|o| !raw_board.iter().any(|b| *b == o.trim_end_matches('\r')))
        .collect();
    if !missing.is_empty() {
        mod_log!(
            "D-24: OWNED_LINES sync skipped: {} owned line(s) not on the board text (first: {}).",
            missing.len(),
            missing[0]
        );
        return;
    }
    let slices: Vec<OdinSlice<u8>> = desired
        .iter()
        .map(|s| OdinSlice { data: s.as_ptr() as *mut u8, len: s.len() as isize })
        .collect();
    let list_slice = OdinSlice {
        data: slices.as_ptr() as *mut OdinSlice<u8>,
        len: slices.len() as isize,
    };
    let sync_fn: FnSyncOwnedLines =
        unsafe { std::mem::transmute(game::base() + rva::FN_SYNC_OWNED_LINES) };
    // Lock is NOT held: `sub_1403b9fa0` tail-calls `FN_PARTNER_INDEX` (`detour_partner_index`).
    unsafe { sync_fn(&list_slice, &last_board, ctx) };
    drop(slices);
    let after = unsafe { game::read_string_list(rva::OWNED_LINES) };
    let lost: Vec<&String> = owned_now.iter().filter(|o| !after.iter().any(|a| a == *o)).collect();
    if !lost.is_empty() {
        mod_log!("WARN: D-24: OWNED_LINES sync dropped {} owned line(s): {:?}", lost.len(), lost);
    }
    let new_in_after: Vec<String> = plan::multiset_minus(&after, &owned_now).into_iter().cloned().collect();
    let remaining_tracked = {
        let mut st = state::lock();
        st.owners.clear_board_tracked_in(&after);
        // If a guest edit batch is open while a host-upgraded away line was synced back into real
        // `OWNED_LINES`, add it to `b.before` so `finish_batch` does not attribute it to the batch
        // (copies counted).
        if let Some(b) = st.plan_batch.as_mut() {
            let add = plan::synced_base_additions(&b.before, &owned_now, &after);
            b.before.extend(add);
        }
        st.owners.board_tracked_len()
    };
    // `sub_1403b9fa0` already tail-called `detour_partner_index(ctx)`.
    PARTNER_INDEX_DIRTY.store(false, Ordering::SeqCst);
    mod_log!(
        "D-24: synced {}/{} line(s) into vanilla OWNED_LINES ({} -> {}); board_tracked remaining: {}.",
        new_in_after.len(),
        added.len(),
        owned_now.len(),
        after.len(),
        remaining_tracked
    );
    // Keep per-builder reprice baseline aligned with the updated real `OWNED_LINES`.
    unsafe { rebase_unit_values(ctx) };
}

/// True when the host should leave away (parked) builds out of its partner index / touch guard:
/// ONLY while planning under `absent_builds = host_controls` (never during a battle, so battle
/// state and hash stay identical to v0.1.2).
pub(crate) fn host_controls_parked_in_planning() -> bool {
    if PARTNER_INDEX_FOR_BATTLE.load(Ordering::Relaxed)
        || !in_planning_now()
        || !is_host()
        || !in_coop()
        || state::vanilla_session()
    {
        return false;
    }
    let st = state::lock();
    st.session_config.absent_builds == AbsentBuildsMode::HostControls && st.owners.has_parked()
}

/// Run a read-only vanilla function `f` with `OWNED_LINES` temporarily presenting the host's
/// effective guest-owned lines (`OwnerBook::effective_vanilla_owned_lines`):
/// - omits parked (away) lines ONLY when `hide_parked` is true (planning under `host_controls`);
/// - appends any live/board-tracked lines belonging to active guests (including lines returned to
///   a rejoining owner after a host upgrade/move), `GROUP`, `ORPHAN`, or non-hidden parked slots
///   (battle or `locked`) that vanilla previously dropped from `OWNED_LINES`.
/// Restores `arr.data` and `arr.len` immediately before returning. Safe ONLY for read-only vanilla
/// readers (`FN_PARTNER_INDEX`, `FN_TOUCH_GUARD`, `FN_COOP_SNAPSHOT`).
pub unsafe fn with_effective_owned_lines<R>(hide_parked: bool, f: impl FnOnce() -> R) -> R {
    let arr = unsafe { &mut *game::ptr_at::<OdinDynArray<OdinSlice<u8>>>(rva::OWNED_LINES) };
    let old_data = arr.data;
    let old_len = arr.len;
    let owned_now = unsafe { game::read_string_list(rva::OWNED_LINES) };
    let board_live = plan::board_lines_of_text(&unsafe { read_last_board() });
    let (keep, extra) = {
        let st = state::lock();
        st.owners.effective_vanilla_owned_lines(&owned_now, &board_live, hide_parked)
    };
    if keep.iter().all(|&k| k) && extra.is_empty() {
        return f();
    }
    let existing = if !old_data.is_null() && old_len > 0 && old_len <= 100_000 {
        unsafe { std::slice::from_raw_parts(old_data, old_len as usize) }
    } else {
        &[]
    };
    let mut temp: Vec<OdinSlice<u8>> = Vec::with_capacity(existing.len() + extra.len());
    if existing.len() == keep.len() {
        for (slice, &k) in existing.iter().zip(&keep) {
            if k {
                temp.push(*slice);
            }
        }
    } else {
        temp.extend_from_slice(existing);
    }
    for s in &extra {
        temp.push(OdinSlice { data: s.as_ptr() as *mut u8, len: s.len() as isize });
    }
    arr.data = if temp.is_empty() { old_data } else { temp.as_mut_ptr() };
    arr.len = temp.len() as isize;
    let out = f();
    arr.data = old_data;
    arr.len = old_len;
    drop(temp);
    drop(extra);
    out
}

/// Run a read-only vanilla function `f` with `extra` lines temporarily appended to a stack-backed
/// view of `OWNED_LINES` (restoring `arr.data` and `arr.len` immediately). Safe ONLY for vanilla
/// readers that never mutate or reallocate `OWNED_LINES` (e.g. `FN_PARTNER_INDEX`, `FN_COOP_SNAPSHOT`).
pub unsafe fn with_extra_owned_lines<R>(extra: &[String], f: impl FnOnce() -> R) -> R {
    if extra.is_empty() {
        return f();
    }
    let arr = unsafe { &mut *game::ptr_at::<OdinDynArray<OdinSlice<u8>>>(rva::OWNED_LINES) };
    let old_data = arr.data;
    let old_len = arr.len;
    let existing = if !old_data.is_null() && old_len > 0 && old_len <= 100_000 {
        unsafe { std::slice::from_raw_parts(old_data, old_len as usize) }
    } else {
        &[]
    };
    let mut temp: Vec<OdinSlice<u8>> = Vec::with_capacity(existing.len() + extra.len());
    temp.extend_from_slice(existing);
    for s in extra {
        temp.push(OdinSlice { data: s.as_ptr() as *mut u8, len: s.len() as isize });
    }
    arr.data = temp.as_mut_ptr();
    arr.len = temp.len() as isize;
    let out = f();
    arr.data = old_data;
    arr.len = old_len;
    drop(temp);
    out
}

/// Measure total value of all parked (away players') units currently on the board (D-24), using
/// vanilla's own unit-value sum with parked lines temporarily included vs excluded.
pub unsafe fn measure_parked_units_value(ctx: *mut c_void) -> f32 {
    if !is_host() || !in_coop() || state::vanilla_session() || !state::lock().owners.has_parked() {
        return 0.0;
    }
    let own_fn: FnOwnUnitsValue = unsafe { std::mem::transmute(game::base() + rva::FN_OWN_UNITS_VALUE) };
    let with_parked_as_partner = unsafe {
        with_effective_owned_lines(false, || {
            call_orig_partner_index(ctx);
            own_fn(ctx)
        })
    };
    let without_parked = unsafe {
        with_effective_owned_lines(true, || {
            call_orig_partner_index(ctx);
            own_fn(ctx)
        })
    };
    unsafe { rebuild_partner_index(ctx) };
    ((without_parked - with_parked_as_partner) as f32).max(0.0)
}

unsafe extern "C" fn detour_partner_index(ctx: *mut c_void) {
    let orig = unsafe { raw_partner_index_fn() };
    if PARTNER_INDEX_RAW.load(Ordering::Relaxed) || !is_host() || !in_coop() || state::vanilla_session() {
        unsafe { orig(ctx) };
        return;
    }
    let hide_parked = host_controls_parked_in_planning();
    unsafe { with_effective_owned_lines(hide_parked, || orig(ctx)) };
}

unsafe fn read_last_board() -> String {
    let s = unsafe { *game::ptr_at::<OdinSlice<u8>>(rva::LAST_BOARD) };
    if s.data.is_null() || s.len <= 0 || s.len > 0x100_0000 {
        return String::new();
    }
    String::from_utf8_lossy(unsafe { s.as_slice() }).into_owned()
}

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
pub(crate) unsafe fn evict_resident(st: &mut ModState) {
    if let Some(r) = st.plan_resident.take() {
        let mut s = std::mem::take(&mut st.planners[r as usize]);
        unsafe { live_into(&mut s) };
        st.planners[r as usize] = s;
    }
    unsafe { slot_into_live(&PlannerSlot::default()) };
}

/// A guest's planning cash as the host knows it from its edits (live if resident), with the
/// timestamp (`transport::now_ms()`) when that mirror was last updated (F13).
pub(crate) unsafe fn known_cash_with_time(st: &ModState, pid: u8) -> Option<(f32, u64)> {
    if pid == 0 || pid as usize >= st.planners.len() {
        return None;
    }
    let s = unsafe { current_slot(st, pid) };
    s.cash_known.then_some((s.cash, s.cash_at_ms))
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
/// minimum-cash check), `restore_cash` (F15, after the continue's initial rescale tick), and the
/// sale base in step until the guest's next edit reports it.
pub unsafe fn guests_cash_moved(delta: f32) {
    let now = transport::now_ms();
    let mut st = state::lock();
    let skip_restore = std::mem::take(&mut st.skip_next_restore_move);
    for g in st.active_guests() {
        let idx = g as usize;
        if st.plan_resident == Some(g) {
            if unsafe { rd::<u8>(rva::GUEST_CASH_KNOWN) } != 0 {
                unsafe { wr(rva::GUEST_CASH_MIRROR, rd::<f32>(rva::GUEST_CASH_MIRROR) + delta) };
                st.planners[idx].cash_at_ms = now;
            }
        } else if st.planners[idx].cash_known {
            st.planners[idx].cash += delta;
            st.planners[idx].cash_at_ms = now;
        }
        // F15: keep pending `restore_cash` aligned with later rescales under Recompute.
        if !skip_restore
            && let Some(rc) = st.planners[idx].restore_cash.as_mut()
        {
            *rc += delta;
        }
        if let Some(b) = st.planners[idx].sale_base.as_mut() {
            *b += delta;
        }
    }
    // An open batch's edits were moved into the old count when fed; vanilla sets the mirror from
    // them later, so this move is put back when the batch finishes (review finding 2).
    if let Some(b) = st.plan_batch.as_mut().filter(|b| !b.orphaned) {
        b.cash_moved += delta;
    }
}

/// The stage-cash term of a guest's money for `n` players (what a rescale moves, see
/// `planning::money_rescale_tick`), for `plan::frame_offset`. No lock taken.
fn guest_cash_term(cfg: &crate::config::ModConfig, n: usize, ctx: *mut c_void) -> f32 {
    unsafe { planning::orig_calc_stage_money(cfg.per_player_grant_share(n), 1.0, ctx) }
}

// ---------------------------------------------------------------- edits

/// Host: hold a guest's PLAN_EDIT back; vanilla gets one sender's batch per coop tick.
pub fn queue_edit(sender: u8, payload: &[u8]) {
    let mut st = state::lock();
    if let (Some(m), Some(slot)) = (PlanMsg::decode(payload), st.planners.get_mut(sender as usize)) {
        slot.note_edit_seq(m.a);
    }
    st.plan_edits.push_back((sender, payload.to_vec()));
}

/// Host: a guest's MONEY_FRAME (its money is now for `n` players), in order with its edits.
pub fn queue_money_frame(sender: u8, n: usize) {
    let mut st = state::lock();
    let held = st.plan_edits.iter().any(|(s, _)| *s == sender);
    st.queue_money_frame(sender, n);
    if crate::logger::verbose() {
        mod_log!("Plan: player {sender}'s money is now for {n} players{}.", if held { " (after its held-back edits)" } else { "" });
    }
}

/// Host: a guest asked for the plan again (PLAN_WANT): vanilla clears its refused list, so clear
/// that guest's. B-DUP: its edits from now on are made on the Plan it gets next
/// (`PlannerSlot::plan_wanted`).
pub fn on_plan_want(sender: u8) {
    let mut st = state::lock();
    if (sender as usize) < st.planners.len() {
        st.planners[sender as usize].refused.clear();
        let n = st.planners[sender as usize].plan_wanted();
        if n > 0 {
            mod_log!("Plan: player {sender} asked for the plan: {n} refused copies forgotten (B-DUP).");
        }
    }
}

/// Host: a guest's PLAN_APPLIED: vanilla on that guest applied the `plan_no`th Plan the host sent
/// it when its edit seq was `edit_seq` (`planning::report_plan_applied`). B-DUP: the copies
/// refused before that Plan was sent are off its board from then on (`PlannerSlot::plan_applied`).
pub fn on_plan_applied(sender: u8, plan_no: u32, edit_seq: u32) {
    let mut st = state::lock();
    let Some(slot) = st.planners.get_mut(sender as usize).filter(|_| sender != 0) else { return };
    let (held, sent) = (slot.dup_refused.len(), slot.plans_sent);
    let n = slot.plan_applied(plan_no, edit_seq);
    if n > 0 || (held > 0 && crate::logger::verbose()) {
        mod_log!(
            "Plan: player {sender} applied Plan no. {plan_no} of {sent} sent to it, at its edit #{edit_seq}: {n} of {held} refused copies forgotten (B-DUP)."
        );
    }
}

/// Host, every coop tick: B-DUP fallback for guests that never send PLAN_APPLIED
/// (`plan::DUP_REFUSED_FALLBACK_MS`).
fn forget_stale_dup(st: &mut ModState, now_ms: u64) {
    for (pid, slot) in st.planners.iter_mut().enumerate().skip(1) {
        let n = slot.forget_stale_dup(now_ms);
        if n > 0 {
            mod_log!(
                "Plan: player {pid} has not said which Plans it applied: {n} refused copies forgotten after {} ms (B-DUP fallback).",
                plan::DUP_REFUSED_FALLBACK_MS
            );
        }
    }
}

/// Coop ticks in a row with vanilla's edit queue empty but its pending flag still set.
static STALE_PENDING_TICKS: AtomicU32 = AtomicU32::new(0);
/// Ticks after which a pending flag with nothing queued no longer holds edits back (~2 s).
const STALE_PENDING_GRACE: u32 = 120;

/// Once per host coop tick, before the queue state is read (review finding 11).
unsafe fn note_pending_flag() {
    let queued = unsafe { (*game::ptr_at::<OdinDynArray<u8>>(rva::EDIT_QUEUE)).len };
    let pending = unsafe { rd::<u8>(rva::COOP_EDITS_PENDING) } != 0;
    if queued <= 0 && pending {
        if STALE_PENDING_TICKS.fetch_add(1, Ordering::Relaxed) + 1 == STALE_PENDING_GRACE {
            mod_log!(
                "Plan: vanilla's pending flag has stayed set for {STALE_PENDING_GRACE} ticks with no edit queued; edits are no longer held back for it."
            );
        }
    } else {
        STALE_PENDING_TICKS.store(0, Ordering::Relaxed);
    }
}

/// Vanilla's edit queue (0x734128) is empty and no edits are flagged pending (0x7345a8). The
/// flag is also set by messages that queue no edit and is cleared only by vanilla's edit branch:
/// once the queue itself has been empty for `STALE_PENDING_GRACE` ticks, the queue alone counts
/// (every edit fed was processed; vanilla's own start still waits for the flag).
unsafe fn vanilla_queue_drained() -> bool {
    let queued = unsafe { (*game::ptr_at::<OdinDynArray<u8>>(rva::EDIT_QUEUE)).len };
    let pending = unsafe { rd::<u8>(rva::COOP_EDITS_PENDING) } != 0;
    queued <= 0 && (!pending || STALE_PENDING_TICKS.load(Ordering::Relaxed) >= STALE_PENDING_GRACE)
}

/// Watchdog for an open batch (review finding 11): vanilla drains its edit queue only in its edit
/// branch, which it skips while the host's UI is busy, and its own battle start waits for the
/// same queue (0x140363f0d). That wait is vanilla's and is kept (ending it early would give
/// vanilla's later processing of these edits to another guest's values); a WARN line after 10 s
/// and every 30 s after shows a stuck one. A pending flag left set with nothing queued is handled
/// in `vanilla_queue_drained`. Nothing of vanilla's is changed, so no machine's board moves.
unsafe fn batch_watchdog(b: &mut PlanBatch) {
    const WARN_AFTER_MS: u64 = 10_000;
    const WARN_EVERY_MS: u64 = 30_000;
    let open_ms = transport::now_ms().saturating_sub(b.opened_ms);
    if open_ms < WARN_AFTER_MS {
        return;
    }
    let step = (open_ms - WARN_AFTER_MS) / WARN_EVERY_MS + 1;
    if step != b.warned {
        b.warned = step;
        let queued = unsafe { (*game::ptr_at::<OdinDynArray<u8>>(rva::EDIT_QUEUE)).len };
        let pending = unsafe { rd::<u8>(rva::COOP_EDITS_PENDING) } != 0;
        mod_log!(
            "WARN: player {}'s edits have waited {} s for vanilla's edit branch ({} coop ticks; {queued} queued, pending flag {pending}): the host's UI is busy.",
            b.sender,
            open_ms / 1000,
            b.waited
        );
    }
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
    /// The sender's money frame after this batch's MONEY_FRAME notes.
    frame: Option<usize>,
    /// Edits whose money was moved into the host's count.
    converted: usize,
    /// B-DUP notices for the sender, sent once vanilla has answered the batch.
    notices: Vec<String>,
    /// B-DUP: the sender's refused copies to remember after this batch (`plan::RefusedCopy`).
    dup_refused: Vec<plan::RefusedCopy>,
}

impl PreBatch {
    /// The highest edit seq of the batch (every edit in it was judged).
    fn judged(&self) -> Option<u32> {
        self.edit_bases.iter().map(|(s, _)| *s).max()
    }
}

/// The host's player count its guest cash mirrors are for, and the stage-cash term per count
/// (None in `money_rescale = keep`: nobody's money moves on a count change).
type Frames<'a> = Option<(usize, &'a dyn Fn(usize) -> f32)>;

/// Work out each edit's money moves (owed redirect, shared-mode sale) and refuse the edits whose
/// money cannot be told apart (T2-11, T2-16, review finding 7). `edits` may hold the sender's
/// MONEY_FRAME notes between its edits: each edit's money is moved into the host's count from the
/// count the guest's money was for when it sent that edit (review finding 2).
/// B-DUP: an edit that adds an exact copy of a line someone else owns on `board` (the host's board
/// lines; `owned` = its owned list) is refused, with a notice for the sender (`plan::DupGuard`), and
/// remembered (`PreBatch::dup_refused`); so is a removal of a refused copy's line beyond the copies
/// the sender holds, made before the sender applied a Plan that refuses it (review finding 2: a
/// refused copy sold in the next batch; the window ends on the guest's PLAN_APPLIED,
/// `on_plan_applied`).
fn preprocess_batch(st: &ModState, sender: u8, edits: Vec<Vec<u8>>, frames: Frames, board: &[String], owned: &[String]) -> PreBatch {
    let shared = shared(st);
    let slot = &st.planners[sender as usize];
    let mut dups = plan::DupGuard::new(board, owned, &st.owners).remembering(slot.dup_refused.clone());
    // The book as the batch's accepted edits leave it: a later edit's removals are judged after
    // the earlier ones (Gemini review of v0.1.8 finding 6: a second sale of `[1, 2]` was taken as
    // the seller's own again).
    let mut book = st.owners.clone();
    let present_guests = st.active_guests();
    let mut base = SaleBase { money: slot.sale_base, gtook: slot.seen_gtook, rtook: slot.seen_rtook };
    let mut out = PreBatch {
        fed: Vec::new(),
        adds: Vec::new(),
        removes: Vec::new(),
        transfers: Vec::new(),
        mod_refused: Vec::new(),
        edit_bases: Vec::new(),
        last: base,
        frame: slot.money_n,
        converted: 0,
        notices: Vec::new(),
        dup_refused: Vec::new(),
    };
    for e in edits {
        if let Some(n) = crate::protocol::decode_money_frame(&e) {
            out.frame = Some(n);
            continue;
        }
        let Some(mut m) = PlanMsg::decode(&e) else {
            out.fed.push(e);
            continue;
        };
        let mut e = e;
        let mut text = m.text_str();
        let mut info = plan::parse_edit_text(&text);
        if let (Some((host_n, cash_for)), Some(money)) = (frames, info.money) {
            let off = plan::frame_offset(Some(host_n), out.frame, cash_for);
            if off != 0.0 {
                info.money = Some(money + off);
                text = plan::set_money(&text, money + off);
                m.text = text.clone().into_bytes();
                e = m.encode();
                out.converted += 1;
                mod_log!(
                    "Plan: edit #{} from player {sender} was sent for {:?} players; money {money} -> {} for the host's {host_n}.",
                    m.a,
                    out.frame,
                    money + off
                );
            }
        }
        out.edit_bases.push((m.a, base));
        dups.at_edit(m.a);
        let decision = match dups.check(sender, &info) {
            Some(why) => {
                let reason = match &why {
                    plan::DupRefusal::Copies { line, owner } => {
                        let who = owner.map_or_else(|| "another player".to_string(), |o| st.name_of(o));
                        mod_log!(
                            "Plan: edit #{} from player {sender} adds an exact copy of {who}'s {} (owner {owner:?}): refused (B-DUP).",
                            m.a,
                            plan::line_kind(line)
                        );
                        out.notices.push(crate::players::duplicate_notice(&who, line));
                        "it copies another player's build exactly (B-DUP)"
                    }
                    plan::DupRefusal::RemovesRefused { line } => {
                        mod_log!(
                            "Plan: edit #{} from player {sender} removes the {} copy the host refused, made before it applied a Plan that says so; the copy left is not its own: refused (B-DUP).",
                            m.a,
                            plan::line_kind(line)
                        );
                        "it removes a copy the host refused (B-DUP)"
                    }
                };
                dups.refuse(&why, sender, m.a, &info);
                EditDecision::Refuse(reason)
            }
            None => plan::decide_edit(m.a, sender, &info, &text, &book, base, shared, &present_guests),
        };
        if !matches!(decision, EditDecision::Refuse(_)) {
            out.adds.extend(info.added.iter().cloned());
            out.removes.extend(info.removed.iter().cloned());
            dups.apply(sender, &info);
            // Only removals: a new line's builder is `finish_batch`'s to work out (a cut piece keeps
            // the cut line's builder), and a line the book does not know is judged as before.
            book.take_removals(&info.removed, sender);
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
    out.dup_refused = dups.into_memory();
    out
}

/// After vanilla processed `b`'s edits: record ownership, refused seqs and money moves. Returns the
/// owner keys whose owned lines the batch added, removed or re-owned (B-REPRICE: a sale or a move,
/// not a reprice).
unsafe fn finish_batch(st: &mut ModState, b: PlanBatch) -> Vec<u8> {
    let sender = b.sender;
    // A sender who left while its batch was open (review finding 4): even if a newcomer has its
    // slot now, the batch's new lines are nobody's and nothing of it goes to that slot.
    let active = !b.orphaned && st.peers.get(sender as usize).is_some_and(ModState::is_player);
    if b.orphaned {
        mod_log!("Plan: batch of player {sender}, who left before vanilla processed it, finished as nobody's.");
    }
    let after = unsafe { game::read_string_list(rva::OWNED_LINES) };
    // B-REPRICE: each line's builder before the book takes the batch in.
    let keyed_before = keyed_lines(st, &b.before);
    let board_now = if st.owners.has_board_tracked() {
        plan::board_lines_of_text(&unsafe { read_last_board() })
    } else {
        Vec::new()
    };
    let eff_before = st.owners.batch_effective_before(&b.before, &b.removes, &board_now);
    let removed = st.owners.apply_change(&eff_before, &after, if active { sender } else { ORPHAN });
    // Prune any remaining board-tracked lines (e.g. a reassigned host-upgraded build the returning
    // guest just sold or upgraded) that are no longer present on `LAST_BOARD`.
    if st.owners.has_board_tracked()
        && !board_now.is_empty()
        && st.owners.prune_to_board(&after, &board_now)
    {
        mark_partner_index_dirty();
    }
    let touched = plan::owners_with_changed_lines(&keyed_before, &keyed_lines(st, &after));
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
    if let Some(&m) = b.mod_refused.iter().max().filter(|_| active) {
        if st.plan_resident == Some(sender) {
            unsafe { wr::<u32>(rva::COOP_ACK_EDIT, rd::<u32>(rva::COOP_ACK_EDIT).max(m)) };
        } else {
            st.planners[sender as usize].ack = st.planners[sender as usize].ack.max(m);
        }
    }
    if active {
        // Vanilla set the cash mirror from the batch's edits, which were for the host's count
        // when they were fed; a rescale since then is put back (review finding 2).
        if b.cash_moved != 0.0 && b.fed > 0 {
            if st.plan_resident == Some(sender) {
                if unsafe { rd::<u8>(rva::GUEST_CASH_KNOWN) } != 0 {
                    unsafe { wr(rva::GUEST_CASH_MIRROR, rd::<f32>(rva::GUEST_CASH_MIRROR) + b.cash_moved) };
                }
            } else if st.planners[sender as usize].cash_known {
                st.planners[sender as usize].cash += b.cash_moved;
            }
        }
        let slot = &mut st.planners[sender as usize];
        if b.fed > 0 && b.last.money.is_some() {
            // F13: record when the edit mirror was last refreshed so `guest_cash` can pick the
            // newer of this mirror and the guest's `CASH_REPORT`.
            slot.cash_at_ms = transport::now_ms();
            if slot.restore_cash.take().is_some() {
                // Vanilla clears its restored gmoney flag on the first guest edit with money
                // (0x14039bdf5); this guest's own restore cash is done the same way.
                mod_log!("Co-op save: player {sender} has its restored cash; its Plans stop carrying gmoney.");
            }
        }
        slot.add_refused(&refused);
        // The guest undoes a refused edit after it may have sent later ones (review finding 7c).
        let bal = plan::balance_after_batch(&b.edit_bases, b.last, &refused);
        slot.sale_base = bal.money.map(|m| m + b.cash_moved);
        slot.seen_gtook = bal.gtook;
        slot.seen_rtook = bal.rtook;
    }
    let (ok, dropped) = plan::accepted_transfers(b.transfers, &refused);
    for t in &dropped {
        mod_log!("Plan: edit #{} from player {sender} was refused; its money move is dropped.", t.seq);
    }
    let guests = st.active_guests();
    let moves = plan::batch_money_moves(&ok, sender, active, &guests);
    let moved = !moves.is_empty();
    for (p, field, amt) in moves {
        let f = match field {
            plan::MoneyField::Gift => Field::Gift,
            plan::MoneyField::Reprice => Field::Reprice,
        };
        unsafe { add_to(st, p, f, amt) };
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
    touched
}

/// Feed one queued edit to vanilla's case 0xe (appends to 0x734128, sets 0x7345a8).
unsafe fn feed_edit(sender: u8, mut payload: Vec<u8>, ctx: *mut c_void) {
    state::lock().current_msg_sender = sender;
    unsafe { planning::call_orig_handle_msg(&mut payload, ctx) };
}

// ---------------------------------------------------------------- the host's own planning tick

/// Attribute what the host's own planning tick added to the resident's gift/rgift/reprice: refunds
/// of guest builds the host's edit removed go to those builds' owners (T2-11), refunds of away
/// (parked) players' builds split equally among every present player (F16, D-24), host upgrades
/// and moves of away builds preserve their away owner (D-24), and the reprice of guest units goes
/// to each unit's owner (review finding 6).
unsafe fn finish_host_tick(st: &mut ModState, snap: HostTickSnap, board_override: Option<Vec<String>>) {
    let (gift, rgift, reprice) = unsafe {
        (rd::<f32>(rva::COOP_GIFT), rd::<f32>(rva::COOP_RGIFT), rd::<f32>(rva::COOP_REPRICE))
    };
    let money_now = unsafe { rd::<f32>(rva::LOCAL_MONEY) };
    let stage = unsafe { rd::<i64>(rva::CAMPAIGN_STAGE) };
    let zones_len_now = unsafe { rd::<i64>(rva::ZONES_LEN) };
    let after = unsafe { game::read_string_list(rva::OWNED_LINES) };
    let board_after = board_override.unwrap_or_else(|| plan::board_lines_of_text(&unsafe { read_last_board() }));
    // With a guest batch open, the re-derived owned list can already show the batch's queued
    // edits (vanilla's board holds them before its edit branch runs; seen live: a batch kept
    // waiting by the host's zone drawing ended with its zone owned by nobody). Keep those out of
    // the host's change, and measure the batch from the list after the host's change (review
    // finding 4). Host ticks can run several times while a batch waits.
    let (host_before, host_after, batch_adds) = match st.plan_batch.as_ref() {
        Some(b) => {
            let (hb, ha) = plan::host_change_lists(&snap.owned, &after, &b.adds, &b.removes, &b.before);
            (hb, ha, b.adds.clone())
        }
        None => (snap.owned.clone(), after, Vec::new()),
    };
    let host_controls = st.session_config.absent_builds == AbsentBuildsMode::HostControls;
    // Expire any stale pending away-build refund or zone confirmation before checking move fallback.
    if !host_controls || !st.owners.has_parked() || st.parked_refund_pending.is_some_and(|p| p.stage != stage) {
        st.parked_refund_pending = None;
    }
    if !host_controls || !st.owners.has_parked() || st.pending_zone_confirm.as_ref().is_some_and(|c| c.stage != stage) {
        st.pending_zone_confirm = None;
    }
    let pending_refund_amt = st.parked_refund_pending.map_or(0.0, |p| p.amount);
    let confirm_delta = st
        .pending_zone_confirm
        .as_ref()
        .map_or(0.0, |c| (money_now - c.last_money).max(0.0));
    let allow_move_fallback =
        (money_now - snap.money) <= 0.5 && pending_refund_amt <= 0.5 && confirm_delta <= 0.5;
    let hc = st.owners.apply_host_change(
        &host_before,
        &host_after,
        &snap.board,
        &board_after,
        &batch_adds,
        host_controls,
        allow_move_fallback,
    );
    if !hc.parked_updated.is_empty() {
        mod_log!(
            "D-24: host upgraded/moved {} away build(s); ownership kept: {:?}.",
            hc.parked_updated.len(),
            hc.parked_updated
                .iter()
                .map(|(old, new, o)| (plan::line_kind(old).to_string(), plan::line_kind(new).to_string(), *o))
                .collect::<Vec<_>>()
        );
        unsafe { wr::<u8>(rva::COOP_RESEND_PLAN, 1) };
        mark_partner_index_dirty();
        mark_owned_lines_dirty();
    } else if hc.board_changed && st.owners.has_board_tracked() {
        mark_owned_lines_dirty();
    }
    if let Some(old) = st.plan_batch.as_ref().map(|b| b.before.clone()) {
        let base = plan::batch_base_after_host_tick(&old, &host_before, &host_after, &st.owners);
        if let Some(b) = st.plan_batch.as_mut() {
            b.before = base;
        }
    }
    let split = st.reprice_split.take();
    let unsplit_deltas = UNSPLIT_DELTAS.lock().unwrap_or_else(|e| e.into_inner()).take();
    let (dg, dr, dp) = (gift - snap.gift, rgift - snap.rgift, reprice - snap.reprice);
    // Take vanilla's own change to the resident guest's values back now, before anything below
    // adds to them: the split of an away build's refund (`add_to` -> `COOP_GIFT` for the resident)
    // used to run first and be wiped by this reset when the same tick also had a vanilla reprice
    // (`dp != 0`), so the resident guest lost its share (v0.1.6 live: 279.02 of an 837.07 refund).
    // Everything vanilla did here is handed out again below from `dg`, `dr` and `dp`.
    if dg != 0.0 || dr != 0.0 || dp != 0.0 {
        unsafe {
            wr(rva::COOP_GIFT, snap.gift);
            wr(rva::COOP_RGIFT, snap.rgift);
            wr(rva::COOP_REPRICE, snap.reprice);
        }
    }
    let guests = st.active_guests();
    let has_parked_now = st.owners.has_parked();

    // D-24: with away builds as partner units (`absent_builds = locked`, `hide_parked` false),
    // vanilla's reprice `r` holds an away builder's share and no one's cash moved: credit it to
    // their waiting parked money. With them hidden (`host_controls`), vanilla paid that share to
    // the host's own cash in the zone rebuild before this tick, and `detour_zone_rebuild` moves it
    // right there (T-76, v0.1.5); `plan_host_reprice` leaves it out so it can't move twice.
    let reprice_plan = split.as_ref().map(|sp| {
        let parked_slots: Vec<u8> = st
            .saves
            .as_ref()
            .map(|s| s.parked.keys().copied().collect())
            .unwrap_or_default();
        let excluded = plan::excluded_parked_reprice_owners(&hc.parked_removed, &hc.parked_updated);
        plan::plan_host_reprice(sp, &guests, &parked_slots, &excluded)
    });
    if let Some(rp) = reprice_plan.as_ref()
        && !rp.parked_money_deltas.is_empty()
    {
        let mut applied = Vec::with_capacity(rp.parked_money_deltas.len());
        if let Some(s) = st.saves.as_mut() {
            for &(slot, cash_delta) in &rp.parked_money_deltas {
                if let Some((cash, carry, granted)) = s.adjust_parked_money(slot, cash_delta) {
                    applied.push((slot, cash_delta, cash, carry, granted));
                }
            }
        }
        if !applied.is_empty() {
            mod_log!(
                "D-24: away reprice applied to parked money: {:?} (away builds were partner units; host cash unchanged).",
                applied
                    .iter()
                    .map(|&(slot, d, cash, carry, granted)| {
                        format!(
                            "slot {slot}: {d:+.2} -> {}={:.2}",
                            if granted { "cash" } else { "carry" },
                            if granted { cash } else { carry }
                        )
                    })
                    .collect::<Vec<_>>()
            );
        }
    }

    // D-24: when the host sells an away player's build while `absent_builds = host_controls`,
    // `FN_PARTNER_INDEX` hid that build from vanilla so vanilla treated it as the host's own and
    // credited `LOCAL_MONEY` directly (`dg == 0`). Split that refund equally across host + guests.
    // Never fall back to an unrelated host money diff: if the refund can't be known, log and skip.
    if dg == 0.0 && dr == 0.0 && !hc.parked_removed.is_empty() && host_controls {
        let tick_delta = (money_now - snap.money).max(0.0);
        let from_pending = plan::resolve_parked_refund(
            &mut st.parked_refund_pending,
            stage,
            host_controls,
            has_parked_now,
            hc.board_changed,
            true,
            tick_delta,
        );
        let from_confirm = plan::resolve_zone_confirm(
            &mut st.pending_zone_confirm,
            stage,
            host_controls,
            has_parked_now,
            hc.board_changed,
            &hc.parked_removed,
            money_now,
            zones_len_now,
        );
        match from_pending.or(from_confirm) {
            Some(refund) if !guests.is_empty() => {
                let team = 1 + guests.len();
                let each = (f64::from(refund) / team as f64) as f32;
                let give_guests = each * guests.len() as f32;
                unsafe { wr::<f32>(rva::LOCAL_MONEY, money_now - give_guests) };
                for &g in &guests {
                    unsafe { add_to(st, g, Field::Gift, each) };
                }
                unsafe { wr::<u8>(rva::COOP_RESEND_PLAN, 1) };
                mod_log!(
                    "D-24: host sold away build(s) (refund {refund:.2}): host keeps {each:.2}, each of {} guest(s) gets {each:.2}.",
                    guests.len()
                );
            }
            Some(_) => {}
            None => {
                mod_log!(
                    "WARN: D-24: host removed {} away build(s) but refund amount could not be determined (tick_delta={tick_delta:.2}); not split.",
                    hc.parked_removed.len()
                );
            }
        }
        mark_partner_index_dirty();
    } else if !hc.parked_removed.is_empty() {
        // Consumed by the vanilla `dg`/`dr` split below (or `host_controls == false`).
        st.parked_refund_pending = None;
        st.pending_zone_confirm = None;
    } else {
        // No parked removal this tick: tick down / expire any stale pending refund and refresh or
        // expire any open away-zone confirm baseline.
        let _ = plan::resolve_parked_refund(
            &mut st.parked_refund_pending,
            stage,
            host_controls,
            has_parked_now,
            hc.board_changed,
            false,
            0.0,
        );
        let _ = plan::resolve_zone_confirm(
            &mut st.pending_zone_confirm,
            stage,
            host_controls,
            has_parked_now,
            hc.board_changed,
            &[],
            money_now,
            zones_len_now,
        );
    }

    if dg == 0.0 && dr == 0.0 && dp == 0.0 {
        return;
    }
    // (Vanilla's own changes to the resident's values were taken back above, right after `dg`,
    // `dr` and `dp` were read.)
    // Vanilla gives one total for every guest line the host's edit removed: split it by what
    // each line lost (a zone's area, a garrison's units; a cut zone keeps its pieces) over all
    // of them, so a departed builder's share is not handed to someone else (T-27), and a parked
    // builder's share splits equally among every present player (F16 / D-24).
    let parked_removed_any = !hc.parked_removed.is_empty();
    let mut parked_removed_owners: Vec<u8> = hc.parked_removed.iter().map(|&(_, o)| o).collect();
    parked_removed_owners.dedup();
    let mut removed: Vec<(String, Option<u8>)> = hc.owned_removed;
    for (l, po) in hc.parked_removed {
        removed.push((l, Some(po)));
    }
    let mut added: Vec<String> = host_after.iter().filter(|l| !host_before.contains(l)).cloned().collect();
    for (_, new, _) in &hc.parked_updated {
        if !added.contains(new) {
            added.push(new.clone());
        }
    }
    let shares = plan::host_refund_shares(&removed, &added, &guests);
    if dg != 0.0 || dr != 0.0 {
        if shares.is_empty() {
            // A departed player's build (ORPHAN) or one nobody knows: nobody is refunded.
            mod_log!("Plan: host's edit removed guest builds worth {dg} with no builder here; not given.");
        } else {
            let mut given = Vec::with_capacity(shares.len());
            for &(o, frac) in &shares {
                let (g, r) = ((f64::from(dg) * frac) as f32, (f64::from(dr) * frac) as f32);
                if o == HOST {
                    // F16 / D-24: host receives its equal share of a parked build's refund.
                    unsafe { wr::<f32>(rva::LOCAL_MONEY, rd::<f32>(rva::LOCAL_MONEY) + g) };
                } else if st.plan_resident == Some(o) {
                    unsafe {
                        wr(rva::COOP_GIFT, rd::<f32>(rva::COOP_GIFT) + g);
                        wr(rva::COOP_RGIFT, rd::<f32>(rva::COOP_RGIFT) + r);
                    }
                } else {
                    st.planners[o as usize].gift += g;
                    st.planners[o as usize].rgift += r;
                }
                given.push((o, g));
            }
            mod_log!("Plan: host's edit refunded {dg} of guest builds: {given:?}.");
        }
    }
    if dp != 0.0 {
        match reprice_plan {
            Some(rp) => {
                for &(o, v) in &rp.guest_charges {
                    unsafe { add_to(st, o, Field::Reprice, v) };
                }
                mod_log!(
                    "Plan: reprice {dp} of guest units after a host edit charged per builder: {:?}.",
                    rp.guest_charges
                );
            }
            None => match plan::unsplit_reprice(&guests, parked_removed_any, unsplit_deltas.as_deref()) {
                // T-85: an away build removed in the same edit (e.g. the host deleted an away
                // player's zone): vanilla's guest-unit reprice is those units leaving, not a charge.
                plan::UnsplitReprice::ParkedEdit => {
                    if crate::logger::verbose() {
                        mod_log!(
                            "Plan: reprice {dp} of guest units after a host edit that removed away build(s) {parked_removed_owners:?}; not a reprice, not charged."
                        );
                    }
                }
                // T-85: no present guest's units changed value (the mod's own measure): vanilla's
                // reprice is away units it still counted, now hidden. Not a charge.
                plan::UnsplitReprice::NoGuestChange => {
                    if crate::logger::verbose() {
                        mod_log!(
                            "Plan: reprice {dp} of guest units after a host edit, but no present guest's units changed value ({unsplit_deltas:?}): away units leaving vanilla's count; not charged."
                        );
                    }
                }
                plan::UnsplitReprice::SoleGuest(g) => unsafe { add_to(st, g, Field::Reprice, dp) },
                plan::UnsplitReprice::Warn => mod_log!(
                    "WARN: reprice {dp} of guest units after a host edit could not be split by builder; not charged."
                ),
            },
        }
    }
}

/// Value of each builder's units on the board, from vanilla's own unit-value sum: with one
/// builder's lines left out of the partner unit index, vanilla counts that builder's units as the
/// host's, so `own(without X) - own(all)` is X's unit value. The owned list is reordered and cut
/// short only for the calls and restored before returning (main thread, no other code runs).
unsafe fn unit_values_by_builder(keys: &[u8], ctx: *mut c_void, want: &dyn Fn(u8) -> bool) -> Vec<(u8, f32)> {
    let arr = unsafe { &mut *game::ptr_at::<OdinDynArray<OdinSlice<u8>>>(rva::OWNED_LINES) };
    if arr.data.is_null() || arr.len <= 0 || arr.len as usize != keys.len() || !keys.iter().any(|&k| want(k)) {
        return Vec::new();
    }
    let n = keys.len();
    let rebuild = unsafe { raw_partner_index_fn() };
    let own: FnOwnUnitsValue = unsafe { std::mem::transmute(game::base() + rva::FN_OWN_UNITS_VALUE) };
    let orig: Vec<OdinSlice<u8>> = (0..n).map(|i| unsafe { std::ptr::read(arr.data.add(i)) }).collect();
    unsafe { rebuild(ctx) };
    let all = unsafe { own(ctx) };
    let mut distinct: Vec<u8> = keys.to_vec();
    distinct.sort_unstable();
    distinct.dedup();
    distinct.retain(|&k| want(k));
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
    unsafe { rebuild_partner_index(ctx) };
    out
}

/// Owner key of every owned-list line, in list order (copy k of identical lines: the book's k-th
/// builder, T-106).
fn owner_keys(st: &ModState) -> Vec<u8> {
    owner_keys_of(st, &unsafe { game::read_string_list(rva::OWNED_LINES) })
}

/// Owner key of each of `lines` (an owned list), in order, by the book as it is now.
fn owner_keys_of(st: &ModState, lines: &[String]) -> Vec<u8> {
    let mut copies = plan::CopyIndex::default();
    lines.iter().map(|l| st.owners.nth(l, copies.next(l)).unwrap_or(UNKNOWN_OWNER)).collect()
}

/// `lines` paired with their owner keys (`owner_keys_of`).
fn keyed_lines(st: &ModState, lines: &[String]) -> Vec<(String, u8)> {
    lines.iter().cloned().zip(owner_keys_of(st, lines)).collect()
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

/// Host: re-take every builder's unit value where vanilla re-takes its total (0x734310): every
/// `sub_1403ed700` call (0x1403ed7a0, charged or not) and after a guest batch (0x14039c203). Kept
/// with one guest too, so the base is current when a second one joins (review finding 8).
unsafe fn rebase_unit_values(ctx: *mut c_void) -> Option<Vec<(u8, f32)>> {
    let (base, now) = unsafe { rebase_unit_values_measured(ctx) }?;
    value_deltas(&base, &now)
}

/// `rebase_unit_values`, giving the old base and the new measure themselves (`(base, now)`; the
/// base is empty when there was no last check). `None` when nothing was measured.
unsafe fn rebase_unit_values_measured(ctx: *mut c_void) -> Option<(Vec<(u8, f32)>, Vec<(u8, f32)>)> {
    let keys = {
        let st = state::lock();
        if st.active_guests().is_empty() && !st.owners.has_parked() {
            return None;
        }
        owner_keys(&st)
    };
    let now = unsafe { unit_values_by_builder(&keys, ctx, &|_| true) };
    let mut st = state::lock();
    let base = std::mem::replace(&mut st.reprice_base, now.clone());
    Some((base, now))
}

/// B-REPRICE (T-119): after a guest batch, vanilla re-takes its partner base (0x14039bfac..
/// 0x14039c203) without billing anyone: right in 2P, where the only partner is the sender, who paid
/// for its own units locally. With several guests, the sender's edit can change ANOTHER guest's
/// unit values (a zone sold around its garrison): that guest is charged (dearer) or credited
/// (cheaper) here, as vanilla charges a unit's owner for anyone else's edit. The host's own units
/// are not in the owned list (vanilla charged them at 0x14039bf8f). Away units are charged to their
/// parked money while they are partner units (`absent_builds = locked`); hidden ones
/// (`host_controls`) go through the D-24 bracket. In shared mode every present guest's line is the
/// sender's own (`g `), so the sender's vanilla paid and no present guest is charged here.
/// `touched` = owner keys whose unit lines the batch added, removed or re-owned; `sender` is
/// `ORPHAN` for a batch whose sender left (`plan::batch_reprice_sender`).
unsafe fn settle_batch_reprice(ctx: *mut c_void, sender: u8, touched: &[u8]) {
    // Takes the state lock itself: before ours.
    let hide_parked = host_controls_parked_in_planning();
    let Some((base, now)) = (unsafe { rebase_unit_values_measured(ctx) }) else { return };
    let mut st = state::lock();
    let guests = st.active_guests();
    let parked_slots: Vec<u8> = st.saves.as_ref().map(|s| s.parked.keys().copied().collect()).unwrap_or_default();
    let who = plan::BatchReprice { sender, guests: &guests, touched, shared: shared(&st), hide_parked, parked_slots: &parked_slots };
    let rp = plan::guest_batch_reprice(&base, &now, &who);
    for &(k, d) in &rp.guest_charges {
        unsafe { add_to(&mut st, k, Field::Reprice, d) };
        mod_log!("Plan: reprice {d:+.2} of player {k}'s units after player {sender}'s edit charged to player {k}.");
    }
    let mut applied = Vec::with_capacity(rp.parked_money_deltas.len());
    if let Some(s) = st.saves.as_mut() {
        for &(slot, cash_delta) in &rp.parked_money_deltas {
            if let Some((cash, carry, granted)) = s.adjust_parked_money(slot, cash_delta) {
                applied.push(format!(
                    "slot {slot}: {cash_delta:+.2} -> {}={:.2}",
                    if granted { "cash" } else { "carry" },
                    if granted { cash } else { carry }
                ));
            }
        }
    }
    if !applied.is_empty() {
        mod_log!("D-24: away reprice after player {sender}'s edit applied to parked money: {applied:?} (away builds were partner units).");
    }
    drop(st);
    if !rp.guest_charges.is_empty() {
        // The batch's Plan is already out: send a fresh one with the new reprice.
        unsafe { wr::<u8>(rva::COOP_RESEND_PLAN, 1) };
    }
}

/// `sub_1403ed700(charge, ctx)`: vanilla's reprice of all guest units after a host edit. With
/// several guests, split it by builder so each pays for its own units (review finding 6).
unsafe extern "C" fn detour_reprice_calc(charge: u8, ctx: *mut c_void) -> f32 {
    let orig: FnRepriceCalc = unsafe { std::mem::transmute(ORIG_REPRICE_CALC.load(Ordering::Relaxed)) };
    let r = unsafe { orig(charge, ctx) };
    if !is_host() || !in_coop() || state::vanilla_session() {
        return r;
    }
    // Vanilla moved its base on this call whether it charged or not: so does the split
    // (review finding 8), else the next split is measured from an old base and fails its check.
    let deltas = unsafe { rebase_unit_values(ctx) };
    if charge != 0 {
        let hide_parked = host_controls_parked_in_planning();
        let accepted = plan::accept_reprice_split(charge, r, deltas.clone(), hide_parked);
        if (r != 0.0 || accepted.is_some()) && crate::logger::verbose() {
            let total: f32 = deltas
                .as_ref()
                .map_or(0.0, |d| plan::reprice_counted_total(d, hide_parked));
            mod_log!("Reprice {r} after a host edit; by builder {deltas:?} (sum {total}, hide_parked={hide_parked}).");
        }
        // T-85: keep a measure that did not match, so `finish_host_tick` can tell a reprice of
        // away units leaving vanilla's view (no present guest's value moved) from a real one.
        *UNSPLIT_DELTAS.lock().unwrap_or_else(|e| e.into_inner()) = if accepted.is_none() { deltas } else { None };
        state::lock().reprice_split = accepted;
    }
    r
}

/// The per-builder measure of the last charged reprice that `accept_reprice_split` did not accept
/// (T-85); taken by `finish_host_tick`.
static UNSPLIT_DELTAS: std::sync::Mutex<Option<Vec<(u8, f32)>>> = std::sync::Mutex::new(None);

// ---------------------------------------------------------------- T-76: away builders' reprice share

/// One side of a bracket around a vanilla own-value credit (T-76, v0.1.5).
/// Number of live units (entity type 4..=10) in the entity arrays.
unsafe fn live_unit_count() -> i64 {
    let n: i64 = unsafe { rd(rva::UNIT_COUNT) };
    let types = unsafe { *game::ptr_at::<*const u8>(rva::UNIT_TYPES) };
    if types.is_null() || !(0..=0x100_0000).contains(&n) {
        return -1;
    }
    (0..n as usize).filter(|&i| (4..=10).contains(&unsafe { *types.add(i) })).count() as i64
}

struct AwaySnap {
    /// `LOCAL_MONEY`.
    money: f32,
    /// `FN_OWN_UNITS_VALUE` with the live (away-hiding) partner index: the number vanilla uses.
    own: f64,
    /// Live units (entity type 4..=10). `UNIT_COUNT` is the entity array length, which a removal
    /// inside the zone rebuild does not change (v0.1.5 review finding 1).
    units: i64,
    /// Unit value of each parked (away) owner key, from `unit_values_by_builder`.
    parked: Vec<(u8, f32)>,
    /// `OWNED_LINES` line count of each parked owner key.
    parked_lines: Vec<(u8, usize)>,
}

/// Measure an `AwaySnap`. Ends with the partner index rebuilt with the live filter, so a vanilla
/// own-value read right after this sees the same index `own` was measured with. No state lock held.
unsafe fn away_snap(ctx: *mut c_void) -> AwaySnap {
    let keys = owner_keys(&state::lock());
    let is_parked = |k: u8| plan::parked_slot(k).is_some();
    let parked = unsafe { unit_values_by_builder(&keys, ctx, &is_parked) };
    let mut parked_lines: Vec<(u8, usize)> = Vec::new();
    for &k in keys.iter().filter(|&&k| is_parked(k)) {
        match parked_lines.iter_mut().find(|e| e.0 == k) {
            Some(e) => e.1 += 1,
            None => parked_lines.push((k, 1)),
        }
    }
    let own: FnOwnUnitsValue = unsafe { std::mem::transmute(game::base() + rva::FN_OWN_UNITS_VALUE) };
    AwaySnap {
        money: unsafe { rd(rva::LOCAL_MONEY) },
        own: unsafe { own(ctx) },
        units: unsafe { live_unit_count() },
        parked,
        parked_lines,
    }
}

/// Parked keys whose owned-line count differs between two snaps (a build added or removed: a sale
/// or a placement, not a reprice).
fn parked_lines_changed(b0: &AwaySnap, b1: &AwaySnap) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
    for &(k, n) in b0.parked_lines.iter().chain(&b1.parked_lines) {
        let other = if b0.parked_lines.contains(&(k, n)) { &b1.parked_lines } else { &b0.parked_lines };
        if other.iter().find(|e| e.0 == k).map(|e| e.1) != Some(n) && !out.contains(&k) {
            out.push(k);
        }
    }
    out
}

/// Move the away builders' share of one vanilla own-value credit from the host's cash to their
/// parked money (`plan::decide_away_credit`). `money_delta` = what vanilla did to `LOCAL_MONEY`
/// in the bracket. Returns true when money moved. No state lock held.
unsafe fn settle_away_credit(what: &str, b0: &AwaySnap, b1: &AwaySnap, money_delta: f64, units_same: bool, excluded: &[u8]) -> bool {
    let mut excl = parked_lines_changed(b0, b1);
    excl.extend_from_slice(excluded);
    let d = plan::keyed_deltas(&b0.parked, &b1.parked, &excl);
    let own_delta = b1.own - b0.own;
    let moves = match plan::decide_away_credit(money_delta, own_delta, units_same, &d) {
        plan::AwayCredit::Nothing => return false,
        plan::AwayCredit::Reject(why) => {
            mod_log!(
                "WARN: D-24: away reprice at the {what} not moved ({why}): money {:.2} -> {:.2} (vanilla {money_delta:+.2}), own {:.2} -> {:.2} ({own_delta:+.2}), units {} -> {}, away {d:?}, excluded {excl:?}.",
                b0.money,
                b1.money,
                b0.own,
                b1.own,
                b0.units,
                b1.units
            );
            return false;
        }
        plan::AwayCredit::Move(m) => m,
    };
    let mut st = state::lock();
    let mut host = 0.0f64;
    let mut applied = Vec::with_capacity(moves.len());
    if let Some(s) = st.saves.as_mut() {
        for &(k, dk) in &moves {
            let Some(slot) = plan::parked_slot(k) else { continue };
            if let Some((cash, carry, granted)) = s.adjust_parked_money(slot, -f64::from(dk)) {
                host += f64::from(dk);
                applied.push((k, slot, dk, cash, carry, granted));
            }
        }
    }
    if applied.is_empty() {
        drop(st);
        mod_log!("WARN: D-24: away reprice at the {what}: {moves:?} has no parked slot to go to; host keeps it.");
        return false;
    }
    // The tick's per-builder split must not see these keys' change again.
    if !st.reprice_base.is_empty() {
        for &(k, ..) in &applied {
            let Some(&(_, v)) = b1.parked.iter().find(|e| e.0 == k) else { continue };
            match st.reprice_base.iter_mut().find(|e| e.0 == k) {
                Some(e) => e.1 = v,
                None => st.reprice_base.push((k, v)),
            }
        }
    }
    drop(st);
    let money = unsafe { rd::<f32>(rva::LOCAL_MONEY) };
    let after = (f64::from(money) + host) as f32;
    unsafe {
        wr::<f32>(rva::LOCAL_MONEY, after);
        wr::<u8>(rva::COOP_RESEND_PLAN, 1);
    }
    mod_log!(
        "D-24: away reprice at the {what} moved to parked money: {} (host cash {:.2} -> {:.2} by vanilla, own {own_delta:+.2}; {money:.2} -> {after:.2} by the mod, {host:+.2}; team total unchanged).",
        applied
            .iter()
            .map(|&(_, slot, dk, cash, carry, granted)| format!(
                "slot {slot}: {:+.2} -> {}={:.2}",
                -dk,
                if granted { "cash" } else { "carry" },
                if granted { cash } else { carry }
            ))
            .collect::<Vec<_>>()
            .join(", "),
        b0.money,
        b1.money
    );
    true
}

/// A bracket (zone rebuild, plot pick or co-op tick) is measuring: the others stay out of it.
static AWAY_BRACKET_BUSY: AtomicBool = AtomicBool::new(false);
static ORIG_ZONE_REBUILD: AtomicUsize = AtomicUsize::new(0);
static ORIG_REPRICE_FLASH: AtomicUsize = AtomicUsize::new(0);
/// Absolute `rva::RET_COOP_BATCH_FLASH` once checked at install (`usize::MAX` = never matches).
static RET_COOP_BATCH_FLASH_ABS: AtomicUsize = AtomicUsize::new(usize::MAX);
/// Calls of `FN_REPRICE_FLASH` from the co-op tick's batch credit, and the last amount (f32 bits).
static COOP_FLASH_SEEN: AtomicU32 = AtomicU32::new(0);
static COOP_FLASH_AMOUNT: AtomicU32 = AtomicU32::new(0);

/// True when the opt-in `[advanced] away_reprice_credit` setting is enabled on the host
/// (default `false`: vanilla's Ctrl+Z undo and touch-guard undo restore host money from vanilla's
/// own records without reversing a moved away share; with it `false`, the host keeps an away
/// share as in v0.1.4).
fn away_reprice_credit_enabled() -> bool {
    state::lock().session_config.away_reprice_credit
}

/// `sub_14017f1f0(ctx)`, the zone rebuild (T-76, v0.1.5). Armed ONLY when `[advanced]
/// away_reprice_credit = true` on the host while planning under `absent_builds = host_controls`
/// with away builds, for a rebuild that will credit (dirty, not a board load): vanilla pays the
/// host `-(own_after - own_before)`, and "own" counts the hidden away builds, so their share is
/// moved to their parked money right here.
unsafe extern "C" fn detour_zone_rebuild(ctx: *mut c_void) {
    let orig: FnCtxOnly = unsafe { std::mem::transmute(ORIG_ZONE_REBUILD.load(Ordering::Relaxed)) };
    let armed = !ctx.is_null()
        && away_reprice_credit_enabled()
        && unsafe { rd::<u8>(rva::ZONES_DIRTY) != 0 && rd::<u8>(rva::BOARD_LOAD_NO_CREDIT) == 0 && rd::<i64>(rva::BATTLE_PHASE) == 0 }
        && !AWAY_BRACKET_BUSY.load(Ordering::Relaxed)
        && host_controls_parked_in_planning();
    if !armed {
        unsafe { orig(ctx) };
        return;
    }
    AWAY_BRACKET_BUSY.store(true, Ordering::SeqCst);
    let b0 = unsafe { away_snap(ctx) };
    unsafe { orig(ctx) };
    let b1 = unsafe { away_snap(ctx) };
    AWAY_BRACKET_BUSY.store(false, Ordering::SeqCst);
    if crate::logger::verbose() {
        mod_log!(
            "Zone rebuild bracket: money {:.2} -> {:.2}, own {:.2} -> {:.2}, units {} -> {}, away {:?} -> {:?}.",
            b0.money,
            b1.money,
            b0.own,
            b1.own,
            b0.units,
            b1.units,
            b0.parked,
            b1.parked
        );
    }
    let money_delta = f64::from(b1.money) - f64::from(b0.money);
    let units_same = b0.units >= 0 && b0.units == b1.units;
    unsafe { settle_away_credit("zone rebuild", &b0, &b1, money_delta, units_same, &[]) };
}

static ORIG_PLOT_PICK: AtomicUsize = AtomicUsize::new(0);

/// `sub_14029dac0(plot, type, ctx)`, the plot/area type pick (T-82, v0.1.6). Vanilla measures the
/// own value before (0x14029dc7c) and after (0x14029de60) setting the plot's type and does
/// `money -= after - before` (0x14029de79); "own" counts the hidden away builds, so an away build
/// repriced by the pick paid the host. Bracketed exactly like `detour_zone_rebuild`: same arming
/// (host, planning, `host_controls`, away builds present, not nested), same snaps, same rule. The
/// pick's own flush of the zone rebuild (0x14029dc63) runs inside this bracket, unbracketed (busy):
/// its credit is then part of this window's money and own change, so the rule still holds.
unsafe extern "C" fn detour_plot_pick(plot: i64, kind: u8, ctx: *mut c_void) -> u64 {
    let orig: FnPlotPick = unsafe { std::mem::transmute(ORIG_PLOT_PICK.load(Ordering::Relaxed)) };
    let armed = !ctx.is_null()
        && away_reprice_credit_enabled()
        && unsafe { rd::<i64>(rva::BATTLE_PHASE) == 0 }
        && !AWAY_BRACKET_BUSY.load(Ordering::Relaxed)
        && host_controls_parked_in_planning();
    if !armed {
        return unsafe { orig(plot, kind, ctx) };
    }
    AWAY_BRACKET_BUSY.store(true, Ordering::SeqCst);
    let b0 = unsafe { away_snap(ctx) };
    let r = unsafe { orig(plot, kind, ctx) };
    let b1 = unsafe { away_snap(ctx) };
    AWAY_BRACKET_BUSY.store(false, Ordering::SeqCst);
    if crate::logger::verbose() {
        mod_log!(
            "Plot pick bracket (plot {plot}, type {kind}, picked {}): money {:.2} -> {:.2}, own {:.2} -> {:.2}, units {} -> {}, away {:?} -> {:?}.",
            r as u8 != 0,
            b0.money,
            b1.money,
            b0.own,
            b1.own,
            b0.units,
            b1.units,
            b0.parked,
            b1.parked
        );
    }
    let money_delta = f64::from(b1.money) - f64::from(b0.money);
    let units_same = b0.units >= 0 && b0.units == b1.units;
    unsafe { settle_away_credit("plot pick", &b0, &b1, money_delta, units_same, &[]) };
    r
}

/// `sub_1403ee1f0(amount, ctx)`, the reprice flash: records the amount when called from the host
/// co-op tick's batch credit (return address `RET_COOP_BATCH_FLASH`), then runs the original.
#[unsafe(naked)]
unsafe extern "C" fn detour_reprice_flash() {
    core::arch::naked_asm!(
        "mov rax, qword ptr [rsp]",
        "cmp rax, qword ptr [rip + {ret}]",
        "jne 2f",
        "movss dword ptr [rip + {amount}], xmm0",
        "inc dword ptr [rip + {seen}]",
        "2:",
        "jmp qword ptr [rip + {orig}]",
        ret = sym RET_COOP_BATCH_FLASH_ABS,
        amount = sym COOP_FLASH_AMOUNT,
        seen = sym COOP_FLASH_SEEN,
        orig = sym ORIG_REPRICE_FLASH,
    );
}

/// Co-op tick side of T-76: open a bracket before vanilla's tick ONLY when `[advanced]
/// away_reprice_credit = true`, a guest batch may be applied in it (`batch`), and away builds are
/// hidden. `None` = no bracket.
unsafe fn coop_away_bracket_open(batch: bool, ctx: *mut c_void) -> Option<AwaySnap> {
    if !batch
        || !away_reprice_credit_enabled()
        || RET_COOP_BATCH_FLASH_ABS.load(Ordering::Relaxed) == usize::MAX
        || AWAY_BRACKET_BUSY.load(Ordering::Relaxed)
        || !host_controls_parked_in_planning()
    {
        return None;
    }
    AWAY_BRACKET_BUSY.store(true, Ordering::SeqCst);
    COOP_FLASH_SEEN.store(0, Ordering::SeqCst);
    Some(unsafe { away_snap(ctx) })
}

/// Close the co-op tick bracket right after vanilla's tick (before `finish_batch` and any owned
/// list sync of the mod): vanilla's batch credit `money -= v150` is the flash amount it recorded.
/// Away builds whose lines the batch removed are a sale, not a reprice: left out.
unsafe fn coop_away_bracket_close(b0: AwaySnap, ctx: *mut c_void) {
    let b1 = unsafe { away_snap(ctx) };
    AWAY_BRACKET_BUSY.store(false, Ordering::SeqCst);
    let seen = COOP_FLASH_SEEN.swap(0, Ordering::SeqCst);
    let paid = if seen > 0 { f64::from(f32::from_bits(COOP_FLASH_AMOUNT.load(Ordering::SeqCst))) } else { 0.0 };
    let excluded = {
        let st = state::lock();
        let removed: Vec<(String, u8)> = st
            .plan_batch
            .as_ref()
            .map(|b| {
                b.removes
                    .iter()
                    .zip(st.owners.removal_owners(&b.removes, b.sender))
                    .filter_map(|(l, o)| o.filter(|&o| plan::parked_slot(o).is_some()).map(|o| (l.clone(), o)))
                    .collect()
            })
            .unwrap_or_default();
        plan::excluded_parked_reprice_owners(&removed, &[])
    };
    if crate::logger::verbose() && (seen > 0 || b0.parked != b1.parked) {
        mod_log!(
            "Co-op tick bracket: batch credit {paid:+.2} ({seen} flash), money {:.2} -> {:.2}, own {:.2} -> {:.2}, away {:?} -> {:?}.",
            b0.money,
            b1.money,
            b0.own,
            b1.own,
            b0.parked,
            b1.parked
        );
    }
    let units_same = b0.units >= 0 && b0.units == b1.units;
    unsafe { settle_away_credit("guest batch credit", &b0, &b1, -paid, units_same, &excluded) };
}

/// Whether the running local tick's change came from input (`LOCAL_TICK_INPUT`): then a nonzero
/// touch-guard answer makes vanilla undo the change; otherwise vanilla commits it whatever the
/// guard answers. Read by `players_ui::detour_touch_guard` (B-DUP review finding 1).
pub(crate) fn local_tick_from_input() -> bool {
    LOCAL_TICK_INPUT.load(Ordering::Relaxed)
}

/// `orig(force, ctx)` with `LOCAL_TICK_INPUT` set from `rva::PLAN_INPUT_EDIT` as the tick will read
/// it (its first host-side read, 0x1403a5a33, runs before anything else can change it).
unsafe fn run_local_tick(orig: FnLocalTick, force: u8, ctx: *mut c_void) {
    let before = LOCAL_TICK_INPUT.swap(unsafe { rd::<u8>(rva::PLAN_INPUT_EDIT) } != 0, Ordering::Relaxed);
    unsafe { orig(force, ctx) };
    LOCAL_TICK_INPUT.store(before, Ordering::Relaxed);
}

unsafe extern "C" fn detour_local_tick(force: u8, ctx: *mut c_void) {
    let orig: FnLocalTick = unsafe { std::mem::transmute(ORIG_LOCAL_TICK.load(Ordering::Relaxed)) };
    if !is_host() || !in_coop() || state::vanilla_session() {
        unsafe { run_local_tick(orig, force, ctx) };
        // The touch guard may have named another player's builds for this tick's flash.
        unsafe { crate::hooks::ui::end_name_override() };
        return;
    }
    let already_outer = state::lock().host_tick_snap.is_some();
    if !already_outer {
        // Partner-index update before this tick. The real OWNED_LINES sync runs only after
        // orig (below): before it, it would rebase reprice values against an edited world and
        // drop a 3P+ reprice charge (Gemini review of a0a7c3e).
        unsafe { rebuild_partner_index_if_needed(ctx) };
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
                board: plan::board_lines_of_text(&unsafe { read_last_board() }),
                money: unsafe { rd(rva::LOCAL_MONEY) },
            });
            true
        }
    };
    unsafe { run_local_tick(orig, force, ctx) };
    unsafe { crate::hooks::ui::end_name_override() };
    if outer {
        let mut st = state::lock();
        if let Some(snap) = st.host_tick_snap.take() {
            unsafe { finish_host_tick(&mut st, snap, None) };
        }
        drop(st);
        unsafe { sync_owned_lines_if_needed(ctx) };
        unsafe { rebuild_partner_index_if_needed(ctx) };
    }
}

// ---------------------------------------------------------------- per-recipient Plan and START

unsafe fn recipient_vals(st: &ModState, pid: u8, vanilla_flag: u8) -> RecipientVals {
    let s = unsafe { current_slot(st, pid) };
    let mut v = RecipientVals::from_slot(&s);
    // An orphaned batch (its sender left) is nobody's: a newcomer in that slot gets none of it.
    if let Some(b) = st.plan_batch.as_ref().filter(|b| b.sender == pid && !b.orphaned) {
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
/// player's could not refund it until some later Plan), and the copies it removed are gone (A,
/// 2026-12-07: a guest's refund of its copy of two identical zones got a Plan that still showed
/// the copy left, the host's, as its own, `g`). `plan_board` = the Plan's own board lines
/// (`LAST_BOARD` is not updated yet when vanilla sends it).
fn owners_for_plans<'a>(st: &'a ModState, plan_board: &[String]) -> std::borrow::Cow<'a, plan::OwnerBook> {
    let Some(b) = st.plan_batch.as_ref() else { return std::borrow::Cow::Borrowed(&st.owners) };
    let owned = unsafe { game::read_string_list(rva::OWNED_LINES) };
    let owner = if b.orphaned { ORPHAN } else { b.sender };
    match plan::batch_plan_book(&st.owners, &b.before, &b.removes, &owned, plan_board, owner) {
        Some(book) => std::borrow::Cow::Owned(book),
        None => std::borrow::Cow::Borrowed(&st.owners),
    }
}

/// One guest's copy of a host Plan payload.
unsafe fn plan_for(st: &ModState, msg: &PlanMsg, pid: u8) -> Vec<u8> {
    let v = unsafe { recipient_vals(st, pid, msg.flag) };
    let owners = owners_for_plans(st, &plan::board_lines_of_text(&msg.text_str()));
    let text = plan::rewrite_plan_text(&msg.text_str(), pid, &owners, shared(st), &v);
    let m = PlanMsg { b: v.ack, flag: u8::from(v.batch_refused), text: text.into_bytes(), ..msg.clone() };
    m.encode()
}

/// Host: vanilla is sending a Plan. Send each guest (or only `target`) its own copy.
pub unsafe fn host_send_plan(payload: &[u8], target: Option<u8>) {
    let Some(msg) = PlanMsg::decode(payload) else {
        mod_log!("WARN: undecodable Plan ({} bytes) sent unchanged.", payload.len());
        // The host's own vanilla messages go unwrapped (only relays and mod messages are wrapped).
        // Not counted in `plans_sent`: a guest counts only the Plans it can decode
        // (`planning::note_plan_stored`).
        match target {
            Some(p) => unsafe { transport::host_send_raw_to_peer(p, payload) },
            None => unsafe { transport::host_broadcast_raw(payload, None) },
        }
        return;
    };
    let pkts: Vec<(u8, Vec<u8>)> = {
        let mut st = state::lock();
        if let Some(snap) = st.host_tick_snap.take() {
            // Vanilla calls `link_send(PLAN)` inside `FN_PLAN_LOCAL_TICK` before updating
            // `LAST_BOARD`, so parse the freshly built Plan text for `board_after` (B2).
            let plan_board = plan::board_lines_of_text(&msg.text_str());
            let board_override = (!plan_board.is_empty()).then_some(plan_board);
            unsafe { finish_host_tick(&mut st, snap, board_override) };
        }
        let targets: Vec<u8> = match target {
            Some(p) => vec![p],
            None => st.active_guests(),
        };
        let mut pkts = Vec::with_capacity(targets.len());
        for p in targets {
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
            // B-DUP: this Plan shows none of the guest's refused copies (`PlannerSlot::plan_sent`).
            if let Some(slot) = st.planners.get_mut(p as usize) {
                slot.plan_sent();
            }
            pkts.push((p, body));
        }
        pkts
    };
    for (p, w) in pkts {
        unsafe { transport::host_send_raw_to_peer(p, &w) };
    }
}

/// Host: the cached Plan rewritten for a guest who just joined.
pub unsafe fn plan_for_new_guest(cached: &[u8], pid: u8) -> Vec<u8> {
    let Some(msg) = PlanMsg::decode(cached) else { return cached.to_vec() };
    let mut st = state::lock();
    let body = unsafe { plan_for(&st, &msg, pid) };
    // Its first Plan: the guest counts it too (`PlannerSlot::plans_sent`).
    if let Some(slot) = st.planners.get_mut(pid as usize) {
        slot.plan_sent();
    }
    body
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
        unsafe { crate::hooks::save_hooks::guest_cash_report_tick() };
        unsafe { orig(dt, ctx) };
        // After vanilla's tick, which applies a waiting Plan (0x140399454).
        unsafe { planning::report_plan_applied() };
        return;
    }
    // F1: detect stage advances; F4: apply joins deferred during battle/results once planning is
    // back; D-24: keep vanilla's partner index synced with the current parked/reassigned builds
    // (and re-apply planning filter whenever planning returns after a battle).
    unsafe { crate::hooks::save_hooks::on_stage_advance_check() };
    unsafe { crate::hooks::save_hooks::flush_pending_joins() };
    let planning_now = in_planning_now();
    let was_planning = LAST_COOP_TICK_PLANNING.swap(planning_now, Ordering::Relaxed);
    // Both directions: entering planning hides away builds again; leaving it (a battle that began
    // after host_start returned) puts them back as partner units, as in v0.1.2.
    if planning_now != was_planning {
        mark_partner_index_dirty();
        if planning_now && state::lock().owners.has_board_tracked() {
            mark_owned_lines_dirty();
        }
    }
    unsafe { sync_owned_lines_if_needed(ctx) };
    unsafe { rebuild_partner_index_if_needed(ctx) };
    unsafe { note_pending_flag() };
    let fed = {
        let mut st = state::lock();
        forget_stale_dup(&mut st, transport::now_ms());
        match unsafe { take_batch(&mut st) } {
            Some((sender, edits)) if edits.iter().all(|e| crate::protocol::decode_money_frame(e).is_some()) => {
                // Only money-frame notes (their edits were dropped): nothing for vanilla.
                let pre = preprocess_batch(&st, sender, edits, None, &[], &[]);
                st.planners[sender as usize].money_n = pre.frame;
                None
            }
            Some((sender, edits)) => {
                unsafe { make_resident(&mut st, sender) };
                let cfg = st.session_config.clone();
                let cash_for = |n: usize| guest_cash_term(&cfg, n, ctx);
                // F10 / D-23: only convert edit money frames when rescaling is active.
                let frames: Frames = if cfg.should_rescale() {
                    st.money_n.map(|h| (h, &cash_for as &dyn Fn(usize) -> f32))
                } else {
                    None
                };
                // B-DUP: the board and owned list the batch's new lines are checked against.
                let board = plan::board_lines_of_text(&unsafe { read_last_board() });
                let owned = unsafe { game::read_string_list(rva::OWNED_LINES) };
                let pre = preprocess_batch(&st, sender, edits, frames, &board, &owned);
                st.planners[sender as usize].money_n = pre.frame;
                let judged = pre.judged();
                st.planners[sender as usize].remember_dup(pre.dup_refused, judged, transport::now_ms());
                unsafe { clear_live_refused() };
                // In the Plan vanilla sends for this batch (inside the tick) already.
                st.planners[sender as usize].add_refused(&pre.mod_refused);
                if pre.fed.is_empty() {
                    // Vanilla sees nothing to answer: have it send the Plan anyway.
                    unsafe { wr::<u8>(rva::COOP_RESEND_PLAN, 1) };
                }
                let mut b = PlanBatch::new(sender, owned, transport::now_ms());
                b.adds = pre.adds;
                b.removes = pre.removes;
                b.transfers = pre.transfers;
                b.mod_refused = pre.mod_refused;
                b.edit_bases = pre.edit_bases;
                b.last = pre.last;
                b.fed = pre.fed.len();
                b.notices = pre.notices;
                st.plan_batch = Some(b);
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
    let batch_may_apply = fed.is_some() || state::lock().plan_batch.is_some();
    if let Some((sender, edits)) = fed {
        for e in edits {
            unsafe { feed_edit(sender, e, ctx) };
        }
    }
    // B-REPRICE review finding 3: no base since a board-save Continue or a stage reset; take it
    // from the board as it is before vanilla applies the batch, so the batch's reprice is measured.
    if plan::reprice_base_needs_seed(batch_may_apply, &state::lock().reprice_base) {
        unsafe { rebase_unit_values(ctx) };
    }
    let away = unsafe { coop_away_bracket_open(batch_may_apply, ctx) };
    unsafe { orig(dt, ctx) };
    if let Some(b0) = away {
        unsafe { coop_away_bracket_close(b0, ctx) };
    }
    let finished = {
        let mut st = state::lock();
        match st.plan_batch.as_mut() {
            Some(b) if !unsafe { vanilla_queue_drained() } => {
                unsafe { batch_watchdog(b) };
                b.waited += 1;
                if b.waited == 1 {
                    mod_log!("Plan: player {}'s edits wait: vanilla skipped its edit branch this tick (host UI busy).", b.sender);
                }
                None
            }
            Some(_) => {
                let mut b = st.plan_batch.take().unwrap();
                // B-DUP notices go after the Plan that carries the refusal (sent inside the tick), so
                // they show after vanilla's own "your last change was undone" line on the guest.
                let (sender, notices, orphaned, fed) = (b.sender, std::mem::take(&mut b.notices), b.orphaned, b.fed);
                let touched = unsafe { finish_batch(&mut st, b) };
                Some((sender, notices, orphaned, fed, touched))
            }
            None => None,
        }
    };
    if let Some((sender, notes, orphaned, ..)) = finished.as_ref() {
        for n in notes.iter().filter(|_| !*orphaned) {
            mod_log!("Plan: told player {sender}: {n}");
            let pkt = crate::protocol::wrap_envelope(0, 0, &crate::protocol::encode_notice(n));
            unsafe { transport::host_send_raw_to_peer(*sender, &pkt) };
        }
    }
    if let Some((sender, _, orphaned, fed, touched)) = finished.as_ref()
        && plan::batch_settles_reprice(*fed)
    {
        // Vanilla re-takes its guest unit total after a batch it applied (0x14039c203); so does the
        // split, charging any other guest whose units the batch repriced (B-REPRICE). With nothing
        // fed, vanilla kept 0x734310, and so does the split (review finding 5).
        unsafe { settle_batch_reprice(ctx, plan::batch_reprice_sender(*sender, *orphaned), touched) };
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
        // Vanilla's start compares its partner's READY settings with the host's settings now and
        // does not start on a difference (0x140363f19). The gate below is written for vanilla, so
        // do that check for every guest first (review finding 6): a guest that readied before the
        // host changed a setting must ready again.
        let hash = settings_hash();
        for g in st.settings_mismatch(hash) {
            blockers.push(format!("player {g} readied with other settings than the host's now"));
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
            wr::<u64>(rva::COOP_PEER_SETTINGS, hash);
        }
    }
    if state::lock().owners.has_board_tracked() {
        mark_owned_lines_dirty();
    }
    unsafe { sync_owned_lines_if_needed(ctx) };
    let needs_battle_index = {
        let st = state::lock();
        st.owners.has_parked() || st.owners.has_board_tracked()
    };
    PARTNER_INDEX_FOR_BATTLE.store(true, Ordering::SeqCst);
    if needs_battle_index {
        // Keep away builds (and reassigned board-tracked builds) as partner units during battle,
        // so the battle state and its hash match v0.1.2.
        unsafe { rebuild_partner_index(ctx) };
    }
    unsafe { orig(ctx) };
    PARTNER_INDEX_FOR_BATTLE.store(false, Ordering::SeqCst);
    if needs_battle_index && in_planning_now() {
        // Vanilla did not enter battle: restore planning's partner index right away.
        unsafe { rebuild_partner_index(ctx) };
    }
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
        ("partner_index", rva::FN_PARTNER_INDEX, detour_partner_index as *mut c_void, &ORIG_PARTNER_INDEX),
        ("zone_rebuild", rva::FN_ZONE_REBUILD, detour_zone_rebuild as *mut c_void, &ORIG_ZONE_REBUILD),
        ("plot_pick", rva::FN_PLOT_PICK, detour_plot_pick as *mut c_void, &ORIG_PLOT_PICK),
        ("reprice_flash", rva::FN_REPRICE_FLASH, detour_reprice_flash as *mut c_void, &ORIG_REPRICE_FLASH),
    ];
    for &(name, fn_rva, detour, slot) in pairs {
        let target = unsafe { game::ptr_at::<c_void>(fn_rva) };
        let orig = unsafe { MinHook::create_hook(target, detour).map_err(|e| format!("{name} hook: {e:?}"))? };
        slot.store(orig as usize, Ordering::SeqCst);
    }
    // T-76: the co-op tick's away-share bracket needs vanilla's batch credit to still call the
    // reprice flash where the mod looks for it; without that, it stays off (the zone rebuild's
    // bracket does not need it).
    let base = game::base();
    if unsafe { game::call_target(rva::RET_COOP_BATCH_FLASH) } == Some(base + rva::FN_REPRICE_FLASH) {
        RET_COOP_BATCH_FLASH_ABS.store(base + rva::RET_COOP_BATCH_FLASH, Ordering::SeqCst);
    } else {
        mod_log!(
            "WARN: the co-op tick's batch credit at RVA 0x{:x} is not a call to the reprice flash; an away player's share of a guest's zone stays with the host.",
            rva::RET_COOP_BATCH_FLASH
        );
    }
    Ok(pairs.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ModConfig;
    use std::path::PathBuf;

    fn edit(seq: u32, money: f32, body: &str) -> Vec<u8> {
        let text = format!("money = {}
{body}", plan::money_to_text(money));
        PlanMsg { kind: 0x0e, a: seq, b: 0, key: b"k".to_vec(), flag: 0, text: text.into_bytes() }.encode()
    }

    fn monies(fed: &[Vec<u8>]) -> Vec<f32> {
        fed.iter().map(|e| plan::parse_edit_text(&PlanMsg::decode(e).unwrap().text_str()).money.unwrap()).collect()
    }

    #[test]
    fn edits_are_moved_into_the_hosts_player_count() {
        // Review finding 2: 4P, a player left. The host rescaled to 3 players first; player 1's
        // first edit was sent before its own rescale (money for 4), its second after (for 3).
        // Stage-cash term per count: 4 -> 300, 3 -> 400 (a rescale adds 100).
        let mut st = ModState::new(ModConfig::default(), PathBuf::from("."));
        st.planners[1].money_n = Some(4);
        st.planners[1].sale_base = Some(400.0); // already moved by the host's rescale
        let cash_for = |n: usize| 1200.0 / n as f32;
        let edits = vec![
            edit(1, 250.0, "+ p garrison = 1000.5 1000.5 1
"),
            crate::protocol::encode_money_frame(3),
            edit(2, 330.0, "+ p garrison = 2000.5 2000.5 1
"),
        ];
        let pre = preprocess_batch(&st, 1, edits, Some((3, &cash_for)), &[], &[]);
        assert_eq!((pre.frame, pre.converted), (Some(3), 1));
        assert_eq!(monies(&pre.fed), vec![350.0, 330.0]);
        // The balances a shared-mode sale is valued on are all for 3 players too.
        let bases: Vec<_> = pre.edit_bases.iter().map(|(s, b)| (*s, b.money)).collect();
        assert_eq!(bases, vec![(1, Some(400.0)), (2, Some(350.0))]);
        assert_eq!(pre.last.money, Some(330.0));

        // The other order: the guest rescaled to 3 before the host did (the host is still at 4).
        st.planners[1].money_n = Some(3);
        let pre = preprocess_batch(&st, 1, vec![edit(3, 330.0, "")], Some((4, &cash_for)), &[], &[]);
        assert_eq!(monies(&pre.fed), vec![230.0]);

        // money_rescale = keep (no frames): nothing moves.
        let pre = preprocess_batch(&st, 1, vec![edit(4, 330.0, "")], None, &[], &[]);
        assert_eq!((monies(&pre.fed), pre.converted), (vec![330.0], 0));
    }

    #[test]
    fn bdup_batch_refuses_an_exact_copy_with_a_notice() {
        // Live 2026-12-07 step 8: player 1 owns a zone; player 2's zone snapped exactly onto it.
        let zone = "p zone = 4 14504.617 9823.671 14759.729 9823.671 14759.729 9625.251 14504.617 9625.251 1 1 1 1";
        let mut st = ModState::new(ModConfig::default(), PathBuf::from("."));
        st.owners.set(zone, 1);
        let board = vec![zone.to_string()];
        let owned = board.clone();
        let copy = edit(2, 900.0, &format!("+ {zone}\n"));
        let wall = edit(3, 880.0, "+ p zone = 2 1.5 1.5 2.5 2.5\n");
        let pre = preprocess_batch(&st, 2, vec![copy.clone(), wall], None, &board, &owned);
        assert_eq!(pre.mod_refused, vec![2]);
        assert_eq!(pre.fed.len(), 1, "the unrelated wall is still fed");
        assert_eq!(pre.adds, vec!["p zone = 2 1.5 1.5 2.5 2.5".to_string()]);
        assert_eq!(pre.notices.len(), 1);
        assert!(pre.notices[0].contains("'s zone is already there"), "{:?}", pre.notices);
        // The builder's own copy is fed as before, with no notice.
        let pre = preprocess_batch(&st, 1, vec![copy], None, &board, &owned);
        assert!(pre.mod_refused.is_empty() && pre.notices.is_empty());
        assert_eq!(pre.fed.len(), 1);
    }

    #[test]
    fn bdup_review2_a_refused_copy_sold_in_the_next_batch_is_refused() {
        // Player 2's copy of player 1's zone is refused in batch N; its refusing Plan has not
        // reached it, so in batch N+1 it sells "its" copy: the only copy left is player 1's.
        let zone = "p zone = 4 14504.617 9823.671 14759.729 9823.671 14759.729 9625.251 14504.617 9625.251 1 1 1 1";
        let mut st = ModState::new(ModConfig::default(), PathBuf::from("."));
        st.owners.set(zone, 1);
        let board = vec![zone.to_string()];
        let owned = board.clone();
        let copy = edit(2, 900.0, &format!("+ {zone}\n"));
        st.planners[2].note_edit_seq(2);
        let pre = preprocess_batch(&st, 2, vec![copy], None, &board, &owned);
        assert_eq!(pre.mod_refused, vec![2]);
        keep_dup(&mut st, 2, pre, 1000);
        st.planners[2].plan_sent();
        let sell = edit(3, 1000.0, &format!("- {zone}\n"));
        st.planners[2].note_edit_seq(3);
        let pre = preprocess_batch(&st, 2, vec![sell.clone()], None, &board, &owned);
        assert_eq!(pre.mod_refused, vec![3]);
        assert!(pre.fed.is_empty() && pre.removes.is_empty() && pre.notices.is_empty());
        assert_eq!(pre.dup_refused.len(), 1, "still remembered");
        // Player 1 selling its own zone is fed.
        let pre = preprocess_batch(&st, 1, vec![sell], None, &board, &owned);
        assert!(pre.mod_refused.is_empty());
        assert_eq!(pre.removes, vec![zone.to_string()]);
        // The guest leaving forgets it.
        st.forget_planner(2);
        assert!(st.planners[2].dup_refused.is_empty());
    }

    /// What `detour_coop_tick` keeps of a batch for B-DUP.
    fn keep_dup(st: &mut ModState, sender: u8, pre: PreBatch, now: u64) {
        let judged = pre.judged();
        st.planners[sender as usize].remember_dup(pre.dup_refused, judged, now);
    }

    #[test]
    fn bdup_review5_a_two_edit_burst_cannot_sell_the_refused_copy() {
        // Gemini review of 0ab1699, finding 1: player 2 copies player 1's zone (#4, refused; Plan
        // no. 1 acks 4). Before no. 1 arrives it sends an unrelated edit (#5), so its vanilla keeps
        // no. 1 waiting (0x14073411c > ack); Plan no. 2 acks 5; before no. 2 arrives it sells "its"
        // copy (#6). No PLAN_APPLIED came in between: #6 is refused.
        let (mut st, board, owned) = per_player_with_p1_zone();
        let copy = edit(4, 900.0, &format!("+ {P1_ZONE}\n"));
        let pre = preprocess_batch(&st, 2, vec![copy], None, &board, &owned);
        assert_eq!(pre.mod_refused, vec![4]);
        keep_dup(&mut st, 2, pre, 1000);
        st.planners[2].plan_sent();
        let far = "p garrison = 1000.5 1000.5 1";
        let other = edit(5, 900.0, &format!("+ {far}\n"));
        let pre = preprocess_batch(&st, 2, vec![other], None, &board, &owned);
        assert!(pre.mod_refused.is_empty(), "refused: {:?}", pre.mod_refused);
        keep_dup(&mut st, 2, pre, 1100);
        st.planners[2].plan_sent();
        assert_eq!(st.planners[2].dup_refused.len(), 1);
        let sell = edit(6, 1000.0, &format!("- {P1_ZONE}\n"));
        let pre = preprocess_batch(&st, 2, vec![sell], None, &board, &owned);
        assert_eq!(pre.mod_refused, vec![6]);
        assert!(pre.removes.is_empty());
        keep_dup(&mut st, 2, pre, 1200);
        assert_eq!(st.planners[2].plan_sent(), 3);

        // Finding 2: once it says it applied no. 3 (at its edit #6), its next legitimate edit of that
        // zone, a mid-edge snap with no `owed`, is allowed. Before the report it was not.
        let snapped = "p zone = 5 14504.617 9823.671 14759.729 9823.671 14759.729 9724.461 14759.729 9625.251 14504.617 9625.251 1 1 1 1 1";
        let mine = "p zone = 4 14759.729 9724.461 14900.000 9724.461 14900.000 9625.251 14759.729 9625.251 1 1 1 1";
        let snap = edit(7, 900.0, &format!("- {P1_ZONE}\n+ {snapped}\n+ {mine}\n"));
        let pre = preprocess_batch(&st, 2, vec![snap.clone()], None, &board, &owned);
        assert_eq!(pre.mod_refused, vec![7], "made on a board that may still show the copy");
        assert_eq!(st.planners[2].plan_applied(3, 6), 1);
        assert!(st.planners[2].dup_refused.is_empty());
        let pre = preprocess_batch(&st, 2, vec![snap], None, &board, &owned);
        assert!(pre.mod_refused.is_empty(), "refused: {:?}", pre.mod_refused);
        assert_eq!(pre.fed.len(), 1);
    }

    #[test]
    fn bdup_review5_the_fallback_forgets_a_silent_guests_refused_copy() {
        let (mut st, board, owned) = per_player_with_p1_zone();
        let copy = edit(4, 900.0, &format!("+ {P1_ZONE}\n"));
        let pre = preprocess_batch(&st, 2, vec![copy.clone()], None, &board, &owned);
        keep_dup(&mut st, 2, pre, 5000);
        let pre = preprocess_batch(&st, 3, vec![copy], None, &board, &owned);
        keep_dup(&mut st, 3, pre, 5000);
        // Player 3 runs a mod that reports (an earlier Plan); player 2 never has.
        st.planners[3].plan_applied(0, 0);
        forget_stale_dup(&mut st, 5000 + plan::DUP_REFUSED_FALLBACK_MS - 1);
        assert_eq!((st.planners[2].dup_refused.len(), st.planners[3].dup_refused.len()), (1, 1));
        forget_stale_dup(&mut st, 5000 + plan::DUP_REFUSED_FALLBACK_MS);
        assert_eq!((st.planners[2].dup_refused.len(), st.planners[3].dup_refused.len()), (0, 1));
        let sell = edit(5, 1000.0, &format!("- {P1_ZONE}\n"));
        assert!(preprocess_batch(&st, 2, vec![sell.clone()], None, &board, &owned).mod_refused.is_empty());
        assert_eq!(preprocess_batch(&st, 3, vec![sell], None, &board, &owned).mod_refused, vec![5]);
    }

    /// Player 1's zone (the live step 8 zone): a square, right edge at x = 14759.729.
    const P1_ZONE: &str = "p zone = 4 14504.617 9823.671 14759.729 9823.671 14759.729 9625.251 14504.617 9625.251 1 1 1 1";
    /// The host's wall, built this stage (a `p ` line in no owned list).
    const HOST_WALL: &str = "p zone = 2 13719.676 10811.434 14181.428 10811.434";

    fn per_player_with_p1_zone() -> (ModState, Vec<String>, Vec<String>) {
        let mut st = ModState::new(ModConfig::default(), PathBuf::from("."));
        st.owners.set(P1_ZONE, 1);
        let board = vec![P1_ZONE.to_string(), HOST_WALL.to_string()];
        let owned = vec![P1_ZONE.to_string()];
        (st, board, owned)
    }

    #[test]
    fn bdup_review3_owed_cut_of_another_guests_zone_is_allowed() {
        // Gemini review v0.1.8 finding 1: every build of the stage is a `p ` line, whoever built it,
        // so player 2's zone cutting player 1's sends `- p <P1's zone>` with `owed`. Not a stale sale.
        let (st, board, owned) = per_player_with_p1_zone();
        let piece = "p zone = 4 14504.617 9823.671 14700.000 9823.671 14700.000 9625.251 14504.617 9625.251 1 1 1 1";
        let mine = "p zone = 4 14700.000 9823.671 14900.000 9823.671 14900.000 9625.251 14700.000 9625.251 1 1 1 1";
        let cut = edit(4, 900.0, &format!("- {P1_ZONE}\n+ {piece}\n+ {mine}\nowed = {}\n", plan::money_to_text(120.0)));
        let pre = preprocess_batch(&st, 2, vec![cut], None, &board, &owned);
        assert!(pre.mod_refused.is_empty(), "refused: {:?}", pre.mod_refused);
        assert_eq!(pre.fed.len(), 1);
        assert_eq!(pre.transfers.len(), 1, "the owed goes to player 1");
        assert_eq!(pre.transfers[0].credit, vec![(1, 120.0)]);
    }

    #[test]
    fn bdup_review3_owed_cut_of_the_hosts_wall_is_allowed() {
        let (st, board, owned) = per_player_with_p1_zone();
        let piece = "p zone = 2 13719.676 10811.434 13900.000 10811.434";
        let mine = "p zone = 4 13900.000 10900.000 14000.000 10900.000 14000.000 10700.000 13900.000 10700.000 1 1 1 1";
        let cut = edit(5, 900.0, &format!("- {HOST_WALL}\n+ {piece}\n+ {mine}\nowed = {}\n", plan::money_to_text(15.0)));
        let pre = preprocess_batch(&st, 2, vec![cut], None, &board, &owned);
        assert!(pre.mod_refused.is_empty(), "refused: {:?}", pre.mod_refused);
        assert_eq!(pre.fed.len(), 1);
        // The host's own line: its owed stays in the edit for the host.
        assert!(pre.transfers.is_empty());
    }

    #[test]
    fn bdup_review3_mid_edge_snap_onto_another_players_zone_is_allowed() {
        // Player 2's new zone snaps onto the middle of player 1's right edge: vanilla inserts the
        // collinear vertex, `- p zone = 4 ...` / `+ p zone = 5 ...`, same footprint, no `owed`.
        let (st, board, owned) = per_player_with_p1_zone();
        let snapped = "p zone = 5 14504.617 9823.671 14759.729 9823.671 14759.729 9724.461 14759.729 9625.251 14504.617 9625.251 1 1 1 1 1";
        let mine = "p zone = 4 14759.729 9724.461 14900.000 9724.461 14900.000 9625.251 14759.729 9625.251 1 1 1 1";
        let snap = edit(6, 900.0, &format!("- {P1_ZONE}\n+ {snapped}\n+ {mine}\n"));
        let pre = preprocess_batch(&st, 2, vec![snap], None, &board, &owned);
        assert!(pre.mod_refused.is_empty(), "refused: {:?}", pre.mod_refused);
        assert_eq!(pre.fed.len(), 1);
        // The same onto the host's wall (a point snapped in along it).
        let wall_snapped = "p zone = 3 13719.676 10811.434 13950.552 10811.434 14181.428 10811.434";
        let mine = "p zone = 4 13950.552 10811.434 14000.000 10811.434 14000.000 10700.000 13950.552 10700.000 1 1 1 1";
        let snap = edit(7, 900.0, &format!("- {HOST_WALL}\n+ {wall_snapped}\n+ {mine}\n"));
        let pre = preprocess_batch(&st, 2, vec![snap], None, &board, &owned);
        assert!(pre.mod_refused.is_empty(), "refused: {:?}", pre.mod_refused);
        // Without a refused copy remembered, a removal of player 1's zone is vanilla's to judge.
        let sell = edit(8, 1000.0, &format!("- {P1_ZONE}\n"));
        assert!(preprocess_batch(&st, 2, vec![sell.clone()], None, &board, &owned).mod_refused.is_empty());
        // A stale sale of a copy the host refused player 2 is still refused, and so is one sent
        // with an unrelated new build (no `owed`, nothing that reshapes the removed line).
        let mut st = st;
        st.planners[2].dup_refused = vec![plan::RefusedCopy::new(P1_ZONE, 1, 7)];
        assert_eq!(preprocess_batch(&st, 2, vec![sell], None, &board, &owned).mod_refused, vec![8]);
        let far = "p garrison = 1000.5 1000.5 1";
        let sell = edit(9, 1000.0, &format!("- {P1_ZONE}\n+ {far}\n"));
        assert_eq!(preprocess_batch(&st, 2, vec![sell], None, &board, &owned).mod_refused, vec![9]);
    }

    #[test]
    fn bdup_review4_refunding_a_zone_takes_a_partners_gate_and_pick_with_no_owed() {
        // Vanilla's host check (`sub_1403c48a0`) lets a guest's edit remove another player's
        // `p gate` near a removed zone and `p pick` when a zone was removed, with no `owed`:
        // player 2 refunds its own zone, and player 1's gate and pick on it go with it.
        let mut st = ModState::new(ModConfig::default(), PathBuf::from("."));
        let zone = "p zone = 4 14759.729 9823.671 14900.000 9823.671 14900.000 9625.251 14759.729 9625.251 1 1 1 1";
        let gate = "p gate = 14830.000 9823.671 1";
        let pick = "p pick = 14830.000 9700.000 3";
        st.owners.set(zone, 2);
        st.owners.set(gate, 1);
        st.owners.set(pick, 1);
        let board = vec![P1_ZONE.to_string(), zone.to_string(), gate.to_string(), pick.to_string()];
        let owned = board.clone();
        let refund = edit(12, 1400.0, &format!("- {zone}\n- {gate}\n- {pick}\n"));
        let pre = preprocess_batch(&st, 2, vec![refund.clone()], None, &board, &owned);
        assert!(pre.mod_refused.is_empty(), "refused: {:?}", pre.mod_refused);
        assert_eq!(pre.fed.len(), 1);
        assert_eq!(pre.removes.len(), 3);
        // A refused copy of another line remembered for player 2 changes nothing.
        st.planners[2].dup_refused = vec![plan::RefusedCopy::new(P1_ZONE, 1, 11)];
        let pre = preprocess_batch(&st, 2, vec![refund], None, &board, &owned);
        assert!(pre.mod_refused.is_empty(), "refused: {:?}", pre.mod_refused);
        assert_eq!(pre.dup_refused.len(), 1, "kept: the guest has not applied a Plan since");
    }

    #[test]
    fn review3_shared_batch_sees_its_own_earlier_removals() {
        // Gemini review v0.1.8 finding 6: shared mode, two identical copies [player 1, player 2].
        // Player 2 sells its own copy, then the other one in the same batch: the second sale is of
        // player 1's copy, so player 2's refund goes to player 1.
        let mut st = ModState::new(ModConfig::default(), PathBuf::from("."));
        st.session_config.ownership_mode = OwnershipMode::Shared;
        st.owners.add(P1_ZONE, 1);
        st.owners.add(P1_ZONE, 2);
        st.planners[2].sale_base = Some(1000.0);
        let board = vec![P1_ZONE.to_string(), P1_ZONE.to_string()];
        let owned = board.clone();
        let one = edit(10, 1100.0, &format!("- {P1_ZONE}\n"));
        let two = edit(11, 1200.0, &format!("- {P1_ZONE}\n"));
        let pre = preprocess_batch(&st, 2, vec![one, two], None, &board, &owned);
        assert!(pre.mod_refused.is_empty(), "refused: {:?}", pre.mod_refused);
        assert_eq!(pre.transfers.len(), 1, "{:?}", pre.transfers);
        assert_eq!(pre.transfers[0].seq, 11);
        assert_eq!(pre.transfers[0].charge, Some((2, 100.0)));
        assert_eq!(pre.transfers[0].credit, vec![(1, 100.0)]);
    }
}
