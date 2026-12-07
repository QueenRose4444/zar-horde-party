//! Pure-Rust wire protocol framing, mod control messages, and multi-player lockstep math.
//! Fully unit-tested with `cargo test`.

use crate::config::{
    AbsentBuildsMode, AbsentMoneyMode, CarryShare, ModConfig, MoneyMode, MoneyRescale,
    OwnershipMode, StartSaveSolo,
};
use crate::coop_book::UnknownPlayers;

/// Magic 2-byte prefix for mod-framed packets: `'Z', 'M'` (0x5A, 0x4D).
/// Vanilla Zombies Aren't Real packets always begin with Msg_Kind `0x01..=0x19`,
/// so `0x5A` unambiguously identifies a modded peer.
pub const MOD_MAGIC: [u8; 2] = [0x5A, 0x4D];
/// 2 = the MOD_HELLO handshake: a player's own vanilla messages go unwrapped, so a modded and an
/// unmodded game can play plain 2-player co-op together.
/// 3 = v0.1.3 (D-23/D-24): `per_player` money mode, `coop_bonus_percent`, split `absent_builds` /
/// `absent_money` in `AssignSlotMsg`.
pub const MOD_PROTO_VERSION: u8 = 3;

/// Strip ASCII and Unicode control characters (`\r`, `\n`, `\0`, `\t`, etc.) from a peer name so a
/// crafted name cannot corrupt logs or sidecar INI lines (F20).
pub fn sanitize_name(raw: &str) -> String {
    raw.chars().filter(|c| !c.is_control()).collect()
}

/// True for a message an unmodded game understands (`coop_handle_msg` drops kinds above 0x19 and 0,
/// 0x14033e30f..0x14033e341). Envelopes (0x5A) and mod messages (0x80+) are not.
pub fn is_vanilla_packet(data: &[u8]) -> bool {
    matches!(data.first(), Some(1..=0x19))
}

/// Vanilla wire message kinds (verified from `sub_14033e2e0` cases `1..=0x19`).
pub mod vanilla_msg {
    pub const HELLO: u8 = 0x01;
    pub const READY: u8 = 0x02;
    pub const SEAL: u8 = 0x03;
    pub const CMD: u8 = 0x04;
    pub const HASH: u8 = 0x05;
    pub const BYE: u8 = 0x06;
    pub const START_BATTLE: u8 = 0x07;
    pub const SPEED: u8 = 0x08;
    pub const RESUME: u8 = 0x09;
    pub const PING: u8 = 0x0A;
    pub const PONG: u8 = 0x0B;
    pub const RETRY_OR_CONTINUE: u8 = 0x0C;
    pub const PLAN: u8 = 0x0D;
    pub const PLAN_EDIT: u8 = 0x0E;
    pub const PLAN_WANT: u8 = 0x0F;
    pub const WHERE: u8 = 0x10;
    pub const RULES: u8 = 0x11;
    pub const LOADOUT_MODE: u8 = 0x12;
    pub const CURSOR: u8 = 0x13;
    pub const MARK: u8 = 0x14;
    pub const MENU_OFF: u8 = 0x15;
    pub const MAP_WANT: u8 = 0x16;
    pub const MAP_HEAD: u8 = 0x17;
    pub const MAP_PART: u8 = 0x18;
    pub const MAP_ACK: u8 = 0x19;
}

/// Mod-only control message kinds (carried inside a `MOD_MAGIC` envelope, except `MOD_HELLO`).
pub mod mod_msg {
    /// `[0x80, 'Z', 'M', proto, max_players]`, sent *unwrapped* by every modded game right before its
    /// vanilla Hello. An unmodded game drops it (kind > 0x19). A Hello that arrives without one
    /// comes from an unmodded game (or one with another protocol version).
    pub const MOD_HELLO: u8 = 0x80;
    pub const ASSIGN_SLOT: u8 = 0x81;
    pub const ROSTER_UPDATE: u8 = 0x82;
    pub const PLAYER_LOADOUT: u8 = 0x84;
    /// Host -> each battle member, just before START_BATTLE: the agreed loadout of every member.
    pub const BATTLE_TABLE: u8 = 0x85;
    /// Guest -> host, in order with its PLAN_EDITs: `[0x86, n]` = "my stage money is now for `n`
    /// players" (sent whenever that count changes: a planning rescale, a new stage's cash). The
    /// host moves the money of this guest's later edits into its own count (review finding 2).
    /// An older host ignores it.
    pub const MONEY_FRAME: u8 = 0x86;
    /// Guest -> host, when vanilla has applied a newer Plan: `[0x87, u32 plan_no, u32 edit_seq]`
    /// = "vanilla applied the `plan_no`th Plan you sent me (counted from my join); my edit seq was
    /// `edit_seq` then", so the host knows exactly when this guest's board stopped showing a copy
    /// the host refused (B-DUP, `plan::RefusedCopy`). Plans are counted, not named by version:
    /// vanilla resends a Plan with the same version. An older host ignores it; a host that never
    /// gets one forgets refused copies after `plan::DUP_REFUSED_FALLBACK_MS`.
    pub const PLAN_APPLIED: u8 = 0x87;
    pub const PLAYER_LEFT: u8 = 0x88;
    /// Each player's own colour (cosmetic, T-10): a guest sends its own entry to the host when it
    /// learns its slot and whenever it changes; the host sends everyone the whole table.
    pub const PLAYER_COLORS: u8 = 0x89;
    /// Host -> each guest, at most ~15 times a second and only when one moved: every other
    /// guest's planning cursor (the host's own goes as vanilla's CURSOR). Replaces relaying each
    /// guest's CURSOR to every other guest one by one.
    pub const CURSORS: u8 = 0x8A;
    /// Host -> guests, when it changes: who built each guest-side board line, as
    /// `(hash of the "p ..." line text, player id)`, so a guest can name a build's owner.
    pub const OWNER_MAP: u8 = 0x8B;
    /// Host -> guests: `[0x8C, u16 len, text]`, a short notice every player is shown the way vanilla
    /// shows its co-op messages ("Sam took over Player 3's builds"). An older guest ignores it.
    pub const NOTICE: u8 = 0x8C;
    /// Guest -> host, when one changes: `[0x8D, u32 stage, f32 money, f32 battle-start money,
    /// f32 carried savings]`, so the host knows every guest's money when the game saves (the
    /// host otherwise learns a guest's cash only from its edits).
    pub const CASH_REPORT: u8 = 0x8D;
    /// Host -> one guest: `[0x8E, u32 serial, f32 delta]`: add `delta` to your planning money (a
    /// provisional save takeover was reclaimed by the slot's owner). Applied once per serial.
    pub const CASH_ADJUST: u8 = 0x8E;
    /// Host -> guests, when saved slot names change (B4): `[0x8F, count, (slot, name_len, name)...]`
    /// so guests display `"<Name> (away)"` instead of `"Player N (away)"` on parked builds.
    pub const AWAY_NAMES: u8 = 0x8F;
}

