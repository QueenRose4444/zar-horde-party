//! Per-player co-op saves (v0.1.3): the pure half of `hooks::save_hooks`. It reads the game's
//! `.progress` text, decides who gets which save slot on a continue or a join (through
//! `coop_book`), checks the money and the builds at every step, and works out what goes into the
//! game's own two-sided save. No game memory is touched here, so everything is unit-tested.
//!
//! Money words, as in `coop_book`: `cash` is money in a stage that already granted it (a
//! mid-planning save), `carry` is leftover not yet in any stage's cash (a stage-start save, or a
//! player who was away when the stage began). Team money is `sum(cash + carry)`.

use std::collections::BTreeMap;

use crate::config::{AbsentBuildsMode, AbsentMoneyMode, MAX_SUPPORTED_PLAYERS};
use crate::coop_book::{
    self, AssignConfig, Assignment, CoopBook, Joiner, Outcome, PlayerId, ResumeKind, SlotRecord, HOST_SLOT,
    MAX_SLOT,
};
use crate::plan::GROUP;

// ---------------------------------------------------------------- the game's .progress text

/// The `coop_guest = played carry gmoney host_cash` line and the `coop_guest <kind> = ..` lines.
#[derive(Debug, Clone, PartialEq)]
pub struct CoopBlock {
    pub played: u8,
    pub carry: f64,
    pub gmoney: f64,
    pub host_cash: f64,
    /// The guest group's builds in the owned-list form vanilla rebuilds (`p <kind> = <value>`).
    pub lines: Vec<String>,
}

/// What a co-op continue needs from a `.progress` file.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProgressText {
    pub resume_stage: Option<u32>,
    pub resume_money: f64,
    pub board_money: f64,
    pub resume_board: bool,
    /// Every `carry ..` and `board ..` line, as written.
    pub board_and_carry: Vec<String>,
    pub coop: Option<CoopBlock>,
}

fn value_of<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    line.strip_prefix(key)?.strip_prefix(" = ")
}

/// Read the resume section of a `.progress` file (the format of `progress_save`, v0.45.1).
pub fn parse_progress(text: &str) -> ProgressText {
    let mut p = ProgressText::default();
    let mut coop_fields: Option<(u8, f64, f64, f64)> = None;
    let mut coop_lines = Vec::new();
    for raw in text.lines() {
        let line = raw.trim_end_matches('\r');
        if let Some(v) = value_of(line, "resume_stage") {
            p.resume_stage = v.trim().parse::<i64>().ok().and_then(|s| u32::try_from(s).ok());
        } else if let Some(v) = value_of(line, "resume_money") {
            p.resume_money = v.trim().parse().unwrap_or(0.0);
        } else if let Some(v) = value_of(line, "board_money") {
            p.board_money = v.trim().parse().unwrap_or(0.0);
        } else if let Some(v) = value_of(line, "resume_board") {
            p.resume_board = v.trim() != "0";
        } else if let Some(v) = value_of(line, "coop_guest") {
            let f: Vec<&str> = v.split_whitespace().collect();
            if f.len() >= 4 {
                coop_fields = Some((
                    f[0].parse().unwrap_or(0),
                    f[1].parse().unwrap_or(0.0),
                    f[2].parse().unwrap_or(0.0),
                    f[3].parse().unwrap_or(0.0),
                ));
            }
        } else if let Some(rest) = line.strip_prefix("coop_guest ") {
            if rest.contains(" = ") {
                coop_lines.push(format!("p {rest}"));
            }
        } else if (line.starts_with("carry ") || line.starts_with("board ")) && line.contains(" = ") {
            p.board_and_carry.push(line.to_string());
        }
    }
    p.coop = coop_fields.map(|(played, carry, gmoney, host_cash)| CoopBlock { played, carry, gmoney, host_cash, lines: coop_lines });
    p
}

/// The fingerprint of a resume point (`coop_book::fingerprint` of its vanilla part: the stage, the
/// board and carry lines, `board_money`, `resume_money`). The coop block is the mod's own, so it is
/// not part of it.
pub fn progress_fingerprint(p: &ProgressText) -> u64 {
    coop_book::fingerprint(p.resume_stage.unwrap_or(0), &p.board_and_carry, p.board_money, p.resume_money)
}

/// Whether a sidecar belongs to this `.progress` (F3: the `.progress` must have a co-op block,
/// its `resume_board` must match the book's `resume_kind`, and campaign/stage/fingerprint must
/// match).
pub fn sidecar_matches(book: &CoopBook, stem: &str, p: &ProgressText) -> bool {
    let kind = if p.resume_board { ResumeKind::Board } else { ResumeKind::Start };
    p.coop.is_some()
        && book.resume_kind == kind
        && book.campaign_key == stem
        && Some(book.stage) == p.resume_stage
        && book.fingerprint == progress_fingerprint(p)
}

// ---------------------------------------------------------------- matching builds

/// A build line with its numbers printed alike (`%.3f`), so a line whose floats went through
/// the game's typed board and back still matches its saved text.
pub fn normalize_line(line: &str) -> String {
    let Some((kind, value)) = line.split_once(" = ") else { return line.to_string() };
    let toks: Vec<String> = value
        .split_whitespace()
        .map(|t| if t.contains('.') { t.parse::<f64>().map_or_else(|_| t.to_string(), |v| format!("{v:.3}")) } else { t.to_string() })
        .collect();
    format!("{kind} = {}", toks.join(" "))
}

/// Who each line of the owned list (`owned`, as vanilla rebuilt it) belongs to: the saved lines
/// of each owner key (a save slot, or `plan::GROUP`) are matched exactly, then with their numbers
/// normalised, then to the most similar line of the same kind (a cut or moved build). Returns the
/// owner key per owned line (None = nobody's saved line) and the saved lines found nowhere.
pub fn match_lines(saved: &[(u8, Vec<String>)], owned: &[String]) -> (Vec<Option<u8>>, Vec<(u8, String)>) {
    let mut owner: Vec<Option<u8>> = vec![None; owned.len()];
    let mut todo: Vec<(u8, String)> = saved.iter().flat_map(|(k, ls)| ls.iter().map(move |l| (*k, l.clone()))).collect();
    for pass in 0..2 {
        let mut left = Vec::new();
        for (k, l) in todo {
            let key = if pass == 0 { l.clone() } else { normalize_line(&l) };
            let hit = (0..owned.len()).find(|&i| {
                owner[i].is_none() && (if pass == 0 { owned[i] == key } else { normalize_line(&owned[i]) == key })
            });
            match hit {
                Some(i) => owner[i] = Some(k),
                None => left.push((k, l)),
            }
        }
        todo = left;
    }
    let free: Vec<usize> = (0..owned.len()).filter(|&i| owner[i].is_none()).collect();
    let free_lines: Vec<String> = free.iter().map(|&i| owned[i].clone()).collect();
    let rem: Vec<String> = todo.iter().map(|(_, l)| l.clone()).collect();
    let pairs = crate::plan::pair_similar(&rem, &free_lines);
    let mut missing = Vec::new();
    for ((k, l), p) in todo.into_iter().zip(pairs) {
        match p {
            Some(j) => owner[free[j]] = Some(k),
            None => missing.push((k, l)),
        }
    }
    (owner, missing)
}

// ---------------------------------------------------------------- the session

/// Where the session's save slots came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// The per-player record matched the save.
    Sidecar,
    /// The save has a guest block but no matching record (option B): the guests' builds are
    /// shared among the guests and their money is split evenly.
    Group,
    /// A new campaign or a save without guests: slots are made as players come.
    New,
}

/// A save slot nobody holds now: its money waits for its player.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Parked {
    pub cash: f64,
    pub carry: f64,
    /// The player count `cash` is for (0 = the book's `money_players`).
    pub money_n: u32,
    /// F5: explicit "granted this stage" flag (true when `cash` already includes this stage's
    /// grant; false when the player still needs this stage's grant on return).
    pub granted: bool,
}

/// What one guest gets back on a continue or a join.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct GuestRestore {
    /// Its planning cash, sent as `gmoney` (None: it keeps the stage cash its game works out).
    pub gmoney: Option<f64>,
    /// The carried savings its WHERE says (its own leftover).
    pub where_carry: f64,
}

/// How a restored slot's money is delivered to a joining guest (`on_guest_joined_inner`).
///
/// - Normal planning join (`deferred == false`): the guest has not received its stage WHERE yet,
///   so `where_carry` carries the slot's leftover (`Some(r.where_carry)`) and `cash_adjust` is
///   `None`.
/// - Held-over join from a battle or results screen (`deferred == true`): the guest already
///   received a WHERE carrying `held_where_carry` (vanilla's battle-join / stage-load value) and
///   already got its stage cash. Paying ungranted carry through BOTH `CASH_ADJUST` and a new
///   `where_carry` would pay it twice on the next WHERE re-send. Keep `where_carry` equal to
///   `Some(held_where_carry)` so later WHERE re-sends move nothing, and deliver any ungranted
///   carry through `CASH_ADJUST` alone (or resend Plan for `gmoney`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct JoinDelivery {
    pub gmoney: Option<f32>,
    pub where_carry: Option<f32>,
    pub cash_adjust: Option<f32>,
    pub resend_plan: bool,
}

/// Settle window (ms) after a guest's last `detour_stage_cash` call on a new stage before sending
/// its initial `CASH_REPORT` for that stage (B1: vanilla calls `stage_cash` twice during stage
/// load, ~20-100 ms apart; waiting avoids a deferred host `CASH_ADJUST` landing between the two).
pub const GUEST_STAGE_SETTLE_MS: u64 = 250;

/// Maximum wait (ms) for `PLAN_KEY_MISMATCH` to clear on a guest's new stage before reporting cash
/// anyway (fallback so a new stage's `CASH_REPORT` can never stall indefinitely).
pub const GUEST_PLAN_MATCH_FALLBACK_MS: u64 = 1_500;

/// Guest: when no `stage_cash` call was seen for the current stage (for example the mod session
/// started after the guest's game had already worked out its stage money), report anyway once
/// planning has run this long on that stage, so the host never waits on this guest for ever.
pub const GUEST_STAGE_CASH_MISSING_MS: u64 = 10_000;

/// Host (B1 / F4): whether a deferred save-slot join is ready to flush in `flush_pending_joins`.
///
/// - If `CAMPAIGN_STAGE` advanced while the join was held (`cur_stage != joined_stage`, e.g.
///   results screen -> CONTINUE), wait until the host has this stage's money terms (`have_terms`)
///   AND the guest has reported live cash for `cur_stage` (`guest_report_stage == Some(cur_stage)`),
///   so `CASH_ADJUST` lands in the new stage's cash and is never overwritten by the guest's load.
/// - If still on the same stage (e.g. battle/results -> RETRY, or waiting for stage terms on the
///   same stage), flush as soon as `!wait_for_terms || have_terms`.
pub fn deferred_join_ready(
    wait_for_terms: bool,
    joined_stage: i64,
    cur_stage: i64,
    have_terms: bool,
    guest_report_stage: Option<u32>,
) -> bool {
    if cur_stage != joined_stage {
        cur_stage >= 0 && have_terms && guest_report_stage == Some(cur_stage as u32)
    } else {
        !wait_for_terms || have_terms
    }
}

/// Guest (B1): whether it is safe to send a `CASH_REPORT` for `cur_stage` right now.
///
/// While staying on the same stage already reported (`last_reported_stage == Some(cur_stage)`),
/// reports go out immediately on any money change. When entering a new stage (e.g. after CONTINUE),
/// wait until `detour_stage_cash` has run for `cur_stage`, planning is active (`battle_phase == 0`),
/// at least `GUEST_STAGE_SETTLE_MS` has elapsed since the last `stage_cash` call for this stage,
/// and either `plan_key_mismatch` is clear or `GUEST_PLAN_MATCH_FALLBACK_MS` has elapsed.
/// With no `stage_cash` call seen for `cur_stage`, it reports after `GUEST_STAGE_CASH_MISSING_MS`
/// of planning on that stage (`planning_since_ms`).
pub fn guest_cash_report_ready(
    last_reported_stage: Option<u32>,
    cur_stage: i64,
    stage_cash_stage: Option<i64>,
    stage_cash_at_ms: u64,
    now_ms: u64,
    battle_phase: i64,
    plan_key_mismatch: bool,
    planning_since_ms: Option<u64>,
) -> bool {
    if cur_stage < 0 {
        return false;
    }
    if last_reported_stage == Some(cur_stage as u32) {
        return true;
    }
    if battle_phase != 0 {
        return false;
    }
    if stage_cash_stage != Some(cur_stage) {
        // Only for the session's first report (the stage money existed before the session began);
        // after an in-session stage advance (B1) the guest always waits for its own stage_cash.
        return last_reported_stage.is_none()
            && !plan_key_mismatch
            && planning_since_ms
                .is_some_and(|t| now_ms.saturating_sub(t) >= GUEST_STAGE_CASH_MISSING_MS);
    }
    let elapsed = now_ms.saturating_sub(stage_cash_at_ms);
    if elapsed < GUEST_STAGE_SETTLE_MS {
        return false;
    }
    !plan_key_mismatch || elapsed >= GUEST_PLAN_MATCH_FALLBACK_MS
}

/// Plan the single-channel money delivery for a guest unparking or taking over a parked slot.
pub fn plan_join_delivery(r: GuestRestore, deferred: bool, held_where_carry: f32) -> JoinDelivery {
    if !deferred {
        return JoinDelivery {
            gmoney: r.gmoney.map(|g| g as f32),
            where_carry: Some(r.where_carry as f32),
            cash_adjust: None,
            resend_plan: false,
        };
    }
    if let Some(g) = r.gmoney {
        JoinDelivery {
            gmoney: Some(g as f32),
            where_carry: Some(held_where_carry),
            cash_adjust: None,
            resend_plan: true,
        }
    } else {
        JoinDelivery {
            gmoney: None,
            where_carry: Some(held_where_carry),
            cash_adjust: (r.where_carry.abs() > 0.005).then_some(r.where_carry as f32),
            resend_plan: false,
        }
    }
}

/// Compute `(new_cash, where_carry)` for a provisional holder displaced by a reclaiming owner.
///
/// Returns `None` when this stage's money terms are required (e.g. displaced to `Outcome::Fresh`,
/// or to an ungranted or rescaled parked slot) and are not ready yet: the caller must hold the
/// reassignment until `terms()` exists rather than paying `$0`.
pub fn displaced_new_cash(
    dnew: Outcome,
    parked: Option<&Parked>,
    book_n: u32,
    target_n: u32,
    rescale_ok: bool,
    loaded: bool,
    terms_fresh: Option<f64>,
    terms_stage: Option<&dyn Fn(u32) -> f64>,
) -> Option<(f64, Option<f32>)> {
    match dnew {
        Outcome::Fresh { .. } => {
            let fresh = terms_fresh?;
            Some((fresh, loaded.then_some(0.0)))
        }
        Outcome::TakeOver { .. } | Outcome::Known { .. } => {
            let p = parked.copied().unwrap_or(Parked {
                cash: 0.0,
                carry: 0.0,
                money_n: 0,
                granted: false,
            });
            if !p.granted {
                let fresh = terms_fresh?;
                Some((fresh + p.cash + p.carry, Some((p.cash + p.carry) as f32)))
            } else {
                let from = if p.money_n == 0 { book_n } else { p.money_n };
                let needs_rescale = rescale_ok && from != 0 && from != target_n;
                let cash = if needs_rescale {
                    let stage_fn = terms_stage?;
                    parked_restore(&p, book_n, target_n, true, stage_fn)
                        .gmoney
                        .unwrap_or(p.cash + p.carry)
                } else {
                    p.cash + p.carry
                };
                Some((cash, Some(0.0)))
            }
        }
    }
}

