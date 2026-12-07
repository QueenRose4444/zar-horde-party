//! Per-player co-op saves (v0.1.3), the game side. The decisions are in `coop_save` (pure); this
//! module reads and writes the game around them (docs/handoff/research/save-hooks-v0.1.3.md):
//!
//! - Hook A, the co-op snapshot `sub_1403c5880` (host, right before every resume save): forces
//!   vanilla's gate for that call so the guests' builds always go into the save (the stage-start
//!   save had none with the mod), then writes the whole team's money into the vanilla fields, so a
//!   game without the mod keeps it. The per-slot record waits for Hook B.
//! - Hook B, `progress_save` `sub_1403134a0`: once the `.progress` is on disk, the record goes to
//!   `mods/saves/<dir>/<campaign>.coop.ini` with the file's fingerprint.
//! - The campaign start `sub_1404073b0` (and `progress_load`): a continue reads the record and
//!   decides who gets which slot before any WHERE or Plan goes out.
//! - Hook E, the board resume `sub_1402d2340`: after vanilla rebuilt its guest build list, every
//!   build gets its owner (a player here, a parked slot, or the shared group), and the host's
//!   own money is settled.
//! - Joins, leaves and battle starts (called from `transport`): a late joiner gets its slot
//!   (provisional until it plays a battle), a leaver's slot is parked with its money.
//!
//! Every hook here runs on the game's main thread; none holds the state lock across vanilla.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicUsize, Ordering};
use std::sync::Mutex;

use crate::config::{StartSaveSolo, MAX_SUPPORTED_PLAYERS};
use crate::coop_book::{self, AssignConfig, CoopBook, Joiner, Outcome, PlayerId, ResumeKind, HOST_SLOT};
use crate::coop_save::{self, LiveSlot, SaveSession, Source};
use crate::game::{self, rva};
use crate::hooks::{lockstep, plan_host, planning, steam_lobby, transport};
use crate::mod_log;
use crate::paths;
use crate::plan::{self, GROUP};
use crate::protocol::{self, wrap_envelope, CashReport};
use crate::state::{self, ModState};

type FnProgressSave = unsafe extern "C" fn(*mut u8, *mut c_void) -> usize;
type FnCoopSnapshot = unsafe extern "C" fn(u8, *mut c_void) -> usize;
type FnCtxOnly = unsafe extern "C" fn(*mut c_void) -> usize;
type FnProgressLoad = unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *mut c_void) -> usize;
type FnCampaignStart = unsafe extern "C" fn(*mut c_void, u8, u8, u8, u8, u8, *mut c_void) -> usize;

static ORIG_PROGRESS_SAVE: AtomicUsize = AtomicUsize::new(0);
static ORIG_COOP_SNAPSHOT: AtomicUsize = AtomicUsize::new(0);
static ORIG_BOARD_RESUME: AtomicUsize = AtomicUsize::new(0);
static ORIG_PROGRESS_LOAD: AtomicUsize = AtomicUsize::new(0);
static ORIG_CAMPAIGN_START: AtomicUsize = AtomicUsize::new(0);

/// The record Hook A made, written by Hook B once the `.progress` is on disk.
static PENDING_SAVE: Mutex<Option<CoopBook>> = Mutex::new(None);
/// A continue is under way: read the save once the progress struct is loaded.
static LOAD_PENDING: AtomicBool = AtomicBool::new(false);
/// `progress_load` ran since the campaign start began.
static P_LOADED: AtomicBool = AtomicBool::new(false);
/// What Hook E still has to do after the continue's decisions.
static PENDING_APPLY: Mutex<Option<PendingApply>> = Mutex::new(None);
/// One player's stage money for each player count (vanilla's `calc_stage_money`), this stage.
static TERMS: Mutex<Option<Terms>> = Mutex::new(None);
/// Set once vanilla's stage-cash call has given this stage's terms (cleared at a campaign start).
static STAGE_TERMS_READY: AtomicBool = AtomicBool::new(false);
/// `CAMPAIGN_STAGE` for which `STAGE_TERMS_READY` was set (-1 = none), so `terms()` never
/// serves a previous stage's terms even when `on_stage_advance_check` leaves the flag alone.
static STAGE_TERMS_STAGE: AtomicI64 = AtomicI64::new(-1);
/// Serial of CASH_ADJUST messages (host) / the last one applied (guest).
static ADJUST_SERIAL: AtomicU32 = AtomicU32::new(0);
static WHERE_CHECKED: AtomicU32 = AtomicU32::new(0);
/// Last `CAMPAIGN_STAGE` observed on the host while in a stage, to detect stage advances (F1).
static LAST_STAGE: AtomicI64 = AtomicI64::new(-1);

