//! Pure per-player co-op save logic (v0.1.3 sidecar): stable player IDs, INI sidecar
//! serialization, vanilla save fingerprinting, deterministic slot assignment / mid-plan reclaim /
//! alias recording, cash & line-multiset invariants, absent-player build policies, and projection
//! back into vanilla's two-sided `.progress` save.
//!
//! No game memory or Windows APIs are touched here, so everything is unit-tested.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Write as _};
use std::path::Path;
use std::str::FromStr;

use crate::ini_edit;

/// Current sidecar format version written to `[book] version = ...`.
pub const FORMAT_VERSION: u32 = 1;

/// Host slot index (0 = host, 1..=7 = guests).
pub const HOST_SLOT: u8 = 0;

/// Highest slot number a sidecar may hold (8 players: host 0 and guests 1..=7).
pub const MAX_SLOT: u8 = 7;

/// Relative tolerance used by [`check_invariant`] for team cash conservation.
const CASH_REL_TOL: f64 = 1e-6;

/// Maximum sane money value (`cash`, `carry`, or `cash + carry`) for a single save slot (T-88).
///
/// Justification (`docs/handoff/research/money-cap-v0.1.3.md` and `config.ini`):
/// - Vanilla clamps each player's planning cash every frame (`sub_1401ab250`) to the sum of the
///   campaign's solo stage grants so far (e.g. ~$20,407 at Miami L4, ~$63,104 across all 11
///   stages of New York).
/// - `1e7` ($10,000,000) is ~150x an entire 11-stage campaign total, leaving wide headroom for
///   custom economy mods, mutators, or `share_with_team` pooling across 8 players.
/// - Vanilla stores cash, carry, and wire money in `f32`, where whole dollars stay exact up to
///   2^24 (~1.68e7); keeping every slot at or below `1e7` keeps `f32` exact to the dollar and
///   prevents 8-slot `f64` sums (<= 8e7) from overflowing or losing precision in the invariant.
pub const MAX_SLOT_MONEY: f64 = 1e7;

/// Validate one slot's `cash` and `carry` values (T-88): both must be finite and within
/// `MAX_SLOT_MONEY` in magnitude, and so must their sum.
///
/// A balance may legitimately be slightly negative: an away player's parked money is charged by a
/// reprice (`SaveSession::adjust_parked_money`, `plan_host` reprice paths) or moved by a rescale
/// with no lower limit, and the save writes that value as is. Rejecting it at load would throw the
/// whole slot away, so negative values down to `-MAX_SLOT_MONEY` load normally (v0.1.6 part 3).
pub fn validate_slot_money(cash: f64, carry: f64) -> Result<(), String> {
    // A huge value (1e308) printed with `{}` is 309 digits long; the log gets the short form.
    let show = |v: f64| if v.abs() < 1e12 { format!("{v}") } else { format!("{v:e}") };
    let (cash_s, carry_s, total_s) = (show(cash), show(carry), show(cash + carry));
    if !cash.is_finite() {
        return Err(format!("non-finite float for 'cash': {cash}"));
    }
    if !carry.is_finite() {
        return Err(format!("non-finite float for 'carry': {carry}"));
    }
    if cash.abs() > MAX_SLOT_MONEY {
        return Err(format!("'cash' {cash_s} exceeds maximum magnitude {MAX_SLOT_MONEY}"));
    }
    if carry.abs() > MAX_SLOT_MONEY {
        return Err(format!("'carry' {carry_s} exceeds maximum magnitude {MAX_SLOT_MONEY}"));
    }
    let total = cash + carry;
    if !total.is_finite() || total.abs() > MAX_SLOT_MONEY {
        return Err(format!("'cash' + 'carry' ({total_s}) exceeds maximum magnitude {MAX_SLOT_MONEY}"));
    }
    Ok(())
}

/// A save slot that failed money validation when loading or sanitizing a [`CoopBook`] (T-88).
///
/// Its build lines were moved to [`CoopBook::group_lines`] so they are never lost, while its IDs
/// and slot index are remembered here so the slot's player starts fresh with a notice instead of
/// inheriting corrupt money or taking over another absent player's slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidSlot {
    pub slot: u8,
    pub ids: Vec<PlayerId>,
    pub name: String,
    pub reason: String,
}

/// Stable cross-session player identifier: either a SteamID64 proved by the transport or a
/// locally generated 128-bit ID for direct-TCP play.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PlayerId {
    Steam(u64),
    Local(u128),
}

impl PlayerId {
    /// Canonical text form: `steam:<decimal u64>` or `local:<32 lowercase hex digits>`.
    pub fn to_text(&self) -> String {
        match self {
            Self::Steam(id) => format!("steam:{id}"),
            Self::Local(id) => format!("local:{id:032x}"),
        }
    }

    /// Parse `steam:<u64>` or `local:<32 hex>`.
    pub fn parse(s: &str) -> Result<Self, String> {
        let s = s.trim();
        if let Some(rest) = s.strip_prefix("steam:") {
            if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
                return Err(format!("invalid steam player id: {s:?}"));
            }
            let id = rest.parse::<u64>().map_err(|e| format!("invalid steam player id {s:?}: {e}"))?;
            return Ok(Self::Steam(id));
        }
        if let Some(rest) = s.strip_prefix("local:") {
            if rest.len() != 32 || !rest.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(format!("invalid local player id (expected 32 hex digits): {s:?}"));
            }
            let id = u128::from_str_radix(rest, 16)
                .map_err(|e| format!("invalid local player id {s:?}: {e}"))?;
            return Ok(Self::Local(id));
        }
        Err(format!("unknown player id scheme: {s:?}"))
    }
}

impl fmt::Display for PlayerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_text())
    }
}

impl FromStr for PlayerId {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Which kind of vanilla resume point the sidecar accompanies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeKind {
    /// Mid-planning save (`resume_board = 1`).
    Board,
    /// Results-screen CONTINUE save (`resume_board = 0`, next stage start).
    Start,
}

impl ResumeKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Board => "board",
            Self::Start => "start",
        }
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "board" => Ok(Self::Board),
            "start" => Ok(Self::Start),
            other => Err(format!("invalid resume_kind: {other:?}")),
        }
    }
}

/// Per-slot state recorded in the sidecar for one original player slot.
///
/// # Meaning of `cash` vs `carry`
/// - `cash` is the money the player has right now.
/// - `carry` is leftover money from the previous won stage that has **not** been added to `cash`
///   yet:
///   - In a [`ResumeKind::Start`] save (written at the results screen, before the next stage's
///     money is granted), the leftover lives in `carry` and `cash` is normally `0.0`.
///   - In a [`ResumeKind::Board`] save (mid-planning), the carried money is already inside `cash`,
///     so the caller writes `carry = 0.0`.
/// - Team money is therefore always `sum(cash + carry)` across all slots.
#[derive(Debug, Clone, PartialEq)]
pub struct SlotRecord {
    /// Original slot index: 0 = host, 1..=7 = guests.
    pub slot: u8,
    /// Player IDs bound to this slot; the first is the original owner and confirmed takeovers
    /// append aliases.
    pub ids: Vec<PlayerId>,
    pub name: String,
    pub color: [u8; 3],
    /// Unix timestamp (seconds) when this slot was last seen.
    pub last_seen: u64,
    /// The money the player has right now (`0.0` in a typical [`ResumeKind::Start`] save; includes
    /// carried leftover in a [`ResumeKind::Board`] save).
    pub cash: f64,
    /// Leftover from the previous won stage that has not been added to `cash` yet (non-zero in a
    /// [`ResumeKind::Start`] save; `0.0` in a [`ResumeKind::Board`] save).
    pub carry: f64,
    /// Explicit "granted this stage" flag (F5): `true` when this slot has already received the
    /// current stage's cash grant (active mid-planning save), `false` when it has not yet
    /// received this stage's grant (stage-start save, parked from an earlier stage, or after
    /// absent money was shared with the team).
    pub granted: bool,
    /// Opaque loadout item lines.
    pub loadout: Vec<String>,
    /// Exact board lines owned by this slot (opaque text).
    pub lines: Vec<String>,
}

/// Complete sidecar save book for one campaign resume point.
#[derive(Debug, Clone, PartialEq)]
pub struct CoopBook {
    pub campaign_key: String,
    pub stage: u32,
    pub resume_kind: ResumeKind,
    pub fingerprint: u64,
    /// Player count the planning cash in this book was granted (or last rescaled) for, so a
    /// continue with another count can rescale it (`0` = not recorded).
    pub money_players: u32,
    pub slots: Vec<SlotRecord>,
    /// Builds of the shared guest group (a save continued without its per-player record, option
    /// B): every guest may edit them and a sale refunds the seller. Written `group_line = ..`.
    pub group_lines: Vec<String>,
    /// Slots isolated at load/validation time because their money failed [`validate_slot_money`]
    /// (T-88). Never written back to INI; empty for any valid book.
    pub invalid_slots: Vec<InvalidSlot>,
}

impl CoopBook {
    /// Look up a slot record by its original slot number.
    pub fn slot(&self, slot: u8) -> Option<&SlotRecord> {
        self.slots.iter().find(|s| s.slot == slot)
    }

    /// Team total `sum(cash + carry)` across every slot in the book.
    pub fn total_cash_and_carry(&self) -> f64 {
        self.slots.iter().map(|s| s.cash + s.carry).sum()
    }

    /// Validate every slot in `self.slots` individually (T-88). Any slot failing
    /// [`validate_slot_money`] is removed from `self.slots`, its build lines are moved into
    /// `self.group_lines` (never lost), and an [`InvalidSlot`] entry is recorded in
    /// `self.invalid_slots`. Valid slots are untouched. Returns the newly isolated slots.
    pub fn sanitize_slots(&mut self) -> Vec<InvalidSlot> {
        let mut kept = Vec::with_capacity(self.slots.len());
        let mut newly_invalid = Vec::new();
        for s in std::mem::take(&mut self.slots) {
            match validate_slot_money(s.cash, s.carry) {
                Ok(()) => kept.push(s),
                Err(reason) => {
                    self.group_lines.extend(s.lines);
                    let inv = InvalidSlot {
                        slot: s.slot,
                        ids: s.ids,
                        name: s.name,
                        reason,
                    };
                    newly_invalid.push(inv.clone());
                    if !self.invalid_slots.iter().any(|x| x.slot == inv.slot) {
                        self.invalid_slots.push(inv);
                    }
                }
            }
        }
        self.slots = kept;
        newly_invalid
    }
}

/// Strip control characters (`\r`, `\n`, `\0`, etc.) before writing a single-line INI value (F20).
fn strip_ctrl(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect()
}

/// Serialize a [`CoopBook`] into the version-1 sidecar INI text format.
///
/// Floats use `{:?}` (shortest exact decimal round-trip for `f64`). Opaque text lists (`line`,
/// `item`) and strings (`name`, `campaign_key`) are stripped of control characters and written
/// after `<key> = `.
pub fn to_ini(book: &CoopBook) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "[book]");
    let _ = writeln!(out, "version = {FORMAT_VERSION}");
    let _ = writeln!(out, "campaign_key = {}", strip_ctrl(&book.campaign_key));
    let _ = writeln!(out, "stage = {}", book.stage);
    let _ = writeln!(out, "resume_kind = {}", book.resume_kind.as_str());
    let _ = writeln!(out, "fingerprint = 0x{:016x}", book.fingerprint);
    let _ = writeln!(out, "money_players = {}", book.money_players);
    for line in &book.group_lines {
        let _ = writeln!(out, "group_line = {}", strip_ctrl(line));
    }

    for slot in &book.slots {
        out.push('\n');
        let _ = writeln!(out, "[slot {}]", slot.slot);
        for id in &slot.ids {
            let _ = writeln!(out, "id = {}", id.to_text());
        }
        let _ = writeln!(out, "name = {}", strip_ctrl(&slot.name));
        let _ = writeln!(out, "color = {} {} {}", slot.color[0], slot.color[1], slot.color[2]);
        let _ = writeln!(out, "last_seen = {}", slot.last_seen);
        let _ = writeln!(out, "cash = {:?}", slot.cash);
        let _ = writeln!(out, "carry = {:?}", slot.carry);
        let _ = writeln!(out, "granted = {}", slot.granted);
        for item in &slot.loadout {
            let _ = writeln!(out, "item = {}", strip_ctrl(item));
        }
        for line in &slot.lines {
            let _ = writeln!(out, "line = {}", strip_ctrl(line));
        }
    }
    out
}

#[derive(Default)]
struct SlotBuilder {
    slot: u8,
    ids: Vec<PlayerId>,
    name: Option<String>,
    color: Option<[u8; 3]>,
    last_seen: Option<u64>,
    cash: Option<f64>,
    carry: Option<f64>,
    money_err: Option<String>,
    granted: Option<bool>,
    loadout: Vec<String>,
    lines: Vec<String>,
}

impl SlotBuilder {
    fn new(slot: u8) -> Self {
        Self { slot, ..Self::default() }
    }

