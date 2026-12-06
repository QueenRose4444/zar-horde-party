//! Pure-Rust wire protocol framing, mod control messages, and multi-player lockstep math.
//! Fully unit-tested with `cargo test`.

use crate::config::{CarryShare, ModConfig, MoneyMode, MoneyRescale, OwnershipMode};

/// Magic 2-byte prefix for mod-framed packets: `'Z', 'M'` (0x5A, 0x4D).
/// Vanilla Zombies Aren't Real packets always begin with Msg_Kind `0x01..=0x19`,
/// so `0x5A` unambiguously identifies a modded peer.
pub const MOD_MAGIC: [u8; 2] = [0x5A, 0x4D];
/// 2 = the MOD_HELLO handshake: a player's own vanilla messages go unwrapped, so a modded and an
/// unmodded game can play plain 2-player co-op together.
pub const MOD_PROTO_VERSION: u8 = 2;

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
    pub const PLAYER_LEFT: u8 = 0x88;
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
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(20);
        out.push(mod_msg::ASSIGN_SLOT);
        out.push(self.proto_version);
        out.push(self.your_player_id);
        out.push(self.max_players);
        out.push(match self.money_mode {
            MoneyMode::Scaled => 0,
            MoneyMode::EqualSplit => 1,
            MoneyMode::FixedPerPlayer => 2,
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
            1 => MoneyMode::EqualSplit,
            2 => MoneyMode::FixedPerPlayer,
            _ => MoneyMode::Scaled,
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
        let name = String::from_utf8_lossy(&data[pos..pos + nlen]).into_owned();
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
pub fn should_host_relay_to_other_guests(msg_kind: u8) -> bool {
    matches!(
        msg_kind,
        vanilla_msg::SEAL
            | vanilla_msg::CMD
            | vanilla_msg::HASH
            | vanilla_msg::SPEED
            | vanilla_msg::RESUME
            | vanilla_msg::RETRY_OR_CONTINUE
            | vanilla_msg::CURSOR
            | vanilla_msg::MARK
            | vanilla_msg::MENU_OFF
    )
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
    Some(String::from_utf8_lossy(&payload[17..17 + len]).into_owned())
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
        format!("{} ({total}P)", others.join(", "))
    }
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
    fn parse_hello_name() {
        let mut p = vec![vanilla_msg::HELLO];
        p.extend_from_slice(&1u32.to_le_bytes());
        p.extend_from_slice(&0u64.to_le_bytes());
        p.extend_from_slice(&4u32.to_le_bytes());
        p.extend_from_slice(b"Ryla");
        assert_eq!(parse_vanilla_hello_name(&p).as_deref(), Some("Ryla"));
    }
}