/// Reset every module-level save static when a co-op session ends (F9: `ADJUST_SERIAL` must not
/// survive into the next session and drop a valid `CASH_ADJUST`).
pub fn reset_session() {
    *PENDING_SAVE.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *PENDING_APPLY.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *TERMS.lock().unwrap_or_else(|e| e.into_inner()) = None;
    LOAD_PENDING.store(false, Ordering::SeqCst);
    P_LOADED.store(false, Ordering::SeqCst);
    STAGE_TERMS_READY.store(false, Ordering::SeqCst);
    STAGE_TERMS_STAGE.store(-1, Ordering::SeqCst);
    ADJUST_SERIAL.store(0, Ordering::SeqCst);
    WHERE_CHECKED.store(0, Ordering::SeqCst);
    LAST_STAGE.store(-1, Ordering::SeqCst);
    *PLANNING_SEEN.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

#[derive(Debug, Clone, Copy)]
struct Terms {
    /// `calc_stage_money(grant share for n, 1.0)`: n = 0..=8 (0 = no grant).
    with_carry: [f64; 9],
}

impl Terms {
    fn stage(&self, n: u32) -> f64 {
        self.with_carry[(n as usize).min(8)]
    }
    /// The grant of one player for n players (the carry and the fixed part cancel).
    fn grant(&self, n: u32) -> f64 {
        self.stage(n) - self.with_carry[0]
    }
    /// A new player's stage money for n players: the grant alone (no carried savings).
    /// Not `calc_stage_money(share, 0.0)`: that is relative to the host's own carry (measured
    /// at Miami stage 4 with the host carrying 8183.40: -4085.50 where a new player gets 4097.50).
    fn fresh(&self, n: u32) -> f64 {
        self.grant(n)
    }
}

struct PendingApply {
    source: Source,
    kind: ResumeKind,
    saved_lines: Vec<(u8, Vec<String>)>,
    refund_share: f64,
    takeovers: Vec<(u8, u8)>,
    failed: Vec<u8>,
    invalid_absent: Vec<String>,
    book_n: u32,
    n_now: u32,
    host_carry: Option<f64>,
    /// The rescale put in the guests' restore cash at the load (provisional: see Hook E).
    rescale: f64,
}

unsafe fn rd<T: Copy>(r: usize) -> T {
    unsafe { *game::ptr_at::<T>(r) }
}

unsafe fn wr<T>(r: usize, v: T) {
    unsafe { *game::ptr_at::<T>(r) = v }
}

/// The co-op host of a modded session.
pub(crate) fn is_host_coop() -> bool {
    let host = unsafe { rd::<u8>(rva::COOP_PHASE) == 2 && rd::<u8>(rva::COOP_SIDE) == 0 };
    host && !state::vanilla_session()
}

fn link_is_steam() -> bool {
    unsafe { rd::<u8>(rva::LINK_KIND) == 3 }
}

fn in_stage() -> bool {
    crate::players::is_stage_state(unsafe { rd::<i64>(rva::GAME_STATE) })
}

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn rgb(c: crate::config::Rgb) -> [u8; 3] {
    [c.r, c.g, c.b]
}

// ---------------------------------------------------------------- players and IDs

fn host_joiner(st: &ModState, my_sid: u64) -> Joiner {
    let id = if my_sid != 0 { Some(PlayerId::Steam(my_sid)) } else { st.local_config.player_id.map(PlayerId::Local) };
    Joiner { session_slot: 0, id, name: st.name_of(0), provisional: false }
}

/// A guest's ID: its Steam ID over Steam (the transport proves it; a stated one is ignored), else
/// the ID its MOD_HELLO stated.
fn guest_joiner(st: &ModState, pid: u8, steam: bool, provisional: bool) -> Joiner {
    let p = &st.peers[pid as usize % MAX_SUPPORTED_PLAYERS];
    let id = if steam {
        (p.steam_id != 0).then_some(PlayerId::Steam(p.steam_id))
    } else {
        p.player_key.map(PlayerId::Local)
    };
    Joiner { session_slot: pid, id, name: st.name_of(pid), provisional }
}

fn my_sid() -> u64 {
    if link_is_steam() { unsafe { steam_lobby::my_steam_id() } } else { 0 }
}

fn assign_cfg(cfg: &crate::config::ModConfig, fresh_cash: f64) -> AssignConfig {
    AssignConfig { player_ids: cfg.player_ids, unknown: cfg.unknown_players, fresh_cash }
}

/// The session's slots, made from the players here when there is none yet (a new campaign).
/// `except`: a player joining now, who goes through `on_guest_joined` instead.
fn ensure_session(st: &mut ModState, sid: u64, except: Option<u8>) {
    if st.saves.is_some() {
        return;
    }
    let steam = link_is_steam();
    let stem = paths::progress_stem(&unsafe { game::progress_key() });
    let host = host_joiner(st, sid);
    let mut s = SaveSession::new(&stem, &host, assign_cfg(&st.session_config, 0.0));
    for g in st.active_guests() {
        if Some(g) == except {
            continue;
        }
        let j = guest_joiner(st, g, steam, false);
        s.add_slot(g, &j, g);
    }
    mod_log!("Co-op save slots started for {stem}: {:?}.", s.holder);
    st.saves = Some(s);
}

/// Pure selector for F13 part 1: pick the newer of the edit mirror `(cash, at_ms)` and the
/// guest's `CASH_REPORT` `(money, at_ms)`, falling back to `restore_cash` when neither is known.
pub(crate) fn pick_newer_cash(
    mirror: Option<(f32, u64)>,
    report: Option<(f32, u64)>,
    restore: Option<f32>,
) -> Option<f32> {
    match (mirror, report) {
        (Some((mc, mt)), Some((rc, rt))) => Some(if rt >= mt { rc } else { mc }),
        (Some((mc, _)), None) => Some(mc),
        (None, Some((rc, _))) => Some(rc),
        (None, None) => restore,
    }
}

/// A guest's planning cash as the host knows it: the newer of its edit mirror and its own last
/// `CASH_REPORT` for `report_stage` (F13), else the cash a save gave it back.
unsafe fn guest_cash_for_stage(st: &ModState, pid: u8, report_stage: u32) -> Option<f32> {
    let i = pid as usize % MAX_SUPPORTED_PLAYERS;
    let mirror = unsafe { plan_host::known_cash_with_time(st, pid) };
    let report = st.peers[i]
        .cash_report
        .filter(|(r, _)| r.stage == report_stage)
        .map(|(r, t)| (r.money, t));
    pick_newer_cash(mirror, report, st.planners[i].restore_cash)
}

unsafe fn guest_cash(st: &ModState, pid: u8) -> Option<f32> {
    let stage = unsafe { rd::<i64>(rva::CAMPAIGN_STAGE) } as u32;
    unsafe { guest_cash_for_stage(st, pid, stage) }
}

/// A guest's money at its last battle start (its leftover once the battle is won).
fn guest_start_cash(st: &ModState, pid: u8) -> Option<f32> {
    let i = pid as usize % MAX_SUPPORTED_PLAYERS;
    st.planners[i].start_cash.or_else(|| st.peers[i].cash_report.map(|(r, _)| r.battle_start))
}

// ---------------------------------------------------------------- stage money

/// Work out one player's stage money for every count, for this stage (vanilla's own
/// `calc_stage_money`, not the detour, so no lock is taken inside).
pub unsafe fn refresh_terms(ctx: *mut c_void) {
    let cfg = state::lock().session_config.clone();
    let calc = |g: f32, c: f32| f64::from(unsafe { planning::orig_calc_stage_money(g, c, ctx) });
    let mut t = Terms { with_carry: [0.0; 9] };
    t.with_carry[0] = calc(0.0, 1.0);
    for n in 1..=8usize {
        t.with_carry[n] = calc(cfg.per_player_grant_share(n), 1.0);
    }
    *TERMS.lock().unwrap_or_else(|e| e.into_inner()) = Some(t);
}

/// The same from vanilla's own stage-cash call (side 0): the terms of the stage being played.
/// At a continue's campaign start the stage is not set up yet, so terms worked out there are not
/// this stage's (measured: a 4 -> 3 player rescale of +41.67 there, +273.17 from here).
pub unsafe fn refresh_stage_terms(ctx: *mut c_void) {
    unsafe { refresh_terms(ctx) };
    STAGE_TERMS_STAGE.store(unsafe { rd::<i64>(rva::CAMPAIGN_STAGE) }, Ordering::SeqCst);
    STAGE_TERMS_READY.store(true, Ordering::SeqCst);
}

/// This stage's terms, only after this stage's own `detour_stage_cash` has produced them (F21).
fn terms() -> Option<Terms> {
    if !STAGE_TERMS_READY.load(Ordering::SeqCst) {
        return None;
    }
    let stage = unsafe { rd::<i64>(rva::CAMPAIGN_STAGE) };
    if STAGE_TERMS_STAGE.load(Ordering::SeqCst) != stage {
        return None;
    }
    *TERMS.lock().unwrap_or_else(|e| e.into_inner())
}

fn raw_terms() -> Option<Terms> {
    *TERMS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Clear previous-stage carry/restore/start state on a stage advance (F1, missed item (c)).
/// Does NOT clear `STAGE_TERMS_READY`: the per-tick `on_stage_advance_check` can run after the
/// new stage's `detour_stage_cash` has already populated `TERMS` for the new stage.
fn clear_for_stage_advance(st: &mut ModState) {
    if let Some(s) = st.saves.as_mut() {
        s.on_stage_advance();
    }
    for p in st.planners.iter_mut() {
        p.restore_cash = None;
        p.start_cash = None;
        p.cash_at_ms = 0;
    }
    for p in st.peers.iter_mut() {
        p.cash_report = None;
    }
    st.skip_next_restore_move = false;
    st.parked_refund_pending = None;
    st.pending_zone_confirm = None;
}

/// Host, called every coop tick: if `CAMPAIGN_STAGE` advanced in-session (results CONTINUE without
/// `detour_campaign_start`), clear the previous stage's `where_carry`, `loaded_kind`,
/// `restore_cash` and `start_cash` (F1, missed item (c)).
pub unsafe fn on_stage_advance_check() {
    if !is_host_coop() || !in_stage() {
        return;
    }
    if LOAD_PENDING.load(Ordering::SeqCst)
        || PENDING_APPLY.lock().unwrap_or_else(|e| e.into_inner()).is_some()
    {
        return;
    }
    let stage = unsafe { rd::<i64>(rva::CAMPAIGN_STAGE) };
    let prev = LAST_STAGE.swap(stage, Ordering::SeqCst);
    if prev >= 0 && prev != stage {
        let mut st = state::lock();
        clear_for_stage_advance(&mut st);
        mod_log!("Stage advanced ({prev} -> {stage}): cleared previous stage's save carry and restore cash.");
    }
}

unsafe fn read_last_board_str() -> String {
    let s = unsafe { *game::ptr_at::<game::OdinSlice<u8>>(rva::LAST_BOARD) };
    if s.data.is_null() || s.len <= 0 || s.len > 0x100_0000 {
        return String::new();
    }
    String::from_utf8_lossy(unsafe { s.as_slice() }).into_owned()
}

// ---------------------------------------------------------------- Hook A: the snapshot

unsafe extern "C" fn detour_coop_snapshot(mode: u8, ctx: *mut c_void) -> usize {
    let orig: FnCoopSnapshot = unsafe { std::mem::transmute(ORIG_COOP_SNAPSHOT.load(Ordering::Relaxed)) };
    if !is_host_coop() {
        return unsafe { orig(mode, ctx) };
    }
    if mode == 2 {
        unsafe { refresh_terms(ctx) };
    } else {
        // F21: a non-board snapshot (especially mode 0 stage advance) must not leave stale terms live.
        STAGE_TERMS_READY.store(false, Ordering::SeqCst);
        STAGE_TERMS_STAGE.store(-1, Ordering::SeqCst);
    }
    let phase = unsafe { rd::<i64>(rva::BATTLE_PHASE) };
    // The flag vanilla checks first for this mode (save-hooks-v0.1.3.md 1.4); with the mod it is
    // often clear (START carries each guest's own gmoney), which left the guests out of the save.
    let gate = match mode {
        1 => rva::GUEST_GMONEY_VALID,
        2 if phase == 0 => rva::GUEST_CASH_KNOWN,
        2 => rva::GUEST_GMONEY_VALID,
        _ => rva::PARTNER_CARRY_SET,
    };
    // D-24: temporarily include any host-upgraded/moved away builds tracked in `st.owners` that
    // vanilla dropped from `OWNED_LINES` (live `LAST_BOARD` lines in planning, or `board_tracked`
    // lines at mode-0/mode-1/mid-battle saves where battle start cleared `LAST_BOARD`).
    let (owned_now, board_live, extra_owned) = {
        let owned_now = unsafe { game::read_string_list(rva::OWNED_LINES) };
        let board_live = plan::board_lines_of_text(&unsafe { read_last_board_str() });
        let st = state::lock();
        let extra = st.owners.snapshot_extra_owned(&owned_now, &board_live);
        (owned_now, board_live, extra)
    };
    let saved = unsafe { rd::<u8>(gate) };
    unsafe { wr::<u8>(gate, 1) };
    let r = unsafe { plan_host::with_extra_owned_lines(&extra_owned, || orig(mode, ctx)) };
    unsafe { wr::<u8>(gate, saved) };
    unsafe { record_snapshot(mode, phase, &owned_now, &board_live) };
    r
}

/// After vanilla's snapshot: the team's money into the vanilla fields, and the per-slot record
/// for Hook B.
unsafe fn record_snapshot(mode: u8, phase: i64, owned_now: &[String], board_live: &[String]) {
    let kind = if mode == 2 && unsafe { rd::<u8>(rva::PROG_RESUME_BOARD) } != 0 { ResumeKind::Board } else { ResumeKind::Start };
    let stem = paths::progress_stem(&unsafe { game::progress_key() });
    // P keeps the stage 0-based; the file (and the record, once Hook B reads it) counts from 1.
    let stage = u32::try_from(unsafe { rd::<i64>(rva::PROG_RESUME_STAGE) }).unwrap_or(0).saturating_add(1);
    let host_cash = f64::from(unsafe { rd::<f32>(rva::PROG_COOP_HOST_CASH) });
    let host_carry = f64::from(unsafe { rd::<f32>(rva::PROG_RESUME_MONEY) });
    let vanilla_board_money = f64::from(unsafe { rd::<f32>(rva::PROG_BOARD_MONEY) });
    let sid = my_sid();
    let t = if mode == 2 { raw_terms() } else { terms() };
    let mut warns = Vec::new();
    let (book, fair, n, cfg_snap, guest_build_total) = {
        let mut st = state::lock();
        ensure_session(&mut st, sid, None);
        let n = st.money_n.unwrap_or_else(|| st.active_player_count()) as u32;
        let cfg_snap = st.session_config.clone();
        let fair = cfg_snap.start_save_solo == StartSaveSolo::Fair;
        let rescale_ok = cfg_snap.should_rescale();
        let guests = st.active_guests();
        let steam = link_is_steam();
        // Players without a slot yet get one now, EXCEPT F4 deferred mid-battle joiners (whose
        // parked slot must stay untouched until planning returns).
        for &g in &guests {
            if st.has_pending_save_join(g) {
                continue;
            }
            if st.saves.as_ref().is_some_and(|s| s.slot_of(g).is_none()) {
                let j = guest_joiner(&st, g, steam, false);
                if let Some(s) = st.saves.as_mut() {
                    s.add_slot(g, &j, g);
                }
            }
        }
        if kind == ResumeKind::Start {
            if let Some(s) = st.saves.as_mut() {
                s.parked_to_carry();
            }
        }
        let Some(session) = st.saves.clone() else { return };
        let ids_of = |slot: u8, j: &Joiner| -> Vec<PlayerId> {
            match session.book.slot(slot) {
                Some(r) if !r.ids.is_empty() => r.ids.clone(),
                _ => j.id.into_iter().collect(),
            }
        };
        let active_guests: Vec<u8> = guests
            .iter()
            .copied()
            .filter(|&g| !st.has_pending_save_join(g) && session.slot_of(g).is_some())
            .collect();
        let parked_slots: Vec<u8> = session.parked.keys().copied().collect();
        let snap_lines = coop_save::partition_snapshot_lines(
            &st.owners,
            owned_now,
            board_live,
            &active_guests,
            &parked_slots,
        );
        let guest_build_total = snap_lines.total_guest_builds();
        let mut slots = Vec::new();
        let hj = host_joiner(&st, sid);
        slots.push(LiveSlot {
            slot: HOST_SLOT,
            ids: ids_of(HOST_SLOT, &hj),
            name: st.name_of(0),
            color: rgb(st.color_of(0)),
            cash: if kind == ResumeKind::Board { host_cash } else { 0.0 },
            carry: if kind == ResumeKind::Start { host_carry } else { 0.0 },
            granted: kind == ResumeKind::Board,
            lines: Vec::new(),
        });
        for &g in &active_guests {
            let Some(slot) = session.slot_of(g) else { continue };
            let member = st.peers[g as usize % MAX_SUPPORTED_PLAYERS].battle_member;
            // Mode 0 (results CONTINUE) runs after `sub_14035b7d0` already incremented CAMPAIGN_STAGE,
            // so a spectator's CASH_REPORT for the stage just finished still carries `CAMPAIGN_STAGE - 1`.
            let cur_stage = unsafe { rd::<i64>(rva::CAMPAIGN_STAGE) } as u32;
            let report_stage = if mode == 0 { cur_stage.saturating_sub(1) } else { cur_stage };
            // F4 part 2: non-battle-members (spectators) save from `guest_cash`/`restore_cash`,
            // never from `start_cash` (which belongs to an earlier battle or is unset).
            let (cash, carry) = match kind {
                ResumeKind::Board if phase == 0 => (unsafe { guest_cash_for_stage(&st, g, report_stage) }, None),
                ResumeKind::Board if member => {
                    (guest_start_cash(&st, g).or(unsafe { guest_cash_for_stage(&st, g, report_stage) }), None)
                }
                ResumeKind::Board => (unsafe { guest_cash_for_stage(&st, g, report_stage) }, None),
                ResumeKind::Start if member => (Some(0.0), guest_start_cash(&st, g)),
                ResumeKind::Start => (Some(0.0), unsafe { guest_cash_for_stage(&st, g, report_stage) }),
            };
            if (kind == ResumeKind::Board && cash.is_none()) || (kind == ResumeKind::Start && carry.is_none()) {
                warns.push(format!("WARN: player {g}'s money is not known at this save; recorded as 0."));
            }
            let j = guest_joiner(&st, g, steam, false);
            let lines = snap_lines.active.get(&g).cloned().unwrap_or_default();
            slots.push(LiveSlot {
                slot,
                ids: ids_of(slot, &j),
                name: st.name_of(g),
                color: rgb(st.color_of(g)),
                cash: f64::from(cash.unwrap_or(0.0)),
                // A carry debt not charged yet is not in the guest's own cash: keep it in the
                // record so the team total survives a save made before `pay_carry_debts` ran.
                carry: f64::from(carry.unwrap_or(0.0)) + session.carry_debt[g as usize % MAX_SUPPORTED_PLAYERS],
                // F5: if a player's cash wasn't known on a Board save, mark ungranted so reload
                // won't pin them at $0.
                granted: kind == ResumeKind::Board && cash.is_some(),
                lines,
            });
        }
        for (&slot, p) in &session.parked {
            let rec = session.book.slot(slot);
            // Parked cash is for the count when its player left: move it to this save's count
            // ONLY when rescaling is active and the slot was granted this stage (F5, F10, D-23).
            let from = if p.money_n == 0 { session.book.money_players } else { p.money_n };
            let d = match (kind, t) {
                (ResumeKind::Board, Some(t)) if rescale_ok && p.granted && from != 0 && from != n => {
                    t.stage(n) - t.stage(from)
                }
                _ => 0.0,
            };
            let lines = snap_lines.parked.get(&slot).cloned().unwrap_or_default();
            slots.push(LiveSlot {
                slot,
                ids: rec.map(|r| r.ids.clone()).unwrap_or_default(),
                name: rec.map(|r| r.name.clone()).unwrap_or_default(),
                color: rec.map_or([0, 0, 0], |r| r.color),
                cash: if p.granted { p.cash + d } else { p.cash },
                carry: p.carry,
                granted: kind == ResumeKind::Board && p.granted,
                lines,
            });
        }
        let book = coop_save::build_save_book(&stem, stage, kind, n, slots, snap_lines.group, now_secs());
        // F1 + missed item (c) + F21: mode 0 is the results-screen CONTINUE stage advance. Clear
        // previous-stage carry/restore/start_cash right AFTER reading them for this save, and
        // record the already-incremented `CAMPAIGN_STAGE` so `on_stage_advance_check` does not
        // clear a second time after the next stage sets up.
        if mode == 0 {
            clear_for_stage_advance(&mut st);
            LAST_STAGE.store(unsafe { rd::<i64>(rva::CAMPAIGN_STAGE) }, Ordering::SeqCst);
        }
        (book, fair, n, cfg_snap, guest_build_total)
    };
    for w in warns {
        mod_log!("{w}");
    }
    let grant = t.map_or(0.0, |t| t.grant(n));
    // F12: when solo carry was split across guests, vanilla's `board_money` already restored the
    // guests' share of that solo carry; subtract it so `vanilla_fields` does not add it twice.
    let solo_carry_guests = if kind == ResumeKind::Board
        && unsafe { rd::<u8>(rva::COOP_CARRY_FROM_COOP) == 0 && rd::<u8>(rva::CARRY_ON) != 0 }
    {
        let savings = f64::from(unsafe { rd::<f32>(rva::CARRY_SAVINGS) });
        let share = cfg_snap.per_player_carry_share(n as usize);
        let kept = f64::from(crate::config::ModConfig::host_carry_kept(savings as f32, share));
        (savings - kept).max(0.0)
    } else {
        0.0
    };
    let f = coop_save::vanilla_fields(&book, vanilla_board_money, grant, solo_carry_guests, fair);
    unsafe {
        wr::<u8>(rva::PROG_COOP_PRESENT, 1);
        wr::<f32>(rva::PROG_COOP_CARRY, f.carry);
        if mode == 2 {
            wr::<f32>(rva::PROG_COOP_GMONEY, f.gmoney);
        }
        if let Some(b) = f.board_money.filter(|_| kind == ResumeKind::Board) {
            wr::<f32>(rva::PROG_BOARD_MONEY, b);
        }
        if let Some(m) = f.resume_money.filter(|_| kind == ResumeKind::Start) {
            wr::<f32>(rva::PROG_RESUME_MONEY, m);
        }
    }
    mod_log!(
        "SAVE mode {mode} ({}, stage {stage}, {n} players): coop_guest = {} {:.3} {:.3} {:.3}, {} guest builds; board_money {:.3}; resume_money {:.3}; team money {:.2}.",
        book.resume_kind.as_str(),
        unsafe { rd::<u8>(rva::PROG_COOP_PLAYED) },
        f.carry,
        unsafe { rd::<f32>(rva::PROG_COOP_GMONEY) },
        unsafe { rd::<f32>(rva::PROG_COOP_HOST_CASH) },
        guest_build_total,
        unsafe { rd::<f32>(rva::PROG_BOARD_MONEY) },
        unsafe { rd::<f32>(rva::PROG_RESUME_MONEY) },
        book.total_cash_and_carry()
    );
    for s in &book.slots {
        mod_log!(
            "SAVE slot {} {} ids [{}]: cash {:.2}, carry {:.2}, {} builds.",
            s.slot,
            s.name,
            s.ids.iter().map(|i| i.to_text()).collect::<Vec<_>>().join(", "),
            s.cash,
            s.carry,
            s.lines.len()
        );
    }
    *PENDING_SAVE.lock().unwrap_or_else(|e| e.into_inner()) = Some(book);
}

// ---------------------------------------------------------------- Hook B: progress_save

unsafe extern "C" fn detour_progress_save(p: *mut u8, ctx: *mut c_void) -> usize {
    let orig: FnProgressSave = unsafe { std::mem::transmute(ORIG_PROGRESS_SAVE.load(Ordering::Relaxed)) };
    let r = unsafe { orig(p, ctx) };
    if p as usize != game::base() + rva::PROGRESS {
        return r;
    }
    let Some(mut book) = PENDING_SAVE.lock().unwrap_or_else(|e| e.into_inner()).take() else { return r };
    let key = unsafe { game::progress_key() };
    if key.is_empty() {
        return r;
    }
    let dir = paths::progress_dir_for(&unsafe { game::progress_dir_flags() });
    let game_dir = state::lock().game_dir.clone();
    let path = paths::progress_file_path(&game_dir, dir, &key);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) => {
            mod_log!("WARN: co-op save record not written: could not read {} ({e}).", path.display());
            return r;
        }
    };
    let pt = coop_save::parse_progress(&text);
    book.fingerprint = coop_save::progress_fingerprint(&pt);
    if let Some(s) = pt.resume_stage {
        book.stage = s;
    }
    let side = paths::coop_sidecar_path(&game_dir, dir, &key);
    if let Some(parent) = side.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    match coop_book::save_file(&side, &book) {
        Ok(()) => mod_log!(
            "Co-op save record written: {} (stage {}, {}, {} slots, {} shared builds, fingerprint {:016x}).",
            side.display(),
            book.stage,
            book.resume_kind.as_str(),
            book.slots.len(),
            book.group_lines.len(),
            book.fingerprint
        ),
        Err(e) => mod_log!("WARN: co-op save record not written to {}: {e}", side.display()),
    }
    r
}

