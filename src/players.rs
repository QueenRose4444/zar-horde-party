//! Each co-op player as themselves: names, colours, who built a board line, and the geometry of
//! the cursors the mod draws. Pure logic, no game memory (the game-side code is
//! `hooks::players_ui`), so everything here is unit-tested.
//!
//! All of it is cosmetic: none of it feeds the battle simulation, its commands or its state hash.

use crate::config::Rgb;
use crate::plan::{parked_slot, GROUP, HOST, ORPHAN};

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
        GROUP => "the guests (shared)".to_string(),
        p if parked_slot(p).is_some() => {
            format!("Player {} (away)", u32::from(parked_slot(p).unwrap_or(0)) + 1)
        }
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

/// Digest of an owner map (to send it only when it changed): independent of the order of lines,
/// but not of the order of one line's copies (T-106 review: `[1, 2]` -> `[2, 1]` must re-send).
/// Each `(line, builder, copy number)` is mixed whole (splitmix64) before the sum: XOR-ing the
/// copy number into one bit collided on half of all lines (Gemini review of v0.1.8, finding 8).
/// Host-only (never sent), so the formula can change between versions.
pub fn owner_map_digest(entries: &[(u64, u8)]) -> u64 {
    fn mix(mut z: u64) -> u64 {
        z = z.wrapping_add(0x9e37_79b9_7f4a_7c15);
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    let mut d = entries.len() as u64;
    let mut copy_no: std::collections::HashMap<u64, u64> = std::collections::HashMap::new();
    for (h, p) in entries {
        let k = copy_no.entry(*h).or_insert(0);
        d = d.wrapping_add(mix(mix(mix(*h) ^ u64::from(*p)) ^ *k));
        *k += 1;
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
    let key = key.strip_prefix("p ").or_else(|| key.strip_prefix("g ")).unwrap_or(key);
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

/// Who built a board line, as every machine writes them: a `p ...` line goes to `lookup` (the
/// host's own builds of the stage are `p ` lines too, seen live 2026-12-06); a plain carried line
/// also checks `p <line>` in `lookup` (D-24: a host-upgraded/moved away build or carried guest
/// line may appear without `p ` on `LAST_BOARD` while keyed as `p ...` in the owner book),
/// defaulting to the host when unknown.
pub fn line_owner(line: &str, lookup: &dyn Fn(&str) -> Option<u8>) -> Option<u8> {
    if line.starts_with("p ") {
        lookup(line)
    } else {
        lookup(&format!("p {line}")).or(Some(HOST))
    }
}

/// Host: its own board lines for the `OWNER_MAP` (`(line_hash, HOST)`, sorted): every `p ` board
/// line of `board` that is not a guest's (`guest_lines`, the host's owned list) and not in the
/// owner book already (`book`, sent before these). Guests learn from them that a `p ` line they do
/// not own is the host's and not another guest's still on its way. Plain lines are left out: every
/// machine names them the host's without a lookup (`line_owner`), and a host entry sent after the
/// book must never override a guest's entry for the same line (review T-49 finding 3).
/// Identical lines are counted (T-106): a `p ` line the board holds more times than the book and
/// the owned list gets one host entry per extra copy, after the book's (a host zone snapped onto
/// a guest's zone is the host's, not that guest's).
pub fn host_line_entries(board: &str, guest_lines: &[String], book: &[(u64, u8)]) -> Vec<(u64, u8)> {
    use std::collections::HashMap;
    let mut guests: HashMap<&str, usize> = HashMap::new();
    for l in guest_lines {
        *guests.entry(l.as_str()).or_insert(0) += 1;
    }
    let mut booked: HashMap<u64, usize> = HashMap::new();
    for &(h, _) in book {
        *booked.entry(h).or_insert(0) += 1;
    }
    let mut on_board: HashMap<&str, usize> = HashMap::new();
    for l in board.lines().map(|l| l.trim_end_matches('\r')).filter(|l| l.starts_with("p ") && is_board_line(l)) {
        *on_board.entry(l).or_insert(0) += 1;
    }
    let mut v: Vec<(u64, u8)> = Vec::new();
    for (l, n) in on_board {
        let h = line_hash(l);
        let known = guests.get(l).copied().unwrap_or(0).max(booked.get(&h).copied().unwrap_or(0));
        v.extend(std::iter::repeat_n((h, HOST), n.saturating_sub(known)));
    }
    v.sort_unstable();
    v
}

/// The guest's `owner_map` from `OWNER_MAP` entries: each line's builders in the order sent (one
/// per copy, oldest first, T-106).
pub fn owner_map_from(entries: &[(u64, u8)]) -> std::collections::HashMap<u64, Vec<u8>> {
    let mut m: std::collections::HashMap<u64, Vec<u8>> = std::collections::HashMap::new();
    for &(h, p) in entries {
        m.entry(h).or_default().push(p);
    }
    m
}

/// `line_owner` for copy `k` (0 = the first on the board) of identical lines (T-106).
pub fn line_owner_nth(line: &str, k: usize, lookup: &dyn Fn(&str, usize) -> Option<u8>) -> Option<u8> {
    if line.starts_with("p ") {
        lookup(line, k)
    } else {
        lookup(&format!("p {line}"), k).or(Some(HOST))
    }
}

/// The builder of each of `lines` (board order), counting identical lines (T-106): copy `k` of a
/// line gets `lookup(line, k)`, so of two identical lines each shows its own builder.
pub fn copy_owners(lines: &[&str], lookup: &dyn Fn(&str, usize) -> Option<u8>) -> Vec<Option<u8>> {
    let mut copies = crate::plan::CopyIndex::default();
    lines.iter().map(|l| line_owner_nth(l, copies.next(l), lookup)).collect()
}

/// Corners of one zone: in board coordinates (plus the world origin) and as stored.
pub type ZoneCorners = (Vec<(f32, f32)>, Vec<(f32, f32)>);

/// Pair every zone (`zones`, in the game's zone order; None = unreadable) with its board zone line
/// (`lines`, from `zone_lines`): `(line index, matched by the board-coordinate corners)`. Zones on
/// the same spot are counted (T-106): the k-th zone with a polygon takes the k-th board line with
/// that polygon, so two identical zones get one line each; a zone with no free line left shares
/// the first one, as before.
pub fn pair_zones_with_lines(zones: &[Option<ZoneCorners>], lines: &[(&str, Vec<(f32, f32)>)]) -> Vec<Option<(usize, bool)>> {
    let mut taken = vec![false; lines.len()];
    let pick = |pts: &[(f32, f32)], taken: &[bool]| {
        let mut first = None;
        for (i, (_, z)) in lines.iter().enumerate() {
            if same_polygon(z, pts, 0.05) {
                if !taken[i] {
                    return Some(i);
                }
                first.get_or_insert(i);
            }
        }
        first
    };
    zones
        .iter()
        .map(|z| {
            let (abs, raw) = z.as_ref()?;
            let (i, by_abs) = match pick(abs, &taken) {
                Some(i) => (i, true),
                None => (pick(raw, &taken)?, false),
            };
            taken[i] = true;
            Some((i, by_abs))
        })
        .collect()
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

/// The corners of a zone line (`[p |g ]zone = n x1 y1 .. xn yn flags..`). Walls are 2-point zone
/// lines (`zone = 2 x1 y1 x2 y2 1 1`), so 2 points count too.
pub fn zone_points(line: &str) -> Option<Vec<(f32, f32)>> {
    let (key, rest) = line.split_once(" = ")?;
    if key.strip_prefix("p ").or_else(|| key.strip_prefix("g ")).unwrap_or(key) != "zone" {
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
        if !(x.is_finite() && y.is_finite()) {
            return None;
        }
        pts.push((x, y));
    }
    Some(pts)
}

/// Same corners in the same order, each within `eps` (zone lines carry 3 decimals). Vanilla's
/// own partner check compares corner by corner the same way (0x1402183e0..0x140218455).
pub fn same_polygon(a: &[(f32, f32)], b: &[(f32, f32)], eps: f32) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(p, q)| (p.0 - q.0).abs() <= eps && (p.1 - q.1).abs() <= eps)
}

fn pt_near(a: (f32, f32), b: (f32, f32), eps: f32) -> bool {
    (a.0 - b.0).abs() <= eps && (a.1 - b.1).abs() <= eps
}

/// Same vertices within `eps`, allowing cyclic rotation or reversed winding (and either endpoint
/// order for 2-point standalone walls).
pub fn same_polygon_cyclic(a: &[(f32, f32)], b: &[(f32, f32)], eps: f32) -> bool {
    let n = a.len();
    if n == 0 || n != b.len() {
        return false;
    }
    if n == 2 {
        return (pt_near(a[0], b[0], eps) && pt_near(a[1], b[1], eps))
            || (pt_near(a[0], b[1], eps) && pt_near(a[1], b[0], eps));
    }
    for shift in 0..n {
        if (0..n).all(|i| pt_near(a[i], b[(shift + i) % n], eps)) {
            return true;
        }
        if (0..n).all(|i| pt_near(a[i], b[(shift + n - i) % n], eps)) {
            return true;
        }
    }
    false
}

/// Remove consecutive near-duplicate vertices and collinear intermediate vertices on edges of a
/// closed polygon (`len >= 3`), within tolerance `eps` (T-89: vanilla's wall-close mid-edge snap
/// `sub_1403aa510` inserts 1-2 collinear snap vertices onto an existing zone's edge without
/// changing its polygon footprint).
pub fn strip_collinear_points(pts: &[(f32, f32)], eps: f32) -> Vec<(f32, f32)> {
    if pts.len() < 3 {
        return pts.to_vec();
    }
    let eps64 = f64::from(eps);
    let mut out: Vec<(f32, f32)> = Vec::with_capacity(pts.len());
    for &p in pts {
        if out.last().is_none_or(|&prev| !pt_near(prev, p, eps)) {
            out.push(p);
        }
    }
    while out.len() > 3 && pt_near(out[0], *out.last().unwrap(), eps) {
        out.pop();
    }
    loop {
        let n = out.len();
        if n <= 3 {
            break;
        }
        let mut removed = false;
        for i in 0..n {
            let prev = out[(i + n - 1) % n];
            let curr = out[i];
            let next = out[(i + 1) % n];
            let ux = f64::from(next.0) - f64::from(prev.0);
            let uy = f64::from(next.1) - f64::from(prev.1);
            let len = ux.hypot(uy);
            let is_collinear = if len <= eps64 {
                true
            } else {
                let vx = f64::from(curr.0) - f64::from(prev.0);
                let vy = f64::from(curr.1) - f64::from(prev.1);
                let perp = (vx * uy - vy * ux).abs() / len;
                let t = (vx * ux + vy * uy) / (len * len);
                let margin = eps64 / len;
                perp <= eps64 && t >= -margin && t <= 1.0 + margin
            };
            if is_collinear {
                out.remove(i);
                removed = true;
                break;
            }
        }
        if !removed {
            break;
        }
    }
    out
}

/// True when two zones (or 2-point standalone walls) occupy the same polygon footprint within
/// `eps`, including when vanilla inserted collinear mid-edge snap vertices (`sub_1403aa510`) or
/// changed per-edge wall upgrade tiers (`sub_140398070` / `sub_140144bc0`). An adjacent zone is
/// never the same footprint (T-89).
pub fn same_zone_footprint(a: &[(f32, f32)], b: &[(f32, f32)], eps: f32) -> bool {
    if a.len() == 2 || b.len() == 2 {
        return a.len() == 2 && b.len() == 2 && same_polygon_cyclic(a, b, eps);
    }
    if a.len() < 3 || b.len() < 3 {
        return false;
    }
    if same_polygon_cyclic(a, b, eps) {
        return true;
    }
    let sa = strip_collinear_points(a, eps);
    let sb = strip_collinear_points(b, eps);
    sa.len() >= 3 && same_polygon_cyclic(&sa, &sb, eps)
}

/// Number of corners of `a` that match distinct corners of `b` within `eps`.
pub fn shared_corner_count(a: &[(f32, f32)], b: &[(f32, f32)], eps: f32) -> usize {
    let mut used = vec![false; b.len()];
    let mut count = 0;
    for &pa in a {
        if let Some(j) = b.iter().enumerate().position(|(j, &pb)| !used[j] && pt_near(pa, pb, eps)) {
            used[j] = true;
            count += 1;
        }
    }
    count
}

fn signed_area_f64(pts: &[(f64, f64)]) -> f64 {
    let n = pts.len();
    if n < 3 {
        return 0.0;
    }
    let twice: f64 = (0..n)
        .map(|i| {
            let (x0, y0) = pts[i];
            let (x1, y1) = pts[(i + 1) % n];
            x0 * y1 - x1 * y0
        })
        .sum();
    0.5 * twice
}

/// Unsigned area of a polygon (`0.0` for fewer than 3 vertices).
pub fn polygon_area(pts: &[(f32, f32)]) -> f64 {
    if pts.len() < 3 {
        return 0.0;
    }
    let (ox, oy) = (f64::from(pts[0].0), f64::from(pts[0].1));
    let shifted: Vec<(f64, f64)> = pts.iter().map(|&(x, y)| (f64::from(x) - ox, f64::from(y) - oy)).collect();
    signed_area_f64(&shifted).abs()
}

fn cross2(a: (f64, f64), b: (f64, f64), c: (f64, f64)) -> f64 {
    (b.0 - a.0) * (c.1 - a.1) - (b.1 - a.1) * (c.0 - a.0)
}

fn point_in_ccw_tri(p: (f64, f64), a: (f64, f64), b: (f64, f64), c: (f64, f64)) -> bool {
    const EPS: f64 = -1e-9;
    cross2(a, b, p) >= EPS && cross2(b, c, p) >= EPS && cross2(c, a, p) >= EPS
}

fn dist2(a: (f64, f64), b: (f64, f64)) -> f64 {
    let dx = a.0 - b.0;
    let dy = a.1 - b.1;
    dx * dx + dy * dy
}

/// Decompose a simple polygon (convex or concave) into CCW triangles by ear clipping, shifted by
/// `origin` for numerical stability on large world coordinates.
fn triangulate_simple(pts: &[(f32, f32)], origin: (f64, f64)) -> Vec<[(f64, f64); 3]> {
    let clean = strip_collinear_points(pts, 1e-4);
    if clean.len() < 3 {
        return Vec::new();
    }
    let mut v: Vec<(f64, f64)> = clean
        .iter()
        .map(|&(x, y)| (f64::from(x) - origin.0, f64::from(y) - origin.1))
        .collect();
    let area = signed_area_f64(&v);
    if area.abs() <= 1e-9 {
        return Vec::new();
    }
    if area < 0.0 {
        v.reverse();
    }
    let mut rem: Vec<usize> = (0..v.len()).collect();
    let mut tris = Vec::with_capacity(v.len().saturating_sub(2));
    while rem.len() > 3 {
        let m = rem.len();
        let mut clipped = false;
        for i in 0..m {
            let ip = rem[(i + m - 1) % m];
            let ic = rem[i];
            let inx = rem[(i + 1) % m];
            let (a, b, c) = (v[ip], v[ic], v[inx]);
            if cross2(a, b, c) <= 1e-9 {
                continue;
            }
            let blocked = rem.iter().enumerate().any(|(k, &idx)| {
                if k == i || k == (i + m - 1) % m || k == (i + 1) % m {
                    return false;
                }
                let p = v[idx];
                if dist2(p, a) <= 1e-12 || dist2(p, b) <= 1e-12 || dist2(p, c) <= 1e-12 {
                    return false;
                }
                point_in_ccw_tri(p, a, b, c)
            });
            if !blocked {
                tris.push([a, b, c]);
                rem.remove(i);
                clipped = true;
                break;
            }
        }
        if !clipped {
            // Degenerate or self-intersecting fallback: drop the flattest convex/zero ear so we
            // always terminate without looping.
            if let Some(i) = (0..m).find(|&i| {
                let (a, b, c) = (v[rem[(i + m - 1) % m]], v[rem[i]], v[rem[(i + 1) % m]]);
                cross2(a, b, c) >= -1e-9
            }) {
                let (a, b, c) = (v[rem[(i + m - 1) % m]], v[rem[i]], v[rem[(i + 1) % m]]);
                if cross2(a, b, c) > 1e-9 {
                    tris.push([a, b, c]);
                }
                rem.remove(i);
            } else {
                break;
            }
        }
    }
    if rem.len() == 3 {
        let (a, b, c) = (v[rem[0]], v[rem[1]], v[rem[2]]);
        if cross2(a, b, c) > 1e-9 {
            tris.push([a, b, c]);
        }
    }
    tris
}

fn tri_bbox(t: &[(f64, f64); 3]) -> (f64, f64, f64, f64) {
    let min_x = t[0].0.min(t[1].0).min(t[2].0);
    let max_x = t[0].0.max(t[1].0).max(t[2].0);
    let min_y = t[0].1.min(t[1].1).min(t[2].1);
    let max_y = t[0].1.max(t[1].1).max(t[2].1);
    (min_x, max_x, min_y, max_y)
}

/// Exact intersection area of two CCW triangles via Sutherland-Hodgman half-plane clipping.
fn triangle_intersection_area(t1: &[(f64, f64); 3], t2: &[(f64, f64); 3]) -> f64 {
    let (a0, a1, a2, a3) = tri_bbox(t1);
    let (b0, b1, b2, b3) = tri_bbox(t2);
    if a1 <= b0 || b1 <= a0 || a3 <= b2 || b3 <= a2 {
        return 0.0;
    }
    let mut poly: Vec<(f64, f64)> = t1.to_vec();
    let mut next: Vec<(f64, f64)> = Vec::with_capacity(8);
    for edge in 0..3 {
        let e0 = t2[edge];
        let e1 = t2[(edge + 1) % 3];
        next.clear();
        let n = poly.len();
        if n < 3 {
            return 0.0;
        }
        for i in 0..n {
            let s = poly[i];
            let e = poly[(i + 1) % n];
            let sv = cross2(e0, e1, s);
            let ev = cross2(e0, e1, e);
            let s_in = sv >= 0.0;
            let e_in = ev >= 0.0;
            let inter = || {
                let denom = sv - ev;
                let t = if denom.abs() > 0.0 { (sv / denom).clamp(0.0, 1.0) } else { 0.0 };
                (s.0 + t * (e.0 - s.0), s.1 + t * (e.1 - s.1))
            };
            if e_in {
                if !s_in {
                    next.push(inter());
                }
                next.push(e);
            } else if s_in {
                next.push(inter());
            }
        }
        std::mem::swap(&mut poly, &mut next);
    }
    if poly.len() < 3 {
        0.0
    } else {
        signed_area_f64(&poly).abs()
    }
}

/// Exact interior intersection area of two simple polygons (convex or concave). Two adjacent
/// polygons touching only along a shared edge or corner have intersection area `0.0` (T-89).
pub fn polygon_intersection_area(a: &[(f32, f32)], b: &[(f32, f32)]) -> f64 {
    if a.len() < 3 || b.len() < 3 {
        return 0.0;
    }
    let bbox = |pts: &[(f32, f32)]| {
        let (mut min_x, mut max_x) = (f64::INFINITY, f64::NEG_INFINITY);
        let (mut min_y, mut max_y) = (f64::INFINITY, f64::NEG_INFINITY);
        for &(x, y) in pts {
            let (xf, yf) = (f64::from(x), f64::from(y));
            min_x = min_x.min(xf);
            max_x = max_x.max(xf);
            min_y = min_y.min(yf);
            max_y = max_y.max(yf);
        }
        (min_x, max_x, min_y, max_y)
    };
    let (ax0, ax1, ay0, ay1) = bbox(a);
    let (bx0, bx1, by0, by1) = bbox(b);
    if ax1 <= bx0 || bx1 <= ax0 || ay1 <= by0 || by1 <= ay0 {
        return 0.0;
    }
    let origin = (f64::from(a[0].0), f64::from(a[0].1));
    let tris_a = triangulate_simple(a, origin);
    if tris_a.is_empty() {
        return 0.0;
    }
    let tris_b = triangulate_simple(b, origin);
    if tris_b.is_empty() {
        return 0.0;
    }
    let mut total = 0.0;
    for ta in &tris_a {
        for tb in &tris_b {
            total += triangle_intersection_area(ta, tb);
        }
    }
    total
}

/// The board's zone lines with their corners (`zone_points`), parsed once for many lookups.
pub fn zone_lines(board: &str) -> Vec<(&str, Vec<(f32, f32)>)> {
    board
        .lines()
        .map(|l| l.trim_end_matches('\r'))
        .filter_map(|l| zone_points(l).map(|z| (l, z)))
        .collect()
}

/// The matching board zone line and its builder over lines from `zone_lines`.
pub fn zone_line_and_owner_in<'a>(
    pts: &[(f32, f32)],
    lines: &[(&'a str, Vec<(f32, f32)>)],
    lookup: &dyn Fn(&str) -> Option<u8>,
) -> Option<(&'a str, u8)> {
    let (l, _) = lines.iter().find(|(_, z)| same_polygon(z, pts, 0.05))?;
    Some((*l, line_owner(l, lookup)?))
}

/// `zone_owner` over lines from `zone_lines`.
pub fn zone_owner_in(pts: &[(f32, f32)], lines: &[(&str, Vec<(f32, f32)>)], lookup: &dyn Fn(&str) -> Option<u8>) -> Option<u8> {
    zone_line_and_owner_in(pts, lines, lookup).map(|(_, o)| o)
}

/// The board line of a zone whose corners are `pts` (in board coordinates), and its builder.
pub fn zone_owner(pts: &[(f32, f32)], board: &str, lookup: &dyn Fn(&str) -> Option<u8>) -> Option<u8> {
    zone_owner_in(pts, &zone_lines(board), lookup)
}

/// Where a unit's line puts it (`[p |g ]<kind> = x y ...`, any build but a zone): its first two
/// numbers, in board coordinates.
pub fn unit_point(line: &str) -> Option<(f32, f32)> {
    let (key, rest) = line.split_once(" = ")?;
    if key.strip_prefix("p ").or_else(|| key.strip_prefix("g ")).unwrap_or(key) == "zone" || !is_board_line(line) {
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

/// Gap between name boxes moved apart by `label_layouts`.
pub const LABEL_GAP: f32 = 2.0;

/// `label_layout` for several cursors `(sx, sy, text_w)` at once, in that order: a box that would
/// overlap one placed before it moves down below that one (vanilla shows a single partner, so two
/// players' cursors close together wrote their names over each other). The disc stays on the
/// cursor; only the name box and its text move.
pub fn label_layouts(cursors: &[(f32, f32, f32)]) -> Vec<((f32, f32, f32, f32), (f32, f32))> {
    let mut placed: Vec<((f32, f32, f32, f32), (f32, f32))> = Vec::with_capacity(cursors.len());
    for &(sx, sy, w) in cursors {
        let ((x0, mut y0, x1, mut y1), (tx, mut ty)) = label_layout(sx, sy, w);
        // Each move goes below a box placed earlier, so at most one move per earlier box.
        for _ in 0..=placed.len() {
            let Some(&((_, _, _, by1), _)) =
                placed.iter().find(|((bx0, by0, bx1, by1), _)| x0 < *bx1 && *bx0 < x1 && y0 < *by1 && *by0 < y1)
            else {
                break;
            };
            let dy = by1 + LABEL_GAP - y0;
            y0 += dy;
            y1 += dy;
            ty += dy;
        }
        placed.push(((x0, y0, x1, y1), (tx, ty)));
    }
    placed
}

/// Text colour vanilla writes the name in (0x1403d9b8f: `0x0c 0x0e 0x12`), dark on the colour box.
pub const LABEL_TEXT_RGB: (u8, u8, u8) = (0x0c, 0x0e, 0x12);
/// The dark ring under each cursor (0x1403cc146).
pub const CURSOR_RING_ABGR: u32 = 0xe60f_0d0d;

/// Whether a batched message is due: something changed and the last one went `interval_ms` ago.
pub fn batch_due(changed: bool, last_ms: u64, now_ms: u64, interval_ms: u64) -> bool {
    changed && now_ms.saturating_sub(last_ms) >= interval_ms
}

// ---------------------------------------------------------------- colours shown to everyone

/// The colour each player shows as, from the colour each one wants, given in priority order (the
/// host first, then the guests in the order they joined): the first to want a colour keeps it; a
/// later player who wants a colour already shown gets the next palette colour after it that is
/// free, preferring one nobody else wants either. Only the host runs this and sends the result
/// to everyone, so every screen agrees; nobody's own saved pick is changed.
pub fn resolve_colors(wanted: &[(u8, Rgb)]) -> Vec<(u8, Rgb)> {
    use crate::config::PALETTE;
    let mut shown: Vec<(u8, Rgb)> = Vec::with_capacity(wanted.len());
    for (i, &(pid, want)) in wanted.iter().enumerate() {
        let taken = |c: Rgb, shown: &[(u8, Rgb)]| shown.iter().any(|&(_, s)| s == c);
        if !taken(want, &shown) {
            shown.push((pid, want));
            continue;
        }
        let others_want = |c: Rgb| wanted.iter().enumerate().any(|(j, &(_, w))| j != i && w == c);
        let start = PALETTE.iter().position(|p| p.2 == want).map_or(0, |k| k + 1);
        let order = (0..PALETTE.len()).map(|k| PALETTE[(start + k) % PALETTE.len()].2);
        let pick = order
            .clone()
            .find(|&c| !taken(c, &shown) && !others_want(c))
            .or_else(|| order.clone().find(|&c| !taken(c, &shown)))
            // More players than palette colours cannot happen (8 < 12); keep the wish then.
            .unwrap_or(want);
        shown.push((pid, pick));
    }
    shown
}

/// The name a colour goes by on the Mods page (`BLUE`), or `R,G,B` for a custom slot colour.
pub fn colour_label(c: Rgb) -> String {
    crate::config::PALETTE
        .iter()
        .find(|p| p.2 == c)
        .map_or_else(|| format!("{},{},{}", c.r, c.g, c.b), |p| p.1.to_string())
}

/// The short note for a player whose own pick is shown as another colour because `holder` (a
/// name) shows it already. None when the pick is what everyone sees.
pub fn colour_clash_note(pick: Rgb, shown: Rgb, holder: Option<&str>) -> Option<String> {
    if pick == shown {
        return None;
    }
    let pick_name = colour_label(pick);
    let shown_name = colour_label(shown);
    Some(match holder {
        Some(h) => format!("{pick_name} is {}'s: you show as {shown_name}.", short_name(h, 16)),
        None => format!("{pick_name} is taken: you show as {shown_name}."),
    })
}

/// `name` cut to `max` characters (the last two `..`) for texts that must fit one line.
pub fn short_name(name: &str, max: usize) -> String {
    if name.chars().count() <= max {
        return name.to_string();
    }
    let keep: String = name.chars().take(max.saturating_sub(2)).collect();
    format!("{keep}..")
}

// ---------------------------------------------------------------- short texts

/// The main menu's co-op button shows `{name}  CONNECTED` with the name cut to 16 bytes
/// (0x14035f2b6), so the roster label ("A, B (3P)") lost its end and pushed the button wide, over
/// QUIT in a small window. With three or more players it says how many ("3P  CONNECTED", no
/// wider than vanilla's 2-player button); None keeps the name (one other player).
pub fn menu_roster_label(players: usize) -> Option<String> {
    (players >= 3).then(|| format!("{players}P"))
}

/// The host's notice for a player whose game has no More Players. Short enough for the status
/// line of a narrow (944 px) window: at most 54 characters.
pub fn no_mod_notice(who: &str) -> String {
    format!("CO-OP: {} has no More Players: 2P game.", short_name(who.trim(), 12))
}

/// The host's notice for a player refused for having no More Players in a 3+ player game (same
/// 54-character limit).
pub fn refused_no_mod_notice(who: &str) -> String {
    format!("CO-OP: {} can't join: no More Players mod.", short_name(who.trim(), 12))
}

/// B-DUP: the notice for a player whose new build was an exact copy of `who`'s `line` (vanilla
/// snapped it onto theirs) and was undone. At most 54 characters, like the notices above.
pub fn duplicate_notice(who: &str, line: &str) -> String {
    let what = match line.split_once(" = ").map(|(k, _)| k.strip_prefix("p ").or_else(|| k.strip_prefix("g ")).unwrap_or(k)) {
        Some("zone") if zone_points(line).is_some_and(|p| p.len() == 2) => "wall",
        Some("zone") => "zone",
        Some("garrison") => "garrison",
        _ => "build",
    };
    format!("CO-OP: {}'s {what} is already there", short_name(who.trim(), 19))
}

/// How long a guest holds a notice back for a refusing Plan (`notices_to_show`) at most. Vanilla
/// applies a waiting Plan within 3 s even with this guest's own edits still unanswered
/// (3.0 at 0x14066c38c, compared at 0x14039943f).
pub const NOTICE_HOLD_MAX_MS: u64 = 5_000;

/// Guest (B-DUP finding 3): the notices to show now, in order. `pending` = the notices queued since
/// the last poll; `held` = notices held back earlier, with when. While a Plan that refused one of
/// this guest's edits waits to be applied (`plan_waiting`, `plan_refused`: `rva::COOP_EDITS_PENDING`,
/// `rva::COOP_PLAN_REFUSED`), new notices are held: vanilla writes "coop.flash.plan_refused" when it
/// applies that Plan, over anything shown before it (the host's B-DUP notice comes with the Plan
/// that carries the refusal, live 2026-12-07). Held notices are shown once no such Plan waits, so
/// after vanilla's line, or after `NOTICE_HOLD_MAX_MS`.
pub fn notices_to_show(pending: Vec<String>, held: &mut Vec<(String, u64)>, plan_waiting: bool, plan_refused: bool, now: u64) -> Vec<String> {
    let hold = plan_waiting && plan_refused;
    let mut show = Vec::new();
    let mut keep = Vec::new();
    for (t, at) in held.drain(..) {
        if !hold || now.saturating_sub(at) >= NOTICE_HOLD_MAX_MS {
            show.push(t);
        } else {
            keep.push((t, at));
        }
    }
    *held = keep;
    if hold {
        held.extend(pending.into_iter().map(|t| (t, now)));
    } else {
        show.extend(pending);
    }
    show
}

/// Notice sent to a joiner refused because the lobby is already at `max_players` (T-73).
pub fn lobby_full_notice(occupied: usize, max_players: usize) -> String {
    format!("Lobby is full ({occupied}/{max_players})")
}

// ---------------------------------------------------------------- pings

/// Vanilla's pings (`rva::PING_RING`): 8 entries of 16 bytes, `+0` position `[2]f32`, `+8` age
/// (seconds), `+0xc` side (1 = the host's), `+0xd..+0x10` written as zero by both writers
/// (0x140078041, 0x14033ec0b) and read by nobody; the expiry and the full-ring replacement copy
/// the dword at `+0xc` whole (0x14000f1ea, 0x140078005), so a byte stored at `+0xd` moves with
/// its ping. The mod stores the sender there as `player id + 1` (0 = not known: vanilla colours).
pub const PING_STRIDE: usize = 16;
pub const PING_SLOTS: usize = 8;
pub const PING_SENDER_AT: usize = 0xd;

/// The byte stored for a ping sent by player `pid`.
pub fn ping_sender_byte(pid: u8) -> u8 {
    pid.saturating_add(1)
}

/// The ping a sender was just recorded into: vanilla writes a new ping at `[count - 1]` with age 0
/// (after making room when the ring is full). None when there is no such fresh, unmarked ping
/// (vanilla refused the ping: not planning, an overlay up, an off-map position).
pub fn fresh_ping_index(count: i64, entry: impl Fn(usize) -> (f32, u8)) -> Option<usize> {
    let n = usize::try_from(count).ok().filter(|&n| (1..=PING_SLOTS).contains(&n))?;
    let (age, sender) = entry(n - 1);
    (age == 0.0 && sender == 0).then_some(n - 1)
}

// ---------------------------------------------------------------- the Owners view

/// The owner colour as vanilla packs it into the building style (`r | g << 8 | b << 16`), with the
/// alpha byte of vanilla's own packed value.
pub fn repack_keep_alpha(c: Rgb, vanilla: u32) -> u32 {
    (vanilla & 0xff00_0000) | pack_abgr(c, 0) & 0x00ff_ffff
}

/// The Ownership View legend's roster label ("Ryla, Alex (3P)", `protocol::format_roster_display`)
/// as runs of text: each other player's name in their colour, the commas and the count in `text`.
/// `others` are the other players in roster order. None when the runs would not spell `label`
/// exactly (the label is then drawn as vanilla draws it).
pub fn legend_runs(label: &str, others: &[(String, Rgb)], total: usize, text: Rgb) -> Option<Vec<(String, Rgb)>> {
    if others.len() < 2 {
        return None;
    }
    let mut runs = Vec::with_capacity(others.len() * 2 + 1);
    // The names as the label spells them (cut alike when they are long).
    let names: Vec<&str> = others.iter().map(|(n, _)| n.as_str()).collect();
    for (i, (name, (_, colour))) in crate::protocol::roster_names(&names).into_iter().zip(others).enumerate() {
        if i > 0 {
            runs.push((", ".to_string(), text));
        }
        runs.push((name, *colour));
    }
    runs.push((format!(" ({total}P)"), text));
    let spelled: String = runs.iter().map(|(s, _)| s.as_str()).collect();
    (spelled == label).then_some(runs)
}

/// The legend's partner swatch `x0..x1` cut into `n` side-by-side stripes on whole pixels (one per
/// other player), left to right.
pub fn swatch_stripes(x0: f32, x1: f32, n: usize) -> Vec<(f32, f32)> {
    if n == 0 || x1 <= x0 {
        return Vec::new();
    }
    let at = |i: usize| (x0 + (x1 - x0) * i as f32 / n as f32).round();
    (0..n).map(|i| (if i == 0 { x0 } else { at(i) }, if i + 1 == n { x1 } else { at(i + 1) })).collect()
}

/// After a building restyle that left a marked building's builder unknown (on a guest the host's
/// owner map can arrive a moment after the board), ask vanilla for a fresh restyle after these
/// waits, one after the other; then stop until the next change.
pub const RESTYLE_WAITS_MS: [u64; 3] = [400, 1200, 3000];

/// Whether the next asked-for restyle is due: `since_ms` is when the last one (or the restyle
/// that found the unknown builder) ran, `tries` how many were asked for since the board changed.
pub fn restyle_due(since_ms: u64, now_ms: u64, tries: usize) -> bool {
    since_ms != 0 && RESTYLE_WAITS_MS.get(tries).is_some_and(|&w| now_ms.saturating_sub(since_ms) >= w)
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
        assert_eq!(display_name(crate::plan::parked_owner(3), ""), "Player 4 (away)");
        assert_eq!(display_name(GROUP, ""), "the guests (shared)");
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
    fn review3_digest_sees_every_copy_order_swap() {
        // Gemini review v0.1.8 finding 8: `[1, 2]` -> `[2, 1]` on one line collided whenever bit 48
        // of both copies' terms was equal (about half of all lines).
        for i in 0..64 {
            let h = line_hash(&format!("p zone = 2 {i}.5 1.5 2.5 2.5"));
            for (p, q) in [(1u8, 2u8), (1, 3), (2, 5), (0, 7)] {
                assert_ne!(owner_map_digest(&[(h, p), (h, q)]), owner_map_digest(&[(h, q), (h, p)]), "line {i}, {p}/{q}");
            }
        }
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
        assert_eq!(line_owner(&ZA[2..], &lookup), Some(1)); // plain carried line keyed under `p ...`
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

    fn pal(name: &str) -> Rgb {
        crate::config::PALETTE.iter().find(|p| p.0 == name).unwrap().2
    }

    #[test]
    fn colours_resolve_first_come_first_kept() {
        // No clash: everyone keeps their own.
        let w = vec![(0, pal("blue")), (1, pal("orange")), (2, pal("green"))];
        assert_eq!(resolve_colors(&w), w);
        // P2 (joined later) wants the host's blue: it gets the next free one after blue that
        // nobody else wants (orange is P1's wish, green P3's): purple.
        let w = vec![(0, pal("blue")), (1, pal("orange")), (3, pal("blue")), (2, pal("green"))];
        let r = resolve_colors(&w);
        assert_eq!(r, vec![(0, pal("blue")), (1, pal("orange")), (3, pal("purple")), (2, pal("green"))]);
        // The seen case: P3 picked purple while P4 kept its slot's purple. P3 joined first, so
        // P4 moves on (to gold: the next palette colour after purple).
        let w = vec![(0, pal("blue")), (1, pal("orange")), (2, pal("purple")), (3, pal("purple"))];
        assert_eq!(resolve_colors(&w)[3], (3, pal("gold")));
        // Everyone wants the same colour: all distinct, the first keeps it.
        let w: Vec<(u8, Rgb)> = (0..8).map(|p| (p, pal("red"))).collect();
        let r = resolve_colors(&w);
        assert_eq!(r[0].1, pal("red"));
        for (i, a) in r.iter().enumerate() {
            assert!(r[i + 1..].iter().all(|b| b.1 != a.1), "{r:?}");
        }
        // Deterministic: the same input gives the same table.
        assert_eq!(resolve_colors(&w), r);
        // A custom slot colour (not in the palette) that clashes starts at the palette's start.
        let custom = Rgb::new(1, 2, 3);
        let w = vec![(0, custom), (1, custom)];
        assert_eq!(resolve_colors(&w), vec![(0, custom), (1, pal("blue"))]);
    }

    #[test]
    fn colour_notes_and_labels() {
        assert_eq!(colour_label(pal("purple")), "PURPLE");
        assert_eq!(colour_label(Rgb::new(1, 2, 3)), "1,2,3");
        assert_eq!(colour_clash_note(pal("red"), pal("red"), Some("A")), None);
        assert_eq!(
            colour_clash_note(pal("purple"), pal("gold"), Some("Player 4")).as_deref(),
            Some("PURPLE is Player 4's: you show as GOLD.")
        );
        assert_eq!(colour_clash_note(pal("red"), pal("lime"), None).as_deref(), Some("RED is taken: you show as LIME."));
        // A long name is cut so the note stays one line on the Mods page (49 characters).
        let n = colour_clash_note(pal("purple"), pal("brown"), Some("An extremely long Steam name here")).unwrap();
        assert!(n.chars().count() <= 49, "{n}");
        assert_eq!(short_name("Ryla", 4), "Ryla");
        assert_eq!(short_name("Alexander", 6), "Alex..");
    }

    #[test]
    fn short_texts_fit() {
        assert_eq!(menu_roster_label(2), None);
        assert_eq!(menu_roster_label(3).as_deref(), Some("3P"));
        // Vanilla cuts the button's name at 16 bytes; "8P" is shorter than most names.
        assert!(menu_roster_label(8).unwrap().len() <= 3);
        assert_eq!(no_mod_notice("Player 2"), "CO-OP: Player 2 has no More Players: 2P game.");
        // 944 px at about 15.7 px a character from x = 32: 54 characters at most.
        assert!(no_mod_notice("A very long Steam persona name").chars().count() <= 54);
        // B-DUP notices name the kind of build.
        let zone = "p zone = 4 1 1 2 1 2 2 1 2 1 1 1 1";
        assert_eq!(duplicate_notice("ZAR-P2", zone), "CO-OP: ZAR-P2's zone is already there");
        assert_eq!(duplicate_notice("ZAR-P4 (away)", "zone = 2 1 1 2 1"), "CO-OP: ZAR-P4 (away)'s wall is already there");
        assert_eq!(duplicate_notice("Ryla", "g garrison = 1 2 3"), "CO-OP: Ryla's garrison is already there");
        assert!(duplicate_notice("A very long Steam persona name", "p garrison = 1 2 3").chars().count() <= 54);
        // B-DUP finding 3: a notice that comes with a refusing Plan shows after vanilla applied it.
        let n = |s: &str| vec![s.to_string()];
        let mut held = Vec::new();
        assert_eq!(notices_to_show(n("a"), &mut held, false, false, 100), n("a"), "no Plan waits: shown at once");
        assert_eq!(notices_to_show(n("a"), &mut held, true, false, 100), n("a"), "a Plan that refused nothing");
        assert!(notices_to_show(n("dup"), &mut held, true, true, 100).is_empty());
        assert_eq!(held.len(), 1);
        assert!(notices_to_show(Vec::new(), &mut held, true, true, 2_000).is_empty(), "still waiting");
        assert_eq!(notices_to_show(n("b"), &mut held, false, true, 2_100), vec!["dup".to_string(), "b".to_string()]);
        assert!(held.is_empty());
        // A Plan that never gets applied does not hold a notice for ever.
        assert!(notices_to_show(n("late"), &mut held, true, true, 10_000).is_empty());
        assert_eq!(notices_to_show(Vec::new(), &mut held, true, true, 10_000 + NOTICE_HOLD_MAX_MS), n("late"));
        assert!(refused_no_mod_notice("A very long Steam persona name").chars().count() <= 54);
        assert_eq!(refused_no_mod_notice("Ryla"), "CO-OP: Ryla can't join: no More Players mod.");
        assert_eq!(lobby_full_notice(4, 4), "Lobby is full (4/4)");
        assert_eq!(lobby_full_notice(8, 8), "Lobby is full (8/8)");
        assert!(lobby_full_notice(8, 8).chars().count() <= 54);
    }

    #[test]
    fn pings_record_their_sender() {
        assert_eq!(ping_sender_byte(0), 1);
        assert_eq!(ping_sender_byte(7), 8);
        assert_eq!(PING_STRIDE * PING_SLOTS, 0x80);
        // The fresh ping is the last one, age 0, not marked yet.
        let ring = [(1.5f32, 2u8), (0.0, 0)];
        assert_eq!(fresh_ping_index(2, |i| ring[i]), Some(1));
        // Already marked, aged, or no pings: nothing to mark.
        let marked = [(0.0f32, 3u8)];
        assert_eq!(fresh_ping_index(1, |i| marked[i]), None);
        let aged = [(0.2f32, 0u8)];
        assert_eq!(fresh_ping_index(1, |i| aged[i]), None);
        assert_eq!(fresh_ping_index(0, |_| (0.0, 0)), None);
        assert_eq!(fresh_ping_index(9, |_| (0.0, 0)), None);
    }

    #[test]
    fn owner_colour_repacks_like_vanilla() {
        assert_eq!(repack_keep_alpha(Rgb::new(0x11, 0x22, 0x33), 0x80aa_bbcc), 0x8033_2211);
    }

    #[test]
    fn legend_names_in_their_colours() {
        let (o, g, t) = (Rgb::new(255, 140, 40), Rgb::new(80, 220, 120), Rgb::new(0xdc, 0xdc, 0xe2));
        let others = vec![("Player 2".to_string(), o), ("Player 3".to_string(), g)];
        let runs = legend_runs("Player 2, Player 3 (3P)", &others, 3, t).unwrap();
        let want: Vec<(String, Rgb)> = vec![
            ("Player 2".into(), o),
            (", ".into(), t),
            ("Player 3".into(), g),
            (" (3P)".into(), t),
        ];
        assert_eq!(runs, want);
        // The label as it is now must be spelled exactly, else vanilla draws it.
        assert_eq!(legend_runs("Player 2, Player 3 (4P)", &others, 3, t), None);
        assert_eq!(legend_runs("Player 2, Ryla (3P)", &others, 3, t), None);
        // One other player: vanilla's label (the name alone) and colours are right already.
        assert_eq!(legend_runs("Player 2", &others[..1], 2, t), None);
    }

    #[test]
    fn host_lines_for_the_owner_map() {
        let board = "money = 5\nitem = 0 0\np garrison = 1.000 2.000 1\r\np garrison = 3.000 4.000 1\nzone = 3 0 0 1 0 0 1 1 1 1\np wall = 9 9 8 8\n";
        let guest = vec!["p garrison = 3.000 4.000 1".to_string()];
        // Only `p ` lines: the plain zone line is the host's on every machine without an entry.
        let v = host_line_entries(board, &guest, &[]);
        let mut want = vec![(line_hash("p garrison = 1.000 2.000 1"), HOST), (line_hash("p wall = 9 9 8 8"), HOST)];
        want.sort_unstable();
        assert_eq!(v, want);
        // A line the owner book has already (a guest's, missing from the owned list for a moment)
        // is not sent again as the host's.
        let book = [(line_hash("p wall = 9 9 8 8"), 2u8)];
        assert_eq!(host_line_entries(board, &guest, &book), vec![(line_hash("p garrison = 1.000 2.000 1"), HOST)]);
        assert!(host_line_entries("", &guest, &[]).is_empty());
    }

    #[test]
    fn cursor_labels_do_not_overlap() {
        // Apart: vanilla's layout each.
        let far = label_layouts(&[(100.0, 100.0, 80.0), (400.0, 300.0, 80.0)]);
        assert_eq!(far[0], label_layout(100.0, 100.0, 80.0));
        assert_eq!(far[1], label_layout(400.0, 300.0, 80.0));
        // Three cursors on almost the same spot: the boxes stack down, 2 apart, texts with them.
        let v = label_layouts(&[(500.0, 300.0, 80.0), (505.0, 304.0, 80.0), (498.0, 298.0, 60.0)]);
        assert_eq!(v[0], label_layout(500.0, 300.0, 80.0));
        let ((_, y0, _, y1), (_, ty)) = v[1];
        assert_eq!((y0, y1), (330.0, 350.0));
        assert_eq!(ty - y0, 2.0);
        let ((_, y0, _, _), _) = v[2];
        assert_eq!(y0, 352.0);
        for i in 0..v.len() {
            for j in 0..i {
                let ((a0, b0, a1, b1), _) = v[i];
                let ((c0, d0, c1, d1), _) = v[j];
                assert!(!(a0 < c1 && c0 < a1 && b0 < d1 && d0 < b1), "boxes {i} and {j} overlap");
            }
        }
    }

    #[test]
    fn swatch_stripes_cover_the_swatch() {
        assert_eq!(swatch_stripes(100.0, 110.0, 2), vec![(100.0, 105.0), (105.0, 110.0)]);
        let s = swatch_stripes(100.5, 110.5, 3);
        assert_eq!(s.len(), 3);
        assert_eq!(s[0].0, 100.5);
        assert_eq!(s[2].1, 110.5);
        assert!(s.windows(2).all(|w| w[0].1 == w[1].0 && w[0].0 < w[0].1));
        assert!(swatch_stripes(100.0, 110.0, 0).is_empty());
        assert!(swatch_stripes(110.0, 100.0, 2).is_empty());
    }

    #[test]
    fn restyles_are_asked_for_a_few_times() {
        assert!(!restyle_due(0, 10_000, 0), "nothing unknown");
        assert!(!restyle_due(1_000, 1_399, 0));
        assert!(restyle_due(1_000, 1_400, 0));
        assert!(!restyle_due(1_000, 2_100, 1));
        assert!(restyle_due(1_000, 2_200, 1));
        assert!(restyle_due(1_000, 4_000, 2));
        assert!(!restyle_due(1_000, 1_000_000, RESTYLE_WAITS_MS.len()), "then it stops");
    }

    #[test]
    fn t89_zone_footprint_and_polygon_intersection_geometry() {
        // Realistic Miami world coordinates (~12400, 10600): 100x80 rectangle.
        let rect = [
            (12400.0f32, 10600.0),
            (12500.0, 10600.0),
            (12500.0, 10680.0),
            (12400.0, 10680.0),
        ];
        // Same footprint rotated, reversed, and with <= 0.04 rounding jitter.
        let rotated_jitter = [
            (12500.03f32, 10680.0),
            (12500.0, 10599.98),
            (12400.0, 10600.02),
            (12399.99, 10680.01),
        ];
        assert!(same_zone_footprint(&rect, &rotated_jitter, 0.05));
        assert!((polygon_area(&rect) - 8000.0).abs() < 1e-3);
        assert!((polygon_intersection_area(&rect, &rect) - 8000.0).abs() < 1e-2);

        // Vanilla wall-close mid-edge snap (`sub_1403aa510`) inserts 1-2 collinear points along the
        // right edge (x = 12500.0): same polygon footprint!
        let snapped = [
            (12400.0f32, 10600.0),
            (12500.0, 10600.0),
            (12500.0, 10620.0),
            (12500.0, 10660.0),
            (12500.0, 10680.0),
            (12400.0, 10680.0),
        ];
        assert_eq!(strip_collinear_points(&snapped, 0.05).len(), 4);
        assert!(same_zone_footprint(&rect, &snapped, 0.05));
        assert!((polygon_intersection_area(&rect, &snapped) - 8000.0).abs() < 1e-2);

        // Adjacent rectangle sharing the entire right edge x = 12500.0: NOT same footprint, 0 overlap.
        let adj_rect = [
            (12500.0f32, 10600.0),
            (12600.0, 10600.0),
            (12600.0, 10680.0),
            (12500.0, 10680.0),
        ];
        assert!(!same_zone_footprint(&rect, &adj_rect, 0.05));
        assert_eq!(shared_corner_count(&rect, &adj_rect, 0.05), 2);
        assert!(polygon_intersection_area(&rect, &adj_rect) <= 1e-6);

        // Two adjacent triangles sharing a diagonal hypotenuse (100% identical AABBs!): 0 overlap.
        let tri_a = [(12400.0f32, 10600.0), (12500.0, 10600.0), (12500.0, 10700.0)];
        let tri_b = [(12400.0f32, 10600.0), (12500.0, 10700.0), (12400.0, 10700.0)];
        assert!((polygon_area(&tri_a) - 5000.0).abs() < 1e-3);
        assert!((polygon_area(&tri_b) - 5000.0).abs() < 1e-3);
        assert!(polygon_intersection_area(&tri_a, &tri_b) <= 1e-6);

        // Concave U-shape with an adjacent square tucked tightly inside its notch (sharing 3 edges
        // and 4 corners!): ear clipping must give exact U-area and 0 interior overlap.
        let u_shape = [
            (0.0f32, 0.0),
            (100.0, 0.0),
            (100.0, 100.0),
            (70.0, 100.0),
            (70.0, 30.0),
            (30.0, 30.0),
            (30.0, 100.0),
            (0.0, 100.0),
        ];
        let notch_square = [(30.0f32, 30.0), (70.0, 30.0), (70.0, 100.0), (30.0, 100.0)];
        assert!((polygon_area(&u_shape) - 7200.0).abs() < 1e-3);
        assert!((polygon_area(&notch_square) - 2800.0).abs() < 1e-3);
        assert_eq!(shared_corner_count(&u_shape, &notch_square, 0.05), 4);
        assert!(polygon_intersection_area(&u_shape, &notch_square) <= 1e-6);

        // Split halves of `rect` at x = 12450.0: each half overlaps `rect` by 4000, halves overlap 0.
        let left_half = [
            (12400.0f32, 10600.0),
            (12450.0, 10600.0),
            (12450.0, 10680.0),
            (12400.0, 10680.0),
        ];
        let right_half = [
            (12450.0f32, 10600.0),
            (12500.0, 10600.0),
            (12500.0, 10680.0),
            (12450.0, 10680.0),
        ];
        assert!((polygon_intersection_area(&rect, &left_half) - 4000.0).abs() < 1e-2);
        assert!((polygon_intersection_area(&rect, &right_half) - 4000.0).abs() < 1e-2);
        assert!(polygon_intersection_area(&left_half, &right_half) <= 1e-6);

        // Standalone 2-point walls match only another 2-point wall with the same endpoints.
        let w1 = [(12400.0f32, 10600.0), (12500.0, 10600.0)];
        let w1_rev = [(12500.0f32, 10600.0), (12400.0, 10600.0)];
        assert!(same_zone_footprint(&w1, &w1_rev, 0.05));
        assert!(!same_zone_footprint(&w1, &rect, 0.05));
    }

    #[test]
    fn t106_identical_zones_each_show_their_own_builder() {
        // The host's zone snapped exactly onto P4's (player 3): two identical board lines.
        let l = "p zone = 4 10.000 10.000 20.000 10.000 20.000 0.000 10.000 0.000 1 1 1 1";
        let board = format!("money = 5\np garrison = 1.000 2.000 1\n{l}\np zone = 2 10.000 10.000 20.000 10.000\n{l}\n");
        // The host's lookup: the book holds one copy of P4's, the owned list one.
        let mut book = crate::plan::OwnerBook::default();
        book.set(l, 3);
        let owned = vec![l.to_string()];
        let host_lookup = |line: &str, k: usize| match book.nth(line, k) {
            Some(o) => Some(o),
            None if k < crate::plan::count_of(&owned, line) => None,
            None => Some(HOST),
        };
        let lines = zone_lines(&board);
        let texts: Vec<&str> = lines.iter().map(|(t, _)| *t).collect();
        let pts = zone_points(l).unwrap();
        let shifted: Vec<(f32, f32)> = pts.iter().map(|(x, y)| (x - 5.0, y - 5.0)).collect();
        // Two zone objects on the same spot (found by the stored corners), then the wall.
        let zones = vec![Some((shifted.clone(), pts.clone())), Some((shifted, pts.clone())), None];
        let paired = pair_zones_with_lines(&zones, &lines);
        assert_eq!(paired, vec![Some((0, false)), Some((2, false)), None]);
        let owners = copy_owners(&texts, &host_lookup);
        assert_eq!(owners, vec![Some(3), Some(HOST), Some(HOST)]);
        // Before T-106 both zones took the first line and its builder.
        assert_eq!(zone_owner(&pts, &board, &|x| host_lookup(x, 0)), Some(3));
        // A third zone with no line left shares the first, as before.
        let three = vec![Some((pts.clone(), pts.clone())); 3];
        assert_eq!(pair_zones_with_lines(&three, &lines), vec![Some((0, true)), Some((2, true)), Some((0, true))]);
        // The owner map sends both copies: P4's from the book, then the host's.
        let book_entries = [(line_hash(l), 3u8)];
        let host = host_line_entries(&board, &owned, &book_entries);
        assert!(host.contains(&(line_hash(l), HOST)), "{host:?}");
        assert_eq!(host.iter().filter(|e| e.0 == line_hash(l)).count(), 1);
        let mut all = book_entries.to_vec();
        all.extend(host);
        let map = owner_map_from(&all);
        assert_eq!(map[&line_hash(l)], vec![3, HOST]);
        // Without a duplicate nothing changes: a booked line gets no host entry.
        let single = format!("money = 5\n{l}\n");
        assert!(host_line_entries(&single, &owned, &book_entries).is_empty());
        // Two copies the host built itself: two host entries.
        assert_eq!(host_line_entries(&board, &[], &[]).iter().filter(|e| e.0 == line_hash(l)).count(), 2);
    }
}