/// Host: the co-op save slots of this session.
#[derive(Debug, Clone)]
pub struct SaveSession {
    pub source: Source,
    /// Every save slot: ids, name and colour, and (for a slot nobody holds) its saved lines. The
    /// money of a slot nobody holds is in `parked`; a held slot's money and builds are live.
    pub book: CoopBook,
    pub assignment: Assignment,
    pub cfg: AssignConfig,
    /// Save slot -> session player holding it.
    pub holder: BTreeMap<u8, u8>,
    pub parked: BTreeMap<u8, Parked>,
    /// Per session player: the carried savings its WHERE must say (None = vanilla's value).
    /// Never negative: see [`SaveSession::settle_negative_where_carry`].
    pub where_carry: [Option<f32>; MAX_SUPPORTED_PLAYERS],
    /// Per session player: the negative part of its restored money that WHERE cannot carry, still
    /// owed (<= 0). Charged once through `CASH_ADJUST` when the guest has reported this stage's
    /// cash ([`carry_debt_due`]); folded back into the slot's carry if the guest leaves first.
    pub carry_debt: [f64; MAX_SUPPORTED_PLAYERS],
    /// The resume kind of the save this session was loaded from (None = not loaded from one).
    pub loaded_kind: Option<ResumeKind>,
    /// The host was told about a failed money check already.
    pub fail_told: bool,
}

/// The carried savings a guest's game keeps from a WHERE: vanilla's guest WHERE handler stores
/// `c` only when `0 < c < limit` and stores 0 otherwise (`v122 = -(v121 < dat_14066ff94) & v121 &
/// -(0.0 < v121)`, kuna C line 559375, then `0x734690 -> CARRY_SAVINGS`). So a negative carry sent
/// through WHERE is silently dropped: this is how the live test's `carry = -250` gave P3 the grant
/// alone (4549.50) and created 250. Returns `(what WHERE may say, what it cannot carry)`.
pub fn split_where_carry(c: f64) -> (f64, f64) {
    if c < 0.0 { (0.0, c) } else { (c, 0.0) }
}

/// Host: the `CASH_ADJUST` that pays a guest's pending carry debt now, if it is due: the guest
/// has reported its cash for the current stage (so its own stage cash, with the WHERE carry, is
/// set up and a delta lands on top of it) and is not waiting on a held save-slot join.
pub fn carry_debt_due(debt: f64, report_stage: Option<u32>, cur_stage: i64, pending_join: bool) -> Option<f32> {
    if debt.abs() <= 0.005 || pending_join || cur_stage < 0 {
        return None;
    }
    (report_stage == Some(cur_stage as u32)).then_some(debt as f32)
}

impl SaveSession {
    /// A session with no save behind it: the host holds slot 0.
    pub fn new(stem: &str, host: &Joiner, cfg: AssignConfig) -> Self {
        let mut book = empty_book(stem);
        book.slots.push(slot_record(HOST_SLOT, host, true));
        let assignment = Assignment {
            per_joiner: vec![(host.session_slot, Outcome::Known { original: HOST_SLOT })],
            absent: Vec::new(),
            log: Vec::new(),
            joiners: vec![host.clone()],
        };
        let mut holder = BTreeMap::new();
        holder.insert(HOST_SLOT, host.session_slot);
        Self {
            source: Source::New,
            book,
            assignment,
            cfg,
            holder,
            parked: BTreeMap::new(),
            where_carry: [None; MAX_SUPPORTED_PLAYERS],
            carry_debt: [0.0; MAX_SUPPORTED_PLAYERS],
            loaded_kind: None,
            fail_told: false,
        }
    }

    /// Move every negative `where_carry` into `carry_debt` and make WHERE say 0 instead, since a
    /// guest's game drops a negative WHERE carry ([`split_where_carry`]). Returns the
    /// `(session player, amount)` moved, for the log. Call after any change to `where_carry`.
    pub fn settle_negative_where_carry(&mut self) -> Vec<(u8, f64)> {
        let mut moved = Vec::new();
        for i in 0..MAX_SUPPORTED_PLAYERS {
            let Some(c) = self.where_carry[i] else { continue };
            let (keep, owed) = split_where_carry(f64::from(c));
            if owed != 0.0 {
                self.where_carry[i] = Some(keep as f32);
                self.carry_debt[i] += owed;
                moved.push((i as u8, owed));
            }
        }
        moved
    }

    /// Take (and clear) the carry debt still owed by session player `pid`.
    pub fn take_carry_debt(&mut self, pid: u8) -> f64 {
        std::mem::take(&mut self.carry_debt[pid as usize % MAX_SUPPORTED_PLAYERS])
    }

    /// The save slot session player `pid` holds.
    pub fn slot_of(&self, pid: u8) -> Option<u8> {
        self.holder.iter().find(|(_, p)| **p == pid).map(|(s, _)| *s)
    }

    /// The saved name of a slot (for "Owned by Sam (away)").
    pub fn slot_name(&self, slot: u8) -> Option<String> {
        self.book.slot(slot).map(|s| s.name.clone()).filter(|n| !n.trim().is_empty())
    }

    /// The name a slot is called by in notices: its saved name, else "Player N".
    pub fn slot_label(&self, slot: u8) -> String {
        self.slot_name(slot).unwrap_or_else(|| format!("Player {}", u32::from(slot) + 1))
    }

    /// Give a player who has no slot yet (a fresh player with no ID, a player of a session with no
    /// save) the lowest free slot, `prefer` first. None when all 8 are taken.
    pub fn add_slot(&mut self, pid: u8, joiner: &Joiner, prefer: u8) -> Option<u8> {
        if let Some(s) = self.slot_of(pid) {
            return Some(s);
        }
        let used = |s: u8| self.book.slot(s).is_some() || self.holder.contains_key(&s) || self.parked.contains_key(&s);
        let slot = if prefer != HOST_SLOT && prefer <= MAX_SLOT && !used(prefer) {
            prefer
        } else {
            (1..=MAX_SLOT).find(|s| !used(*s))?
        };
        let mut rec = slot_record(slot, joiner, true);
        // F23: never duplicate an ID that is already bound to another slot in the book.
        rec.ids.retain(|id| !self.book.slots.iter().any(|s| s.ids.contains(id)));
        self.book.slots.push(rec);
        self.book.slots.sort_by_key(|s| s.slot);
        self.holder.insert(slot, pid);
        Some(slot)
    }

    /// A player left: their slot is parked with this money; returns the slot. A carry debt the
    /// player still owed (never charged through `CASH_ADJUST`) is added to the parked carry, so
    /// the team total is kept.
    pub fn park(&mut self, pid: u8, cash: f64, carry: f64, money_n: u32, granted: bool) -> Option<u8> {
        if pid == HOST_SLOT {
            return None;
        }
        let carry = carry + self.take_carry_debt(pid);
        // F18: drop every assignment entry (and WHERE override) for this leaving pid first, even
        // if they had no book slot (no ID or full book) or appeared more than once.
        self.where_carry[pid as usize % MAX_SUPPORTED_PLAYERS] = None;
        for i in (0..self.assignment.per_joiner.len()).rev() {
            if self.assignment.per_joiner[i].0 == pid {
                self.assignment.per_joiner.remove(i);
                if i < self.assignment.joiners.len() {
                    self.assignment.joiners.remove(i);
                }
            }
        }
        let slot = self.slot_of(pid)?;
        if slot == HOST_SLOT {
            return None;
        }
        self.holder.remove(&slot);
        self.parked.insert(slot, Parked { cash, carry, money_n, granted });
        if !self.assignment.absent.contains(&slot) {
            self.assignment.absent.push(slot);
            self.assignment.absent.sort_unstable();
        }
        Some(slot)
    }

    /// Adjust a parked (away) slot's waiting money by `delta` (positive = credit, negative =
    /// charge), host-side only (T-76 / D-24). Updates `cash` when `granted` is true (this stage's
    /// grant is already in `cash`), else `carry` (ungranted leftover waiting for the next grant).
    pub fn adjust_parked_money(&mut self, slot: u8, delta: f64) -> Option<(f64, f64, bool)> {
        let p = self.parked.get_mut(&slot)?;
        if p.granted {
            p.cash += delta;
        } else {
            p.carry += delta;
        }
        Some((p.cash, p.carry, p.granted))
    }

    /// A stage-start save: the money of every parked slot is leftover now (they did not play the
    /// stage), carried into the next stage's cash when they come back.
    pub fn parked_to_carry(&mut self) {
        for p in self.parked.values_mut() {
            p.carry += p.cash;
            p.cash = 0.0;
            p.money_n = 0;
            p.granted = false;
        }
    }

    /// Stage advance (F1: results-screen CONTINUE or stage number change): clear previous-stage
    /// `where_carry` overrides and `loaded_kind`, and roll parked slots' cash into ungranted carry.
    pub fn on_stage_advance(&mut self) {
        self.where_carry = [None; MAX_SUPPORTED_PLAYERS];
        self.loaded_kind = None;
        self.parked_to_carry();
    }

    /// Battle start: provisional takeovers by battle members become final, and their IDs are
    /// added to their slots (written at the next save). Returns the log lines.
    pub fn confirm(&mut self, members: &[u8]) -> Vec<String> {
        let before = self.assignment.log.len();
        self.assignment = coop_book::confirm_members(&self.assignment, members);
        let mut log: Vec<String> = self.assignment.log[before..].to_vec();
        for (i, (pid, o)) in self.assignment.per_joiner.iter().enumerate() {
            let Outcome::TakeOver { original, provisional: false } = *o else { continue };
            let Some(id) = self.assignment.joiners.get(i).filter(|j| j.session_slot == *pid).and_then(|j| j.id) else {
                continue;
            };
            if let Some(rec) = self.book.slots.iter_mut().find(|s| s.slot == original)
                && !rec.ids.contains(&id)
            {
                rec.ids.push(id);
                log.push(format!("RECORD alias slot={original} id={}", id.to_text()));
            }
        }
        log
    }
}

fn empty_book(stem: &str) -> CoopBook {
    CoopBook {
        campaign_key: stem.to_string(),
        stage: 0,
        resume_kind: ResumeKind::Board,
        fingerprint: 0,
        money_players: 0,
        slots: Vec::new(),
        group_lines: Vec::new(),
        invalid_slots: Vec::new(),
    }
}

fn slot_record(slot: u8, j: &Joiner, granted: bool) -> SlotRecord {
    SlotRecord {
        slot,
        ids: j.id.into_iter().collect(),
        name: j.name.clone(),
        color: [0, 0, 0],
        last_seen: 0,
        cash: 0.0,
        carry: 0.0,
        granted,
        loadout: Vec::new(),
        lines: Vec::new(),
    }
}

/// What a guest in slot `rec` gets back (F5): a mid-planning save whose slot was already granted
/// this stage gives its cash (moved to the player count now by `rescale`); an ungranted slot or a
/// stage-start save gives its money as carried savings for the guest's own stage grant.
pub fn guest_restore(rec: &SlotRecord, kind: ResumeKind, rescale: f64) -> GuestRestore {
    match kind {
        ResumeKind::Board if rec.granted => {
            GuestRestore { gmoney: Some(rec.cash + rec.carry + rescale), where_carry: 0.0 }
        }
        _ => GuestRestore { gmoney: None, where_carry: rec.cash + rec.carry },
    }
}

/// The same for a parked slot coming back (F5, F10, D-23): `rescale_enabled` must be true only
/// when `ModConfig::should_rescale()` holds (`money_rescale = recompute` and not `per_player`).
pub fn parked_restore(
    p: &Parked,
    book_n: u32,
    n_now: u32,
    rescale_enabled: bool,
    terms: &dyn Fn(u32) -> f64,
) -> GuestRestore {
    if !p.granted {
        return GuestRestore { gmoney: None, where_carry: p.cash + p.carry };
    }
    let from = if p.money_n == 0 { book_n } else { p.money_n };
    let d = if !rescale_enabled || from == 0 || from == n_now {
        0.0
    } else {
        terms(n_now) - terms(from)
    };
    GuestRestore { gmoney: Some(p.cash + p.carry + d), where_carry: 0.0 }
}

// ---------------------------------------------------------------- continue

/// What `plan_load` needs.
pub struct LoadInput<'a> {
    pub stem: &'a str,
    pub progress: &'a ProgressText,
    pub sidecar: Option<CoopBook>,
    /// The host first, then the guests here, in join order.
    pub joiners: Vec<Joiner>,
    pub cfg: AssignConfig,
    pub absent_builds: AbsentBuildsMode,
    pub absent_money: AbsentMoneyMode,
    /// The player count now.
    pub n_now: u32,
    /// What one player's planning cash moves by from the book's player count to `n_now`
    /// (`0.0` whenever rescaling is off or `money_mode = per_player`).
    pub rescale: f64,
}

/// The outcome of a continue.
#[derive(Debug, Clone)]
pub struct LoadPlan {
    pub session: SaveSession,
    /// Per session player (guests): what they get back.
    pub restore: Vec<(u8, GuestRestore)>,
    /// Money every present player (the host too) gets from `refund_to_team`.
    pub refund_share: f64,
    pub log: Vec<String>,
    /// Session players made fresh because a money or build check failed.
    pub failed: Vec<u8>,
    /// Display labels of invalid save slots whose players are not present in this session (T-88),
    /// for notices to the host (their builds were moved to the shared group).
    pub invalid_absent: Vec<String>,
    /// (session player, slot) of every takeover, for the notice.
    pub takeovers: Vec<(u8, u8)>,
    /// Saved lines per owner key (slot, or `plan::GROUP`), to match against the owned list.
    pub saved_lines: Vec<(u8, Vec<String>)>,
}