// ---------------------------------------------------------------- continue

unsafe extern "C" fn detour_campaign_start(entry: *mut c_void, a2: u8, resume: u8, a4: u8, a5: u8, a6: u8, ctx: *mut c_void) -> usize {
    let orig: FnCampaignStart = unsafe { std::mem::transmute(ORIG_CAMPAIGN_START.load(Ordering::Relaxed)) };
    let host = is_host_coop();
    if host {
        // A new campaign or a continue: the slots of the one before are done (its record is on
        // disk), and nobody's restore/start cash or prior-stage owners are due any more (F1, F17).
        let mut st = state::lock();
        st.saves = None;
        st.owners.clear();
        st.pending_save_joins.clear();
        st.skip_next_restore_move = false;
        st.parked_refund_pending = None;
        for p in st.planners.iter_mut() {
            p.restore_cash = None;
            p.start_cash = None;
            p.cash_at_ms = 0;
        }
        for p in st.peers.iter_mut() {
            p.cash_report = None;
        }
        drop(st);
        *PENDING_SAVE.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *PENDING_APPLY.lock().unwrap_or_else(|e| e.into_inner()) = None;
        P_LOADED.store(false, Ordering::SeqCst);
        STAGE_TERMS_READY.store(false, Ordering::SeqCst);
        STAGE_TERMS_STAGE.store(-1, Ordering::SeqCst);
        LAST_STAGE.store(-1, Ordering::SeqCst);
        LOAD_PENDING.store(resume != 0 && a2 == 0, Ordering::SeqCst);
    }
    let r = unsafe { orig(entry, a2, resume, a4, a5, a6, ctx) };
    if host {
        if unsafe { rd::<u8>(rva::BOARD_RESUME_PENDING) } != 0 {
            P_LOADED.store(true, Ordering::SeqCst);
            unsafe { load_if_pending(ctx, "campaign start") };
        } else {
            // No resume point: a new campaign, whose slots are made as players come.
            LOAD_PENDING.store(false, Ordering::SeqCst);
        }
    }
    r
}