    fn finish(self, resume_kind: ResumeKind) -> Result<Result<SlotRecord, (InvalidSlot, Vec<String>)>, String> {
        let s = self.slot;
        let cash = self.cash.ok_or_else(|| format!("[slot {s}] missing required key 'cash'"))?;
        let carry = self.carry.ok_or_else(|| format!("[slot {s}] missing required key 'carry'"))?;
        let name = self.name.ok_or_else(|| format!("[slot {s}] missing required key 'name'"))?;
        let color = self.color.ok_or_else(|| format!("[slot {s}] missing required key 'color'"))?;
        let last_seen = self
            .last_seen
            .ok_or_else(|| format!("[slot {s}] missing required key 'last_seen'"))?;
        if let Some(reason) = self.money_err.or_else(|| validate_slot_money(cash, carry).err()) {
            return Ok(Err((InvalidSlot { slot: s, ids: self.ids, name, reason }, self.lines)));
        }
        // F5: legacy sidecars without `granted` default to the old convention so they still load.
        let granted = self
            .granted
            .unwrap_or_else(|| resume_kind == ResumeKind::Board && !(cash == 0.0 && carry > 0.0));
        Ok(Ok(SlotRecord {
            slot: s,
            ids: self.ids,
            name,
            color,
            last_seen,
            cash,
            carry,
            granted,
            loadout: self.loadout,
            lines: self.lines,
        }))
    }
}

enum Section {
    None,
    Book,
    Slot(SlotBuilder),
    Unknown,
}

fn parse_u64_hex_or_dec(s: &str) -> Result<u64, String> {
    let t = s.trim();
    if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).map_err(|e| format!("invalid hex u64 {t:?}: {e}"))
    } else {
        t.parse::<u64>().map_err(|e| format!("invalid u64 {t:?}: {e}"))
    }
}

fn parse_color(s: &str) -> Result<[u8; 3], String> {
    let parts: Vec<&str> = s.split_whitespace().collect();
    if parts.len() != 3 {
        return Err(format!("invalid color (expected 'R G B'): {s:?}"));
    }
    let r = parts[0].parse::<u8>().map_err(|e| format!("invalid color R {:?}: {e}", parts[0]))?;
    let g = parts[1].parse::<u8>().map_err(|e| format!("invalid color G {:?}: {e}", parts[1]))?;
    let b = parts[2].parse::<u8>().map_err(|e| format!("invalid color B {:?}: {e}", parts[2]))?;
    Ok([r, g, b])
}

/// Parse a sidecar INI text produced by [`to_ini`].
///
/// Unknown keys and unknown sections are ignored; missing required keys or unsupported versions
/// return an error. Values for `line`, `item`, `name`, and `campaign_key` are kept verbatim after
/// the single space following `=`, so lines containing spaces, `=`, or `#` round-trip unchanged.
pub fn from_ini(text: &str) -> Result<CoopBook, String> {
    let mut version: Option<u32> = None;
    let mut campaign_key: Option<String> = None;
    let mut stage: Option<u32> = None;
    let mut resume_kind: Option<ResumeKind> = None;
    let mut fingerprint: Option<u64> = None;
    let mut money_players: u32 = 0;
    let mut group_lines: Vec<String> = Vec::new();

    let mut slot_builders: Vec<SlotBuilder> = Vec::new();
    let mut seen_slots: BTreeSet<u8> = BTreeSet::new();
    let mut section = Section::None;

    for (line_no, raw_line) in text.lines().enumerate() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            if let Section::Slot(builder) = std::mem::replace(&mut section, Section::None) {
                slot_builders.push(builder);
            }
            let header = trimmed[1..trimmed.len() - 1].trim();
            let header_lower = header.to_ascii_lowercase();
            if header_lower == "book" {
                section = Section::Book;
            } else if let Some(rest) = header_lower.strip_prefix("slot ") {
                let slot_num = rest
                    .trim()
                    .parse::<u8>()
                    .map_err(|e| format!("line {}: invalid slot header [{header}]: {e}", line_no + 1))?;
                if slot_num > MAX_SLOT {
                    return Err(format!(
                        "line {}: slot {slot_num} out of range (0..={MAX_SLOT})",
                        line_no + 1
                    ));
                }
                if !seen_slots.insert(slot_num) {
                    return Err(format!("line {}: duplicate [slot {slot_num}] section", line_no + 1));
                }
                section = Section::Slot(SlotBuilder::new(slot_num));
            } else {
                section = Section::Unknown;
            }
            continue;
        }

        let Some((raw_k, raw_v)) = raw_line.split_once('=') else {
            return Err(format!("line {}: expected 'key = value'", line_no + 1));
        };
        let key = raw_k.trim().to_ascii_lowercase();
        let verbatim = raw_v.strip_prefix(' ').unwrap_or(raw_v);

        match &mut section {
            Section::Book => match key.as_str() {
                "version" => {
                    let v = raw_v
                        .trim()
                        .parse::<u32>()
                        .map_err(|e| format!("line {}: invalid version: {e}", line_no + 1))?;
                    if v != FORMAT_VERSION {
                        return Err(format!(
                            "unsupported sidecar version {v} (expected {FORMAT_VERSION})"
                        ));
                    }
                    version = Some(v);
                }
                "campaign_key" => campaign_key = Some(verbatim.to_string()),
                "stage" => {
                    stage = Some(
                        raw_v
                            .trim()
                            .parse::<u32>()
                            .map_err(|e| format!("line {}: invalid stage: {e}", line_no + 1))?,
                    );
                }
                "resume_kind" => {
                    resume_kind = Some(
                        ResumeKind::parse(raw_v)
                            .map_err(|e| format!("line {}: {e}", line_no + 1))?,
                    );
                }
                "fingerprint" => {
                    fingerprint = Some(
                        parse_u64_hex_or_dec(raw_v)
                            .map_err(|e| format!("line {}: {e}", line_no + 1))?,
                    );
                }
                "money_players" => {
                    money_players = raw_v
                        .trim()
                        .parse::<u32>()
                        .map_err(|e| format!("line {}: invalid money_players: {e}", line_no + 1))?;
                }
                "group_line" => group_lines.push(verbatim.to_string()),
                _ => {} // Unknown keys are ignored for forward compatibility.
            },
            Section::Slot(b) => match key.as_str() {
                "id" => {
                    let id = PlayerId::parse(raw_v)
                        .map_err(|e| format!("line {}: {e}", line_no + 1))?;
                    b.ids.push(id);
                }
                "name" => b.name = Some(verbatim.to_string()),
                "color" => {
                    b.color = Some(
                        parse_color(raw_v).map_err(|e| format!("line {}: {e}", line_no + 1))?,
                    );
                }
                "last_seen" => {
                    b.last_seen = Some(
                        raw_v
                            .trim()
                            .parse::<u64>()
                            .map_err(|e| format!("line {}: invalid last_seen: {e}", line_no + 1))?,
                    );
                }
                "cash" => {
                    let t = raw_v.trim();
                    match t.parse::<f64>() {
                        Ok(v) => b.cash = Some(v),
                        Err(e) => {
                            b.cash = Some(f64::NAN);
                            if b.money_err.is_none() {
                                b.money_err = Some(format!(
                                    "line {}: invalid float for 'cash': {t:?}: {e}",
                                    line_no + 1
                                ));
                            }
                        }
                    }
                }
                "carry" => {
                    let t = raw_v.trim();
                    match t.parse::<f64>() {
                        Ok(v) => b.carry = Some(v),
                        Err(e) => {
                            b.carry = Some(f64::NAN);
                            if b.money_err.is_none() {
                                b.money_err = Some(format!(
                                    "line {}: invalid float for 'carry': {t:?}: {e}",
                                    line_no + 1
                                ));
                            }
                        }
                    }
                }
                "granted" => {
                    b.granted = Some(match raw_v.trim().to_ascii_lowercase().as_str() {
                        "true" | "1" | "yes" => true,
                        "false" | "0" | "no" => false,
                        other => {
                            return Err(format!(
                                "line {}: invalid granted: {other:?}",
                                line_no + 1
                            ));
                        }
                    });
                }
                "item" => b.loadout.push(verbatim.to_string()),
                "line" => b.lines.push(verbatim.to_string()),
                _ => {} // Unknown keys are ignored.
            },
            Section::None | Section::Unknown => {}
        }
    }

    if let Section::Slot(builder) = section {
        slot_builders.push(builder);
    }

    let _ = version.ok_or_else(|| "[book] missing required key 'version'".to_string())?;
    let campaign_key =
        campaign_key.ok_or_else(|| "[book] missing required key 'campaign_key'".to_string())?;
    let stage = stage.ok_or_else(|| "[book] missing required key 'stage'".to_string())?;
    let resume_kind =
        resume_kind.ok_or_else(|| "[book] missing required key 'resume_kind'".to_string())?;
    let fingerprint =
        fingerprint.ok_or_else(|| "[book] missing required key 'fingerprint'".to_string())?;

    let mut slots = Vec::with_capacity(slot_builders.len());
    let mut invalid_slots = Vec::new();
    for b in slot_builders {
        match b.finish(resume_kind)? {
            Ok(rec) => slots.push(rec),
            Err((inv, lines)) => {
                group_lines.extend(lines);
                invalid_slots.push(inv);
            }
        }
    }

    Ok(CoopBook {
        campaign_key,
        stage,
        resume_kind,
        fingerprint,
        money_players,
        slots,
        group_lines,
        invalid_slots,
    })
}

/// Read and parse a sidecar file from disk (`Ok(None)` when the file does not exist).
pub fn load_file(path: &Path) -> Result<Option<CoopBook>, String> {
    let Some(text) = ini_edit::read_file(path)? else {
        return Ok(None);
    };
    from_ini(&text).map(Some)
}

/// Atomically serialize and write a sidecar file to disk via [`ini_edit::write_file_atomic`].
pub fn save_file(path: &Path, book: &CoopBook) -> Result<(), String> {
    let text = to_ini(book);
    ini_edit::write_file_atomic(path, &text)
}

const FNV1A_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV1A_PRIME: u64 = 0x0000_0100_0000_01b3;

fn fnv1a_update(mut hash: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(FNV1A_PRIME);
    }
    hash
}

/// Stable FNV-1a 64 fingerprint of a vanilla `.progress` resume point.
///
/// Board and carry lines are sorted before hashing so their order does not matter, each line is
/// length-prefixed so boundaries cannot collide, and floats are hashed by `to_bits()`.
pub fn fingerprint(
    resume_stage: u32,
    board_and_carry_lines: &[String],
    board_money: f64,
    resume_money: f64,
) -> u64 {
    let mut h = FNV1A_OFFSET_BASIS;
    h = fnv1a_update(h, &resume_stage.to_le_bytes());
    h = fnv1a_update(h, &board_money.to_bits().to_le_bytes());
    h = fnv1a_update(h, &resume_money.to_bits().to_le_bytes());

    let mut sorted: Vec<&str> = board_and_carry_lines.iter().map(String::as_str).collect();
    sorted.sort_unstable();

    h = fnv1a_update(h, &(sorted.len() as u64).to_le_bytes());
    for line in sorted {
        h = fnv1a_update(h, &(line.len() as u64).to_le_bytes());
        h = fnv1a_update(h, line.as_bytes());
    }
    h
}

/// A player present in or arriving at the session, passed to [`assign`] and [`reclaim`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Joiner {
    pub session_slot: u8,
    pub id: Option<PlayerId>,
    pub name: String,
    /// True when the joiner arrived after CONTINUE (so a takeover stays provisional until battle
    /// start and can be reclaimed by the real owner).
    pub provisional: bool,
}

/// Policy for players whose ID is not found in the sidecar (or who lost a duplicate claim).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnknownPlayers {
    TakeOver,
    Fresh,
}

/// Host settings governing slot assignment.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AssignConfig {
    /// When `false`, ignore IDs and match by join order (`session_slot` k -> original slot k).
    pub player_ids: bool,
    pub unknown: UnknownPlayers,
    /// Normal stage money granted to a fresh player.
    pub fresh_cash: f64,
}

/// Result of assigning one session joiner against a [`CoopBook`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Outcome {
    Known { original: u8 },
    TakeOver { original: u8, provisional: bool },
    Fresh { cash: f64 },
}

/// Complete deterministic assignment of session joiners to original book slots.
///
/// `joiners` lines up one-to-one with `per_joiner` (`joiners[i]` is the joiner metadata for
/// `per_joiner[i]`), retained so [`reclaim`] and [`record_aliases`] stay self-contained.
#[derive(Debug, Clone, PartialEq)]
pub struct Assignment {
    pub per_joiner: Vec<(u8, Outcome)>,
    pub absent: Vec<u8>,
    pub log: Vec<String>,
    /// Joiner metadata lining up one-to-one with `per_joiner`, retained so [`reclaim`] and
    /// [`record_aliases`] stay self-contained.
    pub joiners: Vec<Joiner>,
}

fn id_text(id: Option<PlayerId>) -> String {
    id.map_or_else(|| "none".to_string(), |i| i.to_text())
}

fn find_known_slot(book: &CoopBook, id: PlayerId) -> Option<u8> {
    book.slots
        .iter()
        .filter(|s| s.ids.contains(&id))
        .map(|s| s.slot)
        .min()
}