/// One joiner's outcome applied to the book on its own, checked against the money and builds
/// invariant (`coop_book::check_invariant`). On a failure the joiner is made fresh instead; the
/// host slot (`HOST_SLOT`) is never moved to `absent` or parked.
fn checked_steps(before: &CoopBook, a: &Assignment, fresh_cash: f64, log: &mut Vec<String>, failed: &mut Vec<u8>) -> (CoopBook, Assignment) {
    let mut working = before.clone();
    let mut out = a.clone();
    for i in 0..a.per_joiner.len() {
        let pid = a.per_joiner[i].0;
        let j = a.joiners.get(i).cloned();
        let one = |outcome: Outcome| Assignment {
            per_joiner: vec![(pid, outcome)],
            absent: Vec::new(),
            log: Vec::new(),
            joiners: j.clone().into_iter().collect(),
        };
        let (next, _, fresh) = coop_book::record_aliases(&working, &one(a.per_joiner[i].1));
        match coop_book::check_invariant(&working, &next, fresh) {
            Ok(()) => working = next,
            Err(e) => {
                log.push(format!("{e} (session {pid}: made fresh)"));
                if !failed.contains(&pid) {
                    failed.push(pid);
                }
                if pid == HOST_SLOT {
                    // The host's slot must never be parked or unassigned.
                    continue;
                }
                if let Outcome::Known { original } | Outcome::TakeOver { original, .. } = a.per_joiner[i].1
                    && original != HOST_SLOT
                    && !out.absent.contains(&original)
                {
                    out.absent.push(original);
                    out.absent.sort_unstable();
                }
                let fresh_o = Outcome::Fresh { cash: fresh_cash };
                out.per_joiner[i].1 = fresh_o;
                let (next2, _, fresh2) = coop_book::record_aliases(&working, &one(fresh_o));
                if coop_book::check_invariant(&working, &next2, fresh2).is_ok() {
                    working = next2;
                }
            }
        }
    }
    (working, out)
}

/// `share_with_team` (D-24, formerly `refund_to_team`) for money: every absent slot's cash and
/// carry is split evenly among the present slots (as cash in a mid-planning save, as carry in a
/// stage-start one). Absent slots are marked `granted = false` (F5) so if they return later they
/// receive a fresh stage grant rather than `$0`. Returns the share per present slot.
pub fn refund_money_to_team(book: &mut CoopBook, absent: &[u8], present: &[u8], log: &mut Vec<String>) -> f64 {
    let n = book.slots.iter().filter(|s| present.contains(&s.slot) && !absent.contains(&s.slot)).count();
    if n == 0 {
        log.push("ABSENT money=share_with_team -> nobody here to share with; kept".to_string());
        return 0.0;
    }
    let mut pool = 0.0;
    for s in book.slots.iter_mut().filter(|s| absent.contains(&s.slot)) {
        pool += s.cash + s.carry;
        log.push(format!("ABSENT slot={} money=share_with_team -> cash {:.2} + carry {:.2} shared", s.slot, s.cash, s.carry));
        s.cash = 0.0;
        s.carry = 0.0;
        s.granted = false;
    }
    let share = pool / n as f64;
    let kind = book.resume_kind;
    for s in book.slots.iter_mut().filter(|s| present.contains(&s.slot) && !absent.contains(&s.slot)) {
        match kind {
            ResumeKind::Board => s.cash += share,
            ResumeKind::Start => s.carry += share,
        }
    }
    if pool != 0.0 {
        log.push(format!("ABSENT money=share_with_team -> {pool:.2} split over {n} players ({share:.2} each)"));
    }
    share
}

/// Decide a continue: who holds which save slot, what each guest gets back, and what is parked.
/// Every step is logged (`ASSIGN`, `ABSENT`, `INVARIANT FAIL`).
pub fn plan_load(input: LoadInput<'_>) -> LoadPlan {
    let mut log = Vec::new();
    let mut failed = Vec::new();
    let mut invalid_absent = Vec::new();
    let host = input.joiners.first().cloned().unwrap_or(Joiner { session_slot: 0, id: None, name: String::new(), provisional: false });
    let p = input.progress;
    let kind_now = if p.resume_board { ResumeKind::Board } else { ResumeKind::Start };
    let (source, mut book) = match input.sidecar {
        Some(b) if sidecar_matches(&b, input.stem, p) => (Source::Sidecar, b),
        other => {
            if let Some(b) = other {
                log.push(format!(
                    "Co-op save record {} does not match this save (coop={}, kind {} vs {}, stage {} vs {:?}, fingerprint {:016x} vs {:016x}): stale.",
                    b.campaign_key,
                    p.coop.is_some(),
                    b.resume_kind.as_str(),
                    kind_now.as_str(),
                    b.stage,
                    p.resume_stage,
                    b.fingerprint,
                    progress_fingerprint(p)
                ));
            }
            let mut b = empty_book(input.stem);
            b.resume_kind = kind_now;
            b.stage = p.resume_stage.unwrap_or(0);
            match &p.coop {
                Some(c) => {
                    b.group_lines = c.lines.clone();
                    (Source::Group, b)
                }
                None => (Source::New, b),
            }
        }
    };
    // T-88: validate every slot individually (covers books built in memory as well as from_ini).
    // Invalid slots have their builds moved to `group_lines` and are isolated from valid slots.
    if source == Source::Sidecar {
        book.sanitize_slots();
        for inv in &book.invalid_slots {
            let label = if inv.name.trim().is_empty() {
                format!("Player {}", u32::from(inv.slot) + 1)
            } else {
                inv.name.clone()
            };
            log.push(format!(
                "INVARIANT FAIL: slot {} ({label}) has invalid money ({}); builds moved to shared group and player starts fresh.",
                inv.slot, inv.reason
            ));
        }
    }
    if book.slot(HOST_SLOT).is_none() {
        let host_granted = book.resume_kind == ResumeKind::Board;
        book.slots.insert(0, slot_record(HOST_SLOT, &host, host_granted));
    }
    // T-88: record which present joiners belong to an invalid slot (so they get a host notice)
    // and which invalid slots have no present player here.
    let mut matched_invalid_slots: Vec<u8> = Vec::new();
    if source == Source::Sidecar && !book.invalid_slots.is_empty() {
        for j in &input.joiners {
            let hit = if j.session_slot == HOST_SLOT {
                book.invalid_slots.iter().find(|inv| inv.slot == HOST_SLOT).map(|inv| inv.slot)
            } else if input.cfg.player_ids {
                let valid_known = j.id.is_some_and(|id| book.slots.iter().any(|s| s.ids.contains(&id)));
                if valid_known {
                    None
                } else {
                    j.id.and_then(|id| {
                        book.invalid_slots
                            .iter()
                            .find(|inv| inv.slot != HOST_SLOT && inv.ids.contains(&id))
                            .map(|inv| inv.slot)
                    })
                }
            } else {
                book.invalid_slots
                    .iter()
                    .find(|inv| inv.slot != HOST_SLOT && inv.slot == j.session_slot)
                    .map(|inv| inv.slot)
            };
            if let Some(inv_slot) = hit {
                if !failed.contains(&j.session_slot) {
                    failed.push(j.session_slot);
                }
                if !matched_invalid_slots.contains(&inv_slot) {
                    matched_invalid_slots.push(inv_slot);
                }
            }
        }
        for inv in &book.invalid_slots {
            if !matched_invalid_slots.contains(&inv.slot) {
                let label = if inv.name.trim().is_empty() {
                    format!("Player {}", u32::from(inv.slot) + 1)
                } else {
                    inv.name.clone()
                };
                invalid_absent.push(label);
            }
        }
    }
    let guests_here: Vec<&Joiner> = input.joiners.iter().filter(|j| j.session_slot != 0).collect();
    // Option B: the guests' money is shared out evenly; each guest is a fresh slot holding its share.
    let mut cfg = input.cfg;
    if source == Source::Group {
        let c = p.coop.as_ref().map_or((0.0, 0.0), |c| (c.gmoney, c.carry));
        let total = if kind_now == ResumeKind::Board { c.0 + c.1 } else { c.1 };
        cfg.fresh_cash = if guests_here.is_empty() { 0.0 } else { total / guests_here.len() as f64 };
        cfg.unknown = coop_book::UnknownPlayers::Fresh;
        log.push(format!(
            "Co-op save without a per-player record: {} guest builds shared by the guests, guest money {total:.2} split over {} guests.",
            book.group_lines.len(),
            guests_here.len()
        ));
    } else if book.resume_kind == ResumeKind::Start {
        // A fresh player in a stage-start save gets the stage's money from the game itself.
        cfg.fresh_cash = 0.0;
    }
    let before = book.clone();
    let assignment = coop_book::assign(&before, &input.joiners, &cfg);
    log.extend(assignment.log.iter().cloned());
    let (mut after, assignment) = checked_steps(&before, &assignment, cfg.fresh_cash, &mut log, &mut failed);
    if source == Source::Group && kind_now == ResumeKind::Start {
        // The share is leftover, not cash.
        for s in after.slots.iter_mut().filter(|s| s.slot != HOST_SLOT && before.slot(s.slot).is_none()) {
            s.carry += s.cash;
            s.cash = 0.0;
            s.granted = false;
        }
    }
    let mut holder = BTreeMap::new();
    let mut takeovers = Vec::new();
    for (i, (pid, o)) in assignment.per_joiner.iter().enumerate() {
        let slot = match *o {
            Outcome::Known { original } => Some(original),
            Outcome::TakeOver { original, .. } => {
                takeovers.push((*pid, original));
                Some(original)
            }
            Outcome::Fresh { .. } => {
                // F14: only look at slots newly created during this load (`before.slot(s).is_none()`),
                // so a joiner downgraded by `checked_steps` never re-acquires its corrupt prior slot.
                let id = assignment.joiners.get(i).and_then(|j| j.id);
                id.and_then(|id| {
                    after
                        .slots
                        .iter()
                        .find(|s| before.slot(s.slot).is_none() && s.ids.contains(&id))
                        .map(|s| s.slot)
                })
                .filter(|s| !holder.contains_key(s))
            }
        };
        if let Some(s) = slot {
            holder.insert(s, *pid);
        }
    }
    // Resolved invalid slots whose player is present now hold a fresh slot: drop them from
    // `invalid_slots` so only still-away invalid slots remain remembered for late joins.
    if !matched_invalid_slots.is_empty() {
        after.invalid_slots.retain(|inv| !matched_invalid_slots.contains(&inv.slot));
    }
    // The host slot is always held by session 0 and must never be parked (T-88).
    holder.entry(HOST_SLOT).or_insert(host.session_slot);
    // Absent slots: their builds stay (host_controls or locked); their money waits or is shared.
    let absent: Vec<u8> = after
        .slots
        .iter()
        .map(|s| s.slot)
        .filter(|s| *s != HOST_SLOT && !holder.contains_key(s))
        .collect();
    // F6: fresh Board slots keep their own stage cash rather than `gmoney`, so leave them out of
    // `present` when sharing absent money to avoid dropping their share.
    let present: Vec<u8> = holder
        .keys()
        .copied()
        .filter(|s| !(before.slot(*s).is_none() && source == Source::Sidecar && after.resume_kind == ResumeKind::Board))
        .collect();
    let mut refund_share = 0.0;
    if !absent.is_empty() {
        match input.absent_money {
            AbsentMoneyMode::ShareWithTeam => {
                let mut refunded = after.clone();
                refund_share = refund_money_to_team(&mut refunded, &absent, &present, &mut log);
                match coop_book::check_invariant(&after, &refunded, 0.0) {
                    Ok(()) => after = refunded,
                    Err(e) => {
                        log.push(format!("{e} (share_with_team refused: kept)"));
                        refund_share = 0.0;
                    }
                }
            }
            AbsentMoneyMode::Wait => {
                let builds_label = match input.absent_builds {
                    AbsentBuildsMode::HostControls => "host_controls",
                    AbsentBuildsMode::Locked => "locked",
                };
                for s in &absent {
                    if let Some(r) = after.slot(*s) {
                        log.push(format!(
                            "ABSENT slot={s} builds={builds_label} money=wait -> parked (lines={}, cash={:.2}, carry={:.2}, granted={})",
                            r.lines.len(),
                            r.cash,
                            r.carry,
                            r.granted
                        ));
                    }
                }
            }
        }
    }
    let parked: BTreeMap<u8, Parked> = absent
        .iter()
        .filter_map(|s| {
            after.slot(*s).map(|r| {
                (*s, Parked { cash: r.cash, carry: r.carry, money_n: 0, granted: r.granted })
            })
        })
        .collect();
    let mut restore = Vec::new();
    let mut where_carry = [None; MAX_SUPPORTED_PLAYERS];
    for (slot, pid) in &holder {
        if *pid == 0 {
            continue;
        }
        let r = match after.slot(*slot) {
            Some(rec) if source != Source::New => {
                let fresh_board_slot = before.slot(*slot).is_none() && source == Source::Sidecar && after.resume_kind == ResumeKind::Board;
                if fresh_board_slot {
                    // A fresh player keeps the stage cash its own game works out.
                    GuestRestore::default()
                } else {
                    guest_restore(rec, after.resume_kind, if source == Source::Sidecar { input.rescale } else { 0.0 })
                }
            }
            _ => GuestRestore::default(),
        };
        // F2: for Source::New leave where_carry as None so vanilla's solo-to-co-op carry split runs.
        if source != Source::New {
            where_carry[*pid as usize % MAX_SUPPORTED_PLAYERS] = Some(r.where_carry as f32);
        }
        restore.push((*pid, r));
    }
    for j in &guests_here {
        if !holder.values().any(|p| *p == j.session_slot) {
            // F7: in Source::Group every guest here gets its equal share even without a slot (no
            // ID or duplicate ID); otherwise a fresh player keeps its own stage cash.
            let r = if source == Source::Group {
                match kind_now {
                    ResumeKind::Board => GuestRestore { gmoney: Some(cfg.fresh_cash), where_carry: 0.0 },
                    ResumeKind::Start => GuestRestore { gmoney: None, where_carry: cfg.fresh_cash },
                }
            } else {
                GuestRestore::default()
            };
            // F2: leave where_carry None for Source::New.
            if source != Source::New {
                where_carry[j.session_slot as usize % MAX_SUPPORTED_PLAYERS] = Some(r.where_carry as f32);
            }
            restore.push((j.session_slot, r));
        }
    }
    // A refund_to_team share is in each present slot's money already, so it reaches the guests
    // through their restore; the host's is applied by the caller (`refund_share`).
    let mut saved_lines: Vec<(u8, Vec<String>)> = after.slots.iter().filter(|s| !s.lines.is_empty()).map(|s| (s.slot, s.lines.clone())).collect();
    if !after.group_lines.is_empty() {
        saved_lines.push((GROUP, after.group_lines.clone()));
    }
    for (pid, r) in &restore {
        log.push(format!(
            "RESTORE session={pid} slot={:?} gmoney={} carry={:.2}",
            holder.iter().find(|(_, p)| **p == *pid).map(|(s, _)| *s),
            r.gmoney.map_or("own stage cash".to_string(), |g| format!("{g:.2}")),
            r.where_carry
        ));
    }
    let loaded_kind = (source != Source::New).then_some(after.resume_kind);
    let mut session = SaveSession {
        source,
        book: after,
        assignment,
        cfg: input.cfg,
        holder,
        parked,
        where_carry,
        carry_debt: [0.0; MAX_SUPPORTED_PLAYERS],
        loaded_kind,
        fail_told: false,
    };
    // A negative carry (a debt) cannot travel in WHERE: it is charged by CASH_ADJUST instead.
    for (pid, owed) in session.settle_negative_where_carry() {
        log.push(format!("RESTORE session={pid}: carry {owed:.2} is a debt WHERE cannot carry; WHERE says 0, charged by CASH_ADJUST once its stage cash is reported."));
    }
    LoadPlan { session, restore, refund_share, log, failed, invalid_absent, takeovers, saved_lines }
}