unsafe extern "C" fn detour_progress_load(a: *mut c_void, b: *mut c_void, c: *mut c_void, d: *mut c_void) -> usize {
    let orig: FnProgressLoad = unsafe { std::mem::transmute(ORIG_PROGRESS_LOAD.load(Ordering::Relaxed)) };
    let r = unsafe { orig(a, b, c, d) };
    if a as usize == game::base() + rva::PROGRESS {
        P_LOADED.store(true, Ordering::SeqCst);
    }
    r
}

/// Host: a continue's save is loaded: decide who gets which slot, before any WHERE or Plan for it
/// goes out (called at the campaign start, and from those sends if they come first).
pub unsafe fn load_if_pending(_ctx: *mut c_void, why: &str) {
    if !LOAD_PENDING.load(Ordering::SeqCst) || !P_LOADED.load(Ordering::SeqCst) || !is_host_coop() {
        return;
    }
    LOAD_PENDING.store(false, Ordering::SeqCst);
    // F21: do not compute pre-stage terms here; `terms()` stays None until this stage's own
    // `detour_stage_cash` calls `refresh_stage_terms`.
    let key = unsafe { game::progress_key() };
    let stem = paths::progress_stem(&key);
    let dir = paths::progress_dir_for(&unsafe { game::progress_dir_flags() });
    let (game_dir, cfg) = {
        let st = state::lock();
        (st.game_dir.clone(), st.session_config.clone())
    };
    let ppath = paths::progress_file_path(&game_dir, dir, &key);
    let text = match std::fs::read_to_string(&ppath) {
        Ok(t) => t,
        Err(e) => {
            mod_log!("WARN: co-op continue: could not read {} ({e}); nothing restored per player.", ppath.display());
            return;
        }
    };
    let p = coop_save::parse_progress(&text);
    let spath = paths::coop_sidecar_path(&game_dir, dir, &key);
    let sidecar = match coop_book::load_file(&spath) {
        Ok(b) => b,
        Err(e) => {
            mod_log!("WARN: co-op save record {} could not be read ({e}); treated as missing.", spath.display());
            None
        }
    };
    let host_carry = sidecar.as_ref().and_then(|b| b.slot(HOST_SLOT)).map(|s| s.carry + s.cash);
    let book_n = sidecar.as_ref().map_or(0, |b| b.money_players);
    let sid = my_sid();
    // Only this stage's terms count; before vanilla's stage-cash call they are not known yet, and
    // Hook E sets the rescale again (the first Plan with the guests' gmoney goes out after it).
    let t = terms();
    let plan = {
        let mut st = state::lock();
        let steam = link_is_steam();
        let mut joiners = vec![host_joiner(&st, sid)];
        for g in st.active_guests() {
            joiners.push(guest_joiner(&st, g, steam, false));
        }
        let n_now = st.active_player_count() as u32;
        // F10 / D-23: only rescale under Recompute and never under `money_mode = per_player`.
        let rescale = match t {
            Some(t) if cfg.should_rescale() && book_n > 0 && book_n != n_now => {
                t.stage(n_now) - t.stage(book_n)
            }
            _ => 0.0,
        };
        let input = coop_save::LoadInput {
            stem: &stem,
            progress: &p,
            sidecar,
            joiners,
            cfg: assign_cfg(&cfg, t.map_or(0.0, |t| t.fresh(n_now))),
            absent_builds: cfg.absent_builds,
            absent_money: cfg.absent_money,
            n_now,
            rescale,
        };
        let plan = coop_save::plan_load(input);
        unsafe { plan_host::evict_resident(&mut st) };
        for (pid, r) in &plan.restore {
            let s = &mut st.planners[*pid as usize % MAX_SUPPORTED_PLAYERS];
            s.restore_cash = r.gmoney.map(|g| g as f32);
            s.cash_known = false;
            s.sale_base = None;
        }
        st.saves = Some(plan.session.clone());
        st.colors_dirty = true;
        st.away_names_sent = None;
        let rescale_note = match (plan.session.source, plan.session.book.resume_kind) {
            (Source::Group | Source::New, _) => "no rescale (no per-player record)".to_string(),
            (_, ResumeKind::Start) => "no rescale (stage-start save: each player gets this stage's money)".to_string(),
            (_, ResumeKind::Board) if t.is_none() && book_n > 0 && book_n != n_now => "rescale set at the board resume".to_string(),
            (_, ResumeKind::Board) => format!("rescale {rescale:+.2} each"),
        };
        mod_log!(
            "Co-op continue of {stem} ({why}): {:?} record, {} save, {} players here (record for {book_n}), {rescale_note}. Record: {}",
            plan.session.source,
            plan.session.book.resume_kind.as_str(),
            n_now,
            spath.display()
        );
        *PENDING_APPLY.lock().unwrap_or_else(|e| e.into_inner()) = Some(PendingApply {
            source: plan.session.source,
            kind: plan.session.book.resume_kind,
            saved_lines: plan.saved_lines.clone(),
            refund_share: plan.refund_share,
            takeovers: plan.takeovers.clone(),
            failed: plan.failed.clone(),
            invalid_absent: plan.invalid_absent.clone(),
            book_n,
            n_now,
            host_carry,
            rescale,
        });
        plan
    };
    for l in &plan.log {
        mod_log!("{l}");
    }
}

/// Hook E: the board resume. Vanilla has rebuilt its guest build list and set the money.
unsafe extern "C" fn detour_board_resume(ctx: *mut c_void) -> usize {
    let orig: FnCtxOnly = unsafe { std::mem::transmute(ORIG_BOARD_RESUME.load(Ordering::Relaxed)) };
    let r = unsafe { orig(ctx) };
    if is_host_coop() {
        unsafe { load_if_pending(ctx, "board resume") };
        unsafe { apply_after_resume() };
        // D-24: rebuild vanilla's partner index now that parked builds are assigned, so host
        // control of away builds works immediately without waiting for the next coop tick.
        unsafe { plan_host::rebuild_partner_index_if_needed(ctx) };
    }
    r
}