fn find_invalid_slot(book: &CoopBook, id: PlayerId) -> Option<u8> {
    book.invalid_slots
        .iter()
        .filter(|s| s.slot != HOST_SLOT && s.ids.contains(&id))
        .map(|s| s.slot)
        .min()
}

fn all_book_slots_sorted(book: &CoopBook) -> Vec<u8> {
    let mut slots: Vec<u8> = book.slots.iter().map(|s| s.slot).collect();
    slots.sort_unstable();
    slots.dedup();
    slots
}

fn lowest_absent_guest(absent: &[u8]) -> Option<u8> {
    absent.iter().copied().filter(|&s| s != HOST_SLOT).min()
}

/// Deterministically assign `joiners` (in join order) to the original slots in `book`.
///
/// The host (`session_slot == 0`) always maps to original slot 0 when slot 0 exists in `book`.
/// With `cfg.player_ids == true`, rules apply in order:
/// 1. Known ID (in join order) claims its original slot regardless of session slot.
/// 2. Duplicate claim on an already-claimed slot falls through as unknown.
/// 3. Unknown ID with `TakeOver` claims the lowest absent guest slot (or becomes `Fresh`).
/// 4. Unknown with `Fresh`, or no ID at all, becomes `Fresh { cash: cfg.fresh_cash }`.
/// 5. Remaining unclaimed original slots are listed in `absent` (ascending).
pub fn assign(book: &CoopBook, joiners: &[Joiner], cfg: &AssignConfig) -> Assignment {
    let book_slots = all_book_slots_sorted(book);
    let mut claimed: BTreeSet<u8> = BTreeSet::new();
    let mut log: Vec<String> = Vec::with_capacity(joiners.len());

    if !cfg.player_ids {
        let mut per_joiner = Vec::with_capacity(joiners.len());
        for j in joiners {
            let outcome = if j.session_slot != HOST_SLOT
                && book.invalid_slots.iter().any(|s| s.slot == j.session_slot)
            {
                log.push(format!(
                    "ASSIGN session={} id={} name={} -> fresh (cash={:.2}, invalid slot {}, join order)",
                    j.session_slot,
                    id_text(j.id),
                    j.name,
                    cfg.fresh_cash,
                    j.session_slot
                ));
                Outcome::Fresh { cash: cfg.fresh_cash }
            } else if book_slots.contains(&j.session_slot) && claimed.insert(j.session_slot) {
                log.push(format!(
                    "ASSIGN session={} id={} name={} -> known slot {} (join order)",
                    j.session_slot,
                    id_text(j.id),
                    j.name,
                    j.session_slot
                ));
                Outcome::Known { original: j.session_slot }
            } else {
                log.push(format!(
                    "ASSIGN session={} id={} name={} -> fresh (cash={:.2}, join order)",
                    j.session_slot,
                    id_text(j.id),
                    j.name,
                    cfg.fresh_cash
                ));
                Outcome::Fresh { cash: cfg.fresh_cash }
            };
            per_joiner.push((j.session_slot, outcome));
        }
        let absent = book_slots.into_iter().filter(|s| !claimed.contains(s)).collect();
        return Assignment { per_joiner, absent, log, joiners: joiners.to_vec() };
    }

    let mut outcomes: Vec<Option<Outcome>> = vec![None; joiners.len()];
    let mut dup_of: Vec<Option<u8>> = vec![None; joiners.len()];
    let mut invalid_of: Vec<Option<u8>> = vec![None; joiners.len()];

    // Reserve host slot 0 first so no guest can ever claim or take over slot 0.
    for (idx, j) in joiners.iter().enumerate() {
        if j.session_slot == HOST_SLOT {
            if book_slots.contains(&HOST_SLOT) && claimed.insert(HOST_SLOT) {
                outcomes[idx] = Some(Outcome::Known { original: HOST_SLOT });
            } else {
                outcomes[idx] = Some(Outcome::Fresh { cash: cfg.fresh_cash });
            }
        }
    }

    // Pass 1 (rules 1 & 2): known IDs in join order; later claimants of the same slot become
    // unknown so they can run through rules 3 & 4 in Pass 2. A joiner whose ID belonged to an
    // invalid slot starts fresh directly so they never take over another absent player's slot.
    for (idx, j) in joiners.iter().enumerate() {
        if outcomes[idx].is_some() {
            continue;
        }
        let Some(id) = j.id else { continue };
        if let Some(orig) = find_known_slot(book, id) {
            if claimed.insert(orig) {
                outcomes[idx] = Some(Outcome::Known { original: orig });
            } else {
                dup_of[idx] = Some(orig);
            }
        } else if let Some(inv_slot) = find_invalid_slot(book, id) {
            outcomes[idx] = Some(Outcome::Fresh { cash: cfg.fresh_cash });
            invalid_of[idx] = Some(inv_slot);
        }
    }

    // Pass 2 (rules 3 & 4): unknown IDs and joiners with no ID, in join order.
    let mut remaining_absent: Vec<u8> =
        book_slots.iter().copied().filter(|s| !claimed.contains(s)).collect();

    for (idx, j) in joiners.iter().enumerate() {
        if outcomes[idx].is_some() {
            continue;
        }
        let outcome = if j.id.is_none() {
            Outcome::Fresh { cash: cfg.fresh_cash }
        } else {
            match cfg.unknown {
                UnknownPlayers::TakeOver => {
                    if let Some(orig) = lowest_absent_guest(&remaining_absent) {
                        remaining_absent.retain(|&s| s != orig);
                        claimed.insert(orig);
                        Outcome::TakeOver { original: orig, provisional: j.provisional }
                    } else {
                        Outcome::Fresh { cash: cfg.fresh_cash }
                    }
                }
                UnknownPlayers::Fresh => Outcome::Fresh { cash: cfg.fresh_cash },
            }
        };
        outcomes[idx] = Some(outcome);
    }

    // Emit one log line per joiner in join order.
    let mut per_joiner = Vec::with_capacity(joiners.len());
    for (idx, j) in joiners.iter().enumerate() {
        let outcome = outcomes[idx].expect("every joiner was assigned");
        per_joiner.push((j.session_slot, outcome));
        let dup_note = dup_of[idx]
            .map(|s| format!(", duplicate claim on slot {s}"))
            .unwrap_or_default();
        let line = match outcome {
            Outcome::Known { original } => format!(
                "ASSIGN session={} id={} name={} -> known slot {original}",
                j.session_slot,
                id_text(j.id),
                j.name
            ),
            Outcome::TakeOver { original, provisional } => {
                let tag = if provisional { "provisional" } else { "final" };
                format!(
                    "ASSIGN session={} id={} name={} -> takeover of slot {original} ({tag}{dup_note})",
                    j.session_slot,
                    id_text(j.id),
                    j.name
                )
            }
            Outcome::Fresh { cash } => {
                let reason = if let Some(s) = invalid_of[idx] {
                    format!("invalid slot {s}")
                } else if j.id.is_none() {
                    "no id".to_string()
                } else if cfg.unknown == UnknownPlayers::Fresh {
                    "unknown=fresh".to_string()
                } else {
                    "no absent slot".to_string()
                };
                format!(
                    "ASSIGN session={} id={} name={} -> fresh (cash={cash:.2}, {reason}{dup_note})",
                    j.session_slot,
                    id_text(j.id),
                    j.name
                )
            }
        };
        log.push(line);
    }

    let absent = book_slots.into_iter().filter(|s| !claimed.contains(s)).collect();
    Assignment { per_joiner, absent, log, joiners: joiners.to_vec() }
}

/// Handle a player arriving during planning against an existing [`Assignment`].
///
/// - If `arriving.id` matches an original slot currently held by a **provisional** takeover,
///   `arriving` takes that slot as [`Outcome::Known`] and the displaced joiner re-runs rule 3
///   (next lowest absent guest slot, or [`Outcome::Fresh`]).
/// - Non-provisional holders (either `Known` or confirmed `TakeOver`) are never displaced;
///   `arriving` is then treated as unknown.
/// - Every move is appended to `log`.
pub fn reclaim(
    book: &CoopBook,
    current: &Assignment,
    arriving: &Joiner,
    cfg: &AssignConfig,
) -> Assignment {
    let mut out = current.clone();

    if !cfg.player_ids {
        let outcome = if out.absent.contains(&arriving.session_slot) {
            out.absent.retain(|&s| s != arriving.session_slot);
            out.log.push(format!(
                "ASSIGN session={} id={} name={} -> known slot {} (join order)",
                arriving.session_slot,
                id_text(arriving.id),
                arriving.name,
                arriving.session_slot
            ));
            Outcome::Known { original: arriving.session_slot }
        } else {
            out.log.push(format!(
                "ASSIGN session={} id={} name={} -> fresh (cash={:.2}, join order)",
                arriving.session_slot,
                id_text(arriving.id),
                arriving.name,
                cfg.fresh_cash
            ));
            Outcome::Fresh { cash: cfg.fresh_cash }
        };
        out.per_joiner.push((arriving.session_slot, outcome));
        out.joiners.push(arriving.clone());
        return out;
    }

    // Helper: run an unknown arriving player through rules 3 & 4.
    let assign_unknown = |absent: &mut Vec<u8>, log: &mut Vec<String>, note: &str| -> Outcome {
        let outcome = if arriving.id.is_none() {
            Outcome::Fresh { cash: cfg.fresh_cash }
        } else {
            match cfg.unknown {
                UnknownPlayers::TakeOver => {
                    if let Some(orig) = lowest_absent_guest(absent) {
                        absent.retain(|&s| s != orig);
                        Outcome::TakeOver { original: orig, provisional: arriving.provisional }
                    } else {
                        Outcome::Fresh { cash: cfg.fresh_cash }
                    }
                }
                UnknownPlayers::Fresh => Outcome::Fresh { cash: cfg.fresh_cash },
            }
        };
        let line = match outcome {
            Outcome::TakeOver { original, provisional } => {
                let tag = if provisional { "provisional" } else { "final" };
                format!(
                    "ASSIGN session={} id={} name={} -> takeover of slot {original} ({tag}{note})",
                    arriving.session_slot,
                    id_text(arriving.id),
                    arriving.name
                )
            }
            Outcome::Fresh { cash } => {
                let reason = if arriving.id.is_none() {
                    "no id"
                } else if cfg.unknown == UnknownPlayers::Fresh {
                    "unknown=fresh"
                } else {
                    "no absent slot"
                };
                format!(
                    "ASSIGN session={} id={} name={} -> fresh (cash={cash:.2}, {reason}{note})",
                    arriving.session_slot,
                    id_text(arriving.id),
                    arriving.name
                )
            }
            Outcome::Known { original } => format!(
                "ASSIGN session={} id={} name={} -> known slot {original}",
                arriving.session_slot,
                id_text(arriving.id),
                arriving.name
            ),
        };
        log.push(line);
        outcome
    };

    let known_slot = arriving.id.and_then(|id| find_known_slot(book, id));
    let invalid_slot = arriving.id.and_then(|id| find_invalid_slot(book, id));

    let arriving_outcome = if let Some(orig) = known_slot {
        if out.absent.contains(&orig) {
            out.absent.retain(|&s| s != orig);
            out.log.push(format!(
                "ASSIGN session={} id={} name={} -> known slot {orig}",
                arriving.session_slot,
                id_text(arriving.id),
                arriving.name
            ));
            Outcome::Known { original: orig }
        } else if let Some(disp_idx) = out.per_joiner.iter().position(|(_, o)| {
            matches!(o, Outcome::TakeOver { original, provisional: true } if *original == orig)
        }) {
            let disp_session = out.per_joiner[disp_idx].0;
            let disp_joiner = out.joiners.get(disp_idx).cloned();
            out.log.push(format!(
                "RECLAIM session={} id={} name={} -> known slot {orig} (displaced session={disp_session})",
                arriving.session_slot,
                id_text(arriving.id),
                arriving.name
            ));

            // Re-run the displaced joiner through rule 3 (it was provisional, so it stays provisional).
            let disp_id = id_text(disp_joiner.as_ref().and_then(|j| j.id));
            let disp_name = disp_joiner.as_ref().map_or("", |j| j.name.as_str());
            let new_disp_outcome = if let Some(next_slot) = lowest_absent_guest(&out.absent) {
                out.absent.retain(|&s| s != next_slot);
                out.log.push(format!(
                    "REASSIGN session={disp_session} id={disp_id} name={disp_name} -> takeover of slot {next_slot} (provisional)"
                ));
                Outcome::TakeOver { original: next_slot, provisional: true }
            } else {
                out.log.push(format!(
                    "REASSIGN session={disp_session} id={disp_id} name={disp_name} -> fresh (cash={:.2}, no absent slot)",
                    cfg.fresh_cash
                ));
                Outcome::Fresh { cash: cfg.fresh_cash }
            };
            out.per_joiner[disp_idx].1 = new_disp_outcome;
            Outcome::Known { original: orig }
        } else {
            // Non-provisional holder keeps the slot; arriving player is treated as unknown.
            let note = format!(", slot {orig} held non-provisionally");
            assign_unknown(&mut out.absent, &mut out.log, &note)
        }
    } else if let Some(inv_slot) = invalid_slot {
        out.log.push(format!(
            "ASSIGN session={} id={} name={} -> fresh (cash={:.2}, invalid slot {inv_slot})",
            arriving.session_slot,
            id_text(arriving.id),
            arriving.name,
            cfg.fresh_cash
        ));
        Outcome::Fresh { cash: cfg.fresh_cash }
    } else {
        assign_unknown(&mut out.absent, &mut out.log, "")
    };

    out.per_joiner.push((arriving.session_slot, arriving_outcome));
    out.joiners.push(arriving.clone());
    out.absent.sort_unstable();
    out
}

