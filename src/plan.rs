//! Pure planning-sync helpers: the vanilla PLAN / PLAN_EDIT / START_BATTLE wire layouts, the
//! host's per-guest "planner" sidecar, the board-line owner book, and the plan-text rewrites
//! that give each guest its own view (T2-02..T2-05, T2-11, T2-16). No game memory is touched
//! here, so everything is unit-tested.
//!
//! Formats (seen live 2026-12-06, v0.45.1):
//! - PLAN / PLAN_EDIT / PLAN_WANT wire: `[0]` kind, `[1..5]` u32 a, `[5..9]` u32 b, `[9..13]` u32 key
//!   length, key, 1 flag byte, u32 text length, text. PLAN: a = plan_ver, b = ack, flag = "an edit
//!   was refused in this batch". PLAN_EDIT: a = the guest's edit seq.
//! - START_BATTLE wire: `[0]` 7, `[1..9]` u64, `[9..13]` u32 text length, text.
//! - Plan text (host -> guest): `money = <f32 bits as u32>`, 19 `item = id n`, the board: host lines
//!   plain, guest lines `g <line without "p ">` when the host's owned list (0x7341a8) holds them,
//!   other guest-side lines `p ...`; then `gmoney`, `refused = seq` lines, `gift`, `rgift`, `gtook`,
//!   `reprice` (all money values are f32 bits printed as u32).
//! - Edit text (guest -> host): `money = ..`, 19 `item = ..`, diff lines `- <line>` / `+ <line>`
//!   (guest-side lines start with `p `), then `gift/rgift/gtook/rtook` and `owed = ..`.
//! - START text: the plan text built for the host's own board, then 19 `gitem = id n`, `gmoney = ..`.

use std::collections::{HashMap, HashSet};

/// Player id the owner book uses for lines whose builder left the session: nobody may edit them.
pub const ORPHAN: u8 = 0xFF;

/// Owner of the shared guest group's lines (a co-op save continued without its per-player record,
/// option B): every guest sees them as its own (`g `), so any guest may edit them and a sale
/// refunds the seller, as in vanilla 2P.
pub const GROUP: u8 = 0xFD;

/// Owners `PARKED_BASE + slot` (slot 0..=7 of the co-op save): the builds of a saved player who is
/// not here. Locked for everyone like `ORPHAN`, but kept apart per slot so they go back to that
/// player when they join again (`coop_save`). No join or leave can orphan them.
pub const PARKED_BASE: u8 = 0xF0;

/// The owner value of a parked save slot's builds.
pub fn parked_owner(slot: u8) -> u8 {
    PARKED_BASE + (slot & 7)
}

/// The save slot of a parked owner value (None for any other owner).
pub fn parked_slot(owner: u8) -> Option<u8> {
    (PARKED_BASE..PARKED_BASE + 8).contains(&owner).then(|| owner - PARKED_BASE)
}

/// A guest in the session (1..8), not the host, a parked slot, the group or nobody.
pub fn is_guest_owner(owner: u8) -> bool {
    (1..crate::config::MAX_SUPPORTED_PLAYERS as u8).contains(&owner)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanMsg {
    pub kind: u8,
    pub a: u32,
    pub b: u32,
    pub key: Vec<u8>,
    pub flag: u8,
    pub text: Vec<u8>,
}

impl PlanMsg {
    pub fn decode(p: &[u8]) -> Option<Self> {
        if p.len() < 13 {
            return None;
        }
        let kind = p[0];
        let a = u32::from_le_bytes(p[1..5].try_into().ok()?);
        let b = u32::from_le_bytes(p[5..9].try_into().ok()?);
        let kl = u32::from_le_bytes(p[9..13].try_into().ok()?) as usize;
        if kl > 0x100000 || p.len() < 13 + kl + 5 {
            return None;
        }
        let key = p[13..13 + kl].to_vec();
        let flag = p[13 + kl];
        let tl = u32::from_le_bytes(p[14 + kl..18 + kl].try_into().ok()?) as usize;
        if tl > 0x100000 || p.len() < 18 + kl + tl {
            return None;
        }
        let text = p[18 + kl..18 + kl + tl].to_vec();
        Some(Self { kind, a, b, key, flag, text })
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(18 + self.key.len() + self.text.len());
        out.push(self.kind);
        out.extend_from_slice(&self.a.to_le_bytes());
        out.extend_from_slice(&self.b.to_le_bytes());
        out.extend_from_slice(&(self.key.len() as u32).to_le_bytes());
        out.extend_from_slice(&self.key);
        out.push(self.flag);
        out.extend_from_slice(&(self.text.len() as u32).to_le_bytes());
        out.extend_from_slice(&self.text);
        out
    }

    pub fn text_str(&self) -> String {
        String::from_utf8_lossy(&self.text).into_owned()
    }
}

/// START_BATTLE (0x07): `[1..9]` u64 (kept as is) and the battle text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartMsg {
    pub head: [u8; 8],
    pub text: Vec<u8>,
}

impl StartMsg {
    pub fn decode(p: &[u8]) -> Option<Self> {
        if p.len() < 13 || p[0] != 0x07 {
            return None;
        }
        let head: [u8; 8] = p[1..9].try_into().ok()?;
        let tl = u32::from_le_bytes(p[9..13].try_into().ok()?) as usize;
        if tl > 0x100000 || p.len() < 13 + tl {
            return None;
        }
        Some(Self { head, text: p[13..13 + tl].to_vec() })
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(13 + self.text.len());
        out.push(0x07);
        out.extend_from_slice(&self.head);
        out.extend_from_slice(&(self.text.len() as u32).to_le_bytes());
        out.extend_from_slice(&self.text);
        out
    }
}

/// Money values in plan/edit texts are f32 bit patterns printed as u32 (`money = 1153593344` = 1556).
pub fn money_to_text(v: f32) -> String {
    v.to_bits().to_string()
}

pub fn money_from_text(s: &str) -> Option<f32> {
    s.trim().parse::<u32>().ok().map(f32::from_bits)
}

/// `key = value` line -> value, when the line's key is exactly `key`.
fn value_of<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(key)?;
    rest.strip_prefix(" = ")
}

/// The part of a board line before ` = ` (e.g. `p zone`), used to pair a removed line with its
/// replacement.
pub fn line_kind(line: &str) -> &str {
    line.split(" = ").next().unwrap_or(line)
}

/// One-line printable form of a text for the debug log (newlines shown as ` | `).
pub fn oneline(text: &str) -> String {
    text.lines().collect::<Vec<_>>().join(" | ")
}

/// Host-side record of one guest's planning state: the values vanilla keeps in its single
/// "partner" slots (0x734120 ack, 0x734150 refused list, 0x7342e0 cash mirror, 0x734248 loadout
/// mirror, 0x7342f4.. gift/took, 0x73431c reprice, 0x734328 reprice ack), one copy per guest.
#[derive(Debug, Clone, PartialEq)]
pub struct PlannerSlot {
    pub ack: u32,
    /// Refused edit seqs, re-sent in every Plan until a PLAN_WANT or a stage reset clears them.
    pub refused: Vec<u32>,
    pub cash: f32,
    pub cash_known: bool,
    /// F13: wall-clock timestamp (ms, `transport::now_ms()`) when `cash` was last updated from an
    /// edit mirror or host-side mirror adjustment, so `guest_cash` can pick the newer of this
    /// mirror and the guest's `CASH_REPORT`.
    pub cash_at_ms: u64,
    pub loadout: [u8; crate::game::LOADOUT_BYTES],
    pub gift: f32,
    pub gtook: f32,
    pub partner_gtook: f32,
    pub rgift: f32,
    pub rgift_took: f32,
    pub reprice: f32,
    pub reprice_ack: f32,
    /// The cash this guest started the last battle with (its leftover once the battle is won).
    pub start_cash: Option<f32>,
    /// The cash a co-op save gave back to this guest (`coop_save`), sent as `gmoney` in its Plans
    /// until its first edit with money is processed (vanilla clears 0x7342ec there too). Not
    /// cleared by a stage reset: the coop tick can run one after a continue.
    pub restore_cash: Option<f32>,
    /// Settings hash from this guest's last READY (T2-08).
    pub settings_hash: Option<u64>,
    /// The guest's cash after its last accepted edit, when nothing else is known to have changed
    /// it since (no refused edit, rescale or stage reset): the base a shared-mode sale is valued on.
    pub sale_base: Option<f32>,
    /// `gtook` / `rtook` from the guest's last edit (cumulative gift / reprice taken), so money
    /// the guest took between two edits is not counted as a sale refund.
    pub seen_gtook: f32,
    pub seen_rtook: f32,
    /// The player count this guest's money is for, as of the last of its held-back messages the
    /// host processed (MONEY_FRAME; None = not said, taken as the host's own count). Kept across
    /// a stage reset: the guest's money stays in that count (review finding 2).
    pub money_n: Option<usize>,
    /// B-DUP: this guest's exact copies the host refused (`RefusedCopy`), remembered until the
    /// guest has applied a Plan that refuses them (its PLAN_APPLIED, `plan_applied`). Cleared by a
    /// stage reset and when it leaves (a new slot).
    pub dup_refused: Vec<RefusedCopy>,
    /// The highest PLAN_EDIT seq the host has received from this guest (`queue_edit`).
    pub last_edit_seq: u32,
    /// The highest PLAN_EDIT seq of this guest the host has judged (`preprocess_batch`).
    pub judged_seq: u32,
    /// This guest has sent PLAN_APPLIED (it runs a mod that does): its refused copies are
    /// forgotten on its reports only, never by `DUP_REFUSED_FALLBACK_MS`. Kept across a stage reset.
    pub reports_applied: bool,
    /// Plans sent to this guest since it joined (`plan_sent`). The guest counts the Plans its
    /// vanilla takes the same way; PLAN_APPLIED names one by this number. Not the Plan's version:
    /// vanilla sends a Plan again with the same version (the resend at 0x14039c4f0, a batch it was
    /// fed nothing of, such as one whose only edit B-DUP refused). Kept across a stage reset, as
    /// the guest's count is.
    pub plans_sent: u32,
}

/// B-DUP fallback: a refused copy (`RefusedCopy`) of a guest that has never sent PLAN_APPLIED is
/// forgotten this long after its last refusal (`PlannerSlot::forget_stale_dup`). Every guest of a
/// modded game runs a mod that reports each Plan it applies, so this is only for a guest on an
/// older mod version with the same protocol (the handshake checks the protocol, not the mod
/// version). A refusing Plan reaches a guest within a round trip; 10 s is far past that while
/// still short enough that a later legitimate edit of the line (an owed cut, a snap, a zone refund
/// taking a partner's gate) is not refused for long.
pub const DUP_REFUSED_FALLBACK_MS: u64 = 10_000;

impl Default for PlannerSlot {
    fn default() -> Self {
        Self {
            ack: 0,
            refused: Vec::new(),
            cash: 0.0,
            cash_known: false,
            cash_at_ms: 0,
            loadout: [0u8; crate::game::LOADOUT_BYTES],
            gift: 0.0,
            gtook: 0.0,
            partner_gtook: 0.0,
            rgift: 0.0,
            rgift_took: 0.0,
            reprice: 0.0,
            reprice_ack: 0.0,
            start_cash: None,
            restore_cash: None,
            settings_hash: None,
            sale_base: None,
            seen_gtook: 0.0,
            seen_rtook: 0.0,
            money_n: None,
            dup_refused: Vec::new(),
            last_edit_seq: 0,
            judged_seq: 0,
            reports_applied: false,
            plans_sent: 0,
        }
    }
}

impl PlannerSlot {
    /// What vanilla's stage reset (`sub_140398670`) zeroes in its single partner slots, plus the
    /// gift it keeps. Vanilla zeroes the guest's `gtook` but not the host's `gift`, so after a retry
    /// the guest takes the whole gift a second time (seen live: "took 358 ... balance 2099" after a
    /// retry, battle start 1741). A retry recomputes the money from the stage cash minus the
    /// guest's own builds ("Stage cash" is logged again after RETRY), so the refund of a build that
    /// is gone is already in it; a new stage starts new money. Nothing given before is still owed.
    pub fn stage_reset(&mut self) {
        self.cash_known = false;
        self.cash_at_ms = 0;
        // F1 / missed item (c): never keep a previous stage's battle-start cash across a reset.
        self.start_cash = None;
        self.gtook = 0.0;
        self.rgift_took = 0.0;
        self.reprice = 0.0;
        self.reprice_ack = 0.0;
        self.refused.clear();
        self.gift = 0.0;
        self.rgift = 0.0;
        self.partner_gtook = 0.0;
        self.sale_base = None;
        self.seen_gtook = 0.0;
        self.seen_rtook = 0.0;
        // Every board is sent again after a reset and vanilla's edit seqs start again (the guest's
        // 0x14073411c is zeroed there too): no guest still sees a refused copy.
        self.dup_refused.clear();
        self.last_edit_seq = 0;
        self.judged_seq = 0;
    }

    /// The host received PLAN_EDIT `seq` from this guest.
    pub fn note_edit_seq(&mut self, seq: u32) {
        self.last_edit_seq = self.last_edit_seq.max(seq);
    }

    /// After one of this guest's batches: `memory` = its refused copies as the batch left them
    /// (`DupGuard::into_memory`), `judged` = the highest edit seq of the batch. A copy refused in
    /// the batch (`at_ms` 0) is stamped `now_ms`.
    pub fn remember_dup(&mut self, memory: Vec<RefusedCopy>, judged: Option<u32>, now_ms: u64) {
        self.dup_refused = memory;
        for r in self.dup_refused.iter_mut().filter(|r| r.at_ms == 0) {
            r.at_ms = now_ms.max(1);
        }
        if let Some(j) = judged {
            self.judged_seq = self.judged_seq.max(j);
        }
        self.prune_dup();
    }

    /// The host sent this guest a Plan (`host_send_plan`, `plan_for_new_guest`); returns its
    /// number (`plans_sent`). It is built from the host's board after every refusal so far, so it
    /// shows none of the refused copies: those not tied to a Plan yet are tied to this one.
    pub fn plan_sent(&mut self) -> u32 {
        self.plans_sent = self.plans_sent.wrapping_add(1);
        let no = self.plans_sent;
        for r in self.dup_refused.iter_mut().filter(|r| r.plan_no.is_none()) {
            r.plan_no = Some(no);
        }
        no
    }

    /// The guest's PLAN_APPLIED: vanilla applied its Plan number `plan_no` (`plans_sent`) when its
    /// own edit seq was `edit_seq`. Every copy tied to that Plan or an earlier one is off its board
    /// from then on: its edits after `edit_seq` were made without it (`RefusedCopy::until_seq`).
    /// Returns how many refused copies were forgotten.
    pub fn plan_applied(&mut self, plan_no: u32, edit_seq: u32) -> usize {
        self.reports_applied = true;
        for r in self.dup_refused.iter_mut().filter(|r| r.plan_no.is_some_and(|n| n <= plan_no)) {
            r.until_seq = Some(r.until_seq.map_or(edit_seq, |u| u.min(edit_seq)));
        }
        self.prune_dup()
    }

    /// The guest asked for the whole plan (PLAN_WANT). Vanilla's guest sends it instead of its
    /// edits while 0x140734578 is clear (`sub_1403a5930`: the check at 0x1403a5975, kind 0xf at
    /// 0x1403a59d5), and the coop tick then applies the next Plan as it comes, whatever its ack
    /// (0x14039941e): every edit it sends after the one the host has last received is made on
    /// that Plan's board.
    pub fn plan_wanted(&mut self) -> usize {
        let seq = self.last_edit_seq;
        for r in &mut self.dup_refused {
            r.until_seq = Some(r.until_seq.map_or(seq, |u| u.min(seq)));
        }
        self.prune_dup()
    }

    /// Forget the refused copies whose window has closed: every edit up to `until_seq` has been
    /// judged. Returns how many were forgotten.
    fn prune_dup(&mut self) -> usize {
        let (n, judged) = (self.dup_refused.len(), self.judged_seq);
        self.dup_refused.retain(|r| !r.until_seq.is_some_and(|u| u <= judged));
        n - self.dup_refused.len()
    }

    /// Fallback for a guest that has never sent PLAN_APPLIED: forget refused copies older than
    /// `DUP_REFUSED_FALLBACK_MS`. Returns how many were forgotten.
    pub fn forget_stale_dup(&mut self, now_ms: u64) -> usize {
        if self.reports_applied || self.dup_refused.is_empty() {
            return 0;
        }
        let n = self.dup_refused.len();
        self.dup_refused.retain(|r| now_ms.saturating_sub(r.at_ms) < DUP_REFUSED_FALLBACK_MS);
        n - self.dup_refused.len()
    }

    pub fn add_refused(&mut self, seqs: &[u32]) {
        for &s in seqs {
            if !self.refused.contains(&s) {
                self.refused.push(s);
            }
        }
    }
}

/// What one guest's copy of a Plan carries for that guest only.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RecipientVals {
    pub ack: u32,
    pub refused: Vec<u32>,
    /// This Plan answers a batch of this guest's edits in which one was refused.
    pub batch_refused: bool,
    pub gift: f32,
    pub rgift: f32,
    pub gtook: f32,
    pub reprice: f32,
    /// This guest's own `gmoney` (a co-op save restore). None drops vanilla's `gmoney`: after a
    /// modded save it is the sum of every guest's cash, which no single guest may get.
    pub restore_cash: Option<f32>,
}

impl RecipientVals {
    pub fn from_slot(s: &PlannerSlot) -> Self {
        Self {
            ack: s.ack,
            refused: s.refused.clone(),
            batch_refused: false,
            gift: s.gift,
            rgift: s.rgift,
            gtook: s.gtook,
            reprice: s.reprice,
            restore_cash: s.restore_cash,
        }
    }
}

/// Canonical `"p ..."` key for a board line (adds `"p "` to a carried plain line and converts a
/// Plan `"g ..."` line to `"p ..."`).
pub fn canonical_p_line(line: &str) -> String {
    let trimmed = line.trim_end_matches('\r');
    if let Some(rest) = trimmed.strip_prefix("g ") {
        format!("p {rest}")
    } else if trimmed.starts_with("p ") {
        trimmed.to_string()
    } else {
        format!("p {trimmed}")
    }
}

/// Extract every board build line from `LAST_BOARD` or Plan text in canonical `"p ..."` form.
pub fn board_lines_of_text(board: &str) -> Vec<String> {
    board
        .lines()
        .map(|l| l.trim_end_matches('\r'))
        .filter(|l| crate::players::is_board_line(l))
        .map(canonical_p_line)
        .collect()
}

/// Outcome of tracking a host planning tick against `OWNED_LINES` and `LAST_BOARD` (D-24).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostChange {
    /// Non-parked lines removed from `OWNED_LINES` with their previous owner.
    pub owned_removed: Vec<(String, Option<u8>)>,
    /// Parked lines that were sold or cut (lost area) with their parked owner.
    pub parked_removed: Vec<(String, u8)>,
    /// Parked lines that were upgraded or moved by the host: `(old_line, new_line, parked_owner)`.
    pub parked_updated: Vec<(String, String, u8)>,
    /// True when the board lines (or owned list) changed during this tick.
    pub board_changed: bool,
}

/// How many times `line` is in `list`.
pub fn count_of(list: &[String], line: &str) -> usize {
    list.iter().filter(|l| l.as_str() == line).count()
}

/// The copies of `a` that `b` does not hold, counting identical lines (`[L, L] - [L] = [L]`), in
/// `a`'s order. Without identical lines this is `a` minus every line of `b`.
pub fn multiset_minus<'a>(a: &'a [String], b: &[String]) -> Vec<&'a String> {
    let mut left: HashMap<&str, usize> = HashMap::new();
    for l in b {
        *left.entry(l.as_str()).or_insert(0) += 1;
    }
    a.iter()
        .filter(|l| match left.get_mut(l.as_str()) {
            Some(n) if *n > 0 => {
                *n -= 1;
                false
            }
            _ => true,
        })
        .collect()
}

/// Numbers the copies of identical board lines while a board is walked in order (T-106): `next`
/// gives 0 for the first copy of a line (compared as `canonical_p_line`), 1 for the second, ...
#[derive(Debug, Default)]
pub struct CopyIndex(HashMap<String, usize>);

impl CopyIndex {
    pub fn next(&mut self, line: &str) -> usize {
        let n = self.0.entry(canonical_p_line(line)).or_insert(0);
        let k = *n;
        *n += 1;
        k
    }
}

/// Host: which player built each guest-side board line (keyed by the owned-list text, `p ...`).
///
/// Identical lines are counted (T-106): a host zone snapped exactly onto a guest's zone gives two
/// identical board lines, and two guests can do the same. The book holds one builder per copy,
/// oldest first. The rule for which board copy is whose:
/// - the book's copies of a text are the FIRST copies of that text on the board, in book order;
///   any further identical copy is the host's own (host lines never enter the owned list, so never
///   the book);
/// - a removal by a player who owns a copy takes that player's copy (`removal_owners`). Vanilla's
///   refund edit (`- p <line>`) removes the first matching board copy, so a guest's refund removes
///   the copy that was shown as theirs, and the copies left keep their builders;
/// - when the host deletes one copy (the board loses a copy, the owned list does not), the book's
///   copies stay as long as the board still holds them: the host's copy is the one that went.
#[derive(Debug, Clone, Default)]
pub struct OwnerBook {
    /// Builder of each copy of a line, oldest first. Never holds an empty list.
    map: HashMap<String, Vec<u8>>,
    /// Lines whose ownership is tracked against `LAST_BOARD` even if vanilla dropped them from
    /// `OWNED_LINES` (e.g. a parked build upgraded or moved by the host under D-24). Protected
    /// from `OWNED_LINES`-only pruning in `apply_change` until removed from `LAST_BOARD`.
    board_tracked: HashSet<String>,
}

impl OwnerBook {
    /// The builder of the first copy of `line`.
    pub fn get(&self, line: &str) -> Option<u8> {
        self.map.get(line).and_then(|v| v.first().copied())
    }

    /// The builder of copy `k` (0 = the first) of `line`; None past the book's copies.
    pub fn nth(&self, line: &str, k: usize) -> Option<u8> {
        self.map.get(line).and_then(|v| v.get(k).copied())
    }

    /// How many copies of `line` the book holds.
    pub fn count(&self, line: &str) -> usize {
        self.map.get(line).map_or(0, Vec::len)
    }

    /// The builder of every copy of `line`, oldest first.
    pub fn owners_of(&self, line: &str) -> &[u8] {
        self.map.get(line).map_or(&[], Vec::as_slice)
    }

    /// `line` is `pid`'s, one copy (any other copies are dropped).
    pub fn set(&mut self, line: &str, pid: u8) {
        self.map.insert(line.to_string(), vec![pid]);
    }

    /// One more copy of `line`, built by `pid`.
    pub fn add(&mut self, line: &str, pid: u8) {
        self.map.entry(line.to_string()).or_default().push(pid);
    }

    /// Drop every copy of `line`; returns the first copy's builder.
    pub fn remove(&mut self, line: &str) -> Option<u8> {
        self.board_tracked.remove(line);
        self.map.remove(line).and_then(|v| v.first().copied())
    }

    /// Drop one copy of `line` built by `owner` (the first such copy). `board_tracked` is cleared
    /// once no copy is left.
    fn remove_copy(&mut self, line: &str, owner: u8) {
        if let Some(v) = self.map.get_mut(line)
            && let Some(i) = v.iter().position(|&o| o == owner)
        {
            v.remove(i);
            if v.is_empty() {
                self.map.remove(line);
            }
        }
        if !self.map.contains_key(line) {
            self.board_tracked.remove(line);
        }
    }

    /// The builder of each copy that `removed` takes away when `actor` removes those lines, in
    /// order (None: the book holds no copy left): `actor`'s own copy when it has one (a guest's
    /// refund removes its own copy), else a group copy (every guest's `g `, before another
    /// player's private copy: Gemini review of v0.1.8 finding 7), else the first copy that is not
    /// away (an away copy is `p ` to everyone and the host's lists leave it out), else the first.
    pub fn removal_owners<S: AsRef<str>>(&self, removed: &[S], actor: u8) -> Vec<Option<u8>> {
        let mut left: HashMap<&str, Vec<u8>> = HashMap::new();
        removed
            .iter()
            .map(|l| {
                let l = l.as_ref();
                let v = left.entry(l).or_insert_with(|| self.owners_of(l).to_vec());
                if v.is_empty() {
                    return None;
                }
                let i = v
                    .iter()
                    .position(|&o| o == actor)
                    .or_else(|| v.iter().position(|&o| o == GROUP))
                    .or_else(|| v.iter().position(|&o| parked_slot(o).is_none()))
                    .unwrap_or(0);
                Some(v.remove(i))
            })
            .collect()
    }

    /// Take the copies `removed` (by `actor`) takes away out of the book, as `removal_owners` picks
    /// them: a batch's later edits see the earlier ones (Gemini review of v0.1.8 finding 6).
    pub fn take_removals<S: AsRef<str>>(&mut self, removed: &[S], actor: u8) {
        for (l, o) in removed.iter().zip(self.removal_owners(removed, actor)) {
            if let Some(o) = o {
                self.remove_copy(l.as_ref(), o);
            }
        }
    }