unsafe fn apply_after_resume() {
    let Some(a) = PENDING_APPLY.lock().unwrap_or_else(|e| e.into_inner()).take() else { return };
    let owned = unsafe { game::read_string_list(rva::OWNED_LINES) };
    let (keys, missing) = coop_save::match_lines(&a.saved_lines, &owned);
    let mut tell_all = Vec::new();
    let mut tell_host = Vec::new();
    {
        let mut st = state::lock();
        let Some(session) = st.saves.clone() else { return };
        st.owners.clear();
        // Owners are rebuilt from the save: an older reprice baseline keyed by the previous owners
        // would misattribute the next reprice (Opus review of the v0.1.4 job).
        st.reprice_base.clear();
        let mut count: BTreeMap<u8, usize> = BTreeMap::new();
        for (line, key) in owned.iter().zip(&keys) {
            let owner = match *key {
                Some(slot) if slot != GROUP => match session.holder.get(&slot) {
                    Some(&pid) if pid != 0 => pid,
                    Some(_) => GROUP,
                    None => plan::parked_owner(slot),
                },
                _ => GROUP,
            };
            // One copy per owned line: identical lines of two slots stay two copies (T-106).
            st.owners.add(line, owner);
            *count.entry(owner).or_insert(0) += 1;
        }
        mod_log!(
            "OWNERS after the continue: {} guest builds: {}; {} saved builds not found in the game{}.",
            owned.len(),
            count.iter().map(|(o, n)| format!("{} x{n}", st.name_of(*o))).collect::<Vec<_>>().join(", "),
            missing.len(),
            if missing.is_empty() { String::new() } else { format!(" ({:?})", missing) }
        );
        if st.owners.has_parked() {
            plan_host::mark_partner_index_dirty();
        }
        LAST_STAGE.store(unsafe { rd::<i64>(rva::CAMPAIGN_STAGE) }, Ordering::SeqCst);
        if session.source == Source::Group && !owned.is_empty() {
            tell_all.push(coop_save::group_notice());
        }
        // The host's own money: its share_with_team share, and with `fair` its own carry only.
        unsafe {
            if a.refund_share != 0.0 {
                let m = rd::<f32>(rva::LOCAL_MONEY);
                wr::<f32>(rva::LOCAL_MONEY, m + a.refund_share as f32);
                mod_log!("Host gets {:.2} of the absent players' money (share_with_team): cash {m} -> {}.", a.refund_share, m + a.refund_share as f32);
            }
            let resume_money = f64::from(rd::<f32>(rva::PROG_RESUME_MONEY));
            if a.kind == ResumeKind::Start
                && a.source == Source::Sidecar
                && let Some(hc) = a.host_carry
                && (hc - resume_money).abs() > 0.005
            {
                // `start_save_solo = fair` put the whole team's leftover in resume_money; in
                // co-op the host carries only its own.
                let d = (hc - resume_money) as f32;
                let m = rd::<f32>(rva::LOCAL_MONEY);
                wr::<f32>(rva::LOCAL_MONEY, m + d);
                wr::<f32>(rva::CARRY_SAVINGS, hc as f32);
                mod_log!("Host's carried savings set to its own {hc:.2} (the save held {resume_money:.2}): cash {m} -> {}.", m + d);
            }
        }
        if a.kind == ResumeKind::Board
            && a.source == Source::Sidecar
            && a.book_n > 0
            && a.book_n != a.n_now
            && st.session_config.should_rescale()
        {
            // The host's cash is for the save's count: the coop tick rescales it (and only it:
            // F15 sets `skip_next_restore_move` so the initial continue rescale tick leaves the
            // already-scaled `restore_cash` alone, while later rescales move `restore_cash` too).
            st.money_n = Some(a.book_n as usize);
            st.money_live = true;
            st.stage_cash_n = None;
            st.skip_next_restore_move = true;
            mod_log!("RESCALE: the host's cash is for {} players, {} are here: rescaled by the coop tick.", a.book_n, a.n_now);
            // The guests' restore cash: the rescale with this stage's terms (vanilla's stage-cash
            // call has run by now; the load may have come before it).
            match terms() {
                Some(t) => {
                    let now = t.stage(a.n_now) - t.stage(a.book_n);
                    let d = now - a.rescale;
                    let mut moved = Vec::new();
                    if d.abs() > 0.005 {
                        for &pid in session.holder.values().filter(|p| **p != 0) {
                            let s = &mut st.planners[pid as usize % MAX_SUPPORTED_PLAYERS];
                            if let Some(c) = s.restore_cash {
                                s.restore_cash = Some(c + d as f32);
                                moved.push(format!("{pid}: {c:.2} -> {:.2}", c + d as f32));
                            }
                        }
                    }
                    mod_log!(
                        "RESCALE guests: {:+.2} each for {} -> {} players this stage (at the load {:+.2}){}.",
                        now,
                        a.book_n,
                        a.n_now,
                        a.rescale,
                        if moved.is_empty() { String::new() } else { format!("; restore cash {}", moved.join(", ")) }
                    );
                }
                None => mod_log!("WARN: RESCALE guests: this stage's money is not known yet; the guests keep the saved cash unscaled."),
            }
        }
        for (pid, slot) in &a.takeovers {
            let builds = count.get(pid).copied().unwrap_or(0);
            tell_all.push(coop_save::takeover_notice(&st.name_of(*pid), &session.slot_label(*slot), builds));
        }
        if !a.failed.is_empty() || !a.invalid_absent.is_empty() {
            if let Some(s) = st.saves.as_mut()
                && !s.fail_told
            {
                s.fail_told = true;
                for pid in &a.failed {
                    tell_host.push(coop_save::invariant_notice(&st.name_of(*pid)));
                }
                for label in &a.invalid_absent {
                    tell_host.push(coop_save::invalid_absent_notice(label));
                }
            }
        }
    }
    // Every guest gets a Plan with its own gmoney now.
    unsafe { wr::<u8>(rva::COOP_RESEND_PLAN, 1) };
    for t in tell_host {
        transport::queue_tell(t);
    }
    for t in tell_all {
        notify_all(&t);
    }
}

// ---------------------------------------------------------------- WHERE

/// Where WHERE's carried savings sit: `[0]` 0x10, u32, u32 L + L bytes, u32, u8, u32, then the
/// f32 (save-hooks-v0.1.3.md 3.4), so at `18 + L`.
pub fn where_carry_offset(p: &[u8]) -> Option<usize> {
    if p.first() != Some(&protocol::vanilla_msg::WHERE) || p.len() < 9 {
        return None;
    }
    let l = u32::from_le_bytes(p[5..9].try_into().ok()?) as usize;
    let off = 18usize.checked_add(l)?;
    (p.len() >= off + 4).then_some(off)
}

/// WHERE with the carried savings `c`.
pub fn where_with_carry(p: &[u8], c: f32) -> Option<Vec<u8>> {
    let off = where_carry_offset(p)?;
    let mut v = p.to_vec();
    v[off..off + 4].copy_from_slice(&c.to_le_bytes());
    Some(v)
}

/// Host: vanilla's WHERE for guest `pid` (a late joiner gets the cached one): its own carried
/// savings when a continued save gave it some.
pub fn where_for(pid: u8, payload: &[u8]) -> Vec<u8> {
    let want = state::lock().saves.as_ref().and_then(|s| s.where_carry.get(pid as usize).copied().flatten());
    want.and_then(|c| where_with_carry(payload, c)).unwrap_or_else(|| payload.to_vec())
}

/// Host: vanilla is sending WHERE. When a continued save gave the guests their own carried
/// savings, send each (or the single targeted guest `target`, missed item (a)) its own (vanilla's
/// one value is every guest's together). True = sent.
pub unsafe fn host_send_where_per_guest(payload: &[u8], target: Option<u8>) -> bool {
    let per = {
        let st = state::lock();
        match (st.saves.as_ref(), target) {
            (Some(s), Some(pid)) => s.where_carry.get(pid as usize).copied().flatten().is_some(),
            (Some(s), None) => s.where_carry.iter().any(|c| c.is_some()),
            (None, _) => false,
        }
    };
    if !per {
        return false;
    }
    let Some(off) = where_carry_offset(payload) else {
        if WHERE_CHECKED.swap(1, Ordering::Relaxed) == 0 {
            mod_log!("WARN: WHERE ({} bytes) has no carried savings where expected: sent unchanged.", payload.len());
        }
        return false;
    };
    let vanilla = f32::from_le_bytes(payload[off..off + 4].try_into().unwrap_or([0; 4]));
    let expect = unsafe { planning::partner_carry_now() };
    if (vanilla - expect).abs() > 0.01 {
        if WHERE_CHECKED.swap(1, Ordering::Relaxed) == 0 {
            mod_log!("WARN: WHERE byte {off} holds {vanilla}, not the carried savings {expect}: sent unchanged.");
        }
        return false;
    }
    if WHERE_CHECKED.swap(2, Ordering::Relaxed) != 2 {
        mod_log!("WHERE carried savings found at byte {off} (= 18 + key length): {vanilla}.");
    }
    let targets: Vec<(u8, Option<f32>)> = {
        let st = state::lock();
        let w = st.saves.as_ref().map(|s| s.where_carry).unwrap_or([None; MAX_SUPPORTED_PLAYERS]);
        st.peers[1..]
            .iter()
            .filter(|p| p.active && p.gets_vanilla && target.is_none_or(|t| t == p.player_id))
            .map(|p| (p.player_id, w[p.player_id as usize % MAX_SUPPORTED_PLAYERS]))
            .collect()
    };
    for (pid, c) in targets {
        let bytes = c.and_then(|c| where_with_carry(payload, c)).unwrap_or_else(|| payload.to_vec());
        if crate::logger::verbose() {
            mod_log!("WHERE -> player {pid}: carried savings {:?} (vanilla {vanilla}).", c);
        }
        unsafe { transport::host_send_raw_to_peer(pid, &bytes) };
    }
    true
}

// ---------------------------------------------------------------- joins, leaves, battles

fn notify_all(text: &str) {
    transport::queue_tell(text.to_string());
    let pkt = wrap_envelope(0, 0, &protocol::encode_notice(text));
    unsafe { transport::host_broadcast_raw(&pkt, None) };
}

