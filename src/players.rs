//! Each co-op player as themselves: names, colours, who built a board line, and the geometry of
//! the cursors the mod draws. Pure logic, no game memory (the game-side code is
//! `hooks::players_ui`), so everything here is unit-tested.
//!
//! All of it is cosmetic: none of it feeds the battle simulation, its commands or its state hash.

use crate::config::Rgb;
use crate::plan::{HOST, ORPHAN};

/// Vanilla's game state (`rva::GAME_STATE`, 0x1407228f0), from its 19 writers in v0.45.1:
/// - 0: no scene. Set at startup (0x1403ec7dd) and when leaving a stage or co-op (0x14015d943,
///   0x1401cf4ff, 0x1401d01a7, 0x1404cccbc), each time directly followed by the menu backdrop
///   call `sub_140219670`, which sets 4; so 0 is rarely seen by a tick. Also set on leaving the
///   map editor (0x1401bb4c7) and at 0x140017e3a.
/// - 1: in a stage, set by `sub_14012bf10` (the loadout flashes "set during planning" and
///   "unready loadout"; also reached from REFUND ALL, 0x1403fe404).
/// - 2: in a stage, planning or battle (8 writers, among them the stage load at 0x14018b211 and
///   the battle start at 0x14036def0).
/// - 3: the map editor: opening it (`sub_1401bac60`, whose caller flashes
///   `editor.status.made_from_postal`) and a failed editor play-test going back to it
///   (0x14018a757, `editor.status.play_failed`).
/// - 4: the main menu with its backdrop scene (`sub_140219670`, 0x140219b64). Vanilla's menu
///   checks test `state & !4 == 0` (0 or 4), e.g. 0x140017e18.
pub const GAME_STATE_NONE: i64 = 0;
pub const GAME_STATE_EDITOR: i64 = 3;
pub const GAME_STATE_MENU: i64 = 4;

/// The game states of a loaded stage (1 and 2): vanilla's money delta path works only then
/// (0x1401e7609..0x1401e7617) and the partner cursor is drawn only in 2. 0, 3 (map editor) and 4
/// (main menu) are all outside any stage (review finding 3).
pub fn is_stage_state(state: i64) -> bool {
    (1..=2).contains(&state)
}

/// The player count a stage's carried savings are split for: the count when the stage (`key`)
/// first asked, kept for every later ask of the same stage. Vanilla sends the partner's carry
/// again (WHERE) when the session changes, and a guest whose carry changes re-applies it to its
/// money even on a won stage's results screen (0x14019c38b..0x14019c4a8; seen live: a leave on
/// the results moved the other guest's money by +777.50), so the split must not follow later
/// joins and leaves.
pub fn carry_split_count<K: PartialEq>(memo: &mut Option<(K, usize)>, key: K, players_now: usize) -> usize {
    match memo {
        Some((k, n)) if *k == key => *n,
        _ => {
            *memo = Some((key, players_now));
            players_now
        }
    }
}

/// Vanilla's battle phase (`rva::BATTLE_PHASE`): 0 planning, 1 battle, 2 won, 3 lost.
pub const BATTLE_PHASE_PLANNING: i64 = 0;
pub const BATTLE_PHASE_WON: i64 = 2;

/// What the money rescale may do this tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoneyGate {
    /// Planning in a stage: rescale when the player count changed.
    Live,
    /// In battle, or a lost battle's results (the retry puts the battle's starting money back):
    /// keep the count, rescale once planning is back.
    Wait,
    /// A won stage's results: its money is final and carries on (bug A); the next stage's cash
    /// is worked out for the players then.
    StageCleared,
    /// Not in a stage (no scene, map editor, main menu).
    OutOfStage,
}

pub fn money_gate(game_state: i64, battle_phase: i64, in_battle: bool) -> MoneyGate {
    if !is_stage_state(game_state) {
        MoneyGate::OutOfStage
    } else if battle_phase == BATTLE_PHASE_WON {
        MoneyGate::StageCleared
    } else if in_battle || battle_phase != BATTLE_PHASE_PLANNING {
        MoneyGate::Wait
    } else {
        MoneyGate::Live
    }
}

/// The name shown for player `pid` (its Steam persona or Hello name when known).
pub fn display_name(pid: u8, name: &str) -> String {
    let n = name.trim();
    if !n.is_empty() {
        return n.to_string();
    }
    match pid {
        HOST => "Host".to_string(),
        ORPHAN => "a player who left".to_string(),
        p => format!("Player {}", u32::from(p) + 1),
    }
}