    /// Copies in the book (identical lines counted).
    pub fn len(&self) -> usize {
        self.map.values().map(Vec::len).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub fn clear(&mut self) {
        self.map.clear();
        self.board_tracked.clear();
    }

    /// True if any entry in the book currently belongs to a parked (away) save slot.
    pub fn has_parked(&self) -> bool {
        self.map.values().flatten().any(|&o| parked_slot(o).is_some())
    }

    /// True if any line is tracked against `LAST_BOARD` independently of vanilla's `OWNED_LINES`
    /// (e.g. a D-24 host-upgraded/moved away build, before or after its owner rejoins).
    pub fn has_board_tracked(&self) -> bool {
        !self.board_tracked.is_empty()
    }

    /// Effective `before` list for `finish_batch`: includes any `board_tracked` line listed in
    /// `b_removes` that is missing from `b_before` (vanilla dropped it from `OWNED_LINES` on an
    /// earlier host upgrade/move) and has now left `board_now`, so `apply_change` sees the removal
    /// and can preserve ownership on cuts/upgrades in shared mode.
    pub fn batch_effective_before(
        &self,
        b_before: &[String],
        b_removes: &[String],
        board_now: &[String],
    ) -> Vec<String> {
        let mut out = b_before.to_vec();
        if self.board_tracked.is_empty() {
            return out;
        }
        for r in b_removes {
            let canon = canonical_p_line(r);
            if self.board_tracked.contains(&canon)
                && !out.contains(&canon)
                && (board_now.is_empty() || !board_now.contains(&canon))
            {
                out.push(canon);
            }
        }
        out
    }

    /// True when `line` is tracked against `LAST_BOARD` independently of `OWNED_LINES`.
    pub fn is_board_tracked(&self, line: &str) -> bool {
        self.board_tracked.contains(line)
    }

    /// Number of lines currently tracked against `LAST_BOARD` independently of `OWNED_LINES`.
    pub fn board_tracked_len(&self) -> usize {
        self.board_tracked.len()
    }

    /// Clear `board_tracked` for every line whose copies are all in vanilla's real `OWNED_LINES`
    /// (copies counted: Gemini review of v0.1.8, nit).
    pub fn clear_board_tracked_in(&mut self, owned: &[String]) {
        let map = &self.map;
        self.board_tracked.retain(|l| {
            let n = count_of(owned, l);
            n == 0 || n < map.get(l).map_or(0, Vec::len)
        });
    }

    /// Compute the full list to pass to vanilla's `sub_1403b9fa0` when syncing real `OWNED_LINES`
    /// (`0x7341a8`) with `self`: returns `Some((desired, added))` when at least one non-host line
    /// in `self` is live on `board_live` and missing from `owned_now`; returns `None` when
    /// `board_live` is empty or nothing is missing.
    pub fn desired_vanilla_owned_lines(
        &self,
        owned_now: &[String],
        board_live: &[String],
    ) -> Option<(Vec<String>, Vec<String>)> {
        if board_live.is_empty() {
            return None;
        }
        let mut added: Vec<String> = self.missing_copies(owned_now, |_| true, |l| count_of(board_live, l)).collect();
        if added.is_empty() {
            return None;
        }
        added.sort();
        let mut desired = Vec::with_capacity(owned_now.len() + added.len());
        desired.extend(owned_now.iter().cloned());
        desired.extend(added.iter().cloned());
        Some((desired, added))
    }

    /// Remove `board_tracked` entries that are no longer on `board` or in `owned`.
    /// Returns `true` if any entry was removed.
    pub fn prune_to_board(&mut self, owned: &[String], board: &[String]) -> bool {
        let before_tracked = self.board_tracked.len();
        let before_map = self.map.len();
        // Text-based (a line is kept with all its copies): the count is kept by `apply_change`.
        self.board_tracked.retain(|l| owned.contains(l) || board.contains(l));
        self.map
            .retain(|l, _| owned.contains(l) || (self.board_tracked.contains(l) && board.contains(l)));
        self.board_tracked.len() != before_tracked || self.map.len() != before_map
    }

    /// Compute the effective view of vanilla's `OWNED_LINES` for read-only host calls
    /// (`FN_PARTNER_INDEX`, `FN_TOUCH_GUARD`):
    /// - `keep[i]` is `false` for `owned_now[i]` only when `hide_parked` is true (planning under
    ///   `absent_builds = host_controls`) and that line belongs to a parked slot.
    /// - `extra` lists lines in `self` that belong to a non-host owner (including reassigned lines
    ///   returned to a rejoining guest, locked away builds, or away builds in battle), are NOT
    ///   already in `owned_now`, are not hidden by `hide_parked`, and are live on `board_live`
    ///   (or `board_tracked` if `board_live` is temporarily empty).
    pub fn effective_vanilla_owned_lines(
        &self,
        owned_now: &[String],
        board_live: &[String],
        hide_parked: bool,
    ) -> (Vec<bool>, Vec<String>) {
        // Copy k of an owned line is the book's copy k (T-106).
        let mut copies = CopyIndex::default();
        let keep: Vec<bool> = owned_now
            .iter()
            .map(|l| {
                let k = copies.next(l);
                !(hide_parked && self.nth(l, k).is_some_and(|o| parked_slot(o).is_some()))
            })
            .collect();
        // Missing from what is kept, not from the whole list: a hidden away copy 0 does not stand
        // in for the active copy 1 (Gemini review of v0.1.8 finding 5).
        let kept: Vec<String> = owned_now.iter().zip(&keep).filter(|(_, k)| **k).map(|(l, _)| l.clone()).collect();
        let mut extra: Vec<String> = self
            .missing_copies(&kept, |o| !(hide_parked && parked_slot(o).is_some()), |l| self.board_cap(board_live, l))
            .collect();
        extra.sort();
        (keep, extra)
    }

    /// How many copies of `l` the board can hold for `missing_copies`: its copies on `board_live`,
    /// or with no board read (`board_live` empty) any number of a `board_tracked` line.
    fn board_cap(&self, board_live: &[String], l: &str) -> usize {
        if board_live.is_empty() {
            if self.board_tracked.contains(l) { usize::MAX } else { 0 }
        } else {
            count_of(board_live, l)
        }
    }

    /// The book's non-host copies (those `want` accepts) that `owned_now` does not hold, counting
    /// identical lines, for lines `on_board` gives room for (the board's copies of the line, 0 for
    /// none): one item per missing copy, never more than the board holds (Gemini review of v0.1.8
    /// finding 2: a book with two copies of a line the board holds once made a phantom copy).
    fn missing_copies<'a>(
        &'a self,
        owned_now: &'a [String],
        want: impl Fn(u8) -> bool + 'a,
        on_board: impl Fn(&str) -> usize + 'a,
    ) -> impl Iterator<Item = String> + 'a {
        self.map.iter().flat_map(move |(l, v)| {
            let n = v.iter().filter(|&&o| o != HOST && want(o)).count();
            let missing = if n == 0 { 0 } else { n.min(on_board(l)).saturating_sub(count_of(owned_now, l)) };
            std::iter::repeat_n(l.clone(), missing)
        })
    }

    /// Extra lines in the owner book to include when vanilla builds a co-op snapshot
    /// (`detour_coop_snapshot`):
    /// - When `board_live` is non-empty (planning mode 2): any non-host line present on
    ///   `board_live` right now and missing from `owned_now`.
    /// - When `board_live` is empty (mode 0 stage-start save, mode 1 results-menu save, or
    ///   mid-battle mode 2 save — vanilla's `sub_140398670` clears `LAST_BOARD` at battle start
    ///   while keeping `OWNED_LINES` intact): any non-host `board_tracked` line missing from
    ///   `owned_now` (untracked stale entries are still omitted).
    pub fn snapshot_extra_owned(&self, owned_now: &[String], board_live: &[String]) -> Vec<String> {
        let mut extra: Vec<String> =
            self.missing_copies(owned_now, |_| true, |l| self.board_cap(board_live, l)).collect();
        extra.sort();
        extra
    }

    /// Every `(line, builder)` entry, one per copy (a line's copies oldest first), lines in no
    /// particular order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, u8)> + '_ {
        self.map.iter().flat_map(|(l, v)| v.iter().map(move |p| (l.as_str(), *p)))
    }

    /// A player left: their builds stay on the board but nobody may edit them.
    pub fn orphan_player(&mut self, pid: u8) -> usize {
        self.reassign(pid, ORPHAN)
    }

    /// Every line of `from` becomes `to`'s (a save slot parked or taken back). Returns how many.
    pub fn reassign(&mut self, from: u8, to: u8) -> usize {
        let mut n = 0;
        for o in self.map.values_mut().flatten() {
            if *o == from {
                *o = to;
                n += 1;
            }
        }
        n
    }

    /// Lines of `pid`, one per copy (for logs and tests).
    pub fn lines_of(&self, pid: u8) -> Vec<String> {
        let mut v: Vec<String> = self.iter().filter(|(_, p)| *p == pid).map(|(l, _)| l.to_string()).collect();
        v.sort();
        v
    }

    /// Record an owned-list change caused by `actor`'s edits (`before` -> `after`).
    /// A removed line of another player that is replaced by a similar new line (same kind, shared
    /// numbers: a moved wall, a zone cut by someone else's zone) keeps its builder, so the payer
    /// stays the owner. Every other new line belongs to `actor`, except for the host (`HOST`): the
    /// host's own lines never enter the owned list, so every line its edit adds there is a changed
    /// guest line (a cut). Such a line goes to the builder of the removed guest lines when that is
    /// one player, else it stays unknown; it is never the host's (nothing reads player 0's planner
    /// slot, so a refund there would be lost). Returns the removed lines with their previous owner
    /// (None = unknown).
    /// Identical lines are counted (T-106): a list that loses one of two copies removed one copy
    /// (`actor`'s own when it has one, `removal_owners`), and a new copy of a line the book holds
    /// is one more copy, not a change of the old copy's builder (B-DUP: never another player's).
    pub fn apply_change(&mut self, before: &[String], after: &[String], actor: u8) -> Vec<(String, Option<u8>)> {
        let removed: Vec<&String> = multiset_minus(before, after);
        let added: Vec<&String> = multiset_minus(after, before);
        let removed_out: Vec<(String, Option<u8>)> =
            removed.iter().zip(self.removal_owners(&removed, actor)).map(|(l, o)| ((*l).clone(), o)).collect();
        // Pair foreign removals with their most similar new line.
        let mut taken = vec![false; added.len()];
        let mut inherit: Vec<Option<u8>> = vec![None; added.len()];
        for (line, owner) in &removed_out {
            let Some(o) = owner else { continue };
            if *o == actor {
                continue;
            }
            let mut best: Option<(usize, f64)> = None;
            for (i, a) in added.iter().enumerate() {
                if taken[i] {
                    continue;
                }
                if let Some(s) = build_edit_score(line, a)
                    && best.is_none_or(|(_, b)| s > b)
                {
                    best = Some((i, s));
                }
            }
            if let Some((i, _)) = best {
                taken[i] = true;
                inherit[i] = Some(*o);
            }
        }
        if actor == HOST {
            let one_owner = |kind: Option<&str>| -> Option<u8> {
                let mut owners = removed_out
                    .iter()
                    .filter(|(l, _)| kind.is_none_or(|k| line_kind(l) == k))
                    .filter_map(|(_, o)| *o)
                    .filter(|o| *o != HOST);
                let first = owners.next()?;
                owners.all(|o| o == first).then_some(first)
            };
            for (i, a) in added.iter().enumerate() {
                if inherit[i].is_none() {
                    inherit[i] = one_owner(Some(line_kind(a))).or_else(|| one_owner(None));
                }
            }
        }
        for (line, owner) in &removed_out {
            match owner {
                Some(o) => self.remove_copy(line, *o),
                None => {
                    if !self.map.contains_key(line) {
                        self.board_tracked.remove(line);
                    }
                }
            }
        }
        // Copies of an added line that the book holds beyond `before` (a D-24 line kept against
        // `LAST_BOARD`, a parked line hidden from the list, or a copy a host tick left out of an
        // open batch's base) come back into the list. B-DUP: such a copy keeps its builder; a new
        // copy never takes over another player's copy. A copy of the new builder's own comes back
        // first; any other copy that is in the list (not parked, not `board_tracked`) comes back as
        // its builder's; the remaining new copies are the new builder's own. The host's change
        // (no builder) brings back any copy. Before B-DUP the copy that came back took the new
        // builder: a host tick that ran before vanilla applied a guest's identical copy left the
        // first guest's copy out of the batch base, and the second guest got both (live 2026-12-07).
        let mut back: HashMap<&str, Vec<usize>> = HashMap::new();
        for a in &added {
            back.entry(a.as_str()).or_insert_with(|| (count_of(before, a)..self.count(a)).collect());
        }
        let tracked_now = |l: &str| self.board_tracked.contains(l);
        let mut new_copies: Vec<(&str, u8)> = Vec::new();
        for (i, a) in added.iter().enumerate() {
            let owner = match inherit[i] {
                Some(o) => Some(o),
                None if actor != HOST => Some(actor),
                None => None,
            };
            let book = self.owners_of(a);
            let left = back.get_mut(a.as_str()).expect("every added line has an entry");
            let pick = match owner {
                None => (!left.is_empty()).then_some(0),
                Some(o) => left.iter().position(|&p| book[p] == o).or_else(|| {
                    left.iter().position(|&p| !tracked_now(a) && parked_slot(book[p]).is_none())
                }),
            };
            match (pick, owner) {
                (Some(k), _) => {
                    left.remove(k);
                }
                (None, Some(o)) => new_copies.push((a.as_str(), o)),
                (None, None) => {}
            }
        }
        for (a, o) in new_copies {
            self.add(a, o);
        }
        // Drop copies of lines no longer in the owned list (beyond the copies it still holds),
        // keeping `board_tracked` lines (D-24 host-upgraded/moved parked builds, even after their
        // owner returns) and parked copies intact across guest batches. A removed parked copy was
        // taken out above (`remove_copy`); the parked copies left are not removed, even when
        // another copy of the same text was (Gemini review of v0.1.8 finding 4: an active player's
        // sale of its copy dropped the away copies beside it).
        let mut in_after: HashMap<&str, usize> = HashMap::new();
        for l in after {
            *in_after.entry(l.as_str()).or_insert(0) += 1;
        }
        let tracked = &self.board_tracked;
        for (l, v) in self.map.iter_mut() {
            if tracked.contains(l) {
                continue;
            }
            let mut room = in_after.get(l.as_str()).copied().unwrap_or(0);
            v.retain(|o| {
                if parked_slot(*o).is_some() {
                    true
                } else if room > 0 {
                    room -= 1;
                    true
                } else {
                    false
                }
            });
        }
        self.map.retain(|_, v| !v.is_empty());
        removed_out
    }

    /// Track a host planning tick against both `OWNED_LINES` and `LAST_BOARD` (canonical `"p ..."`
    /// lines from `board_lines_of_text`) so that under D-24 (`host_controls_parked == true`):
    /// - upgrading or moving a parked build transfers `parked_owner(slot)` onto the new line
    ///   (and marks it `board_tracked` if vanilla dropped it from `OWNED_LINES`);
    /// - selling or cutting a parked build reports it in `parked_removed` for team refund split;
    /// - active guests' builds are tracked exactly as in `apply_change`.
    /// `batch_adds` holds lines added by an open guest edit batch so they are left out of
    /// `b_added` and never falsely paired with a sold away build.
    /// `allow_move_fallback` should be `true` when the host's money did not increase (a move or
    /// upgrade costs `>= 0`, whereas a sale refunds money).
    pub fn apply_host_change(
        &mut self,
        owned_before: &[String],
        owned_after: &[String],
        board_before: &[String],
        board_after: &[String],
        batch_adds: &[String],
        host_controls_parked: bool,
        allow_move_fallback: bool,
    ) -> HostChange {
        // One entry per parked copy (T-106: identical lines are counted).
        let mut parked_entries: Vec<(String, u8)> = self
            .iter()
            .filter(|(_, o)| parked_slot(*o).is_some())
            .map(|(l, o)| (l.to_string(), o))
            .collect();
        parked_entries.sort_by(|a, b| a.0.cmp(&b.0));

        if !host_controls_parked || parked_entries.is_empty() || board_before.is_empty() {
            let removed = self.apply_change(owned_before, owned_after, HOST);
            if !board_after.is_empty() {
                if board_before.is_empty() {
                    // Initial board sync after battle/stage load (`LAST_BOARD` was empty): prune
                    // entries that did not survive onto the new board without pairing them against
                    // host builds or treating battle losses as host sales.
                    self.board_tracked.retain(|l| owned_after.contains(l) || board_after.contains(l));
                    self.map.retain(|l, _| owned_after.contains(l) || board_after.contains(l));
                } else if !self.board_tracked.is_empty() {
                    self.prune_to_board(owned_after, board_after);
                }
            }
            let mut out = HostChange {
                board_changed: board_before != board_after || owned_before != owned_after,
                ..HostChange::default()
            };
            for (l, o) in removed {
                if let Some(po) = o.filter(|v| parked_slot(*v).is_some()) {
                    if !board_before.is_empty() || !host_controls_parked {
                        out.parked_removed.push((l, po));
                    }
                } else {
                    out.owned_removed.push((l, o));
                }
            }
            return out;
        }

        // Multiset diff of board_before -> board_after.
        let mut before_counts: HashMap<&str, usize> = HashMap::new();
        for l in board_before {
            *before_counts.entry(l.as_str()).or_insert(0) += 1;
        }
        let mut after_counts: HashMap<&str, usize> = HashMap::new();
        for l in board_after {
            *after_counts.entry(l.as_str()).or_insert(0) += 1;
        }
        let board_changed = before_counts != after_counts || owned_before != owned_after;
        // Leave lines added by an open guest batch out of `b_added` for parked matching.
        let mut batch_add_counts: HashMap<String, usize> = HashMap::new();
        for l in batch_adds {
            *batch_add_counts.entry(canonical_p_line(l)).or_insert(0) += 1;
        }
        let batch_add_set: HashSet<String> = batch_add_counts.keys().cloned().collect();
        let mut b_added: Vec<String> = Vec::new();
        let mut seen_before = before_counts.clone();
        for l in board_after {
            if let Some(c) = seen_before.get_mut(l.as_str())
                && *c > 0
            {
                *c -= 1;
                continue;
            }
            if let Some(c) = batch_add_counts.get_mut(l.as_str())
                && *c > 0
            {
                *c -= 1;
                continue;
            }
            // Don't match a line already owned by an active guest or group (any copy of it).
            if self.owners_of(l).iter().any(|&o| parked_slot(o).is_none()) {
                continue;
            }
            b_added.push(l.clone());
        }

        // The book's active (not parked) copies of each line, before this change: they are in
        // the owned lists (`desired_vanilla_owned_lines` syncs them in), the parked ones may not be.
        let active_n = |book: &Self, l: &str| book.owners_of(l).iter().filter(|&&o| parked_slot(o).is_none()).count();
        let active_before: HashMap<String, usize> =
            parked_entries.iter().map(|(l, _)| (l.clone(), active_n(self, l))).collect();

        // A parked copy stays while the board still holds a copy of its line for it (T-106: when
        // the host deletes one of two identical copies, the host's copy is the one that went).
        // The board's copies that active players still hold in the list are theirs, not the
        // parked copy's (Gemini review of v0.1.8 finding 3: the host deleting the away copy of
        // `[player 1, away]` counted player 1's copy as the away one kept).
        let mut kept_parked: Vec<(String, u8)> = Vec::new();
        let mut gone_parked: Vec<(String, u8)> = Vec::new();
        let mut on_board = after_counts.clone();
        for (l, n) in on_board.iter_mut() {
            if let Some(&a) = active_before.get(*l) {
                *n = n.saturating_sub(a.min(count_of(owned_after, l)));
            }
        }
        for (line, owner) in parked_entries {
            match on_board.get_mut(line.as_str()) {
                Some(n) if *n > 0 => {
                    *n -= 1;
                    kept_parked.push((line, owner));
                }
                _ => gone_parked.push((line, owner)),
            }
        }

        let mut used_added = vec![false; b_added.len()];
        let mut matched: Vec<Option<String>> = vec![None; gone_parked.len()];

        // Pass 1a: same kind + same exact position / footprint (catches all unit upgrades,
        // wall fortifies/downgrades, and mid-edge snap vertex insertions on zones, even with
        // short coordinates or 0.001 rounding jitter).
        for (gi, (old, _)) in gone_parked.iter().enumerate() {
            if let Some(ai) = b_added
                .iter()
                .enumerate()
                .find(|&(ai, new)| !used_added[ai] && same_build_place(old, new))
                .map(|(ai, _)| ai)
            {
                used_added[ai] = true;
                matched[gi] = Some(b_added[ai].clone());
            }
        }

        // Pass 1b:
        // - For zone lines (T-89): pair ONLY when `zone_edit_score(old, new)` confirms a genuine
        //   vanilla edit of the same zone (interior polygon overlap for closed zones; for 2-point
        //   standalone walls both endpoints, or points snapped in along the wall). An adjacent new
        //   host zone touching an edge or corner has zero interior overlap and is NEVER matched.
        // - For non-zone lines: same kind + shared coordinate/numeric tokens.
        for (gi, (old, _)) in gone_parked.iter().enumerate() {
            if matched[gi].is_some() {
                continue;
            }
            if base_kind(old) == "zone" {
                let mut best: Option<(usize, f64)> = None;
                for (ai, new) in b_added.iter().enumerate() {
                    if used_added[ai] || line_kind(new) != line_kind(old) {
                        continue;
                    }
                    if let Some(score) = zone_edit_score(old, new)
                        && best.is_none_or(|(_, s)| score > s)
                    {
                        best = Some((ai, score));
                    }
                }
                if let Some((ai, _)) = best {
                    used_added[ai] = true;
                    matched[gi] = Some(b_added[ai].clone());
                }
                continue;
            }
            let mut best: Option<(usize, usize)> = None;
            for (ai, new) in b_added.iter().enumerate() {
                if used_added[ai] || line_kind(new) != line_kind(old) {
                    continue;
                }
                let sim = similarity(old, new);
                if sim > 0 && best.is_none_or(|(_, s)| sim > s) {
                    best = Some((ai, sim));
                }
            }
            if let Some((ai, _)) = best {
                used_added[ai] = true;
                matched[gi] = Some(b_added[ai].clone());
            }
        }

        // Pass 1b-split (T-89): if vanilla split a closed away zone into two interior sub-zones
        // (`zone_close_split`, `sub_1403aa510`), keep ownership on the second disjoint interior
        // piece as well so neither half is lost and no spurious shrink refund is flagged.
        let mut split_extras: Vec<Vec<String>> = vec![Vec::new(); gone_parked.len()];
        for (gi, (old, _)) in gone_parked.iter().enumerate() {
            let Some(ref first_new) = matched[gi] else { continue };
            if base_kind(old) != "zone" {
                continue;
            }
            let (Some(old_pts), Some(first_pts)) =
                (crate::players::zone_points(old), crate::players::zone_points(first_new))
            else {
                continue;
            };
            if old_pts.len() < 3 || first_pts.len() < 3 {
                continue;
            }
            let old_area = crate::players::polygon_area(&old_pts);
            let first_area = crate::players::polygon_area(&first_pts);
            if old_area <= 1e-6 || first_area <= 1e-6 || first_area >= old_area - 1e-3 {
                continue;
            }
            if crate::players::polygon_intersection_area(&old_pts, &first_pts) < 0.90 * first_area {
                continue;
            }
            let mut kept_polys = vec![first_pts];
            let mut kept_area = first_area;
            for (ai, cand) in b_added.iter().enumerate() {
                if used_added[ai] || line_kind(cand) != line_kind(old) {
                    continue;
                }
                let Some(cand_pts) = crate::players::zone_points(cand) else { continue };
                if cand_pts.len() < 3 {
                    continue;
                }
                let cand_area = crate::players::polygon_area(&cand_pts);
                if cand_area <= 1e-6 || kept_area + cand_area > old_area * 1.05 {
                    continue;
                }
                if crate::players::polygon_intersection_area(&old_pts, &cand_pts) < 0.90 * cand_area {
                    continue;
                }
                if kept_polys.iter().any(|p| {
                    let min_a = cand_area.min(crate::players::polygon_area(p));
                    crate::players::polygon_intersection_area(p, &cand_pts) > 0.05 * min_a
                }) {
                    continue;
                }
                used_added[ai] = true;
                kept_area += cand_area;
                kept_polys.push(cand_pts);
                split_extras[gi].push(cand.clone());
            }
        }

        // Pass 1c (belt-and-suspenders): if `LAST_BOARD` was already updated before `snap.board`
        // was captured (`b_added` empty) and the host did not receive a refund (`allow_move_fallback`),
        // pair a missing non-zone away unit with an unowned line at the exact same position on
        // `board_after` (two units cannot share a building anchor).
        if allow_move_fallback {
            let mut claimed_existing: HashSet<String> = HashSet::new();
            for (gi, (old, _)) in gone_parked.iter().enumerate() {
                if matched[gi].is_some() || base_kind(old) == "zone" {
                    continue;
                }
                if let Some(cand) = board_after.iter().find(|cand| {
                    self.count(cand) == 0
                        && !batch_add_set.contains(cand.as_str())
                        && !claimed_existing.contains(cand.as_str())
                        && same_build_place(old, cand)
                }) {
                    claimed_existing.insert(cand.clone());
                    matched[gi] = Some(cand.clone());
                }
            }
        }

        // Pass 2: moves (coordinates changed so similarity == 0), only for non-zone units when
        // host did not gain net refund money in this tick. Vanilla cannot move a whole safe zone
        // (only corners / wall tiers / split), so a disappeared away zone must NEVER be paired
        // with an unrelated or adjacent new host zone (T-89).
        if allow_move_fallback {
            for (gi, (old, _)) in gone_parked.iter().enumerate() {
                if matched[gi].is_some() || base_kind(old) == "zone" {
                    continue;
                }
                let old_tail = unit_tail_tokens(old);
                let mut best: Option<(usize, i64)> = None;
                for (ai, new) in b_added.iter().enumerate() {
                    if used_added[ai] || line_kind(new) != line_kind(old) {
                        continue;
                    }
                    let score = if unit_tail_tokens(new) == old_tail { 100 } else { 1 };
                    if best.is_none_or(|(_, s)| score > s) {
                        best = Some((ai, score));
                    }
                }
                if let Some((ai, _)) = best {
                    used_added[ai] = true;
                    matched[gi] = Some(b_added[ai].clone());
                }
            }
        }

        let mut out = HostChange { board_changed, ..HostChange::default() };
        // The parked copies (and their replacements) are taken out of the lists `apply_change` sees,
        // one copy per parked entry: an active player's identical copy stays in (review of T-106:
        // filtering by text dropped it, and the parked copy took its place). A gone copy is taken
        // out of `before` only, its replacement out of `after` only, and never more copies than
        // the list holds beyond the active players' copies (Gemini review of v0.1.8 finding 3: an
        // away copy that was not in the list, or had left it, took the active copy out instead).
        let mut excl_before: Vec<String> = Vec::new();
        let mut excl_after: Vec<String> = Vec::new();
        for (l, _) in &kept_parked {
            excl_before.push(l.clone());
            excl_after.push(l.clone());
        }
        for (((old, owner), m), extras) in gone_parked.into_iter().zip(matched).zip(split_extras) {
            excl_before.push(old.clone());
            self.remove_copy(&old, owner);
            match m {
                Some(new) => {
                    excl_after.push(new.clone());
                    for e in &extras {
                        excl_after.push(e.clone());
                    }
                    // A cut/reshaped zone that shrank lost area and generated a partial refund.
                    if base_kind(&old) == "zone"
                        && let Some(a) = line_size(&old)
                        && let Some(b) = std::iter::once(&new)
                            .chain(&extras)
                            .map(|l| line_size(l))
                            .sum::<Option<f64>>()
                        && a > b + 1e-3
                    {
                        out.parked_removed.push((old.clone(), owner));
                    }
                    out.parked_updated.push((old.clone(), new, owner));
                    for e in extras {
                        out.parked_updated.push((old.clone(), e, owner));
                    }
                }
                None => {
                    out.parked_removed.push((old, owner));
                }
            }
        }

        // Run normal `apply_change` for non-parked lines in `OWNED_LINES`.
        let active = |l: &str| active_before.get(l).copied().unwrap_or_else(|| active_n(self, l));
        let capped = |list: &[String], excl: &[String]| -> Vec<String> {
            let mut out: Vec<String> = Vec::new();
            let mut seen: HashSet<&str> = HashSet::new();
            for l in excl {
                if seen.insert(l.as_str()) {
                    let n = count_of(excl, l).min(count_of(list, l).saturating_sub(active(l)));
                    out.extend(std::iter::repeat_n(l.clone(), n));
                }
            }
            out
        };
        let (excl_before, excl_after) = (capped(owned_before, &excl_before), capped(owned_after, &excl_after));
        let np_before: Vec<String> = multiset_minus(owned_before, &excl_before).into_iter().cloned().collect();
        let np_after: Vec<String> = multiset_minus(owned_after, &excl_after).into_iter().cloned().collect();
        out.owned_removed = self.apply_change(&np_before, &np_after, HOST);

        // Restore kept and updated parked entries (every kept copy: two of one slot stay two,
        // Gemini review of v0.1.8 finding 4); mark board_tracked whenever the list holds fewer
        // copies than the book.
        let mut restored: HashMap<(String, u8), usize> = HashMap::new();
        for (l, o) in kept_parked {
            let n = restored.entry((l.clone(), o)).or_insert(0);
            *n += 1;
            if self.owners_of(&l).iter().filter(|&&x| x == o).count() < *n {
                self.add(&l, o);
            }
            if count_of(owned_after, &l) < self.count(&l) {
                self.board_tracked.insert(l);
            }
        }
        for (_, new, o) in &out.parked_updated {
            self.add(new, *o);
            // Copies counted, as for the kept entries above (Gemini review of cce1899, nit).
            if count_of(owned_after, new) < self.count(new) {
                self.board_tracked.insert(new.clone());
            }
        }

        if !self.board_tracked.is_empty() {
            self.prune_to_board(owned_after, board_after);
        }
        out
    }
}

// ---------------------------------------------------------------- B-DUP: exact copies

/// The builder of each board copy of `line` (canonical `p ...`), first copy first, by the T-106
/// rule: the book's copies are the first copies on the board, then copies the owned list holds
/// that the book does not know (None: a guest line of unknown builder), then the host's. With no
/// board (`board` empty), the book's copies.
pub fn board_copy_owners(line: &str, board: &[String], owned: &[String], owners: &OwnerBook) -> Vec<Option<u8>> {
    let n = if board.is_empty() { owners.count(line) } else { count_of(board, line) };
    let in_owned = count_of(owned, line);
    (0..n)
        .map(|k| match owners.nth(line, k) {
            Some(o) => Some(o),
            None if k < in_owned => None,
            None => Some(HOST),
        })
        .collect()
}

/// Why the host refuses a guest edit under B-DUP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DupRefusal {
    /// It adds an exact copy of `line`, whose copy on the board is `owner`'s (None: not known).
    Copies { line: String, owner: Option<u8> },
    /// It removes more copies of `line` than the sender holds, and the host refused the sender's
    /// own copy of `line` (`Copies`) earlier in this batch or in an earlier one it may not have
    /// heard of yet (`RefusedCopy`): the copy it would take is someone else's (B-DUP review
    /// finding 2, a refused copy sold in the next batch).
    RemovesRefused { line: String },
}

/// B-DUP: an exact copy of `line` that the host refused from one guest (`DupRefusal::Copies`),
/// kept in its `PlannerSlot` past the batch. Until the guest has applied a Plan that refuses it,
/// its board still shows the copy as its own, so it may sell, move or reshape "its" copy, and the
/// host would take another player's. While remembered, a removal of `line` by that guest beyond
/// the copies it holds is refused (`DupRefusal::RemovesRefused`). Nothing else is: vanilla's own
/// removals of another player's lines with no `owed` (a guest refunding its zone takes a partner's
/// `p gate` or `p pick` on it, `sub_1403c48a0`) pass, and so does any removal in an edit with
/// `owed` (`DupGuard::check`).
///
/// The window is exact: the first Plan sent to the guest after the refusal (`plan_no`,
/// `PlannerSlot::plan_sent`) shows the board without the copy. The guest's mod reports each Plan
/// vanilla applies and its own edit seq then (PLAN_APPLIED, `PlannerSlot::plan_applied`): its
/// edits after that seq (`until_seq`) were made on a board without the copy, and once the host
/// has judged every edit up to it the copy is forgotten. A guest that never reports falls back to
/// `DUP_REFUSED_FALLBACK_MS`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RefusedCopy {
    /// Canonical `p ...` line.
    pub line: String,
    /// Copies of `line` the refused edits added (for the log).
    pub copies: usize,
    /// The seq of the last edit refused for this line.
    pub seq: u32,
    /// Host time (`transport::now_ms`) of the last refusal; 0 until the batch is over
    /// (`PlannerSlot::remember_dup` stamps it). For `DUP_REFUSED_FALLBACK_MS`.
    pub at_ms: u64,
    /// The number (`PlannerSlot::plans_sent`) of the first Plan sent to the guest after the last
    /// refusal; None while there was none.
    pub plan_no: Option<u32>,
    /// The guest's edit seq when it applied that Plan or a later one (PLAN_APPLIED); None while it
    /// has not said so.
    pub until_seq: Option<u32>,
}

impl RefusedCopy {
    /// A copy just refused in edit `seq`.
    pub fn new(line: &str, copies: usize, seq: u32) -> Self {
        Self { line: line.to_string(), copies, seq, ..Self::default() }
    }

    /// Whether the guest's edit `seq` may still have been made on a board that shows the copy.
    pub fn guards(&self, seq: u32) -> bool {
        self.until_seq.is_none_or(|u| seq <= u)
    }
}

/// B-DUP (live 2026-12-07): a guest's edit that adds an exact copy of a board line someone else
/// owns is refused. Vanilla snaps a new zone onto an existing one's corners, so the copy is easy to
/// make by accident, and two identical lines cannot be told apart fairly: both are refunded by the
/// text, and the walls inside count towards one copy only (one copy refunded 835.58, the other
/// 101.50, live step 6). "Someone else" is any copy that is not the sender's: another guest's, the
/// host's, an away (parked) or departed player's, a shared group (`GROUP`) line (the group copy is
/// every guest's, the new copy would be the sender's alone) and a line whose builder is not known.
/// This holds in `per_player` and `shared` modes alike. A copy of the sender's own line is allowed,
/// as in vanilla. Walks one sender's batch in order: `at_edit`, `check` an edit, then `refuse` or
/// `apply` it; `into_memory` gives back the refused copies to remember (`RefusedCopy`).
pub struct DupGuard<'a> {
    board: &'a [String],
    owned: &'a [String],
    owners: &'a OwnerBook,
    copies: HashMap<String, Vec<Option<u8>>>,
    /// The sender's refused copies: remembered from earlier batches, then this batch's.
    refused: Vec<RefusedCopy>,
}

impl<'a> DupGuard<'a> {
    /// `board`: the host's board lines (`board_lines_of_text(LAST_BOARD)`), `owned`: its owned list.
    pub fn new(board: &'a [String], owned: &'a [String], owners: &'a OwnerBook) -> Self {
        Self { board, owned, owners, copies: HashMap::new(), refused: Vec::new() }
    }

    /// The sender's refused copies from earlier batches (`PlannerSlot::dup_refused`).
    pub fn remembering(mut self, memory: Vec<RefusedCopy>) -> Self {
        self.refused = memory;
        self
    }

    /// The next edit is the sender's `seq`: forget the copies it must know were refused.
    pub fn at_edit(&mut self, seq: u32) {
        self.refused.retain(|r| r.guards(seq));
    }

    /// The refused copies to remember after the batch.
    pub fn into_memory(self) -> Vec<RefusedCopy> {
        self.refused
    }

    /// The first of `n` removals by `sender` of `line` (as its own) that would take a copy that is
    /// neither the sender's nor a group copy: that copy's builder. None when the sender (or the
    /// group) holds `n` copies, or the board holds no more copies of the line.
    fn removal_not_held(&mut self, sender: u8, line: &str, n: usize) -> Option<Option<u8>> {
        let v = self.copies_of(line);
        let held = v.iter().filter(|o| **o == Some(sender) || **o == Some(GROUP)).count();
        if n <= held {
            return None;
        }
        v.iter().find(|o| **o != Some(sender) && **o != Some(GROUP)).copied()
    }

    fn copies_of(&mut self, line: &str) -> &mut Vec<Option<u8>> {
        let (board, owned, owners) = (self.board, self.owned, self.owners);
        self.copies.entry(line.to_string()).or_insert_with(|| board_copy_owners(line, board, owned, owners))
    }

    /// One copy of a line removed by `sender`: its own when it has one, else a group copy
    /// (`removal_owners`, Gemini review of v0.1.8 finding 7).
    fn take_one(v: &mut Vec<Option<u8>>, sender: u8) {
        if !v.is_empty() {
            let i = v
                .iter()
                .position(|o| *o == Some(sender))
                .or_else(|| v.iter().position(|o| *o == Some(GROUP)))
                .or_else(|| v.iter().position(|o| !o.is_some_and(|o| parked_slot(o).is_some())))
                .unwrap_or(0);
            v.remove(i);
        }
    }

    /// The reason to refuse `info` from `sender`, if any (nothing is recorded: see `refuse` and
    /// `apply`). The edit's own removals count first (a line removed and put back is no copy).
    /// A removal is judged only for a line whose copy by the sender was refused (`RefusedCopy`):
    /// every build of the stage is a `p ` line in an edit, whoever built it, and vanilla sends
    /// removals of other players' lines itself (cuts with `owed`, snap rewrites, and with no
    /// `owed` the gates and picks of a refunded zone). An edit with `owed` is not judged for its
    /// removals at all (Gemini review of 0ab1699, finding 2b): `owed` is what the sender's own
    /// vanilla charged it for cutting lines its board shows as another player's, and the refused
    /// copy is on its board as its own (`g `), for which vanilla never counts `owed`; a sale never
    /// carries `owed`. So `owed` says the removal is a paid cut of a partner's line.
    pub fn check(&mut self, sender: u8, info: &EditInfo) -> Option<DupRefusal> {
        let removed: Vec<String> = info.removed.iter().map(|r| canonical_p_line(r)).collect();
        let mut seen: HashSet<&str> = HashSet::new();
        let paid_cut = info.owed.is_some_and(|v| v > 0.0);
        for key in removed.iter().filter(|_| !paid_cut) {
            if !seen.insert(key.as_str()) || !self.refused.iter().any(|r| r.line == *key) {
                continue;
            }
            if self.removal_not_held(sender, key, count_of(&removed, key)).is_some() {
                return Some(DupRefusal::RemovesRefused { line: key.clone() });
            }
        }
        self.copied_lines(sender, info).into_iter().next().map(|(line, owner)| DupRefusal::Copies { line, owner })
    }

    /// Every distinct board line `info` from `sender` adds that is an exact copy of a line someone
    /// else holds (after the edit's own removals), with that copy's builder, in the edit's order.
    fn copied_lines(&mut self, sender: u8, info: &EditInfo) -> Vec<(String, Option<u8>)> {
        let mut out: Vec<(String, Option<u8>)> = Vec::new();
        for a in info.added.iter().filter(|a| crate::players::is_board_line(a)) {
            let key = canonical_p_line(a);
            if out.iter().any(|(l, _)| *l == key) {
                continue;
            }
            let mut v = self.copies_of(&key).clone();
            for _ in info.removed.iter().filter(|r| canonical_p_line(r) == key) {
                Self::take_one(&mut v, sender);
            }
            if let Some(o) = v.iter().find(|o| **o != Some(sender)) {
                out.push((key, *o));
            }
        }
        out
    }

    /// The host refused edit `seq` (`info`, from `sender`) for `why`: every copy it adds is
    /// remembered (`RefusedCopy`; all of them, not only the one `why` names: Gemini review of
    /// 0ab1699, nit), so a later removal of such a line, in this batch or a later one, is judged by
    /// `check`. A copy refused again starts a new window.
    pub fn refuse(&mut self, why: &DupRefusal, sender: u8, seq: u32, info: &EditInfo) {
        let DupRefusal::Copies { line, .. } = why else { return };
        let mut lines: Vec<String> = self.copied_lines(sender, info).into_iter().map(|(l, _)| l).collect();
        if !lines.contains(line) {
            lines.insert(0, line.clone());
        }
        for line in lines {
            let n = info.added.iter().filter(|a| canonical_p_line(a) == line).count().max(1);
            match self.refused.iter_mut().find(|r| r.line == line) {
                Some(r) => {
                    r.copies += n;
                    r.seq = r.seq.max(seq);
                    r.at_ms = 0;
                    r.plan_no = None;
                    r.until_seq = None;
                }
                None => self.refused.push(RefusedCopy::new(&line, n, seq)),
            }
        }
    }

    /// `info` from `sender` was accepted: its removals and new copies are on the board now.
    pub fn apply(&mut self, sender: u8, info: &EditInfo) {
        for r in &info.removed {
            Self::take_one(self.copies_of(&canonical_p_line(r)), sender);
        }
        for a in info.added.iter().filter(|a| crate::players::is_board_line(a)) {
            self.copies_of(&canonical_p_line(a)).push(Some(sender));
        }
    }
}

/// B-DUP, the host's own edit (`detour_touch_guard`): the first board line the change from `old`
/// to `new` (board texts) adds that is an exact copy of a line someone other than the host holds
/// on `old` (`board_copy_owners`), with that copy's builder (None: not known). `skip` = the lines
/// an open guest batch adds (vanilla's board can hold them already; they are not the host's).
pub fn host_copied_line(
    old: &str,
    new: &str,
    owned: &[String],
    owners: &OwnerBook,
    skip: &[String],
) -> Option<(String, Option<u8>)> {
    let old_l = board_lines_of_text(old);
    let new_l = board_lines_of_text(new);
    let skip: Vec<String> = skip.iter().map(|l| canonical_p_line(l)).collect();
    let added_all: Vec<String> = multiset_minus(&new_l, &old_l).into_iter().cloned().collect();
    let added: Vec<&String> = multiset_minus(&added_all, &skip);
    for a in added {
        let copies = board_copy_owners(a, &old_l, owned, owners);
        if let Some(o) = copies.iter().find(|o| **o != Some(HOST)) {
            return Some((a.clone(), *o));
        }
    }
    None
}

/// Maximum host planning ticks a pending away-build refund may wait for its board diff before
/// expiring as stale (D-24).
pub const PARKED_REFUND_TTL_TICKS: u8 = 8;

/// Host (D-24): away-build refund captured outside `detour_local_tick` (e.g. `refund_selection` or
/// confirmed zone deletion), waiting for `finish_host_tick` to see the matching board removal.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ParkedRefundPending {
    pub stage: i64,
    pub amount: f32,
    pub ticks_left: u8,
}

/// Record an away-build refund captured by Refund (X) / delete-zone for `stage`, keeping any
/// already-pending amount for the same stage and discarding stale amounts from older stages.
pub fn record_parked_refund(pending: &mut Option<ParkedRefundPending>, stage: i64, amount: f32) {
    if amount <= 0.5 {
        return;
    }
    match pending {
        Some(p) if p.stage == stage => {
            p.amount += amount;
            p.ticks_left = PARKED_REFUND_TTL_TICKS;
        }
        _ => {
            *pending = Some(ParkedRefundPending {
                stage,
                amount,
                ticks_left: PARKED_REFUND_TTL_TICKS,
            });
        }
    }
}

/// Resolve the away-build refund amount to split when `dg == 0` in `finish_host_tick` (D-24).
///
/// - Clears `pending` whenever `!host_controls` or `pending.stage != stage`.
/// - When `parked_removed` is false: expires `pending` immediately if `!has_parked` or
///   `board_changed` (first board diff with no parked removal), else decrements `ticks_left` and
///   clears once it reaches zero.
/// - When `parked_removed` is true: consumes `pending` and returns `Some(from_pending)` if
///   `from_pending > 0.5` (never capped by `tick_money_delta`, which measures a different
///   interval), else uses `tick_money_delta` if `> 0.5`, else returns `None`.
pub fn resolve_parked_refund(
    pending: &mut Option<ParkedRefundPending>,
    stage: i64,
    host_controls: bool,
    has_parked: bool,
    board_changed: bool,
    parked_removed: bool,
    tick_money_delta: f32,
) -> Option<f32> {
    if !host_controls || pending.is_some_and(|p| p.stage != stage) {
        *pending = None;
    }
    if !host_controls {
        return None;
    }
    if !parked_removed {
        if !has_parked || board_changed {
            *pending = None;
        } else if let Some(p) = pending.as_mut() {
            if p.ticks_left <= 1 {
                *pending = None;
            } else {
                p.ticks_left -= 1;
            }
        }
        return None;
    }
    let from_pending = pending.take().map_or(0.0, |p| p.amount);
    if from_pending > 0.5 {
        Some(from_pending)
    } else if tick_money_delta > 0.5 {
        Some(tick_money_delta)
    } else {
        None
    }
}

/// Host (D-24, B3): armed when `FN_CONFIRM_DELETE_ZONES` opens the "Refund this safe zone?"
/// confirmation dialog for a selection containing at least one away (parked) player's zone.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingZoneConfirm {
    pub stage: i64,
    pub last_money: f32,
    /// `ZONES_LEN` when the confirmation dialog opened; once it drops, `last_money` is frozen so a
    /// 1-frame lag before `LAST_BOARD` updates cannot overwrite the pre-refund baseline.
    pub zones_len: i64,
    /// Canonical `"p zone = ..."` lines of the away zones in the confirm dialog.
    pub parked_lines: Vec<String>,
    /// Share of the confirmed zone refund belonging to away zones (`0.0..=1.0`).
    pub parked_fraction: f64,
    /// Once `zones_len` drops, remaining host ticks to wait for `parked_removed` before expiring.
    pub deleted_ticks_left: u8,
}