/// Host, planning only (from `flush_pending_joins`): charge every guest's pending carry debt (a
/// negative restored carry, which WHERE cannot carry: `coop_save::split_where_carry`) once, through
/// `CASH_ADJUST`, as soon as the guest has reported this stage's cash.
unsafe fn pay_carry_debts(cur_stage: i64) {
    let mut sends: Vec<(u8, f32)> = Vec::new();
    {
        let mut st = state::lock();
        if st.saves.is_none() {
            return;
        }
        for pid in 1..MAX_SUPPORTED_PLAYERS as u8 {
            let i = pid as usize;
            let debt = st.saves.as_ref().map_or(0.0, |s| s.carry_debt[i]);
            if debt == 0.0 || !st.peers.get(i).is_some_and(ModState::is_player) {
                continue;
            }
            let report_stage = st.peers[i].cash_report.map(|(r, _)| r.stage);
            let pending = st.has_pending_save_join(pid);
            let Some(delta) = coop_save::carry_debt_due(debt, report_stage, cur_stage, pending) else {
                // A debt too small to send is dropped (|debt| <= 0.005).
                if debt.abs() <= 0.005
                    && let Some(s) = st.saves.as_mut()
                {
                    s.carry_debt[i] = 0.0;
                }
                continue;
            };
            if let Some(s) = st.saves.as_mut() {
                s.carry_debt[i] = 0.0;
            }
            if let Some((r, at)) = st.peers[i].cash_report.as_mut() {
                r.money += delta;
                *at = transport::now_ms();
            }
            if st.planners[i].cash_known {
                st.planners[i].cash += delta;
                st.planners[i].cash_at_ms = transport::now_ms();
            }
            if let Some(b) = st.planners[i].sale_base.as_mut() {
                *b += delta;
            }
            sends.push((pid, delta));
        }
    }
    for (pid, delta) in sends {
        let serial = ADJUST_SERIAL.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
        let pkt = wrap_envelope(0, 0, &protocol::encode_cash_adjust(serial, delta));
        unsafe { transport::host_send_raw_to_peer(pid, &pkt) };
        mod_log!("CASH_ADJUST #{serial} -> player {pid}: {delta:+.2} (restored carry debt, which WHERE cannot carry).");
    }
}

/// Host, called every coop tick: run save-slot assignment for any guests whose join was held
/// during a battle/results screen (once planning returns — and if the stage advanced across
/// CONTINUE, once the host has stage terms and the guest has reported its new stage's cash, B1)
/// or while waiting for stage terms.
pub unsafe fn flush_pending_joins() {
    if !is_host_coop() || !in_stage() {
        return;
    }
    let planning_now = unsafe { rd::<u8>(rva::COOP_IN_BATTLE) == 0 && rd::<i64>(rva::BATTLE_PHASE) == 0 };
    if !planning_now {
        return;
    }
    let cur_stage = unsafe { rd::<i64>(rva::CAMPAIGN_STAGE) };
    unsafe { pay_carry_debts(cur_stage) };
    let have_terms = terms().is_some();
    let ready: Vec<crate::state::PendingSaveJoin> = {
        let mut st = state::lock();
        if st.pending_save_joins.is_empty() {
            return;
        }
        let mut out = Vec::new();
        let mut keep = Vec::new();
        for j in std::mem::take(&mut st.pending_save_joins) {
            if !st.peers.get(j.pid as usize).is_some_and(ModState::is_player) {
                continue;
            }
            let report_stage = st.peers[j.pid as usize].cash_report.map(|(r, _)| r.stage);
            if coop_save::deferred_join_ready(j.wait_for_terms, j.joined_stage, cur_stage, have_terms, report_stage) {
                out.push(j);
            } else {
                keep.push(j);
            }
        }
        st.pending_save_joins = keep;
        out
    };
    for j in ready {
        if cur_stage != j.joined_stage {
            mod_log!(
                "Co-op save: stage advanced ({} -> {cur_stage}) and player {} loaded it; processing deferred slot join.",
                j.joined_stage,
                j.pid
            );
        } else if j.wait_for_terms && !j.from_battle_or_results {
            mod_log!("Co-op save: stage terms ready; processing held slot join for player {}.", j.pid);
        } else {
            mod_log!("Co-op save: planning returned; processing deferred slot join for player {}.", j.pid);
        }
        unsafe { on_guest_joined_inner(j.pid, j.from_battle_or_results) };
    }
}

/// Host: guest `pid` just joined (its Hello). In a campaign with save slots it gets its own slot
/// back, takes over a free one (provisional until it plays a battle), or starts fresh.
pub unsafe fn on_guest_joined(pid: u8) {
    unsafe { on_guest_joined_inner(pid, false) };
}