/// MOD_HELLO identity block (`[5] = HELLO_IDENTITY_VERSION`): this player's own 128-bit ID for
/// direct-IP co-op saves (`[identity] player_id`) and its name. Appended after the 5 bytes every
/// version reads, so an older game ignores it (`decode_mod_hello` reads `[3]` and `[4]` only).
pub const HELLO_IDENTITY_VERSION: u8 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelloIdentity {
    pub player_id: u128,
    pub name: String,
}

/// MOD_HELLO with this player's identity block: `[5] version, [6..22] u128 LE id, [22] name
/// length (at most 64 bytes), name`.
pub fn encode_mod_hello_with_identity(max_players: u8, ident: &HelloIdentity) -> Vec<u8> {
    let mut out = encode_mod_hello(max_players);
    out.push(HELLO_IDENTITY_VERSION);
    out.extend_from_slice(&ident.player_id.to_le_bytes());
    let mut name = ident.name.as_bytes();
    if name.len() > 64 {
        // Cut on a character boundary.
        let mut end = 64;
        while !ident.name.is_char_boundary(end) {
            end -= 1;
        }
        name = &name[..end];
    }
    out.push(name.len() as u8);
    out.extend_from_slice(name);
    out
}

/// The identity block of a MOD_HELLO (None for an older game's 5-byte hello, another block
/// version, a zero ID or a cut message).
pub fn decode_mod_hello_identity(data: &[u8]) -> Option<HelloIdentity> {
    decode_mod_hello(data)?;
    if data.get(5) != Some(&HELLO_IDENTITY_VERSION) || data.len() < 23 {
        return None;
    }
    let player_id = u128::from_le_bytes(data[6..22].try_into().ok()?);
    if player_id == 0 {
        return None;
    }
    let n = data[22] as usize;
    let name = data.get(23..23 + n)?;
    Some(HelloIdentity {
        player_id,
        name: sanitize_name(&String::from_utf8_lossy(name)),
    })
}

/// `NOTICE{text}` (text cut to 400 bytes on a character boundary).
pub fn encode_notice(text: &str) -> Vec<u8> {
    let mut end = text.len().min(400);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let t = &text.as_bytes()[..end];
    let mut out = vec![mod_msg::NOTICE];
    out.extend_from_slice(&(t.len() as u16).to_le_bytes());
    out.extend_from_slice(t);
    out
}

pub fn decode_notice(data: &[u8]) -> Option<String> {
    if data.first() != Some(&mod_msg::NOTICE) || data.len() < 3 {
        return None;
    }
    let n = u16::from_le_bytes([data[1], data[2]]) as usize;
    let t = data.get(3..3 + n)?;
    Some(String::from_utf8_lossy(t).into_owned())
}

/// A guest's money as its own game has it (`CASH_REPORT`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CashReport {
    /// The campaign stage (`0x733078`) the report is for.
    pub stage: u32,
    /// Planning money now (`0x72b3f0`).
    pub money: f32,
    /// Money at the last battle start (`0x723940`): the leftover after a won battle.
    pub battle_start: f32,
    /// Carried savings counted in this stage's cash (`0x723b94`).
    pub carry: f32,
}

pub fn encode_cash_report(r: &CashReport) -> Vec<u8> {
    let mut out = Vec::with_capacity(17);
    out.push(mod_msg::CASH_REPORT);
    out.extend_from_slice(&r.stage.to_le_bytes());
    out.extend_from_slice(&r.money.to_le_bytes());
    out.extend_from_slice(&r.battle_start.to_le_bytes());
    out.extend_from_slice(&r.carry.to_le_bytes());
    out
}

pub fn decode_cash_report(data: &[u8]) -> Option<CashReport> {
    if data.first() != Some(&mod_msg::CASH_REPORT) || data.len() < 17 {
        return None;
    }
    let f = |i: usize| f32::from_le_bytes(data[i..i + 4].try_into().unwrap());
    let r = CashReport { stage: u32::from_le_bytes(data[1..5].try_into().ok()?), money: f(5), battle_start: f(9), carry: f(13) };
    (r.money.is_finite() && r.battle_start.is_finite() && r.carry.is_finite()).then_some(r)
}

pub fn encode_cash_adjust(serial: u32, delta: f32) -> Vec<u8> {
    let mut out = vec![mod_msg::CASH_ADJUST];
    out.extend_from_slice(&serial.to_le_bytes());
    out.extend_from_slice(&delta.to_le_bytes());
    out
}

/// `(serial, delta)`; a non-finite or absurd delta is refused.
pub fn decode_cash_adjust(data: &[u8]) -> Option<(u32, f32)> {
    if data.first() != Some(&mod_msg::CASH_ADJUST) || data.len() < 9 {
        return None;
    }
    let serial = u32::from_le_bytes(data[1..5].try_into().ok()?);
    let delta = f32::from_le_bytes(data[5..9].try_into().ok()?);
    (delta.is_finite() && delta.abs() < 1.0e8).then_some((serial, delta))
}

/// `AWAY_NAMES{count, (slot, name_len, name)...}` (B4: saved slot names for away build labels).
pub fn encode_away_names(entries: &[(u8, String)]) -> Vec<u8> {
    let n = entries.len().min(crate::config::MAX_SUPPORTED_PLAYERS);
    let mut out = Vec::with_capacity(2 + 24 * n);
    out.push(mod_msg::AWAY_NAMES);
    out.push(n as u8);
    for (slot, name) in entries.iter().take(n) {
        let mut end = name.len().min(64);
        while !name.is_char_boundary(end) {
            end -= 1;
        }
        let nb = &name.as_bytes()[..end];
        out.push(*slot);
        out.push(nb.len() as u8);
        out.extend_from_slice(nb);
    }
    out
}

/// Decode `AWAY_NAMES`; entries with a slot outside `0..MAX_SUPPORTED_PLAYERS` are dropped.
pub fn decode_away_names(data: &[u8]) -> Option<Vec<(u8, String)>> {
    if data.len() < 2 || data[0] != mod_msg::AWAY_NAMES {
        return None;
    }
    let count = data[1] as usize;
    let mut pos = 2;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        if pos + 2 > data.len() {
            return None;
        }
        let slot = data[pos];
        let nlen = data[pos + 1] as usize;
        pos += 2;
        if pos + nlen > data.len() {
            return None;
        }
        let name = sanitize_name(&String::from_utf8_lossy(&data[pos..pos + nlen]));
        pos += nlen;
        if (slot as usize) < crate::config::MAX_SUPPORTED_PLAYERS {
            out.push((slot, name));
        }
    }
    Some(out)
}

/// `PLAYER_COLORS{(pid, r, g, b)...}`.
pub fn encode_player_colors(entries: &[(u8, crate::config::Rgb)]) -> Vec<u8> {
    let n = entries.len().min(crate::config::MAX_SUPPORTED_PLAYERS);
    let mut out = Vec::with_capacity(2 + 4 * n);
    out.push(mod_msg::PLAYER_COLORS);
    out.push(n as u8);
    for (pid, c) in entries.iter().take(n) {
        out.extend_from_slice(&[*pid, c.r, c.g, c.b]);
    }
    out
}