/// "A", "A and B", "A, B and C" (vanilla's `{name}` then reads naturally for several owners).
pub fn join_names(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [a] => a.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// FNV-1a 64 of a board line's text: the key of the owner map the host sends its guests.
pub fn line_hash(line: &str) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in line.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Order-independent digest of an owner map (to send it only when it changed).
pub fn owner_map_digest(entries: &[(u64, u8)]) -> u64 {
    let mut d = entries.len() as u64;
    for (h, p) in entries {
        d = d.wrapping_add(h.rotate_left(u32::from(*p) % 64) ^ (u64::from(*p) << 56));
    }
    d
}

/// The `u32` colour vanilla's rectangle batch takes (0x1403cc260..0x1403cc2a9): `r | g << 8 |
/// b << 16 | a << 24`.
pub fn pack_abgr(c: Rgb, a: u8) -> u32 {
    u32::from(c.r) | (u32::from(c.g) << 8) | (u32::from(c.b) << 16) | (u32::from(a) << 24)
}

/// Keys of plan and board texts that are not builds.
const NON_BOARD_KEYS: [&str; 11] =
    ["money", "item", "gitem", "gmoney", "refused", "gift", "rgift", "gtook", "rtook", "reprice", "owed"];

/// A board line (a build), not money or loadout.
pub fn is_board_line(line: &str) -> bool {
    let Some((key, _)) = line.split_once(" = ") else { return false };
    let key = key.strip_prefix("p ").unwrap_or(key);
    !key.is_empty() && !NON_BOARD_KEYS.contains(&key)
}

/// Board lines of `old` that `new` no longer has (what a board change took away or reshaped).
pub fn removed_board_lines<'a>(old: &'a str, new: &str) -> Vec<&'a str> {
    let now: std::collections::HashSet<&str> = new.lines().map(|l| l.trim_end_matches('\r')).collect();
    old.lines()
        .map(|l| l.trim_end_matches('\r'))
        .filter(|l| is_board_line(l) && !now.contains(l))
        .collect()
}

/// Who built a board line, as every machine writes them: a plain line is the host's own, a
/// `p ...` line a guest's (`lookup` = the host's owner book, or the owner map on a guest).
pub fn line_owner(line: &str, lookup: &dyn Fn(&str) -> Option<u8>) -> Option<u8> {
    if line.starts_with("p ") { lookup(line) } else { Some(HOST) }
}

/// The owners to name for a change that touched other players' builds: every known owner of the
/// removed lines but `me`, most lines first.
pub fn touched_owners(removed: &[&str], me: u8, lookup: &dyn Fn(&str) -> Option<u8>) -> Vec<u8> {
    let mut count: Vec<(u8, usize)> = Vec::new();
    for l in removed {
        let Some(o) = line_owner(l, lookup) else { continue };
        if o == me {
            continue;
        }
        match count.iter_mut().find(|(p, _)| *p == o) {
            Some(e) => e.1 += 1,
            None => count.push((o, 1)),
        }
    }
    // Stable: equal counts keep the board order.
    count.sort_by(|a, b| b.1.cmp(&a.1));
    count.into_iter().map(|(p, _)| p).collect()
}

/// The corners of a zone line (`[p ]zone = n x1 y1 .. xn yn flags..`). Walls are 2-point zone
/// lines (`zone = 2 x1 y1 x2 y2 1 1`), so 2 points count too.
pub fn zone_points(line: &str) -> Option<Vec<(f32, f32)>> {
    let (key, rest) = line.split_once(" = ")?;
    if key.strip_prefix("p ").unwrap_or(key) != "zone" {
        return None;
    }
    let mut it = rest.split_whitespace();
    let n: usize = it.next()?.parse().ok()?;
    if !(2..=4096).contains(&n) {
        return None;
    }
    let mut pts = Vec::with_capacity(n);
    for _ in 0..n {
        let x: f32 = it.next()?.parse().ok()?;
        let y: f32 = it.next()?.parse().ok()?;
        pts.push((x, y));
    }
    Some(pts)
}

/// Same corners in the same order, each within `eps` (zone lines carry 3 decimals). Vanilla's
/// own partner check compares corner by corner the same way (0x1402183e0..0x140218455).
pub fn same_polygon(a: &[(f32, f32)], b: &[(f32, f32)], eps: f32) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(p, q)| (p.0 - q.0).abs() <= eps && (p.1 - q.1).abs() <= eps)
}

/// The board's zone lines with their corners (`zone_points`), parsed once for many lookups.
pub fn zone_lines(board: &str) -> Vec<(&str, Vec<(f32, f32)>)> {
    board
        .lines()
        .map(|l| l.trim_end_matches('\r'))
        .filter_map(|l| zone_points(l).map(|z| (l, z)))
        .collect()
}