unsafe fn on_guest_joined_inner(pid: u8, deferred: bool) {
    if !is_host_coop() || pid == 0 || pid as usize >= MAX_SUPPORTED_PLAYERS {
        return;
    }
    // F17: never mutate `st.saves` from the menu/lobby outside a stage.
    if !in_stage() {
        return;
    }
    // F4: hold slot changes (reclaim or unpark) for a guest joining during a battle or on the
    // results screen until planning is back (so `CASH_ADJUST` is not dropped and parked slots stay
    // intact across a mid-battle/results save).
    let in_battle_or_results = unsafe { rd::<u8>(rva::COOP_IN_BATTLE) != 0 || rd::<i64>(rva::BATTLE_PHASE) != 0 };
    let cur_stage_now = unsafe { rd::<i64>(rva::CAMPAIGN_STAGE) };
    if in_battle_or_results {
        let mut st = state::lock();
        if st.queue_pending_save_join(pid, false, cur_stage_now, true) {
            mod_log!("Co-op save: player {pid} joined during battle/results (stage {cur_stage_now}); holding slot assignment until planning returns.");
        }
        // On a continued save, vanilla's WHERE carries the whole guest group's summed carry: keep
        // this deferred guest's WHERE at 0.0 so onboarding does not hand them every guest's carry.
        if let Some(s) = st.saves.as_mut()
            && s.loaded_kind.is_some()
            && s.where_carry[pid as usize].is_none()
        {
            s.where_carry[pid as usize] = Some(0.0);
        }
        return;
    }
    let sid = my_sid();
    let steam = link_is_steam();
    let t = terms();
    let vanilla_where_carry = if deferred { unsafe { planning::partner_carry_now() } } else { 0.0 };
    let mut notices = Vec::new();
    let mut tell_host = Vec::new();
    let mut adjust: Option<(u8, f32)> = None;
    let mut owners_changed = false;
    let mut log = Vec::new();
    {
        let mut st = state::lock();
        ensure_session(&mut st, sid, Some(pid));
        if st.saves.as_ref().is_some_and(|s| s.slot_of(pid).is_some()) {
            return;
        }
        let joiner = guest_joiner(&st, pid, steam, true);
        let n_new = st.active_player_count() as u32;
        let n_old = st.money_n.map_or(n_new.saturating_sub(1).max(1), |n| n as u32);
        let rescale_ok = st.session_config.should_rescale();
        // F19: build AssignConfig fresh from `session_config` so hot-reloaded settings apply.
        let fresh_cash = t.map_or(0.0, |t| t.fresh(n_new));
        let fresh_cfg = assign_cfg(&st.session_config, fresh_cash);
        let Some(mut s) = st.saves.clone() else { return };
        let held_where_carry = s.where_carry[pid as usize].unwrap_or(vanilla_where_carry);
        s.cfg = fresh_cfg;
        let after = coop_book::reclaim(&s.book, &s.assignment, &joiner, &fresh_cfg);
        log.extend(after.log[s.assignment.log.len().min(after.log.len())..].iter().cloned());
        let Some(&(_, outcome)) = after.per_joiner.last() else { return };
        // F23: verify book invariant before committing a late join; downgrade to Fresh on failure.
        let inv_check = {
            let one = coop_book::Assignment {
                per_joiner: vec![(pid, outcome)],
                absent: Vec::new(),
                log: Vec::new(),
                joiners: vec![joiner.clone()],
            };
            let (cand, _, added) = coop_book::record_aliases(&s.book, &one);
            coop_book::check_invariant(&s.book, &cand, added)
        };
        if let Err(e) = inv_check {
            log.clear();
            log.push(format!("{e} (late join session {pid}: made fresh)"));
            s.add_slot(pid, &Joiner { provisional: false, ..joiner }, pid);
            s.where_carry[pid as usize] = if deferred {
                Some(held_where_carry)
            } else {
                s.loaded_kind.is_some().then_some(0.0)
            };
            if !s.fail_told {
                s.fail_told = true;
                tell_host.push(coop_save::invariant_notice(&st.name_of(pid)));
            }
            st.saves = Some(s);
            drop(st);
            for l in log {
                mod_log!("{l}");
            }
            for t in tell_host {
                transport::queue_tell(t);
            }
            return;
        }
        // A provisional holder this join displaced.
        let displaced = s
            .assignment
            .per_joiner
            .iter()
            .zip(after.per_joiner.iter())
            .find(|(b, a)| b.0 == a.0 && b.1 != a.1)
            .map(|(_, a)| *a);
        let book_n = s.book.money_players;
        let loaded = s.loaded_kind.is_some();
        match outcome {
            Outcome::Known { original } | Outcome::TakeOver { original, .. } => {
                if let Some((dpid, dnew)) = displaced {
                    // The real owner is back: the provisional holder's slot (its builds and the
                    // money it has now) goes to them, and the holder moves on.
                    let Some(c_d) = (unsafe { guest_cash(&st, dpid) }) else {
                        log.clear();
                        log.push(format!(
                            "RECLAIM deferred: player {dpid}'s cash is not known yet; player {pid} starts fresh instead."
                        ));
                        s.add_slot(pid, &Joiner { provisional: false, ..joiner }, pid);
                        s.where_carry[pid as usize] = if deferred {
                            Some(held_where_carry)
                        } else {
                            loaded.then_some(0.0)
                        };
                        st.saves = Some(s);
                        drop(st);
                        for l in log {
                            mod_log!("{l}");
                        }
                        return;
                    };
                    let target_n = if rescale_ok { n_old } else { n_new };
                    let parked_s2 = match dnew {
                        Outcome::TakeOver { original: s2, .. } | Outcome::Known { original: s2 } => s.parked.get(&s2),
                        Outcome::Fresh { .. } => None,
                    };
                    let stage_fn = |n: u32| t.map_or(0.0, |t| t.stage(n));
                    let needs_join_rescale_terms = rescale_ok && n_new != n_old && t.is_none();
                    let displaced_calc = if needs_join_rescale_terms {
                        None
                    } else {
                        coop_save::displaced_new_cash(
                            dnew,
                            parked_s2,
                            book_n,
                            target_n,
                            rescale_ok,
                            loaded,
                            t.map(|t| t.fresh(target_n)),
                            t.as_ref().map(|_| &stage_fn as &dyn Fn(u32) -> f64),
                        )
                    };
                    let Some((new_cash, disp_where_carry)) = displaced_calc else {
                        log.clear();
                        if st.queue_pending_save_join(pid, true, cur_stage_now, deferred) {
                            log.push(format!(
                                "RECLAIM held: stage terms not ready yet for player {pid} displacing player {dpid}; waiting until terms exist."
                            ));
                        }
                        if loaded && s.where_carry[pid as usize].is_none() {
                            s.where_carry[pid as usize] = Some(0.0);
                            st.saves = Some(s);
                        }
                        drop(st);
                        for l in log {
                            mod_log!("{l}");
                        }
                        return;
                    };
                    // T-63: the REASSIGN line shows what the displaced player is given.
                    if matches!(dnew, Outcome::Fresh { .. }) {
                        coop_book::set_reassign_fresh_cash(&mut log, dpid, new_cash);
                    }
                    let moved = st.owners.reassign(dpid, pid);
                    st.reassign_reprice_base(dpid, pid);
                    owners_changed = true;
                    // F10 / D-23: only add join rescale delta when rescaling is active.
                    let d_join = if rescale_ok {
                        t.map_or(0.0, |t| t.stage(n_new) - t.stage(n_old))
                    } else {
                        0.0
                    };
                    // A carry debt the displaced holder still owed belongs to this slot's money,
                    // which the owner now takes as an absolute `gmoney`: fold it in there.
                    let d_debt = s.take_carry_debt(dpid);
                    st.planners[pid as usize].restore_cash = Some((f64::from(c_d) + d_join + d_debt) as f32);
                    s.where_carry[pid as usize] = if deferred {
                        Some(held_where_carry)
                    } else {
                        s.where_carry[dpid as usize]
                    };
                    s.holder.insert(original, pid);
                    // Where the displaced player goes now.
                    match dnew {
                        Outcome::TakeOver { original: s2, .. } | Outcome::Known { original: s2 } => {
                            st.owners.reassign(plan::parked_owner(s2), dpid);
                            st.reassign_reprice_base(plan::parked_owner(s2), dpid);
                            s.holder.insert(s2, dpid);
                            s.parked.remove(&s2);
                        }
                        Outcome::Fresh { .. } => {
                            let dj = guest_joiner(&st, dpid, steam, false);
                            if let Some(slot) = s.add_slot(dpid, &dj, dpid) {
                                s.holder.insert(slot, dpid);
                            }
                        }
                    }
                    // Missed item (b): reset the displaced player's `where_carry` to its new slot's
                    // carry rather than leaving the reclaimed slot's carry on `dpid`.
                    s.where_carry[dpid as usize] = disp_where_carry;
                    let delta = (new_cash - f64::from(c_d)) as f32;
                    adjust = Some((dpid, delta));
                    let i = dpid as usize;
                    if st.plan_resident == Some(dpid) {
                        unsafe { plan_host::evict_resident(&mut st) };
                    }
                    if st.planners[i].cash_known {
                        st.planners[i].cash += delta;
                        st.planners[i].cash_at_ms = transport::now_ms();
                    }
                    if let Some(b) = st.planners[i].sale_base.as_mut() {
                        *b += delta;
                    }
                    st.planners[i].restore_cash = None;
                    log.push(format!(
                        "RECLAIM session={pid} slot={original}: {moved} builds and cash {c_d:.2} from player {dpid}; player {dpid} cash {c_d:.2} -> {new_cash:.2}."
                    ));
                    notices.push(coop_save::reclaim_notice(&st.name_of(pid), &st.name_of(dpid)));
                } else {
                    let p = s.parked.remove(&original);
                    let moved = st.owners.reassign(plan::parked_owner(original), pid);
                    st.reassign_reprice_base(plan::parked_owner(original), pid);
                    if moved > 0 {
                        owners_changed = true;
                    }
                    let r = match (p, t) {
                        (Some(p), Some(t)) => {
                            coop_save::parked_restore(&p, book_n, n_new, rescale_ok, &|n| t.stage(n))
                        }
                        (Some(p), None) if p.granted => {
                            coop_save::GuestRestore { gmoney: Some(p.cash + p.carry), where_carry: 0.0 }
                        }
                        (Some(p), None) => {
                            coop_save::GuestRestore { gmoney: None, where_carry: p.cash + p.carry }
                        }
                        (None, _) => coop_save::GuestRestore::default(),
                    };
                    // Deliver through one channel only: for a held-over (deferred) join keep
                    // `where_carry` equal to what the guest already holds (`held_where_carry`) so
                    // a later WHERE re-send moves nothing, and send ungranted carry via CASH_ADJUST.
                    let delivery = coop_save::plan_join_delivery(r, deferred, held_where_carry);
                    st.planners[pid as usize].restore_cash = delivery.gmoney;
                    st.planners[pid as usize].cash_known = false;
                    s.where_carry[pid as usize] = delivery.where_carry;
                    s.holder.insert(original, pid);
                    if delivery.resend_plan {
                        owners_changed = true;
                    }
                    if let Some(delta) = delivery.cash_adjust {
                        adjust = Some((pid, delta));
                    }
                    log.push(format!(
                        "RESTORE session={pid} slot={original}: {moved} builds, gmoney {}, carry {:.2}{}.",
                        r.gmoney.map_or("own stage cash".to_string(), |g| format!("{g:.2}")),
                        r.where_carry,
                        if deferred {
                            format!(" (deferred: where_carry held at {held_where_carry:.2})")
                        } else {
                            String::new()
                        }
                    ));
                    if matches!(outcome, Outcome::TakeOver { .. }) {
                        notices.push(coop_save::takeover_notice(&st.name_of(pid), &s.slot_label(original), moved));
                    }
                }
                s.parked.remove(&original);
            }
            Outcome::Fresh { .. } => {
                s.add_slot(pid, &joiner, pid);
                s.where_carry[pid as usize] = if deferred {
                    Some(held_where_carry)
                } else {
                    loaded.then_some(0.0)
                };
            }
        }
        if let Some((target_pid, delta)) = adjust {
            let cur_stage = unsafe { rd::<i64>(rva::CAMPAIGN_STAGE) } as u32;
            if let Some((r, at)) = st.peers[target_pid as usize].cash_report.as_mut()
                && r.stage == cur_stage
            {
                r.money += delta;
                *at = transport::now_ms();
            }
        }
        s.assignment = after;
        s.assignment.absent.retain(|slot| !s.holder.contains_key(slot));
        // A negative restored carry cannot travel in WHERE: `pay_carry_debts` charges it instead.
        for (p, owed) in s.settle_negative_where_carry() {
            log.push(format!("RESTORE session={p}: carry {owed:.2} is a debt WHERE cannot carry; charged by CASH_ADJUST once its stage cash is reported."));
        }
        st.saves = Some(s);
        // B4 & B5: re-derive and re-send slot colours and away slot names whenever save slots change.
        st.colors_dirty = true;
        st.away_names_sent = None;
    }
    // F8: resend Plans to every guest whenever build ownership changed, sync real OWNED_LINES
    // (B2b), and refresh partner index (D-24).
    if owners_changed {
        unsafe { wr::<u8>(rva::COOP_RESEND_PLAN, 1) };
        plan_host::mark_owned_lines_dirty();
        plan_host::mark_partner_index_dirty();
    }
    for l in log {
        mod_log!("{l}");
    }
    if let Some((dpid, delta)) = adjust {
        let serial = ADJUST_SERIAL.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
        let pkt = wrap_envelope(0, 0, &protocol::encode_cash_adjust(serial, delta));
        unsafe { transport::host_send_raw_to_peer(dpid, &pkt) };
        mod_log!("CASH_ADJUST #{serial} -> player {dpid}: {delta:+.2}.");
    }
    for t in tell_host {
        transport::queue_tell(t);
    }
    for n in notices {
        notify_all(&n);
    }
}

/// Host, under the state lock, before a leaving guest's slot is emptied: its save slot is parked
/// with its money, and its builds stay locked under that slot (no later join can orphan them).
pub(crate) unsafe fn on_guest_leaving(st: &mut ModState, pid: u8) {
    if !is_host_coop() || pid == 0 || pid as usize >= MAX_SUPPORTED_PLAYERS {
        return;
    }
    // F4: if this guest's join was deferred during battle/results or for terms, drop it.
    st.pending_save_joins.retain(|j| j.pid != pid);
    // F17: return early only in the menu/lobby with no save session. If a save session already
    // exists, still park the leaving guest even outside `in_stage()` (e.g. during a scene load),
    // so their slot is never orphaned from the next sidecar.
    let in_stage_now = in_stage();
    if !in_stage_now && st.saves.is_none() {
        return;
    }
    if in_stage_now {
        ensure_session(st, my_sid(), None);
    }
    let phase = unsafe { rd::<i64>(rva::BATTLE_PHASE) };
    let member = st.peers[pid as usize].battle_member;
    // F4 part 2: non-battle-members save from `guest_cash`, never `start_cash`.
    let cash = if phase == 0 || !member {
        unsafe { guest_cash(st, pid) }
    } else {
        guest_start_cash(st, pid).or(unsafe { guest_cash(st, pid) })
    };
    // If the guest left before its stage cash was known (e.g. during a Stage-Start scene load),
    // preserve any unapplied `where_carry` override so its carried savings are not lost.
    let carry = if cash.is_none() {
        st.saves
            .as_ref()
            .and_then(|s| s.where_carry.get(pid as usize).copied().flatten())
            .map_or(0.0, f64::from)
    } else {
        0.0
    };
    let n = st.money_n.unwrap_or_else(|| st.active_player_count()) as u32;
    // F5: mark `granted` explicitly (false if cash was unknown so reload doesn't pin at $0).
    let Some(slot) = st.saves.as_mut().and_then(|s| s.park(pid, f64::from(cash.unwrap_or(0.0)), carry, n, cash.is_some())) else { return };
    let moved = st.owners.reassign(pid, plan::parked_owner(slot));
    st.reassign_reprice_base(pid, plan::parked_owner(slot));
    if moved > 0 {
        plan_host::mark_partner_index_dirty();
    }
    st.colors_dirty = true;
    st.away_names_sent = None;
    mod_log!(
        "PARK session={pid} slot={slot}: cash {}, carry {carry:.2} (granted={}) for {n} players, {moved} builds kept for them.",
        cash.map_or("unknown (0)".to_string(), |c| format!("{c:.2}")),
        cash.is_some()
    );
}