/// T-63 (v0.1.6): `reclaim` writes a displaced player's `REASSIGN ... -> fresh (cash=...)` line with
/// `cfg.fresh_cash` (fresh money for the new player count), but the host gives what
/// `coop_save::displaced_new_cash` works out (with `money_rescale = recompute` and a changed player
/// count: fresh money for the count the money is kept at). Rewrite the cash of the last such line
/// for `session` to `cash`, the amount actually given. Returns false when there is no such line.
pub fn set_reassign_fresh_cash(log: &mut [String], session: u8, cash: f64) -> bool {
    const FRESH: &str = "-> fresh (cash=";
    let head = format!("REASSIGN session={session} ");
    for l in log.iter_mut().rev() {
        if !l.starts_with(&head) {
            continue;
        }
        let Some(i) = l.find(FRESH) else { continue };
        let start = i + FRESH.len();
        let Some(len) = l[start..].find(',') else { continue };
        l.replace_range(start..start + len, &format!("{cash:.2}"));
        return true;
    }
    false
}

/// Battle start: every provisional takeover becomes final.
pub fn confirm(assignment: &Assignment) -> Assignment {
    confirm_where(assignment, |_| true)
}

/// Battle start with spectators: only the provisional takeovers of the battle's `members`
/// (session slots) become final; a player who sits the battle out can still be reclaimed.
pub fn confirm_members(assignment: &Assignment, members: &[u8]) -> Assignment {
    confirm_where(assignment, |s| members.contains(&s))
}

fn confirm_where(assignment: &Assignment, keep: impl Fn(u8) -> bool) -> Assignment {
    let mut out = assignment.clone();
    for (session_slot, outcome) in &mut out.per_joiner {
        if let Outcome::TakeOver { original, provisional } = outcome
            && *provisional
            && keep(*session_slot)
        {
            *provisional = false;
            out.log.push(format!(
                "CONFIRM session={session_slot} -> takeover of slot {original} (final)"
            ));
        }
    }
    out
}

/// Update `book` for the next save after a confirmed assignment, returning
/// `(updated_book, log, fresh_added_cash)`; `fresh_added_cash` is the sum of the cash of every
/// fresh slot actually created, so a caller can run [`check_invariant`] with it directly.
///
/// This function is idempotent: calling it again with the same assignment produces an identical
/// book:
/// - Each confirmed (`provisional: false`) takeover adds the joiner's ID to that slot's `ids` if
///   not already present.
/// - `Known` changes nothing (and unconfirmed `provisional: true` takeovers do not record aliases).
/// - Each `Fresh` joiner with an ID not already present in any slot's `ids` gets a new
///   [`SlotRecord`] using the lowest unused guest slot number in `1..=7`, its ID, name, the fresh
///   cash, and no lines. If slots `1..=7` are all occupied, no slot is added and
///   `book full: <name> not recorded` is logged.
/// - A `Fresh` joiner with no ID cannot be matched across sessions and is not added to the book
///   (logged and skipped), keeping repeated calls idempotent.
pub fn record_aliases(book: &CoopBook, assignment: &Assignment) -> (CoopBook, Vec<String>, f64) {
    let mut out = book.clone();
    let mut log = Vec::new();
    let mut fresh_added = 0.0;
    for (idx, &(session_slot, outcome)) in assignment.per_joiner.iter().enumerate() {
        let joiner = assignment
            .joiners
            .get(idx)
            .filter(|j| j.session_slot == session_slot)
            .or_else(|| assignment.joiners.iter().find(|j| j.session_slot == session_slot));

        match outcome {
            Outcome::Known { .. } => {}
            Outcome::TakeOver { original, provisional } => {
                if provisional {
                    continue;
                }
                if let Some(id) = joiner.and_then(|j| j.id)
                    && let Some(slot) = out.slots.iter_mut().find(|s| s.slot == original)
                    && !slot.ids.contains(&id)
                {
                    slot.ids.push(id);
                    log.push(format!(
                        "RECORD alias slot={original} id={} name={}",
                        id.to_text(),
                        joiner.map_or("", |j| j.name.as_str())
                    ));
                }
            }
            Outcome::Fresh { cash } => {
                let name = joiner.map_or("", |j| j.name.as_str());
                let Some(id) = joiner.and_then(|j| j.id) else {
                    log.push(format!(
                        "no id: {name} (session {session_slot}) not recorded"
                    ));
                    continue;
                };
                if out.slots.iter().any(|s| s.ids.contains(&id)) {
                    continue;
                }
                let Some(next_slot) =
                    (1u8..=MAX_SLOT).find(|n| !out.slots.iter().any(|s| s.slot == *n))
                else {
                    log.push(format!("book full: {name} not recorded"));
                    continue;
                };
                out.slots.push(SlotRecord {
                    slot: next_slot,
                    ids: vec![id],
                    name: name.to_string(),
                    color: [0, 0, 0],
                    last_seen: 0,
                    cash,
                    carry: 0.0,
                    granted: out.resume_kind == ResumeKind::Board,
                    loadout: Vec::new(),
                    lines: Vec::new(),
                });
                fresh_added += cash;
                log.push(format!(
                    "RECORD fresh slot={next_slot} id={} name={name} cash={cash:.2}",
                    id.to_text()
                ));
            }
        }
    }
    (out, log, fresh_added)
}

fn line_multiset<'a>(lines: impl Iterator<Item = &'a str>) -> BTreeMap<&'a str, usize> {
    let mut m = BTreeMap::new();
    for l in lines {
        *m.entry(l).or_insert(0) += 1;
    }
    m
}

/// Check the team-conservation invariant between `before` and `after`:
/// - Team cash `sum(cash + carry)` after equals `before + fresh_added_cash` within 1e-6 relative.
/// - The multiset of all board lines is identical; only owners may differ.
pub fn check_invariant(
    before: &CoopBook,
    after: &CoopBook,
    fresh_added_cash: f64,
) -> Result<(), String> {
    check_invariant_with_refunds(before, after, fresh_added_cash, &[], 0.0)
}

/// Generalized invariant check that accounts for lines converted into cash (for example by
/// [`AbsentBuilds::RefundToTeam`]):
/// - `sum(cash + carry)` after equals `before + fresh_added_cash + refunded_value` within 1e-6
///   relative.
/// - The multiset of `after` lines plus `refunded_lines` equals the multiset of `before` lines.
pub fn check_invariant_with_refunds(
    before: &CoopBook,
    after: &CoopBook,
    fresh_added_cash: f64,
    refunded_lines: &[String],
    refunded_value: f64,
) -> Result<(), String> {
    if !fresh_added_cash.is_finite() || !refunded_value.is_finite() {
        return Err(format!(
            "INVARIANT FAIL: non-finite cash delta (fresh={fresh_added_cash}, refunded={refunded_value})"
        ));
    }

    // Per-slot money validation (T-88): reject non-finite or oversized (|x| > 1e7) slot values
    // before any summation so one corrupt slot can never overflow or mask another slot's math.
    for s in &before.slots {
        if let Err(e) = validate_slot_money(s.cash, s.carry) {
            return Err(format!("INVARIANT FAIL: slot {} invalid money before ({e})", s.slot));
        }
    }
    for s in &after.slots {
        if let Err(e) = validate_slot_money(s.cash, s.carry) {
            return Err(format!("INVARIANT FAIL: slot {} invalid money after ({e})", s.slot));
        }
    }

    // Per-slot conservation check: compare each slot's own `(cash, carry)` delta between `before`
    // and `after` rather than subtracting two whole-team sums, so untouched slots contribute 0 to
    // both the net delta and the relative tolerance scale (no precision loss from large slots).
    let mut before_by_slot: BTreeMap<u8, (f64, f64)> = BTreeMap::new();
    for s in &before.slots {
        let e = before_by_slot.entry(s.slot).or_insert((0.0, 0.0));
        e.0 += s.cash;
        e.1 += s.carry;
    }
    let mut after_by_slot: BTreeMap<u8, (f64, f64)> = BTreeMap::new();
    for s in &after.slots {
        let e = after_by_slot.entry(s.slot).or_insert((0.0, 0.0));
        e.0 += s.cash;
        e.1 += s.carry;
    }
    let all_slots: BTreeSet<u8> = before_by_slot.keys().chain(after_by_slot.keys()).copied().collect();

    let mut actual_delta = 0.0f64;
    let mut touched_scale = 0.0f64;
    for slot in all_slots {
        let (bc, bk) = before_by_slot.get(&slot).copied().unwrap_or((0.0, 0.0));
        let (ac, ak) = after_by_slot.get(&slot).copied().unwrap_or((0.0, 0.0));
        if ac == bc && ak == bk {
            continue;
        }
        let d = (ac - bc) + (ak - bk);
        actual_delta += d;
        touched_scale += (bc + bk).abs().max((ac + ak).abs());
    }

    let expected_delta = fresh_added_cash + refunded_value;
    if !actual_delta.is_finite() || !expected_delta.is_finite() {
        return Err(format!(
            "INVARIANT FAIL: non-finite cash delta (actual={actual_delta}, expected={expected_delta})"
        ));
    }

    let scale = expected_delta.abs().max(actual_delta.abs()).max(touched_scale).max(1.0);
    let diff = (actual_delta - expected_delta).abs();
    if diff > CASH_REL_TOL * scale {
        let before_cash = before.total_cash_and_carry();
        let after_cash = after.total_cash_and_carry();
        let expected_cash = before_cash + expected_delta;
        return Err(format!(
            "INVARIANT FAIL: cash mismatch (before={before_cash:.4}, fresh={fresh_added_cash:.4}, \
             refunded={refunded_value:.4}, expected={expected_cash:.4}, after={after_cash:.4}, diff={diff:.6})"
        ));
    }

    let before_lines = line_multiset(
        before
            .slots
            .iter()
            .flat_map(|s| s.lines.iter().map(String::as_str))
            .chain(before.group_lines.iter().map(String::as_str)),
    );
    let after_lines = line_multiset(
        after
            .slots
            .iter()
            .flat_map(|s| s.lines.iter().map(String::as_str))
            .chain(after.group_lines.iter().map(String::as_str))
            .chain(refunded_lines.iter().map(String::as_str)),
    );

    if before_lines != after_lines {
        let mut missing = Vec::new();
        let mut extra = Vec::new();
        for (line, &cnt) in &before_lines {
            let after_cnt = after_lines.get(line).copied().unwrap_or(0);
            if after_cnt < cnt {
                missing.push(format!("{line:?} (x{})", cnt - after_cnt));
            }
        }
        for (line, &cnt) in &after_lines {
            let before_cnt = before_lines.get(line).copied().unwrap_or(0);
            if cnt > before_cnt {
                extra.push(format!("{line:?} (x{})", cnt - before_cnt));
            }
        }
        return Err(format!(
            "INVARIANT FAIL: board line multiset changed (missing=[{}], extra=[{}])",
            missing.join(", "),
            extra.join(", ")
        ));
    }

    Ok(())
}

/// Policy for absent players' builds and cash when continuing with fewer players.
#[derive(Debug, Clone, Copy)]
pub enum AbsentBuilds {
    /// Leave absent slots untouched (lines stay on map, cash stays parked).
    Keep,
    /// Remove absent slots' lines and add their value plus absent slots' `cash` and `carry`, split
    /// equally, to present slots' `cash`. Absent slots are left with `cash = 0`, `carry = 0`,
    /// `granted = false`, and no lines.
    RefundToTeam { line_value: fn(&str) -> f64 },
}

/// Compute the lines and total refunded value that [`AbsentBuilds::RefundToTeam`] will convert to
/// cash for `absent` slots in `book`, so callers can verify the result with
/// [`check_invariant_with_refunds`].
pub fn refunded_for_absent(
    book: &CoopBook,
    absent: &[u8],
    line_value: fn(&str) -> f64,
) -> (Vec<String>, f64) {
    let mut lines = Vec::new();
    let mut value = 0.0;
    for slot in &book.slots {
        if absent.contains(&slot.slot) {
            for l in &slot.lines {
                value += line_value(l);
                lines.push(l.clone());
            }
        }
    }
    (lines, value)
}