// ---------------------------------------------------------------- save

/// Partitioned guest-side build lines for a co-op save snapshot (`detour_coop_snapshot` +
/// `record_snapshot`).
///
/// Build-line invariant: as multisets,
/// `active.values().flatten() + parked.values().flatten() + group == owned_now + extra_owned`.
/// Every live line that vanilla writes into `.progress`'s `coop_guest` block lands in its owner's
/// slot (or `group` if shared/unassigned), so no build can fall out of every slot — including at
/// stage-start (mode 0) saves when `LAST_BOARD` was cleared by battle start.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SnapshotLines {
    /// Non-host lines missing from `owned_now` that must be presented to vanilla's
    /// `sub_1403c5880` via `with_extra_owned_lines` so `.progress` includes them too.
    pub extra_owned: Vec<String>,
    /// Per active guest session `pid` -> sorted build lines.
    pub active: BTreeMap<u8, Vec<String>>,
    /// Per parked save `slot` -> sorted build lines.
    pub parked: BTreeMap<u8, Vec<String>>,
    /// Shared/unowned/unassigned guest build lines.
    pub group: Vec<String>,
}

impl SnapshotLines {
    /// Total guest build lines written to `.progress` and partitioned across slots + `group`.
    pub fn total_guest_builds(&self) -> usize {
        self.active.values().map(Vec::len).sum::<usize>()
            + self.parked.values().map(Vec::len).sum::<usize>()
            + self.group.len()
    }
}

/// Partition every guest build line for a co-op snapshot across `active_guests`, `parked_slots`,
/// and `group`, guaranteeing the build-line invariant across all snapshot modes (0, 1, 2).
pub fn partition_snapshot_lines(
    owners: &crate::plan::OwnerBook,
    owned_now: &[String],
    board_live: &[String],
    active_guests: &[u8],
    parked_slots: &[u8],
) -> SnapshotLines {
    let extra_owned = owners.snapshot_extra_owned(owned_now, board_live);
    let mut all_owned: Vec<String> = Vec::with_capacity(owned_now.len() + extra_owned.len());
    all_owned.extend(owned_now.iter().cloned());
    // `extra_owned` holds only the copies beyond `owned_now` already (copies counted), and vanilla
    // writes every one of them: each is saved in a slot (Gemini review of v0.1.8, finding 2).
    all_owned.extend(extra_owned.iter().cloned());
    let mut active: BTreeMap<u8, Vec<String>> = BTreeMap::new();
    let mut parked: BTreeMap<u8, Vec<String>> = BTreeMap::new();
    let mut group: Vec<String> = Vec::new();
    // Identical lines are counted (T-106): copy k of a line goes to the book's k-th builder, so two
    // identical lines of two slots are saved once in each slot.
    let mut copies = crate::plan::CopyIndex::default();
    for l in all_owned {
        let k = copies.next(&l);
        match owners.nth(&l, k) {
            Some(o) if active_guests.contains(&o) => active.entry(o).or_default().push(l),
            Some(o) if crate::plan::parked_slot(o).is_some_and(|slot| parked_slots.contains(&slot)) => {
                let slot = crate::plan::parked_slot(o).unwrap();
                parked.entry(slot).or_default().push(l);
            }
            _ => group.push(l),
        }
    }
    for v in active.values_mut() {
        v.sort();
    }
    for v in parked.values_mut() {
        v.sort();
    }
    group.sort();
    SnapshotLines { extra_owned, active, parked, group }
}

/// One slot's live state for the record written beside a save.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveSlot {
    pub slot: u8,
    pub ids: Vec<PlayerId>,
    pub name: String,
    pub color: [u8; 3],
    pub cash: f64,
    pub carry: f64,
    pub granted: bool,
    pub lines: Vec<String>,
}

/// The record of every slot at a save.
pub fn build_save_book(stem: &str, stage: u32, kind: ResumeKind, money_players: u32, mut slots: Vec<LiveSlot>, group_lines: Vec<String>, now: u64) -> CoopBook {
    slots.sort_by_key(|s| s.slot);
    CoopBook {
        campaign_key: stem.to_string(),
        stage,
        resume_kind: kind,
        fingerprint: 0,
        money_players,
        slots: slots
            .into_iter()
            .map(|s| SlotRecord {
                slot: s.slot,
                ids: s.ids,
                name: s.name,
                color: s.color,
                last_seen: now,
                cash: s.cash,
                carry: s.carry,
                granted: s.granted,
                loadout: Vec::new(),
                lines: s.lines,
            })
            .collect(),
        group_lines,
        invalid_slots: Vec::new(),
    }
}

/// What goes into the game's own two-sided save so a game without the mod (solo, or vanilla 2P)
/// keeps the whole team's money: field 2/3 of `coop_guest` and, for a solo continue, the money.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VanillaFields {
    /// `coop_guest` field 2: the guests' carry.
    pub carry: f32,
    /// `coop_guest` field 3: the guests' cash (`gmoney`), mid-planning saves only.
    pub gmoney: f32,
    /// `board_money` (read by a solo continue only), mid-planning saves.
    pub board_money: Option<f32>,
    /// `resume_money` (a stage-start save; the host's carry in co-op) when `start_save_solo = fair`.
    pub resume_money: Option<f32>,
}

/// The vanilla fields for `book`.
/// - Mid-planning: every guest's money goes to the one vanilla guest as `gmoney` (a guest's
///   leftover too: vanilla's guest gets it only that way). `board_money` = vanilla's solo value
///   for the host plus each guest's money without its co-op stage grant (`grant_term`, the grant
///   of one player at the book's count) and without `solo_carry_guests` (F12: when the stage's
///   carried savings came from solo play, vanilla's `board_money` already added back the guests'
///   share of solo carry, so it must not be added a second time).
/// - Stage start: every guest's leftover is the vanilla guest's carry; `resume_money` is the
///   host's own leftover, or (`fair`) the whole team's.
pub fn vanilla_fields(
    book: &CoopBook,
    vanilla_board_money: f64,
    grant_term: f64,
    solo_carry_guests: f64,
    fair: bool,
) -> VanillaFields {
    let guests: Vec<&SlotRecord> = book.slots.iter().filter(|s| s.slot != HOST_SLOT).collect();
    let guest_money: f64 = guests.iter().map(|s| s.cash + s.carry).sum();
    match book.resume_kind {
        ResumeKind::Board => {
            // F5: count granted slots via the explicit `granted` flag.
            let granted = guests.iter().filter(|s| s.granted).count() as f64;
            VanillaFields {
                carry: 0.0,
                gmoney: guest_money as f32,
                board_money: Some(
                    (vanilla_board_money + guest_money - granted * grant_term - solo_carry_guests) as f32,
                ),
                resume_money: None,
            }
        }
        ResumeKind::Start => {
            let host_carry = book.slot(HOST_SLOT).map_or(0.0, |s| s.carry + s.cash);
            VanillaFields {
                carry: guest_money as f32,
                gmoney: 0.0,
                board_money: None,
                resume_money: fair.then_some((host_carry + guest_money) as f32),
            }
        }
    }
}

// ---------------------------------------------------------------- notices

pub fn takeover_notice(name: &str, slot_label: &str, builds: usize) -> String {
    let n = name.trim();
    let s = slot_label.trim();
    if !n.is_empty() && n == s {
        format!("{n} rejoined as a new player")
    } else if builds > 0 {
        format!("{n} took over {s}'s builds")
    } else {
        format!("{n} took over {s}'s place")
    }
}

pub fn reclaim_notice(name: &str, displaced: &str) -> String {
    format!("{name} is back and has their builds again; {displaced} moved on")
}

pub fn group_notice() -> String {
    "Co-op save has no per-player record: guest builds are shared and guest money is split evenly".to_string()
}

pub fn invariant_notice(name: &str) -> String {
    format!("Co-op save: a money check failed for {name}, who starts fresh (see the mod log)")
}