/// Share of a mixed host + away zone confirmation refund belonging to the away zones (area-weighted
/// when areas are known, falling back to zone counts; `1.0` when no host zone is selected).
pub fn zone_confirm_fraction(parked_count: usize, host_count: usize, parked_area: f64, host_area: f64) -> f64 {
    if parked_count == 0 {
        return 0.0;
    }
    if host_count == 0 {
        return 1.0;
    }
    if parked_area > 0.0 && host_area > 0.0 {
        parked_area / (parked_area + host_area)
    } else {
        parked_count as f64 / (parked_count + host_count) as f64
    }
}

/// Maintain or resolve `PendingZoneConfirm` on each host planning tick (D-24, B3).
///
/// - Clears immediately when `!host_controls` or `stage` changed.
/// - When `parked_removed` contains a canonical line from `parked_lines`, consumes the pending
///   confirm and returns `Some((money_now - last_money) * parked_fraction)` if `> 0.5`.
/// - While the zone is still present (`zones_len_now >= c.zones_len`): clears if `!has_parked` or
///   `board_changed` (dialog was dismissed and another board edit happened), else refreshes
///   `last_money = money_now` so unrelated money changes while the dialog is open are ignored.
/// - Once `zones_len_now < c.zones_len` (YES deleted the zone, waiting for the board diff): keeps
///   `last_money` frozen for up to `PARKED_REFUND_TTL_TICKS` ticks.
pub fn resolve_zone_confirm(
    pending: &mut Option<PendingZoneConfirm>,
    stage: i64,
    host_controls: bool,
    has_parked: bool,
    board_changed: bool,
    parked_removed: &[(String, u8)],
    money_now: f32,
    zones_len_now: i64,
) -> Option<f32> {
    let c = pending.as_mut()?;
    if !host_controls || c.stage != stage {
        *pending = None;
        return None;
    }
    let matched_removed = parked_removed
        .iter()
        .any(|(l, _)| c.parked_lines.iter().any(|pl| pl == l));
    if matched_removed {
        let delta = (money_now - c.last_money).max(0.0);
        let frac = c.parked_fraction.clamp(0.0, 1.0);
        *pending = None;
        let refund = (f64::from(delta) * frac) as f32;
        return (refund > 0.5).then_some(refund);
    }
    if !has_parked {
        *pending = None;
        return None;
    }
    if zones_len_now < c.zones_len {
        // Zone was deleted by YES; wait a few ticks for its board diff without moving `last_money`.
        if c.deleted_ticks_left <= 1 {
            *pending = None;
        } else {
            c.deleted_ticks_left -= 1;
        }
        return None;
    }
    if board_changed {
        *pending = None;
        return None;
    }
    c.last_money = money_now;
    None
}

/// True when two board lines represent the same build kind at the same map position/footprint
/// (unit coordinates within 0.05, or same zone polygon within 0.05 including wall-tier changes
/// and collinear mid-edge snap vertex insertions), e.g. an upgrade of a garrison/turret or wall
/// fortify / wall-close mid-edge snap on a zone (T-89).
fn same_build_place(old: &str, new: &str) -> bool {
    if line_kind(old) != line_kind(new) {
        return false;
    }
    if base_kind(old) == "zone" {
        match (crate::players::zone_points(old), crate::players::zone_points(new)) {
            (Some(a), Some(b)) => crate::players::same_zone_footprint(&a, &b, 0.05),
            _ => false,
        }
    } else {
        match (crate::players::unit_point(old), crate::players::unit_point(new)) {
            (Some((ax, ay)), Some((bx, by))) => (ax - bx).abs() <= 0.05 && (ay - by).abs() <= 0.05,
            _ => false,
        }
    }
}

/// True when `pts` (3 or more points) is the 2-point wall `wall` with points snapped in along its
/// line (vanilla's mid-edge snap `sub_1403aa510` inserting a vertex into a wall, `N` 2 -> 3): both
/// wall endpoints are among `pts` within `eps`, and every point of `pts` lies on the wall's
/// segment within `eps`. A wall chained on from one end, or bent, is not the same wall.
fn wall_with_snapped_points(wall: &[(f32, f32)], pts: &[(f32, f32)], eps: f32) -> bool {
    if wall.len() != 2 || pts.len() < 3 {
        return false;
    }
    let near = |p: (f32, f32), q: (f32, f32)| (p.0 - q.0).abs() <= eps && (p.1 - q.1).abs() <= eps;
    if !wall.iter().all(|&w| pts.iter().any(|&p| near(p, w))) {
        return false;
    }
    let (ax, ay) = (f64::from(wall[0].0), f64::from(wall[0].1));
    let (ux, uy) = (f64::from(wall[1].0) - ax, f64::from(wall[1].1) - ay);
    let len = ux.hypot(uy);
    let eps = f64::from(eps);
    if len <= eps {
        return false;
    }
    let margin = eps / len;
    pts.iter().all(|&(x, y)| {
        let (vx, vy) = (f64::from(x) - ax, f64::from(y) - ay);
        let perp = (vx * uy - vy * ux).abs() / len;
        let t = (vx * ux + vy * uy) / (len * len);
        perp <= eps && t >= -margin && t <= 1.0 + margin
    })
}

/// Score `new` as a genuine vanilla edit of zone/wall `old` (T-89), returning `None` when `new`
/// is an adjacent or disjoint zone that must NEVER inherit `old`'s ownership:
/// - Same polygon footprint (wall fortify/downgrade `sub_140398070`/`sub_140144bc0`, or mid-edge
///   snap vertex insertion `sub_1403aa510`): `Some(2.0)`.
/// - Standalone 2-point walls (`N == 2`): match another 2-point wall only when BOTH endpoints match
///   within `0.05` (the same footprint, above), or a wall with points snapped in along its line
///   (`N` 2 -> 3, mid-edge snap; [`wall_with_snapped_points`]), in either direction. Sharing one
///   endpoint is not enough: walls are chained end to end, so a new host wall joined to an away
///   wall deleted or rewritten in the same batch must not take its owner (v0.1.6 part 3). Never
///   match a closed zone.
/// - Closed zones (`N >= 3` and `M >= 3`): require genuine interior polygon overlap (`>= 10%` of
///   the smaller zone's area — zero for any adjacent zone touching along an edge or corner!) AND
///   either `>= 2` shared corners within `0.05` (corner drag/insert/delete) or `new` lying
///   `>= 90%` inside `old` (a `zone_close_split` half). A new, larger zone that encloses `old` does
///   NOT match on containment: vanilla does not merge zones and an edit keeps its own footprint,
///   so enclosing a deleted away zone never takes its ownership (v0.1.6 part 3). Scored by IoU in
///   `(0.0, 1.0]`.
pub fn zone_edit_score(old: &str, new: &str) -> Option<f64> {
    if line_kind(old) != line_kind(new) || base_kind(old) != "zone" {
        return None;
    }
    let a = crate::players::zone_points(old)?;
    let b = crate::players::zone_points(new)?;
    if crate::players::same_zone_footprint(&a, &b, 0.05) {
        return Some(2.0);
    }
    if a.len() == 2 || b.len() == 2 {
        let snapped = wall_with_snapped_points(&a, &b, 0.05) || wall_with_snapped_points(&b, &a, 0.05);
        return snapped.then_some(2.0);
    }
    let area_a = crate::players::polygon_area(&a);
    let area_b = crate::players::polygon_area(&b);
    if area_a <= 1e-6 || area_b <= 1e-6 {
        return None;
    }
    let overlap = crate::players::polygon_intersection_area(&a, &b);
    let min_area = area_a.min(area_b);
    if overlap < 0.10 * min_area {
        return None;
    }
    let shared = crate::players::shared_corner_count(&a, &b, 0.05);
    // Only `new` inside `old` (a split half): not `old` inside a larger `new`.
    let contained = overlap >= 0.90 * area_b;
    if shared >= 2 || contained {
        let union = (area_a + area_b - overlap).max(area_a.max(area_b));
        Some((overlap / union).clamp(1e-6, 1.0))
    } else {
        None
    }
}

/// Tokens of a non-zone unit line after its `(x, y)` coordinates (e.g. upgrade level), used to
/// match a moved unit back to its away owner in Pass 2 of `apply_host_change`.
fn unit_tail_tokens(line: &str) -> Vec<&str> {
    line.split(" = ")
        .nth(1)
        .map(|v| v.split_whitespace().skip(2).collect())
        .unwrap_or_default()
}

/// Player id of the host (never the owner of an owned-list line).
pub const HOST: u8 = 0;

/// Match score between an old line and a new line of the same kind: `zone_edit_score` when both
/// parse as valid zone/wall lines (so an adjacent zone sharing an edge or corners never pairs,
/// T-89), else token `similarity` (> 0).
fn build_edit_score(old: &str, new: &str) -> Option<f64> {
    if line_kind(old) != line_kind(new) {
        return None;
    }
    if base_kind(old) == "zone"
        && crate::players::zone_points(old).is_some()
        && crate::players::zone_points(new).is_some()
    {
        return zone_edit_score(old, new);
    }
    let sim = similarity(old, new);
    (sim > 0).then_some(sim as f64)
}

/// Number of shared value tokens between two board lines (after the kind).
fn similarity(a: &str, b: &str) -> usize {
    let ta: Vec<&str> = a.split(" = ").nth(1).unwrap_or("").split_whitespace().collect();
    let tb: Vec<&str> = b.split(" = ").nth(1).unwrap_or("").split_whitespace().collect();
    // Ignore tiny tokens (counts, flags) so two zones are not paired by their trailing "1 1 1".
    ta.iter().filter(|t| t.len() >= 4 && tb.contains(t)).count()
}

/// How a guest board line built by `owner` is shown to `recipient`: their own (`g`, editable) or
/// not (`p`).
fn guest_line_prefix(owner: Option<u8>, recipient: u8, shared: bool) -> &'static str {
    match owner {
        Some(o) if o == recipient => "g ",
        Some(GROUP) => "g ",
        Some(o) if o == ORPHAN || parked_slot(o).is_some() => "p ",
        Some(_) if shared => "g ",
        Some(_) => "p ",
        // Unknown builder (a restored save): editable only in shared mode.
        None if shared => "g ",
        None => "p ",
    }
}

/// Rewrite the board lines of a host plan or start text for `recipient`: only the recipient's own
/// guest lines stay `g ` (theirs to edit); other guests' lines become `p ` lines, which a guest
/// treats as its partner's (vanilla's "not yours" guard protects them).
/// D-24: also checks `p ` and plain board lines against `owners`, so an away player's build that
/// was upgraded or moved by the host (and may no longer sit in vanilla's `OWNED_LINES`) still
/// goes out as `p ` while parked and returns as `g ` when its owner rejoins.
/// T-106: `copy` is which copy of identical board lines this is (`CopyIndex`, board order): copy
/// `k` has the book's `k`-th builder, and a copy past the book's (a `g ` line whose text the book
/// holds fewer times than the board) is the host's own, so it goes out as `p `.
fn rewrite_board_line(line: &str, recipient: u8, owners: &OwnerBook, shared: bool, copy: usize) -> String {
    if let Some(rest) = line.strip_prefix("g ") {
        let key = format!("p {rest}");
        let prefix = match owners.nth(&key, copy) {
            None if owners.count(&key) > 0 => "p ",
            o => guest_line_prefix(o, recipient, shared),
        };
        format!("{prefix}{rest}")
    } else if let Some(rest) = line.strip_prefix("p ") {
        match owners.nth(line, copy) {
            Some(o) => format!("{}{rest}", guest_line_prefix(Some(o), recipient, shared)),
            None => line.to_string(),
        }
    } else if crate::players::is_board_line(line) {
        match owners.nth(&format!("p {line}"), copy) {
            Some(o) => format!("{}{line}", guest_line_prefix(Some(o), recipient, shared)),
            None => line.to_string(),
        }
    } else {
        line.to_string()
    }
}

/// `rewrite_board_line` over a whole text, numbering identical board lines as it goes.
fn rewrite_board_lines<'a>(
    lines: impl Iterator<Item = &'a str>,
    recipient: u8,
    owners: &OwnerBook,
    shared: bool,
    out: &mut String,
) {
    let mut copies = CopyIndex::default();
    for line in lines {
        let copy = if crate::players::is_board_line(line) { copies.next(line) } else { 0 };
        out.push_str(&rewrite_board_line(line, recipient, owners, shared, copy));
        out.push('\n');
    }
}

const PER_GUEST_KEYS: [&str; 6] = ["refused", "gift", "rgift", "gtook", "reprice", "gmoney"];

fn is_per_guest_line(line: &str) -> bool {
    PER_GUEST_KEYS.iter().any(|k| value_of(line, k).is_some())
}

/// The host's Plan text rewritten for one guest: board ownership, then that guest's own
/// `gmoney` (a save restore only), `refused`, `gift`, `rgift`, `gtook`, `reprice` in vanilla's
/// order. `gmoney` is this guest's restore cash whether or not vanilla's Plan had one (a
/// stage-start resume has none); vanilla's own is dropped (after a modded save it is every
/// guest's cash together, which no single guest may get).
pub fn rewrite_plan_text(text: &str, recipient: u8, owners: &OwnerBook, shared: bool, v: &RecipientVals) -> String {
    let mut out = String::with_capacity(text.len() + 64);
    rewrite_board_lines(text.lines().filter(|l| !is_per_guest_line(l)), recipient, owners, shared, &mut out);
    if let Some(c) = v.restore_cash {
        out.push_str(&format!("gmoney = {}\n", money_to_text(c)));
    }
    for r in &v.refused {
        out.push_str(&format!("refused = {r}\n"));
    }
    if v.gift > 0.0 {
        out.push_str(&format!("gift = {}\n", money_to_text(v.gift)));
    }
    if v.rgift > 0.0 {
        out.push_str(&format!("rgift = {}\n", money_to_text(v.rgift)));
    }
    if v.gtook > 0.0 {
        out.push_str(&format!("gtook = {}\n", money_to_text(v.gtook)));
    }
    if v.reprice != 0.0 {
        out.push_str(&format!("reprice = {}\n", money_to_text(v.reprice)));
    }
    out
}

/// The battle-start text rewritten for one guest: board ownership as in the plan, that guest's own
/// loadout as `gitem` (the loadout of the battle table, so lockstep charges match) and its own cash
/// as `gmoney` (dropped when unknown, so the guest keeps its own cash).
pub fn rewrite_start_text(
    text: &str,
    recipient: u8,
    owners: &OwnerBook,
    shared: bool,
    loadout: Option<&[u8; crate::game::LOADOUT_BYTES]>,
    cash: Option<f32>,
) -> String {
    let mut out = String::with_capacity(text.len() + 32);
    let mut copies = CopyIndex::default();
    for line in text.lines() {
        if value_of(line, "gmoney").is_some() {
            continue;
        }
        if let (Some(v), Some(l)) = (value_of(line, "gitem"), loadout) {
            let mut it = v.split_whitespace();
            if let (Some(id), Some(_)) = (it.next(), it.next())
                && let Ok(id) = id.parse::<usize>()
                && (id + 1) * 8 <= l.len()
            {
                let n = u64::from_le_bytes(l[id * 8..id * 8 + 8].try_into().unwrap());
                out.push_str(&format!("gitem = {id} {n}\n"));
                continue;
            }
        }
        let copy = if crate::players::is_board_line(line) { copies.next(line) } else { 0 };
        out.push_str(&rewrite_board_line(line, recipient, owners, shared, copy));
        out.push('\n');
    }
    if let Some(c) = cash {
        out.push_str(&format!("gmoney = {}\n", money_to_text(c)));
    }
    out
}

/// The parts of a guest's edit the host needs before vanilla applies it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EditInfo {
    pub money: Option<f32>,
    pub owed: Option<f32>,
    /// Cumulative gift / reprice the guest has taken (absent = 0).
    pub gtook: f32,
    pub rtook: f32,
    pub removed: Vec<String>,
    pub added: Vec<String>,
}

pub fn parse_edit_text(text: &str) -> EditInfo {
    let mut e = EditInfo::default();
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if let Some(v) = value_of(line, "money") {
            e.money = money_from_text(v);
        } else if let Some(v) = value_of(line, "gtook") {
            e.gtook = money_from_text(v).unwrap_or(0.0);
        } else if let Some(v) = value_of(line, "rtook") {
            e.rtook = money_from_text(v).unwrap_or(0.0);
        } else if let Some(v) = value_of(line, "owed") {
            e.owed = money_from_text(v);
        } else if let Some(l) = line.strip_prefix("- ") {
            e.removed.push(l.to_string());
        } else if let Some(l) = line.strip_prefix("+ ") {
            e.added.push(l.to_string());
        }
    }
    e
}