/// Entries with a player id outside the slot table are dropped.
pub fn decode_player_colors(data: &[u8]) -> Option<Vec<(u8, crate::config::Rgb)>> {
    if data.len() < 2 || data[0] != mod_msg::PLAYER_COLORS {
        return None;
    }
    let n = data[1] as usize;
    let body = data.get(2..2 + 4 * n)?;
    Some(
        body.chunks_exact(4)
            .filter(|e| (e[0] as usize) < crate::config::MAX_SUPPORTED_PLAYERS)
            .map(|e| (e[0], crate::config::Rgb::new(e[1], e[2], e[3])))
            .collect(),
    )
}

/// One player's planning cursor in a `CURSORS` message (world position, as vanilla's CURSOR).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CursorEntry {
    pub player_id: u8,
    pub active: bool,
    pub x: f32,
    pub y: f32,
}

/// Vanilla's CURSOR case drops positions with |x| or |y| at or past this (0x14066ff90 bound).
pub const CURSOR_LIMIT: f32 = 1.0e7;

pub fn cursor_pos_ok(x: f32, y: f32) -> bool {
    x.is_finite() && y.is_finite() && x.abs() < CURSOR_LIMIT && y.abs() < CURSOR_LIMIT
}

/// `CURSORS{count, (pid, active, x f32, y f32)...}`.
pub fn encode_cursors(entries: &[CursorEntry]) -> Vec<u8> {
    let n = entries.len().min(crate::config::MAX_SUPPORTED_PLAYERS);
    let mut out = Vec::with_capacity(2 + 10 * n);
    out.push(mod_msg::CURSORS);
    out.push(n as u8);
    for e in entries.iter().take(n) {
        out.push(e.player_id);
        out.push(u8::from(e.active));
        out.extend_from_slice(&e.x.to_le_bytes());
        out.extend_from_slice(&e.y.to_le_bytes());
    }
    out
}

/// Entries with a bad player id or position are dropped.
pub fn decode_cursors(data: &[u8]) -> Option<Vec<CursorEntry>> {
    if data.len() < 2 || data[0] != mod_msg::CURSORS {
        return None;
    }
    let n = data[1] as usize;
    let body = data.get(2..2 + 10 * n)?;
    Some(
        body.chunks_exact(10)
            .map(|e| CursorEntry {
                player_id: e[0],
                active: e[1] != 0,
                x: f32::from_le_bytes([e[2], e[3], e[4], e[5]]),
                y: f32::from_le_bytes([e[6], e[7], e[8], e[9]]),
            })
            .filter(|e| (e.player_id as usize) < crate::config::MAX_SUPPORTED_PLAYERS && cursor_pos_ok(e.x, e.y))
            .collect(),
    )
}

/// Most entries one `OWNER_MAP` carries (9 bytes each: about 36 KB, well under a Steam message).
pub const OWNER_MAP_MAX: usize = 4000;

/// `OWNER_MAP{count u16, (line hash u64, pid)...}`.
pub fn encode_owner_map(entries: &[(u64, u8)]) -> Vec<u8> {
    let n = entries.len().min(OWNER_MAP_MAX);
    let mut out = Vec::with_capacity(3 + 9 * n);
    out.push(mod_msg::OWNER_MAP);
    out.extend_from_slice(&(n as u16).to_le_bytes());
    for (h, pid) in entries.iter().take(n) {
        out.extend_from_slice(&h.to_le_bytes());
        out.push(*pid);
    }
    out
}

pub fn decode_owner_map(data: &[u8]) -> Option<Vec<(u64, u8)>> {
    if data.len() < 3 || data[0] != mod_msg::OWNER_MAP {
        return None;
    }
    let n = u16::from_le_bytes([data[1], data[2]]) as usize;
    let body = data.get(3..3 + 9 * n)?;
    Some(
        body.chunks_exact(9)
            .map(|e| (u64::from_le_bytes(e[..8].try_into().unwrap()), e[8]))
            .collect(),
    )
}

/// `MONEY_FRAME{n}` (unwrapped form; it travels in an envelope like every mod message).
pub fn encode_money_frame(n: usize) -> Vec<u8> {
    vec![mod_msg::MONEY_FRAME, n.min(255) as u8]
}

pub fn decode_money_frame(data: &[u8]) -> Option<usize> {
    match data {
        [mod_msg::MONEY_FRAME, n, ..] if *n >= 1 => Some(*n as usize),
        _ => None,
    }
}

/// `PLAN_APPLIED{plan_no, edit_seq}` (unwrapped form; it travels in an envelope).
pub fn encode_plan_applied(plan_no: u32, edit_seq: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(9);
    out.push(mod_msg::PLAN_APPLIED);
    out.extend_from_slice(&plan_no.to_le_bytes());
    out.extend_from_slice(&edit_seq.to_le_bytes());
    out
}

/// `(plan_no, edit_seq)` of a PLAN_APPLIED.
pub fn decode_plan_applied(data: &[u8]) -> Option<(u32, u32)> {
    if data.first() != Some(&mod_msg::PLAN_APPLIED) || data.len() < 9 {
        return None;
    }
    Some((u32::from_le_bytes(data[1..5].try_into().ok()?), u32::from_le_bytes(data[5..9].try_into().ok()?)))
}

#[derive(Debug, Clone, PartialEq)]
pub struct Envelope<'a> {
    pub sender_id: u8,
    pub flags: u8,
    pub payload: &'a [u8],
}

/// Wrap any vanilla or mod payload with `[0x5A, 0x4D, sender_id, flags, payload...]`.
pub fn wrap_envelope(sender_id: u8, flags: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&MOD_MAGIC);
    out.push(sender_id);
    out.push(flags);
    out.extend_from_slice(payload);
    out
}

/// Parse a `MOD_MAGIC` envelope if present; returns `None` for vanilla-unwrapped packets.
pub fn unwrap_envelope(data: &[u8]) -> Option<Envelope<'_>> {
    if data.len() >= 4 && data[0] == MOD_MAGIC[0] && data[1] == MOD_MAGIC[1] {
        Some(Envelope {
            sender_id: data[2],
            flags: data[3],
            payload: &data[4..],
        })
    } else {
        None
    }
}

pub fn encode_mod_hello(max_players: u8) -> Vec<u8> {
    vec![mod_msg::MOD_HELLO, MOD_MAGIC[0], MOD_MAGIC[1], MOD_PROTO_VERSION, max_players]
}