pub fn invalid_absent_notice(name: &str) -> String {
    format!("Co-op save: a money check failed for {name} (away); their builds are shared (see the mod log)")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coop_book::UnknownPlayers;

    const STEAM_HOST: PlayerId = PlayerId::Steam(76561198000000001);
    const STEAM_P2: PlayerId = PlayerId::Steam(76561198000000002);
    const STEAM_P3: PlayerId = PlayerId::Steam(76561198000000003);
    const STEAM_P4: PlayerId = PlayerId::Steam(76561198000000004);
    const STEAM_SAM: PlayerId = PlayerId::Steam(76561198000000099);

    const MIDPLAN: &str = "# header\nversion = 5\nstage 1 = ruby 100.00 played won\nresume_stage = 2\nedited = 1\nresume_money = 1367.500\nresume_board = 1\nboard_money = 6327.900\ncarry garrison = 13701.268 9625.001 1\nboard garrison = 13701.268 9625.001 1\nboard garrison = 14019.649 9889.729 1\nboard garrison = 13598.103 9890.472 1\nboard garrison = 13707.162 9996.553 1\nachievements = 0 1 0 0 0 0 0\ncoop_guest = 1 0.000 4394.550 4392.150\ncoop_guest garrison = 14019.649 9889.729 1\ncoop_guest garrison = 13598.103 9890.472 1\ncoop_guest garrison = 13707.162 9996.553 1\nhist 1 = 1367.500 0 0\nhist_carry 1 garrison = 13701.268 9625.001 1\n";

    fn cfg() -> AssignConfig {
        AssignConfig { player_ids: true, unknown: UnknownPlayers::TakeOver, fresh_cash: 3000.0 }
    }

    fn j(s: u8, id: PlayerId, name: &str) -> Joiner {
        Joiner { session_slot: s, id: Some(id), name: name.into(), provisional: false }
    }

    fn rec(slot: u8, id: PlayerId, cash: f64, carry: f64, lines: &[&str]) -> SlotRecord {
        SlotRecord {
            slot,
            ids: vec![id],
            name: format!("P{}", slot + 1),
            color: [1, 2, 3],
            last_seen: 5,
            cash,
            carry,
            granted: true,
            loadout: vec![],
            lines: lines.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn sidecar_for(p: &ProgressText) -> CoopBook {
        CoopBook {
            campaign_key: "Miami__FL".into(),
            stage: 2,
            resume_kind: ResumeKind::Board,
            fingerprint: progress_fingerprint(p),
            money_players: 4,
            slots: vec![
                rec(0, STEAM_HOST, 4392.15, 0.0, &[]),
                rec(1, STEAM_P2, 4611.75, 0.0, &["p garrison = 14019.649 9889.729 1"]),
                rec(2, STEAM_P3, 4394.55, 0.0, &["p garrison = 13598.103 9890.472 1"]),
                rec(3, STEAM_P4, 4581.75, 0.0, &["p garrison = 13707.162 9996.553 1"]),
            ],
            group_lines: vec![],
            invalid_slots: vec![],
        }
    }

    fn input<'a>(p: &'a ProgressText, sidecar: Option<CoopBook>, joiners: Vec<Joiner>, money: AbsentMoneyMode) -> LoadInput<'a> {
        LoadInput {
            stem: "Miami__FL",
            progress: p,
            sidecar,
            joiners,
            cfg: cfg(),
            absent_builds: AbsentBuildsMode::HostControls,
            absent_money: money,
            n_now: 4,
            rescale: 0.0,
        }
    }

    #[test]
    fn parses_the_resume_section_and_the_coop_block() {
        let p = parse_progress(MIDPLAN);
        assert_eq!(p.resume_stage, Some(2));
        assert!(p.resume_board);
        assert_eq!(p.board_money, 6327.9);
        assert_eq!(p.resume_money, 1367.5);
        assert_eq!(p.board_and_carry.len(), 5);
        let c = p.coop.as_ref().unwrap();
        assert_eq!((c.played, c.carry, c.gmoney, c.host_cash), (1, 0.0, 4394.55, 4392.15));
        assert_eq!(c.lines[0], "p garrison = 14019.649 9889.729 1");
        assert_eq!(c.lines.len(), 3);
        // CRLF files read the same; the fingerprint ignores the coop block and the history.
        let crlf = parse_progress(&MIDPLAN.replace('\n', "\r\n"));
        assert_eq!(progress_fingerprint(&crlf), progress_fingerprint(&p));
        let no_coop: String = MIDPLAN.lines().filter(|l| !l.starts_with("coop_guest")).map(|l| format!("{l}\n")).collect();
        let q = parse_progress(&no_coop);
        assert!(q.coop.is_none());
        assert_eq!(progress_fingerprint(&q), progress_fingerprint(&p));
        // A solo save after it changes the money: the record goes stale.
        let solo = parse_progress(&MIDPLAN.replace("board_money = 6327.900", "board_money = 6423.900"));
        assert!(!sidecar_matches(&sidecar_for(&p), "Miami__FL", &solo));
        assert!(sidecar_matches(&sidecar_for(&p), "Miami__FL", &p));
        // F3: a solo-overwritten save with no coop block, or a mismatched resume_board, must NOT match.
        assert!(!sidecar_matches(&sidecar_for(&p), "Miami__FL", &q));
        let mut wrong_kind = sidecar_for(&p);
        wrong_kind.resume_kind = ResumeKind::Start;
        assert!(!sidecar_matches(&wrong_kind, "Miami__FL", &p));
    }

    #[test]
    fn lines_match_exactly_then_normalised_then_by_similarity() {
        let saved = vec![
            (1u8, vec!["p garrison = 1.5 2.25 1".to_string(), "p zone = 3 10.000 20.000 30.000 1 1 1".to_string()]),
            (GROUP, vec!["p wall = 5.000 6.000 7.000 8.000".to_string()]),
            (2u8, vec!["p garrison = 99.000 99.000 1".to_string()]),
        ];
        let owned = vec![
            "p garrison = 1.500 2.250 1".to_string(),             // normalised match
            "p zone = 4 10.000 20.000 30.000 40.000 1 1 1 1".to_string(), // a cut of the zone
            "p wall = 5.000 6.000 7.000 8.000".to_string(),       // exact
            "p garrison = 50.000 50.000 1".to_string(),           // nobody's
        ];
        let (owner, missing) = match_lines(&saved, &owned);
        assert_eq!(owner, vec![Some(1), Some(1), Some(GROUP), None]);
        assert_eq!(missing, vec![(2u8, "p garrison = 99.000 99.000 1".to_string())]);
    }

    #[test]
    fn a_4p_continue_in_shuffled_order_gives_everyone_their_own() {
        let p = parse_progress(MIDPLAN);
        // P4 joined first (session 1), then P2 (2), then P3 (3).
        let joiners = vec![j(0, STEAM_HOST, "Rose"), j(1, STEAM_P4, "D"), j(2, STEAM_P2, "B"), j(3, STEAM_P3, "C")];
        let plan = plan_load(input(&p, Some(sidecar_for(&p)), joiners, AbsentMoneyMode::Wait));
        assert_eq!(plan.session.source, Source::Sidecar);
        assert!(plan.failed.is_empty());
        assert_eq!(plan.session.holder.get(&3), Some(&1));
        assert_eq!(plan.session.holder.get(&1), Some(&2));
        assert_eq!(plan.session.holder.get(&2), Some(&3));
        let r: BTreeMap<u8, GuestRestore> = plan.restore.iter().cloned().collect();
        assert_eq!(r[&1].gmoney, Some(4581.75));
        assert_eq!(r[&2].gmoney, Some(4611.75));
        assert_eq!(r[&3].gmoney, Some(4394.55));
        assert!(plan.session.parked.is_empty());
        assert!(plan.log.iter().any(|l| l.starts_with("ASSIGN session=1") && l.contains("known slot 3")));
        // Team money is the save's: the host's 4392.15 comes back through vanilla's field 4.
        let guests: f64 = plan.restore.iter().filter_map(|(_, r)| r.gmoney).sum();
        assert!((guests + 4392.15 - 17980.20).abs() < 1e-6);
    }

    #[test]
    fn a_3p_continue_parks_the_absent_player_and_share_with_team_shares_their_money() {
        let p = parse_progress(MIDPLAN);
        let joiners = vec![j(0, STEAM_HOST, "Rose"), j(1, STEAM_P2, "B"), j(2, STEAM_P3, "C")];
        let keep = plan_load(input(&p, Some(sidecar_for(&p)), joiners.clone(), AbsentMoneyMode::Wait));
        assert_eq!(keep.session.parked.get(&3), Some(&Parked { cash: 4581.75, carry: 0.0, money_n: 0, granted: true }));
        assert!(keep.log.iter().any(|l| l.contains("ABSENT slot=3 builds=host_controls money=wait")));
        // Parked builds keep their slot so they can be matched to the owned list.
        assert!(keep.saved_lines.iter().any(|(k, l)| *k == 3 && l.len() == 1));
        let refund = plan_load(input(&p, Some(sidecar_for(&p)), joiners, AbsentMoneyMode::ShareWithTeam));
        assert!((refund.refund_share - 4581.75 / 3.0).abs() < 1e-9);
        assert_eq!(refund.session.parked.get(&3).map(|p| (p.cash, p.granted)), Some((0.0, false)));
        let r: BTreeMap<u8, GuestRestore> = refund.restore.iter().cloned().collect();
        assert!((r[&1].gmoney.unwrap() - (4611.75 + 4581.75 / 3.0)).abs() < 1e-9);
        // With a rescale to 2 players each restored cash moves by it.
        let mut i3 = input(&p, Some(sidecar_for(&p)), vec![j(0, STEAM_HOST, "Rose"), j(1, STEAM_P2, "B")], AbsentMoneyMode::Wait);
        i3.rescale = 250.0;
        i3.n_now = 2;
        let r3 = plan_load(i3);
        assert_eq!(r3.restore[0].1.gmoney, Some(4861.75));
    }

    #[test]
    fn a_new_id_takes_over_the_lowest_absent_slot_and_a_fifth_player_is_fresh() {
        let p = parse_progress(MIDPLAN);
        let joiners = vec![j(0, STEAM_HOST, "Rose"), j(1, STEAM_P2, "B"), j(2, STEAM_SAM, "Sam"), j(3, STEAM_P4, "D")];
        let plan = plan_load(input(&p, Some(sidecar_for(&p)), joiners, AbsentMoneyMode::Wait));
        assert_eq!(plan.takeovers, vec![(2, 2)]);
        assert_eq!(plan.session.holder.get(&2), Some(&2));
        assert_eq!(plan.restore.iter().find(|(p, _)| *p == 2).unwrap().1.gmoney, Some(4394.55));
        // Five players: the fifth has no absent slot and keeps its own stage cash.
        let five = vec![
            j(0, STEAM_HOST, "Rose"),
            j(1, STEAM_P2, "B"),
            j(2, STEAM_P3, "C"),
            j(3, STEAM_P4, "D"),
            j(4, STEAM_SAM, "Sam"),
        ];
        let plan5 = plan_load(input(&p, Some(sidecar_for(&p)), five, AbsentMoneyMode::Wait));
        let r5 = plan5.restore.iter().find(|(p, _)| *p == 4).unwrap().1;
        assert_eq!(r5, GuestRestore { gmoney: None, where_carry: 0.0 });
        assert_eq!(plan5.session.slot_of(4), Some(4));
        assert!(plan5.failed.is_empty());
    }

    #[test]
    fn a_duplicate_id_gets_no_second_copy_of_the_money() {
        let p = parse_progress(MIDPLAN);
        let joiners = vec![j(0, STEAM_HOST, "Rose"), j(1, STEAM_P2, "B"), j(2, STEAM_P2, "B again"), j(3, STEAM_P3, "C")];
        let plan = plan_load(input(&p, Some(sidecar_for(&p)), joiners, AbsentMoneyMode::Wait));
        // The second claimant of slot 1 takes over the absent slot 3 (unknown_players = take_over).
        assert_eq!(plan.session.holder.get(&1), Some(&1));
        assert_eq!(plan.session.holder.get(&3), Some(&2));
        let total: f64 = plan.restore.iter().filter_map(|(_, r)| r.gmoney).sum();
        assert!((total - (4611.75 + 4394.55 + 4581.75)).abs() < 1e-6);
    }

    #[test]
    fn a_stale_or_missing_record_falls_back_to_the_shared_group() {
        let p = parse_progress(MIDPLAN);
        let mut stale = sidecar_for(&p);
        stale.fingerprint ^= 1;
        let joiners = vec![j(0, STEAM_HOST, "Rose"), j(1, STEAM_P2, "B"), j(2, STEAM_P3, "C")];
        let plan = plan_load(input(&p, Some(stale), joiners, AbsentMoneyMode::Wait));
        assert_eq!(plan.session.source, Source::Group);
        assert!(plan.log.iter().any(|l| l.contains("stale")));
        assert_eq!(plan.saved_lines, vec![(GROUP, p.coop.as_ref().unwrap().lines.clone())]);
        // field 3 (4394.55) split over the two guests: the team total is kept.
        for (_, r) in &plan.restore {
            assert!((r.gmoney.unwrap() - 4394.55 / 2.0).abs() < 1e-6);
        }
        // No coop block and no record: nothing to restore, and F2 leaves where_carry = None.
        let solo = parse_progress(MIDPLAN.lines().filter(|l| !l.starts_with("coop_guest")).collect::<Vec<_>>().join("\n").as_str());
        let n = plan_load(input(&solo, None, vec![j(0, STEAM_HOST, "Rose"), j(1, STEAM_P2, "B")], AbsentMoneyMode::Wait));
        assert_eq!(n.session.source, Source::New);
        assert_eq!(n.restore, vec![(1, GuestRestore::default())]);
        assert_eq!(n.session.where_carry[1], None);
    }

    #[test]
    fn player_ids_off_matches_by_join_order() {
        let p = parse_progress(MIDPLAN);
        let mut i = input(&p, Some(sidecar_for(&p)), vec![j(0, STEAM_HOST, "Rose"), j(1, STEAM_P4, "D"), j(2, STEAM_P2, "B")], AbsentMoneyMode::Wait);
        i.cfg.player_ids = false;
        let plan = plan_load(i);
        assert_eq!(plan.session.holder.get(&1), Some(&1));
        assert_eq!(plan.session.holder.get(&2), Some(&2));
        assert_eq!(plan.restore[0].1.gmoney, Some(4611.75));
    }

    #[test]
    fn a_stage_start_save_gives_each_guest_its_own_leftover_as_carry() {
        let p = ProgressText { resume_stage: Some(2), resume_money: 1367.5, coop: Some(CoopBlock { played: 1, carry: 3000.0, gmoney: 0.0, host_cash: 0.0, lines: vec![] }), ..Default::default() };
        let mut b = sidecar_for(&p);
        b.resume_kind = ResumeKind::Start;
        for s in &mut b.slots {
            s.carry = s.cash;
            s.cash = 0.0;
            s.granted = false;
        }
        let plan = plan_load(input(&p, Some(b), vec![j(0, STEAM_HOST, "Rose"), j(1, STEAM_P3, "C"), j(2, STEAM_P2, "B")], AbsentMoneyMode::Wait));
        let r: BTreeMap<u8, GuestRestore> = plan.restore.iter().cloned().collect();
        assert_eq!(r[&1], GuestRestore { gmoney: None, where_carry: 4394.55 });
        assert_eq!(r[&2], GuestRestore { gmoney: None, where_carry: 4611.75 });
        assert_eq!(plan.session.where_carry[1], Some(4394.55f32));
        // Option B for a stage-start save shares field 2 as carry.
        let g = plan_load(input(&p, None, vec![j(0, STEAM_HOST, "Rose"), j(1, STEAM_P3, "C"), j(2, STEAM_P2, "B")], AbsentMoneyMode::Wait));
        assert!(g.restore.iter().all(|(_, r)| r.gmoney.is_none() && (r.where_carry - 1500.0).abs() < 1e-9));
    }

    #[test]
    fn invariant_failures_make_the_player_fresh_and_never_reacquire_corrupt_slot() {
        // F14 / T-88: a slot whose money is not finite is isolated on its own:
        // - only that slot fails (session 1 = STEAM_P3), NEVER the host (session 0);
        // - the host keeps slot 0 and is never parked;
        // - slot 2's build moves to the shared group (never lost);
        // - P3 starts fresh (own stage cash, carry 0) and never gets the corrupt NaN slot.
        let p = parse_progress(MIDPLAN);
        let mut b = sidecar_for(&p);
        b.slots[2].cash = f64::NAN;
        let plan = plan_load(input(&p, Some(b), vec![j(0, STEAM_HOST, "Rose"), j(1, STEAM_P3, "C")], AbsentMoneyMode::Wait));
        assert_eq!(plan.failed, vec![1]);
        assert!(plan.log.iter().any(|l| l.contains("INVARIANT FAIL")));
        assert_eq!(plan.session.slot_of(0), Some(0));
        assert!(!plan.session.parked.contains_key(&0));
        assert!(plan.saved_lines.iter().any(|(k, ls)| *k == GROUP && ls.iter().any(|l| l.contains("13598.103"))));
        let r1 = plan.restore.iter().find(|(pid, _)| *pid == 1).unwrap().1;
        assert_eq!(r1, GuestRestore::default());
        if let Some(s) = plan.session.slot_of(1) {
            let rec = plan.session.book.slot(s).unwrap();
            assert!(rec.cash.is_finite() && rec.carry.is_finite());
        }
    }

    #[test]
    fn projection_keeps_the_team_money_for_a_game_without_the_mod() {
        // Run 2 mid-planning: H 4392.15, P2 4611.75, P3 4394.55, P4 4581.75; grant 3226.25 each.
        let p = parse_progress(MIDPLAN);
        let b = sidecar_for(&p);
        let v = vanilla_fields(&b, 6327.90, 3226.25, 0.0, false);
        assert!((f64::from(v.gmoney) - 13588.05).abs() < 0.01);
        assert_eq!(v.carry, 0.0);
        assert!((f64::from(v.board_money.unwrap()) - 10237.20).abs() < 0.01);
        // F12: when solo carry was split across guests, vanilla_board_money already restored the
        // guests' share of solo carry, so subtracting solo_carry_guests prevents double-counting.
        let v_solo = vanilla_fields(&b, 6327.90 + 1555.0, 3226.25, 1555.0, false);
        assert!((f64::from(v_solo.board_money.unwrap()) - 10237.20).abs() < 0.01);
        let mut s = b.clone();
        s.resume_kind = ResumeKind::Start;
        for r in &mut s.slots {
            r.carry = r.cash;
            r.cash = 0.0;
            r.granted = false;
        }
        let vs = vanilla_fields(&s, 0.0, 3226.25, 0.0, false);
        assert!((f64::from(vs.carry) - 13588.05).abs() < 0.01);
        assert_eq!(vs.resume_money, None);
        let fair = vanilla_fields(&s, 0.0, 3226.25, 0.0, true);
        assert!((f64::from(fair.resume_money.unwrap()) - 17980.20).abs() < 0.01);
    }

    #[test]
    fn session_parks_and_brings_back_a_player() {
        let host = j(0, STEAM_HOST, "Rose");
        let mut s = SaveSession::new("Miami__FL", &host, cfg());
        assert_eq!(s.add_slot(2, &j(2, STEAM_P2, "B"), 2), Some(2));
        assert_eq!(s.add_slot(3, &j(3, STEAM_P3, "C"), 2), Some(1));
        assert_eq!(s.park(2, 1000.0, 0.0, 3, true), Some(2));
        assert_eq!(s.slot_of(2), None);
        assert_eq!(s.parked[&2].money_n, 3);
        assert!(s.parked[&2].granted);
        assert_eq!(s.slot_label(2), "B");
        // Back with 2 players now: under rescale_enabled=true, the stage money for 2 replaces 3.
        let terms = |n: u32| f64::from(10 - n) * 100.0;
        let r = parked_restore(&s.parked[&2], 0, 2, true, &terms);
        assert_eq!(r.gmoney, Some(1100.0));
        // F10 / D-23: under rescale_enabled=false, returning player keeps exact cash with no rescale.
        let r_no = parked_restore(&s.parked[&2], 0, 2, false, &terms);
        assert_eq!(r_no.gmoney, Some(1000.0));
        s.parked_to_carry();
        assert_eq!(s.parked[&2], Parked { cash: 0.0, carry: 1000.0, money_n: 0, granted: false });
        assert_eq!(parked_restore(&s.parked[&2], 0, 2, true, &terms), GuestRestore { gmoney: None, where_carry: 1000.0 });
        // The host's slot is never parked.
        assert_eq!(s.park(0, 1.0, 0.0, 2, true), None);
    }

    #[test]
    fn f1_stage_advance_clears_where_carry_and_loaded_kind() {
        let p = parse_progress(MIDPLAN);
        let joiners = vec![j(0, STEAM_HOST, "Rose"), j(1, STEAM_P2, "B")];
        let mut plan = plan_load(input(&p, Some(sidecar_for(&p)), joiners, AbsentMoneyMode::Wait));
        assert_eq!(plan.session.loaded_kind, Some(ResumeKind::Board));
        assert!(plan.session.where_carry[1].is_some());
        assert!(plan.session.parked[&2].granted);
        plan.session.on_stage_advance();
        assert_eq!(plan.session.loaded_kind, None);
        assert!(plan.session.where_carry.iter().all(|w| w.is_none()));
        assert!(!plan.session.parked[&2].granted);
        assert_eq!(plan.session.parked[&2].cash, 0.0);
        assert_eq!(plan.session.parked[&2].carry, 4394.55);
    }

    #[test]
    fn f5_zero_zero_distinguishes_granted_vs_ungranted() {
        let terms = |_: u32| 3000.0;
        let mut ungranted = rec(3, STEAM_P4, 0.0, 0.0, &[]);
        ungranted.granted = false;
        // Ungranted (0, 0) gets own stage cash (gmoney: None), not $0!
        assert_eq!(guest_restore(&ungranted, ResumeKind::Board, 0.0), GuestRestore { gmoney: None, where_carry: 0.0 });
        let p_un = Parked { cash: 0.0, carry: 0.0, money_n: 0, granted: false };
        assert_eq!(parked_restore(&p_un, 4, 3, true, &terms), GuestRestore { gmoney: None, where_carry: 0.0 });
        // Granted (0, 0) (player spent every dollar) gets gmoney = Some(0.0), not a free fresh grant!
        let mut granted = rec(3, STEAM_P4, 0.0, 0.0, &[]);
        granted.granted = true;
        assert_eq!(guest_restore(&granted, ResumeKind::Board, 0.0), GuestRestore { gmoney: Some(0.0), where_carry: 0.0 });
        let p_gr = Parked { cash: 0.0, carry: 0.0, money_n: 4, granted: true };
        assert_eq!(parked_restore(&p_gr, 4, 4, true, &terms), GuestRestore { gmoney: Some(0.0), where_carry: 0.0 });
    }

    #[test]
    fn f6_fresh_board_slot_does_not_drop_share_with_team_money() {
        let p = parse_progress(MIDPLAN);
        // Host + unknown guest with unknown_players = fresh, absent_money = share_with_team.
        let mut inp = input(&p, Some(sidecar_for(&p)), vec![j(0, STEAM_HOST, "Rose"), j(1, STEAM_SAM, "Sam")], AbsentMoneyMode::ShareWithTeam);
        inp.cfg.unknown = UnknownPlayers::Fresh;
        let plan = plan_load(inp);
        // Absent slots 1, 2, 3 total = 4611.75 + 4394.55 + 4581.75 = 13588.05.
        // Because Sam is a fresh Board slot (keeps own stage cash), the whole pool goes to the
        // non-fresh present slot (host), conserving 100% of team money.
        let absent_total = 4611.75 + 4394.55 + 4581.75;
        assert!((plan.refund_share - absent_total).abs() < 1e-6);
        assert_eq!(plan.restore.iter().find(|(pid, _)| *pid == 1).unwrap().1, GuestRestore::default());
        assert!(plan.session.parked.values().all(|pk| pk.cash == 0.0 && pk.carry == 0.0 && !pk.granted));
    }

    #[test]
    fn f7_group_fallback_gives_idless_and_duplicate_id_guests_their_share() {
        let p = parse_progress(MIDPLAN);
        // Guest 1 has an ID, Guest 2 has NO ID, Guest 3 has a duplicate of Guest 1's ID.
        let joiners = vec![
            j(0, STEAM_HOST, "Rose"),
            j(1, STEAM_P2, "B"),
            Joiner { session_slot: 2, id: None, name: "Anon".into(), provisional: false },
            j(3, STEAM_P2, "B-dup"),
        ];
        let plan = plan_load(input(&p, None, joiners, AbsentMoneyMode::Wait));
        assert_eq!(plan.session.source, Source::Group);
        assert_eq!(plan.restore.len(), 3);
        let each = 4394.55 / 3.0;
        for (pid, r) in &plan.restore {
            assert!((r.gmoney.unwrap() - each).abs() < 1e-6, "pid={pid}: {r:?}");
        }
        // Same for a Stage-Start group fallback (carry split).
        let ps = ProgressText {
            resume_stage: Some(2),
            resume_money: 1000.0,
            coop: Some(CoopBlock { played: 1, carry: 900.0, gmoney: 0.0, host_cash: 0.0, lines: vec![] }),
            ..Default::default()
        };
        let joiners_s = vec![
            j(0, STEAM_HOST, "Rose"),
            Joiner { session_slot: 1, id: None, name: "Anon1".into(), provisional: false },
            Joiner { session_slot: 2, id: None, name: "Anon2".into(), provisional: false },
        ];
        let plan_s = plan_load(input(&ps, None, joiners_s, AbsentMoneyMode::Wait));
        for (pid, r) in &plan_s.restore {
            assert_eq!(r.gmoney, None, "pid={pid}");
            assert!((r.where_carry - 450.0).abs() < 1e-6, "pid={pid}: {r:?}");
        }
    }

    #[test]
    fn f18_park_cleans_all_assignment_entries_even_without_slot() {
        let host = j(0, STEAM_HOST, "Rose");
        let mut s = SaveSession::new("Miami__FL", &host, cfg());
        let anon = Joiner { session_slot: 2, id: None, name: "Anon".into(), provisional: true };
        s.assignment.per_joiner.push((2, Outcome::Fresh { cash: 1000.0 }));
        s.assignment.joiners.push(anon.clone());
        s.assignment.per_joiner.push((2, Outcome::Fresh { cash: 1000.0 }));
        s.assignment.joiners.push(anon);
        s.where_carry[2] = Some(123.0);
        // pid 2 has no slot in `holder`, yet `park` must clean every assignment entry and where_carry.
        assert_eq!(s.park(2, 0.0, 0.0, 2, false), None);
        assert!(!s.assignment.per_joiner.iter().any(|(p, _)| *p == 2));
        assert!(!s.assignment.joiners.iter().any(|j| j.session_slot == 2));
        assert_eq!(s.where_carry[2], None);
    }

    #[test]
    fn f23_add_slot_never_duplicates_existing_id() {
        let host = j(0, STEAM_HOST, "Rose");
        let mut s = SaveSession::new("Miami__FL", &host, cfg());
        assert_eq!(s.add_slot(1, &j(1, STEAM_P2, "B"), 1), Some(1));
        assert_eq!(s.add_slot(2, &j(2, STEAM_P2, "B-clone"), 2), Some(2));
        assert_eq!(s.book.slot(1).unwrap().ids, vec![STEAM_P2]);
        assert!(s.book.slot(2).unwrap().ids.is_empty());
    }

    #[test]
    fn deferred_join_delivers_carry_through_cash_adjust_only_and_holds_where_carry() {
        // Normal planning join (not deferred): carry travels via WHERE, no CASH_ADJUST.
        let ungranted = GuestRestore { gmoney: None, where_carry: 4581.75 };
        assert_eq!(
            plan_join_delivery(ungranted, false, 0.0),
            JoinDelivery { gmoney: None, where_carry: Some(4581.75), cash_adjust: None, resend_plan: false }
        );
        // Deferred (held-over) join after a won stage: guest already received WHERE with 0.0.
        // Pay carry ONCE via CASH_ADJUST and hold where_carry at 0.0 so later WHERE re-sends move nothing.
        assert_eq!(
            plan_join_delivery(ungranted, true, 0.0),
            JoinDelivery { gmoney: None, where_carry: Some(0.0), cash_adjust: Some(4581.75), resend_plan: false }
        );
        // If vanilla's battle-join WHERE held a non-zero value, where_carry stays equal to that value.
        assert_eq!(
            plan_join_delivery(ungranted, true, 777.5),
            JoinDelivery { gmoney: None, where_carry: Some(777.5), cash_adjust: Some(4581.75), resend_plan: false }
        );
        // Deferred ungranted slot with zero carry: no CASH_ADJUST, where_carry still held at vanilla's value.
        assert_eq!(
            plan_join_delivery(GuestRestore { gmoney: None, where_carry: 0.0 }, true, 120.0),
            JoinDelivery { gmoney: None, where_carry: Some(120.0), cash_adjust: None, resend_plan: false }
        );
        // Deferred granted slot (e.g. battle-join + retry): resend Plan for gmoney, hold where_carry, no CASH_ADJUST.
        let granted = GuestRestore { gmoney: Some(3200.0), where_carry: 0.0 };
        assert_eq!(
            plan_join_delivery(granted, true, 500.0),
            JoinDelivery { gmoney: Some(3200.0), where_carry: Some(500.0), cash_adjust: None, resend_plan: true }
        );
    }

    #[test]
    fn displaced_to_fresh_or_ungranted_holds_when_terms_missing() {
        let stage_fn = |n: u32| f64::from(10 - n) * 1000.0;
        let fresh = Outcome::Fresh { cash: 0.0 };
        // Displaced to Fresh with missing terms: must return None (hold), never pay 0!
        assert_eq!(displaced_new_cash(fresh, None, 4, 4, false, true, None, None), None);
        assert_eq!(displaced_new_cash(fresh, None, 4, 4, false, false, None, None), None);
        // Once terms exist, Fresh gets exact fresh grant (and where_carry = Some(0.0) only if loaded).
        assert_eq!(
            displaced_new_cash(fresh, None, 4, 4, false, true, Some(4097.5), Some(&stage_fn)),
            Some((4097.5, Some(0.0)))
        );
        assert_eq!(
            displaced_new_cash(fresh, None, 4, 4, false, false, Some(4097.5), Some(&stage_fn)),
            Some((4097.5, None))
        );
        // Displaced to an ungranted parked slot with missing terms: must also hold rather than dropping the grant.
        let to = Outcome::TakeOver { original: 2, provisional: true };
        let p_ungranted = Parked { cash: 0.0, carry: 1500.0, money_n: 0, granted: false };
        assert_eq!(displaced_new_cash(to, Some(&p_ungranted), 4, 4, false, true, None, None), None);
        assert_eq!(
            displaced_new_cash(to, Some(&p_ungranted), 4, 4, false, true, Some(4097.5), Some(&stage_fn)),
            Some((5597.5, Some(1500.0)))
        );
        // Displaced to a granted parked slot: needs terms ONLY if rescaling across a changed count.
        let p_granted = Parked { cash: 3200.0, carry: 0.0, money_n: 4, granted: true };
        assert_eq!(
            displaced_new_cash(to, Some(&p_granted), 4, 3, false, true, None, None),
            Some((3200.0, Some(0.0)))
        );
        assert_eq!(displaced_new_cash(to, Some(&p_granted), 4, 3, true, true, None, None), None);
        assert_eq!(
            displaced_new_cash(to, Some(&p_granted), 4, 3, true, true, Some(4097.5), Some(&stage_fn)),
            Some((4200.0, Some(0.0)))
        );
    }

    #[test]
    fn deferred_join_across_continue_waits_for_guest_new_stage_while_retry_flushes() {
        // B1: P4 joined on stage 2 results (`joined_stage = 1`); host presses CONTINUE -> `cur_stage = 2`.
        // Must wait for BOTH host terms and guest's `CASH_REPORT` for stage 2 before sending CASH_ADJUST.
        assert!(!deferred_join_ready(false, 1, 2, false, None));
        assert!(!deferred_join_ready(false, 1, 2, true, None));
        assert!(!deferred_join_ready(false, 1, 2, true, Some(1))); // guest still on old stage 1
        assert!(!deferred_join_ready(false, 1, 2, false, Some(2))); // host terms not ready yet
        assert!(deferred_join_ready(false, 1, 2, true, Some(2))); // both ready -> flush once!

        // RETRY on the same stage (`joined_stage == cur_stage`): flushes immediately as before.
        assert!(deferred_join_ready(false, 2, 2, false, None));
        assert!(deferred_join_ready(false, 2, 2, false, Some(1)));

        // Same-stage wait_for_terms still waits for host terms only.
        assert!(!deferred_join_ready(true, 2, 2, false, None));
        assert!(deferred_join_ready(true, 2, 2, true, None));

        // Guest CASH_REPORT gating (B1):
        // Same stage already reported -> immediate report on money change.
        assert!(guest_cash_report_ready(Some(2), 2, Some(1), 0, 10, 0, true, None));
        // New stage 2 after CONTINUE:
        // - before detour_stage_cash runs for stage 2 -> held.
        assert!(!guest_cash_report_ready(Some(1), 2, Some(1), 1000, 2000, 0, false, None));
        // - after 1st stage_cash (t=1000) but inside settle window (t=1100) -> held.
        assert!(!guest_cash_report_ready(Some(1), 2, Some(2), 1000, 1100, 0, false, None));
        // - 2nd stage_cash at t=1092 resets timestamp -> held at t=1250, ready at t=1342.
        assert!(!guest_cash_report_ready(Some(1), 2, Some(2), 1092, 1250, 0, false, None));
        assert!(guest_cash_report_ready(Some(1), 2, Some(2), 1092, 1092 + GUEST_STAGE_SETTLE_MS, 0, false, None));
        // - while plan_key_mismatch is set -> waits until cleared or fallback timeout.
        assert!(!guest_cash_report_ready(Some(1), 2, Some(2), 1092, 1092 + GUEST_STAGE_SETTLE_MS, 0, true, None));
        assert!(guest_cash_report_ready(
            Some(1),
            2,
            Some(2),
            1092,
            1092 + GUEST_PLAN_MATCH_FALLBACK_MS,
            0,
            true,
            None
        ));
        // - not in planning (battle_phase != 0) -> held.
        assert!(!guest_cash_report_ready(Some(1), 2, Some(2), 1092, 5000, 2, false, None));
        // No stage_cash call seen for this stage (session started after it): held until planning
        // has run GUEST_STAGE_CASH_MISSING_MS on the stage, then reported (never stalls for ever).
        assert!(!guest_cash_report_ready(None, 2, None, 0, 5000, 0, false, None));
        assert!(!guest_cash_report_ready(None, 2, None, 0, 9000, 0, false, Some(1000)));
        assert!(guest_cash_report_ready(None, 2, None, 0, 1000 + GUEST_STAGE_CASH_MISSING_MS, 0, false, Some(1000)));
        assert!(!guest_cash_report_ready(None, 2, None, 0, 1000 + GUEST_STAGE_CASH_MISSING_MS, 1, false, Some(1000)));
        // ... but never with plan_key_mismatch, and never after an in-session stage advance (B1).
        assert!(!guest_cash_report_ready(None, 2, None, 0, 1000 + GUEST_STAGE_CASH_MISSING_MS, 0, true, Some(1000)));
        assert!(!guest_cash_report_ready(Some(1), 2, Some(1), 0, 99_000, 0, false, Some(1000)));
    }

    #[test]
    fn review3_snapshot_keeps_an_extra_copy_of_a_line_the_owned_list_holds() {
        // Gemini review v0.1.8 finding 2: active player 1 and away slot 3 hold identical copies;
        // the owned list has one. `.progress` gets both copies (owned + extra), so the slots must too.
        use crate::plan::{parked_owner, OwnerBook};
        let l = "p zone = 4 1.5 1.5 2.5 1.5 2.5 2.5 1.5 2.5 1 1 1 1".to_string();
        let mut owners = OwnerBook::default();
        owners.add(&l, 1);
        owners.add(&l, parked_owner(3));
        let owned_now = vec![l.clone()];
        let board = vec![l.clone(), l.clone()];
        let snap = partition_snapshot_lines(&owners, &owned_now, &board, &[1], &[3]);
        assert_eq!(snap.extra_owned, vec![l.clone()]);
        assert_eq!(snap.total_guest_builds(), owned_now.len() + snap.extra_owned.len());
        assert_eq!(snap.active.get(&1), Some(&vec![l.clone()]));
        assert_eq!(snap.parked.get(&3), Some(&vec![l.clone()]));
    }

    #[test]
    fn partition_snapshot_lines_keeps_mode0_upgraded_away_and_returned_builds_and_invariant() {
        use crate::plan::{parked_owner, OwnerBook, ORPHAN};

        let mut owners = OwnerBook::default();
        let p2_line = "p garrison = 14019.649 9889.729 1".to_string();
        let p3_line = "p garrison = 13598.103 9890.472 1".to_string();
        let p4_untouched = "p garrison = 13707.162 9996.553 1".to_string();
        let p4_old = "p garrison = 14247.405 9787.923 1".to_string();
        let p4_lv3 = "p garrison = 14247.405 9787.923 3".to_string();
        let p5_stale_untracked = "p garrison = 99999.000 99999.000 1".to_string();
        let unknown_owned = "p turret = 11111.000 22222.000 1".to_string();
        let orphan_owned = "p turret = 33333.000 44444.000 1".to_string();

        owners.set(&p2_line, 1);
        owners.set(&p3_line, 2);
        owners.set(&p4_untouched, parked_owner(3));
        owners.set(&p4_old, parked_owner(3));
        owners.set(&p5_stale_untracked, parked_owner(4));
        owners.set(&orphan_owned, ORPHAN);

        // Host upgrades P4's away garrison Lv1 -> Lv3; vanilla drops it from OWNED_LINES,
        // leaving `p4_lv3` board_tracked in `owners`.
        let board_before = vec![p2_line.clone(), p3_line.clone(), p4_untouched.clone(), p4_old.clone()];
        let board_after = vec![p2_line.clone(), p3_line.clone(), p4_untouched.clone(), p4_lv3.clone()];
        let owned_before = vec![p2_line.clone(), p3_line.clone(), p4_untouched.clone(), p4_old.clone(), unknown_owned.clone(), orphan_owned.clone()];
        let owned_after = vec![p2_line.clone(), p3_line.clone(), p4_untouched.clone(), unknown_owned.clone(), orphan_owned.clone()];
        let hc = owners.apply_host_change(&owned_before, &owned_after, &board_before, &board_after, &[], true, true);
        assert_eq!(hc.parked_updated, vec![(p4_old, p4_lv3.clone(), parked_owner(3))]);
        assert!(owners.is_board_tracked(&p4_lv3));

        // 1) Mode-0 save (`board_live` is empty because battle start cleared LAST_BOARD) with P4
        //    still parked (or holding a deferred mid-battle join):
        //    `p4_lv3` MUST be in `extra_owned` AND in `parked[3]`, stale untracked `p5` omitted,
        //    and `unknown_owned` + `orphan_owned` placed in `group`.
        let snap_away = partition_snapshot_lines(&owners, &owned_after, &[], &[1, 2], &[3, 4]);
        assert_eq!(snap_away.extra_owned, vec![p4_lv3.clone()]);
        assert_eq!(snap_away.active.get(&1), Some(&vec![p2_line.clone()]));
        assert_eq!(snap_away.active.get(&2), Some(&vec![p3_line.clone()]));
        assert_eq!(snap_away.parked.get(&3), Some(&vec![p4_untouched.clone(), p4_lv3.clone()]));
        assert_eq!(snap_away.parked.get(&4), None);
        assert_eq!(snap_away.group, vec![unknown_owned.clone(), orphan_owned.clone()]);
        assert_eq!(snap_away.total_guest_builds(), owned_after.len() + snap_away.extra_owned.len());

        // 2) Same mode-0 save after P4 already rejoined as active guest 3 (`board_tracked` still set):
        //    `p4_lv3` lands in `active[3]` and `extra_owned`, never lost from every slot.
        assert_eq!(owners.reassign(parked_owner(3), 3), 2);
        let snap_returned = partition_snapshot_lines(&owners, &owned_after, &[], &[1, 2, 3], &[4]);
        assert_eq!(snap_returned.extra_owned, vec![p4_lv3.clone()]);
        assert_eq!(snap_returned.active.get(&3), Some(&vec![p4_untouched.clone(), p4_lv3.clone()]));
        assert_eq!(snap_returned.total_guest_builds(), owned_after.len() + snap_returned.extra_owned.len());

        // 3) Once real OWNED_LINES has been synced (includes `p4_lv3`), `extra_owned` is empty
        //    and mode-0 save still writes both builds to active guest 3 with strict invariant.
        let mut owned_synced = owned_after.clone();
        owned_synced.push(p4_lv3.clone());
        owners.clear_board_tracked_in(&owned_synced);
        let snap_synced = partition_snapshot_lines(&owners, &owned_synced, &[], &[1, 2, 3], &[4]);
        assert!(snap_synced.extra_owned.is_empty());
        assert_eq!(snap_synced.active.get(&3), Some(&vec![p4_untouched, p4_lv3]));
        assert_eq!(snap_synced.total_guest_builds(), owned_synced.len());
    }

    #[test]
    fn takeover_notice_handles_builds_empty_slot_and_same_name() {
        assert_eq!(takeover_notice("ZAR-LATE", "ZAR-P4", 2), "ZAR-LATE took over ZAR-P4's builds");
        assert_eq!(takeover_notice("ZAR-LATE", "ZAR-P4", 0), "ZAR-LATE took over ZAR-P4's place");
        // Over TCP, default names are "Player N", so the same label can appear on both sides.
        assert_eq!(takeover_notice("Player 4", "Player 4", 3), "Player 4 rejoined as a new player");
        assert_eq!(takeover_notice("Player 4", "Player 4", 0), "Player 4 rejoined as a new player");
        assert_eq!(takeover_notice("  Player 4 ", "Player 4", 1), "Player 4 rejoined as a new player");
    }

    #[test]
    fn adjust_parked_money_routes_to_cash_when_granted_and_carry_when_ungranted() {
        let host = j(0, STEAM_HOST, "Rose");
        let mut s = SaveSession::new("Miami__FL", &host, cfg());
        assert_eq!(s.add_slot(3, &j(3, STEAM_P4, "ZAR-P4"), 3), Some(3));
        // Ungranted (stage-start continue, live4 run 2): carry waits for P4.
        assert_eq!(s.park(3, 0.0, 4852.13, 0, false), Some(3));
        assert_eq!(s.adjust_parked_money(3, 34.20), Some((0.0, 4886.33, false)));
        let r_un = parked_restore(&s.parked[&3], 4, 4, false, &|_| 0.0);
        assert_eq!(r_un.gmoney, None);
        assert!((r_un.where_carry - 4886.33).abs() < 1e-6);
        // Reversing (deleting the zone) brings carry right back.
        let (c, k, g) = s.adjust_parked_money(3, -34.20).unwrap();
        assert_eq!((c, g), (0.0, false));
        assert!((k - 4852.13).abs() < 1e-6);

        // Granted (mid-planning board save / mid-stage leave): cash waits for P4.
        assert_eq!(s.add_slot(2, &j(2, STEAM_P3, "ZAR-P3"), 2), Some(2));
        assert_eq!(s.park(2, 4340.93, 0.0, 4, true), Some(2));
        let (c2, k2, g2) = s.adjust_parked_money(2, 34.20).unwrap();
        assert!((c2 - 4375.13).abs() < 1e-6);
        assert_eq!((k2, g2), (0.0, true));
        let r_gr = parked_restore(&s.parked[&2], 4, 4, false, &|_| 0.0);
        assert!((r_gr.gmoney.unwrap() - 4375.13).abs() < 1e-6);
        assert_eq!(r_gr.where_carry, 0.0);

        // Non-parked slot returns None.
        assert_eq!(s.adjust_parked_money(1, 10.0), None);
    }

    #[test]
    fn t88_bad_slot_in_ini_or_book_isolates_to_that_slot_and_never_parks_host() {
        // Reproduce live test 3b: stage-start 4P continue where slot 2 (P3) is edited in .coop.ini
        // to carry = -250.0, carry = nan, or cash = carry = 1e308, plus an untouched valid book.
        let p = ProgressText {
            resume_stage: Some(3),
            resume_money: 5399.90,
            board_money: 0.0,
            resume_board: false,
            board_and_carry: vec![],
            coop: Some(CoopBlock {
                played: 1,
                carry: 16114.73,
                gmoney: 0.0,
                host_cash: 0.0,
                lines: vec![
                    "p garrison = 14019.649 9889.729 1".into(),
                    "p garrison = 13598.103 9890.472 1".into(),
                    "p garrison = 13707.162 9996.553 1".into(),
                ],
            }),
        };
        let mut base_book = CoopBook {
            campaign_key: "Miami__FL".into(),
            stage: 3,
            resume_kind: ResumeKind::Start,
            fingerprint: progress_fingerprint(&p),
            money_players: 4,
            slots: vec![
                rec(0, STEAM_HOST, 0.0, 5399.90, &[]),
                rec(1, STEAM_P2, 0.0, 5637.30, &["p garrison = 14019.649 9889.729 1"]),
                rec(2, STEAM_P3, 0.0, 5625.30, &["p garrison = 13598.103 9890.472 1"]),
                rec(3, STEAM_P4, 0.0, 4852.13, &["p garrison = 13707.162 9996.553 1"]),
            ],
            group_lines: vec![],
            invalid_slots: vec![],
        };
        for s in &mut base_book.slots {
            s.granted = false;
        }
        let valid_ini = coop_book::to_ini(&base_book);
        let joiners_4p = || {
            vec![
                j(0, STEAM_HOST, "ZAR-P1"),
                j(1, STEAM_P2, "ZAR-P2"),
                j(2, STEAM_P3, "ZAR-P3"),
                j(3, STEAM_P4, "ZAR-P4"),
            ]
        };

        // 0) Valid book: unchanged, all 4 slots load normally with zero failures.
        let parsed_ok = coop_book::from_ini(&valid_ini).unwrap();
        let plan_ok = plan_load(input(&p, Some(parsed_ok), joiners_4p(), AbsentMoneyMode::Wait));
        assert_eq!(plan_ok.session.source, Source::Sidecar);
        assert!(plan_ok.failed.is_empty());
        assert!(plan_ok.invalid_absent.is_empty());
        assert!(plan_ok.session.parked.is_empty());
        let r_ok: BTreeMap<u8, GuestRestore> = plan_ok.restore.iter().cloned().collect();
        assert_eq!(r_ok[&1], GuestRestore { gmoney: None, where_carry: 5637.30 });
        assert_eq!(r_ok[&2], GuestRestore { gmoney: None, where_carry: 5625.30 });
        assert_eq!(r_ok[&3], GuestRestore { gmoney: None, where_carry: 4852.13 });
        assert!(!plan_ok.saved_lines.iter().any(|(k, _)| *k == GROUP));

        // 1) carry = nan, 2) cash = carry = 1e308 on slot 2 (carry = -250.0 is valid money now:
        //    `t88_negative_restored_carry_is_charged_not_dropped`):
        for (label, replacement) in [
            ("nan carry", "cash = 0.0\ncarry = nan\n"),
            ("huge 1e308", "cash = 1e308\ncarry = 1e308\n"),
        ] {
            let edited_ini = valid_ini.replacen("cash = 0.0\ncarry = 5625.3\n", replacement, 1);
            let parsed = coop_book::from_ini(&edited_ini)
                .unwrap_or_else(|e| panic!("{label}: from_ini must not fail the whole book: {e}"));
            let plan = plan_load(input(&p, Some(parsed), joiners_4p(), AbsentMoneyMode::Wait));
            assert_eq!(plan.session.source, Source::Sidecar, "{label}: must keep Sidecar, not Group");
            assert_eq!(plan.failed, vec![2], "{label}: ONLY session 2 (P3) must fail");
            assert!(plan.invalid_absent.is_empty(), "{label}");
            assert!(plan.log.iter().any(|l| l.contains("INVARIANT FAIL") && l.contains("slot 2")), "{label}: {:?}", plan.log);
            // Host is never parked or fresh; P2 and P4 keep their slots & carry; P3 starts fresh.
            assert_eq!(plan.session.slot_of(0), Some(0), "{label}");
            assert_eq!(plan.session.slot_of(1), Some(1), "{label}");
            assert_eq!(plan.session.slot_of(3), Some(3), "{label}");
            assert!(plan.session.parked.is_empty(), "{label}: nobody (especially host) should be parked");
            let r: BTreeMap<u8, GuestRestore> = plan.restore.iter().cloned().collect();
            assert_eq!(r[&1], GuestRestore { gmoney: None, where_carry: 5637.30 }, "{label}");
            assert_eq!(r[&2], GuestRestore { gmoney: None, where_carry: 0.0 }, "{label}: P3 starts fresh");
            assert_eq!(r[&3], GuestRestore { gmoney: None, where_carry: 4852.13 }, "{label}");
            // Slot 2's build moved to GROUP (never lost); slots 1 & 3 kept their own builds.
            assert!(
                plan.saved_lines.iter().any(|(k, ls)| *k == GROUP && ls == &vec!["p garrison = 13598.103 9890.472 1".to_string()]),
                "{label}: {:?}",
                plan.saved_lines
            );
            assert!(plan.saved_lines.iter().any(|(k, ls)| *k == 1 && ls.len() == 1), "{label}");
            assert!(plan.saved_lines.iter().any(|(k, ls)| *k == 3 && ls.len() == 1), "{label}");
        }

        // 4) With an absent valid slot (P4 away) and unknown_players = TakeOver, invalid-slot P3
        //    MUST start fresh rather than taking over P4's slot 3!
        let mut in_mem = base_book.clone();
        in_mem.slots[2].cash = 1e308;
        in_mem.slots[2].carry = 1e308;
        let plan_3p = plan_load(
            input(&p, Some(in_mem), vec![j(0, STEAM_HOST, "ZAR-P1"), j(1, STEAM_P2, "ZAR-P2"), j(2, STEAM_P3, "ZAR-P3")], AbsentMoneyMode::Wait),
        );
        assert_eq!(plan_3p.failed, vec![2]);
        assert!(plan_3p.takeovers.is_empty(), "P3 must not take over absent P4's slot");
        assert_eq!(plan_3p.session.slot_of(0), Some(0));
        assert_eq!(plan_3p.session.slot_of(1), Some(1));
        assert!(plan_3p.session.parked.contains_key(&3));
        assert!(!plan_3p.session.parked.contains_key(&0));
        let r3p: BTreeMap<u8, GuestRestore> = plan_3p.restore.iter().cloned().collect();
        assert_eq!(r3p[&2], GuestRestore { gmoney: None, where_carry: 0.0 });

        // 5) When the invalid slot's player (P3) is absent, slot 2's builds still move to GROUP,
        //    host gets an absent-invalid notice label, and slot 2 is never parked with corrupt cash.
        let mut absent_bad = base_book.clone();
        absent_bad.slots[2].carry = f64::NAN;
        let plan_abs = plan_load(
            input(&p, Some(absent_bad), vec![j(0, STEAM_HOST, "ZAR-P1"), j(1, STEAM_P2, "ZAR-P2"), j(2, STEAM_P4, "ZAR-P4")], AbsentMoneyMode::Wait),
        );
        assert!(plan_abs.failed.is_empty());
        assert_eq!(plan_abs.invalid_absent, vec!["P3".to_string()]);
        assert!(plan_abs.session.parked.is_empty());
        assert!(plan_abs.saved_lines.iter().any(|(k, ls)| *k == GROUP && ls.len() == 1));

        // 5b) An absent slot with a small negative carry is parked as is (its debt waits for it).
        let mut absent_neg = base_book.clone();
        absent_neg.slots[2].carry = -250.0;
        let plan_neg = plan_load(
            input(&p, Some(absent_neg), vec![j(0, STEAM_HOST, "ZAR-P1"), j(1, STEAM_P2, "ZAR-P2"), j(2, STEAM_P4, "ZAR-P4")], AbsentMoneyMode::Wait),
        );
        assert!(plan_neg.failed.is_empty());
        assert!(plan_neg.invalid_absent.is_empty());
        assert_eq!(plan_neg.session.parked[&2].carry, -250.0);
        assert!(!plan_neg.saved_lines.iter().any(|(k, _)| *k == GROUP));

        // 6) Even if slot 0 (host) itself is corrupt, the host keeps slot 0, is never parked, and
        //    valid guests still load normally.
        let mut bad_host = base_book;
        bad_host.slots[0].carry = f64::NAN;
        let plan_h = plan_load(input(&p, Some(bad_host), joiners_4p(), AbsentMoneyMode::Wait));
        assert_eq!(plan_h.failed, vec![0]);
        assert_eq!(plan_h.session.slot_of(0), Some(0));
        assert!(plan_h.session.parked.is_empty());
        let rh: BTreeMap<u8, GuestRestore> = plan_h.restore.iter().cloned().collect();
        assert_eq!(rh[&1].where_carry, 5637.30);
        assert_eq!(rh[&2].where_carry, 5625.30);
        assert_eq!(rh[&3].where_carry, 4852.13);
    }

    /// The stage-start 4P book of live test 3b (v0.1.6): P3 (slot 2) holds `carry` on its own.
    fn live_3b_start(p3_carry: f64) -> (ProgressText, CoopBook) {
        let p = ProgressText {
            resume_stage: Some(3),
            resume_money: 5399.90,
            board_money: 0.0,
            resume_board: false,
            board_and_carry: vec![],
            coop: Some(CoopBlock { played: 1, carry: 16114.73, gmoney: 0.0, host_cash: 0.0, lines: vec![] }),
        };
        let mut book = CoopBook {
            campaign_key: "Miami__FL".into(),
            stage: 3,
            resume_kind: ResumeKind::Start,
            fingerprint: progress_fingerprint(&p),
            money_players: 4,
            slots: vec![
                rec(0, STEAM_HOST, 0.0, 5399.90, &[]),
                rec(1, STEAM_P2, 0.0, 5637.30, &["p garrison = 14019.649 9889.729 1"]),
                rec(2, STEAM_P3, 0.0, p3_carry, &["p garrison = 13598.103 9890.472 1"]),
                rec(3, STEAM_P4, 0.0, 4852.13, &["p garrison = 13707.162 9996.553 1"]),
            ],
            group_lines: vec![],
            invalid_slots: vec![],
        };
        for s in &mut book.slots {
            s.granted = false;
        }
        (p, book)
    }

    /// What a guest's game ends up with on a stage-start continue: its own stage grant, plus the
    /// carry its WHERE says as vanilla's WHERE handler keeps it (`0 < c` or 0), plus the
    /// `CASH_ADJUST` the host sends for its carry debt once it has reported this stage's cash.
    fn guest_cash_after_start_continue(s: &SaveSession, pid: u8, grant: f64) -> f64 {
        let w = s.where_carry[pid as usize].map_or(0.0, f64::from);
        let kept = if w > 0.0 { w } else { 0.0 };
        let adjust = carry_debt_due(s.carry_debt[pid as usize], Some(3), 3, false).map_or(0.0, f64::from);
        grant + kept + adjust
    }

    #[test]
    fn t88_negative_restored_carry_is_charged_not_dropped() {
        // Live test 3b: slot 2 `carry = -250.0` gave P3 4549.50 (the grant alone): WHERE carried
        // -250, vanilla's guest kept 0 (`0 < c` check), and 250 was created. Now the -250 is a debt
        // charged by CASH_ADJUST and the team total is exact.
        const GRANT: f64 = 4549.50;
        let (p, book) = live_3b_start(-250.0);
        let parsed = coop_book::from_ini(&coop_book::to_ini(&book)).expect("a -250 carry loads");
        assert!(parsed.invalid_slots.is_empty());
        let joiners = vec![j(0, STEAM_HOST, "ZAR-P1"), j(1, STEAM_P2, "ZAR-P2"), j(2, STEAM_P3, "ZAR-P3"), j(3, STEAM_P4, "ZAR-P4")];
        let plan = plan_load(input(&p, Some(parsed), joiners, AbsentMoneyMode::Wait));
        assert!(plan.failed.is_empty(), "{:?}", plan.log);
        assert!(!plan.log.iter().any(|l| l.contains("INVARIANT FAIL")), "{:?}", plan.log);
        assert_eq!(plan.session.slot_of(2), Some(2), "P3 keeps its own slot");
        let r: BTreeMap<u8, GuestRestore> = plan.restore.iter().cloned().collect();
        assert_eq!(r[&2], GuestRestore { gmoney: None, where_carry: -250.0 });
        // WHERE says 0 for P3 (never a negative value the guest would drop); the -250 waits as a debt.
        assert_eq!(plan.session.where_carry[2], Some(0.0));
        assert_eq!(plan.session.carry_debt[2], -250.0);
        assert_eq!(plan.session.where_carry[1], Some(5637.30));
        assert_eq!(plan.session.carry_debt[1], 0.0);
        assert!(plan.log.iter().any(|l| l.contains("session=2") && l.contains("-250.00") && l.contains("CASH_ADJUST")));
        // The debt is charged only once the guest has reported this stage's cash, not while its
        // join is held, and not for a report from another stage.
        assert_eq!(carry_debt_due(-250.0, None, 3, false), None);
        assert_eq!(carry_debt_due(-250.0, Some(2), 3, false), None);
        assert_eq!(carry_debt_due(-250.0, Some(3), 3, true), None);
        assert_eq!(carry_debt_due(-250.0, Some(3), 3, false), Some(-250.0));
        assert_eq!(carry_debt_due(0.0, Some(3), 3, false), None);
        // P3: 4549.50 - 250 = 4299.50; every guest gets grant + its own carry, so the guests'
        // total is 3 grants + the record's guest carry, to the cent.
        let p3 = guest_cash_after_start_continue(&plan.session, 2, GRANT);
        assert!((p3 - 4299.50).abs() < 1e-3, "P3 got {p3}");
        let guests: f64 = (1..=3).map(|pid| guest_cash_after_start_continue(&plan.session, pid, GRANT)).sum();
        let record_guest_carry: f64 = book.slots.iter().filter(|s| s.slot != HOST_SLOT).map(|s| s.carry).sum();
        assert!((guests - (3.0 * GRANT + record_guest_carry)).abs() < 1e-2, "guests {guests} vs {}", 3.0 * GRANT + record_guest_carry);
        // Before this fix the guest kept the grant alone: 250 created.
        assert!((GRANT + 0.0 - p3 - 250.0).abs() < 1e-3);
        // If P3 leaves before the debt is charged, the debt goes back into its parked carry.
        let mut s = plan.session.clone();
        assert_eq!(s.park(2, 0.0, 0.0, 4, false), Some(2));
        assert_eq!(s.parked[&2].carry, -250.0);
        assert_eq!(s.carry_debt[2], 0.0);
        assert_eq!(s.where_carry[2], None);
    }

    #[test]
    fn negative_parked_balance_round_trips_through_save_and_reload() {
        // An away P4 with 0 carry is charged 34.20 by a reprice (`adjust_parked_money`, ungranted:
        // carry), the host saves, then continues with P4 away and later back.
        let (p, mut book) = live_3b_start(5625.30);
        book.slots[3].carry = 0.0;
        let joiners_3p = || vec![j(0, STEAM_HOST, "ZAR-P1"), j(1, STEAM_P2, "ZAR-P2"), j(2, STEAM_P3, "ZAR-P3")];
        let first = plan_load(input(&p, Some(book.clone()), joiners_3p(), AbsentMoneyMode::Wait));
        let mut s = first.session;
        assert_eq!(s.adjust_parked_money(3, -34.2), Some((0.0, -34.2, false)));
        // The save writes the parked slot as is (save_hooks `record_snapshot`).
        let saved = build_save_book(
            "Miami__FL",
            3,
            ResumeKind::Start,
            4,
            s.book
                .slots
                .iter()
                .map(|r| {
                    let pk = s.parked.get(&r.slot);
                    LiveSlot {
                        slot: r.slot,
                        ids: r.ids.clone(),
                        name: r.name.clone(),
                        color: r.color,
                        cash: pk.map_or(r.cash, |p| p.cash),
                        carry: pk.map_or(r.carry, |p| p.carry),
                        granted: false,
                        lines: r.lines.clone(),
                    }
                })
                .collect(),
            vec![],
            7,
        );
        let mut saved = saved;
        saved.fingerprint = progress_fingerprint(&p);
        let text = coop_book::to_ini(&saved);
        assert!(text.contains("carry = -34.2\n"), "{text}");
        let reloaded = coop_book::from_ini(&text).expect("a negative parked balance reloads");
        assert!(reloaded.invalid_slots.is_empty(), "{:?}", reloaded.invalid_slots);
        assert_eq!(reloaded.slot(3).unwrap().carry, -34.2);
        assert_eq!(reloaded.slot(3).unwrap().lines.len(), 1, "P4 keeps its builds");
        // Continue with P4 away: no INVARIANT FAIL, the slot is parked with its debt.
        let again = plan_load(input(&p, Some(reloaded.clone()), joiners_3p(), AbsentMoneyMode::Wait));
        assert!(again.failed.is_empty() && again.invalid_absent.is_empty(), "{:?}", again.log);
        assert!(!again.log.iter().any(|l| l.contains("INVARIANT FAIL")));
        assert_eq!(again.session.parked[&3].carry, -34.2);
        assert!(!again.saved_lines.iter().any(|(k, _)| *k == GROUP));
        // P4 back at the continue: keeps slot 3; WHERE says 0 and the -34.20 is charged.
        let mut joiners_4p = joiners_3p();
        joiners_4p.push(j(3, STEAM_P4, "ZAR-P4"));
        let back = plan_load(input(&p, Some(reloaded), joiners_4p, AbsentMoneyMode::Wait));
        assert!(back.failed.is_empty(), "{:?}", back.log);
        assert_eq!(back.session.slot_of(3), Some(3));
        assert_eq!(back.session.where_carry[3], Some(0.0));
        assert!((back.session.carry_debt[3] + 34.2).abs() < 1e-4);
        // P4 back later in the session instead (a join): the parked restore carries -34.20 and
        // the session turns it into a debt the same way.
        let terms = |_n: u32| 0.0;
        let r = parked_restore(&again.session.parked[&3], 4, 4, false, &terms);
        assert_eq!(r, GuestRestore { gmoney: None, where_carry: -34.2 });
        let d = plan_join_delivery(r, false, 0.0);
        let mut s2 = again.session.clone();
        s2.where_carry[3] = d.where_carry;
        assert_eq!(s2.settle_negative_where_carry(), vec![(3, f64::from(-34.2f32))]);
        assert_eq!(s2.where_carry[3], Some(0.0));
        // A held-over (deferred) join already pays it through CASH_ADJUST, negative included.
        assert_eq!(plan_join_delivery(r, true, 0.0).cash_adjust, Some(-34.2));
        // `split_where_carry` keeps positive values whole.
        assert_eq!(split_where_carry(5637.30), (5637.30, 0.0));
        assert_eq!(split_where_carry(-0.01), (0.0, -0.01));
    }

    #[test]
    fn t106_identical_lines_of_two_slots_round_trip_through_save_and_load() {
        use crate::plan::{parked_owner, OwnerBook};
        // P2 (slot 1, player 1) and away P4 (slot 3) each own a copy of the same zone; the host's
        // third copy is on the board only (host lines are never saved).
        let l = "p zone = 4 13719.676 10811.434 14181.428 10811.434 14181.428 10442.032 13719.676 10442.032 1 1 1 1".to_string();
        let g = "p garrison = 14019.649 9889.729 1".to_string();
        let mut owners = OwnerBook::default();
        owners.add(&l, 1);
        owners.add(&g, parked_owner(3));
        owners.add(&l, parked_owner(3));
        let owned = vec![l.clone(), g.clone(), l.clone()];
        let board = vec![l.clone(), g.clone(), l.clone(), l.clone()];
        let snap = partition_snapshot_lines(&owners, &owned, &board, &[1], &[3]);
        assert!(snap.extra_owned.is_empty() && snap.group.is_empty(), "{snap:?}");
        assert_eq!(snap.active.get(&1), Some(&vec![l.clone()]));
        assert_eq!(snap.parked.get(&3), Some(&vec![g.clone(), l.clone()]));
        assert_eq!(snap.total_guest_builds(), 3);
        let live = |slot: u8, id: PlayerId, lines: Vec<String>| LiveSlot {
            slot,
            ids: vec![id],
            name: format!("ZAR-P{}", slot + 1),
            color: [1, 2, 3],
            cash: 100.0,
            carry: 0.0,
            granted: true,
            lines,
        };
        let saved = build_save_book(
            "Miami__FL",
            3,
            ResumeKind::Board,
            3,
            vec![live(1, STEAM_P2, snap.active[&1].clone()), live(3, STEAM_P4, snap.parked[&3].clone())],
            snap.group.clone(),
            7,
        );
        let reloaded = coop_book::from_ini(&coop_book::to_ini(&saved)).expect("the record reloads");
        assert_eq!(reloaded.slot(1).unwrap().lines, vec![l.clone()]);
        assert_eq!(reloaded.slot(3).unwrap().lines, vec![g.clone(), l.clone()]);
        // The continue: vanilla's owned list holds both copies; each slot gets one (save_hooks
        // `apply_after_resume`: one book copy per owned line).
        let saved_lines: Vec<(u8, Vec<String>)> = reloaded.slots.iter().map(|s| (s.slot, s.lines.clone())).collect();
        let (keys, missing) = match_lines(&saved_lines, &owned);
        assert!(missing.is_empty(), "{missing:?}");
        let mut again = OwnerBook::default();
        for (line, key) in owned.iter().zip(&keys) {
            let owner = match key {
                Some(1) => 1,
                Some(s) => parked_owner(*s),
                None => panic!("every owned line has a slot"),
            };
            again.add(line, owner);
        }
        let mut copies = again.owners_of(&l).to_vec();
        copies.sort_unstable();
        assert_eq!(copies, vec![1, parked_owner(3)]);
        assert_eq!(again.owners_of(&g), &[parked_owner(3)]);
        let snap2 = partition_snapshot_lines(&again, &owned, &board, &[1], &[3]);
        assert_eq!((snap2.active, snap2.parked), (snap.active, snap.parked));
    }
}