/// Remove the `owed = ` line (the host must not credit itself for another guest's builds).
pub fn strip_owed(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        if value_of(line, "owed").is_some() {
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// A money move between players decided while pre-processing one guest edit; applied only if the
/// host accepts that edit (its seq is not refused).
#[derive(Debug, Clone, PartialEq)]
pub struct Transfer {
    pub seq: u32,
    /// Player charged back through `reprice` (None = nobody, e.g. an `owed` redirect).
    pub charge: Option<(u8, f32)>,
    /// Players credited through `gift`.
    pub credit: Vec<(u8, f32)>,
}

/// Replace the `owed = ` value (the host keeps only its own share of a cut).
pub fn set_owed(text: &str, owed: f32) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        if value_of(line, "owed").is_some() {
            out.push_str(&format!("owed = {}\n", money_to_text(owed)));
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// For each removed line, the index of the added line it was most likely changed into (same kind,
/// most shared numbers), each added line used once. A pair is a move, a cut or an upgrade of the
/// same build, not a sale.
pub fn pair_similar(removed: &[String], added: &[String]) -> Vec<Option<usize>> {
    let mut taken = vec![false; added.len()];
    removed
        .iter()
        .map(|r| {
            let mut best: Option<(usize, f64)> = None;
            for (i, a) in added.iter().enumerate() {
                if taken[i] {
                    continue;
                }
                if let Some(s) = build_edit_score(r, a)
                    && best.is_none_or(|(_, b)| s > b)
                {
                    best = Some((i, s));
                }
            }
            best.map(|(i, _)| {
                taken[i] = true;
                i
            })
        })
        .collect()
}

/// The seller's balance before an edit: its money and the cumulative gift/reprice it had taken.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct SaleBase {
    pub money: Option<f32>,
    pub gtook: f32,
    pub rtook: f32,
}

impl SaleBase {
    /// The balance after `info` (the next edit's base).
    pub fn after(info: &EditInfo) -> Self {
        Self { money: info.money, gtook: info.gtook, rtook: info.rtook }
    }
}

/// What the host does with one guest edit before vanilla sees it.
#[derive(Debug, Clone, PartialEq)]
pub enum EditDecision {
    /// Feed it unchanged; nothing moves between guests.
    Plain,
    /// Feed it (with `text` instead of its own when Some) and, if vanilla accepts it, move money.
    Move { transfer: Transfer, text: Option<String> },
    /// Do not feed it: the host refuses it and the guest undoes it.
    Refuse(&'static str),
}

/// The kind of a board line without the guest-side `p ` prefix (`p zone = ..` -> `zone`).
fn base_kind(line: &str) -> &str {
    let k = line_kind(line);
    k.strip_prefix("p ").unwrap_or(k)
}

/// What a board line is worth next to another of the same kind, from its text alone: a zone's
/// area (vanilla prices zones by the grid cells they cover, `sub_1401348c0`), a garrison's unit
/// count. None for kinds whose worth the text does not show.
pub fn line_size(line: &str) -> Option<f64> {
    let vals: Vec<f64> =
        line.split(" = ").nth(1)?.split_whitespace().map(|t| t.parse::<f64>()).collect::<Result<_, _>>().ok()?;
    match base_kind(line) {
        "zone" => {
            let n = *vals.first()? as usize;
            if n < 3 || vals.len() < 1 + 2 * n {
                return None;
            }
            let p = &vals[1..1 + 2 * n];
            let twice: f64 = (0..n).map(|i| p[2 * i] * p[2 * ((i + 1) % n) + 1] - p[2 * ((i + 1) % n)] * p[2 * i + 1]).sum();
            Some(twice.abs() / 2.0)
        }
        "garrison" => vals.get(2).copied().filter(|v| *v >= 0.0),
        _ => None,
    }
}

/// For each added line, the removed line it is most likely a piece of (same kind, most shared
/// numbers), or None. Several added lines can come from one removed line (a cut).
pub fn piece_sources(removed: &[String], added: &[String]) -> Vec<Option<usize>> {
    added
        .iter()
        .map(|a| {
            let mut best: Option<(usize, f64)> = None;
            for (ri, r) in removed.iter().enumerate() {
                if let Some(s) = build_edit_score(r, a)
                    && best.is_none_or(|(_, b)| s > b)
                {
                    best = Some((ri, s));
                }
            }
            best.map(|(ri, _)| ri)
        })
        .collect()
}

/// What each removed line lost: its size minus the sizes of the new lines made from it (a cut
/// zone leaves pieces: same kind, shared corner numbers). None when a size is not known.
pub fn lost_sizes(removed: &[String], added: &[String]) -> Vec<Option<f64>> {
    let mut pieces: Vec<Vec<usize>> = vec![Vec::new(); removed.len()];
    for (ai, ri) in piece_sources(removed, added).into_iter().enumerate() {
        if let Some(ri) = ri {
            pieces[ri].push(ai);
        }
    }
    removed
        .iter()
        .zip(&pieces)
        .map(|(r, ps)| {
            let kept: Option<f64> = ps.iter().map(|&i| line_size(&added[i])).sum();
            Some((line_size(r)? - kept?).max(0.0))
        })
        .collect()
}

/// Weights for splitting one money total over the removed lines `idx` (indices into `removed`):
/// what each lost (`lost_sizes`) when they are all one kind with a known size and something was
/// lost, else one equal share each (T-27, review finding 3).
pub fn split_weights(removed: &[String], added: &[String], idx: &[usize]) -> Vec<f64> {
    let equal = vec![1.0; idx.len()];
    let Some(&first) = idx.first() else { return equal };
    if idx.iter().any(|&i| base_kind(&removed[i]) != base_kind(&removed[first])) {
        return equal;
    }
    let lost = lost_sizes(removed, added);
    match idx.iter().map(|&i| lost[i]).collect::<Option<Vec<f64>>>() {
        Some(v) if v.iter().sum::<f64>() > 1e-9 => v,
        _ => equal,
    }
}

/// Whether vanilla on `sender` was shown `line` (a removed line of its edit) as its partner's, so
/// it counted that line's loss in its `owed`: the host's plain lines and every `p ` line, not the
/// sender's own `g ` lines (see `guest_line_prefix`). `owner` is the builder of the removed copy
/// (`OwnerBook::removal_owners`).
fn shown_as_partner(line: &str, owner: Option<u8>, sender: u8, shared: bool) -> bool {
    if !line.starts_with("p ") {
        return true;
    }
    match owner {
        Some(o) if o == sender => false,
        Some(GROUP) => false,
        Some(o) if o == ORPHAN || parked_slot(o).is_some() => true,
        _ => !shared,
    }
}

/// Split the refund vanilla gives "the partner" (one total, `gift`) for guest builds the host's
/// own edit removed (T-27): over every removed guest line by what it lost (`split_weights`). The
/// share of a line whose builder is an active guest goes to that guest; a departed or unknown
/// builder's share goes to nobody, except that with no builder known at all and one guest, that
/// guest gets it all (vanilla 2P, a restored save). Returns (guest, fraction of the total).
pub fn host_refund_shares(removed: &[(String, Option<u8>)], added: &[String], guests: &[u8]) -> Vec<(u8, f64)> {
    if removed.is_empty() {
        return Vec::new();
    }
    if guests.len() == 1 && removed.iter().all(|(_, o)| o.is_none()) {
        return vec![(guests[0], 1.0)];
    }
    let lines: Vec<String> = removed.iter().map(|(l, _)| l.clone()).collect();
    let idx: Vec<usize> = (0..lines.len()).collect();
    let w = split_weights(&lines, added, &idx);
    let total: f64 = w.iter().sum();
    let mut out: Vec<(u8, f64)> = Vec::new();
    let mut add = |o: u8, f: f64| match out.iter_mut().find(|(p, _)| *p == o) {
        Some(e) => e.1 += f,
        None => out.push((o, f)),
    };
    for ((_, o), wi) in removed.iter().zip(&w) {
        match *o {
            // A shared group build belongs to every guest: its refund is split among them.
            Some(GROUP) if !guests.is_empty() => {
                for &g in guests {
                    add(g, wi / total / guests.len() as f64);
                }
            }
            // D-24 / F16: selling an away (parked) player's build splits its refund equally among
            // every player present (the host and all active guests).
            Some(o) if parked_slot(o).is_some() => {
                let team = 1 + guests.len();
                let each = wi / total / team as f64;
                add(HOST, each);
                for &g in guests {
                    add(g, each);
                }
            }
            Some(o) if guests.contains(&o) => add(o, wi / total),
            _ => {}
        }
    }
    out
}

/// Work out what one edit from `sender` moves between wallets (T2-11, T2-16).
/// - `owed` (what vanilla on the sender counted for the partner lines its edit cut or removed)
///   is split over exactly those lines, by what each lost (review finding 3): another guest's
///   share goes to that guest, the host keeps the share of its own lines (and of lines nobody
///   knows the builder of), a departed builder's share is dropped.
/// - In shared mode a sale of another guest's build refunds the builder: the seller's own refund
///   (its money rise minus the gift it took plus the reprice it paid since its last edit) is
///   charged back and given to the builders. If that refund cannot be told apart (no known base,
///   or the same edit also builds or sells something else) the edit is refused, so no money is
///   created or lost; the guest can sell again.
/// - Both at once (T-33): in shared mode one edit can remove partner lines (counted in `owed`,
///   no money to the seller) and another guest's build (shown to the seller as its own, so its
///   refund went to the seller). The `owed` split covers the first; the sale check runs on the
///   rest (the lines `owed` did not count, and the new lines that are not pieces of counted ones).
pub fn decide_edit(
    seq: u32,
    sender: u8,
    info: &EditInfo,
    text: &str,
    owners: &OwnerBook,
    base: SaleBase,
    shared: bool,
    present_guests: &[u8],
) -> EditDecision {
    // The builder of each removed copy, in `info.removed` order: the sender's own copy of a line
    // when it has one (T-106: of two identical lines, the sender's refund takes its own).
    let rem_owner: Vec<Option<u8>> = owners.removal_owners(&info.removed, sender);
    let is_foreign = |o: Option<u8>| matches!(o, Some(o) if o != sender && is_guest_owner(o));
    let is_parked = |o: Option<u8>| matches!(o, Some(o) if parked_slot(o).is_some());
    let is_orphan = |o: Option<u8>| o == Some(ORPHAN);
    // F16 / D-24: also enter the owed-split path when an edit cuts a parked or orphaned build so
    // the host never silently pockets its `owed` (parked splits across present team; orphan drops).
    let touches_special_owed = info.owed.is_some_and(|v| v > 0.0)
        && rem_owner.iter().any(|&o| is_parked(o) || is_orphan(o));
    if !rem_owner.iter().any(|&o| is_foreign(o)) && !touches_special_owed {
        return EditDecision::Plain;
    }
    let add_to = |out: &mut Vec<(u8, f32)>, o: u8, v: f32| match out.iter_mut().find(|(p, _)| *p == o) {
        Some(e) => e.1 += v,
        None => out.push((o, v)),
    };
    let mut credit: Vec<(u8, f32)> = Vec::new();
    let mut new_text: Option<String> = None;
    let mut counted_mask = vec![false; info.removed.len()];
    if let Some(owed) = info.owed.filter(|v| *v > 0.0) {
        let counted: Vec<usize> =
            (0..info.removed.len()).filter(|&i| shown_as_partner(&info.removed[i], rem_owner[i], sender, shared)).collect();
        if counted.is_empty() {
            // Nothing here vanilla can have counted (texts that did not match): the host keeps it.
            if !shared {
                return EditDecision::Plain;
            }
        } else {
            let w = split_weights(&info.removed, &info.added, &counted);
            let total: f64 = w.iter().sum();
            let mut host_share = 0.0f32;
            for (&i, wi) in counted.iter().zip(&w) {
                counted_mask[i] = true;
                let share = (f64::from(owed) * wi / total) as f32;
                match rem_owner[i] {
                    o if is_foreign(o) => add_to(&mut credit, o.unwrap_or_default(), share),
                    // D-24 / F16: away player's build refund splits equally among present team.
                    o if is_parked(o) => {
                        let team = 1 + present_guests.len();
                        let each = share / team as f32;
                        host_share += each;
                        for &g in present_guests {
                            add_to(&mut credit, g, each);
                        }
                    }
                    // Not in the book: the host's own line (or one nobody knows the builder of).
                    None => host_share += share,
                    // A departed player's (ORPHAN) line: nobody is owed for it.
                    Some(_) => {}
                }
            }
            new_text = Some(if host_share > 0.0 { set_owed(text, host_share) } else { strip_owed(text) });
            if !shared {
                return EditDecision::Move { transfer: Transfer { seq, charge: None, credit }, text: new_text };
            }
        }
    }
    if !shared {
        // Vanilla's "not yours" guard keeps per_player guests off other guests' builds.
        return EditDecision::Plain;
    }
    // What the owed split already covers (with no sale): the edit as it is, or with its new `owed`.
    let owed_only = |credit: Vec<(u8, f32)>, text: Option<String>| {
        if credit.is_empty() && text.is_none() {
            EditDecision::Plain
        } else {
            EditDecision::Move { transfer: Transfer { seq, charge: None, credit }, text }
        }
    };
    // The sale check sees only what `owed` did not count.
    let sources = piece_sources(&info.removed, &info.added);
    let (removed, removed_owner): (Vec<String>, Vec<Option<u8>>) = info
        .removed
        .iter()
        .zip(&rem_owner)
        .zip(&counted_mask)
        .filter(|(_, c)| !**c)
        .map(|((l, o), _)| (l.clone(), *o))
        .unzip();
    let added: Vec<String> = info
        .added
        .iter()
        .zip(&sources)
        .filter(|(_, s)| !s.is_some_and(|r| counted_mask[r]))
        .map(|(l, _)| l.clone())
        .collect();
    let pairs = pair_similar(&removed, &added);
    let mut sold: Vec<u8> = Vec::new();
    let mut other_change = added.len() > pairs.iter().flatten().count();
    for (&o, p) in removed_owner.iter().zip(&pairs) {
        match (p, is_foreign(o)) {
            (None, true) => sold.push(o.unwrap_or_default()),
            (Some(_), true) => {}
            _ => other_change = true,
        }
    }
    if sold.is_empty() {
        return owed_only(credit, new_text);
    }
    if other_change {
        return EditDecision::Refuse("it sells another player's build and changes something else in the same edit");
    }
    let (Some(new), Some(old)) = (info.money, base.money) else {
        return EditDecision::Refuse("it sells another player's build and the seller's balance before it is not known");
    };
    let refund = (new - old) - (info.gtook - base.gtook) + (info.rtook - base.rtook);
    if refund <= 0.5 {
        return owed_only(credit, new_text);
    }
    let each = refund / sold.len() as f32;
    for o in sold {
        add_to(&mut credit, o, each);
    }
    EditDecision::Move { transfer: Transfer { seq, charge: Some((sender, refund)), credit }, text: new_text }
}

/// The sender's balance after a batch, from the balance before each of its edits (`bases`, in
/// order) and after the last one: after the last edit when nothing was refused; before the first
/// refused edit when only the batch's last edits were refused (the guest undoes those); else not
/// known until the guest's next edit.
pub fn balance_after_batch(bases: &[(u32, SaleBase)], last: SaleBase, refused: &[u32]) -> SaleBase {
    if refused.is_empty() {
        return last;
    }
    let mut i = bases.len();
    while i > 0 && refused.contains(&bases[i - 1].0) {
        i -= 1;
    }
    let tail = bases.len() - i;
    let in_batch = bases.iter().filter(|(s, _)| refused.contains(s)).count();
    if tail > 0 && tail == in_batch {
        bases[i].1
    } else {
        SaleBase { money: None, ..last }
    }
}

/// The transfers of a batch that vanilla (and the host) accepted.
pub fn accepted_transfers(transfers: Vec<Transfer>, refused: &[u32]) -> (Vec<Transfer>, Vec<Transfer>) {
    transfers.into_iter().partition(|t| !refused.contains(&t.seq))
}

/// The owned lists before and after the host's own change, for a host planning tick that ran
/// while a guest batch is open (review finding 4). Vanilla's board already holds the batch's
/// queued edits, so the list the tick re-derives can show the batch's new lines (seen live) and
/// lack the lines it removes, next to the host's change. Those are the batch's, measured when it
/// finishes: the new lines are left out of both lists, the removed ones are kept in `after`.
/// A removed line already gone from both lists (vanilla applied the batch's removal before the
/// tick read its list: a guest refunding its own build) is put in both, so the host's change
/// leaves its builder in the book and the batch measures the removal (T-106 side finding: the
/// host never logged `batch from player N done` for a guest's own refund). Identical lines are
/// counted: the batch's new copies (those beyond `batch_base`) leave the lists, not every copy of
/// the text (B-DUP: a tick before vanilla applied a guest's copy of another player's line took the
/// older copy out, and the book lost its builder), and a removal
/// already applied is told by the copies the batch base (`batch_base`) holds beyond `tick_before`
/// (C, 2026-12-07: a guest refunding one of its two identical copies left one copy in both lists,
/// so the old "in neither list" test missed it and the batch logged nothing).
pub fn host_change_lists(
    tick_before: &[String],
    tick_after: &[String],
    batch_adds: &[String],
    batch_removes: &[String],
    batch_base: &[String],
) -> (Vec<String>, Vec<String>) {
    // Only copies beyond the base are the batch's (B-DUP): a list holding just the copy another
    // player had before (vanilla has not applied the batch yet) keeps it, so the host's tick does
    // not drop that player's copy from the book.
    let without_adds = |list: &[String]| -> Vec<String> {
        let mut take: HashMap<&str, usize> = HashMap::new();
        for a in batch_adds {
            take.entry(a.as_str()).or_insert_with(|| {
                count_of(batch_adds, a).min(count_of(list, a).saturating_sub(count_of(batch_base, a)))
            });
        }
        list.iter()
            .filter(|l| match take.get_mut(l.as_str()) {
                Some(n) if *n > 0 => {
                    *n -= 1;
                    false
                }
                _ => true,
            })
            .cloned()
            .collect()
    };
    let mut before: Vec<String> = without_adds(tick_before);
    let mut after: Vec<String> = without_adds(tick_after);
    let mut seen: HashSet<&str> = HashSet::new();
    for l in batch_removes {
        if !seen.insert(l.as_str()) {
            continue;
        }
        let mut r = count_of(batch_removes, l);
        let (b, a) = (count_of(&before, l), count_of(&after, l));
        // Removed before the tick read its list: the base holds copies `tick_before` lacks (with
        // no base copy known, a line in neither list counts as one, as before).
        let base_n = count_of(batch_base, l).max(usize::from(b == 0 && a == 0));
        let gone_already = r.min(base_n.saturating_sub(b));
        for _ in 0..gone_already {
            before.push(l.clone());
            after.push(l.clone());
        }
        r -= gone_already;
        // Removed during the tick: put back in `after`.
        for _ in 0..r.min(b.saturating_sub(a)) {
            after.push(l.clone());
        }
    }
    (before, after)
}

/// The base an open batch is measured from after the host's change (`host_before` ->
/// `host_after`, from `host_change_lists`, with `owners` already updated for it): the lines the
/// host removed leave it, so they are not the sender's. A line the host's change brought in
/// joins when the book knows its builder (a guest line the host reshaped), or when it is a piece
/// of a line the host's change removed (same kind, shared corner numbers): a cut of two builders'
/// lines leaves pieces nobody is known to own, and they are the host's change, not the sender's
/// (review finding 5). Any other new line with no builder is left for the batch (one of its
/// queued lines whose text did not match), and a line kept out once stays out on later ticks.
pub fn batch_base_after_host_tick(
    old_base: &[String],
    host_before: &[String],
    host_after: &[String],
    owners: &OwnerBook,
) -> Vec<String> {
    let host_removed: Vec<&String> = multiset_minus(host_before, host_after);
    let piece_of_removed =
        |l: &String| host_removed.iter().any(|r| line_kind(r) == line_kind(l) && similarity(r, l) > 0);
    // Identical lines are counted (T-106): a copy `host_before` held stays in the base while the
    // old base held that many copies; a copy beyond `host_before` is new.
    let counts = |list: &[String]| {
        let mut m: HashMap<String, usize> = HashMap::new();
        for l in list {
            *m.entry(l.clone()).or_insert(0) += 1;
        }
        m
    };
    let take = |m: &mut HashMap<String, usize>, l: &str| match m.get_mut(l) {
        Some(n) if *n > 0 => {
            *n -= 1;
            true
        }
        _ => false,
    };
    let (mut before_left, mut old_left) = (counts(host_before), counts(old_base));
    // A new copy joins for its builder only while the book has a copy the base does not hold yet
    // (Gemini review of v0.1.8, nit: a book copy the base held already does not let a second,
    // unknown copy in).
    let mut in_base: HashMap<String, usize> = HashMap::new();
    let mut out: Vec<String> = Vec::new();
    for l in host_after {
        let keep = if take(&mut before_left, l) {
            take(&mut old_left, l)
        } else {
            owners.count(l) > in_base.get(l.as_str()).copied().unwrap_or(0) || piece_of_removed(l)
        };
        if keep {
            *in_base.entry(l.clone()).or_insert(0) += 1;
            out.push(l.clone());
        }
    }
    out
}

/// The owner book as an open batch's Plans must show it (`owners_for_plans`): what `finish_batch`
/// will record, worked out now on a copy (vanilla sends the batch's Plan inside its coop tick,
/// before `finish_batch`). `before` = the batch base, `removes` = the batch's removed lines,
/// `owned` = the owned list now, `board` = the Plan's board lines, `actor` = the sender (`ORPHAN`
/// for an orphaned batch). None when the owned list has not changed from the base (the book as it
/// is). Removals count too (A): a guest's refund of one of two identical copies leaves the other
/// copy's builder in place, not the refunder.
pub fn batch_plan_book(
    owners: &OwnerBook,
    before: &[String],
    removes: &[String],
    owned: &[String],
    board: &[String],
    actor: u8,
) -> Option<OwnerBook> {
    // The effective base first: a batch removal of a `board_tracked` line the list never held
    // changes the book even when the list did not change (Gemini review of v0.1.8, nit).
    let eff_before = owners.batch_effective_before(before, removes, board);
    if multiset_minus(owned, &eff_before).is_empty() && multiset_minus(&eff_before, owned).is_empty() {
        return None;
    }
    let mut book = owners.clone();
    book.apply_change(&eff_before, owned, actor);
    Some(book)
}

/// The copies a D-24 sync of the owned list (`owned_now` -> `after`) brought in that an open
/// batch's base (`base`) must take, so `finish_batch` does not count them as the batch's: each
/// synced copy, while the base holds fewer copies of its line than `after` (copies counted:
/// Gemini review of v0.1.8, nit; a second copy of a line the base held once was left out).
pub fn synced_base_additions(base: &[String], owned_now: &[String], after: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for l in multiset_minus(after, owned_now) {
        if count_of(base, l) + count_of(&out, l) < count_of(after, l) {
            out.push(l.clone());
        }
    }
    out
}

/// Replace the `money = ` value of an edit text.
pub fn set_money(text: &str, money: f32) -> String {
    let mut out = String::with_capacity(text.len() + 4);
    for line in text.lines() {
        if value_of(line, "money").is_some() {
            out.push_str(&format!("money = {}\n", money_to_text(money)));
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// What to add to a guest's edit money, said for `guest_n` players, to have it for the host's
/// `host_n` (review finding 2). `cash_for(n)` = the stage-cash term of a guest's money for `n`
/// players (vanilla's `calc_stage_money(grant share for n, 1.0)`); the rest of the money is the
/// same in both counts. Nothing when either count is not known.
pub fn frame_offset(host_n: Option<usize>, guest_n: Option<usize>, cash_for: &dyn Fn(usize) -> f32) -> f32 {
    match (host_n, guest_n) {
        (Some(h), Some(g)) if h != g => cash_for(h) - cash_for(g),
        _ => 0.0,
    }
}

/// Sum the per-builder unit-value deltas that vanilla's `sub_1403ed700` counts: excludes parked
/// builders while `hide_parked` is true (planning under `host_controls`), because `sub_1403c7fb0`
/// fast-exits on `PARTNER_INDEX` before reading `OWNED_LINES`.
pub fn reprice_counted_total(deltas: &[(u8, f32)], hide_parked: bool) -> f32 {
    deltas
        .iter()
        .filter(|(k, _)| !(hide_parked && parked_slot(*k).is_some()))
        .map(|x| x.1)
        .sum()
}

/// Minimum unit-value delta vanilla's `sub_1403ed700` treats as a real reprice (`0x14066c284`).
pub const REPRICE_EPS: f32 = 0.01;

/// Per-builder reprice split captured in `detour_reprice_calc`, together with whether parked
/// builds were hidden from vanilla's partner index during that call (T-76 / D-24).
#[derive(Debug, Clone, PartialEq)]
pub struct RepriceSplit {
    pub deltas: Vec<(u8, f32)>,
    pub hide_parked: bool,
}

/// Outcome of attributing a host-edit reprice across active guests and parked (away) save slots
/// (T-76 / D-24).
///
/// Vanilla sign convention: a negative unit-value delta (`-34.20`, unit got cheaper inside a new
/// safe zone) is a credit (`+34.20` cash) to its builder; a positive delta (`+34.20`, zone
/// deleted) is a charge (`-34.20` cash).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RepricePlan {
    /// `(guest_pid, reprice_delta)` to add to each active guest's `COOP_REPRICE`.
    pub guest_charges: Vec<(u8, f32)>,
    /// `(save_slot, cash_delta)` to add to each parked slot's waiting money (`-v`). Only when
    /// parked builds were partner units for vanilla (`hide_parked` false, `absent_builds = locked`):
    /// vanilla's `r` then holds their share and nobody's cash moved. With `hide_parked` true vanilla
    /// paid their share to the host's own cash in the zone rebuild (`sub_14017f1f0`) or the co-op
    /// tick's batch credit, and the mod moves it there (`decide_away_credit`, v0.1.5), never here.
    pub parked_money_deltas: Vec<(u8, f64)>,
}

/// Decide whether a `detour_reprice_calc` measurement reconciles with vanilla's return value `r`
/// and should be kept for `finish_host_tick`.
///
/// Accepts both normal reprices (`vanilla_r != 0.0`) and parked-only reprices under `host_controls`
/// (`hide_parked == true`, `vanilla_r == 0.0`, at least one parked builder with `|v| >= REPRICE_EPS`).
pub fn accept_reprice_split(
    charge: u8,
    vanilla_r: f32,
    deltas: Option<Vec<(u8, f32)>>,
    hide_parked: bool,
) -> Option<RepriceSplit> {
    if charge == 0 {
        return None;
    }
    let d = deltas?;
    let has_parked_delta =
        hide_parked && d.iter().any(|&(k, v)| parked_slot(k).is_some() && v.abs() >= REPRICE_EPS);
    if vanilla_r == 0.0 && !has_parked_delta {
        return None;
    }
    let total = reprice_counted_total(&d, hide_parked);
    let ok = (total - vanilla_r).abs() <= REPRICE_EPS * vanilla_r.abs().max(1.0);
    ok.then_some(RepriceSplit { deltas: d, hide_parked })
}

/// Parked owner keys (`0xF0 | slot`) whose non-zone unit build was removed, upgraded, or moved in
/// this host tick. Vanilla's `sub_1403b9fa0` drops those unit lines from `OWNED_LINES` before
/// `sub_1403ed700` runs, producing a unit-value drop that is a sale/upgrade, not a reprice.
/// Safe zones/walls (`zone`) are not unit types `4..10` and never contribute to `FN_OWN_UNITS_VALUE`.
pub fn excluded_parked_reprice_owners(
    parked_removed: &[(String, u8)],
    parked_updated: &[(String, String, u8)],
) -> Vec<u8> {
    let mut out = Vec::new();
    for (line, po) in parked_removed {
        if base_kind(line) != "zone" && !out.contains(po) {
            out.push(*po);
        }
    }
    for (old, _, po) in parked_updated {
        if base_kind(old) != "zone" && !out.contains(po) {
            out.push(*po);
        }
    }
    out
}

/// Split a host-edit reprice across active guests and parked (away) save slots (T-76 / D-24),
/// preserving the team money invariant (`host + sum(active guests) + sum(parked)` unchanged).
pub fn plan_host_reprice(
    split: &RepriceSplit,
    guests: &[u8],
    parked_slots: &[u8],
    excluded_parked_owners: &[u8],
) -> RepricePlan {
    let mut out = RepricePlan::default();
    for &(o, v) in &split.deltas {
        if v == 0.0 || !v.is_finite() {
            continue;
        }
        if guests.contains(&o) {
            out.guest_charges.push((o, v));
        } else if let Some(slot) = parked_slot(o)
            && !split.hide_parked
            && v.abs() >= REPRICE_EPS
            && parked_slots.contains(&slot)
            && !excluded_parked_owners.contains(&o)
        {
            out.parked_money_deltas.push((slot, -f64::from(v)));
        }
    }
    out
}

/// What to do with the away (parked) builders' share of one vanilla own-value credit (T-76,
/// v0.1.5).
#[derive(Debug, Clone, PartialEq)]
pub enum AwayCredit {
    /// No away builder's unit value moved: nothing to do.
    Nothing,
    /// Move each `(owner key, d)` off the host: `LOCAL_MONEY += d`, that parked slot's money `-= d`
    /// (`d` is the unit-value change; negative = cheaper = vanilla credited the host `-d`).
    Move(Vec<(u8, f32)>),
    /// The numbers do not show vanilla paying exactly the own-value change: move nothing.
    Reject(&'static str),
}

/// T-76 (v0.1.5): vanilla's zone rebuild (`sub_14017f1f0`) and the host co-op tick's batch credit
/// (`sub_1403991b0`) do `money -= own_after - own_before`, where "own" counts the away builds the
/// mod hides from the partner index while planning under `absent_builds = host_controls`. Given one
/// bracket around such a credit:
/// - `money_delta`: the host's money change vanilla made in it;
/// - `own_delta`: vanilla's own-unit value change (`FN_OWN_UNITS_VALUE`, live index);
/// - `units_same`: the unit count did not change (no unit removed or added in the bracket);
/// - `parked`: each parked key's unit-value change, keys excluded already (`(key, d)`);
///
/// accept only when vanilla paid exactly `-own_delta`
/// (`|money_delta + own_delta| <= 0.01 * max(1, |own_delta|)`), no unit came or went, and the
/// parked total is no larger than `|own_delta|` (it is part of it).
pub fn decide_away_credit(money_delta: f64, own_delta: f64, units_same: bool, parked: &[(u8, f32)]) -> AwayCredit {
    if !money_delta.is_finite() || !own_delta.is_finite() {
        return AwayCredit::Reject("non-finite money or own-value delta");
    }
    let moves: Vec<(u8, f32)> = parked
        .iter()
        .copied()
        .filter(|&(k, d)| parked_slot(k).is_some() && d.is_finite() && d.abs() >= REPRICE_EPS)
        .collect();
    if moves.is_empty() {
        return AwayCredit::Nothing;
    }
    if !units_same {
        return AwayCredit::Reject("the unit count changed");
    }
    let eps = f64::from(REPRICE_EPS);
    if (money_delta + own_delta).abs() > eps * own_delta.abs().max(1.0) {
        return AwayCredit::Reject("the host's money change is not minus the own-value change");
    }
    let total: f64 = moves.iter().map(|&(_, d)| f64::from(d)).sum();
    if !total.is_finite() || total.abs() > own_delta.abs() + eps {
        return AwayCredit::Reject("the away value change is larger than the own-value change");
    }
    AwayCredit::Move(moves)
}

/// Per-key change between two `(key, value)` measurements, for the keys in both and not in
/// `excluded` (a key that appears or disappears is a build added or removed, not a reprice).
pub fn keyed_deltas(before: &[(u8, f32)], after: &[(u8, f32)], excluded: &[u8]) -> Vec<(u8, f32)> {
    after
        .iter()
        .filter(|(k, _)| !excluded.contains(k))
        .filter_map(|&(k, v)| before.iter().find(|b| b.0 == k).map(|b| (k, v - b.1)))
        .collect()
}

/// B-REPRICE (T-119): owner keys whose `(line, owner key)` unit lines differ between two owned
/// lists (a line added, removed, or moved to another builder), in first-seen order. Identical lines
/// are counted as copies. Zones and walls (`zone` lines) are left out: they are not units (types
/// 4..10, `excluded_parked_reprice_owners`), so a zone cut or sold around someone's garrison is
/// still that garrison's reprice (review finding 2).
pub fn owners_with_changed_lines(before: &[(String, u8)], after: &[(String, u8)]) -> Vec<u8> {
    let unit = |e: &&(String, u8)| base_kind(&e.0) != "zone";
    let mut left: Vec<&(String, u8)> = after.iter().filter(unit).collect();
    let mut out = Vec::new();
    for e in before.iter().filter(unit) {
        match left.iter().position(|a| *a == e) {
            Some(i) => {
                left.remove(i);
            }
            None if !out.contains(&e.1) => out.push(e.1),
            None => {}
        }
    }
    for a in left {
        if !out.contains(&a.1) {
            out.push(a.1);
        }
    }
    out
}

/// B-REPRICE (T-119): who a guest batch is settled for (`guest_batch_reprice`).
#[derive(Debug, Clone, Copy)]
pub struct BatchReprice<'a> {
    /// The batch's sender, `ORPHAN` when it left before the batch finished (`batch_reprice_sender`).
    pub sender: u8,
    /// Present guests.
    pub guests: &'a [u8],
    /// Owner keys whose unit lines the batch added, removed or re-owned (`owners_with_changed_lines`).
    pub touched: &'a [u8],
    /// `ownership_mode = shared`: every present guest's line is the sender's own (`g `).
    pub shared: bool,
    /// Away builds are hidden from the partner index (`host_controls_parked_in_planning`).
    pub hide_parked: bool,
    /// Save slots that have parked money (the co-op save's parked map keys).
    pub parked_slots: &'a [u8],
}

/// B-REPRICE (T-119): what the OTHER builders owe for a guest batch that changed their unit values,
/// from the per-builder unit values before (`base`, the last check) and after the batch (`now`).
/// Vanilla charges a unit's owner whenever someone else's edit changes the unit's value; after a
/// guest batch it re-takes its partner base without billing (0x14039c203), which is only right
/// while the sender is the only partner (2P). The sign is the host-edit reprice's (`+d` = dearer =
/// a charge, `-d` = a credit):
/// - `guest_charges`: `(guest, d)` to add to that present guest's `COOP_REPRICE`;
/// - `parked_money_deltas`: `(slot, -d)` to add to an away slot's money, only while away builds
///   are partner units (`hide_parked` false, `absent_builds = locked`), as `plan_host_reprice`
///   does for a host edit (review finding 4). Hidden ones are the host's own: vanilla charged the
///   host (0x14039bf8f) and the D-24 bracket moves it.
///
/// Never charged:
/// - a present guest when there are fewer than two (2P: the only guest is the sender);
/// - a present guest in shared mode: its lines are `g ` on the sender (`guest_line_prefix`), whose
///   own zone rebuild (`money -= own_after - own_before`) paid already (review finding 1);
/// - the `sender` (its own vanilla charged it locally);
/// - the host (its own units are not in the owned list; vanilla charged them at 0x14039bf8f),
///   `ORPHAN`, `GROUP` (a `g ` line on every guest), unknown, a guest not present, a parked key with
///   no parked money;
/// - keys in `touched` (the batch added, removed or re-owned their unit lines: a sale or a move);
/// - keys missing from either measure, and `|d| < REPRICE_EPS`.
pub fn guest_batch_reprice(base: &[(u8, f32)], now: &[(u8, f32)], b: &BatchReprice) -> RepricePlan {
    let mut out = RepricePlan::default();
    if base.is_empty() {
        return out;
    }
    let charge_guests = b.guests.len() >= 2 && !b.shared;
    for (k, d) in keyed_deltas(base, now, b.touched) {
        if k == b.sender || k == HOST || !d.is_finite() || d.abs() < REPRICE_EPS {
            continue;
        }
        if let Some(slot) = parked_slot(k) {
            if !b.hide_parked && b.parked_slots.contains(&slot) {
                out.parked_money_deltas.push((slot, -f64::from(d)));
            }
        } else if charge_guests && b.guests.contains(&k) {
            out.guest_charges.push((k, d));
        }
    }
    out
}

/// B-REPRICE review finding 3: the per-builder base is empty after a board-save Continue
/// (`apply_after_resume`) or a stage reset, and a batch measured from no base charges nobody. Take
/// it right before vanilla applies a batch when there is none.
pub fn reprice_base_needs_seed(batch_may_apply: bool, base: &[(u8, f32)]) -> bool {
    batch_may_apply && base.is_empty()
}

/// B-REPRICE review finding 5: vanilla re-takes 0x734310 only in its batch branch (0x14039bfac..
/// 0x14039c203, behind the edit flag 0x7345a8 that only a fed edit sets). A batch with nothing fed
/// (every edit refused by the host) is neither settled nor rebased, so the base stays in step.
pub fn batch_settles_reprice(fed: usize) -> bool {
    fed > 0
}

/// B-REPRICE review finding 6: the sender key a batch is settled with. A batch whose sender left
/// before it finished is nobody's (`finish_batch`), so a newcomer in that slot is charged like
/// anyone else.
pub fn batch_reprice_sender(sender: u8, orphaned: bool) -> u8 {
    if orphaned { ORPHAN } else { sender }
}

/// What to do with vanilla's guest-unit reprice of a host edit when the per-builder split was not
/// accepted (`reprice_split` is `None`), T-85 (v0.1.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnsplitReprice {
    /// The edit removed or sold an away (parked) build: vanilla's reprice is (part of) that build's
    /// units leaving the guest set, not a reprice anyone owes. Nobody is charged; debug line only.
    ParkedEdit,
    /// The mod's own per-builder measure of the same call shows no present guest's units changed
    /// value: vanilla's reprice is away units it still counted at its last base (the first host
    /// edit after a player left: their units are hidden now, so vanilla sees them vanish). Nobody
    /// is charged; debug line only.
    NoGuestChange,
    /// One guest in the game: it is all theirs.
    SoleGuest(u8),
    /// Several guests and no way to split it: nobody is charged, WARN.
    Warn,
}

/// T-85: decide `UnsplitReprice`.
/// - `parked_removed`: the host's edit removed at least one away build line
///   (`HostChange::parked_removed`);
/// - `deltas`: the per-builder value changes `detour_reprice_calc` measured for this reprice and
///   could not match to vanilla's total (`None` = not measured). A guest missing from it is 0.
///
/// Both quiet cases are checked before the one-guest rule: with one guest and an away build's
/// units leaving vanilla's view, the whole away value would otherwise be charged (negative: paid)
/// to that guest, which breaks the team total.
pub fn unsplit_reprice(guests: &[u8], parked_removed: bool, deltas: Option<&[(u8, f32)]>) -> UnsplitReprice {
    if parked_removed {
        return UnsplitReprice::ParkedEdit;
    }
    let guest_delta = |g: u8| deltas.and_then(|d| d.iter().find(|e| e.0 == g)).map_or(0.0, |e| e.1);
    if deltas.is_some() && guests.iter().all(|&g| guest_delta(g).abs() < REPRICE_EPS) {
        return UnsplitReprice::NoGuestChange;
    }
    if let [g] = guests {
        UnsplitReprice::SoleGuest(*g)
    } else {
        UnsplitReprice::Warn
    }
}

/// Which of a guest's planning values a money move changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoneyField {
    Gift,
    Reprice,
}

/// The money moves of a finished batch's accepted transfers, for the guests in the game. When the
/// sender left before the batch finished (`sender_present` false), its slot may already hold a
/// newcomer: nothing is charged there (review finding 4). Refunds owed to other guests for their
/// builds the sender's edits removed still stand; the board kept those edits.
pub fn batch_money_moves(transfers: &[Transfer], sender: u8, sender_present: bool, guests: &[u8]) -> Vec<(u8, MoneyField, f32)> {
    let mut out = Vec::new();
    for t in transfers {
        if let Some((p, amt)) = t.charge
            && guests.contains(&p)
            && (sender_present || p != sender)
        {
            out.push((p, MoneyField::Reprice, amt));
        }
        for &(o, amt) in &t.credit {
            if o != HOST && guests.contains(&o) && (sender_present || o != sender) {
                out.push((o, MoneyField::Gift, amt));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn away_credit_accepts_the_live_t76_zone() {
        // v0.1.4 live test 1: the host (no own builds) drew a zone over away P4's garrison; in the
        // zone rebuild vanilla's own value fell 34.20 and it paid the host +34.20.
        let p4 = parked_owner(3);
        let d = decide_away_credit(34.20, -34.20, true, &[(p4, -34.20)]);
        assert_eq!(d, AwayCredit::Move(vec![(p4, -34.20)]));
        // A deleted zone the other way round: the host was charged, the charge moves to P4.
        assert_eq!(decide_away_credit(-34.20, 34.20, true, &[(p4, 34.20)]), AwayCredit::Move(vec![(p4, 34.20)]));
        // Within the tolerance (f32 rounding of the money).
        assert!(matches!(decide_away_credit(34.2042, -34.20, true, &[(p4, -34.20)]), AwayCredit::Move(_)));
    }

    #[test]
    fn away_credit_rejects_a_money_mismatch() {
        let p4 = parked_owner(3);
        // v0.1.4's measure: no money change in the window, so it was not vanilla's credit.
        assert!(matches!(decide_away_credit(0.0, -34.20, true, &[(p4, -34.20)]), AwayCredit::Reject(_)));
        // Something else moved money in the same call.
        assert!(matches!(decide_away_credit(34.20 - 25.0, -34.20, true, &[(p4, -34.20)]), AwayCredit::Reject(_)));
        // Wrong sign.
        assert!(matches!(decide_away_credit(-34.20, -34.20, true, &[(p4, -34.20)]), AwayCredit::Reject(_)));
    }

    #[test]
    fn away_credit_rejects_a_unit_count_change() {
        let p4 = parked_owner(3);
        assert!(matches!(decide_away_credit(34.20, -34.20, false, &[(p4, -34.20)]), AwayCredit::Reject(_)));
    }

    #[test]
    fn away_credit_rejects_non_finite_money_or_own_delta() {
        let p4 = parked_owner(3);
        for (m, o) in [
            (f64::NAN, -34.20),
            (34.20, f64::NAN),
            (f64::NAN, f64::NAN),
            (f64::INFINITY, f64::NEG_INFINITY),
            (f64::NEG_INFINITY, f64::INFINITY),
            (f64::INFINITY, -34.20),
            (34.20, f64::NEG_INFINITY),
        ] {
            assert!(
                matches!(decide_away_credit(m, o, true, &[(p4, -34.20)]), AwayCredit::Reject(_)),
                "m={m}, o={o}"
            );
            assert!(
                matches!(decide_away_credit(m, o, true, &[]), AwayCredit::Reject(_)),
                "empty parked m={m}, o={o}"
            );
        }
    }

    #[test]
    fn away_credit_rejects_parked_larger_than_own() {
        let p4 = parked_owner(3);
        // The host's own units got dearer by 10 while P4's got 34.20 cheaper: vanilla paid +24.20,
        // which is not all P4's; nothing is moved rather than guessing.
        assert!(matches!(decide_away_credit(24.20, -24.20, true, &[(p4, -34.20)]), AwayCredit::Reject(_)));
    }

    #[test]
    fn away_credit_mixed_host_and_away() {
        let (p3, p4) = (parked_owner(2), parked_owner(3));
        // Host's own garrison -15.80, P4 -34.20, P3 (away too) -0.004 (below eps), a guest key
        // (not parked) never moves: vanilla paid +50.00, only P4's 34.20 moves.
        let d = decide_away_credit(50.0, -50.0, true, &[(p3, -0.004), (p4, -34.20), (1, -12.0)]);
        assert_eq!(d, AwayCredit::Move(vec![(p4, -34.20)]));
        // Team money: host +50 by vanilla, -34.20 by the mod; P4 +34.20; total = vanilla's +50.
        let AwayCredit::Move(m) = d else { unreachable!() };
        let host: f64 = 50.0 + m.iter().map(|&(_, x)| f64::from(x)).sum::<f64>();
        let parked: f64 = m.iter().map(|&(_, x)| -f64::from(x)).sum();
        assert!((host - 15.80).abs() < 1e-4 && (host + parked - 50.0).abs() < 1e-9);
        // No parked value moved at all: nothing, whatever the money did.
        assert_eq!(decide_away_credit(-12.0, 12.0, false, &[(p4, 0.0)]), AwayCredit::Nothing);
        assert_eq!(decide_away_credit(0.0, 0.0, true, &[]), AwayCredit::Nothing);
    }

    #[test]
    fn keyed_deltas_skip_new_gone_and_excluded_keys() {
        let (p3, p4) = (parked_owner(2), parked_owner(3));
        let before = vec![(p3, 100.0), (p4, 205.2), (1, 50.0)];
        let after = vec![(p4, 171.0), (1, 40.0), (parked_owner(5), 7.0)];
        let d = keyed_deltas(&before, &after, &[1]);
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].0, p4);
        assert!((d[0].1 + 34.2).abs() < 1e-4);
    }

    #[test]
    fn unsplit_reprice_of_an_away_removal_is_skipped_quietly() {
        // T-85, v0.1.5 live2 test 2: the host deleted away P4's zone with P2 and P3 present;
        // vanilla's reprice -447.4 (minus P4's whole away value) could not be split. Quiet skip.
        let p4 = parked_owner(3);
        let live2: &[(u8, f32)] = &[(1, 0.0), (2, 0.0), (p4, 0.0)];
        assert_eq!(unsplit_reprice(&[1, 2], true, Some(live2)), UnsplitReprice::ParkedEdit);
        // With one guest the old rule would have handed that guest P4's 447.4: skipped too.
        assert_eq!(unsplit_reprice(&[1], true, None), UnsplitReprice::ParkedEdit);
        // v0.1.6 live: P4 left, then the host's first edit (a garrison placed nowhere near any
        // guest build): vanilla's reprice -583.6 = P4's units leaving its view, nobody's changed.
        assert_eq!(unsplit_reprice(&[1, 2], false, Some(live2)), UnsplitReprice::NoGuestChange);
        assert_eq!(unsplit_reprice(&[1], false, Some(&[(1, 0.004), (p4, 0.0)])), UnsplitReprice::NoGuestChange);
        // A guest's units did change and it still could not be split: as before.
        let real: &[(u8, f32)] = &[(1, -33.2), (2, 0.0), (p4, 0.0)];
        assert_eq!(unsplit_reprice(&[1, 2], false, Some(real)), UnsplitReprice::Warn);
        assert_eq!(unsplit_reprice(&[1], false, Some(real)), UnsplitReprice::SoleGuest(1));
        // Not measured: the one-guest rule and the WARN stay as they were.
        assert_eq!(unsplit_reprice(&[2], false, None), UnsplitReprice::SoleGuest(2));
        assert_eq!(unsplit_reprice(&[1, 2], false, None), UnsplitReprice::Warn);
        assert_eq!(unsplit_reprice(&[], false, None), UnsplitReprice::Warn);
    }

    /// One `(key, d)` charge with `d` close to `want`.
    fn one_charge(c: &[(u8, f32)], key: u8, want: f32) {
        assert_eq!(c.len(), 1, "{c:?}");
        assert_eq!(c[0].0, key, "{c:?}");
        assert!((c[0].1 - want).abs() < 1e-3, "{c:?}");
    }

    /// The guest charges of a batch in per-builder mode with no away slots.
    fn gbr(base: &[(u8, f32)], now: &[(u8, f32)], sender: u8, guests: &[u8], touched: &[u8]) -> Vec<(u8, f32)> {
        let b = BatchReprice { sender, guests, touched, shared: false, hide_parked: false, parked_slots: &[] };
        let p = guest_batch_reprice(base, now, &b);
        assert!(p.parked_money_deltas.is_empty(), "{p:?}");
        p.guest_charges
    }

    #[test]
    fn batch_reprice_in_shared_mode_charges_no_present_guest() {
        // Review finding 1: in shared mode P3's garrison is a `g ` line on P2 (guest_line_prefix),
        // so P2's own zone rebuild (`money -= own_after - own_before`, own = its `g` lines) already
        // paid the 27.20. Charging P3 too would take it twice (credit it twice the other way).
        let base: &[(u8, f32)] = &[(1, 400.0), (2, 136.0), (3, 50.0)];
        let now: &[(u8, f32)] = &[(1, 0.0), (2, 163.2), (3, 60.0)];
        let b = BatchReprice { sender: 1, guests: &[1, 2, 3], touched: &[1], shared: true, hide_parked: false, parked_slots: &[] };
        assert_eq!(guest_batch_reprice(base, now, &b), RepricePlan::default());
        let back = guest_batch_reprice(now, base, &b);
        assert_eq!(back, RepricePlan::default());
        // An away build is `p ` on the sender in shared mode too: its owner still pays (finding 4).
        let p3 = parked_owner(2);
        let base: &[(u8, f32)] = &[(1, 400.0), (p3, 136.0)];
        let now: &[(u8, f32)] = &[(1, 0.0), (p3, 163.2)];
        let b = BatchReprice { sender: 1, guests: &[1, 3], touched: &[1], shared: true, hide_parked: false, parked_slots: &[2] };
        let p = guest_batch_reprice(base, now, &b);
        assert!(p.guest_charges.is_empty(), "{p:?}");
        assert_eq!(p.parked_money_deltas.len(), 1, "{p:?}");
        assert_eq!(p.parked_money_deltas[0].0, 2);
        assert!((p.parked_money_deltas[0].1 + 27.2).abs() < 1e-3, "{p:?}");
    }

    #[test]
    fn batch_reprice_charges_away_units_only_when_they_are_partner_units() {
        // Review finding 4: under `absent_builds = locked` an away build is a partner unit on the
        // host (not charged by v150) and `p ` on the sender (not charged there): its slot pays, the
        // way `plan_host_reprice` charges it for a host edit. P3 (slot 2) is away; P2 is the only
        // present guest, so this is not 2P either.
        let p3 = parked_owner(2);
        let base: &[(u8, f32)] = &[(1, 400.0), (p3, 136.0)];
        let now: &[(u8, f32)] = &[(1, 0.0), (p3, 163.2)];
        let locked = BatchReprice { sender: 1, guests: &[1], touched: &[1], shared: false, hide_parked: false, parked_slots: &[2] };
        let p = guest_batch_reprice(base, now, &locked);
        assert!(p.guest_charges.is_empty(), "{p:?}");
        assert_eq!(p.parked_money_deltas.len(), 1, "{p:?}");
        assert_eq!(p.parked_money_deltas[0].0, 2);
        assert!((p.parked_money_deltas[0].1 + 27.2).abs() < 1e-3, "{p:?}");
        // Cheaper: credited.
        let p = guest_batch_reprice(now, base, &locked);
        assert!((p.parked_money_deltas[0].1 - 27.2).abs() < 1e-3, "{p:?}");
        // `host_controls` in planning: hidden builds are the host's own; v150 and the D-24 bracket
        // handle them, never here.
        let hidden = BatchReprice { hide_parked: true, ..locked };
        assert_eq!(guest_batch_reprice(base, now, &hidden), RepricePlan::default());
        // No parked money for that slot, the batch touched its lines, or below the epsilon: nothing.
        let no_slot = BatchReprice { parked_slots: &[5], ..locked };
        assert_eq!(guest_batch_reprice(base, now, &no_slot), RepricePlan::default());
        let touched = [1, p3];
        let sold = BatchReprice { touched: &touched, ..locked };
        assert_eq!(guest_batch_reprice(base, now, &sold), RepricePlan::default());
        assert_eq!(guest_batch_reprice(base, &[(1, 0.0), (p3, 136.005)], &locked), RepricePlan::default());
        // 2P (one guest, nothing away): unchanged.
        let two = BatchReprice { parked_slots: &[], ..locked };
        assert_eq!(guest_batch_reprice(&[(1, 136.0)], &[(1, 163.2)], &two), RepricePlan::default());
    }

    #[test]
    fn batch_reprice_orphaned_batch_charges_a_newcomer_in_the_senders_slot() {
        // Review finding 6: P2 (pid 1) left while its batch waited; a newcomer took pid 1. The
        // batch was not the newcomer's, so the newcomer's repriced units are charged like anyone's.
        assert_eq!(batch_reprice_sender(1, true), ORPHAN);
        assert_eq!(batch_reprice_sender(1, false), 1);
        let base: &[(u8, f32)] = &[(1, 136.0), (2, 50.0)];
        let now: &[(u8, f32)] = &[(1, 163.2), (2, 50.0)];
        one_charge(&gbr(base, now, batch_reprice_sender(1, true), &[1, 2], &[ORPHAN]), 1, 27.2);
        assert!(gbr(base, now, batch_reprice_sender(1, false), &[1, 2], &[]).is_empty());
    }

    #[test]
    fn batch_reprice_base_is_seeded_before_a_batch_when_empty() {
        // Review finding 3: after a board-save Continue or a stage reset the base is empty, and a
        // batch measured from no base charges nothing (+27.20 created).
        assert!(gbr(&[], &[(1, 0.0), (2, 163.2)], 1, &[1, 2], &[1]).is_empty());
        // So it is taken right before vanilla applies a batch, when there is none.
        assert!(reprice_base_needs_seed(true, &[]));
        assert!(!reprice_base_needs_seed(true, &[(2, 136.0)]));
        assert!(!reprice_base_needs_seed(false, &[]));
    }

    #[test]
    fn batch_reprice_settles_only_when_vanilla_applied_edits() {
        // Review finding 5: with every edit refused by the host (`fed == 0`) vanilla skips its batch
        // branch and keeps 0x734310; the mod keeps its base too (no settle, no rebase).
        assert!(!batch_settles_reprice(0));
        assert!(batch_settles_reprice(1));
        assert!(batch_settles_reprice(3));
    }

    #[test]
    fn batch_reprice_charges_the_other_guest_whose_garrison_got_dearer() {
        // T-119 live (v0.1.8 dup2): P3 (pid 2) placed a garrison inside P2's (pid 1) zone for 136.00;
        // P2 sold the zone, the garrison is outside every safe zone now: x 1.2 = 163.20. P2's own
        // value fell (its zone went; P2 is the sender, touched as well), P4 (pid 3) did not move.
        let base: &[(u8, f32)] = &[(1, 400.0), (2, 136.0), (3, 50.0)];
        let now: &[(u8, f32)] = &[(1, 0.0), (2, 163.2), (3, 50.0)];
        let c = gbr(base, now, 1, &[1, 2, 3], &[1]);
        one_charge(&c, 2, 27.2);
        // Not even the sender's own change when its lines were left alone: its vanilla paid.
        let c = gbr(base, now, 1, &[1, 2, 3], &[]);
        one_charge(&c, 2, 27.2);
        // The host (0) never: its units are not in the owned list, and if a key 0 ever shows up,
        // vanilla's co-op tick charged it at 0x14039bf8f.
        let with_host: &[(u8, f32)] = &[(0, 10.0), (1, 400.0), (2, 136.0)];
        let host_now: &[(u8, f32)] = &[(0, 99.0), (1, 0.0), (2, 163.2)];
        one_charge(&gbr(with_host, host_now, 1, &[1, 2], &[1]), 2, 27.2);
    }

    #[test]
    fn batch_reprice_credits_the_other_guest_whose_garrison_got_cheaper() {
        // Reverse: P2 redraws a zone around P3's garrison: 163.20 -> 136.00, P3 is credited.
        let base: &[(u8, f32)] = &[(1, 0.0), (2, 163.2)];
        let now: &[(u8, f32)] = &[(1, 400.0), (2, 136.0)];
        let c = gbr(base, now, 1, &[1, 2, 3], &[1]);
        one_charge(&c, 2, -27.2);
        // P4 sends the batch: both P2 and P3 can be repriced at once.
        let base: &[(u8, f32)] = &[(1, 100.0), (2, 163.2), (3, 0.0)];
        let now: &[(u8, f32)] = &[(1, 120.0), (2, 136.0), (3, 300.0)];
        let c = gbr(base, now, 3, &[1, 2, 3], &[3]);
        assert_eq!(c.len(), 2, "{c:?}");
        assert_eq!((c[0].0, c[1].0), (1, 2));
        assert!((c[0].1 - 20.0).abs() < 1e-3 && (c[1].1 + 27.2).abs() < 1e-3, "{c:?}");
    }

    #[test]
    fn batch_reprice_skips_sender_parked_orphan_unknown_and_touched_keys() {
        let p4 = parked_owner(3);
        let unknown = 0xFE;
        let base: &[(u8, f32)] = &[(1, 10.0), (2, 136.0), (p4, 50.0), (ORPHAN, 70.0), (unknown, 5.0), (GROUP, 8.0)];
        let now: &[(u8, f32)] = &[(1, 30.0), (2, 163.2), (p4, 60.0), (ORPHAN, 84.0), (unknown, 6.0), (GROUP, 9.6)];
        // Only P3 (2): the sender (1), away P4, ORPHAN, unknown and GROUP are never charged here.
        one_charge(&gbr(base, now, 1, &[1, 2], &[]), 2, 27.2);
        // P3's lines were changed by the batch (its line removed, added or moved to another
        // builder): a sale or a move, not a reprice.
        assert!(gbr(base, now, 1, &[1, 2], &[2]).is_empty());
        // A key that appears or disappears is a build added or removed: never a reprice.
        assert!(gbr(&[(1, 10.0)], &[(1, 30.0), (2, 163.2)], 1, &[1, 2], &[]).is_empty());
        assert!(gbr(&[(1, 10.0), (2, 136.0)], &[(1, 30.0)], 1, &[1, 2], &[]).is_empty());
        // A guest who is not in the game (left, slot empty) is not charged.
        assert!(gbr(base, now, 1, &[1, 3], &[]).is_empty());
        // No last check (base cleared on a load): nothing.
        assert!(gbr(&[], now, 1, &[1, 2], &[]).is_empty());
        // Non-finite measure: nothing.
        assert!(gbr(&[(2, 136.0)], &[(2, f32::NAN)], 1, &[1, 2], &[]).is_empty());
    }

    #[test]
    fn batch_reprice_never_fires_with_one_guest() {
        // 2P: the only guest is the sender; vanilla 2P re-takes the base unbilled, so does the mod.
        let base: &[(u8, f32)] = &[(1, 136.0)];
        let now: &[(u8, f32)] = &[(1, 163.2)];
        assert!(gbr(base, now, 1, &[1], &[]).is_empty());
        // Even if another key's value moved (an away or a departed builder's), one guest = never.
        let base: &[(u8, f32)] = &[(1, 136.0), (2, 136.0)];
        let now: &[(u8, f32)] = &[(1, 163.2), (2, 163.2)];
        assert!(gbr(base, now, 1, &[1], &[]).is_empty());
        assert!(gbr(base, now, 1, &[2], &[]).is_empty());
        assert!(gbr(base, now, 1, &[], &[]).is_empty());
    }

    #[test]
    fn batch_reprice_ignores_deltas_below_the_epsilon() {
        let base: &[(u8, f32)] = &[(1, 10.0), (2, 136.0), (3, 50.0)];
        let now: &[(u8, f32)] = &[(1, 30.0), (2, 136.005), (3, 49.995)];
        assert!(gbr(base, now, 1, &[1, 2, 3], &[]).is_empty());
        // At the epsilon it counts (vanilla's 0x14066c284 threshold).
        let c = gbr(&[(2, 0.0)], &[(2, 0.02)], 1, &[1, 2], &[]);
        one_charge(&c, 2, 0.02);
    }

    #[test]
    fn owners_with_changed_lines_finds_added_removed_and_reowned() {
        let kl = |v: &[(&str, u8)]| v.iter().map(|&(l, k)| (l.to_string(), k)).collect::<Vec<_>>();
        const T: &str = "p turret = 1 4 4";
        const G: &str = "p garrison = 3 3 1";
        const U: &str = "p turret = 1 9 9";
        // Nothing changed.
        let before = kl(&[(T, 1), (G, 2)]);
        assert!(owners_with_changed_lines(&before, &before).is_empty());
        // P2 sold its turret: only P2 is touched, P3's garrison line is the same line, same builder.
        assert_eq!(owners_with_changed_lines(&before, &kl(&[(G, 2)])), vec![1]);
        // P2 placed a turret: P2 touched.
        assert_eq!(owners_with_changed_lines(&kl(&[(G, 2)]), &before), vec![1]);
        // A line moved to another builder: both touched.
        assert_eq!(owners_with_changed_lines(&before, &kl(&[(T, 1), (G, 3)])), vec![2, 3]);
        // Identical copies counted: P3's second copy of the turret went.
        assert_eq!(owners_with_changed_lines(&kl(&[(U, 1), (U, 2)]), &kl(&[(U, 1)])), vec![2]);
    }

    #[test]
    fn owners_with_changed_lines_ignores_zones_and_walls() {
        // Review finding 2: zones and walls are not units (types 4..10, as in
        // `excluded_parked_reprice_owners`): P2 cutting P3's zone Z3 leaves P3's garrison G3 outside
        // every zone (136 -> 163.20). That is a reprice of G3, so P3 is not "touched".
        let kl = |v: &[(&str, u8)]| v.iter().map(|&(l, k)| (l.to_string(), k)).collect::<Vec<_>>();
        const Z3: &str = "p zone = 3 1 1 5 1 5 5 1 1 1";
        const Z3_CUT: &str = "p zone = 3 1 1 2 1 2 2 1 1 1";
        const W: &str = "p zone = 2 9 9 9 12";
        const G3: &str = "p garrison = 3 3 1";
        let before = kl(&[(Z3, 2), (G3, 2)]);
        assert!(owners_with_changed_lines(&before, &kl(&[(G3, 2)])).is_empty());
        assert!(owners_with_changed_lines(&before, &kl(&[(Z3_CUT, 2), (G3, 2)])).is_empty());
        // A zone drawn or a wall copy gone: still no one.
        assert!(owners_with_changed_lines(&kl(&[(G3, 2)]), &kl(&[(Z3, 1), (G3, 2)])).is_empty());
        assert!(owners_with_changed_lines(&kl(&[(W, 1), (W, 2)]), &kl(&[(W, 1)])).is_empty());
        // G3's reprice then reaches P3.
        let touched = owners_with_changed_lines(&before, &kl(&[(G3, 2)]));
        one_charge(&gbr(&[(1, 400.0), (2, 136.0)], &[(1, 0.0), (2, 163.2)], 1, &[1, 2], &touched), 2, 27.2);
        // A unit line of P3's still counts.
        assert_eq!(owners_with_changed_lines(&before, &kl(&[(Z3, 2)])), vec![2]);
    }

    const ZA: &str = "p zone = 3 11029.544 11491.918 11105.043 11552.317 11135.242 11452.659 1 1 1";
    const ZB: &str = "p zone = 3 12000.125 9000.500 12100.750 9050.250 12050.000 9100.875 1 1 1";

    fn book() -> OwnerBook {
        let mut b = OwnerBook::default();
        b.set(ZA, 1);
        b.set(ZB, 2);
        b
    }

    fn plan_text() -> String {
        format!(
            "money = 1153593344\nitem = 0 0\nwall = 1 2 3 4\ng {}\ng {}\nrefused = 4\ngift = {}\nreprice = {}\n",
            &ZA[2..],
            &ZB[2..],
            money_to_text(20.0),
            money_to_text(5.0)
        )
    }

    #[test]
    fn plan_msg_roundtrip() {
        let m = PlanMsg {
            kind: 0x0d,
            a: 7,
            b: 3,
            key: b"Boston, MA#0".to_vec(),
            flag: 1,
            text: b"money = 10\ng wall = 1 2\n".to_vec(),
        };
        let enc = m.encode();
        assert_eq!(PlanMsg::decode(&enc), Some(m.clone()));
        let mut cut = enc.clone();
        cut.pop();
        assert!(PlanMsg::decode(&cut).is_none());
    }

    #[test]
    fn start_msg_roundtrip() {
        let s = StartMsg { head: [1, 2, 3, 4, 5, 6, 7, 8], text: b"money = 1\ngmoney = 2\n".to_vec() };
        assert_eq!(StartMsg::decode(&s.encode()), Some(s));
        assert!(StartMsg::decode(&[0x07, 0, 0]).is_none());
    }

    #[test]
    fn money_bits_match_the_game() {
        // The 3P grant seen live: shown as $1,556 on screen.
        assert_eq!(money_from_text("1153593344"), Some(1555.5));
        assert_eq!(money_to_text(1555.5), "1153593344");
    }

    #[test]
    fn plan_rewrite_gives_each_guest_only_its_own_lines() {
        let b = book();
        let va = RecipientVals { ack: 3, refused: vec![2], gift: 12.5, ..Default::default() };
        let a = rewrite_plan_text(&plan_text(), 1, &b, false, &va);
        assert!(a.contains(&format!("g {}\n", &ZA[2..])));
        assert!(a.contains(&format!("{ZB}\n"))); // B's zone is not A's
        assert!(a.contains("wall = 1 2 3 4\n"));
        assert!(a.contains("refused = 2\n") && !a.contains("refused = 4"));
        assert!(a.contains(&format!("gift = {}\n", money_to_text(12.5))));
        assert!(!a.contains("reprice"));
        let bb = rewrite_plan_text(&plan_text(), 2, &b, false, &RecipientVals::default());
        assert!(bb.contains(&format!("g {}\n", &ZB[2..])) && bb.contains(&format!("{ZA}\n")));
        assert!(!bb.contains("refused") && !bb.contains("gift"));
    }

    #[test]
    fn shared_mode_shows_every_guest_line_as_own_but_not_orphans() {
        let mut b = book();
        b.orphan_player(2);
        let t = rewrite_plan_text(&plan_text(), 1, &b, true, &RecipientVals::default());
        assert!(t.contains(&format!("g {}\n", &ZA[2..])));
        assert!(t.contains(&format!("{ZB}\n"))); // orphaned: nobody edits it
        let mut b2 = book();
        b2.set(ZB, 2);
        let t2 = rewrite_plan_text(&plan_text(), 1, &b2, true, &RecipientVals::default());
        assert!(t2.contains(&format!("g {}\n", &ZB[2..])));
    }

    #[test]
    fn restored_gmoney_is_per_guest() {
        let t = "money = 1\ngmoney = 99\n";
        let v = RecipientVals { restore_cash: Some(300.0), ..Default::default() };
        assert_eq!(rewrite_plan_text(t, 1, &OwnerBook::default(), false, &v), format!("money = 1\ngmoney = {}\n", money_to_text(300.0)));
        // Without a restore value vanilla's gmoney (every guest's cash together) is dropped.
        assert_eq!(rewrite_plan_text(t, 1, &OwnerBook::default(), false, &RecipientVals::default()), "money = 1\n");
        // A stage-start resume has no vanilla gmoney: the guest's own is added.
        assert_eq!(
            rewrite_plan_text("money = 1\n", 2, &OwnerBook::default(), false, &v),
            format!("money = 1\ngmoney = {}\n", money_to_text(300.0))
        );
    }

    #[test]
    fn parked_and_group_owners() {
        assert_eq!(parked_slot(parked_owner(3)), Some(3));
        assert_eq!(parked_slot(ORPHAN), None);
        assert_eq!(parked_slot(GROUP), None);
        assert!(is_guest_owner(1) && is_guest_owner(7));
        assert!(!is_guest_owner(HOST) && !is_guest_owner(ORPHAN) && !is_guest_owner(GROUP) && !is_guest_owner(parked_owner(2)));
        let mut b = OwnerBook::default();
        b.set(ZA, parked_owner(3));
        b.set(ZB, GROUP);
        for shared in [false, true] {
            for who in [1u8, 2] {
                let t = rewrite_plan_text(&plan_text(), who, &b, shared, &RecipientVals::default());
                // A parked build is locked for everyone; a group build is every guest's own.
                assert!(t.contains(&format!("{ZA}\n")), "{t}");
                assert!(t.contains(&format!("g {}\n", &ZB[2..])), "{t}");
            }
        }
        // D-24 / F16: selling a parked build splits its refund equally among every present player
        // (host + active guests); a group build splits among active guests.
        assert!(!shown_as_partner(ZB, b.get(ZB), 1, false));
        assert!(shown_as_partner(ZA, b.get(ZA), 1, true));
        let shares = host_refund_shares(&[(ZB.to_string(), Some(GROUP))], &[], &[1, 2]);
        assert_eq!(shares.len(), 2);
        assert!((shares.iter().map(|s| s.1).sum::<f64>() - 1.0).abs() < 1e-9);
        let parked_shares = host_refund_shares(&[(ZA.to_string(), Some(parked_owner(3)))], &[], &[1, 2]);
        assert_eq!(parked_shares.len(), 3);
        assert_eq!(parked_shares.iter().map(|(p, _)| *p).collect::<Vec<_>>(), vec![HOST, 1, 2]);
        for &(_, frac) in &parked_shares {
            assert!((frac - 1.0 / 3.0).abs() < 1e-9);
        }
        // Host alone (no guests present): host gets 100% of the parked refund.
        assert_eq!(
            host_refund_shares(&[(ZA.to_string(), Some(parked_owner(3)))], &[], &[]),
            vec![(HOST, 1.0)]
        );
    }

    #[test]
    fn start_rewrite_uses_the_recipients_loadout_and_cash() {
        let mut l = [0u8; crate::game::LOADOUT_BYTES];
        l[8..16].copy_from_slice(&3u64.to_le_bytes()); // item 1 = 3
        let t = format!("money = 5\ng {}\ng {}\ngitem = 0 7\ngitem = 1 1\ngmoney = 42\n", &ZA[2..], &ZB[2..]);
        let out = rewrite_start_text(&t, 2, &book(), false, Some(&l), Some(1556.0));
        assert!(out.contains("gitem = 0 0\ngitem = 1 3\n"));
        assert!(out.ends_with(&format!("gmoney = {}\n", money_to_text(1556.0))));
        assert!(!out.contains("gmoney = 42"));
        assert!(out.contains(&format!("g {}\n", &ZB[2..])) && out.contains(&format!("{ZA}\n")));
        let none = rewrite_start_text(&t, 2, &book(), false, None, None);
        assert!(none.contains("gitem = 0 7") && !none.contains("gmoney"));
    }

    #[test]
    fn owner_book_tracks_adds_removes_and_moves() {
        let mut b = OwnerBook::default();
        let w1 = "p wall = 100.5 200.5 300.5 400.5".to_string();
        assert_eq!(b.apply_change(&[], std::slice::from_ref(&w1), 1), vec![]);
        assert_eq!(b.get(&w1), Some(1));
        // B moves A's wall (shared mode): the moved wall keeps A as its builder.
        let w1m = "p wall = 100.5 200.5 310.25 420.75".to_string();
        let gone = b.apply_change(std::slice::from_ref(&w1), std::slice::from_ref(&w1m), 2);
        assert_eq!(gone, vec![(w1.clone(), Some(1))]);
        assert_eq!(b.get(&w1m), Some(1));
        assert_eq!(b.get(&w1), None);
        // B's own new zone next to it is B's.
        let z = ZB.to_string();
        b.apply_change(std::slice::from_ref(&w1m), &[w1m.clone(), z.clone()], 2);
        assert_eq!(b.get(&z), Some(2));
        assert_eq!(b.lines_of(1), vec![w1m.clone()]);
        assert_eq!(b.orphan_player(1), 1);
        assert_eq!(b.get(&w1m), Some(ORPHAN));
    }

    fn base(money: f32) -> SaleBase {
        SaleBase { money: Some(money), gtook: 0.0, rtook: 0.0 }
    }

    #[test]
    fn edit_parse_and_transfers() {
        let b = book();
        let text = format!("money = {}\nitem = 0 0\n- {ZA}\n", money_to_text(400.0));
        let e = parse_edit_text(&text);
        assert_eq!(e.money, Some(400.0));
        assert_eq!(e.removed, vec![ZA.to_string()]);
        // per_player: nothing moves (vanilla's guard should not even allow it)
        assert_eq!(decide_edit(5, 2, &e, &text, &b, base(300.0), false, &[1, 2]), EditDecision::Plain);
        // shared: B sold A's zone for 100 -> B charged back 100, A credited 100
        assert_eq!(
            decide_edit(5, 2, &e, &text, &b, base(300.0), true, &[1, 2]),
            EditDecision::Move {
                transfer: Transfer { seq: 5, charge: Some((2, 100.0)), credit: vec![(1, 100.0)] },
                text: None
            }
        );
        // own line: nothing moves
        assert_eq!(decide_edit(5, 1, &e, &text, &b, base(300.0), true, &[1, 2]), EditDecision::Plain);
        // owed for cutting another guest's zone goes to that guest
        let cut = format!("money = 1\n- {ZA}\n+ p zone = 3 1 2 3 4 5 6 1 1 1\nowed = {}\n", money_to_text(30.0));
        let e2 = parse_edit_text(&cut);
        match decide_edit(6, 2, &e2, &cut, &b, SaleBase::default(), false, &[1, 2]) {
            EditDecision::Move { transfer, text: Some(t) } => {
                assert_eq!(transfer, Transfer { seq: 6, charge: None, credit: vec![(1, 30.0)] });
                assert!(!t.contains("owed"));
            }
            d => panic!("{d:?}"),
        }
    }

    #[test]
    fn owed_from_a_cut_of_host_and_guest_builds_is_split() {
        // Review finding 9: one host line and A's zone cut -> half stays owed to the host.
        let b = book();
        let host_line = "p wall = 1 2 3 4 1";
        let cut = format!("money = 1\n- {ZA}\n- {host_line}\nowed = {}\n", money_to_text(40.0));
        let e = parse_edit_text(&cut);
        match decide_edit(7, 2, &e, &cut, &b, SaleBase::default(), false, &[1, 2]) {
            EditDecision::Move { transfer, text: Some(t) } => {
                assert_eq!(transfer.credit, vec![(1, 20.0)]);
                assert!(t.contains(&format!("owed = {}", money_to_text(20.0))));
            }
            d => panic!("{d:?}"),
        }
    }

    #[test]
    fn shared_sale_refund_leaves_out_gift_and_reprice_taken() {
        // Review finding 7b: between B's edits it took a gift of 50 and paid a reprice of 20; the
        // sale itself refunded 100 (300 -> 430 = +100 +50 -20).
        let b = book();
        let text = format!(
            "money = {}\n- {ZA}\ngtook = {}\nrtook = {}\n",
            money_to_text(430.0),
            money_to_text(50.0),
            money_to_text(20.0)
        );
        let e = parse_edit_text(&text);
        assert_eq!((e.gtook, e.rtook), (50.0, 20.0));
        match decide_edit(8, 2, &e, &text, &b, base(300.0), true, &[1, 2]) {
            EditDecision::Move { transfer, .. } => {
                assert_eq!(transfer.charge, Some((2, 100.0)));
                assert_eq!(transfer.credit, vec![(1, 100.0)]);
            }
            d => panic!("{d:?}"),
        }
        assert_eq!(SaleBase::after(&e), SaleBase { money: Some(430.0), gtook: 50.0, rtook: 20.0 });
    }

    #[test]
    fn shared_sale_that_cannot_be_valued_is_refused() {
        let b = book();
        // Review finding 7a: the same edit sells A's zone and builds a new one.
        let mixed = format!("money = 1\n- {ZA}\n+ p zone = 9 77777.5 88888.5 1 1\n");
        let e = parse_edit_text(&mixed);
        assert!(matches!(decide_edit(9, 2, &e, &mixed, &b, base(300.0), true, &[1, 2]), EditDecision::Refuse(_)));
        // Review finding 7c: no known base (after a refused edit, a rescale or a stage reset).
        let text = format!("money = {}\n- {ZA}\n", money_to_text(400.0));
        let e = parse_edit_text(&text);
        assert!(matches!(decide_edit(9, 2, &e, &text, &b, SaleBase::default(), true, &[1, 2]), EditDecision::Refuse(_)));
        // A move of A's zone (similar line) is not a sale.
        let moved = format!("money = {}\n- {ZA}\n+ {}\n", money_to_text(290.0), ZA.replace("11029.544", "11030.000"));
        let e = parse_edit_text(&moved);
        assert_eq!(decide_edit(9, 2, &e, &moved, &b, base(300.0), true, &[1, 2]), EditDecision::Plain);
    }

    #[test]
    fn shared_sale_in_the_same_edit_as_an_owed_cut_still_refunds_the_builder() {
        // T-33: in shared mode B (2) removes the host's wall (vanilla counts it in `owed` = 40, no
        // money to B) and A's zone (shown to B as B's own, so its 100 refund went to B) in one
        // edit. Before the fix the owed branch returned first and B kept A's 100.
        let b = book();
        let host_line = "wall = 5 6 7 8 1";
        let text = format!("money = {}\n- {host_line}\n- {ZA}\nowed = {}\n", money_to_text(400.0), money_to_text(40.0));
        let e = parse_edit_text(&text);
        match decide_edit(10, 2, &e, &text, &b, base(300.0), true, &[1, 2]) {
            EditDecision::Move { transfer, text: Some(t) } => {
                assert_eq!(transfer.charge, Some((2, 100.0)));
                assert_eq!(transfer.credit, vec![(1, 100.0)]);
                // The host keeps the owed for its own wall.
                assert!(t.contains(&format!("owed = {}", money_to_text(40.0))));
            }
            d => panic!("{d:?}"),
        }
        // The same cut with no sale (B's balance did not rise): only the owed part.
        let flat = format!("money = {}\n- {host_line}\n- {ZA}\nowed = {}\n", money_to_text(300.0), money_to_text(40.0));
        let e = parse_edit_text(&flat);
        match decide_edit(11, 2, &e, &flat, &b, base(300.0), true, &[1, 2]) {
            EditDecision::Move { transfer, text: Some(_) } => {
                assert_eq!((transfer.charge, transfer.credit), (None, vec![]));
            }
            d => panic!("{d:?}"),
        }
        // A cut of the host's zone leaves a piece: the piece is part of the owed cut, not "something
        // else", so the sale of A's zone in the same edit is still valued.
        let hz = "zone = 3 500.125 600.250 700.375 600.250 600.500 800.625 1 1 1";
        let piece = "zone = 3 500.125 600.250 650.250 600.250 600.500 700.125 1 1 1";
        let cut = format!(
            "money = {}\n- {hz}\n- {ZA}\n+ {piece}\nowed = {}\n",
            money_to_text(400.0),
            money_to_text(25.0)
        );
        let e = parse_edit_text(&cut);
        match decide_edit(12, 2, &e, &cut, &b, base(300.0), true, &[1, 2]) {
            EditDecision::Move { transfer, .. } => {
                assert_eq!(transfer.charge, Some((2, 100.0)));
                assert_eq!(transfer.credit, vec![(1, 100.0)]);
            }
            d => panic!("{d:?}"),
        }
        // per_player is unchanged: the owed split only (A's zone counted as the partner's).
        match decide_edit(13, 2, &e, &cut, &b, base(300.0), false, &[1, 2]) {
            EditDecision::Move { transfer, .. } => assert_eq!(transfer.charge, None),
            d => panic!("{d:?}"),
        }
    }

    #[test]
    fn host_cut_lines_never_go_to_the_host() {
        // Review finding 5: the host's edit cut A's zone into a line with no shared numbers.
        let mut b = book();
        let before = vec![ZA.to_string(), ZB.to_string()];
        let piece = "p zone = 3 1.5 2.5 3.5 4.5 5.5 6.5 1 1 1".to_string();
        let after = vec![piece.clone(), ZB.to_string()];
        let removed = b.apply_change(&before, &after, HOST);
        assert_eq!(removed, vec![(ZA.to_string(), Some(1))]);
        assert_eq!(b.get(&piece), Some(1));
        // Two builders cut at once and a piece like neither: unknown, never the host's.
        let mut b = book();
        let after = vec![piece.clone()];
        b.apply_change(&before, &after, HOST);
        assert_eq!(b.get(&piece), None);
        assert!(b.lines_of(HOST).is_empty());
    }

    #[test]
    fn balance_after_a_batch_with_refusals() {
        let b = |m: f32| SaleBase { money: Some(m), gtook: 0.0, rtook: 0.0 };
        let bases = vec![(1, b(100.0)), (2, b(90.0)), (3, b(80.0))];
        let last = b(70.0);
        assert_eq!(balance_after_batch(&bases, last, &[]), last);
        // The last edit refused: the guest is back to its balance before it.
        assert_eq!(balance_after_batch(&bases, last, &[3]), b(80.0));
        assert_eq!(balance_after_batch(&bases, last, &[2, 3]), b(90.0));
        // A refused edit with accepted ones after it: not known.
        assert_eq!(balance_after_batch(&bases, last, &[2]).money, None);
    }

    #[test]
    fn batch_transfers_follow_refusals() {
        let t = |seq| Transfer { seq, charge: None, credit: vec![(1, 1.0)] };
        let (ok, dropped) = accepted_transfers(vec![t(1), t(2), t(3)], &[2]);
        assert_eq!(ok.iter().map(|t| t.seq).collect::<Vec<_>>(), vec![1, 3]);
        assert_eq!(dropped.iter().map(|t| t.seq).collect::<Vec<_>>(), vec![2]);
    }

    fn lines(v: &[&str]) -> Vec<String> {
        v.iter().map(|l| l.to_string()).collect()
    }

    // A's zone cut by the host: two corners kept, two new ones.
    const ZA_CUT: &str = "p zone = 4 11029.544 11491.918 11105.043 11552.317 11080.250 11500.125 11050.500 11470.750 1 1 1 1";
    // B's new zone, queued in B's open batch.
    const ZB_NEW: &str = "p zone = 4 13000.125 9500.250 13100.375 9500.250 13100.375 9400.500 13000.125 9400.500 1 1 1 1";
    const GB: &str = "p garrison = 10431.423 11535.510 1";

    #[test]
    fn host_cut_during_open_batch_is_not_the_senders() {
        // Review finding 4: B's batch (a new zone) is open; the host cuts A's zone in a planning
        // tick whose owned list already shows B's queued zone.
        let mut owners = book();
        let base = lines(&[ZA, ZB]);
        let tick_after = lines(&[ZA_CUT, ZB, ZB_NEW]);
        // Taken as the host's change as it stands, B's queued zone would go to A.
        let mut raw = book();
        raw.apply_change(&base, &tick_after, HOST);
        assert_eq!(raw.get(ZB_NEW), Some(1));
        let (hb, ha) = host_change_lists(&base, &tick_after, &lines(&[ZB_NEW]), &[], &base);
        assert_eq!((hb.clone(), ha.clone()), (lines(&[ZA, ZB]), lines(&[ZA_CUT, ZB])));
        let removed = owners.apply_change(&hb, &ha, HOST);
        assert_eq!(removed, vec![(ZA.to_string(), Some(1))]);
        // The cut piece stays A's; B's queued zone is not taken for a piece of A's.
        assert_eq!(owners.get(ZA_CUT), Some(1));
        assert_eq!(owners.get(ZB_NEW), None);
        let base = batch_base_after_host_tick(&base, &hb, &ha, &owners);
        assert_eq!(base, lines(&[ZA_CUT, ZB]));
        // The batch finishes: only B's own zone is B's change, nothing of A's is removed by B.
        let removed = owners.apply_change(&base, &tick_after, 2);
        assert!(removed.is_empty());
        assert_eq!(owners.get(ZB_NEW), Some(2));
        assert_eq!(owners.lines_of(1), lines(&[ZA_CUT]));
    }

    #[test]
    fn host_refund_during_open_batch_keeps_the_batch_removals() {
        // B's batch adds a garrison and sells B's own zone; the host refunds A's zone in a tick
        // that already sees both. Only A's zone is the host's change (its refund goes to A).
        let mut owners = book();
        let base = lines(&[ZA, ZB]);
        let tick_after = lines(&[GB]);
        let (hb, ha) = host_change_lists(&base, &tick_after, &lines(&[GB]), &lines(&[ZB]), &base);
        assert_eq!((hb.clone(), ha.clone()), (lines(&[ZA, ZB]), lines(&[ZB])));
        let removed = owners.apply_change(&hb, &ha, HOST);
        assert_eq!(removed, vec![(ZA.to_string(), Some(1))]);
        let base = batch_base_after_host_tick(&base, &hb, &ha, &owners);
        assert_eq!(base, lines(&[ZB]));
        let removed = owners.apply_change(&base, &tick_after, 2);
        assert_eq!(removed, vec![(ZB.to_string(), Some(2))]);
        assert_eq!(owners.get(GB), Some(2));
        assert!(owners.lines_of(1).is_empty());
    }

    #[test]
    fn batch_lines_seen_by_several_host_ticks_stay_the_batchs() {
        // Seen live: the host draws its own zone (not in the owned list) while A's batch waits;
        // several host ticks re-derive the list with A's queued zone in it.
        let mut owners = OwnerBook::default();
        let mut base: Vec<String> = Vec::new();
        let adds = lines(&[ZA]);
        for tick_before in [Vec::new(), lines(&[ZA]), lines(&[ZA])] {
            let (hb, ha) = host_change_lists(&tick_before, &lines(&[ZA]), &adds, &[], &base);
            assert!(owners.apply_change(&hb, &ha, HOST).is_empty());
            base = batch_base_after_host_tick(&base, &hb, &ha, &owners);
            assert!(base.is_empty());
        }
        // Without the batch's lines known (a text that did not match), the builder test still
        // keeps an unknown new line out of the base.
        let base2 = batch_base_after_host_tick(&[], &[], &lines(&[ZA]), &owners);
        assert!(base2.is_empty());
        owners.apply_change(&base, &lines(&[ZA]), 1);
        assert_eq!(owners.get(ZA), Some(1));
    }

    // 100 x 100 zone of player 1; the cut leaves the lower 100 x 80 piece (lost 2000).
    const A_BIG: &str = "p zone = 4 1000.5 1000.5 1100.5 1000.5 1100.5 1100.5 1000.5 1100.5 1 1 1 1";
    const A_PIECE: &str = "p zone = 4 1000.5 1000.5 1100.5 1000.5 1100.5 1080.5 1000.5 1080.5 1 1 1 1";
    // 40 x 25 zone of player 2, removed whole (lost 1000).
    const B_SMALL: &str = "p zone = 4 2000.25 2000.25 2040.25 2000.25 2040.25 2025.25 2000.25 2025.25 1 1 1 1";
    // 40 x 25 zone of a player who left (lost 1000).
    const GONE: &str = "p zone = 4 3000.75 3000.75 3040.75 3000.75 3040.75 3025.75 3000.75 3025.75 1 1 1 1";
    // The cutter's (player 3's) own zone, removed too, and its new zone.
    const C_OWN: &str = "p zone = 4 4000.125 4000.125 4010.125 4000.125 4010.125 4010.125 4000.125 4010.125 1 1 1 1";
    const C_NEW: &str = "p zone = 4 5000.625 5000.625 5300.625 5000.625 5300.625 5300.625 5000.625 5300.625 1 1 1 1";

    fn cut_book() -> OwnerBook {
        let mut b = OwnerBook::default();
        b.set(A_BIG, 1);
        b.set(B_SMALL, 2);
        b.set(GONE, ORPHAN);
        b.set(C_OWN, 3);
        b
    }

    #[test]
    fn line_sizes_from_text() {
        assert_eq!(line_size(A_BIG), Some(10_000.0));
        assert_eq!(line_size(A_PIECE), Some(8_000.0));
        assert_eq!(line_size("zone = 3 0.0 0.0 4.0 0.0 0.0 3.0 1 1 1"), Some(6.0)); // host line, no `p `
        assert_eq!(line_size(GB), Some(1.0));
        assert_eq!(line_size("p wall = 1 2 3 4"), None);
        assert_eq!(line_size("p zone = 9 1 2"), None);
        let lost = lost_sizes(&lines(&[A_BIG, B_SMALL]), &lines(&[A_PIECE, C_NEW]));
        assert_eq!(lost, vec![Some(2_000.0), Some(1_000.0)]);
    }

    #[test]
    fn owed_is_split_by_what_each_counted_line_lost() {
        // Review finding 3: player 3's zone cuts A's zone, removes B's and a departed player's
        // zone, and replaces its own zone. Vanilla on player 3 counted A, B and the departed
        // player's lines (shown as its partner's), not its own: owed 40 = 2000 + 1000 + 1000 lost.
        let b = cut_book();
        let text = format!(
            "money = 1\n- {A_BIG}\n- {B_SMALL}\n- {GONE}\n- {C_OWN}\n+ {A_PIECE}\n+ {C_NEW}\nowed = {}\n",
            money_to_text(40.0)
        );
        let e = parse_edit_text(&text);
        match decide_edit(11, 3, &e, &text, &b, SaleBase::default(), false, &[1, 2, 3]) {
            EditDecision::Move { transfer, text: Some(t) } => {
                assert_eq!(transfer.credit, vec![(1, 20.0), (2, 10.0)]); // the departed share (10) goes to nobody
                assert!(!t.contains("owed")); // no host line was cut
            }
            d => panic!("{d:?}"),
        }
        // Mixed kinds cannot be compared: one share per counted line, never the cutter's own.
        let text = format!("money = 1\n- {A_BIG}\n- {C_OWN}\n- p wall = 1 2 3 4\nowed = {}\n", money_to_text(30.0));
        let e = parse_edit_text(&text);
        match decide_edit(12, 3, &e, &text, &b, SaleBase::default(), false, &[1, 2, 3]) {
            EditDecision::Move { transfer, text: Some(t) } => {
                assert_eq!(transfer.credit, vec![(1, 15.0)]);
                assert!(t.contains(&format!("owed = {}", money_to_text(15.0)))); // the unknown wall's share stays with the host
            }
            d => panic!("{d:?}"),
        }
        // Shared mode: other guests' lines are shown to the cutter as its own, so vanilla did not
        // count them; the owed is the host's.
        let host_zone = "zone = 4 6000.5 6000.5 6010.5 6000.5 6010.5 6010.5 6000.5 6010.5 1 1 1 1";
        let text = format!("money = 1\n- {A_BIG}\n- {host_zone}\nowed = {}\n", money_to_text(8.0));
        let e = parse_edit_text(&text);
        match decide_edit(13, 3, &e, &text, &b, base(100.0), true, &[1, 2, 3]) {
            EditDecision::Move { transfer, text: Some(t) } => {
                assert!(transfer.credit.is_empty());
                assert!(t.contains(&format!("owed = {}", money_to_text(8.0))));
            }
            d => panic!("{d:?}"),
        }
    }

    #[test]
    fn host_tick_refund_split_by_value_over_every_removed_guest_line() {
        // T-27: the host's edit cut A's zone and removed B's and a departed player's zone; vanilla
        // gave one total. A lost 2000, B 1000, the departed player 1000.
        let removed = vec![
            (A_BIG.to_string(), Some(1)),
            (B_SMALL.to_string(), Some(2)),
            (GONE.to_string(), Some(ORPHAN)),
        ];
        let shares = host_refund_shares(&removed, &lines(&[A_PIECE]), &[1, 2]);
        assert_eq!(shares, vec![(1, 0.5), (2, 0.25)]);
        // Two lines of one guest and one of another: by value (10000 + 1000 vs 1000), not one
        // equal share per line (the old split gave player 1 two thirds).
        let removed = vec![
            (A_BIG.to_string(), Some(1)),
            (B_SMALL.to_string(), Some(1)),
            (GONE.to_string(), Some(2)),
        ];
        let s = host_refund_shares(&removed, &[], &[1, 2]);
        assert_eq!(s.iter().map(|x| x.0).collect::<Vec<_>>(), vec![1, 2]);
        assert!((s[0].1 - 11.0 / 12.0).abs() < 1e-9 && (s[1].1 - 1.0 / 12.0).abs() < 1e-9);
        // Unknown builder, one guest: vanilla 2P gives it all to that guest.
        let removed = vec![(A_BIG.to_string(), None)];
        assert_eq!(host_refund_shares(&removed, &[], &[2]), vec![(2, 1.0)]);
        assert!(host_refund_shares(&removed, &[], &[1, 2]).is_empty());
        // A kind with no size: equal shares.
        let removed = vec![("p wall = 1 2 3 4".to_string(), Some(1)), (B_SMALL.to_string(), Some(2))];
        assert_eq!(host_refund_shares(&removed, &[], &[1, 2]), vec![(1, 0.5), (2, 0.5)]);
    }

    #[test]
    fn host_cut_of_two_builders_during_open_batch_is_not_the_senders() {
        // Review finding 5: player 3's batch is open; the host's edit cuts A's zone in two and
        // removes B's zone. One piece pairs with A's zone; the other has two builders' lines
        // removed beside it, so the book knows no builder for it.
        let mut owners = book();
        let p1 = "p zone = 3 11029.544 11491.918 11105.043 11552.317 11070.100 11500.200 1 1 1";
        let p2 = "p zone = 3 11135.242 11452.659 11080.300 11470.400 11090.500 11460.600 1 1 1";
        let base = lines(&[ZA, ZB]);
        let tick_after = lines(&[p1, p2, ZB_NEW]);
        let (hb, ha) = host_change_lists(&base, &tick_after, &lines(&[ZB_NEW]), &[], &base);
        let removed = owners.apply_change(&hb, &ha, HOST);
        assert_eq!(removed.len(), 2);
        assert_eq!((owners.get(p1), owners.get(p2)), (Some(1), None));
        let base = batch_base_after_host_tick(&base, &hb, &ha, &owners);
        assert_eq!(base, lines(&[p1, p2])); // the host's unowned piece is in the batch's base
        // The batch finishes: only the sender's queued zone is its change.
        let removed = owners.apply_change(&base, &tick_after, 3);
        assert!(removed.is_empty());
        assert_eq!(owners.get(ZB_NEW), Some(3));
        assert_eq!(owners.get(p2), None); // still nobody's, not the sender's
        // Before the fix the piece was left out of the base and became the sender's.
        let mut old = book();
        old.apply_change(&hb, &ha, HOST);
        old.apply_change(&lines(&[p1]), &tick_after, 3);
        assert_eq!(old.get(p2), Some(3));
    }

    #[test]
    fn orphaned_batch_moves_nothing_to_the_senders_slot() {
        // Review finding 4: player 3 sold A's build (shared) and cut B's zone, then left; a
        // newcomer has slot 3 before the batch finished.
        let t = vec![
            Transfer { seq: 1, charge: Some((3, 50.0)), credit: vec![(1, 50.0)] },
            Transfer { seq: 2, charge: None, credit: vec![(2, 10.0), (HOST, 4.0)] },
        ];
        let guests = [1, 2, 3];
        assert_eq!(
            batch_money_moves(&t, 3, false, &guests),
            vec![(1, MoneyField::Gift, 50.0), (2, MoneyField::Gift, 10.0)]
        );
        assert_eq!(
            batch_money_moves(&t, 3, true, &guests),
            vec![(3, MoneyField::Reprice, 50.0), (1, MoneyField::Gift, 50.0), (2, MoneyField::Gift, 10.0)]
        );
        // A guest who left gets nothing either way.
        assert_eq!(batch_money_moves(&t, 3, true, &[3]), vec![(3, MoneyField::Reprice, 50.0)]);
    }

    #[test]
    fn money_frames_move_an_edit_into_the_hosts_count() {
        let cash_for = |n: usize| 1200.0 / n as f32;
        assert_eq!(frame_offset(Some(3), Some(4), &cash_for), 100.0);
        assert_eq!(frame_offset(Some(3), Some(3), &cash_for), 0.0);
        assert_eq!(frame_offset(Some(3), None, &cash_for), 0.0);
        assert_eq!(frame_offset(None, Some(4), &cash_for), 0.0);
        let t = format!("money = {}\nitem = 0 0\n+ {GB}\n", money_to_text(5.0));
        let out = set_money(&t, 105.0);
        assert_eq!(parse_edit_text(&out).money, Some(105.0));
        assert!(out.contains(&format!("+ {GB}\n")));
    }

    #[test]
    fn planner_slot_stage_reset_matches_vanilla() {
        let mut s = PlannerSlot {
            ack: 9,
            gift: 5.0,
            rgift: 5.0,
            gtook: 5.0,
            partner_gtook: 5.0,
            cash_known: true,
            cash_at_ms: 12_345,
            start_cash: Some(777.0),
            reprice: 3.0,
            ..Default::default()
        };
        s.add_refused(&[2, 2, 3]);
        assert_eq!(s.refused, vec![2, 3]);
        s.stage_reset();
        assert_eq!((s.ack, s.cash_known, s.cash_at_ms, s.start_cash, s.reprice, s.refused.len()), (9, false, 0, None, 0.0, 0));
        // The gift is not given twice after a retry.
        assert_eq!((s.gift, s.rgift, s.gtook, s.partner_gtook), (0.0, 0.0, 0.0, 0.0));
    }

    #[test]
    fn f16_d24_decide_edit_splits_parked_owed_across_present_team_and_drops_orphan() {
        let mut b = OwnerBook::default();
        b.set(ZA, parked_owner(3));
        b.set(ZB, ORPHAN);
        // Guest 1 cuts ONLY a parked zone (no other active guest lines): owed = 30 split across
        // host + guests [1, 2] = 10 each!
        let text = format!("money = 1\n- {ZA}\nowed = {}\n", money_to_text(30.0));
        let e = parse_edit_text(&text);
        match decide_edit(1, 1, &e, &text, &b, SaleBase::default(), false, &[1, 2]) {
            EditDecision::Move { transfer, text: Some(t) } => {
                assert_eq!(transfer.charge, None);
                assert_eq!(transfer.credit, vec![(1, 10.0), (2, 10.0)]);
                assert!(t.contains(&format!("owed = {}", money_to_text(10.0))));
            }
            d => panic!("{d:?}"),
        }
        // Guest 1 cuts ONLY an orphaned zone: owed is stripped so host does NOT pocket it.
        let text_o = format!("money = 1\n- {ZB}\nowed = {}\n", money_to_text(25.0));
        let eo = parse_edit_text(&text_o);
        match decide_edit(2, 1, &eo, &text_o, &b, SaleBase::default(), false, &[1, 2]) {
            EditDecision::Move { transfer, text: Some(t) } => {
                assert!(transfer.credit.is_empty());
                assert!(!t.contains("owed"));
            }
            d => panic!("{d:?}"),
        }
    }

    #[test]
    fn d24_host_upgrade_move_and_sell_preserve_away_ownership_until_rejoin() {
        let mut owners = OwnerBook::default();
        let g1 = "p garrison = 13707.162 9996.553 1".to_string();
        let g1_up = "p garrison = 13707.162 9996.553 2".to_string();
        let g1_moved = "p garrison = 14500.000 8800.000 2".to_string();
        let guest_line = ZB.to_string();
        owners.set(&g1, parked_owner(3));
        owners.set(&guest_line, 1);

        // 1) Host upgrades away player's garrison (vanilla drops it from OWNED_LINES).
        let ch1 = owners.apply_host_change(
            &[g1.clone(), guest_line.clone()],
            &[guest_line.clone()],
            &[g1.clone(), guest_line.clone()],
            &[g1_up.clone(), guest_line.clone()],
            &[],
            true,
            true,
        );
        assert!(ch1.parked_removed.is_empty());
        assert_eq!(ch1.parked_updated, vec![(g1.clone(), g1_up.clone(), parked_owner(3))]);
        assert_eq!(owners.get(&g1_up), Some(parked_owner(3)));
        assert_eq!(owners.get(&g1), None);

        // 2) Active guest 1 places a new line: guest batch MUST NOT prune the host-upgraded parked line.
        let guest_new = "p wall = 10.000 20.000 30.000 40.000".to_string();
        owners.apply_change(&[guest_line.clone()], &[guest_line.clone(), guest_new.clone()], 1);
        assert_eq!(owners.get(&g1_up), Some(parked_owner(3)));
        assert_eq!(owners.get(&guest_new), Some(1));

        // 3) Host moves the upgraded garrison to completely different coordinates (similarity == 0).
        let ch2 = owners.apply_host_change(
            &[guest_line.clone(), guest_new.clone()],
            &[guest_line.clone(), guest_new.clone()],
            &[g1_up.clone(), guest_line.clone(), guest_new.clone()],
            &[g1_moved.clone(), guest_line.clone(), guest_new.clone()],
            &[],
            true,
            true,
        );
        assert!(ch2.parked_removed.is_empty());
        assert_eq!(ch2.parked_updated, vec![(g1_up.clone(), g1_moved.clone(), parked_owner(3))]);
        assert_eq!(owners.get(&g1_moved), Some(parked_owner(3)));

        // 4) While away, Plan text still shows the moved/upgraded line as `p ` to guest 1.
        let plan_with_upgraded = format!("money = 1\n{g1_moved}\ng {}\n", &guest_line[2..]);
        let p_guest1 = rewrite_plan_text(&plan_with_upgraded, 1, &owners, false, &RecipientVals::default());
        assert!(p_guest1.contains(&format!("{g1_moved}\n")), "{p_guest1}");

        // 5) Away owner (slot 3) rejoins as session player 2 -> reassign returns upgraded/moved build!
        assert_eq!(owners.reassign(parked_owner(3), 2), 1);
        let p_owner = rewrite_plan_text(&plan_with_upgraded, 2, &owners, false, &RecipientVals::default());
        assert!(p_owner.contains(&format!("g {}\n", &g1_moved[2..])), "{p_owner}");

        // 6) Host sells another parked build -> reported in parked_removed (no false match on new build).
        let g2 = "p garrison = 12000.000 11000.000 1".to_string();
        owners.set(&g2, parked_owner(4));
        let ch3 = owners.apply_host_change(
            &[g2.clone(), guest_line.clone(), guest_new.clone()],
            &[guest_line.clone(), guest_new.clone()],
            &[g2.clone(), g1_moved.clone(), guest_line.clone(), guest_new.clone()],
            &[g1_moved.clone(), guest_line.clone(), guest_new.clone()],
            &[],
            true,
            false,
        );
        assert_eq!(ch3.parked_removed, vec![(g2.clone(), parked_owner(4))]);
        assert!(ch3.parked_updated.is_empty());
        assert_eq!(owners.get(&g2), None);
        assert_eq!(owners.get(&g1_moved), Some(2));
    }

    #[test]
    fn reassigned_host_upgraded_build_reenters_vanilla_owned_lines_and_battle_keeps_parked() {
        let mut owners = OwnerBook::default();
        let p3_old = "p garrison = 13707.162 9996.553 1".to_string();
        let p3_up = "p garrison = 13707.162 9996.553 2".to_string();
        let p4_line = "p garrison = 12000.000 11000.000 1".to_string();
        let guest1_line = ZB.to_string();
        owners.set(&p3_old, parked_owner(3));
        owners.set(&p4_line, parked_owner(4));
        owners.set(&guest1_line, 1);

        // Host upgrades slot 3's garrison while away; vanilla drops it from OWNED_LINES.
        let owned_after_up = vec![p4_line.clone(), guest1_line.clone()];
        let board_after_up = vec![p3_up.clone(), p4_line.clone(), guest1_line.clone()];
        let ch = owners.apply_host_change(
            &[p3_old.clone(), p4_line.clone(), guest1_line.clone()],
            &owned_after_up,
            &[p3_old.clone(), p4_line.clone(), guest1_line.clone()],
            &board_after_up,
            &[],
            true,
            true,
        );
        assert_eq!(ch.parked_updated, vec![(p3_old, p3_up.clone(), parked_owner(3))]);

        // Planning with hide_parked=true: slot 4 is hidden from OWNED_LINES, slot 3's upgraded
        // line stays out of `extra`, while active guest 1's line stays kept.
        let (keep_plan, extra_plan) = owners.effective_vanilla_owned_lines(&owned_after_up, &board_after_up, true);
        assert_eq!(keep_plan, vec![false, true]);
        assert!(extra_plan.is_empty());

        // Battle (hide_parked=false): ALL away builds (both OWNED_LINES and host-upgraded) stay in
        // the host's partner index, preserving v0.1.2 battle state and hash.
        let (keep_battle, extra_battle) = owners.effective_vanilla_owned_lines(&owned_after_up, &board_after_up, false);
        assert_eq!(keep_battle, vec![true, true]);
        assert_eq!(extra_battle, vec![p3_up.clone()]);

        // Slot 3's owner rejoins as player 2 -> reassign gives `p3_up` back to player 2.
        // Even in planning with slot 4 still away (hide_parked=true), `p3_up` MUST enter `extra`
        // so `detour_partner_index` and `detour_touch_guard` put it back in vanilla ownership!
        assert_eq!(owners.reassign(parked_owner(3), 2), 1);
        let (keep_rejoin, extra_rejoin) = owners.effective_vanilla_owned_lines(&owned_after_up, &board_after_up, true);
        assert_eq!(keep_rejoin, vec![false, true]); // slot 4 still away/hidden; guest 1 kept
        assert_eq!(extra_rejoin, vec![p3_up.clone()]); // player 2's host-upgraded build restored!

        // When player 2 later sells `p3_up`, pruning against the new board removes it from `extra`.
        let board_sold = vec![p4_line.clone(), guest1_line.clone()];
        assert!(owners.prune_to_board(&owned_after_up, &board_sold));
        let (_, extra_after_sell) = owners.effective_vanilla_owned_lines(&owned_after_up, &board_sold, true);
        assert!(extra_after_sell.is_empty());
    }

    #[test]
    fn open_guest_batch_adds_are_excluded_from_parked_matching() {
        let mut owners = OwnerBook::default();
        owners.set(ZA, parked_owner(3));
        // Guest 1 has an open batch adding a new zone sharing coordinates with ZA (similarity > 0).
        let guest_new_similar = ZA_CUT.to_string();
        assert!(similarity(ZA, &guest_new_similar) > 0);
        // Host sells ZA in a tick where LAST_BOARD already holds guest 1's queued zone.
        let ch = owners.apply_host_change(
            &lines(&[ZA]),
            &[],
            &lines(&[ZA]),
            &lines(&[ZA_CUT]),
            &[guest_new_similar.clone()],
            true,
            false,
        );
        // ZA must be reported as sold (parked_removed), NOT falsely paired with guest 1's new zone!
        assert_eq!(ch.parked_removed, vec![(ZA.to_string(), parked_owner(3))]);
        assert!(ch.parked_updated.is_empty());
        assert_eq!(owners.get(&guest_new_similar), None);
        // When guest 1's batch finishes, guest 1 owns its new zone cleanly.
        owners.apply_change(&[], &[guest_new_similar.clone()], 1);
        assert_eq!(owners.get(&guest_new_similar), Some(1));

        // Same for Pass 2 (allow_move_fallback = true): a same-kind garrison from an open guest
        // batch must not steal a sold away garrison's ownership either.
        let away_g = "p garrison = 10000.000 10000.000 1".to_string();
        let guest_g = "p garrison = 20000.000 20000.000 1".to_string();
        owners.set(&away_g, parked_owner(4));
        let ch2 = owners.apply_host_change(
            &[away_g.clone(), guest_new_similar.clone()],
            &[guest_new_similar.clone()],
            &[away_g.clone(), guest_new_similar.clone()],
            &[guest_g.clone(), guest_new_similar.clone()],
            &[guest_g.clone()],
            true,
            true,
        );
        assert_eq!(ch2.parked_removed, vec![(away_g, parked_owner(4))]);
        assert!(ch2.parked_updated.is_empty());
        assert_eq!(owners.get(&guest_g), None);
    }

    #[test]
    fn parked_refund_stays_until_board_change_expires_on_stage_and_never_uses_unrelated_money() {
        let mut pending = None;
        // Refund (X) records 240 on stage 3.
        record_parked_refund(&mut pending, 3, 240.0);
        // Tick 1 (no board change yet): pending stays alive with TTL decremented.
        assert_eq!(resolve_parked_refund(&mut pending, 3, true, true, false, false, 0.0), None);
        assert_eq!(
            pending,
            Some(ParkedRefundPending { stage: 3, amount: 240.0, ticks_left: PARKED_REFUND_TTL_TICKS - 1 })
        );
        // A second away build sold before board diff accumulates on the same stage and refreshes TTL.
        record_parked_refund(&mut pending, 3, 60.0);
        assert_eq!(
            pending,
            Some(ParkedRefundPending { stage: 3, amount: 300.0, ticks_left: PARKED_REFUND_TTL_TICKS })
        );
        // Tick 2: board change arrives -> consumes and returns 300.0.
        assert_eq!(resolve_parked_refund(&mut pending, 3, true, true, true, true, 0.0), Some(300.0));
        assert_eq!(pending, None);

        // Expiry on stage advance: pending from stage 3 is discarded on stage 4.
        record_parked_refund(&mut pending, 3, 200.0);
        assert_eq!(resolve_parked_refund(&mut pending, 4, true, true, true, true, 0.0), None);
        assert_eq!(pending, None);

        // Same-tick LOCAL_MONEY delta works when pending wasn't set, and unknown refund returns None.
        assert_eq!(resolve_parked_refund(&mut pending, 4, true, true, true, true, 150.0), Some(150.0));
        assert_eq!(resolve_parked_refund(&mut pending, 4, true, true, true, true, 0.0), None);

        // Smaller, unrelated tick_money_delta must NOT cut from_pending (they measure different intervals).
        record_parked_refund(&mut pending, 4, 300.0);
        assert_eq!(resolve_parked_refund(&mut pending, 4, true, true, true, true, 50.0), Some(300.0));
        assert_eq!(pending, None);

        // Selling the LAST parked build (has_parked == false after apply_host_change, parked_removed == true)
        // must still split from_pending.
        record_parked_refund(&mut pending, 4, 205.2);
        assert_eq!(resolve_parked_refund(&mut pending, 4, true, false, true, true, 0.0), Some(205.2));
        assert_eq!(pending, None);

        // Expiry within one stage:
        // (a) First board diff with NO parked removal clears pending immediately.
        record_parked_refund(&mut pending, 4, 180.0);
        assert_eq!(resolve_parked_refund(&mut pending, 4, true, true, true, false, 0.0), None);
        assert_eq!(pending, None);

        // (b) Idle ticks expire pending after PARKED_REFUND_TTL_TICKS ticks.
        record_parked_refund(&mut pending, 4, 180.0);
        for _ in 0..PARKED_REFUND_TTL_TICKS - 1 {
            assert_eq!(resolve_parked_refund(&mut pending, 4, true, true, false, false, 0.0), None);
            assert!(pending.is_some());
        }
        assert_eq!(resolve_parked_refund(&mut pending, 4, true, true, false, false, 0.0), None);
        assert_eq!(pending, None);

        // (c) Cleared immediately when host_controls is false or no parked builds remain (and none removed).
        record_parked_refund(&mut pending, 4, 180.0);
        assert_eq!(resolve_parked_refund(&mut pending, 4, false, true, false, false, 0.0), None);
        assert_eq!(pending, None);
        record_parked_refund(&mut pending, 4, 180.0);
        assert_eq!(resolve_parked_refund(&mut pending, 4, true, false, false, false, 0.0), None);
        assert_eq!(pending, None);
    }

    #[test]
    fn away_zone_confirm_tracks_dialog_and_splits_on_matching_removal() {
        let away_zone = ZA.to_string();
        let mut confirm = Some(PendingZoneConfirm {
            stage: 2,
            last_money: 5552.70,
            zones_len: 5,
            parked_lines: vec![away_zone.clone()],
            parked_fraction: zone_confirm_fraction(1, 0, 1000.0, 0.0),
            deleted_ticks_left: PARKED_REFUND_TTL_TICKS,
        });
        assert!((confirm.as_ref().unwrap().parked_fraction - 1.0).abs() < 1e-9);

        // While dialog sits open for seconds and unrelated money shifts occur, last_money tracks them.
        assert_eq!(resolve_zone_confirm(&mut confirm, 2, true, true, false, &[], 5600.00, 5), None);
        assert_eq!(confirm.as_ref().unwrap().last_money, 5600.00);

        // Host clicks YES: ZONES_LEN drops (5 -> 4) and LOCAL_MONEY rises by +930.37.
        // Even if the board diff arrives 1 tick later, last_money stays frozen at 5600.00.
        assert_eq!(resolve_zone_confirm(&mut confirm, 2, true, true, false, &[], 6530.37, 4), None);
        assert_eq!(confirm.as_ref().unwrap().last_money, 5600.00);

        // Next tick sees the away zone removed in parked_removed -> splits exact 930.37 and clears.
        let got = resolve_zone_confirm(
            &mut confirm,
            2,
            true,
            false,
            true,
            &[(away_zone.clone(), parked_owner(3))],
            6530.37,
            4,
        );
        assert!((got.unwrap() - 930.37).abs() < 0.02, "got={got:?}");
        assert_eq!(confirm, None);

        // Mixed selection (away area 300, host area 100) splits only the 75% away share.
        let frac = zone_confirm_fraction(1, 1, 300.0, 100.0);
        assert!((frac - 0.75).abs() < 1e-9);
        assert!((zone_confirm_fraction(1, 3, 0.0, 0.0) - 0.25).abs() < 1e-9);
        let mut mixed = Some(PendingZoneConfirm {
            stage: 2,
            last_money: 1000.0,
            zones_len: 4,
            parked_lines: vec![away_zone.clone()],
            parked_fraction: frac,
            deleted_ticks_left: PARKED_REFUND_TTL_TICKS,
        });
        let split = resolve_zone_confirm(
            &mut mixed,
            2,
            true,
            true,
            true,
            &[(away_zone.clone(), parked_owner(3))],
            1400.0,
            2,
        );
        assert!((split.unwrap() - 300.0).abs() < 0.02);
        assert_eq!(mixed, None);

        // Dialog dismissed and host edits something else (board_changed without removing away_zone): expires.
        let mut dismissed = Some(PendingZoneConfirm {
            stage: 2,
            last_money: 1000.0,
            zones_len: 4,
            parked_lines: vec![away_zone],
            parked_fraction: 1.0,
            deleted_ticks_left: PARKED_REFUND_TTL_TICKS,
        });
        assert_eq!(resolve_zone_confirm(&mut dismissed, 2, true, true, true, &[], 900.0, 4), None);
        assert_eq!(dismissed, None);
    }

    #[test]
    fn host_upgrade_of_away_garrison_stays_parked_and_rejoin_owns_it() {
        let mut owners = OwnerBook::default();
        let old = "p garrison = 13707.162 9996.553 1".to_string();
        let new_up = "p garrison = 13707.162 9996.553 2".to_string();
        let guest1 = ZB.to_string();
        owners.set(&old, parked_owner(3));
        owners.set(&guest1, 1);

        // Real Plan text sent inside FN_PLAN_LOCAL_TICK before LAST_BOARD updates:
        // upgraded garrison appears as a plain host line (`garrison = ... 2`), guest 1 as `g ...`.
        let plan_after = format!("money = 1153593344\nitem = 0 0\ngarrison = 13707.162 9996.553 2\ng {}\n", &guest1[2..]);
        let board_before = vec![old.clone(), guest1.clone()];
        let board_after = board_lines_of_text(&plan_after);
        assert_eq!(board_after, vec![new_up.clone(), guest1.clone()]);

        // Host upgrades the away garrison (pays $127.80 -> allow_move_fallback = true).
        let ch = owners.apply_host_change(
            &[old.clone(), guest1.clone()],
            &[guest1.clone()],
            &board_before,
            &board_after,
            &[],
            true,
            true,
        );
        assert!(ch.parked_removed.is_empty(), "upgrade must not be treated as removal: {ch:?}");
        assert_eq!(ch.parked_updated, vec![(old.clone(), new_up.clone(), parked_owner(3))]);
        assert_eq!(owners.get(&new_up), Some(parked_owner(3)));
        assert!(owners.is_board_tracked(&new_up));

        // Plan rewritten for guest 1 keeps the upgraded garrison as `p ` (away), never plain host!
        let p_guest1 = rewrite_plan_text(&plan_after, 1, &owners, false, &RecipientVals::default());
        assert!(p_guest1.contains(&format!("{new_up}\n")), "{p_guest1}");
        assert!(!p_guest1.contains("\ngarrison = 13707.162 9996.553 2\n"), "{p_guest1}");

        // Short coordinates and 0.001 float jitter also match via Pass 1a same_build_place.
        let short_old = "p garrison = 50 80 1".to_string();
        let short_new = "p garrison = 50.001 80 2".to_string();
        owners.set(&short_old, parked_owner(4));
        let ch_short = owners.apply_host_change(
            &[short_old.clone(), guest1.clone()],
            &[guest1.clone()],
            &[short_old.clone(), new_up.clone(), guest1.clone()],
            &[short_new.clone(), new_up.clone(), guest1.clone()],
            &[],
            true,
            false, // even with allow_move_fallback == false, Pass 1a matches exact position
        );
        assert!(ch_short.parked_removed.is_empty());
        assert_eq!(ch_short.parked_updated, vec![(short_old, short_new.clone(), parked_owner(4))]);

        // Belt-and-suspenders Pass 1c: even if board_before already held the upgraded line (b_added empty),
        // allow_move_fallback == true still pairs the gone parked unit at the exact same position.
        let t_old = "p turret = 100.000 200.000 1".to_string();
        let t_new = "p turret = 100.000 200.000 2".to_string();
        owners.set(&t_old, parked_owner(5));
        let ch_same = owners.apply_host_change(
            &[guest1.clone()],
            &[guest1.clone()],
            &[t_new.clone(), new_up.clone(), short_new.clone(), guest1.clone()],
            &[t_new.clone(), new_up.clone(), short_new.clone(), guest1.clone()],
            &[],
            true,
            true,
        );
        assert!(ch_same.parked_removed.is_empty());
        assert_eq!(ch_same.parked_updated, vec![(t_old, t_new, parked_owner(5))]);

        // On rejoin of slot 3 as player 3:
        assert_eq!(owners.reassign(parked_owner(3), 3), 1);
        // 1) Plan sends `g garrison = ... 2` so player 3 can select & refund it.
        let p_owner = rewrite_plan_text(&plan_after, 3, &owners, false, &RecipientVals::default());
        assert!(p_owner.contains("g garrison = 13707.162 9996.553 2\n"), "{p_owner}");
        // 2) Effective vanilla owned lines include `new_up` in `extra` for partner index & touch guard.
        let (_, extra) = owners.effective_vanilla_owned_lines(&[guest1.clone()], &board_after, true);
        assert_eq!(extra, vec![new_up.clone()]);
        // 3) When player 3 sells `new_up`, batch_effective_before exposes it to apply_change.
        let board_after_sell = vec![guest1.clone()];
        let eff_before = owners.batch_effective_before(&[guest1.clone()], &[new_up.clone()], &board_after_sell);
        assert!(eff_before.contains(&new_up));
        let removed = owners.apply_change(&eff_before, &[guest1.clone()], 3);
        assert_eq!(removed, vec![(new_up.clone(), Some(3))]);
        assert_eq!(owners.get(&new_up), None);
        assert!(!owners.is_board_tracked(&new_up));
    }

    #[test]
    fn snapshot_extra_owned_adds_only_live_board_lines_and_board_tracked_when_empty() {
        let mut owners = OwnerBook::default();
        let live_extra = "p garrison = 13707.162 9996.553 2".to_string();
        let stale_parked = "p garrison = 99999.000 99999.000 1".to_string();
        let already_owned = ZB.to_string();
        owners.set(&live_extra, parked_owner(3));
        owners.set(&stale_parked, parked_owner(4));
        owners.set(&already_owned, 1);

        // When LAST_BOARD reads empty, untracked stale lines must NOT enter `.progress`.
        assert!(owners.snapshot_extra_owned(&[already_owned.clone()], &[]).is_empty());

        // When LAST_BOARD is populated, add ONLY live lines missing from OWNED_LINES.
        let board = vec![live_extra.clone(), already_owned.clone()];
        assert_eq!(owners.snapshot_extra_owned(&[already_owned.clone()], &board), vec![live_extra.clone()]);

        // Host upgrades a parked build -> `lv3` is `board_tracked` (absent from OWNED_LINES).
        let lv3 = "p garrison = 13707.162 9996.553 3".to_string();
        let hc = owners.apply_host_change(
            &[already_owned.clone()],
            &[already_owned.clone()],
            &[live_extra.clone(), already_owned.clone()],
            &[lv3.clone(), already_owned.clone()],
            &[],
            true,
            true,
        );
        assert_eq!(hc.parked_updated, vec![(live_extra, lv3.clone(), parked_owner(3))]);
        assert!(owners.is_board_tracked(&lv3));

        // Mode-0 / mode-1 / mid-battle save (`LAST_BOARD` empty): `board_tracked` line IS included
        // while untracked `stale_parked` stays omitted — both while away and after owner rejoins.
        assert_eq!(owners.snapshot_extra_owned(&[already_owned.clone()], &[]), vec![lv3.clone()]);
        assert_eq!(owners.reassign(parked_owner(3), 3), 1);
        assert_eq!(owners.snapshot_extra_owned(&[already_owned], &[]), vec![lv3]);
    }

    #[test]
    fn desired_vanilla_owned_lines_syncs_upgraded_away_build_for_returning_owner() {
        let mut owners = OwnerBook::default();
        let g1 = ZB.to_string();
        let lv1 = "p garrison = 14247.405 9787.923 1".to_string();
        let lv2 = "p garrison = 14247.405 9787.923 2".to_string();
        let lv3 = "p garrison = 14247.405 9787.923 3".to_string();
        owners.set(&g1, 1);
        owners.set(&lv1, parked_owner(3));

        // Upgrade 1 (Lv1 -> Lv2): vanilla drops lv1 from OWNED_LINES.
        let hc1 = owners.apply_host_change(
            &[g1.clone(), lv1.clone()],
            &[g1.clone()],
            &[g1.clone(), lv1.clone()],
            &[g1.clone(), lv2.clone()],
            &[],
            true,
            true,
        );
        assert_eq!(hc1.parked_updated, vec![(lv1, lv2.clone(), parked_owner(3))]);
        assert_eq!(owners.board_tracked_len(), 1);

        // Empty board_live -> cannot sync yet.
        assert_eq!(owners.desired_vanilla_owned_lines(&[g1.clone()], &[]), None);

        // Live board present -> desired list appends `lv2` to real OWNED_LINES.
        let (desired1, added1) = owners
            .desired_vanilla_owned_lines(&[g1.clone()], &[g1.clone(), lv2.clone()])
            .expect("should sync lv2");
        assert_eq!(added1, vec![lv2.clone()]);
        assert_eq!(desired1, vec![g1.clone(), lv2.clone()]);

        // After vanilla's `sub_1403b9fa0` puts `lv2` into real OWNED_LINES, clear board_tracked.
        owners.clear_board_tracked_in(&desired1);
        assert_eq!(owners.board_tracked_len(), 0);
        assert_eq!(owners.desired_vanilla_owned_lines(&desired1, &[g1.clone(), lv2.clone()]), None);

        // While P4 is still away in planning (`hide_parked = true`), `lv2` is in real OWNED_LINES
        // yet hidden from partner index / touch guard so the host can upgrade it again to Lv3.
        let (keep_away, extra_away) = owners.effective_vanilla_owned_lines(&desired1, &[g1.clone(), lv2.clone()], true);
        assert_eq!(keep_away, vec![true, false]);
        assert!(extra_away.is_empty());

        // Upgrade 2 (Lv2 -> Lv3): synced into real OWNED_LINES too.
        let hc2 = owners.apply_host_change(
            &desired1,
            &[g1.clone()],
            &[g1.clone(), lv2.clone()],
            &[g1.clone(), lv3.clone()],
            &[],
            true,
            true,
        );
        assert_eq!(hc2.parked_updated, vec![(lv2, lv3.clone(), parked_owner(3))]);
        let (desired2, added2) = owners
            .desired_vanilla_owned_lines(&[g1.clone()], &[g1.clone(), lv3.clone()])
            .expect("should sync lv3");
        assert_eq!(added2, vec![lv3.clone()]);
        assert_eq!(desired2, vec![g1.clone(), lv3.clone()]);
        owners.clear_board_tracked_in(&desired2);
        assert_eq!(owners.board_tracked_len(), 0);

        // P4 rejoins as player 3: `lv3` is ALREADY in real OWNED_LINES (`desired2`),
        // unhidden in planning (`keep = [true, true]`), and P4's refund edit is accepted (`Plain`).
        assert_eq!(owners.reassign(parked_owner(3), 3), 1);
        let (keep_back, extra_back) = owners.effective_vanilla_owned_lines(&desired2, &[g1.clone(), lv3.clone()], true);
        assert_eq!(keep_back, vec![true, true]);
        assert!(extra_back.is_empty());
        let edit_text = format!("money = {}\n- {lv3}\n", money_to_text(4800.0));
        let info = parse_edit_text(&edit_text);
        let dec = decide_edit(2, 3, &info, &edit_text, &owners, SaleBase::default(), false, &[1, 3]);
        assert_eq!(dec, EditDecision::Plain);
    }

    #[test]
    fn reprice_counted_total_excludes_hidden_parked_builders() {
        let deltas = vec![(1u8, 120.0f32), (2u8, -20.0f32), (parked_owner(3), 450.0f32)];
        assert!((reprice_counted_total(&deltas, true) - 100.0).abs() < 1e-6);
        assert!((reprice_counted_total(&deltas, false) - 550.0).abs() < 1e-6);
    }

    #[test]
    fn apply_host_change_empty_board_before_prunes_battle_losses_without_spurious_split() {
        let mut owners = OwnerBook::default();
        let survived = "p garrison = 14247.405 9787.923 3".to_string();
        let destroyed = "p garrison = 13707.162 9996.553 1".to_string();
        let host_g = "p garrison = 12000.000 9000.000 1".to_string();
        owners.set(&survived, parked_owner(3));
        owners.set(&destroyed, parked_owner(3));

        // First planning tick after battle (`LAST_BOARD` was empty -> `board_before = []`):
        // `destroyed` did not survive onto `board_after`, while `host_g` is an unrelated host build.
        let hc = owners.apply_host_change(
            &[survived.clone()],
            &[survived.clone()],
            &[],
            &[survived.clone(), host_g.clone()],
            &[],
            true,
            true,
        );
        assert!(hc.parked_removed.is_empty(), "battle loss must not trigger host refund split");
        assert!(hc.parked_updated.is_empty(), "battle loss must not pair onto host build");
        assert_eq!(owners.get(&survived), Some(parked_owner(3)));
        assert_eq!(owners.get(&destroyed), None);
        assert_eq!(owners.get(&host_g), None);
    }

    #[test]
    fn host_reprice_credits_parked_slot_and_conserves_team_money() {
        // Live4 run 2 exact numbers: host drew a safe zone over garrisons of P2 (1), P3 (2), and
        // away P4 (slot 3 -> parked_owner(3) = 243) under absent_builds = host_controls.
        let p4 = parked_owner(3);
        let deltas = vec![(1u8, -33.200012f32), (2u8, -35.200012f32), (p4, -34.200012f32)];
        let split = accept_reprice_split(1, -68.400024, Some(deltas.clone()), true).expect("live4 split");
        let plan = plan_host_reprice(&split, &[1, 2], &[3], &[]);
        assert_eq!(plan.guest_charges, vec![(1, -33.200012), (2, -35.200012)]);
        // v0.1.5: with parked builds hidden, P4's share was paid to the host in the zone rebuild
        // and is moved there (`decide_away_credit`); the tick's split never moves it again.
        assert!(plan.parked_money_deltas.is_empty());

        // Parked-only reprice under host_controls: nothing for the tick's split either.
        let parked_only = accept_reprice_split(1, 0.0, Some(vec![(1, 0.0), (p4, -34.20)]), true)
            .expect("parked-only split");
        let po_plan = plan_host_reprice(&parked_only, &[1, 2], &[3], &[]);
        assert!(po_plan.guest_charges.is_empty());
        assert!(po_plan.parked_money_deltas.is_empty());

        // Under absent_builds = locked (hide_parked = false), vanilla did NOT pay the host for P4
        // and included -34.20 in r = -102.60: P4's slot is credited from the split, the host's
        // cash is not touched (its part of `r` is simply not charged to any guest).
        let locked_split = accept_reprice_split(1, -102.60004, Some(deltas), false).expect("locked split");
        let locked_plan = plan_host_reprice(&locked_split, &[1, 2], &[3], &[]);
        assert_eq!(locked_plan.guest_charges, vec![(1, -33.200012), (2, -35.200012)]);
        assert_eq!(locked_plan.parked_money_deltas.len(), 1);
        assert_eq!(locked_plan.parked_money_deltas[0].0, 3);
        assert!((locked_plan.parked_money_deltas[0].1 - 34.200012).abs() < 1e-4);

        // Host upgrading/selling P4's garrison drops that line from OWNED_LINES -> excluded!
        let excl_upg = excluded_parked_reprice_owners(
            &[],
            &[("p garrison = 1 2 1".into(), "p garrison = 1 2 2".into(), p4)],
        );
        assert_eq!(excl_upg, vec![p4]);
        let fake_upg = accept_reprice_split(1, -205.20, Some(vec![(p4, -205.20)]), false).unwrap();
        let upg_plan = plan_host_reprice(&fake_upg, &[1], &[3], &excl_upg);
        assert!(upg_plan.parked_money_deltas.is_empty());

        // Deleting an away player's ZONE (not a unit) does NOT exclude that player's garrison reprice.
        let excl_zone = excluded_parked_reprice_owners(&[("p zone = 4 0 0 1 0 1 1 0 1 1 1 1 1".into(), p4)], &[]);
        assert!(excl_zone.is_empty());

        // If slot 3 is not parked in SaveSession, nobody is credited.
        let locked_only = accept_reprice_split(1, -34.20, Some(vec![(p4, -34.20)]), false).unwrap();
        let no_slot = plan_host_reprice(&locked_only, &[1], &[], &[]);
        assert!(no_slot.parked_money_deltas.is_empty());

        // charge == 0 (first board baseline) or mismatched sum is never accepted.
        assert!(accept_reprice_split(0, -68.4, Some(vec![(1, -68.4)]), true).is_none());
        assert!(accept_reprice_split(1, -68.4, Some(vec![(1, -10.0)]), true).is_none());
    }

    #[test]
    fn t89_adjacent_new_host_zone_never_steals_away_ownership() {
        let p4 = parked_owner(3);
        // Realistic Miami zone lines: P4's 100x80 away safe zone at (12400..12500, 10600..10680).
        let p4_zone = "p zone = 4 12400.000 10600.000 12500.000 10600.000 12500.000 10680.000 12400.000 10680.000 1 1 1 1".to_string();
        // Host draws a brand-new adjacent 100x80 zone sharing the entire right edge x = 12500.000.
        let host_adj = "p zone = 4 12500.000 10600.000 12600.000 10600.000 12600.000 10680.000 12500.000 10680.000 1 1 1 1".to_string();
        // Even though they share 4 coordinate tokens (old `similarity` == 4!), `zone_edit_score`
        // sees 0 interior overlap and refuses to match them.
        assert!(similarity(&p4_zone, &host_adj) >= 2);
        assert_eq!(zone_edit_score(&p4_zone, &host_adj), None);

        // 1) Plain adjacent host zone draw (`sub_1403aedf0`): P4's zone stays untouched on the
        //    board; host's new adjacent zone stays unowned (host's).
        let mut owners = OwnerBook::default();
        owners.set(&p4_zone, p4);
        let hc1 = owners.apply_host_change(
            &[p4_zone.clone()],
            &[p4_zone.clone()],
            &[p4_zone.clone()],
            &[p4_zone.clone(), host_adj.clone()],
            &[],
            true,
            true,
        );
        assert!(hc1.parked_updated.is_empty());
        assert!(hc1.parked_removed.is_empty());
        assert_eq!(owners.get(&p4_zone), Some(p4));
        assert_eq!(owners.get(&host_adj), None);

        // 2) Wall-close mid-edge snap (`sub_1403aa510` -> `sub_1403d3da0`): host draws a new zone
        //    snapping onto the middle of P4's right edge (y = 10620 and y = 10660). Vanilla rewrites
        //    P4's zone from 4 vertices to 6 vertices (drops it from OWNED_LINES because token count
        //    changed) AND adds the host's new adjacent 4-vertex zone sharing those two snap points.
        let p4_snapped = "p zone = 6 12400.000 10600.000 12500.000 10600.000 12500.000 10620.000 12500.000 10660.000 12500.000 10680.000 12400.000 10680.000 1 1 1 1 1 1".to_string();
        let host_snap_adj = "p zone = 4 12500.000 10620.000 12600.000 10620.000 12600.000 10660.000 12500.000 10660.000 1 1 1 1".to_string();
        assert_eq!(zone_edit_score(&p4_zone, &p4_snapped), Some(2.0));
        assert_eq!(zone_edit_score(&p4_zone, &host_snap_adj), None);
        let mut owners2 = OwnerBook::default();
        owners2.set(&p4_zone, p4);
        // Put host's adjacent zone FIRST in board_after to verify Pass 1a ignores it and picks p4_snapped.
        let hc2 = owners2.apply_host_change(
            &[p4_zone.clone()],
            &[],
            &[p4_zone.clone()],
            &[host_snap_adj.clone(), p4_snapped.clone()],
            &[],
            true,
            true,
        );
        assert!(hc2.parked_removed.is_empty());
        assert_eq!(hc2.parked_updated, vec![(p4_zone.clone(), p4_snapped.clone(), p4)]);
        assert_eq!(owners2.get(&p4_snapped), Some(p4));
        assert!(owners2.is_board_tracked(&p4_snapped));
        assert_eq!(owners2.get(&host_snap_adj), None, "host's adjacent zone must stay host's");

        // 3) P4's away zone is deleted and host draws an adjacent new zone sharing a full edge:
        //    MUST NOT pair (both with allow_move_fallback = false and true).
        for allow_move in [false, true] {
            let mut owners3 = OwnerBook::default();
            owners3.set(&p4_zone, p4);
            let hc3 = owners3.apply_host_change(
                &[p4_zone.clone()],
                &[],
                &[p4_zone.clone()],
                &[host_adj.clone()],
                &[],
                true,
                allow_move,
            );
            assert_eq!(hc3.parked_removed, vec![(p4_zone.clone(), p4)], "allow_move={allow_move}");
            assert!(hc3.parked_updated.is_empty(), "allow_move={allow_move}");
            assert_eq!(owners3.get(&host_adj), None, "allow_move={allow_move}");
        }

        // 4) P4's away zone is deleted and host draws a disjoint new zone elsewhere with
        //    allow_move_fallback = true: vanilla cannot move whole zones, so Pass 2 must NOT pair.
        let host_far = "p zone = 4 15000.000 12000.000 15100.000 12000.000 15100.000 12080.000 15000.000 12080.000 1 1 1 1".to_string();
        let mut owners4 = OwnerBook::default();
        owners4.set(&p4_zone, p4);
        let hc4 = owners4.apply_host_change(
            &[p4_zone.clone()],
            &[],
            &[p4_zone.clone()],
            &[host_far.clone()],
            &[],
            true,
            true,
        );
        assert_eq!(hc4.parked_removed, vec![(p4_zone.clone(), p4)]);
        assert!(hc4.parked_updated.is_empty());
        assert_eq!(owners4.get(&host_far), None);

        // 5) Concave U-shaped away zone deleted + adjacent host square tucked inside its notch
        //    (sharing 3 edges and 4 corners): zero interior overlap -> MUST NOT pair.
        let u_away = "p zone = 8 12400.000 10600.000 12500.000 10600.000 12500.000 10700.000 12470.000 10700.000 12470.000 10630.000 12430.000 10630.000 12430.000 10700.000 12400.000 10700.000 1 1 1 1 1 1 1 1".to_string();
        let notch_host = "p zone = 4 12430.000 10630.000 12470.000 10630.000 12470.000 10700.000 12430.000 10700.000 1 1 1 1".to_string();
        assert_eq!(zone_edit_score(&u_away, &notch_host), None);
        let mut owners5 = OwnerBook::default();
        owners5.set(&u_away, p4);
        let hc5 = owners5.apply_host_change(
            &[u_away.clone()],
            &[],
            &[u_away.clone()],
            &[notch_host.clone()],
            &[],
            true,
            true,
        );
        assert_eq!(hc5.parked_removed, vec![(u_away, p4)]);
        assert!(hc5.parked_updated.is_empty());
        assert_eq!(owners5.get(&notch_host), None);
    }

    #[test]
    fn t89_real_vanilla_zone_edits_keep_away_ownership() {
        let p4 = parked_owner(3);
        let base_z = "p zone = 4 12400.000 10600.000 12500.000 10600.000 12500.000 10680.000 12400.000 10680.000 1 1 1 1".to_string();

        // 1) Wall fortify (`sub_140398070`) and downgrade (`sub_140144bc0`): same polygon, wall
        //    tiers change `1 1 1 1` -> `2 3 1 2`. Pass 1a matches, no removal.
        let fortified = "p zone = 4 12400.000 10600.000 12500.000 10600.000 12500.000 10680.000 12400.000 10680.000 2 3 1 2".to_string();
        let mut o = OwnerBook::default();
        o.set(&base_z, p4);
        let hc = o.apply_host_change(&[base_z.clone()], &[], &[base_z.clone()], &[fortified.clone()], &[], true, true);
        assert!(hc.parked_removed.is_empty());
        assert_eq!(hc.parked_updated, vec![(base_z.clone(), fortified.clone(), p4)]);
        assert_eq!(o.get(&fortified), Some(p4));

        // 2) Corner drag (`sub_1403ec9f0`) enlarging the zone (100x80 -> 120x80 at top-right):
        //    shares 3 corners and overlaps 8000/9600 -> keeps P4 ownership, no removal.
        let enlarged = "p zone = 4 12400.000 10600.000 12520.000 10600.000 12500.000 10680.000 12400.000 10680.000 2 3 1 2".to_string();
        let hc_en = o.apply_host_change(&[], &[], &[fortified.clone()], &[enlarged.clone()], &[], true, true);
        assert!(hc_en.parked_removed.is_empty());
        assert_eq!(hc_en.parked_updated, vec![(fortified, enlarged.clone(), p4)]);
        assert_eq!(o.get(&enlarged), Some(p4));

        // 3) Corner drag shrinking the zone -> keeps P4 ownership AND records parked_removed for
        //    the partial area refund.
        let shrunk = "p zone = 4 12400.000 10600.000 12460.000 10600.000 12460.000 10680.000 12400.000 10680.000 2 3 1 2".to_string();
        let hc_sh = o.apply_host_change(&[], &[], &[enlarged.clone()], &[shrunk.clone()], &[], true, false);
        assert_eq!(hc_sh.parked_updated, vec![(enlarged.clone(), shrunk.clone(), p4)]);
        assert_eq!(hc_sh.parked_removed, vec![(enlarged, p4)]);
        assert_eq!(o.get(&shrunk), Some(p4));

        // 4) Non-collinear corner insert (`sub_1403edd30`) and corner delete (`sub_1403ef5a0`).
        let inserted = "p zone = 5 12400.000 10600.000 12500.000 10600.000 12530.000 10640.000 12500.000 10680.000 12400.000 10680.000 1 1 1 1 1".to_string();
        let mut o_ins = OwnerBook::default();
        o_ins.set(&base_z, p4);
        let hc_ins = o_ins.apply_host_change(&[base_z.clone()], &[], &[base_z.clone()], &[inserted.clone()], &[], true, true);
        assert!(hc_ins.parked_removed.is_empty());
        assert_eq!(hc_ins.parked_updated, vec![(base_z.clone(), inserted.clone(), p4)]);
        let hc_del = o_ins.apply_host_change(&[], &[], &[inserted.clone()], &[base_z.clone()], &[], true, false);
        assert_eq!(hc_del.parked_updated, vec![(inserted.clone(), base_z.clone(), p4)]);
        assert_eq!(hc_del.parked_removed, vec![(inserted, p4)]);

        // 5) Zone split (`zone_close_split`, `sub_1403aa510`): dividing P4's zone across x = 12450
        //    produces two 50x80 halves whose areas sum to the original 8000. Both halves keep P4
        //    ownership and no spurious area-loss removal is reported; an adjacent host zone drawn
        //    outside is still NOT claimed.
        let left_half = "p zone = 4 12400.000 10600.000 12450.000 10600.000 12450.000 10680.000 12400.000 10680.000 1 1 1 1".to_string();
        let right_half = "p zone = 4 12450.000 10600.000 12500.000 10600.000 12500.000 10680.000 12450.000 10680.000 1 1 1 1".to_string();
        let outside_adj = "p zone = 4 12500.000 10600.000 12600.000 10600.000 12600.000 10680.000 12500.000 10680.000 1 1 1 1".to_string();
        let mut o_sp = OwnerBook::default();
        o_sp.set(&base_z, p4);
        let hc_sp = o_sp.apply_host_change(
            &[base_z.clone()],
            &[],
            &[base_z.clone()],
            &[outside_adj.clone(), left_half.clone(), right_half.clone()],
            &[],
            true,
            true,
        );
        assert!(hc_sp.parked_removed.is_empty(), "split keeps full area: {hc_sp:?}");
        assert_eq!(hc_sp.parked_updated.len(), 2);
        assert_eq!(o_sp.get(&left_half), Some(p4));
        assert_eq!(o_sp.get(&right_half), Some(p4));
        assert_eq!(o_sp.get(&outside_adj), None);

        // 6) Standalone 2-point wall (`N == 2`): wall fortify matches (both endpoints), while a
        //    wall sharing only one endpoint (v0.1.6 part 3 ruling) and a closed 4-point zone
        //    sharing both endpoints never match a deleted 2-point wall.
        let wall2 = "p zone = 2 12400.000 10600.000 12500.000 10600.000 1 1".to_string();
        let wall2_up = "p zone = 2 12400.000 10600.000 12500.000 10600.000 3 3".to_string();
        let wall2_drag = "p zone = 2 12400.000 10600.000 12520.000 10610.000 3 3".to_string();
        assert_eq!(zone_edit_score(&wall2, &wall2_up), Some(2.0));
        assert_eq!(zone_edit_score(&wall2_up, &wall2_drag), None);
        assert_eq!(zone_edit_score(&wall2, &base_z), None);

        // 7) `apply_change`, `pair_similar`, and `piece_sources` also refuse adjacent zones.
        let mut o_guest = OwnerBook::default();
        o_guest.set(&base_z, 1);
        o_guest.apply_change(&[base_z.clone()], &[outside_adj.clone()], 2);
        assert_eq!(o_guest.get(&outside_adj), Some(2), "guest 2's adjacent zone is guest 2's, not guest 1's");
        assert_eq!(pair_similar(&[base_z.clone()], &[outside_adj.clone()]), vec![None]);
        assert_eq!(piece_sources(&[base_z], &[outside_adj]), vec![None]);
    }

    #[test]
    fn v016c_larger_host_zone_enclosing_a_deleted_away_zone_never_takes_it() {
        let p4 = parked_owner(3);
        let p4_zone = "p zone = 4 12400.000 10600.000 12500.000 10600.000 12500.000 10680.000 12400.000 10680.000 1 1 1 1".to_string();
        // The host deletes P4's away zone and draws a new, larger zone all round where it was:
        // P4's zone lies 100% inside it, but no corner is shared.
        let host_big = "p zone = 4 12350.000 10550.000 12550.000 10550.000 12550.000 10730.000 12350.000 10730.000 1 1 1 1".to_string();
        assert_eq!(zone_edit_score(&p4_zone, &host_big), None);
        for allow_move in [false, true] {
            let mut o = OwnerBook::default();
            o.set(&p4_zone, p4);
            let hc = o.apply_host_change(&[p4_zone.clone()], &[], &[p4_zone.clone()], &[host_big.clone()], &[], true, allow_move);
            assert_eq!(hc.parked_removed, vec![(p4_zone.clone(), p4)], "allow_move={allow_move}");
            assert!(hc.parked_updated.is_empty(), "allow_move={allow_move}");
            assert_eq!(o.get(&host_big), None, "allow_move={allow_move}: the host's zone stays the host's");
        }
        // Guest batches too: guest 2 replacing guest 1's zone with a larger enclosing one.
        assert_eq!(pair_similar(&[p4_zone.clone()], &[host_big.clone()]), vec![None]);
        let mut g = OwnerBook::default();
        g.set(&p4_zone, 1);
        g.apply_change(&[p4_zone.clone()], &[host_big.clone()], 2);
        assert_eq!(g.get(&host_big), Some(2));
        // The other direction still matches: a zone lying inside the old one (a split half, or a
        // shrink sharing corners) keeps its owner.
        let inner = "p zone = 4 12410.000 10610.000 12490.000 10610.000 12490.000 10670.000 12410.000 10670.000 1 1 1 1".to_string();
        assert!(zone_edit_score(&p4_zone, &inner).is_some());
    }

    #[test]
    fn v016c_walls_match_only_on_both_endpoints_or_a_snapped_rewrite() {
        let p4 = parked_owner(3);
        let away_wall = "p zone = 2 12400.000 10600.000 12500.000 10600.000 1 1".to_string();
        // A new host wall chained on from the away wall's right end (shares one endpoint).
        let host_chained = "p zone = 2 12500.000 10600.000 12600.000 10600.000 1 1".to_string();
        // The away wall with a point snapped in along its line (vanilla mid-edge snap, N 2 -> 3).
        let away_snapped = "p zone = 3 12400.000 10600.000 12450.000 10600.000 12500.000 10600.000 1 1 1".to_string();
        // Same endpoints but bent through a point off the line: not the same wall.
        let bent = "p zone = 3 12400.000 10600.000 12450.000 10640.000 12500.000 10600.000 1 1 1".to_string();
        // A chained 3-point wall running on past the away wall's end.
        let chained_3 = "p zone = 3 12400.000 10600.000 12500.000 10600.000 12600.000 10600.000 1 1 1".to_string();
        // Same endpoints, reversed: the same wall.
        let reversed = "p zone = 2 12500.000 10600.000 12400.000 10600.000 2 2".to_string();

        assert_eq!(zone_edit_score(&away_wall, &host_chained), None);
        assert_eq!(zone_edit_score(&host_chained, &away_wall), None);
        assert_eq!(zone_edit_score(&away_wall, &away_snapped), Some(2.0));
        assert_eq!(zone_edit_score(&away_snapped, &away_wall), Some(2.0));
        assert_eq!(zone_edit_score(&away_wall, &bent), None);
        assert_eq!(zone_edit_score(&away_wall, &chained_3), None);
        assert_eq!(zone_edit_score(&away_wall, &reversed), Some(2.0));

        // 1) The host deletes the away wall and draws a wall chained to where it was: the away
        //    wall is removed (its refund split) and the new wall stays the host's.
        for allow_move in [false, true] {
            let mut o = OwnerBook::default();
            o.set(&away_wall, p4);
            let hc = o.apply_host_change(&[away_wall.clone()], &[], &[away_wall.clone()], &[host_chained.clone()], &[], true, allow_move);
            assert_eq!(hc.parked_removed, vec![(away_wall.clone(), p4)], "allow_move={allow_move}");
            assert!(hc.parked_updated.is_empty(), "allow_move={allow_move}");
            assert_eq!(o.get(&host_chained), None, "allow_move={allow_move}");
        }

        // 2) A snapped 2 -> 3 rewrite in the same batch as a new chained host wall (listed first):
        //    the rewrite keeps P4's ownership and nothing is reported removed.
        let mut o2 = OwnerBook::default();
        o2.set(&away_wall, p4);
        let hc2 = o2.apply_host_change(
            &[away_wall.clone()],
            &[],
            &[away_wall.clone()],
            &[host_chained.clone(), away_snapped.clone()],
            &[],
            true,
            true,
        );
        assert!(hc2.parked_removed.is_empty(), "{hc2:?}");
        assert_eq!(hc2.parked_updated, vec![(away_wall.clone(), away_snapped.clone(), p4)]);
        assert_eq!(o2.get(&away_snapped), Some(p4));
        assert_eq!(o2.get(&host_chained), None);

        // 3) Guest batches (`apply_change` / `pair_similar`): guest 2 deleting guest 1's wall and
        //    drawing a chained one keeps it guest 2's; a snapped rewrite keeps guest 1's.
        assert_eq!(pair_similar(&[away_wall.clone()], &[host_chained.clone()]), vec![None]);
        assert_eq!(pair_similar(&[away_wall.clone()], &[host_chained.clone(), away_snapped.clone()]), vec![Some(1)]);
        let mut g = OwnerBook::default();
        g.set(&away_wall, 1);
        g.apply_change(&[away_wall.clone()], &[host_chained.clone()], 2);
        assert_eq!(g.get(&host_chained), Some(2));
        let mut g2 = OwnerBook::default();
        g2.set(&away_wall, 1);
        g2.apply_change(&[away_wall.clone()], &[host_chained.clone(), away_snapped.clone()], 2);
        assert_eq!(g2.get(&away_snapped), Some(1));
        assert_eq!(g2.get(&host_chained), Some(2));
    }

    // ---- T-106: identical board lines (a host zone snapped exactly onto a guest's zone) ----

    /// P4's zone in the v0.1.6 test 4c, and the host's identical copy of it.
    const L4C: &str = "p zone = 4 13719.676 10811.434 14181.428 10811.434 14181.428 10442.032 13719.676 10442.032 1 1 1 1";
    const W4C: &str = "p zone = 2 13719.676 10811.434 14181.428 10811.434";
    const G4C: &str = "p garrison = 14019.649 9889.729 1";

    /// A host Plan with P4's garrison and zone, the host's wall, then the host's copy of the zone
    /// at the end (`second` = how vanilla marked that copy).
    fn plan_4c(second: &str) -> String {
        format!("money = 1\ng {}\ng {}\n{W4C}\n{second} {}\n", &G4C[2..], &L4C[2..], &L4C[2..])
    }

    fn zone_prefixes(text: &str) -> Vec<String> {
        text.lines().filter(|l| l.ends_with(&L4C[2..])).map(|l| l[..2].to_string()).collect()
    }

    #[test]
    fn t106_each_owner_gets_exactly_one_own_copy_of_identical_lines() {
        // P4 (player 3) owns one copy; the host built the other.
        let mut b = OwnerBook::default();
        b.set(G4C, 3);
        b.set(L4C, 3);
        for second in ["g", "p"] {
            for shared in [false, true] {
                let t = rewrite_plan_text(&plan_4c(second), 3, &b, shared, &RecipientVals::default());
                assert_eq!(zone_prefixes(&t), vec!["g ", "p "], "{second} shared={shared}: {t}");
                let other = rewrite_plan_text(&plan_4c(second), 2, &b, false, &RecipientVals::default());
                assert_eq!(zone_prefixes(&other), vec!["p ", "p "], "{other}");
            }
        }
        // The battle-start text counts copies the same way.
        let s = rewrite_start_text(&plan_4c("g"), 3, &b, false, None, None);
        assert_eq!(zone_prefixes(&s), vec!["g ", "p "], "{s}");
        // Two guests with identical lines: the second guest's copy is a new copy, its own.
        let mut two = OwnerBook::default();
        assert!(two.apply_change(&[], &lines(&[L4C]), 1).is_empty());
        assert!(two.apply_change(&lines(&[L4C]), &lines(&[L4C, L4C]), 2).is_empty());
        assert_eq!(two.owners_of(L4C), &[1, 2]);
        assert_eq!((two.len(), two.lines_of(1).len(), two.lines_of(2).len()), (2, 1, 1));
        let text = format!("money = 1\ng {}\ng {}\n", &L4C[2..], &L4C[2..]);
        let to1 = rewrite_plan_text(&text, 1, &two, false, &RecipientVals::default());
        let to2 = rewrite_plan_text(&text, 2, &two, false, &RecipientVals::default());
        assert_eq!(zone_prefixes(&to1), vec!["g ", "p "]);
        assert_eq!(zone_prefixes(&to2), vec!["p ", "g "]);
        // The same in the save snapshot's owner order and the reprice owner keys (copy k = book k).
        assert_eq!((two.nth(L4C, 0), two.nth(L4C, 1), two.nth(L4C, 2)), (Some(1), Some(2), None));
    }

    #[test]
    fn t106_a_refund_removes_the_refunders_copy_and_leaves_the_other() {
        // Host + P4: P4's refund (`- p L`) takes P4's copy; the host's copy stays the host's.
        let mut b = OwnerBook::default();
        b.set(G4C, 3);
        b.set(L4C, 3);
        let removed = b.apply_change(&lines(&[G4C, L4C]), &lines(&[G4C]), 3);
        assert_eq!(removed, vec![(L4C.to_string(), Some(3))]);
        assert_eq!(b.count(L4C), 0);
        // Vanilla removed the first copy; the one left is the host's, shown as a partner line.
        let t = rewrite_plan_text(&format!("money = 1\ng {}\n{W4C}\n{L4C}\n", &G4C[2..]), 3, &b, false, &RecipientVals::default());
        assert_eq!(zone_prefixes(&t), vec!["p "], "{t}");
        // Two guests: P3's refund takes P3's copy even though P2's is first in the book.
        let mut two = OwnerBook::default();
        two.add(L4C, 1);
        two.add(L4C, 2);
        let removed = two.apply_change(&lines(&[L4C, L4C]), &lines(&[L4C]), 2);
        assert_eq!(removed, vec![(L4C.to_string(), Some(2))]);
        assert_eq!(two.owners_of(L4C), &[1]);
        // The host deleting one of two copies (the owned list keeps P4's copy) leaves P4's.
        let mut h = OwnerBook::default();
        h.set(L4C, 3);
        assert!(h.apply_change(&lines(&[L4C]), &lines(&[L4C]), HOST).is_empty());
        assert_eq!(h.owners_of(L4C), &[3]);
        // P4 away (D-24): the host's duplicate keeps P4's copy, deleting one copy is the host's
        // own sale, deleting the last copy is P4's (a parked removal for the team split).
        let mut p = OwnerBook::default();
        p.set(L4C, parked_owner(3));
        let owned = lines(&[L4C]);
        let one = lines(&[G4C, L4C, W4C]);
        let dup = lines(&[G4C, L4C, W4C, L4C]);
        let hc = p.apply_host_change(&owned, &owned, &one, &dup, &[], true, true);
        assert!(hc.parked_removed.is_empty() && hc.parked_updated.is_empty(), "{hc:?}");
        assert_eq!(p.owners_of(L4C), &[parked_owner(3)]);
        let hc = p.apply_host_change(&owned, &owned, &dup, &one, &[], true, false);
        assert!(hc.parked_removed.is_empty() && hc.parked_updated.is_empty(), "{hc:?}");
        assert_eq!(p.owners_of(L4C), &[parked_owner(3)]);
        let gone = lines(&[G4C, W4C]);
        let hc = p.apply_host_change(&owned, &[], &one, &gone, &[], true, false);
        assert_eq!(hc.parked_removed, vec![(L4C.to_string(), parked_owner(3))]);
        assert_eq!(p.count(L4C), 0);
    }

    #[test]
    fn t106_review_parked_copy_does_not_take_an_active_players_identical_copy() {
        // Review finding 1: P2 (1) and P4 own identical lines, P4 left (parked). A host tick,
        // even an unrelated one, must keep P2's copy: filtering the parked line by text dropped it.
        let mut b = OwnerBook::default();
        b.add(L4C, 1);
        b.add(L4C, parked_owner(3));
        let owned = lines(&[L4C, L4C]);
        let board = lines(&[G4C, L4C, W4C, L4C]);
        let hc = b.apply_host_change(&owned, &owned, &board, &board, &[], true, false);
        assert!(hc.parked_removed.is_empty() && hc.parked_updated.is_empty(), "{hc:?}");
        let mut o = b.owners_of(L4C).to_vec();
        o.sort_unstable();
        let mut want = vec![1, parked_owner(3)];
        want.sort_unstable();
        assert_eq!(o, want);
        // And after an unrelated host build.
        let board2 = lines(&[G4C, L4C, W4C, L4C, "p wall = 2 1 1 2 2"]);
        let hc = b.apply_host_change(&owned, &owned, &board, &board2, &[], true, false);
        assert!(hc.parked_removed.is_empty(), "{hc:?}");
        assert_eq!(b.count(L4C), 2);
        assert!(b.owners_of(L4C).contains(&1));
    }

    #[test]
    fn t106_no_money_is_attributed_twice_for_identical_lines() {
        let mut two = OwnerBook::default();
        two.add(L4C, 1);
        two.add(L4C, 2);
        // Shared mode: P3 (2) sells its own copy. Before T-106 the book named P2 (1) the builder,
        // so P3's own refund was charged back and given to P2.
        let text = format!("money = {}\n- {L4C}\n", money_to_text(400.0));
        let e = parse_edit_text(&text);
        assert_eq!(decide_edit(5, 2, &e, &text, &two, base(300.0), true, &[1, 2]), EditDecision::Plain);
        assert_eq!(decide_edit(5, 1, &e, &text, &two, base(300.0), true, &[1, 2]), EditDecision::Plain);
        // Per player: an owed cut of one copy by the other guest goes to that copy's builder once.
        let cut = format!("money = 1\n- {L4C}\nowed = {}\n", money_to_text(60.0));
        let e = parse_edit_text(&cut);
        let mut one = OwnerBook::default();
        one.set(L4C, 1);
        match decide_edit(6, 2, &e, &cut, &one, base(300.0), false, &[1, 2]) {
            EditDecision::Move { transfer, .. } => assert_eq!(transfer.credit, vec![(1, 60.0)]),
            d => panic!("{d:?}"),
        }
        // Both copies in one shared edit: one is the seller's own, so the sale is refused, not
        // charged twice.
        let both = format!("money = {}\n- {L4C}\n- {L4C}\n", money_to_text(500.0));
        let e = parse_edit_text(&both);
        assert!(matches!(decide_edit(7, 2, &e, &both, &two, base(300.0), true, &[1, 2]), EditDecision::Refuse(_)));
        // The host selling one copy: one builder's share, the whole refund once.
        let mut h = two.clone();
        let removed = h.apply_change(&lines(&[L4C, L4C]), &lines(&[L4C]), HOST);
        assert_eq!(removed.len(), 1);
        let shares = host_refund_shares(&removed, &[], &[1, 2]);
        assert_eq!(shares, vec![(1, 1.0)]);
        assert_eq!(h.owners_of(L4C), &[2]);
    }

    #[test]
    fn t106_a_guests_own_refund_seen_by_a_host_tick_is_measured_by_its_batch() {
        // P4's batch removes its zone; vanilla applied the removal before the host's planning tick
        // read the owned list, so the zone is in neither of the tick's lists.
        let mut b = OwnerBook::default();
        b.set(G4C, 3);
        b.set(L4C, 3);
        let batch_before = lines(&[G4C, L4C]);
        let (hb, ha) = host_change_lists(&lines(&[G4C]), &lines(&[G4C]), &[], &lines(&[L4C]), &batch_before);
        assert_eq!((hb.clone(), ha.clone()), (lines(&[G4C, L4C]), lines(&[G4C, L4C])));
        assert!(b.apply_change(&hb, &ha, HOST).is_empty());
        assert_eq!(b.get(L4C), Some(3), "the host's tick leaves P4's zone to the batch");
        let base = batch_base_after_host_tick(&batch_before, &hb, &ha, &b);
        assert_eq!(base, batch_before);
        // The batch then sees the removal with its builder (`Plan: batch from player 3 done`).
        assert_eq!(b.apply_change(&base, &lines(&[G4C]), 3), vec![(L4C.to_string(), Some(3))]);
        // A guest's identical copy added during a host tick stays the batch's, and the old copy
        // keeps its builder.
        let mut two = OwnerBook::default();
        two.set(L4C, 1);
        for tick_before in [lines(&[L4C]), lines(&[L4C, L4C])] {
            let mut t = two.clone();
            let (hb, ha) = host_change_lists(&tick_before, &lines(&[L4C, L4C]), &lines(&[L4C]), &[], &lines(&[L4C]));
            t.apply_change(&hb, &ha, HOST);
            assert_eq!(t.owners_of(L4C), &[1]);
            let base = batch_base_after_host_tick(&lines(&[L4C]), &hb, &ha, &t);
            assert_eq!(base, lines(&[L4C]));
            t.apply_change(&base, &lines(&[L4C, L4C]), 2);
            assert_eq!(t.owners_of(L4C), &[1, 2]);
        }
    }

    #[test]
    fn t106_book_sync_lists_count_copies() {
        let mut b = OwnerBook::default();
        b.add(L4C, 1);
        b.add(L4C, parked_owner(3));
        let board = lines(&[L4C, L4C, L4C]);
        // One copy in the real owned list: the other is missing (once, not per line).
        let (desired, added) = b.desired_vanilla_owned_lines(&lines(&[L4C]), &board).unwrap();
        assert_eq!((desired.len(), added), (2, lines(&[L4C])));
        assert!(b.desired_vanilla_owned_lines(&lines(&[L4C, L4C]), &board).is_none());
        // Hidden away copy: copy 1 of the owned list is the away player's.
        let (keep, extra) = b.effective_vanilla_owned_lines(&lines(&[L4C, L4C]), &board, true);
        assert_eq!((keep, extra), (vec![true, false], vec![]));
        assert_eq!(b.snapshot_extra_owned(&lines(&[L4C]), &board), lines(&[L4C]));
        assert_eq!(b.reassign(parked_owner(3), 3), 1);
        assert_eq!(b.owners_of(L4C), &[1, 3]);
        assert_eq!(b.removal_owners(&lines(&[L4C, L4C, L4C]), 3), vec![Some(3), Some(1), None]);
    }

    // ---- B-DUP: exact copies of another player's line (live 2026-12-07, T-106 test step 8) ----

    /// The live step 8 zone (P2 = player 1 built it; P3 = player 2 drew the snapped copy).
    const L8: &str = "p zone = 4 14504.617 9823.671 14759.729 9823.671 14759.729 9625.251 14504.617 9625.251 1 1 1 1";

    fn edit_info(body: &str) -> EditInfo {
        parse_edit_text(&format!("money = 1\n{body}"))
    }

    #[test]
    fn bdup_a_second_guests_identical_line_is_refused() {
        let mut b = OwnerBook::default();
        b.set(G4C, 2);
        b.set(L8, 1);
        let owned = lines(&[G4C, L8]);
        let board = lines(&[W4C, G4C, L8]);
        let mut g = DupGuard::new(&board, &owned, &b);
        let add = edit_info(&format!("+ {L8}\n"));
        assert_eq!(g.check(2, &add), Some(DupRefusal::Copies { line: L8.to_string(), owner: Some(1) }));
        // The guest's own copy is allowed (vanilla behaviour); so is a line nobody has.
        assert_eq!(g.check(1, &add), None);
        assert_eq!(g.check(2, &edit_info("+ p zone = 2 1.5 1.5 2.5 2.5\n")), None);
        // A host line (on the board, in no list), an away player's, a group line and one of an
        // unknown builder all count as someone else's.
        let host_line = "p zone = 2 13719.676 10811.434 14181.428 10811.434";
        let mut g = DupGuard::new(&board, &owned, &b);
        let w = edit_info(&format!("+ {host_line}\n"));
        assert_eq!(g.check(2, &w), Some(DupRefusal::Copies { line: host_line.to_string(), owner: Some(HOST) }));
        for owner in [parked_owner(3), GROUP, ORPHAN] {
            let mut p = OwnerBook::default();
            p.set(L8, owner);
            let mut g = DupGuard::new(&board, &owned, &p);
            assert_eq!(g.check(2, &add), Some(DupRefusal::Copies { line: L8.to_string(), owner: Some(owner) }));
        }
        let empty = OwnerBook::default();
        let mut g = DupGuard::new(&board, &owned, &empty);
        assert_eq!(g.check(2, &add), Some(DupRefusal::Copies { line: L8.to_string(), owner: None }));
        // A guest's line sent as a plain or `g ` line is the same line.
        let mut g = DupGuard::new(&board, &owned, &b);
        assert!(g.check(2, &edit_info(&format!("+ g {}\n", &L8[2..]))).is_some());
        // No board read: the book's copies still count.
        let mut g = DupGuard::new(&[], &owned, &b);
        assert!(g.check(2, &add).is_some());
    }

    #[test]
    fn bdup_batch_order_counts_earlier_edits() {
        let mut b = OwnerBook::default();
        b.set(L8, 1);
        let owned = lines(&[L8]);
        let board = lines(&[L8]);
        // Player 1 refunds its zone, then draws it again in the same batch: no copy is left, so
        // its new zone is its own.
        let mut g = DupGuard::new(&board, &owned, &b);
        let sell = edit_info(&format!("- {L8}\n"));
        assert_eq!(g.check(1, &sell), None);
        g.apply(1, &sell);
        assert_eq!(g.check(2, &edit_info(&format!("+ {L8}\n"))), None, "the board has no copy any more");
        // Player 2's copy refused, then its removal of "its" copy (sent before it heard of the
        // refusal) is refused too: the copy it would take is player 1's.
        let mut g = DupGuard::new(&board, &owned, &b);
        let add = edit_info(&format!("+ {L8}\n"));
        let why = g.check(2, &add).unwrap();
        g.refuse(&why, 2, 5, &add);
        assert_eq!(g.check(2, &sell), Some(DupRefusal::RemovesRefused { line: L8.to_string() }));
        assert_eq!(
            g.into_memory(),
            vec![RefusedCopy::new(L8, 1, 5)],
            "remembered past the batch"
        );
        // Two copies of its own in one batch are fine.
        let mut g = DupGuard::new(&board, &owned, &b);
        assert_eq!(g.check(1, &add), None);
        g.apply(1, &add);
        assert_eq!(g.check(1, &add), None);
        // Another guest's copy made earlier in the batch is not the sender's either.
        let none = OwnerBook::default();
        let mut g = DupGuard::new(&[], &[], &none);
        let w = edit_info("+ p zone = 2 1.5 1.5 2.5 2.5\n");
        g.apply(1, &w);
        assert!(g.check(2, &w).is_some());
    }

    fn remembered(line: &str) -> Vec<RefusedCopy> {
        vec![RefusedCopy::new(line, 1, 4)]
    }

    #[test]
    fn bdup_review2_a_remembered_refused_copy_is_not_removed() {
        // Review finding 2: player 2's copy of player 1's L was refused in batch N; batch N+1 (a new
        // guard, the copy remembered) brings player 2's sale of that copy, sent before the refusing
        // Plan reached it.
        let mut b = OwnerBook::default();
        b.set(L8, 1);
        let owned = lines(&[L8]);
        let board = lines(&[L8]);
        let sell = edit_info(&format!("- {L8}\n"));
        let mut g = DupGuard::new(&board, &owned, &b).remembering(remembered(L8));
        assert_eq!(g.check(2, &sell), Some(DupRefusal::RemovesRefused { line: L8.to_string() }));
        // A move or reshape of "its" copy takes player 1's too.
        let moved = edit_info(&format!("- {L8}\n+ p zone = 4 1 1 2 1 2 2 1 2 1 1 1 1\n"));
        assert_eq!(g.check(2, &moved), Some(DupRefusal::RemovesRefused { line: L8.to_string() }));
        // Without the memory no removal is judged here: every build of the stage is a `p ` line in
        // an edit, and vanilla removes other players' lines itself (`sub_1403c48a0`).
        assert_eq!(DupGuard::new(&board, &owned, &b).check(2, &sell), None);
        // The memory is of one line: another line's removal is not judged.
        let host_line = "p zone = 2 13719.676 10811.434 14181.428 10811.434";
        let hboard = lines(&[L8, host_line]);
        let mut g = DupGuard::new(&hboard, &owned, &b).remembering(remembered(L8));
        assert_eq!(g.check(2, &edit_info(&format!("- {host_line}\n"))), None);
        // A group line is every guest's (`g ` in each Plan): any guest may sell it.
        let mut grp = OwnerBook::default();
        grp.set(L8, GROUP);
        let mut g = DupGuard::new(&board, &owned, &grp).remembering(remembered(L8));
        assert_eq!(g.check(2, &sell), None);
        // Copies are counted: with [1, 2], player 2 may sell its one copy, not two.
        let mut two = OwnerBook::default();
        two.add(L8, 1);
        two.add(L8, 2);
        let (owned2, board2) = (lines(&[L8, L8]), lines(&[L8, L8]));
        let mut g = DupGuard::new(&board2, &owned2, &two).remembering(remembered(L8));
        assert_eq!(g.check(2, &sell), None);
        let twice = edit_info(&format!("- {L8}\n- {L8}\n"));
        assert_eq!(g.check(2, &twice), Some(DupRefusal::RemovesRefused { line: L8.to_string() }));
        // After its own sale was accepted, a second sale in the same batch finds no copy of its own.
        g.apply(2, &sell);
        assert_eq!(g.check(2, &sell), Some(DupRefusal::RemovesRefused { line: L8.to_string() }));
        // A removal of a line the board does not hold is not B-DUP's to judge.
        let mut g = DupGuard::new(&board, &owned, &b).remembering(remembered("p zone = 2 9.5 9.5 8.5 8.5"));
        assert_eq!(g.check(2, &edit_info("- p zone = 2 9.5 9.5 8.5 8.5\n")), None);
    }

    /// One batch of player 2's in which edit `seq` (a copy of `L8`) is refused: the slot's memory
    /// after it, as `detour_coop_tick` keeps it.
    fn refuse_copy_in_batch(s: &mut PlannerSlot, seq: u32, now: u64) {
        let mut b = OwnerBook::default();
        b.set(L8, 1);
        let (owned, board) = (lines(&[L8]), lines(&[L8]));
        let add = edit_info(&format!("+ {L8}\n"));
        let mut g = DupGuard::new(&board, &owned, &b).remembering(s.dup_refused.clone());
        g.at_edit(seq);
        let why = g.check(2, &add).unwrap();
        g.refuse(&why, 2, seq, &add);
        s.note_edit_seq(seq);
        s.remember_dup(g.into_memory(), Some(seq), now);
    }

    #[test]
    fn bdup_review5_refused_copies_are_remembered_until_the_guest_applies_a_plan_after_them() {
        // Gemini review of 0ab1699, findings 1 and 2: the guest's PLAN_APPLIED says exactly which
        // Plan it applied and when, so the memory neither ends early nor outlives the stale window.
        let mut b = OwnerBook::default();
        b.set(L8, 1);
        let (owned, board) = (lines(&[L8]), lines(&[L8]));
        let sell = edit_info(&format!("- {L8}\n"));
        let mut s = PlannerSlot::default();
        for _ in 0..9 {
            s.plan_sent();
        }
        refuse_copy_in_batch(&mut s, 4, 1000);
        assert_eq!(s.dup_refused.len(), 1);
        assert_eq!((s.dup_refused[0].at_ms, s.dup_refused[0].plan_no, s.dup_refused[0].until_seq), (1000, None, None));
        // A Plan applied before any Plan was sent after the refusal changes nothing.
        assert_eq!(s.plan_applied(9, 4), 0);
        assert_eq!(s.dup_refused[0].until_seq, None);
        // The batch's Plan (no. 10; vanilla may give it the version of no. 9, a resend) goes out; a
        // later one does not move the tie on.
        assert_eq!(s.plan_sent(), 10);
        assert_eq!(s.plan_sent(), 11);
        assert_eq!(s.dup_refused[0].plan_no, Some(10));
        // An older Plan applied (no. 9, still waiting when no. 10 left) is not the refusing one.
        assert_eq!(s.plan_applied(9, 4), 0);
        assert_eq!(s.dup_refused.len(), 1);
        // No. 10 applied at edit seq 4, every edit of which the host has judged: forgotten at once,
        // and so the next legitimate edit (edit 5) is judged with no memory.
        assert_eq!(s.plan_applied(10, 4), 1);
        assert!(s.dup_refused.is_empty());
        assert!(s.reports_applied);
        let mut g = DupGuard::new(&board, &owned, &b).remembering(s.dup_refused.clone());
        g.at_edit(5);
        assert_eq!(g.check(2, &sell), None);
        // A later Plan applied also covers it.
        refuse_copy_in_batch(&mut s, 6, 2000);
        assert_eq!(s.plan_sent(), 12);
        s.plan_sent();
        assert_eq!(s.plan_applied(13, 6), 1);

        // Vanilla's guest also applies a Plan whose ack is behind its own edits once it has waited
        // long enough (0x140734124 against 0x14066c38c, 0x14039941e): its edits 8 and 9 were on the
        // way then, made on the board that showed the copy. Still judged; edit 10 is not.
        refuse_copy_in_batch(&mut s, 7, 3000);
        assert_eq!(s.plan_sent(), 14);
        assert_eq!(s.plan_applied(14, 9), 0);
        assert_eq!(s.dup_refused[0].until_seq, Some(9));
        let mut g = DupGuard::new(&board, &owned, &b).remembering(s.dup_refused.clone());
        g.at_edit(8);
        assert_eq!(g.check(2, &sell), Some(DupRefusal::RemovesRefused { line: L8.to_string() }));
        g.at_edit(9);
        assert!(g.check(2, &sell).is_some());
        let kept = g.into_memory();
        assert_eq!(kept.len(), 1);
        let mut g2 = DupGuard::new(&board, &owned, &b).remembering(kept.clone());
        g2.at_edit(10);
        assert_eq!(g2.check(2, &sell), None);
        // Once edit 9 is judged the memory is gone even if no later edit comes.
        s.remember_dup(kept, Some(9), 4000);
        assert!(s.dup_refused.is_empty());

        // A copy refused again after its Plan was sent starts a new window.
        refuse_copy_in_batch(&mut s, 11, 5000);
        assert_eq!(s.plan_sent(), 15);
        refuse_copy_in_batch(&mut s, 12, 6000);
        assert_eq!(s.dup_refused.len(), 1);
        let r = &s.dup_refused[0];
        assert_eq!((r.copies, r.seq, r.at_ms, r.plan_no, r.until_seq), (2, 12, 6000, None, None));
        assert_eq!(s.plan_applied(15, 12), 0, "no. 15 left before the second refusal");
        assert_eq!(s.plan_sent(), 16);
        assert_eq!(s.plan_applied(16, 12), 1);

        // A stage reset forgets everything (every board is sent again; edit seqs start again).
        refuse_copy_in_batch(&mut s, 13, 7000);
        s.stage_reset();
        assert!(s.dup_refused.is_empty());
        assert_eq!((s.last_edit_seq, s.judged_seq), (0, 0));
        assert!(s.reports_applied, "still a guest that reports");
        assert_eq!(s.plans_sent, 16, "counted as the guest counts: not reset");
    }

    #[test]
    fn bdup_review5_plan_want_and_the_fallback_forget_refused_copies() {
        // PLAN_WANT: the guest builds on the next Plan it gets; edits it sends from now on are made
        // on that board. Edits the host already has are still judged.
        let mut s = PlannerSlot::default();
        refuse_copy_in_batch(&mut s, 4, 1000);
        s.note_edit_seq(6);
        assert_eq!(s.plan_wanted(), 0, "edits 5 and 6 are held back, not judged yet");
        assert_eq!(s.dup_refused[0].until_seq, Some(6));
        let memory = s.dup_refused.clone();
        s.remember_dup(memory, Some(6), 2000);
        assert!(s.dup_refused.is_empty());
        refuse_copy_in_batch(&mut s, 7, 3000);
        assert_eq!(s.plan_wanted(), 1);

        // Fallback, for a guest that never sends PLAN_APPLIED (an older mod with the same protocol).
        let mut s = PlannerSlot::default();
        refuse_copy_in_batch(&mut s, 4, 1000);
        assert_eq!(s.forget_stale_dup(1000 + DUP_REFUSED_FALLBACK_MS - 1), 0);
        assert_eq!(s.forget_stale_dup(1000 + DUP_REFUSED_FALLBACK_MS), 1);
        assert!(s.dup_refused.is_empty());
        // A guest that reports is never timed out: its reports are exact.
        refuse_copy_in_batch(&mut s, 5, 2000);
        s.plan_sent();
        s.plan_applied(0, 5);
        assert!(s.reports_applied);
        assert_eq!(s.forget_stale_dup(2000 + 10 * DUP_REFUSED_FALLBACK_MS), 0);
        assert_eq!(s.dup_refused.len(), 1);
    }

    #[test]
    fn bdup_review5_owed_cuts_pass_and_every_copied_line_is_remembered() {
        let mut b = OwnerBook::default();
        b.set(L8, 1);
        b.set(W4C, 3);
        let (owned, board) = (lines(&[L8, W4C]), lines(&[L8, W4C]));
        // Finding 2b: with the copy remembered, an edit with `owed` (a paid cut of player 1's L8)
        // passes; a sale (no `owed`, or `owed = 0`) does not.
        let mut g = DupGuard::new(&board, &owned, &b).remembering(remembered(L8));
        let piece = "p zone = 4 14504.617 9823.671 14700.000 9823.671 14700.000 9625.251 14504.617 9625.251 1 1 1 1";
        assert_eq!(g.check(2, &edit_info(&format!("- {L8}\n+ {piece}\nowed = {}\n", money_to_text(50.0)))), None);
        assert_eq!(g.check(2, &edit_info(&format!("- {L8}\nowed = {}\n", money_to_text(50.0)))), None);
        assert!(g.check(2, &edit_info(&format!("- {L8}\nowed = 0\n"))).is_some());
        assert!(g.check(2, &edit_info(&format!("- {L8}\n"))).is_some());
        // Nit: one edit that copies two lines of other players has both remembered.
        let mut g = DupGuard::new(&board, &owned, &b);
        let both = edit_info(&format!("+ {L8}\n+ {W4C}\n"));
        let why = g.check(2, &both).unwrap();
        assert_eq!(why, DupRefusal::Copies { line: L8.to_string(), owner: Some(1) });
        g.refuse(&why, 2, 4, &both);
        assert_eq!(g.check(2, &edit_info(&format!("- {W4C}\n"))), Some(DupRefusal::RemovesRefused { line: W4C.to_string() }));
        let mem = g.into_memory();
        assert_eq!(mem.iter().map(|r| r.line.as_str()).collect::<Vec<_>>(), vec![L8, W4C]);
        // A `RemovesRefused` refusal adds nothing to the memory.
        let mut g = DupGuard::new(&board, &owned, &b);
        g.refuse(&DupRefusal::RemovesRefused { line: L8.to_string() }, 2, 5, &edit_info(&format!("- {L8}\n")));
        assert!(g.into_memory().is_empty());
    }

    #[test]
    fn bdup_a_new_copy_never_takes_another_players_copy() {
        // The live sequence: P2 (1) owns L; a host tick ran while P3's (2) batch waited, before
        // vanilla applied P3's identical copy, and took P2's copy out of the batch base (`owned
        // lines 4 -> 6`). Before B-DUP P3 then owned both copies and refunded P2's 553.15.
        let mut b = OwnerBook::default();
        b.set(G4C, 1);
        b.set(L8, 1);
        let base = lines(&[G4C, L8]);
        let (hb, ha) = host_change_lists(&base, &base, &lines(&[L8]), &[], &base);
        assert!(b.apply_change(&hb, &ha, HOST).is_empty());
        assert_eq!(b.owners_of(L8), &[1], "the host's tick keeps P2's copy in the book");
        let base = batch_base_after_host_tick(&base, &hb, &ha, &b);
        assert_eq!(base, lines(&[G4C, L8]), "and in the batch base");
        assert!(b.apply_change(&base, &lines(&[G4C, L8, L8]), 2).is_empty());
        assert_eq!(b.owners_of(L8), &[1, 2]);
        assert_eq!((b.lines_of(1).len(), b.lines_of(2).len()), (2, 1));
        // Defense in depth: even with a base that misses P2's copy (the book still has it), the new
        // copy is P3's own and P2's stays P2's (the T-106 code gave P3 both).
        let mut d = OwnerBook::default();
        d.set(G4C, 1);
        d.set(L8, 1);
        assert!(d.apply_change(&lines(&[G4C]), &lines(&[G4C, L8, L8]), 2).is_empty());
        assert_eq!(d.owners_of(L8), &[1, 2]);
        // The Plans: each guest has one own copy; P3's refund takes P3's copy, and a second refund
        // by P3 finds no copy of its own (shown as `p`, so vanilla's guard refuses it on P3).
        let text = format!("money = 1\ng {}\ng {}\n", &L8[2..], &L8[2..]);
        let pre = |t: &str| t.lines().filter(|l| l.ends_with(&L8[2..])).map(|l| l[..2].to_string()).collect::<Vec<_>>();
        assert_eq!(pre(&rewrite_plan_text(&text, 1, &b, false, &RecipientVals::default())), vec!["g ", "p "]);
        assert_eq!(pre(&rewrite_plan_text(&text, 2, &b, false, &RecipientVals::default())), vec!["p ", "g "]);
        let removed = b.apply_change(&lines(&[G4C, L8, L8]), &lines(&[G4C, L8]), 2);
        assert_eq!(removed, vec![(L8.to_string(), Some(2))]);
        assert_eq!(b.owners_of(L8), &[1]);
        let text1 = format!("money = 1\ng {}\n", &L8[2..]);
        assert_eq!(pre(&rewrite_plan_text(&text1, 2, &b, false, &RecipientVals::default())), vec!["p "]);
        // The old "re-entering copy" case still works: the builder's own copy comes back without a
        // new copy (one copy, not two), and the host's change brings any copy back unchanged.
        let mut own = OwnerBook::default();
        own.set(L8, 1);
        own.apply_change(&[], &lines(&[L8]), 1);
        assert_eq!(own.owners_of(L8), &[1]);
        own.apply_change(&[], &lines(&[L8]), HOST);
        assert_eq!(own.owners_of(L8), &[1]);
        // An away (parked) copy outside the list stays the away player's; the new copy is the
        // new builder's.
        let mut away = OwnerBook::default();
        away.set(L8, parked_owner(3));
        away.apply_change(&[], &lines(&[L8]), 2);
        let mut o = away.owners_of(L8).to_vec();
        o.sort_unstable();
        assert_eq!(o, vec![2, parked_owner(3)]);
    }

    #[test]
    fn bdup_own_duplicate_stays_allowed_and_counted() {
        // Player 1 copies its own zone; a host tick before vanilla applied it took the old copy
        // out of the base too. Both copies are player 1's.
        let mut b = OwnerBook::default();
        b.set(L8, 1);
        let base = lines(&[L8]);
        let (hb, ha) = host_change_lists(&base, &base, &lines(&[L8]), &[], &base);
        b.apply_change(&hb, &ha, HOST);
        let base = batch_base_after_host_tick(&base, &hb, &ha, &b);
        b.apply_change(&base, &lines(&[L8, L8]), 1);
        assert_eq!(b.owners_of(L8), &[1, 1]);
    }

    #[test]
    fn bdup_host_copy_of_a_guest_or_away_line_is_caught() {
        let host_wall = "p zone = 2 13719.676 10811.434 14181.428 10811.434";
        let old = format!("money = 1\n{G4C}\n{host_wall}\n{L8}\n");
        let new = format!("{old}{L8}\n");
        let owned = lines(&[G4C, L8]);
        let mut b = OwnerBook::default();
        b.set(G4C, 2);
        b.set(L8, 1);
        assert_eq!(host_copied_line(&old, &new, &owned, &b, &[]), Some((L8.to_string(), Some(1))));
        // An away player's line (D-24, hidden from the list or not) counts too.
        let mut p = OwnerBook::default();
        p.set(L8, parked_owner(3));
        assert_eq!(host_copied_line(&old, &new, &[], &p, &[]), Some((L8.to_string(), Some(parked_owner(3)))));
        // A guest line of unknown builder: caught, owner unknown.
        assert_eq!(host_copied_line(&old, &new, &owned, &OwnerBook::default(), &[]), Some((L8.to_string(), None)));
        // The host's own line copied: allowed; so is a carried (plain) host line.
        let own = format!("{old}{host_wall}\n");
        assert_eq!(host_copied_line(&old, &own, &owned, &b, &[]), None);
        let carried = "zone = 2 1.5 1.5 2.5 2.5";
        let old_c = format!("{old}{carried}\n");
        assert_eq!(host_copied_line(&old_c, &format!("{old_c}p {carried}\n"), &owned, &b, &[]), None);
        // A guest's copy queued in an open batch is not the host's edit.
        assert_eq!(host_copied_line(&old, &new, &owned, &b, &lines(&[L8])), None);
        // Nothing new, or a new line nobody has: nothing to undo.
        assert_eq!(host_copied_line(&old, &old, &owned, &b, &[]), None);
        assert_eq!(host_copied_line(&old, &format!("{old}p zone = 2 9.5 9.5 8.5 8.5\n"), &owned, &b, &[]), None);
    }

    #[test]
    fn bdup_c_a_refund_of_one_of_two_copies_seen_by_a_host_tick_is_the_batchs() {
        // C (live 16175131): P3 (2) refunds one of its two copies; vanilla applied it before the
        // host's tick read the list, which still holds the other copy, so "in neither list"
        // missed it and the batch logged nothing.
        let mut b = OwnerBook::default();
        b.set(G4C, 2);
        b.add(L8, 2);
        b.add(L8, 2);
        let base = lines(&[G4C, L8, L8]);
        let now = lines(&[G4C, L8]);
        let (hb, ha) = host_change_lists(&now, &now, &[], &lines(&[L8]), &base);
        assert_eq!((hb.clone(), ha.clone()), (base.clone(), base.clone()));
        assert!(b.apply_change(&hb, &ha, HOST).is_empty());
        assert_eq!(b.count(L8), 2, "the host's tick leaves the refund to the batch");
        let base = batch_base_after_host_tick(&base, &hb, &ha, &b);
        assert_eq!(base.len(), 3);
        assert_eq!(b.apply_change(&base, &now, 2), vec![(L8.to_string(), Some(2))]);
        // The tick seeing the removal itself still works (removed during the tick).
        let (hb, ha) = host_change_lists(&lines(&[G4C, L8, L8]), &now, &[], &lines(&[L8]), &lines(&[G4C, L8, L8]));
        assert_eq!((hb.len(), ha.len()), (3, 3));
    }

    #[test]
    fn bdup_a_the_batch_plan_shows_a_refunded_copy_gone() {
        // A (live Plan v3 -> player 3, ack 2): P4 (3) refunds its copy; the host's copy is left.
        // The Plan sent inside the tick, before `finish_batch`, must show the copy left as the
        // host's (`p`), not P4's.
        let mut b = OwnerBook::default();
        b.set(G4C, 3);
        b.set(L4C, 3);
        let before = lines(&[G4C, L4C]);
        let owned = lines(&[G4C]);
        let board = lines(&[G4C, W4C, L4C]);
        let shown = batch_plan_book(&b, &before, &lines(&[L4C]), &owned, &board, 3).unwrap();
        assert_eq!(shown.count(L4C), 0);
        let t = rewrite_plan_text(&format!("money = 1\ng {}\n{W4C}\n{L4C}\n", &G4C[2..]), 3, &shown, false, &RecipientVals::default());
        assert_eq!(zone_prefixes(&t), vec!["p "], "{t}");
        // The batch's new lines are the sender's, as before; an unchanged list keeps the book.
        let shown = batch_plan_book(&b, &before, &[], &lines(&[G4C, L4C, L8]), &board, 3).unwrap();
        assert_eq!(shown.get(L8), Some(3));
        assert!(batch_plan_book(&b, &before, &[], &before, &board, 3).is_none());
    }

    // ---- Gemini review of v0.1.8 (docs/handoff/research/review-v018-gemini.md) ----

    #[test]
    fn review3_f1_per_player_allows_owed_cuts_and_snaps_of_p_lines() {
        // Finding 1: every build of the stage is a `p ` line, so a cut (with `owed`) or a snap
        // rewrite of another player's line is sent as `- p `. Only a pure removal is a stale sale.
        let mut b = OwnerBook::default();
        b.set(L8, 1);
        let (owned, board) = (lines(&[L8]), lines(&[L8, W4C]));
        let mut g = DupGuard::new(&board, &owned, &b);
        let piece = "p zone = 4 14504.617 9823.671 14700.000 9823.671 14700.000 9625.251 14504.617 9625.251 1 1 1 1";
        assert_eq!(g.check(2, &edit_info(&format!("- {L8}\n+ {piece}\nowed = {}\n", money_to_text(50.0)))), None);
        // `owed` alone (the whole line went): vanilla counted it as the partner's.
        assert_eq!(g.check(2, &edit_info(&format!("- {L8}\nowed = {}\n", money_to_text(50.0)))), None);
        let snapped = "p zone = 5 14504.617 9823.671 14759.729 9823.671 14759.729 9724.461 14759.729 9625.251 14504.617 9625.251 1 1 1 1 1";
        assert_eq!(g.check(2, &edit_info(&format!("- {L8}\n+ {snapped}\n"))), None);
        assert_eq!(g.check(2, &edit_info(&format!("- {W4C}\n+ p zone = 2 13719.676 10811.434 13900.000 10811.434\nowed = {}\n", money_to_text(9.0)))), None);
        // A pure removal is judged only for a copy the host refused the sender (`RefusedCopy`).
        let sell = edit_info(&format!("- {L8}\n"));
        assert_eq!(g.check(2, &sell), None);
        let mut g = DupGuard::new(&board, &owned, &b).remembering(remembered(L8));
        assert!(matches!(g.check(2, &sell), Some(DupRefusal::RemovesRefused { .. })));
        let sell_build = edit_info(&format!("- {L8}\n+ {G4C}\nowed = 0\n"));
        assert!(matches!(g.check(2, &sell_build), Some(DupRefusal::RemovesRefused { .. })));
    }

    #[test]
    fn review3_f2_missing_copies_never_exceed_the_board() {
        // Finding 2b: the book has two guest copies, the board one: one copy is missing, not two.
        let mut b = OwnerBook::default();
        b.add(L8, 1);
        b.add(L8, 2);
        assert_eq!(b.snapshot_extra_owned(&[], &lines(&[L8])), lines(&[L8]));
        assert_eq!(b.desired_vanilla_owned_lines(&[], &lines(&[L8])).unwrap().1, lines(&[L8]));
        assert_eq!(b.effective_vanilla_owned_lines(&[], &lines(&[L8]), false).1, lines(&[L8]));
        // With no board read, the board_tracked copies all count, as before.
        b.board_tracked.insert(L8.to_string());
        assert_eq!(b.snapshot_extra_owned(&[], &[]), lines(&[L8, L8]));
    }

    #[test]
    fn review3_f3_host_deleting_an_away_copy_leaves_the_active_copy() {
        // Finding 3: active player 1 and away slot 3 hold identical copies; under host_controls the
        // host deletes the away copy (vanilla credits the host directly).
        let mut b = OwnerBook::default();
        b.add(L8, 1);
        b.add(L8, parked_owner(3));
        let two = lines(&[L8, L8]);
        let one = lines(&[L8]);
        let hc = b.apply_host_change(&two, &one, &two, &one, &[], true, false);
        assert_eq!(b.owners_of(L8), &[1], "player 1 keeps its copy");
        assert_eq!(hc.parked_removed, vec![(L8.to_string(), parked_owner(3))], "the away refund is split");
        assert!(hc.owned_removed.is_empty(), "{:?}", hc.owned_removed);
    }

    #[test]
    fn review3_f3_hidden_away_copy_does_not_take_the_active_copy_out_of_the_lists() {
        // The away copies are not in the owned list (only player 1's is): an unrelated host build
        // must leave every copy where it is.
        let mut b = OwnerBook::default();
        b.add(L8, parked_owner(3));
        b.add(L8, parked_owner(3));
        b.add(L8, 1);
        let owned = lines(&[L8]);
        let board = lines(&[L8, L8, L8]);
        let board_after = lines(&[L8, L8, L8, G4C]);
        let hc = b.apply_host_change(&owned, &owned, &board, &board_after, &[], true, true);
        assert!(hc.owned_removed.is_empty() && hc.parked_removed.is_empty(), "{hc:?}");
        let mut o = b.owners_of(L8).to_vec();
        o.sort_unstable();
        assert_eq!(o, vec![1, parked_owner(3), parked_owner(3)]);
    }

    #[test]
    fn review3_f4_a_sale_of_the_active_copy_keeps_the_away_copies() {
        // Finding 4: only player 1's copy is in the owned list; player 1 sells it. The away copies
        // (one or two of slot 3) stay slot 3's.
        let mut b = OwnerBook::default();
        b.add(L8, 1);
        b.add(L8, parked_owner(3));
        assert_eq!(b.apply_change(&lines(&[L8]), &[], 1), vec![(L8.to_string(), Some(1))]);
        assert_eq!(b.owners_of(L8), &[parked_owner(3)]);
        let mut b = OwnerBook::default();
        b.add(L8, 1);
        b.add(L8, parked_owner(3));
        b.add(L8, parked_owner(3));
        b.apply_change(&lines(&[L8]), &[], 1);
        assert_eq!(b.owners_of(L8), &[parked_owner(3), parked_owner(3)]);
        // A removal the book cannot tell apart takes a list copy, not an away one.
        let mut b = OwnerBook::default();
        b.add(L8, parked_owner(3));
        b.add(L8, 1);
        assert_eq!(b.removal_owners(&lines(&[L8]), HOST), vec![Some(1)]);
    }

    #[test]
    fn review3_f4_two_kept_away_copies_are_both_restored() {
        // Finding 4.2: two kept away copies of one slot come back as two, and the line stays
        // tracked against the board while the list holds fewer copies than the book.
        let mut b = OwnerBook::default();
        b.add(L8, parked_owner(3));
        b.add(L8, parked_owner(3));
        b.add(L8, 1);
        let board = lines(&[L8, L8, L8]);
        let before = lines(&[L8, L8, L8]);
        let after = lines(&[L8, L8]);
        // A host tick where the list loses a copy while the board keeps all three (vanilla
        // re-derived its list): the away copies are neither taken nor reported sold.
        let hc = b.apply_host_change(&before, &after, &board, &board, &[], true, false);
        assert_eq!(hc.parked_removed, vec![]);
        assert_eq!(b.owners_of(L8).iter().filter(|&&o| o == parked_owner(3)).count(), 2, "{:?}", b.owners_of(L8));
    }

    #[test]
    fn review3_f5_hidden_away_copy_first_does_not_hide_the_active_copy() {
        // Finding 5: copy 0 of the book is away, the owned list holds one copy: the active copy
        // must still be in the effective list.
        let mut b = OwnerBook::default();
        b.add(L8, parked_owner(3));
        b.add(L8, 1);
        let (keep, extra) = b.effective_vanilla_owned_lines(&lines(&[L8]), &lines(&[L8, L8]), true);
        let n = keep.iter().filter(|k| **k).count() + extra.len();
        assert_eq!(n, 1, "keep {keep:?}, extra {extra:?}");
    }

    #[test]
    fn review3_f7_a_group_copy_goes_before_another_players_private_copy() {
        // Finding 7: [player 1, GROUP]; player 2 sells "its" `g ` copy (the group one).
        let mut b = OwnerBook::default();
        b.add(L8, 1);
        b.add(L8, GROUP);
        assert_eq!(b.removal_owners(&lines(&[L8]), 2), vec![Some(GROUP)]);
        let two = lines(&[L8, L8]);
        let mut c = b.clone();
        assert_eq!(c.apply_change(&two, &lines(&[L8]), 2), vec![(L8.to_string(), Some(GROUP))]);
        assert_eq!(c.owners_of(L8), &[1]);
        // B-DUP, a refused copy remembered: one group copy lets player 2 remove one copy, not
        // player 1's too.
        let mut g = DupGuard::new(&two, &two, &b).remembering(remembered(L8));
        let sell = edit_info(&format!("- {L8}\n"));
        assert_eq!(g.check(2, &sell), None);
        g.apply(2, &sell);
        assert_eq!(g.check(2, &sell), Some(DupRefusal::RemovesRefused { line: L8.to_string() }));
    }

    #[test]
    fn review3_f9_copy_counted_nits() {
        // clear_board_tracked_in: one of two copies in the list keeps the line tracked.
        let mut b = OwnerBook::default();
        b.add(L8, 1);
        b.add(L8, parked_owner(3));
        b.board_tracked.insert(L8.to_string());
        b.clear_board_tracked_in(&lines(&[L8]));
        assert!(b.is_board_tracked(L8));
        b.clear_board_tracked_in(&lines(&[L8, L8]));
        assert!(!b.is_board_tracked(L8));
        // batch_base_after_host_tick: the book's one copy is the one the base held already; a
        // second copy the host's change brought in is not known to be anyone's.
        let mut one = OwnerBook::default();
        one.set(L8, 1);
        assert_eq!(batch_base_after_host_tick(&lines(&[L8]), &lines(&[L8]), &lines(&[L8, L8]), &one), lines(&[L8]));
        // batch_plan_book: an unchanged list with a batch removal of a board_tracked line.
        let mut t = OwnerBook::default();
        t.set(L8, 1);
        t.board_tracked.insert(L8.to_string());
        let shown = batch_plan_book(&t, &[], &lines(&[L8]), &[], &[], 1).expect("the removal is shown");
        assert_eq!(shown.count(L8), 0);
        // A synced copy of a line the base holds once joins the base as a second copy.
        assert_eq!(synced_base_additions(&lines(&[L8]), &lines(&[L8]), &lines(&[L8, L8])), lines(&[L8]));
        assert!(synced_base_additions(&lines(&[L8, L8]), &lines(&[L8]), &lines(&[L8, L8])).is_empty());
    }
}