/// Apply the host's absent-player policy to `book` and return `(updated_book, log)`.
pub fn apply_absent(
    book: &CoopBook,
    absent: &[u8],
    present: &[u8],
    mode: AbsentBuilds,
) -> (CoopBook, Vec<String>) {
    let mut out = book.clone();
    let mut log = Vec::new();

    match mode {
        AbsentBuilds::Keep => {
            for slot in &out.slots {
                if absent.contains(&slot.slot) {
                    log.push(format!(
                        "ABSENT slot={} mode=keep -> parked (lines={}, cash={:.2})",
                        slot.slot,
                        slot.lines.len(),
                        slot.cash
                    ));
                }
            }
        }
        AbsentBuilds::RefundToTeam { line_value } => {
            let present_indices: Vec<usize> = out
                .slots
                .iter()
                .enumerate()
                .filter(|(_, s)| present.contains(&s.slot) && !absent.contains(&s.slot))
                .map(|(i, _)| i)
                .collect();
            if present_indices.is_empty() {
                log.push(
                    "ABSENT mode=refund_to_team -> no present slots to receive refund; skipped"
                        .to_string(),
                );
                return (out, log);
            }

            let mut pool = 0.0;
            for slot in &mut out.slots {
                if absent.contains(&slot.slot) {
                    let line_count = slot.lines.len();
                    let lines_val: f64 = slot.lines.iter().map(|l| line_value(l)).sum();
                    let cash_val = slot.cash;
                    let carry_val = slot.carry;
                    slot.lines.clear();
                    slot.cash = 0.0;
                    slot.carry = 0.0;
                    slot.granted = false;
                    pool += lines_val + cash_val + carry_val;
                    log.push(format!(
                        "ABSENT slot={} mode=refund_to_team -> refunded {line_count} lines (value={lines_val:.2}) + cash={cash_val:.2} + carry={carry_val:.2}",
                        slot.slot
                    ));
                }
            }

            if pool != 0.0 {
                let share = pool / (present_indices.len() as f64);
                for &idx in &present_indices {
                    out.slots[idx].cash += share;
                }
                log.push(format!(
                    "ABSENT mode=refund_to_team -> split pool={pool:.2} across {} present slots ({share:.2} each)",
                    present_indices.len()
                ));
            }
        }
    }

    (out, log)
}

/// Values projected into vanilla's two-sided `.progress` save before `progress_save` runs.
#[derive(Debug, Clone, PartialEq)]
pub struct Projection {
    pub guest_lines: Vec<String>,
    pub gmoney: f64,
    pub guest_carry: f64,
    pub host_cash: f64,
    pub board_money_solo: f64,
}