/// `zone_owner` over lines from `zone_lines`.
pub fn zone_owner_in(pts: &[(f32, f32)], lines: &[(&str, Vec<(f32, f32)>)], lookup: &dyn Fn(&str) -> Option<u8>) -> Option<u8> {
    lines.iter().find(|(_, z)| same_polygon(z, pts, 0.05)).and_then(|(l, _)| line_owner(l, lookup))
}

/// The board line of a zone whose corners are `pts` (in board coordinates), and its builder.
pub fn zone_owner(pts: &[(f32, f32)], board: &str, lookup: &dyn Fn(&str) -> Option<u8>) -> Option<u8> {
    zone_owner_in(pts, &zone_lines(board), lookup)
}

/// Where a unit's line puts it (`[p ]<kind> = x y ...`, any build but a zone): its first two
/// numbers, in board coordinates.
pub fn unit_point(line: &str) -> Option<(f32, f32)> {
    let (key, rest) = line.split_once(" = ")?;
    if key.strip_prefix("p ").unwrap_or(key) == "zone" || !is_board_line(line) {
        return None;
    }
    let mut it = rest.split_whitespace();
    let x: f32 = it.next()?.parse().ok()?;
    let y: f32 = it.next()?.parse().ok()?;
    (x.is_finite() && y.is_finite()).then_some((x, y))
}

/// The board's unit lines with their points (`unit_point`), parsed once so that looking up many
/// units costs no text parsing per unit (review finding 6).
pub fn unit_lines(board: &str) -> Vec<(&str, (f32, f32))> {
    board
        .lines()
        .map(|l| l.trim_end_matches('\r'))
        .filter_map(|l| unit_point(l).map(|p| (l, p)))
        .collect()
}

/// `unit_owner` over lines from `unit_lines`.
pub fn unit_owner_in(pt: (f32, f32), lines: &[(&str, (f32, f32))], eps: f32, lookup: &dyn Fn(&str) -> Option<u8>) -> Option<u8> {
    lines
        .iter()
        .map(|&(l, p)| (l, (p.0 - pt.0).hypot(p.1 - pt.1)))
        .filter(|(_, d)| *d <= eps)
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .and_then(|(l, _)| line_owner(l, lookup))
}

/// The builder of the unit standing at `pt` (board coordinates): the nearest unit line within
/// `eps` of it.
pub fn unit_owner(pt: (f32, f32), board: &str, eps: f32, lookup: &dyn Fn(&str) -> Option<u8>) -> Option<u8> {
    unit_owner_in(pt, &unit_lines(board), eps, lookup)
}

/// Rows of a filled disc of radius `r` the way vanilla draws its partner cursor (0x1403cc0aa..
/// 0x1403cc153): one 1-pixel row per `i` in `-steps..steps`, centred on `i + 0.5`, kept when that
/// is inside the radius. `(row offset, half width)`.
pub fn disc_rows(r: f32, steps: i32) -> Vec<(f32, f32)> {
    (-steps..steps)
        .filter_map(|i| {
            let c = i as f32 + 0.5;
            (c.abs() < r).then(|| (i as f32, (r * r - c * c).sqrt()))
        })
        .collect()
}

/// Vanilla's cursor label: the box behind the name (0x1403cc32d..0x1403cc39e) and where the name
/// is written (0x1403d9b87..0x1403d9bbe), for a cursor at screen pixel `(sx, sy)` and a name
/// `text_w` pixels wide. `((x0, y0, x1, y1), (text x, text y))`.
pub fn label_layout(sx: f32, sy: f32, text_w: f32) -> ((f32, f32, f32, f32), (f32, f32)) {
    ((sx + 10.0, sy + 8.0, sx + 18.0 + text_w, sy + 28.0), (sx + 14.0, sy + 10.0))
}

/// Text colour vanilla writes the name in (0x1403d9b8f: `0x0c 0x0e 0x12`), dark on the colour box.
pub const LABEL_TEXT_RGB: (u8, u8, u8) = (0x0c, 0x0e, 0x12);
/// The dark ring under each cursor (0x1403cc146).
pub const CURSOR_RING_ABGR: u32 = 0xe60f_0d0d;

/// Whether a batched message is due: something changed and the last one went `interval_ms` ago.
pub fn batch_due(changed: bool, last_ms: u64, now_ms: u64, interval_ms: u64) -> bool {
    changed && now_ms.saturating_sub(last_ms) >= interval_ms
}

#[cfg(test)]
mod tests {
    use super::*;