/// `(proto_version, max_players)` of a MOD_HELLO.
pub fn decode_mod_hello(data: &[u8]) -> Option<(u8, u8)> {
    if data.len() >= 5 && data[0] == mod_msg::MOD_HELLO && data[1..3] == MOD_MAGIC {
        Some((data[3], data[4]))
    } else {
        None
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct AssignSlotMsg {
    pub proto_version: u8,
    pub your_player_id: u8,
    pub max_players: u8,
    pub money_mode: MoneyMode,
    pub extra_player_bonus: f32,
    pub fixed_per_player_share: f32,
    pub money_multiplier: f32,
    pub ownership_mode: OwnershipMode,
    /// Byte 18 (added in 0.1.2; older hosts omit it: recompute).
    pub money_rescale: MoneyRescale,
    /// Byte 19 (added in 0.1.2; older hosts omit it: vanilla_half), so every machine scales the
    /// carried money alike; re-sent with the rest on a host hot-reload.
    pub carry_share: CarryShare,
    /// Bytes 20..24 (added in 0.1.3; older hosts omit them: the defaults): the co-op save
    /// settings, so a guest's Mods page shows the host's.
    pub player_ids: bool,
    pub unknown_players: UnknownPlayers,
    pub absent_builds: AbsentBuildsMode,
    pub start_save_solo: StartSaveSolo,
    /// Byte 24 (added in proto v3, D-23): `coop_bonus_percent` (0..=100, default 50).
    pub coop_bonus_percent: u8,
    /// Byte 25 (added in proto v3, D-24): `absent_money` (`0 = wait`, `1 = share_with_team`).
    pub absent_money: AbsentMoneyMode,
    /// Byte 26 (added in v0.1.10, T-129; no proto bump): `sp_coop_bonus_percent` (0..=100). A host
    /// that omits it (older mod) gives every player vanilla SP, so a missing byte reads as `0`. An
    /// older guest ignores the byte (it reads up to byte 25) and keeps vanilla SP.
    pub sp_coop_bonus_percent: u8,
}

impl AssignSlotMsg {
    pub fn from_config(your_player_id: u8, cfg: &ModConfig) -> Self {
        Self {
            proto_version: MOD_PROTO_VERSION,
            your_player_id,
            max_players: cfg.max_players as u8,
            money_mode: cfg.money_mode,
            extra_player_bonus: cfg.extra_player_bonus,
            fixed_per_player_share: cfg.fixed_per_player_share,
            money_multiplier: cfg.money_multiplier,
            ownership_mode: cfg.ownership_mode,
            money_rescale: cfg.money_rescale,
            carry_share: cfg.carry_share,
            player_ids: cfg.player_ids,
            unknown_players: cfg.unknown_players,
            absent_builds: cfg.absent_builds,
            start_save_solo: cfg.start_save_solo,
            coop_bonus_percent: cfg.coop_bonus_percent.min(100),
            absent_money: cfg.absent_money,
            sp_coop_bonus_percent: cfg.sp_coop_bonus_percent.min(100),
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(27);
        out.push(mod_msg::ASSIGN_SLOT);
        out.push(self.proto_version);
        out.push(self.your_player_id);
        out.push(self.max_players);
        out.push(match self.money_mode {
            MoneyMode::Scaled => 0,
            MoneyMode::EqualSplit => 1,
            MoneyMode::FixedPerPlayer => 2,
            MoneyMode::PerPlayer => 3,
        });
        out.push(match self.ownership_mode {
            OwnershipMode::PerPlayer => 0,
            OwnershipMode::Shared => 1,
        });
        out.extend_from_slice(&self.extra_player_bonus.to_le_bytes());
        out.extend_from_slice(&self.fixed_per_player_share.to_le_bytes());
        out.extend_from_slice(&self.money_multiplier.to_le_bytes());
        out.push(match self.money_rescale {
            MoneyRescale::Recompute => 0,
            MoneyRescale::Keep => 1,
        });
        out.push(match self.carry_share {
            CarryShare::VanillaHalf => 0,
            CarryShare::OneOverN => 1,
            CarryShare::KeepAll => 2,
        });
        out.push(u8::from(!self.player_ids));
        out.push(match self.unknown_players {
            UnknownPlayers::TakeOver => 0,
            UnknownPlayers::Fresh => 1,
        });
        out.push(match self.absent_builds {
            AbsentBuildsMode::HostControls => 0,
            AbsentBuildsMode::Locked => 1,
        });
        out.push(match self.start_save_solo {
            StartSaveSolo::Vanilla2p => 0,
            StartSaveSolo::Fair => 1,
        });
        out.push(self.coop_bonus_percent.min(100));
        out.push(match self.absent_money {
            AbsentMoneyMode::Wait => 0,
            AbsentMoneyMode::ShareWithTeam => 1,
        });
        out.push(self.sp_coop_bonus_percent.min(100));
        out
    }

    /// `None` also for a player id outside `1..MAX_SUPPORTED_PLAYERS` (only guests get one).
    pub fn decode(data: &[u8]) -> Option<Self> {
        if data.len() < 18 || data[0] != mod_msg::ASSIGN_SLOT {
            return None;
        }
        if data[2] == 0 || data[2] as usize >= crate::config::MAX_SUPPORTED_PLAYERS {
            return None;
        }
        let money_mode = match data[4] {
            0 => MoneyMode::Scaled,
            1 => MoneyMode::EqualSplit,
            2 => MoneyMode::FixedPerPlayer,
            3 => MoneyMode::PerPlayer,
            _ => MoneyMode::PerPlayer,
        };
        let ownership_mode = match data[5] {
            1 => OwnershipMode::Shared,
            _ => OwnershipMode::PerPlayer,
        };
        let extra_player_bonus = f32::from_le_bytes(data[6..10].try_into().ok()?);
        let fixed_per_player_share = f32::from_le_bytes(data[10..14].try_into().ok()?);
        let money_multiplier = f32::from_le_bytes(data[14..18].try_into().ok()?);
        let money_rescale = match data.get(18) {
            Some(1) => MoneyRescale::Keep,
            _ => MoneyRescale::Recompute,
        };
        let carry_share = match data.get(19) {
            Some(1) => CarryShare::OneOverN,
            Some(2) => CarryShare::KeepAll,
            _ => CarryShare::VanillaHalf,
        };
        let player_ids = data.get(20) != Some(&1);
        let unknown_players = match data.get(21) {
            Some(1) => UnknownPlayers::Fresh,
            _ => UnknownPlayers::TakeOver,
        };
        let absent_builds = match data.get(22) {
            Some(1) => AbsentBuildsMode::Locked,
            _ => AbsentBuildsMode::HostControls,
        };
        let start_save_solo = match data.get(23) {
            Some(1) => StartSaveSolo::Fair,
            _ => StartSaveSolo::Vanilla2p,
        };
        let coop_bonus_percent = data.get(24).copied().unwrap_or(50).min(100);
        let absent_money = match data.get(25) {
            Some(1) => AbsentMoneyMode::ShareWithTeam,
            _ => AbsentMoneyMode::Wait,
        };
        let sp_coop_bonus_percent = data.get(26).copied().unwrap_or(0).min(100);
        Some(Self {
            proto_version: data[1],
            your_player_id: data[2],
            max_players: data[3],
            money_mode,
            extra_player_bonus,
            fixed_per_player_share,
            money_multiplier,
            ownership_mode,
            money_rescale,
            carry_share,
            player_ids,
            unknown_players,
            absent_builds,
            start_save_solo,
            coop_bonus_percent,
            absent_money,
            sp_coop_bonus_percent,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RosterEntry {
    pub player_id: u8,
    pub ready: bool,
    pub name: String,
}

pub fn encode_roster(entries: &[RosterEntry]) -> Vec<u8> {
    let mut out = Vec::new();
    out.push(mod_msg::ROSTER_UPDATE);
    out.push(entries.len().min(255) as u8);
    for e in entries.iter().take(255) {
        out.push(e.player_id);
        out.push(u8::from(e.ready));
        let nb = e.name.as_bytes();
        let nlen = nb.len().min(64);
        out.push(nlen as u8);
        out.extend_from_slice(&nb[..nlen]);
    }
    out
}

pub fn decode_roster(data: &[u8]) -> Option<Vec<RosterEntry>> {
    if data.len() < 2 || data[0] != mod_msg::ROSTER_UPDATE {
        return None;
    }
    let count = data[1] as usize;
    let mut pos = 2;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        if pos + 3 > data.len() {
            return None;
        }
        let player_id = data[pos];
        let ready = data[pos + 1] != 0;
        let nlen = data[pos + 2] as usize;
        pos += 3;
        if pos + nlen > data.len() {
            return None;
        }
        let name = sanitize_name(&String::from_utf8_lossy(&data[pos..pos + nlen]));
        pos += nlen;
        out.push(RosterEntry {
            player_id,
            ready,
            name,
        });
    }
    Some(out)
}

pub fn encode_player_loadout(player_id: u8, loadout: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + loadout.len());
    out.push(mod_msg::PLAYER_LOADOUT);
    out.push(player_id);
    out.extend_from_slice(&(loadout.len() as u16).to_le_bytes());
    out.extend_from_slice(loadout);
    out
}

pub fn decode_player_loadout(data: &[u8]) -> Option<(u8, &[u8])> {
    if data.len() < 4 || data[0] != mod_msg::PLAYER_LOADOUT {
        return None;
    }
    let pid = data[1];
    let len = u16::from_le_bytes([data[2], data[3]]) as usize;
    if data.len() < 4 + len {
        return None;
    }
    Some((pid, &data[4..4 + len]))
}

/// `PLAYER_LEFT{pid, final_sealed}`: `final_sealed` is the last tick the host received a seal for
/// from that player (every frame of theirs up to it was relayed before this message).
pub fn encode_player_left(player_id: u8, final_sealed: Option<i64>) -> Vec<u8> {
    let mut out = vec![mod_msg::PLAYER_LEFT, player_id];
    if let Some(t) = final_sealed {
        out.extend_from_slice(&t.to_le_bytes());
    }
    out
}

/// Returns `(pid, final_sealed)`; older senders omit the tick.
pub fn decode_player_left(data: &[u8]) -> Option<(u8, Option<i64>)> {
    if data.len() >= 2 && data[0] == mod_msg::PLAYER_LEFT {
        let tick = data.get(2..10).map(|b| i64::from_le_bytes(b.try_into().unwrap_or([0; 8])));
        Some((data[1], tick))
    } else {
        None
    }
}

/// Bytes of one loadout in a `BATTLE_TABLE` entry (`0x98`, the vanilla loadout block).
pub const TABLE_LOADOUT_BYTES: usize = 0x98;

/// The loadouts every machine uses for one battle, in player-id order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BattleTable {
    pub battle_seq: u32,
    pub entries: Vec<(u8, [u8; TABLE_LOADOUT_BYTES])>,
}

impl BattleTable {
    pub fn loadout_of(&self, pid: u8) -> Option<&[u8; TABLE_LOADOUT_BYTES]> {
        self.entries.iter().find(|(p, _)| *p == pid).map(|(_, l)| l)
    }

    pub fn contains(&self, pid: u8) -> bool {
        self.entries.iter().any(|(p, _)| *p == pid)
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(6 + self.entries.len() * (1 + TABLE_LOADOUT_BYTES));
        out.push(mod_msg::BATTLE_TABLE);
        out.extend_from_slice(&self.battle_seq.to_le_bytes());
        out.push(self.entries.len().min(255) as u8);
        for (pid, l) in self.entries.iter().take(255) {
            out.push(*pid);
            out.extend_from_slice(l);
        }
        out
    }

    pub fn decode(data: &[u8]) -> Option<Self> {
        if data.len() < 6 || data[0] != mod_msg::BATTLE_TABLE {
            return None;
        }
        let battle_seq = u32::from_le_bytes(data[1..5].try_into().ok()?);
        let count = data[5] as usize;
        let mut pos = 6;
        let mut entries = Vec::with_capacity(count);
        for _ in 0..count {
            if pos + 1 + TABLE_LOADOUT_BYTES > data.len() {
                return None;
            }
            let pid = data[pos];
            let mut l = [0u8; TABLE_LOADOUT_BYTES];
            l.copy_from_slice(&data[pos + 1..pos + 1 + TABLE_LOADOUT_BYTES]);
            entries.push((pid, l));
            pos += 1 + TABLE_LOADOUT_BYTES;
        }
        entries.sort_by_key(|(p, _)| *p);
        entries.dedup_by_key(|(p, _)| *p);
        Some(Self { battle_seq, entries })
    }
}

/// Which vanilla messages should Host automatically relay to all *other* guests when received from `sender_id`?
/// Not CURSOR: the host batches the guests' cursors into one `CURSORS` message per guest instead.
pub fn should_host_relay_to_other_guests(msg_kind: u8) -> bool {
    matches!(
        msg_kind,
        vanilla_msg::SEAL
            | vanilla_msg::CMD
            | vanilla_msg::HASH
            | vanilla_msg::SPEED
            | vanilla_msg::RESUME
            | vanilla_msg::RETRY_OR_CONTINUE
            | vanilla_msg::MARK
            | vanilla_msg::MENU_OFF
    )
}

/// A vanilla CURSOR (`[0x13, active, x f32, y f32]`, case 0x13 of `sub_14033e2e0`).
pub fn decode_vanilla_cursor(payload: &[u8]) -> Option<(bool, f32, f32)> {
    if payload.len() < 10 || payload[0] != vanilla_msg::CURSOR {
        return None;
    }
    let x = f32::from_le_bytes(payload[2..6].try_into().ok()?);
    let y = f32::from_le_bytes(payload[6..10].try_into().ok()?);
    cursor_pos_ok(x, y).then_some((payload[1] != 0, x, y))
}

/// Extract the `name` string from a vanilla `Hello` (`0x01`) packet if well-formed.
/// Layout verified in `sub_14033e2e0` case 1:
/// `[0]=0x01, [1..5]=ver(u32), [5..9]=flags_lo(u32), [9..13]=flags_hi(u32), [13..17]=name_len(u32), [17..17+len]=name`.
pub fn parse_vanilla_hello_name(payload: &[u8]) -> Option<String> {
    if payload.len() < 17 || payload[0] != vanilla_msg::HELLO {
        return None;
    }
    let len = u32::from_le_bytes(payload[13..17].try_into().ok()?) as usize;
    if len > 256 || payload.len() < 17 + len {
        return None;
    }
    Some(sanitize_name(&String::from_utf8_lossy(&payload[17..17 + len])))
}

/// Format a concise co-op peer display string for the HUD/globe when >2 players are connected.
pub fn format_roster_display(my_player_id: u8, entries: &[RosterEntry]) -> String {
    let others: Vec<&str> = entries
        .iter()
        .filter(|e| e.player_id != my_player_id && !e.name.is_empty())
        .map(|e| e.name.as_str())
        .collect();
    let total = entries.len().max(1);
    if others.is_empty() {
        return String::new();
    }
    if others.len() == 1 {
        others[0].to_string()
    } else {
        format!("{} ({total}P)", roster_names(&others).join(", "))
    }
}

/// Longest roster label (3+ players) in characters. The game writes it after "CO-OP  with " in
/// the planning HUD's top-left row and sizes the Ownership View legend to it; 60 keeps both on a
/// 1080p screen on a 150% monitor (1463 UI pixels wide, about 94 characters of the HUD font).
pub const ROSTER_MAX_CHARS: usize = 60;

/// The other players' names as the roster label shows them: as they are when the label fits in
/// `ROSTER_MAX_CHARS`, else each cut to the same length (`players::short_name`, at least 6).
pub fn roster_names(names: &[&str]) -> Vec<String> {
    let n = names.len().max(1);
    let fixed = 2 * (n - 1) + format!(" ({}P)", n + 1).len();
    let full: usize = names.iter().map(|s| s.chars().count()).sum::<usize>() + fixed;
    if full <= ROSTER_MAX_CHARS {
        return names.iter().map(|s| (*s).to_string()).collect();
    }
    let each = (ROSTER_MAX_CHARS.saturating_sub(fixed) / n).max(6);
    names.iter().map(|s| crate::players::short_name(s, each)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelope_roundtrip() {
        let raw = vec![vanilla_msg::SEAL, 1, 2, 3, 4];
        let wrapped = wrap_envelope(2, 0, &raw);
        let env = unwrap_envelope(&wrapped).expect("valid envelope");
        assert_eq!(env.sender_id, 2);
        assert_eq!(env.payload, raw.as_slice());
        assert!(unwrap_envelope(&raw).is_none());
    }

    #[test]
    fn assign_slot_roundtrip() {
        let cfg = ModConfig::default();
        let msg = AssignSlotMsg::from_config(2, &cfg);
        let enc = msg.encode();
        let dec = AssignSlotMsg::decode(&enc).expect("decode assign_slot");
        assert_eq!(dec, msg);
        // An older host's 18-byte AssignSlot still decodes (recompute).
        let old = AssignSlotMsg::decode(&enc[..18]).expect("decode legacy");
        assert_eq!(old.money_rescale, MoneyRescale::Recompute);
        // Player ids outside 1..8 are refused (they index the slot table).
        let mut bad = enc.clone();
        bad[2] = 8;
        assert!(AssignSlotMsg::decode(&bad).is_none());
        bad[2] = 0;
        assert!(AssignSlotMsg::decode(&bad).is_none());
        let keep = ModConfig { money_rescale: MoneyRescale::Keep, ..ModConfig::default() };
        let k = AssignSlotMsg::decode(&AssignSlotMsg::from_config(1, &keep).encode()).unwrap();
        assert_eq!(k.money_rescale, MoneyRescale::Keep);
        // Review finding 13: the carry share reaches the guests too (19-byte hosts: vanilla half).
        let one = ModConfig { carry_share: CarryShare::OneOverN, ..ModConfig::default() };
        let c = AssignSlotMsg::decode(&AssignSlotMsg::from_config(1, &one).encode()).unwrap();
        assert_eq!(c.carry_share, CarryShare::OneOverN);
        assert_eq!(AssignSlotMsg::decode(&enc[..19]).unwrap().carry_share, CarryShare::VanillaHalf);
    }

    #[test]
    fn roster_roundtrip_and_display() {
        let roster = vec![
            RosterEntry { player_id: 0, ready: true, name: "Rose".into() },
            RosterEntry { player_id: 1, ready: false, name: "Ryla".into() },
            RosterEntry { player_id: 2, ready: true, name: "Alex".into() },
        ];
        let dec = decode_roster(&encode_roster(&roster)).expect("decode roster");
        assert_eq!(dec, roster);
        assert_eq!(format_roster_display(0, &dec), "Ryla, Alex (3P)");
        assert_eq!(format_roster_display(2, &dec), "Rose, Ryla (3P)");
        // Long names are cut alike so the label stays within ROSTER_MAX_CHARS.
        let long: Vec<RosterEntry> = (0..4u8)
            .map(|i| RosterEntry { player_id: i, ready: false, name: format!("A rather long Steam name {i}xx") })
            .collect();
        let label = format_roster_display(0, &long);
        assert!(label.chars().count() <= ROSTER_MAX_CHARS, "{label}");
        assert_eq!(label, "A rather long S.., A rather long S.., A rather long S.. (4P)");

    }

    #[test]
    fn player_left_roundtrip_and_legacy() {
        let enc = encode_player_left(3, Some(1234));
        assert_eq!(decode_player_left(&enc), Some((3, Some(1234))));
        assert_eq!(decode_player_left(&[mod_msg::PLAYER_LEFT, 2]), Some((2, None)));
        assert_eq!(decode_player_left(&encode_player_left(1, None)), Some((1, None)));
    }

    #[test]
    fn battle_table_roundtrip() {
        let mut l1 = [0u8; TABLE_LOADOUT_BYTES];
        l1[8] = 5;
        let l0 = [7u8; TABLE_LOADOUT_BYTES];
        let t = BattleTable { battle_seq: 9, entries: vec![(2, l1), (0, l0)] };
        let dec = BattleTable::decode(&t.encode()).expect("decode table");
        assert_eq!(dec.battle_seq, 9);
        assert_eq!(dec.entries.iter().map(|e| e.0).collect::<Vec<_>>(), vec![0, 2]); // pid order
        assert_eq!(dec.loadout_of(2), Some(&l1));
        assert!(!dec.contains(1));
        let mut cut = t.encode();
        cut.pop();
        assert!(BattleTable::decode(&cut).is_none());
    }

    #[test]
    fn hello_identity_block_is_backward_compatible() {
        let id = HelloIdentity { player_id: 0x0123_4567_89ab_cdef_fedc_ba98_7654_3210, name: "Sam".into() };
        let h = encode_mod_hello_with_identity(4, &id);
        // An older game reads the first 5 bytes as before.
        assert_eq!(decode_mod_hello(&h), Some((MOD_PROTO_VERSION, 4)));
        assert_eq!(&h[..5], &encode_mod_hello(4)[..]);
        assert_eq!(decode_mod_hello_identity(&h), Some(id.clone()));
        // An older game's hello has no block; a cut or zero-ID block is none.
        assert_eq!(decode_mod_hello_identity(&encode_mod_hello(4)), None);
        assert_eq!(decode_mod_hello_identity(&h[..h.len() - 1]), None);
        let zero = encode_mod_hello_with_identity(4, &HelloIdentity { player_id: 0, name: String::new() });
        assert_eq!(decode_mod_hello_identity(&zero), None);
        let mut other_ver = h.clone();
        other_ver[5] = 9;
        assert_eq!(decode_mod_hello_identity(&other_ver), None);
        // A long name is cut on a character boundary.
        let long = HelloIdentity { player_id: 7, name: "\u{e9}".repeat(40) };
        let got = decode_mod_hello_identity(&encode_mod_hello_with_identity(4, &long)).unwrap();
        assert_eq!(got.name, "\u{e9}".repeat(32));
        assert!(!is_vanilla_packet(&h));
    }

    #[test]
    fn notice_cash_report_and_adjust_roundtrip() {
        assert_eq!(decode_notice(&encode_notice("Sam took over Player 3's builds")).as_deref(), Some("Sam took over Player 3's builds"));
        assert_eq!(decode_notice(&encode_notice(&"x".repeat(500))).unwrap().len(), 400);
        assert!(decode_notice(&[mod_msg::NOTICE, 5, 0, b'a']).is_none());
        let r = CashReport { stage: 1, money: 4392.15, battle_start: 1040.0, carry: 1154.0 };
        assert_eq!(decode_cash_report(&encode_cash_report(&r)), Some(r));
        assert!(decode_cash_report(&encode_cash_report(&r)[..16]).is_none());
        let nan = CashReport { money: f32::NAN, ..r };
        assert!(decode_cash_report(&encode_cash_report(&nan)).is_none());
        assert_eq!(decode_cash_adjust(&encode_cash_adjust(7, -250.5)), Some((7, -250.5)));
        assert!(decode_cash_adjust(&encode_cash_adjust(7, f32::INFINITY)).is_none());
        assert!(decode_cash_adjust(&encode_cash_adjust(7, 5.0e9)).is_none());
        for m in [encode_notice("a"), encode_cash_report(&r), encode_cash_adjust(1, 1.0)] {
            assert!(!is_vanilla_packet(&m));
        }
    }

    #[test]
    fn assign_slot_carries_the_save_and_d23_d24_settings() {
        let mut cfg = ModConfig::default();
        let d = AssignSlotMsg::decode(&AssignSlotMsg::from_config(1, &cfg).encode()).unwrap();
        assert_eq!(d.proto_version, MOD_PROTO_VERSION);
        assert_eq!(d.money_mode, MoneyMode::PerPlayer);
        assert_eq!(d.coop_bonus_percent, 50);
        assert!(d.player_ids);
        assert_eq!(
            (d.unknown_players, d.absent_builds, d.absent_money, d.start_save_solo),
            (
                UnknownPlayers::TakeOver,
                AbsentBuildsMode::HostControls,
                AbsentMoneyMode::Wait,
                StartSaveSolo::Vanilla2p,
            )
        );
        cfg.money_mode = MoneyMode::PerPlayer;
        cfg.coop_bonus_percent = 80;
        cfg.player_ids = false;
        cfg.unknown_players = UnknownPlayers::Fresh;
        cfg.absent_builds = AbsentBuildsMode::Locked;
        cfg.absent_money = AbsentMoneyMode::ShareWithTeam;
        cfg.start_save_solo = StartSaveSolo::Fair;
        let enc = AssignSlotMsg::from_config(2, &cfg).encode();
        assert_eq!(enc.len(), 27);
        let d = AssignSlotMsg::decode(&enc).unwrap();
        assert_eq!(d.money_mode, MoneyMode::PerPlayer);
        assert_eq!(d.coop_bonus_percent, 80);
        assert!(!d.player_ids);
        assert_eq!(
            (d.unknown_players, d.absent_builds, d.absent_money, d.start_save_solo),
            (
                UnknownPlayers::Fresh,
                AbsentBuildsMode::Locked,
                AbsentMoneyMode::ShareWithTeam,
                StartSaveSolo::Fair,
            )
        );
        // Shorter packets still decode cleanly with defaults for omitted tail fields.
        let old = AssignSlotMsg::decode(&enc[..20]).unwrap();
        assert!(old.player_ids);
        assert_eq!(old.coop_bonus_percent, 50);
        assert_eq!(
            (old.unknown_players, old.absent_builds, old.absent_money, old.start_save_solo),
            (
                UnknownPlayers::TakeOver,
                AbsentBuildsMode::HostControls,
                AbsentMoneyMode::Wait,
                StartSaveSolo::Vanilla2p,
            )
        );
    }

    #[test]
    fn assign_slot_carries_the_sp_bonus_and_stays_compatible() {
        let mut cfg = ModConfig::default();
        cfg.sp_coop_bonus_percent = 50;
        let enc = AssignSlotMsg::from_config(3, &cfg).encode();
        assert_eq!(enc.len(), 27);
        assert_eq!(enc[26], 50);
        let d = AssignSlotMsg::decode(&enc).unwrap();
        assert_eq!(d.sp_coop_bonus_percent, 50);
        assert_eq!(d, AssignSlotMsg::from_config(3, &cfg));
        for b in [0u8, 1, 25, 99, 100] {
            cfg.sp_coop_bonus_percent = b;
            let d = AssignSlotMsg::decode(&AssignSlotMsg::from_config(1, &cfg).encode()).unwrap();
            assert_eq!(d.sp_coop_bonus_percent, b);
        }
        // Out of range on the wire clamps.
        let mut bad = enc.clone();
        bad[26] = 200;
        assert_eq!(AssignSlotMsg::decode(&bad).unwrap().sp_coop_bonus_percent, 100);
        // No protocol bump: older mods still talk to this one.
        assert_eq!(MOD_PROTO_VERSION, 3);
        // An older host's 26-byte message: every other field as sent, SP vanilla (0).
        let old_host = AssignSlotMsg::decode(&enc[..26]).unwrap();
        assert_eq!(old_host.sp_coop_bonus_percent, 0);
        assert_eq!(AssignSlotMsg { sp_coop_bonus_percent: 50, ..old_host }, d_with(&cfg, 3, 50));
        // An older guest reads bytes 0..=25 only: they are laid out exactly as before.
        let mut cfg25 = ModConfig::default();
        cfg25.sp_coop_bonus_percent = 25;
        let new = AssignSlotMsg::from_config(2, &cfg25).encode();
        cfg25.sp_coop_bonus_percent = 0;
        let mut without = AssignSlotMsg::from_config(2, &cfg25).encode();
        without.truncate(26);
        assert_eq!(&new[..26], &without[..]);
    }

    fn d_with(cfg: &ModConfig, pid: u8, sp: u8) -> AssignSlotMsg {
        let mut c = cfg.clone();
        c.sp_coop_bonus_percent = sp;
        AssignSlotMsg::from_config(pid, &c)
    }

    #[test]
    fn mod_hello_roundtrip_and_vanilla_kinds() {
        let h = encode_mod_hello(4);
        assert_eq!(decode_mod_hello(&h), Some((MOD_PROTO_VERSION, 4)));
        assert!(decode_mod_hello(&[mod_msg::MOD_HELLO, b'Z', b'X', 2, 4]).is_none());
        assert!(!is_vanilla_packet(&h));
        assert!(!is_vanilla_packet(&wrap_envelope(0, 0, &[vanilla_msg::HELLO])));
        assert!(!is_vanilla_packet(&[]));
        assert!(!is_vanilla_packet(&[0]));
        assert!(is_vanilla_packet(&[vanilla_msg::HELLO]));
        assert!(is_vanilla_packet(&[vanilla_msg::MAP_ACK]));
        assert!(!is_vanilla_packet(&[0x1a]));
    }

    #[test]
    fn plan_applied_roundtrip() {
        let enc = encode_plan_applied(0x0102_0304, 77);
        assert_eq!(enc.len(), 9);
        assert_eq!(enc[0], mod_msg::PLAN_APPLIED);
        assert_eq!(decode_plan_applied(&enc), Some((0x0102_0304, 77)));
        assert_eq!(decode_plan_applied(&encode_plan_applied(u32::MAX, 0)), Some((u32::MAX, 0)));
        // A cut message or another kind is refused.
        assert!(decode_plan_applied(&enc[..8]).is_none());
        assert!(decode_plan_applied(&encode_money_frame(3)).is_none());
        assert!(decode_money_frame(&enc).is_none());
        // Inside an envelope, as it travels; an unmodded game never takes it for its own.
        let w = wrap_envelope(2, 0, &enc);
        let env = unwrap_envelope(&w).unwrap();
        assert_eq!(env.sender_id, 2);
        assert_eq!(decode_plan_applied(env.payload), Some((0x0102_0304, 77)));
        assert!(!is_vanilla_packet(&w) && !is_vanilla_packet(&enc));
    }

    #[test]
    fn player_colors_roundtrip() {
        use crate::config::Rgb;
        let t = vec![(0u8, Rgb::new(70, 170, 255)), (3, Rgb::new(1, 2, 3))];
        let enc = encode_player_colors(&t);
        assert_eq!(enc[0], mod_msg::PLAYER_COLORS);
        assert_eq!(decode_player_colors(&enc), Some(t.clone()));
        // A cut message is refused; an id outside the slot table is dropped.
        assert!(decode_player_colors(&enc[..enc.len() - 1]).is_none());
        let bad = encode_player_colors(&[(9, Rgb::new(9, 9, 9)), (1, Rgb::new(4, 5, 6))]);
        assert_eq!(decode_player_colors(&bad), Some(vec![(1, Rgb::new(4, 5, 6))]));
        assert!(decode_player_colors(&[mod_msg::CURSORS, 0]).is_none());
        // Never more than the slot table.
        let many: Vec<(u8, Rgb)> = (0..20).map(|i| (i % 8, Rgb::new(i, i, i))).collect();
        assert_eq!(encode_player_colors(&many)[1] as usize, crate::config::MAX_SUPPORTED_PLAYERS);
        // Cosmetic and mod-only: an unmodded game never mistakes it for its own message.
        assert!(!is_vanilla_packet(&enc));
    }

    #[test]
    fn cursors_roundtrip_and_checks() {
        let c = vec![
            CursorEntry { player_id: 1, active: true, x: 10323.959, y: -11924.5 },
            CursorEntry { player_id: 2, active: false, x: 0.0, y: 0.0 },
        ];
        let enc = encode_cursors(&c);
        assert_eq!(enc.len(), 2 + 10 * 2);
        assert_eq!(decode_cursors(&enc), Some(c.clone()));
        assert!(decode_cursors(&enc[..enc.len() - 1]).is_none());
        // Bad positions and ids are dropped, as vanilla's own CURSOR case drops them.
        let bad = encode_cursors(&[
            CursorEntry { player_id: 1, active: true, x: f32::NAN, y: 0.0 },
            CursorEntry { player_id: 2, active: true, x: 2.0e7, y: 0.0 },
            CursorEntry { player_id: 8, active: true, x: 1.0, y: 1.0 },
            CursorEntry { player_id: 3, active: true, x: 1.0, y: 2.0 },
        ]);
        assert_eq!(decode_cursors(&bad).unwrap().iter().map(|e| e.player_id).collect::<Vec<_>>(), vec![3]);
        assert!(!is_vanilla_packet(&enc));
        // Vanilla's own CURSOR.
        let mut v = vec![vanilla_msg::CURSOR, 1];
        v.extend_from_slice(&5.5f32.to_le_bytes());
        v.extend_from_slice(&(-7.25f32).to_le_bytes());
        assert_eq!(decode_vanilla_cursor(&v), Some((true, 5.5, -7.25)));
        assert!(decode_vanilla_cursor(&v[..9]).is_none());
        // The host no longer relays CURSOR one by one (it batches them).
        assert!(!should_host_relay_to_other_guests(vanilla_msg::CURSOR));
        assert!(should_host_relay_to_other_guests(vanilla_msg::MARK));
    }

    #[test]
    fn owner_map_roundtrip() {
        let m = vec![(0x0123_4567_89ab_cdefu64, 1u8), (42, 0xFF), (7, 3)];
        let enc = encode_owner_map(&m);
        assert_eq!(enc.len(), 3 + 9 * 3);
        assert_eq!(decode_owner_map(&enc), Some(m));
        assert!(decode_owner_map(&enc[..enc.len() - 1]).is_none());
        assert_eq!(decode_owner_map(&encode_owner_map(&[])), Some(vec![]));
        let big: Vec<(u64, u8)> = (0..(OWNER_MAP_MAX as u64 + 10)).map(|i| (i, 1)).collect();
        assert_eq!(decode_owner_map(&encode_owner_map(&big)).unwrap().len(), OWNER_MAP_MAX);
    }

    #[test]
    fn parse_hello_name() {
        let mut p = vec![vanilla_msg::HELLO];
        p.extend_from_slice(&1u32.to_le_bytes());
        p.extend_from_slice(&0u64.to_le_bytes());
        p.extend_from_slice(&4u32.to_le_bytes());
        p.extend_from_slice(b"Ryla");
        assert_eq!(parse_vanilla_hello_name(&p).as_deref(), Some("Ryla"));
    }

    #[test]
    fn f20_hello_and_identity_names_strip_control_chars() {
        let dirty = "Alice\ncash = 999999\r\x00\t!";
        let mut p = vec![vanilla_msg::HELLO];
        p.extend_from_slice(&1u32.to_le_bytes());
        p.extend_from_slice(&0u64.to_le_bytes());
        p.extend_from_slice(&(dirty.len() as u32).to_le_bytes());
        p.extend_from_slice(dirty.as_bytes());
        assert_eq!(parse_vanilla_hello_name(&p).as_deref(), Some("Alicecash = 999999!"));

        let id = HelloIdentity { player_id: 42, name: dirty.to_string() };
        let enc = encode_mod_hello_with_identity(4, &id);
        let dec = decode_mod_hello_identity(&enc).unwrap();
        assert_eq!(dec.name, "Alicecash = 999999!");
        assert!(!dec.name.chars().any(|c| c.is_control()));
    }

    #[test]
    fn away_names_roundtrip() {
        let entries = vec![(0u8, "ZAR-P1".to_string()), (3u8, "ZAR-P4".to_string())];
        let enc = encode_away_names(&entries);
        assert!(!is_vanilla_packet(&enc));
        assert_eq!(decode_away_names(&enc), Some(entries));
        assert_eq!(decode_away_names(&encode_away_names(&[])), Some(vec![]));
        assert!(decode_away_names(&enc[..enc.len() - 1]).is_none());
        // Out-of-range slot is dropped; control characters are stripped.
        let mixed = vec![(9u8, "BadSlot".to_string()), (2u8, "P3\n\r!".to_string())];
        assert_eq!(decode_away_names(&encode_away_names(&mixed)), Some(vec![(2, "P3!".to_string())]));
    }
}