/// Host, at a battle start: the provisional takeovers of the battle's members become final, and
/// their `restore_cash` is cleared (F1: planning cash is settled once battle begins).
pub unsafe fn on_battle_start(members: &[u8]) {
    let log = {
        let mut st = state::lock();
        st.parked_refund_pending = None;
        st.pending_zone_confirm = None;
        for &m in members {
            if (m as usize) < MAX_SUPPORTED_PLAYERS {
                st.planners[m as usize].restore_cash = None;
            }
        }
        let Some(s) = st.saves.as_mut() else { return };
        let mut m = members.to_vec();
        m.push(0);
        s.confirm(&m)
    };
    for l in log {
        mod_log!("{l}");
    }
}

/// Host: a CASH_REPORT from guest `pid`.
pub fn on_cash_report(pid: u8, r: CashReport) {
    let recorded = {
        let mut st = state::lock();
        if let Some(p) = st.peers.get_mut(pid as usize) {
            p.cash_report = Some((r, transport::now_ms()));
            true
        } else {
            false
        }
    };
    if recorded && crate::logger::verbose() {
        mod_log!(
            "CASH_REPORT <- player {pid}: stage {}, money {:.2} (battle_start {:.2}, carry {:.2}).",
            r.stage,
            r.money,
            r.battle_start,
            r.carry
        );
    }
}

// ---------------------------------------------------------------- guest side

/// Guest: when planning was first seen on the current stage (None outside planning). Feeds the
/// cash-report fallback for a stage whose `stage_cash` call this session never saw.
static PLANNING_SEEN: Mutex<Option<(i64, u64)>> = Mutex::new(None);

fn planning_since(cur_stage: i64, battle_phase: i64, now: u64) -> Option<u64> {
    let mut seen = PLANNING_SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if battle_phase != 0 || cur_stage < 0 {
        *seen = None;
        return None;
    }
    match *seen {
        Some((s, t)) if s == cur_stage => Some(t),
        _ => {
            *seen = Some((cur_stage, now));
            Some(now)
        }
    }
}

/// Guest, every coop tick: tell the host its own money when it changed (the host otherwise knows
/// it only from this guest's edits, and a save needs it).
pub unsafe fn guest_cash_report_tick() {
    if state::vanilla_session() || !in_stage() {
        *PLANNING_SEEN.lock().unwrap_or_else(|e| e.into_inner()) = None;
        return;
    }
    let cur_stage = unsafe { rd::<i64>(rva::CAMPAIGN_STAGE) };
    let battle_phase = unsafe { rd::<i64>(rva::BATTLE_PHASE) };
    // Kept current every tick (before any early return), outside the state lock.
    let planning_at = planning_since(cur_stage, battle_phase, transport::now_ms());
    let plan_key_mismatch = unsafe { rd::<u8>(rva::PLAN_KEY_MISMATCH) != 0 };
    let r = unsafe {
        CashReport {
            stage: cur_stage as u32,
            money: rd::<f32>(rva::LOCAL_MONEY),
            battle_start: rd::<f32>(rva::BATTLE_START_MONEY),
            carry: rd::<f32>(rva::CARRY_SAVINGS),
        }
    };
    if !(r.money.is_finite() && r.battle_start.is_finite() && r.carry.is_finite()) {
        return;
    }
    let now = transport::now_ms();
    let my_id = {
        let mut st = state::lock();
        if st.host_modded != Some(true) || st.cash_report_sent == Some(r) {
            return;
        }
        if !coop_save::guest_cash_report_ready(
            st.cash_report_sent.map(|c| c.stage),
            cur_stage,
            st.stage_cash_stage,
            st.stage_cash_at_ms,
            now,
            battle_phase,
            plan_key_mismatch,
            planning_at,
        ) {
            return;
        }
        st.cash_report_sent = Some(r);
        lockstep::local_player_id(&st)
    };
    let pkt = wrap_envelope(my_id, 0, &protocol::encode_cash_report(&r));
    unsafe { transport::guest_send_raw_to_host(&pkt) };
    if crate::logger::verbose() {
        mod_log!(
            "CASH_REPORT -> host: stage {}, money {:.2} (battle_start {:.2}, carry {:.2}).",
            r.stage,
            r.money,
            r.battle_start,
            r.carry
        );
    }
}

/// Guest: the host moved this player's planning cash (its save slot changed hands).
pub unsafe fn on_cash_adjust(serial: u32, delta: f32) {
    let last = ADJUST_SERIAL.load(Ordering::SeqCst);
    if serial != 0 && serial == last {
        return;
    }
    ADJUST_SERIAL.store(serial, Ordering::SeqCst);
    if !in_stage() || unsafe { rd::<i64>(rva::BATTLE_PHASE) } != 0 {
        mod_log!("CASH_ADJUST #{serial} ({delta:+.2}) ignored: not planning.");
        return;
    }
    let m = unsafe { rd::<f32>(rva::LOCAL_MONEY) };
    unsafe { wr::<f32>(rva::LOCAL_MONEY, m + delta) };
    mod_log!("CASH_ADJUST #{serial}: my cash {m} -> {} (my save slot changed hands).", m + delta);
}

pub unsafe fn install() -> Result<usize, String> {
    let hooks: [super::HookDef<'_>; 5] = [
        (rva::FN_PROGRESS_SAVE, detour_progress_save as *mut c_void, &ORIG_PROGRESS_SAVE, "progress_save"),
        (rva::FN_COOP_SNAPSHOT, detour_coop_snapshot as *mut c_void, &ORIG_COOP_SNAPSHOT, "coop_snapshot"),
        (rva::FN_BOARD_RESUME, detour_board_resume as *mut c_void, &ORIG_BOARD_RESUME, "board_resume"),
        (rva::FN_PROGRESS_LOAD, detour_progress_load as *mut c_void, &ORIG_PROGRESS_LOAD, "progress_load"),
        (rva::FN_CAMPAIGN_START, detour_campaign_start as *mut c_void, &ORIG_CAMPAIGN_START, "campaign_start"),
    ];
    unsafe { super::create_group(&hooks) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_players_money_is_the_grant_without_the_hosts_carry() {
        // Measured at Miami stage 4, the host carrying 8183.40: calc(0, 1) = 0 there and
        // calc(0.625, 1) = 4097.5; a new player gets 4097.5 (calc(0.625, 0) was -4085.5).
        let mut t = Terms { with_carry: [0.0; 9] };
        t.with_carry[4] = 4097.5;
        t.with_carry[5] = 3933.6;
        assert!((t.fresh(4) - 4097.5).abs() < 1e-9);
        assert!((t.stage(5) - t.stage(4) + 163.9).abs() < 1e-6);
        // With a fixed part in calc(0, 1) the grant still comes out alone.
        t.with_carry = [8183.4, 0.0, 0.0, 0.0, 12280.9, 0.0, 0.0, 0.0, 0.0];
        assert!((t.fresh(4) - 4097.5).abs() < 1e-6);
    }

    #[test]
    fn where_carry_sits_after_the_key() {
        // [0] 0x10, u32, u32 L=3 + "abc", u32, u8, u32, f32 carry, more.
        let mut p = vec![0x10, 1, 0, 0, 0, 3, 0, 0, 0, b'a', b'b', b'c', 9, 9, 9, 9, 7, 5, 5, 5, 5];
        p.extend_from_slice(&1234.5f32.to_le_bytes());
        p.extend_from_slice(&[1, 2, 3]);
        assert_eq!(where_carry_offset(&p), Some(21));
        let q = where_with_carry(&p, 99.0).unwrap();
        assert_eq!(f32::from_le_bytes(q[21..25].try_into().unwrap()), 99.0);
        assert_eq!(q.len(), p.len());
        assert_eq!(&q[..21], &p[..21]);
        // Too short, or not a WHERE: left alone.
        assert_eq!(where_carry_offset(&p[..22]), None);
        let mut other = p.clone();
        other[0] = 0x0D;
        assert_eq!(where_carry_offset(&other), None);
    }

    #[test]
    fn f13_pick_newer_cash_prefers_newer_of_mirror_and_report() {
        // Newer CASH_REPORT (after a gift/reprice) beats older edit mirror.
        assert_eq!(pick_newer_cash(Some((4000.0, 1000)), Some((4200.0, 1500)), Some(3500.0)), Some(4200.0));
        // Newer edit mirror beats older CASH_REPORT.
        assert_eq!(pick_newer_cash(Some((3700.0, 2000)), Some((4200.0, 1500)), Some(3500.0)), Some(3700.0));
        // Equal timestamps prefer CASH_REPORT (guest's own live LOCAL_MONEY).
        assert_eq!(pick_newer_cash(Some((4000.0, 1500)), Some((4200.0, 1500)), None), Some(4200.0));
        // Fallbacks when one or both are absent.
        assert_eq!(pick_newer_cash(Some((4000.0, 1000)), None, Some(3500.0)), Some(4000.0));
        assert_eq!(pick_newer_cash(None, Some((4200.0, 1500)), Some(3500.0)), Some(4200.0));
        assert_eq!(pick_newer_cash(None, None, Some(3500.0)), Some(3500.0));
        assert_eq!(pick_newer_cash(None, None, None), None);
    }
}