/// Project `book` into vanilla's two-sided save fields.
///
/// Every guest slot (`slot >= 1`) in `book` is included in ascending slot order so removing the
/// mod never drops an absent guest's builds or money.
///
/// Because [`SlotRecord::cash`] is the money a player has right now and [`SlotRecord::carry`] is
/// leftover not yet added to `cash` (`carry = 0` in a [`ResumeKind::Board`] save; `cash = 0` in a
/// typical [`ResumeKind::Start`] save), team money is always `sum(cash + carry)` across all slots:
/// `board_money_solo = sum_all_slots(cash + carry) - (player_count * coop_grant_per_player) + solo_grant`.
pub fn project(
    book: &CoopBook,
    _present_guests: &[u8],
    solo_grant: f64,
    coop_grant_per_player: f64,
) -> Projection {
    let host_cash = book.slot(HOST_SLOT).map_or(0.0, |s| s.cash);

    let mut guest_slots: Vec<&SlotRecord> =
        book.slots.iter().filter(|s| s.slot != HOST_SLOT).collect();
    guest_slots.sort_by_key(|s| s.slot);

    let mut guest_lines = Vec::new();
    let mut gmoney = 0.0;
    let mut guest_carry = 0.0;
    for s in guest_slots {
        guest_lines.extend(s.lines.iter().cloned());
        gmoney += s.cash;
        guest_carry += s.carry;
    }

    let team_money = book.total_cash_and_carry();
    let n_players = book.slots.len() as f64;
    let board_money_solo = team_money - n_players * coop_grant_per_player + solo_grant;

    Projection { guest_lines, gmoney, guest_carry, host_cash, board_money_solo }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STEAM_HOST: PlayerId = PlayerId::Steam(76561198000000001);
    const STEAM_P2: PlayerId = PlayerId::Steam(76561198000000002);
    const STEAM_P3: PlayerId = PlayerId::Steam(76561198000000003);
    const LOCAL_P4: PlayerId = PlayerId::Local(0x0123_4567_89ab_cdef_fedc_ba98_7654_3210);
    const STEAM_SAM: PlayerId = PlayerId::Steam(76561198000000099);
    const STEAM_NEW: PlayerId = PlayerId::Steam(76561198000000100);

    fn sample_4p_book() -> CoopBook {
        let lines = vec![
            "garrison = 13701.268 9625.001 1".to_string(),
            "garrison = 13459.308 11109.329 1".to_string(),
            "p garrison = 14019.649 9889.729 1".to_string(),
            "p garrison = 12606.941 10221.258 1".to_string(),
            "p garrison = 13598.103 9890.472 1".to_string(),
            "p garrison = 13814.947 11314.775 1".to_string(),
            "p garrison = 13707.162 9996.553 1".to_string(),
            "p garrison = 13989.542 10439.172 1".to_string(),
        ];
        CoopBook {
            campaign_key: "Miami__FL".to_string(),
            stage: 2,
            resume_kind: ResumeKind::Board,
            fingerprint: fingerprint(2, &lines, 6327.9, 1367.5),
            money_players: 4,
            group_lines: Vec::new(),
            invalid_slots: Vec::new(),
            slots: vec![
                SlotRecord {
                    slot: 0,
                    ids: vec![STEAM_HOST],
                    name: "Rose".to_string(),
                    color: [70, 170, 255],
                    last_seen: 1_700_000_000,
                    cash: 4392.15,
                    carry: 0.0,
                    granted: true,
                    loadout: vec!["0 3".to_string(), "4 1".to_string()],
                    lines: lines[0..2].to_vec(),
                },
                SlotRecord {
                    slot: 1,
                    ids: vec![STEAM_P2],
                    name: "Alice".to_string(),
                    color: [255, 160, 50],
                    last_seen: 1_700_000_001,
                    cash: 4611.75,
                    carry: 0.0,
                    granted: true,
                    loadout: vec!["1 2".to_string()],
                    lines: lines[2..4].to_vec(),
                },
                SlotRecord {
                    slot: 2,
                    ids: vec![STEAM_P3],
                    name: "Bob".to_string(),
                    color: [80, 210, 100],
                    last_seen: 1_700_000_002,
                    cash: 4394.55,
                    carry: 0.0,
                    granted: true,
                    loadout: Vec::new(),
                    lines: lines[4..6].to_vec(),
                },
                SlotRecord {
                    slot: 3,
                    ids: vec![LOCAL_P4],
                    name: "Carol".to_string(),
                    color: [180, 110, 255],
                    last_seen: 1_700_000_003,
                    cash: 4581.75,
                    carry: 0.0,
                    granted: true,
                    loadout: vec!["2 5".to_string()],
                    lines: lines[6..8].to_vec(),
                },
            ],
        }
    }

    fn joiner(session_slot: u8, id: Option<PlayerId>, name: &str, provisional: bool) -> Joiner {
        Joiner { session_slot, id, name: name.to_string(), provisional }
    }

    fn cfg_takeover() -> AssignConfig {
        AssignConfig { player_ids: true, unknown: UnknownPlayers::TakeOver, fresh_cash: 3226.25 }
    }

    // ---- PlayerId & INI round-trip ----

    #[test]
    fn player_id_round_trip_and_validation() {
        assert_eq!(STEAM_HOST.to_text(), "steam:76561198000000001");
        assert_eq!(PlayerId::parse(&STEAM_HOST.to_text()), Ok(STEAM_HOST));

        let local_small = PlayerId::Local(0xabc);
        assert_eq!(local_small.to_text(), "local:00000000000000000000000000000abc");
        assert_eq!(PlayerId::parse(&local_small.to_text()), Ok(local_small));
        assert_eq!(
            PlayerId::parse("local:0123456789ABCDEFFEDCBA9876543210"),
            Ok(LOCAL_P4)
        );

        assert!(PlayerId::parse("steam:").is_err());
        assert!(PlayerId::parse("steam:abc").is_err());
        assert!(PlayerId::parse("local:1234").is_err());
        assert!(PlayerId::parse("local:zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz").is_err());
        assert!(PlayerId::parse("other:123").is_err());
    }

    #[test]
    fn ini_round_trip_exact_with_equals_spaces_hashes_and_tricky_floats() {
        let mut book = sample_4p_book();
        book.resume_kind = ResumeKind::Start;
        book.slots[0].ids.push(PlayerId::Local(42));
        book.slots[0].cash = 1.0 / 3.0;
        book.slots[0].carry = std::f64::consts::PI;
        book.slots[1].name = "  #1 = Player  ".to_string();
        book.slots[1].lines.push("p zone = 3 10.5 20.25 30.0 40.0 50.0 60.0 # tag = ok".to_string());
        book.slots[1].loadout.push("item = 7 99  extra".to_string());
        book.slots[2].name = String::new();
        book.slots[2].ids.clear();
        book.slots[2].lines.clear();

        let text = to_ini(&book);
        let parsed = from_ini(&text).expect("round-trip must succeed");
        assert_eq!(parsed, book);
        assert_eq!(parsed.slots[0].cash.to_bits(), book.slots[0].cash.to_bits());
        assert_eq!(parsed.slots[0].carry.to_bits(), book.slots[0].carry.to_bits());
    }

    #[test]
    fn ini_ignores_unknown_keys_and_rejects_bad_version_or_missing_required() {
        let text = to_ini(&sample_4p_book());

        // Unknown keys (in [book] and [slot N]) and unknown sections are ignored.
        let with_book_extra = text.replacen("version = 1\n", "version = 1\nfuture_book_key = 42\n", 1);
        let with_extra = format!(
            "# header comment\n[future]\nfoo = bar\n\n{with_book_extra}\nfuture_slot_key = hello\n"
        );
        assert_eq!(from_ini(&with_extra).unwrap(), sample_4p_book());

        // Bad version refused.
        let bad_ver = text.replace("version = 1", "version = 2");
        assert!(from_ini(&bad_ver).unwrap_err().contains("version"));

        // Missing version refused.
        let no_ver = text.replace("version = 1\n", "");
        assert!(from_ini(&no_ver).unwrap_err().contains("version"));

        // Missing required slot key refused.
        let no_cash = text.replacen("cash = 4392.15\n", "", 1);
        assert!(from_ini(&no_cash).unwrap_err().contains("cash"));

        // Duplicate slot section refused.
        let dup = format!("{text}\n[slot 0]\nname = x\ncolor = 1 2 3\nlast_seen = 0\ncash = 0.0\ncarry = 0.0\n");
        assert!(from_ini(&dup).unwrap_err().contains("duplicate"));
    }

    #[test]
    fn ini_rejects_slots_above_7_and_reads_money_players_as_optional() {
        let text = to_ini(&sample_4p_book());
        let slot = |n: u32| format!("{text}\n[slot {n}]\nname = x\ncolor = 1 2 3\nlast_seen = 0\ncash = 0.0\ncarry = 0.0\n");
        // Slot 7 (the eighth player) is the highest a sidecar may hold.
        assert_eq!(from_ini(&slot(7)).unwrap().slots.len(), 5);
        for bad in [8, 9, 200, 255] {
            assert!(from_ini(&slot(bad)).unwrap_err().contains("out of range"), "slot {bad}");
        }
        // A sidecar written without money_players reads as 0 (not recorded).
        let without = text.replace("money_players = 4\n", "");
        assert_eq!(from_ini(&without).unwrap().money_players, 0);
        assert!(from_ini(&text.replace("money_players = 4", "money_players = x")).is_err());
    }

    #[test]
    fn file_io_helpers_round_trip_and_missing() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("zar-coop-book-{}-{nanos}", std::process::id()));
        let path = dir.join("Miami__FL.coop.ini");

        assert_eq!(load_file(&path).unwrap(), None);
        let book = sample_4p_book();
        save_file(&path, &book).unwrap();
        assert_eq!(load_file(&path).unwrap(), Some(book));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- Fingerprint ----

    #[test]
    fn fingerprint_is_stable_order_insensitive_and_money_sensitive() {
        let a = vec![
            "garrison = 1 2 1".to_string(),
            "p zone = 3 0 0 1 0 0 1".to_string(),
            "wall = 5 6 7 8".to_string(),
        ];
        let b = vec![a[2].clone(), a[0].clone(), a[1].clone()];

        let fp_a = fingerprint(2, &a, 6327.9, 1367.5);
        let fp_b = fingerprint(2, &b, 6327.9, 1367.5);
        assert_eq!(fp_a, fp_b, "line order must not change fingerprint");

        // Verify FNV-1a 64 primitive against the standard IETF/FNV test vectors.
        assert_eq!(fnv1a_update(FNV1A_OFFSET_BASIS, b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a_update(FNV1A_OFFSET_BASIS, b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a_update(FNV1A_OFFSET_BASIS, b"foobar"), 0x8594_4171_f739_67e8);

        // Pin exact FNV-1a 64 value to prove stability across builds.
        assert_eq!(fp_a, 16_118_577_071_449_241_255);

        // Sensitive to board_money, resume_money, stage, and line boundaries.
        assert_ne!(fp_a, fingerprint(2, &a, 6327.91, 1367.5));
        assert_ne!(fp_a, fingerprint(2, &a, 6327.9, 1367.51));
        assert_ne!(fp_a, fingerprint(3, &a, 6327.9, 1367.5));
        assert_ne!(
            fingerprint(1, &["ab".into(), "c".into()], 0.0, 0.0),
            fingerprint(1, &["a".into(), "bc".into()], 0.0, 0.0)
        );
    }

    // ---- Assignment ----

    #[test]
    fn assign_known_ids_in_shuffled_join_order() {
        let book = sample_4p_book();
        let joiners = vec![
            joiner(0, Some(STEAM_HOST), "Rose", false),
            joiner(1, Some(LOCAL_P4), "Carol", false),
            joiner(2, Some(STEAM_P2), "Alice", false),
            joiner(3, Some(STEAM_P3), "Bob", false),
        ];
        let a = assign(&book, &joiners, &cfg_takeover());
        assert_eq!(
            a.per_joiner,
            vec![
                (0, Outcome::Known { original: 0 }),
                (1, Outcome::Known { original: 3 }),
                (2, Outcome::Known { original: 1 }),
                (3, Outcome::Known { original: 2 }),
            ]
        );
        assert!(a.absent.is_empty());
        assert_eq!(a.log.len(), 4);
    }

    #[test]
    fn assign_unknown_takes_lowest_absent_even_when_joining_before_known() {
        let book = sample_4p_book();
        // Sam (unknown) joins at session 1 BEFORE Alice (slot 1) at session 2!
        // Alice must still keep slot 1, so Sam takes lowest remaining absent slot = 2.
        let joiners = vec![
            joiner(0, Some(STEAM_HOST), "Rose", false),
            joiner(1, Some(STEAM_SAM), "Sam", true),
            joiner(2, Some(STEAM_P2), "Alice", false),
        ];
        let a = assign(&book, &joiners, &cfg_takeover());
        assert_eq!(
            a.per_joiner,
            vec![
                (0, Outcome::Known { original: 0 }),
                (1, Outcome::TakeOver { original: 2, provisional: true }),
                (2, Outcome::Known { original: 1 }),
            ]
        );
        assert_eq!(a.absent, vec![3]);
        assert!(a.log[1].contains("takeover of slot 2 (provisional)"));
    }

    #[test]
    fn assign_more_joiners_than_absent_slots_makes_extras_fresh() {
        let book = sample_4p_book();
        let joiners = vec![
            joiner(0, Some(STEAM_HOST), "Rose", false),
            joiner(1, Some(STEAM_P2), "Alice", false),
            joiner(2, Some(STEAM_P3), "Bob", false),
            joiner(3, Some(STEAM_SAM), "Sam", false), // takes absent slot 3
            joiner(4, Some(STEAM_NEW), "Newbie", false), // no absent slot left -> Fresh
        ];
        let cfg = cfg_takeover();
        let a = assign(&book, &joiners, &cfg);
        assert_eq!(
            a.per_joiner,
            vec![
                (0, Outcome::Known { original: 0 }),
                (1, Outcome::Known { original: 1 }),
                (2, Outcome::Known { original: 2 }),
                (3, Outcome::TakeOver { original: 3, provisional: false }),
                (4, Outcome::Fresh { cash: cfg.fresh_cash }),
            ]
        );
        assert!(a.absent.is_empty());
    }

    #[test]
    fn assign_duplicate_claim_first_keeps_second_treated_as_unknown() {
        let book = sample_4p_book();
        let joiners = vec![
            joiner(0, Some(STEAM_HOST), "Rose", false),
            joiner(1, Some(STEAM_P2), "Alice", false),
            joiner(2, Some(STEAM_P2), "AliceClone", true), // duplicate -> takes lowest absent (2)
            joiner(3, Some(STEAM_HOST), "HostClone", false), // duplicate of host -> takes absent (3)
        ];
        let a = assign(&book, &joiners, &cfg_takeover());
        assert_eq!(
            a.per_joiner,
            vec![
                (0, Outcome::Known { original: 0 }),
                (1, Outcome::Known { original: 1 }),
                (2, Outcome::TakeOver { original: 2, provisional: true }),
                (3, Outcome::TakeOver { original: 3, provisional: false }),
            ]
        );
        assert!(a.absent.is_empty());
        assert!(a.log[2].contains("duplicate claim on slot 1"));
        assert!(a.log[3].contains("duplicate claim on slot 0"));
    }

    #[test]
    fn assign_player_ids_off_matches_by_join_order() {
        let book = sample_4p_book();
        let cfg = AssignConfig {
            player_ids: false,
            unknown: UnknownPlayers::TakeOver,
            fresh_cash: 2500.0,
        };
        // Even with shuffled/unknown/missing IDs, session slot k maps to original slot k.
        let joiners = vec![
            joiner(0, None, "Rose", false),
            joiner(1, Some(LOCAL_P4), "Carol", false),
            joiner(2, Some(STEAM_SAM), "Sam", false),
            joiner(4, Some(STEAM_NEW), "Fifth", false), // slot 4 does not exist -> Fresh
        ];
        let a = assign(&book, &joiners, &cfg);
        assert_eq!(
            a.per_joiner,
            vec![
                (0, Outcome::Known { original: 0 }),
                (1, Outcome::Known { original: 1 }),
                (2, Outcome::Known { original: 2 }),
                (4, Outcome::Fresh { cash: 2500.0 }),
            ]
        );
        assert_eq!(a.absent, vec![3]);
    }

    #[test]
    fn assign_fresh_mode_never_takes_over() {
        let book = sample_4p_book();
        let cfg = AssignConfig {
            player_ids: true,
            unknown: UnknownPlayers::Fresh,
            fresh_cash: 3000.0,
        };
        let joiners = vec![
            joiner(0, Some(STEAM_HOST), "Rose", false),
            joiner(1, Some(STEAM_SAM), "Sam", false),
        ];
        let a = assign(&book, &joiners, &cfg);
        assert_eq!(
            a.per_joiner,
            vec![
                (0, Outcome::Known { original: 0 }),
                (1, Outcome::Fresh { cash: 3000.0 }),
            ]
        );
        assert_eq!(a.absent, vec![1, 2, 3]);
    }

    #[test]
    fn assign_no_id_with_player_ids_on_is_always_fresh() {
        let book = sample_4p_book();
        let joiners = vec![
            joiner(0, Some(STEAM_HOST), "Rose", false),
            joiner(1, None, "Anon", false),
        ];
        let cfg = cfg_takeover();
        let a = assign(&book, &joiners, &cfg);
        assert_eq!(
            a.per_joiner,
            vec![
                (0, Outcome::Known { original: 0 }),
                (1, Outcome::Fresh { cash: cfg.fresh_cash }),
            ]
        );
        assert_eq!(a.absent, vec![1, 2, 3]);
        assert!(a.log[1].contains("no id"));
    }

    // ---- Reclaim ----

    #[test]
    fn reclaim_displaces_provisional_holder_to_next_absent_then_fresh() {
        let book = sample_4p_book();
        let cfg = cfg_takeover();
        // Host + Sam (provisional takeover of slot 1), absent = [2, 3].
        let a0 = assign(
            &book,
            &[
                joiner(0, Some(STEAM_HOST), "Rose", false),
                joiner(1, Some(STEAM_SAM), "Sam", true),
            ],
            &cfg,
        );
        assert_eq!(a0.per_joiner[1], (1, Outcome::TakeOver { original: 1, provisional: true }));
        assert_eq!(a0.absent, vec![2, 3]);

        // Alice (real owner of slot 1) arrives -> reclaims slot 1, Sam moves to slot 2.
        let a1 = reclaim(&book, &a0, &joiner(2, Some(STEAM_P2), "Alice", true), &cfg);
        assert_eq!(
            a1.per_joiner,
            vec![
                (0, Outcome::Known { original: 0 }),
                (1, Outcome::TakeOver { original: 2, provisional: true }),
                (2, Outcome::Known { original: 1 }),
            ]
        );
        assert_eq!(a1.absent, vec![3]);
        assert!(a1.log.iter().any(|l| l.contains("RECLAIM") && l.contains("known slot 1")));
        assert!(a1.log.iter().any(|l| l.contains("REASSIGN") && l.contains("takeover of slot 2")));

        // Carol (slot 3) arrives -> takes her own absent slot 3.
        let a2 = reclaim(&book, &a1, &joiner(3, Some(LOCAL_P4), "Carol", true), &cfg);
        assert_eq!(a2.absent, Vec::<u8>::new());
        assert_eq!(a2.per_joiner[3], (3, Outcome::Known { original: 3 }));

        // Bob (slot 2) arrives -> reclaims slot 2 from Sam; no absent slot left -> Sam becomes Fresh.
        let a3 = reclaim(&book, &a2, &joiner(4, Some(STEAM_P3), "Bob", true), &cfg);
        assert_eq!(
            a3.per_joiner,
            vec![
                (0, Outcome::Known { original: 0 }),
                (1, Outcome::Fresh { cash: cfg.fresh_cash }),
                (2, Outcome::Known { original: 1 }),
                (3, Outcome::Known { original: 3 }),
                (4, Outcome::Known { original: 2 }),
            ]
        );
        assert!(a3.absent.is_empty());
        assert!(a3.log.iter().any(|l| l.contains("REASSIGN") && l.contains("fresh")));
    }

    #[test]
    fn reclaim_never_displaces_non_provisional_holder() {
        let book = sample_4p_book();
        let cfg = cfg_takeover();
        // Sam took over slot 1 provisionally, then battle started (confirm -> non-provisional).
        let a0 = assign(
            &book,
            &[
                joiner(0, Some(STEAM_HOST), "Rose", false),
                joiner(1, Some(STEAM_SAM), "Sam", true),
            ],
            &cfg,
        );
        let a_final = confirm(&a0);
        assert_eq!(
            a_final.per_joiner[1],
            (1, Outcome::TakeOver { original: 1, provisional: false })
        );

        // Alice (original slot 1) arrives late -> Sam is NOT displaced; Alice is treated as unknown
        // and takes lowest absent slot 2.
        let a1 = reclaim(&book, &a_final, &joiner(2, Some(STEAM_P2), "Alice", true), &cfg);
        assert_eq!(
            a1.per_joiner,
            vec![
                (0, Outcome::Known { original: 0 }),
                (1, Outcome::TakeOver { original: 1, provisional: false }),
                (2, Outcome::TakeOver { original: 2, provisional: true }),
            ]
        );
        assert_eq!(a1.absent, vec![3]);
        assert!(a1.log.last().unwrap().contains("held non-provisionally"));
    }

    // ---- Confirm & record_aliases ----

    #[test]
    fn confirm_and_record_aliases_adds_once_and_creates_fresh_slot_holding_invariant() {
        let book = sample_4p_book();
        let cfg = cfg_takeover();
        let a = assign(
            &book,
            &[
                joiner(0, Some(STEAM_HOST), "Rose", false),
                joiner(1, Some(STEAM_P2), "Alice", false),
                joiner(2, Some(STEAM_P3), "Bob", false),
                joiner(3, Some(STEAM_SAM), "Sam", true), // provisional takeover of slot 3
                joiner(4, Some(STEAM_NEW), "Newbie", true), // fresh
            ],
            &cfg,
        );

        // Before confirm, provisional takeover must not write an alias yet.
        let (before_confirm, _, added0) = record_aliases(&book, &a);
        // The provisional takeover adds nothing; Newbie's fresh slot is created at once.
        assert_eq!(added0, cfg.fresh_cash);
        assert!(!before_confirm.slot(3).unwrap().ids.contains(&STEAM_SAM));
        assert!(check_invariant(&book, &before_confirm, cfg.fresh_cash).is_ok());

        // After confirm, Sam's ID is added to slot 3 and Newbie gets slot 4.
        let confirmed = confirm(&a);
        assert_eq!(
            confirmed.per_joiner[3],
            (3, Outcome::TakeOver { original: 3, provisional: false })
        );
        let (updated, log, added) = record_aliases(&book, &confirmed);
        assert_eq!(added, cfg.fresh_cash);
        assert_eq!(updated.slot(3).unwrap().ids, vec![LOCAL_P4, STEAM_SAM]);
        assert_eq!(updated.slot(1).unwrap().ids, vec![STEAM_P2]); // Known unchanged
        let fresh_slot = updated.slot(4).expect("fresh slot 4 created");
        assert_eq!(fresh_slot.ids, vec![STEAM_NEW]);
        assert_eq!(fresh_slot.name, "Newbie");
        assert_eq!(fresh_slot.cash, cfg.fresh_cash);
        assert!(fresh_slot.lines.is_empty());
        assert!(!log.is_empty());

        // Invariant holds across record_aliases.
        assert!(check_invariant(&book, &updated, cfg.fresh_cash).is_ok());

        // Recording the same takeover again does not duplicate the alias.
        let a_takeover_only = Assignment {
            per_joiner: vec![(3, Outcome::TakeOver { original: 3, provisional: false })],
            absent: Vec::new(),
            log: Vec::new(),
            joiners: vec![joiner(3, Some(STEAM_SAM), "Sam", false)],
        };
        let (twice, _, added_twice) = record_aliases(&updated, &a_takeover_only);
        assert_eq!(added_twice, 0.0);
        assert_eq!(twice.slot(3).unwrap().ids, vec![LOCAL_P4, STEAM_SAM]);
        assert!(check_invariant(&updated, &twice, 0.0).is_ok());
    }

    #[test]
    fn record_aliases_is_idempotent_for_takeover_and_fresh() {
        let book = sample_4p_book();
        let cfg = cfg_takeover();
        let a = assign(
            &book,
            &[
                joiner(0, Some(STEAM_HOST), "Rose", false),
                joiner(1, Some(STEAM_P2), "Alice", false),
                joiner(2, Some(STEAM_P3), "Bob", false),
                joiner(3, Some(STEAM_SAM), "Sam", true), // takeover of slot 3
                joiner(4, Some(STEAM_NEW), "Newbie", true), // fresh with id -> slot 4
                joiner(5, None, "Anon", true),           // id-less fresh -> skipped & logged
            ],
            &cfg,
        );
        let confirmed = confirm(&a);

        let (first, log1, added1) = record_aliases(&book, &confirmed);
        // Only Newbie's slot was created (Anon has no id): its cash is the cash added.
        assert_eq!(added1, cfg.fresh_cash);
        assert!(check_invariant(&book, &first, added1).is_ok());
        assert_eq!(first.slot(3).unwrap().ids, vec![LOCAL_P4, STEAM_SAM]);
        assert_eq!(first.slots.len(), 5);
        assert_eq!(first.slot(4).unwrap().ids, vec![STEAM_NEW]);
        assert!(log1.iter().any(|l| l.contains("no id") && l.contains("Anon")));
        assert!(check_invariant(&book, &first, cfg.fresh_cash).is_ok());

        // Second call on the same assignment changes nothing and holds the invariant.
        let (second, _log2, added2) = record_aliases(&first, &confirmed);
        assert_eq!(added2, 0.0);
        assert_eq!(second, first);
        assert!(check_invariant(&first, &second, 0.0).is_ok());
    }

    #[test]
    fn record_aliases_caps_slots_at_0_to_7_and_logs_book_full() {
        let mut book = sample_4p_book();
        for s in 4u8..=7 {
            book.slots.push(SlotRecord {
                slot: s,
                ids: vec![PlayerId::Steam(76561198000000010 + u64::from(s))],
                name: format!("P{}", s + 1),
                color: [100, 100, 100],
                last_seen: 1_700_000_000 + u64::from(s),
                cash: 3226.25,
                carry: 0.0,
                granted: true,
                loadout: Vec::new(),
                lines: Vec::new(),
            });
        }
        assert_eq!(book.slots.len(), 8);

        let extra_joiner = joiner(8, Some(STEAM_NEW), "Ninth", false);
        let assignment = Assignment {
            per_joiner: vec![(8, Outcome::Fresh { cash: 3226.25 })],
            absent: Vec::new(),
            log: Vec::new(),
            joiners: vec![extra_joiner],
        };

        let (after, log, added) = record_aliases(&book, &assignment);
        assert_eq!(added, 0.0);
        assert_eq!(after, book);
        assert!(after.slots.iter().all(|s| s.slot <= 7));
        assert!(
            log.iter().any(|l| l == "book full: Ninth not recorded"),
            "unexpected log: {log:?}"
        );
        assert!(check_invariant(&book, &after, 0.0).is_ok());
    }

    // ---- Invariant ----

    #[test]
    fn invariant_detects_dropped_line_extra_line_and_cash_change() {
        let before = sample_4p_book();
        assert!(check_invariant(&before, &before, 0.0).is_ok());

        // Moving a line and cash between slots preserves the invariant.
        let mut permuted = before.clone();
        let moved = permuted.slots[3].lines.pop().unwrap();
        permuted.slots[0].lines.push(moved);
        permuted.slots[3].cash -= 100.0;
        permuted.slots[0].cash += 100.0;
        assert!(check_invariant(&before, &permuted, 0.0).is_ok());

        // Within 1e-6 relative float tolerance passes.
        let mut tiny_drift = before.clone();
        tiny_drift.slots[0].cash += 1e-9;
        assert!(check_invariant(&before, &tiny_drift, 0.0).is_ok());

        // Dropped line detected.
        let mut dropped = before.clone();
        dropped.slots[2].lines.pop();
        let err = check_invariant(&before, &dropped, 0.0).unwrap_err();
        assert!(err.contains("line multiset"), "{err}");

        // Extra line detected.
        let mut extra = before.clone();
        extra.slots[0].lines.push("p wall = 1 2 3 4".to_string());
        let err = check_invariant(&before, &extra, 0.0).unwrap_err();
        assert!(err.contains("line multiset"), "{err}");

        // Cash change detected (both planning cash and carry).
        let mut bad_cash = before.clone();
        bad_cash.slots[1].cash += 1.0;
        let err = check_invariant(&before, &bad_cash, 0.0).unwrap_err();
        assert!(err.contains("cash mismatch"), "{err}");

        let mut bad_carry = before.clone();
        bad_carry.slots[1].carry += 1.0;
        let err = check_invariant(&before, &bad_carry, 0.0).unwrap_err();
        assert!(err.contains("cash mismatch"), "{err}");
    }

    // ---- Absent builds ----

    fn test_line_value(line: &str) -> f64 {
        if line.contains("13707.162") {
            195.60
        } else if line.contains("13989.542") {
            86.40
        } else {
            100.0
        }
    }

    #[test]
    fn apply_absent_keep_leaves_book_unchanged_and_holds_invariant() {
        let book = sample_4p_book();
        let (after, log) = apply_absent(&book, &[3], &[0, 1, 2], AbsentBuilds::Keep);
        assert_eq!(after, book);
        assert_eq!(log.len(), 1);
        assert!(log[0].contains("mode=keep"));
        assert!(check_invariant(&book, &after, 0.0).is_ok());
    }

    #[test]
    fn f5_granted_flag_roundtrips_and_legacy_ini_defaults() {
        let mut book = sample_4p_book();
        // (0, 0) with granted=false vs granted=true round-trip distinctly.
        book.slots[2].cash = 0.0;
        book.slots[2].carry = 0.0;
        book.slots[2].granted = false;
        book.slots[3].cash = 0.0;
        book.slots[3].carry = 0.0;
        book.slots[3].granted = true;
        let ini = to_ini(&book);
        let back = from_ini(&ini).unwrap();
        assert!(!back.slot(2).unwrap().granted);
        assert!(back.slot(3).unwrap().granted);

        // Legacy Board INI without `granted` keys still loads using the old convention.
        let mut legacy_board = sample_4p_book();
        legacy_board.slots[3].cash = 0.0;
        legacy_board.slots[3].carry = 450.0;
        let stripped = to_ini(&legacy_board)
            .lines()
            .filter(|l| !l.starts_with("granted = "))
            .collect::<Vec<_>>()
            .join("\n");
        let parsed = from_ini(&stripped).unwrap();
        assert!(parsed.slot(0).unwrap().granted);
        assert!(parsed.slot(1).unwrap().granted);
        assert!(!parsed.slot(3).unwrap().granted);

        // Legacy Start INI without `granted` defaults every slot to granted = false.
        let mut legacy_start = sample_4p_book();
        legacy_start.resume_kind = ResumeKind::Start;
        let stripped_start = to_ini(&legacy_start)
            .lines()
            .filter(|l| !l.starts_with("granted = "))
            .collect::<Vec<_>>()
            .join("\n");
        let parsed_start = from_ini(&stripped_start).unwrap();
        assert!(parsed_start.slots.iter().all(|s| !s.granted));
    }

    #[test]
    fn f20_to_ini_strips_control_chars_preventing_key_injection() {
        let mut book = sample_4p_book();
        book.campaign_key = "Miami\nstage = 99".to_string();
        book.slots[1].name = "Bob\ncash = 999999\r\x00".to_string();
        let text = to_ini(&book);
        let parsed = from_ini(&text).expect("sanitized INI must parse cleanly");
        assert_eq!(parsed.stage, 2);
        assert_eq!(parsed.campaign_key, "Miamistage = 99");
        assert_eq!(parsed.slot(1).unwrap().name, "Bobcash = 999999");
        assert!((parsed.slot(1).unwrap().cash - 4611.75).abs() < 1e-9);
    }

    #[test]
    fn apply_absent_refund_to_team_splits_lines_cash_and_carry_and_holds_invariant() {
        let mut book = sample_4p_book();
        book.slots[3].carry = 300.0;
        let absent = [3u8];
        let present = [0u8, 1, 2];

        let (refunded_lines, refunded_value) = refunded_for_absent(&book, &absent, test_line_value);
        assert_eq!(refunded_lines.len(), 2);
        assert!((refunded_value - 282.0).abs() < 1e-9);

        let (after, log) = apply_absent(
            &book,
            &absent,
            &present,
            AbsentBuilds::RefundToTeam { line_value: test_line_value },
        );
        assert!(after.slot(3).unwrap().lines.is_empty());
        assert_eq!(after.slot(3).unwrap().cash, 0.0);
        assert_eq!(after.slot(3).unwrap().carry, 0.0);

        let expected_share = (4581.75 + 300.0 + 282.0) / 3.0;
        assert!((after.slot(0).unwrap().cash - (4392.15 + expected_share)).abs() < 1e-9);
        assert!((after.slot(1).unwrap().cash - (4611.75 + expected_share)).abs() < 1e-9);
        assert!((after.slot(2).unwrap().cash - (4394.55 + expected_share)).abs() < 1e-9);
        assert!(log.iter().any(|l| l.contains("split pool=")));

        assert!(
            check_invariant_with_refunds(&book, &after, 0.0, &refunded_lines, refunded_value)
                .is_ok()
        );
        // Without the refund allowance, the plain invariant must flag both cash and lines.
        assert!(check_invariant(&book, &after, 0.0).is_err());
    }

    #[test]
    fn apply_absent_refund_with_no_present_slots_is_safe_noop() {
        let book = sample_4p_book();
        let (after, log) = apply_absent(
            &book,
            &[3],
            &[],
            AbsentBuilds::RefundToTeam { line_value: test_line_value },
        );
        assert_eq!(after, book);
        assert!(log[0].contains("skipped"));
        assert!(check_invariant(&book, &after, 0.0).is_ok());
    }

    #[test]
    fn apply_absent_multiple_slots_refund_holds_invariant() {
        let mut book = sample_4p_book();
        book.slots[2].carry = 150.0;
        let absent = [2u8, 3];
        let present = [0u8, 1];

        let (refunded_lines, refunded_value) = refunded_for_absent(&book, &absent, test_line_value);
        assert_eq!(refunded_lines.len(), 4);
        assert!((refunded_value - (200.0 + 282.0)).abs() < 1e-9);
        let (refunded, _) = apply_absent(
            &book,
            &absent,
            &present,
            AbsentBuilds::RefundToTeam { line_value: test_line_value },
        );
        assert_eq!(refunded.slot(2).unwrap().cash, 0.0);
        assert_eq!(refunded.slot(2).unwrap().carry, 0.0);
        assert!(!refunded.slot(2).unwrap().granted);
        assert_eq!(refunded.slot(3).unwrap().cash, 0.0);
        assert_eq!(refunded.slot(3).unwrap().carry, 0.0);
        assert!(!refunded.slot(3).unwrap().granted);
        assert!(
            check_invariant_with_refunds(&book, &refunded, 0.0, &refunded_lines, refunded_value)
                .is_ok()
        );
    }

    // ---- Projection ----

    #[test]
    fn project_matches_research_run2_numbers_and_slot_order() {
        let mut book = sample_4p_book();
        // Shuffle slots in the book to prove guest_lines still comes out in ascending slot order.
        book.slots.reverse();

        let p = project(&book, &[1, 2, 3], 5162.0, 3226.25);
        assert!((p.host_cash - 4392.15).abs() < 1e-9);
        assert!((p.gmoney - (4611.75 + 4394.55 + 4581.75)).abs() < 1e-9);
        assert!((p.guest_carry - 0.0).abs() < 1e-9);
        assert!(
            (p.board_money_solo - 10237.20).abs() < 1e-6,
            "got {}",
            p.board_money_solo
        );
        assert_eq!(
            p.guest_lines,
            vec![
                "p garrison = 14019.649 9889.729 1",
                "p garrison = 12606.941 10221.258 1",
                "p garrison = 13598.103 9890.472 1",
                "p garrison = 13814.947 11314.775 1",
                "p garrison = 13707.162 9996.553 1",
                "p garrison = 13989.542 10439.172 1",
            ]
        );
    }

    #[test]
    fn project_counts_nonzero_carry_once_in_start_book() {
        // Start-kind book (results screen, before next stage grant): cash is 0, leftover is in
        // carry. Team money = sum(cash + carry) = 1040 + 1154 = 2194; with 2P grant 2581 each
        // and solo grant 5162, board_money_solo = 2194 - 2*2581 + 5162 = 2194 (counted once).
        let book = CoopBook {
            campaign_key: "Miami__FL".to_string(),
            stage: 2,
            resume_kind: ResumeKind::Start,
            fingerprint: 0,
            money_players: 2,
            group_lines: Vec::new(),
            invalid_slots: Vec::new(),
            slots: vec![
                SlotRecord {
                    slot: 0,
                    ids: vec![STEAM_HOST],
                    name: "Rose".to_string(),
                    color: [70, 170, 255],
                    last_seen: 0,
                    cash: 0.0,
                    carry: 1040.0,
                    granted: false,
                    loadout: Vec::new(),
                    lines: vec!["garrison = 1".to_string()],
                },
                SlotRecord {
                    slot: 1,
                    ids: vec![STEAM_P2],
                    name: "Guest".to_string(),
                    color: [255, 160, 50],
                    last_seen: 0,
                    cash: 0.0,
                    carry: 1154.0,
                    granted: false,
                    loadout: Vec::new(),
                    lines: vec!["p garrison = 2".to_string()],
                },
            ],
        };
        let p = project(&book, &[1], 5162.0, 2581.0);
        assert!((p.host_cash - 0.0).abs() < 1e-9);
        assert!((p.gmoney - 0.0).abs() < 1e-9);
        assert!((p.guest_carry - 1154.0).abs() < 1e-9);
        assert!((p.board_money_solo - 2194.0).abs() < 1e-6);
    }

    #[test]
    fn group_lines_roundtrip_and_count_in_the_invariant() {
        let mut book = sample_4p_book();
        book.group_lines = vec!["p wall = 1 2 3 4".to_string(), "p garrison = 9 9 1".to_string()];
        let back = from_ini(&to_ini(&book)).unwrap();
        assert_eq!(back, book);
        // Moving a group line into a slot keeps the multiset; dropping one breaks it.
        let mut moved = book.clone();
        let l = moved.group_lines.pop().unwrap();
        moved.slots[1].lines.push(l);
        assert!(check_invariant(&book, &moved, 0.0).is_ok());
        let mut dropped = book.clone();
        dropped.group_lines.pop();
        assert!(check_invariant(&book, &dropped, 0.0).is_err());
    }

    #[test]
    fn confirm_members_leaves_spectators_provisional() {
        let joiners = vec![
            Joiner { session_slot: 2, id: Some(STEAM_SAM), name: "Sam".into(), provisional: true },
            Joiner { session_slot: 3, id: Some(STEAM_NEW), name: "New".into(), provisional: true },
        ];
        let a = Assignment {
            per_joiner: vec![
                (2, Outcome::TakeOver { original: 2, provisional: true }),
                (3, Outcome::TakeOver { original: 3, provisional: true }),
            ],
            absent: vec![],
            log: vec![],
            joiners,
        };
        let c = confirm_members(&a, &[0, 2]);
        assert_eq!(c.per_joiner[0].1, Outcome::TakeOver { original: 2, provisional: false });
        assert_eq!(c.per_joiner[1].1, Outcome::TakeOver { original: 3, provisional: true });
        let all = confirm(&a);
        assert!(all.per_joiner.iter().all(|(_, o)| matches!(o, Outcome::TakeOver { provisional: false, .. })));
    }

    #[test]
    fn reclaim_logs_real_fresh_cash_when_displaced_player_becomes_fresh() {
        let book = sample_4p_book();
        let mut cfg = cfg_takeover();
        cfg.fresh_cash = 4549.50;
        // Host + P2 + P3 present, Sam takes over absent slot 3 provisionally.
        let initial = assign(
            &book,
            &[
                joiner(0, Some(STEAM_HOST), "Rose", false),
                joiner(1, Some(STEAM_P2), "Alice", false),
                joiner(2, Some(STEAM_P3), "Bob", false),
                joiner(3, Some(STEAM_SAM), "Sam", true),
            ],
            &cfg,
        );
        // Carol (slot 3) returns and reclaims slot 3; Sam is displaced to Fresh with no absent slot left.
        let after = reclaim(&book, &initial, &joiner(4, Some(LOCAL_P4), "Carol", true), &cfg);
        assert_eq!(after.per_joiner[3], (3, Outcome::Fresh { cash: 4549.50 }));
        assert!(
            after
                .log
                .iter()
                .any(|l| l.starts_with("REASSIGN session=3 ") && l.contains("-> fresh (cash=4549.50, no absent slot)")),
            "expected real fresh cash in REASSIGN log, got: {:?}",
            after.log
        );
    }

    #[test]
    fn reassign_line_shows_the_fresh_cash_actually_given_after_a_count_change() {
        // T-63: money_rescale = recompute, the player count changed (4 -> 3 here: the host keeps
        // the money at the old count, target_n = n_old = 4). The join builds its AssignConfig
        // with fresh(n_new) = fresh(3), but the displaced player is given fresh(target_n).
        let fresh = |n: u32| 12000.0 / f64::from(n);
        let (n_new, n_old) = (3u32, 4u32);
        let rescale_ok = true;
        let target_n = if rescale_ok { n_old } else { n_new };
        let book = sample_4p_book();
        let mut cfg = cfg_takeover();
        cfg.fresh_cash = fresh(n_new);
        let initial = assign(
            &book,
            &[
                joiner(0, Some(STEAM_HOST), "Rose", false),
                joiner(1, Some(STEAM_P2), "Alice", false),
                joiner(2, Some(STEAM_P3), "Bob", false),
                joiner(3, Some(STEAM_SAM), "Sam", true),
            ],
            &cfg,
        );
        let after = reclaim(&book, &initial, &joiner(4, Some(LOCAL_P4), "Carol", true), &cfg);
        let (dpid, dnew) = after.per_joiner[3];
        assert!(matches!(dnew, Outcome::Fresh { .. }));
        let (given, _) = crate::coop_save::displaced_new_cash(dnew, None, n_old, target_n, rescale_ok, false, Some(fresh(target_n)), None)
            .expect("fresh terms given");
        assert_eq!(given, 3000.0);
        let mut log = after.log.clone();
        let line = |log: &[String]| log.iter().find(|l| l.starts_with("REASSIGN session=3 ")).cloned().unwrap_or_default();
        // What v0.1.5 printed: fresh(n_new), not what the player got.
        assert!(line(&log).contains("-> fresh (cash=4000.00, no absent slot)"), "{log:?}");
        assert!(set_reassign_fresh_cash(&mut log, dpid, given));
        assert!(line(&log).contains("-> fresh (cash=3000.00, no absent slot)"), "{log:?}");
        assert_eq!(log.len(), after.log.len());
        // Other sessions' lines and a missing line are left alone.
        assert!(!set_reassign_fresh_cash(&mut log, 1, 1.0));
        assert_eq!(log.iter().filter(|l| l.contains("cash=1.00")).count(), 0);
    }

    #[test]
    fn t88_from_ini_isolates_negative_nan_and_huge_slot_money() {
        let mut book = sample_4p_book();
        book.resume_kind = ResumeKind::Start;
        for s in &mut book.slots {
            s.carry = s.cash;
            s.cash = 0.0;
            s.granted = false;
        }
        let valid_ini = to_ini(&book);

        // Valid book is completely unchanged.
        let parsed_valid = from_ini(&valid_ini).expect("valid book must parse");
        assert_eq!(parsed_valid, book);
        assert!(parsed_valid.invalid_slots.is_empty());
        assert!(parsed_valid.group_lines.is_empty());

        let slot2_lines = book.slot(2).unwrap().lines.clone();
        assert_eq!(slot2_lines.len(), 2);

        // 1) Negative carry on slot 2 (`carry = -250.0`): a legitimate small debt (an away player
        //    charged by a reprice) loads as is, with slot 2 and its builds kept (v0.1.6 part 3).
        let neg_ini = valid_ini.replacen("carry = 4394.55\n", "carry = -250.0\n", 1);
        let parsed_neg = from_ini(&neg_ini).expect("a negative carry must load");
        assert!(parsed_neg.invalid_slots.is_empty());
        assert!(parsed_neg.group_lines.is_empty());
        assert_eq!(parsed_neg.slots.len(), 4);
        assert_eq!(parsed_neg.slot(2).unwrap().carry, -250.0);
        assert_eq!(parsed_neg.slot(2).unwrap().lines, slot2_lines);
        assert_eq!(parsed_neg.slot(0), book.slot(0));
        assert_eq!(parsed_neg.slot(1), book.slot(1));
        assert_eq!(parsed_neg.slot(3), book.slot(3));

        // 2) NaN carry on slot 2 (`carry = nan`): whole book must NOT fail.
        let nan_ini = valid_ini.replacen("carry = 4394.55\n", "carry = nan\n", 1);
        let parsed_nan = from_ini(&nan_ini).expect("nan in slot 2 must isolate to slot 2");
        assert!(parsed_nan.slot(2).is_none());
        assert_eq!(parsed_nan.slots.len(), 3);
        assert_eq!(parsed_nan.slot(1), book.slot(1));
        assert_eq!(parsed_nan.slot(3), book.slot(3));
        assert_eq!(parsed_nan.group_lines, slot2_lines);
        assert_eq!(parsed_nan.invalid_slots.len(), 1);
        assert_eq!(parsed_nan.invalid_slots[0].slot, 2);
        assert!(parsed_nan.invalid_slots[0].reason.contains("non-finite"));

        // 3) Huge cash and carry on slot 2 (`cash = 1e308`, `carry = 1e308`).
        let huge_ini = valid_ini.replacen(
            "cash = 0.0\ncarry = 4394.55\n",
            "cash = 1e308\ncarry = 1e308\n",
            1,
        );
        let parsed_huge = from_ini(&huge_ini).expect("1e308 in slot 2 must isolate to slot 2");
        assert!(parsed_huge.slot(2).is_none());
        assert_eq!(parsed_huge.slots.len(), 3);
        assert_eq!(parsed_huge.group_lines, slot2_lines);
        assert_eq!(parsed_huge.invalid_slots.len(), 1);
        assert_eq!(parsed_huge.invalid_slots[0].slot, 2);
        assert!(parsed_huge.invalid_slots[0].reason.contains("exceeds maximum"));

        // 4) Additional boundary / malformed slot money values isolate to slot 2.
        for bad_pair in [
            ("cash = -10000001.0\ncarry = 0.0\n", "exceeds maximum"),
            ("cash = 0.0\ncarry = -1e308\n", "exceeds maximum"),
            ("cash = -6000000.0\ncarry = -6000000.0\n", "exceeds maximum"),
            ("cash = -inf\ncarry = 0.0\n", "non-finite"),
            ("cash = inf\ncarry = 0.0\n", "non-finite"),
            ("cash = 10000001.0\ncarry = 0.0\n", "exceeds maximum"),
            ("cash = 6000000.0\ncarry = 6000000.0\n", "exceeds maximum"),
            ("cash = 0.0\ncarry = not_a_number\n", "invalid float"),
        ] {
            let edited = valid_ini.replacen("cash = 0.0\ncarry = 4394.55\n", bad_pair.0, 1);
            let p = from_ini(&edited).unwrap_or_else(|e| panic!("case {:?} failed: {e}", bad_pair.0));
            assert!(p.slot(2).is_none(), "case {:?}", bad_pair.0);
            assert_eq!(p.slots.len(), 3, "case {:?}", bad_pair.0);
            assert_eq!(p.group_lines, slot2_lines, "case {:?}", bad_pair.0);
            assert!(
                p.invalid_slots[0].reason.contains(bad_pair.1),
                "case {:?}: got {:?}",
                bad_pair.0,
                p.invalid_slots[0].reason
            );
        }
    }

    #[test]
    fn huge_money_error_is_short() {
        // T-98: the log line for a 1e308 slot printed all 309 digits.
        let e = validate_slot_money(1e308, 0.0).unwrap_err();
        assert!(e.contains("1e308") && e.len() < 100, "{e}");
        let e = validate_slot_money(5e6, 6e6).unwrap_err();
        assert!(e.contains("11000000"), "{e}");
    }

    #[test]
    fn t88_check_invariant_validates_per_slot_and_is_robust_to_large_untouched_slots() {
        let mut before = sample_4p_book();
        // Exact boundary (MAX_SLOT_MONEY) is valid; untouched large slot must not mask a small
        // mismatch on another slot.
        before.slots[0].cash = MAX_SLOT_MONEY;
        let mut after_bad_other = before.clone();
        after_bad_other.slots[1].cash += 0.50;
        let err = check_invariant(&before, &after_bad_other, 0.0).unwrap_err();
        assert!(err.contains("cash mismatch"), "{err}");

        // A small negative balance is valid money; NaN and oversized slots fail per-slot
        // validation naming the slot.
        let mut neg = sample_4p_book();
        neg.slots[2].carry = -250.0;
        assert!(check_invariant(&neg, &neg, 0.0).is_ok());
        let mut neg_moved = neg.clone();
        neg_moved.slots[2].carry += 250.0;
        neg_moved.slots[1].cash -= 250.0;
        assert!(check_invariant(&neg, &neg_moved, 0.0).is_ok(), "a debt moved between slots keeps the team total");

        let mut nan = sample_4p_book();
        nan.slots[2].carry = f64::NAN;
        let err = check_invariant(&nan, &nan, 0.0).unwrap_err();
        assert!(err.contains("slot 2") && err.contains("non-finite"), "{err}");

        let mut huge = sample_4p_book();
        huge.slots[2].cash = 1e308;
        huge.slots[2].carry = 1e308;
        let err = check_invariant(&huge, &huge, 0.0).unwrap_err();
        assert!(err.contains("slot 2") && err.contains("exceeds maximum"), "{err}");
    }
}