    const ZA: &str = "p zone = 3 11029.544 11491.918 11105.043 11552.317 11135.242 11452.659 1 1 1";
    const HZ: &str = "zone = 4 100.000 200.000 300.000 200.000 300.000 400.000 100.000 400.000 1 1 1";

    fn lookup(l: &str) -> Option<u8> {
        match l {
            ZA => Some(1),
            "p wall = 1 2 3 4" => Some(2),
            "p garrison = 5 6 1" => Some(ORPHAN),
            _ => None,
        }
    }

    #[test]
    fn names() {
        assert_eq!(display_name(0, ""), "Host");
        assert_eq!(display_name(2, "  "), "Player 3");
        assert_eq!(display_name(ORPHAN, ""), "a player who left");
        assert_eq!(display_name(1, "Ryla"), "Ryla");
        assert_eq!(join_names(&[]), "");
        assert_eq!(join_names(&["A".into()]), "A");
        assert_eq!(join_names(&["A".into(), "B".into()]), "A and B");
        assert_eq!(join_names(&["A".into(), "B".into(), "C".into()]), "A, B and C");
    }

    #[test]
    fn hashing_and_digest() {
        // FNV-1a 64 reference values.
        assert_eq!(line_hash(""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(line_hash("a"), 0xaf63_dc4c_8601_ec8c);
        assert_ne!(line_hash(ZA), line_hash(&ZA[2..]));
        let a = vec![(1u64, 1u8), (2, 2)];
        let b = vec![(2u64, 2u8), (1, 1)];
        assert_eq!(owner_map_digest(&a), owner_map_digest(&b));
        assert_ne!(owner_map_digest(&a), owner_map_digest(&[(1, 2), (2, 1)]));
        assert_ne!(owner_map_digest(&a), owner_map_digest(&a[..1]));
    }

    #[test]
    fn colours_pack_like_vanilla() {
        // 0x1403cc260..: r in the low byte, alpha in the high byte.
        assert_eq!(pack_abgr(Rgb::new(0x11, 0x22, 0x33), 0xff), 0xff33_2211);
    }

    #[test]
    fn board_lines_and_owners() {
        assert!(is_board_line(ZA) && is_board_line(HZ) && is_board_line("p wall = 1 2 3 4"));
        assert!(!is_board_line("money = 1153593344") && !is_board_line("item = 0 1"));
        assert!(!is_board_line("p gift = 5") && !is_board_line("no equals here"));
        let old = format!("money = 1\n{ZA}\n{HZ}\np wall = 1 2 3 4\r\n");
        let new = format!("money = 2\n{HZ}\n");
        assert_eq!(removed_board_lines(&old, &new), vec![ZA, "p wall = 1 2 3 4"]);
        assert_eq!(line_owner(HZ, &lookup), Some(HOST));
        assert_eq!(line_owner(ZA, &lookup), Some(1));
        assert_eq!(line_owner("p zone = 9", &lookup), None);
        // Player 2 touched A's zone, the host's zone and its own wall: A and the host, not 2.
        let removed = [ZA, HZ, "p wall = 1 2 3 4", "p zone = unknown"];
        assert_eq!(touched_owners(&removed, 2, &lookup), vec![1, HOST]);
        // Most lines first.
        assert_eq!(touched_owners(&[ZA, HZ, HZ], 2, &lookup), vec![HOST, 1]);
        assert_eq!(touched_owners(&["p garrison = 5 6 1"], 1, &lookup), vec![ORPHAN]);
        assert!(touched_owners(&[], 1, &lookup).is_empty());
    }

    #[test]
    fn zones_match_their_lines() {
        assert_eq!(zone_points(HZ).unwrap().len(), 4);
        assert_eq!(zone_points(ZA).unwrap()[0], (11029.544, 11491.918));
        assert!(zone_points("p wall = 1 2 3 4").is_none());
        // A wall: a 2-point zone line.
        assert_eq!(zone_points("p zone = 2 1 2 3 4 1 1").unwrap(), vec![(1.0, 2.0), (3.0, 4.0)]);
        assert!(zone_points("zone = 1 1 2").is_none());
        assert!(zone_points("zone = 3 1 2 3").is_none());
        let pts = vec![(11029.544, 11491.918), (11105.043, 11552.317), (11135.242, 11452.659)];
        let board = format!("money = 5\n{HZ}\n{ZA}\n");
        assert_eq!(zone_owner(&pts, &board, &lookup), Some(1));
        let host_pts = vec![(100.0, 200.0), (300.0, 200.0), (300.0, 400.0), (100.0, 400.0)];
        assert_eq!(zone_owner(&host_pts, &board, &lookup), Some(HOST));
        // A corner off by more than the rounding: no line.
        let off = vec![(100.2, 200.0), (300.0, 200.0), (300.0, 400.0), (100.0, 400.0)];
        assert_eq!(zone_owner(&off, &board, &lookup), None);
        assert!(!same_polygon(&host_pts, &host_pts[..3], 1.0));
    }

    #[test]
    fn units_match_their_lines() {
        let board = "money = 5\ngarrison = 10.000 20.000 1\np garrison = 30.000 40.000 2\n\
                     p zone = 3 30 40 31 40 30 41 1 1 1\nturret = 30.500 40.200 1";
        let lookup = |l: &str| (l == "p garrison = 30.000 40.000 2").then_some(2);
        assert_eq!(unit_point("p mortar = 1.5 -2.25 1"), Some((1.5, -2.25)));
        assert_eq!(unit_point("money = 5"), None);
        assert_eq!(unit_point("p zone = 3 30 40 31 40 30 41 1 1 1"), None);
        // The nearest line wins (the host's turret is 0.54 away, the guest's garrison 0.1).
        assert_eq!(unit_owner((30.1, 40.0), board, 1.0, &lookup), Some(2));
        assert_eq!(unit_owner((30.5, 40.2), board, 1.0, &lookup), Some(HOST));
        assert_eq!(unit_owner((10.0, 20.0), board, 1.0, &lookup), Some(HOST));
        assert_eq!(unit_owner((100.0, 100.0), board, 1.0, &lookup), None);
        // Parsed once, the same answers.
        let lines = unit_lines(board);
        for pt in [(30.1, 40.0), (30.5, 40.2), (10.0, 20.0), (100.0, 100.0)] {
            assert_eq!(unit_owner_in(pt, &lines, 1.0, &lookup), unit_owner(pt, board, 1.0, &lookup));
        }
    }

    #[test]
    fn cursor_geometry_matches_vanilla() {
        // Outline: radius 7, rows -7..6; colour: radius 5, rows -5..4 (0x1403cc0aa, 0x1403cc2ac).
        let ring = disc_rows(7.0, 7);
        assert_eq!(ring.len(), 14);
        assert_eq!(ring[0].0, -7.0);
        assert!((ring[0].1 - (49.0f32 - 6.5 * 6.5).sqrt()).abs() < 1e-5);
        assert!((ring[7].1 - (49.0f32 - 0.25).sqrt()).abs() < 1e-5);
        assert_eq!(disc_rows(5.0, 5).len(), 10);
        let ((x0, y0, x1, y1), (tx, ty)) = label_layout(100.0, 50.0, 40.0);
        assert_eq!((x0, y0, x1, y1), (110.0, 58.0, 158.0, 78.0));
        assert_eq!((tx, ty), (114.0, 60.0));
    }

    #[test]
    fn stage_state_and_batching() {
        assert!(!is_stage_state(0) && is_stage_state(1) && is_stage_state(2) && !is_stage_state(3));
        assert!([GAME_STATE_NONE, GAME_STATE_EDITOR, GAME_STATE_MENU].iter().all(|&s| !is_stage_state(s)));
        let mut memo = None;
        assert_eq!(carry_split_count(&mut memo, (1, 3111), 3), 3);
        assert_eq!(carry_split_count(&mut memo, (1, 3111), 2), 3);
        assert_eq!(carry_split_count(&mut memo, (2, 3111), 2), 2);
        assert_eq!(carry_split_count(&mut memo, (2, 500), 4), 4);
        // Bug A: the won stage's results (state 2, phase 2) are not planning.
        assert_eq!(money_gate(2, 0, false), MoneyGate::Live);
        assert_eq!(money_gate(1, 0, false), MoneyGate::Live);
        assert_eq!(money_gate(2, 2, false), MoneyGate::StageCleared);
        assert_eq!(money_gate(2, 2, true), MoneyGate::StageCleared);
        assert_eq!(money_gate(2, 1, false), MoneyGate::Wait);
        assert_eq!(money_gate(2, 3, false), MoneyGate::Wait);
        assert_eq!(money_gate(2, 0, true), MoneyGate::Wait);
        for s in [GAME_STATE_NONE, GAME_STATE_EDITOR, GAME_STATE_MENU] {
            assert_eq!(money_gate(s, 0, false), MoneyGate::OutOfStage);
            assert_eq!(money_gate(s, 2, false), MoneyGate::OutOfStage);
        }
        assert!(!batch_due(false, 0, 1000, 66));
        assert!(!batch_due(true, 1000, 1050, 66));
        assert!(batch_due(true, 1000, 1066, 66));
    }
}
