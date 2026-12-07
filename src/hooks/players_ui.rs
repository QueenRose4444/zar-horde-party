//! Each co-op player shown as themselves on every screen (cosmetic only: nothing here touches the
//! battle simulation, its commands or its state hash).
//!
//! - Cursors: vanilla keeps one partner cursor (0x1406be9b8) and draws it with one name
//!   (`peer_name`). The mod keeps every player's cursor (`PeerSlot.cursor_*`, from vanilla's
//!   CURSOR and the host's CURSORS batches) and draws each one the way vanilla draws its partner
//!   cursor (dark ring, coloured disc, a box in the player's colour with the name on it): the
//!   shapes where vanilla draws its partner's (its world-to-screen call for that cursor, so they
//!   go in the same rectangle batch), the names right after the game screen's text pass
//!   (`FN_UI_TEXT_PASS`), where vanilla writes its own label. Vanilla's own partner cursor and
//!   label are skipped in a modded session (that projection answers "off screen").
//! - Owner names: the planning tick's guard (`FN_TOUCH_GUARD`) says a change touched "the
//!   partner's" builds; the mod looks up who built the lines it took away and puts that name in
//!   `peer_name` until the tick is over (`plan_host::detour_local_tick`), so the flash reads "that
//!   belongs to Alex". Refund (X) on a selection (`FN_REFUND_SELECTION`, which makes the same
//!   flash itself) and the delete-zone confirm (`FN_CONFIRM_DELETE_ZONES`) get the selected
//!   units' and zones' builders the same way, and so does the stats panel's "Owned by {name}"
//!   row (`FN_STATS_OWNER_ROW`).
//! - Ownership colours: `FN_OWNER_ZONE_COLOR` picks host or guest colour for a zone; the mod gives
//!   it the zone builder's own colour for the call.

use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use crate::config::{AbsentBuildsMode, Rgb, MAX_SUPPORTED_PLAYERS};
use crate::game::{self, rva, OdinSlice};
use crate::hooks::{lockstep, plan_host, ui};
use crate::mod_log;
use crate::mods_page::ui::{draw_texts, text_width, Align, Text};
use crate::plan;
use crate::players;
use crate::state::{self, ModState};

static ORIG_UI_TEXT_PASS: AtomicUsize = AtomicUsize::new(0);
static ORIG_TOUCH_GUARD: AtomicUsize = AtomicUsize::new(0);
static ORIG_CONFIRM_ZONES: AtomicUsize = AtomicUsize::new(0);
static ORIG_OWNER_COLOR: AtomicUsize = AtomicUsize::new(0);

type FnWorldToScreen = unsafe extern "C" fn(u64, *mut [f32; 2]) -> u8;
type FnFillRect = unsafe extern "C" fn(f32, f32, f32, f32, u32, *mut c_void);
type FnGuard = unsafe extern "C" fn(*const OdinSlice<u8>, *const OdinSlice<u8>, *mut c_void) -> u64;
type FnCtx = unsafe extern "C" fn(*mut c_void);
type FnOwnerColor = unsafe extern "C" fn(i64) -> u32;

/// A co-op session with the mod on both ends (plain vanilla 2P keeps every vanilla behaviour).
pub(crate) fn mod_session() -> bool {
    let phase = unsafe { *game::ptr_at::<u8>(rva::COOP_PHASE) };
    phase == 2 && !state::vanilla_session()
}

pub(crate) fn is_host() -> bool {
    unsafe { *game::ptr_at::<u8>(rva::COOP_SIDE) == 0 }
}

fn host_controls_absent() -> bool {
    is_host() && state::lock().session_config.absent_builds == AbsentBuildsMode::HostControls
}

// ---------------------------------------------------------------- cursors

static ORIG_WORLD_TO_SCREEN: AtomicUsize = AtomicUsize::new(0);
/// Absolute return addresses of vanilla's two partner-cursor projections (`rva::RET_CURSOR_*`).
static RET_CURSOR_PROJECT_ABS: AtomicUsize = AtomicUsize::new(usize::MAX);
static RET_CURSOR_LABEL_PROJECT_ABS: AtomicUsize = AtomicUsize::new(usize::MAX);
/// Absolute return address of vanilla's per-ping projection (`rva::RET_PING_PROJECT`); MAX = pings
/// keep vanilla's two colours (the call was not where expected).
static RET_PING_PROJECT_ABS: AtomicUsize = AtomicUsize::new(usize::MAX);
/// The Odin context the text pass got last frame (the world draw passes the same one to both).
static LAST_CTX: AtomicUsize = AtomicUsize::new(0);
static CTX_MISMATCH_LOGGED: AtomicUsize = AtomicUsize::new(0);

/// Where the world draw `sub_1403cabd0` keeps its context: `[rsp + 0x50]` (read at 0x1403cc0dc
/// for the cursor ring and at 0x1403d015b for the text pass). At the cursor projection call
/// (0x1403cc052) that is `[rsp + 8 + 0x50]` inside the callee.
const WORLD_DRAW_CTX_AT_CALLEE: usize = 8 + 0x50;

/// `sub_1403d9320` takes a 16-byte vector in xmm1 (Odin's own convention), which a Rust detour
/// could not pass on untouched: this stub calls the original with every argument register as it
/// came, then `after_ui_text_pass(ctx)`. The caller does not use the result (0x1403d0168).
#[unsafe(naked)]
unsafe extern "C" fn detour_ui_text_pass() {
    core::arch::naked_asm!(
        "sub rsp, 0x38",
        "mov [rsp + 0x30], r8",
        "call qword ptr [rip + {orig}]",
        "mov rcx, [rsp + 0x30]",
        "call {after}",
        "add rsp, 0x38",
        "ret",
        orig = sym ORIG_UI_TEXT_PASS,
        after = sym after_ui_text_pass,
    );
}

/// World to screen (`FN_WORLD_TO_SCREEN`, called from many places). Only vanilla's two partner
/// cursor projections are taken over, told apart by their return address: the one in the world
/// draw (rectangles go in the batch flushed at 0x1403ccfbd, so the mod's discs and boxes must be
/// added there) and the one before vanilla's label in the text pass. Every other call goes
/// straight to the original.
///
/// Pings: vanilla projects each ping (0x1403cc69d) right after loading its colour, host or guest
/// by the ping's side byte (0x1403cc635..0x1403cc683), into callee-saved registers the drawing
/// after the call uses: xmm12 (r, g in the low lanes, the rest zero), xmm8 (b), xmm7 (alpha); r12
/// points at the ping's side byte (`+0xc`). For a ping whose sender the mod recorded (`+0xd`,
/// `players::ping_sender_byte`) the stub puts the sender's colour (`players_view::PING_RGB`, kept
/// each frame) in xmm12 and xmm8 before the projection; world_to_screen keeps them (Win64:
/// xmm6..xmm15 are callee-saved). Alpha stays vanilla's.
#[unsafe(naked)]
unsafe extern "C" fn detour_world_to_screen() {
    core::arch::naked_asm!(
        "mov rax, qword ptr [rsp]",
        "cmp rax, qword ptr [rip + {ret_ring}]",
        "je 2f",
        "cmp rax, qword ptr [rip + {ret_label}]",
        "je 3f",
        "cmp rax, qword ptr [rip + {ret_ping}]",
        "je 4f",
        "jmp qword ptr [rip + {orig}]",
        "2:",
        "mov r8, qword ptr [rsp + {ctx_at}]",
        "jmp {ring}",
        "3:",
        "jmp {label}",
        "4:",
        "movzx eax, byte ptr [r12 + 1]",
        "sub eax, 1",
        "cmp eax, {slots}",
        "jae 5f",
        "shl eax, 4",
        "lea r10, [rip + {table}]",
        "add r10, rax",
        "cmp dword ptr [r10 + 12], 0",
        "je 5f",
        "movsd xmm12, qword ptr [r10]",
        "movss xmm8, dword ptr [r10 + 8]",
        "5:",
        "jmp qword ptr [rip + {orig}]",
        ret_ring = sym RET_CURSOR_PROJECT_ABS,
        ret_label = sym RET_CURSOR_LABEL_PROJECT_ABS,
        ret_ping = sym RET_PING_PROJECT_ABS,
        orig = sym ORIG_WORLD_TO_SCREEN,
        ctx_at = const WORLD_DRAW_CTX_AT_CALLEE,
        ring = sym cursor_ring_project,
        label = sym cursor_label_project,
        slots = const MAX_SUPPORTED_PLAYERS,
        table = sym crate::hooks::players_view::PING_RGB,
    );
}

unsafe fn project_orig(packed: u64, out: *mut [f32; 2]) -> u8 {
    let orig: FnWorldToScreen = unsafe { std::mem::transmute(ORIG_WORLD_TO_SCREEN.load(Ordering::Relaxed)) };
    unsafe { orig(packed, out) }
}

/// Vanilla is about to draw its one partner cursor's ring, disc and name box. In a modded
/// session the mod draws every other player's instead and tells vanilla this one is off screen.
unsafe extern "C" fn cursor_ring_project(packed: u64, out: *mut [f32; 2], ctx: *mut c_void) -> u8 {
    if !mod_session() {
        return unsafe { project_orig(packed, out) };
    }
    let last = LAST_CTX.load(Ordering::Relaxed);
    if last != 0 && ctx as usize == last {
        unsafe { draw_cursor_shapes(ctx) };
    } else if last != 0 && CTX_MISMATCH_LOGGED.swap(1, Ordering::Relaxed) == 0 {
        // (0: no text pass has run yet, the first frame; not a mismatch, so the one-shot warning
        // stays free for a real one, review finding 7.)
        mod_log!("WARN: cursor draw: context 0x{:x} is not the text pass's 0x{last:x}; cursors not drawn.", ctx as usize);
    }
    0
}

/// Vanilla is about to write its partner's name: in a modded session the mod writes every
/// player's (`after_ui_text_pass`).
unsafe extern "C" fn cursor_label_project(packed: u64, out: *mut [f32; 2]) -> u8 {
    if !mod_session() {
        return unsafe { project_orig(packed, out) };
    }
    0
}

/// Vanilla draws its partner cursor only in co-op planning with the partner connected, no
/// full-screen overlay up and both plans for the same stage (0x1403cbe96..0x1403cbed3, the same
/// checks again before its label at 0x1403d9942..0x1403d997f).
unsafe fn cursors_visible() -> bool {
    unsafe {
        *game::ptr_at::<u8>(rva::COOP_PHASE) == 2
            && *game::ptr_at::<u8>(rva::COOP_PEER_CONNECTED) != 0
            && *game::ptr_at::<i64>(rva::GAME_STATE) == 2
            && *game::ptr_at::<usize>(rva::PLANNING_OVERLAY) == 0
            && *game::ptr_at::<u8>(rva::PLAN_KEY_MISMATCH) == 0
    }
}

/// Every other player's cursor that is on screen: name, colour and screen pixel.
fn visible_cursors() -> Vec<(String, Rgb, f32, f32)> {
    let cursors: Vec<(String, Rgb, f32, f32)> = {
        let st = state::lock();
        let me = lockstep::local_player_id(&st);
        st.peers
            .iter()
            .filter(|p| p.player_id != me && ModState::is_player(p) && p.cursor_active)
            .map(|p| (st.name_of(p.player_id), st.color_of(p.player_id), p.cursor_x, p.cursor_y))
            .collect()
    };
    cursors
        .into_iter()
        .filter_map(|(name, color, x, y)| {
            let packed = u64::from(x.to_bits()) | (u64::from(y.to_bits()) << 32);
            let mut out = [0f32; 2];
            if unsafe { project_orig(packed, &mut out) } == 0 {
                return None;
            }
            let [sx, sy] = out;
            (sx.is_finite() && sy.is_finite()).then_some((name, color, sx, sy))
        })
        .collect()
}

/// The ring, disc and name box of each other player's cursor, as vanilla draws its partner's
/// (0x1403cc0aa..0x1403cc3a3), in the player's own colour.
unsafe fn draw_cursor_shapes(ctx: *mut c_void) {
    let Some(fill_addr) = game::fill_rect_addr() else { return };
    let fill: FnFillRect = unsafe { std::mem::transmute(fill_addr) };
    let cursors = visible_cursors();
    let layouts = unsafe { cursor_label_layouts(ctx, &cursors) };
    // Every disc first, then every box: a box moved down to clear another stays on top of discs.
    for (_, color, sx, sy) in &cursors {
        let (sx, sy) = (*sx, *sy);
        let abgr = players::pack_abgr(*color, 0xff);
        unsafe {
            for (dy, hw) in players::disc_rows(7.0, 7) {
                fill(sx - hw, sy + dy, sx + hw, sy + dy + 1.0, players::CURSOR_RING_ABGR, ctx);
            }
            for (dy, hw) in players::disc_rows(5.0, 5) {
                fill(sx - hw, sy + dy, sx + hw, sy + dy + 1.0, abgr, ctx);
            }
        }
    }
    for ((_, color, _, _), ((x0, y0, x1, y1), _)) in cursors.iter().zip(&layouts) {
        unsafe { fill(*x0, *y0, *x1, *y1, players::pack_abgr(*color, 0xff), ctx) };
    }
}

/// Each cursor's name box and text position (`players::label_layouts`: boxes that would overlap
/// are stacked), from the names' widths in the UI font. The same in the world draw (boxes) and
/// the text pass (names), which see the same cursors in the same order.
unsafe fn cursor_label_layouts(ctx: *mut c_void, cursors: &[(String, Rgb, f32, f32)]) -> Vec<((f32, f32, f32, f32), (f32, f32))> {
    let input: Vec<(f32, f32, f32)> = cursors.iter().map(|(name, _, sx, sy)| (*sx, *sy, unsafe { text_width(ctx, name) })).collect();
    players::label_layouts(&input)
}

/// After the game screen's text pass: each other player's name on its box. Also keeps vanilla's
/// partner-cursor flag up while any other player's cursor is shown, so the world draw reaches
/// its cursor projection (`cursor_ring_project`) next frame.
unsafe extern "C" fn after_ui_text_pass(ctx: *mut c_void) {
    LAST_CTX.store(ctx as usize, Ordering::Relaxed);
    let modded = mod_session();
    // Each player's ping colour for the next frame's pings (cleared outside a modded session).
    crate::hooks::players_view::refresh_ping_colours(modded);
    crate::hooks::players_view::restyle_tick(modded);
    if !modded {
        return;
    }
    let any = {
        let st = state::lock();
        let me = lockstep::local_player_id(&st);
        st.peers.iter().any(|p| p.player_id != me && ModState::is_player(p) && p.cursor_active)
    };
    unsafe { *game::ptr_at::<u8>(rva::REMOTE_CURSOR_ACTIVE) = u8::from(any) };
    if !any || !unsafe { cursors_visible() } {
        return;
    }
    let cursors = visible_cursors();
    let layouts = unsafe { cursor_label_layouts(ctx, &cursors) };
    let texts: Vec<Text> = cursors
        .into_iter()
        .zip(layouts)
        .map(|((name, _, _, _), (_, (tx, ty)))| Text { x: tx, y: ty, text: name, rgb: players::LABEL_TEXT_RGB, align: Align::Left })
        .collect();
    unsafe { draw_texts(ctx, &texts) };
}

// ---------------------------------------------------------------- owners

/// Who built a `p ` board line on this machine (`players::line_owner`; plain lines also check
/// `p <line>` before defaulting to the host). On the host, `st.owners` is checked first so a
/// host-upgraded or moved away player's build keeps its away owner even if vanilla dropped it from
/// `OWNED_LINES` (D-24); a line in `owned` without a book entry is unknown (`None`), and any other
/// line is the host's own. On a guest, its own lines (`owned`) are `me`, else `owner_map`.
pub(crate) fn owner_lookup<'a>(st: &'a ModState, is_host: bool, owned: &'a [String], me: u8) -> impl Fn(&str) -> Option<u8> + 'a {
    move |line: &str| copy_owner(st, is_host, owned, me, line, 0)
}

/// `owner_lookup` for copy `k` (0 = the first on the board) of identical lines (T-106): on the
/// host, the book's `k`-th builder, then unknown while the owned list holds more copies, then the
/// host; on a guest, `me` for its own copies, then the owner map's `k`-th builder.
pub(crate) fn owner_lookup_nth<'a>(st: &'a ModState, is_host: bool, owned: &'a [String], me: u8) -> impl Fn(&str, usize) -> Option<u8> + 'a {
    move |line: &str, k: usize| copy_owner(st, is_host, owned, me, line, k)
}

fn copy_owner(st: &ModState, is_host: bool, owned: &[String], me: u8, line: &str, k: usize) -> Option<u8> {
    if is_host {
        if let Some(o) = st.owners.nth(line, k) {
            return Some(o);
        }
        if k < plan::count_of(owned, line) {
            return None;
        }
        return Some(plan::HOST);
    }
    // The host's owner map names each copy (T-106 review: with map [1, 2] guest 2 must not show
    // both copies as its own); `me` only for a line the map does not know yet.
    if let Some(o) = st.owner_map.get(&crate::players::line_hash(line)).and_then(|v| v.get(k)) {
        return Some(*o);
    }
    if k < plan::count_of(owned, line) {
        Some(me)
    } else {
        st.guest_line_owner_nth(line, k, false)
    }
}

pub(crate) unsafe fn read_str(p: *const OdinSlice<u8>) -> String {
    if p.is_null() {
        return String::new();
    }
    let s = unsafe { *p };
    if s.data.is_null() || s.len <= 0 || s.len > 0x100_0000 {
        return String::new();
    }
    String::from_utf8_lossy(unsafe { s.as_slice() }).into_owned()
}

/// The owned list (`rva::OWNED_LINES`): on the host every guest line, on a guest its own.
pub(crate) unsafe fn owned_lines() -> Vec<String> {
    unsafe { game::read_string_list(rva::OWNED_LINES) }
}

/// Detour for the planning tick's guard: when it refuses a change because it touched another
/// player's builds, put the builders' names in `peer_name` for the flash the tick writes next.
/// D-24: on the host, run with `with_effective_owned_lines` so away builds are hidden only while
/// planning under `host_controls`, while reassigned builds returned to a rejoining guest stay
/// protected in vanilla's guard even if vanilla previously dropped them from `OWNED_LINES`.
unsafe extern "C" fn detour_touch_guard(old: *const OdinSlice<u8>, new: *const OdinSlice<u8>, ctx: *mut c_void) -> u64 {
    let orig: FnGuard = unsafe { std::mem::transmute(ORIG_TOUCH_GUARD.load(Ordering::Relaxed)) };
    let modded = mod_session();
    let host = is_host();
    let hide_parked = modded && host && plan_host::host_controls_parked_in_planning();
    let r = if modded && host {
        unsafe { plan_host::with_effective_owned_lines(hide_parked, || orig(old, new, ctx)) }
    } else {
        unsafe { orig(old, new, ctx) }
    };
    if r as u32 == 0 && modded && host {
        // B-DUP: the host's edit may not add an exact copy of a line someone else holds (vanilla
        // snaps a new zone onto an existing one's corners). The local tick calls this guard at two
        // sites (`rva::PLAN_INPUT_EDIT`). For a change that came from input (0x1403a5af1) a nonzero
        // answer makes vanilla undo it: it loads `LAST_BOARD` back with its `money =` line, so the
        // host pays nothing, and flashes "coop.flash.not_yours" with `peer_name`; the mod's notice
        // follows. A zone or wall the host draws is added inside the input handler (0x14000cdcd ->
        // `sub_1403aedf0` -> the zone add `sub_14031f5c0`), so it takes this site (live 2026-12-07,
        // steps 2a/2b: the host's money unchanged, no second copy). For a change with no input
        // (0x1403a5d42) vanilla only logs the answer and commits the change, so the copy is not
        // refused there, only logged; a host copy kept that way is the host's own line (a new copy
        // never takes another player's, `OwnerBook::apply_change`).
        // Away players' lines count too, also under `absent_builds = host_controls`.
        let (old_s, new_s) = unsafe { (read_str(old), read_str(new)) };
        let own = unsafe { owned_lines() };
        let hit = {
            let st = state::lock();
            let skip: Vec<String> = st.plan_batch.as_ref().map(|b| b.adds.clone()).unwrap_or_default();
            plan::host_copied_line(&old_s, &new_s, &own, &st.owners, &skip)
                .map(|(line, o)| (line, o, o.map_or_else(|| "another player".to_string(), |o| st.name_of(o))))
        };
        if let Some((line, o, who)) = hit {
            if !plan_host::local_tick_from_input() {
                mod_log!(
                    "Touch guard: a board change with no input adds an exact copy of {who}'s {} (owner {o:?}): kept, vanilla commits a change with no input whatever this guard answers (B-DUP not applied).",
                    plan::line_kind(&line)
                );
                return r;
            }
            mod_log!(
                "Touch guard: the host's edit adds an exact copy of {who}'s {} (owner {o:?}): refused; vanilla loads the last board and its money back (B-DUP).",
                plan::line_kind(&line)
            );
            unsafe { ui::begin_name_override(&who) };
            crate::hooks::transport::queue_tell(players::duplicate_notice(&who, &line));
            return 1;
        }
        return r;
    }
    if r as u32 == 0 || !modded {
        return r;
    }
    let (old_s, new_s) = unsafe { (read_str(old), read_str(new)) };
    let own = unsafe { owned_lines() };
    let names: Vec<String> = {
        let st = state::lock();
        let me = lockstep::local_player_id(&st);
        let removed = players::removed_board_lines(&old_s, &new_s);
        let lookup = owner_lookup(&st, host, &own, me);
        let owners = players::touched_owners(&removed, me, &lookup);
        if crate::logger::verbose() {
            mod_log!("Touch guard ({r}): removed {} line(s), owners {owners:?}.", removed.len());
        }
        owners
            .into_iter()
            .filter(|&o| !(hide_parked && plan::parked_slot(o).is_some()))
            .map(|o| st.name_of(o))
            .collect()
    };
    if !names.is_empty() {
        unsafe { ui::begin_name_override(&players::join_names(&names)) };
    }
    r
}

/// The corners of zone `i` in board coordinates (its corners plus the world origin), and as
/// stored, or None when the index or the data does not look right.
unsafe fn zone_corners(i: i64) -> Option<(Vec<(f32, f32)>, Vec<(f32, f32)>)> {
    unsafe {
        let data = *game::ptr_at::<usize>(rva::ZONES);
        let len = *game::ptr_at::<i64>(rva::ZONES_LEN);
        if data == 0 || i < 0 || i >= len || len > 100_000 {
            return None;
        }
        let z = data + i as usize * 0x50;
        let pts = *(z as *const *const [f32; 2]);
        let n = *((z + 8) as *const i64);
        // 2 points: a wall (a 2-point zone).
        if pts.is_null() || !(2..=4096).contains(&n) {
            return None;
        }
        let [ox, oy] = *game::ptr_at::<[f32; 2]>(rva::WORLD_ORIGIN);
        let raw: Vec<(f32, f32)> = std::slice::from_raw_parts(pts, n as usize).iter().map(|p| (p[0], p[1])).collect();
        let abs = raw.iter().map(|(x, y)| (x + ox, y + oy)).collect();
        Some((abs, raw))
    }
}

/// Builders of every zone, cached until the board text or the zone list changes (or 300 ms pass:
/// the owner book can change on its own).
struct ZoneCache {
    key: (usize, isize, usize, i64),
    at_ms: u64,
    owners: Vec<Option<u8>>,
    /// Each zone's board line (when its builder is known).
    zone_line: Vec<Option<String>>,
}

static ZONE_CACHE: Mutex<Option<ZoneCache>> = Mutex::new(None);
static LOGGED_ZONE_MATCH: AtomicUsize = AtomicUsize::new(0);

/// Refresh `ZONE_CACHE` when it is stale (board text or zone list changed, or 300 ms passed).
/// The board's zone lines are parsed once per refresh, not once per zone (review finding 6).
unsafe fn refresh_zone_owners() {
    let board_ptr = unsafe { game::ptr_at::<OdinSlice<u8>>(rva::LAST_BOARD) };
    let board_raw = unsafe { *board_ptr };
    let zones = unsafe { (*game::ptr_at::<usize>(rva::ZONES), *game::ptr_at::<i64>(rva::ZONES_LEN)) };
    let key = (board_raw.data as usize, board_raw.len, zones.0, zones.1);
    let now = crate::hooks::transport::now_ms();
    {
        let c = ZONE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if c.as_ref().is_some_and(|c| c.key == key && now.saturating_sub(c.at_ms) < 300) {
            return;
        }
    }
    let host = is_host();
    let board = unsafe { read_str(board_ptr) };
    let lines = players::zone_lines(&board);
    let own = unsafe { owned_lines() };
    let corners: Vec<Option<players::ZoneCorners>> = (0..zones.1.clamp(0, 100_000)).map(|i| unsafe { zone_corners(i) }).collect();
    // T-106: two zones on the same spot (a host zone snapped onto a guest's) are two identical
    // board lines; each zone takes its own line and each line copy its own builder.
    let paired = players::pair_zones_with_lines(&corners, &lines);
    let (owners, zone_line): (Vec<Option<u8>>, Vec<Option<String>>) = {
        let st = state::lock();
        let me = lockstep::local_player_id(&st);
        let lookup = owner_lookup_nth(&st, host, &own, me);
        let texts: Vec<&str> = lines.iter().map(|(l, _)| *l).collect();
        let line_owners = players::copy_owners(&texts, &lookup);
        paired
            .iter()
            .map(|p| {
                let Some((i, by_abs)) = *p else { return (None, None) };
                let found = line_owners[i];
                if found.is_some() && LOGGED_ZONE_MATCH.swap(1, Ordering::Relaxed) == 0 {
                    mod_log!(
                        "Zone owners: zone lines match zone corners {} the world origin.",
                        if by_abs { "plus" } else { "without" }
                    );
                }
                (found, found.map(|_| texts[i].to_string()))
            })
            .unzip()
    };
    *ZONE_CACHE.lock().unwrap_or_else(|e| e.into_inner()) = Some(ZoneCache { key, at_ms: now, owners, zone_line });
}

/// The builder of zone `zone` (None: nobody known, or no such zone), read from the cache without
/// copying it (the Ownership View asks once per zone per frame).
unsafe fn zone_owner(zone: i64) -> Option<u8> {
    unsafe { zone_owners_of(&[zone]) }.into_iter().next().flatten()
}

/// The builders of `zones`, in order.
unsafe fn zone_owners_of(zones: &[i64]) -> Vec<Option<u8>> {
    unsafe { refresh_zone_owners() };
    let c = ZONE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let owners: &[Option<u8>] = c.as_ref().map_or(&[], |c| &c.owners);
    zones.iter().map(|&z| usize::try_from(z).ok().and_then(|i| owners.get(i).copied().flatten())).collect()
}

/// The board line and builder of each of `zones` (None: no line with a known builder).
unsafe fn zone_lines_and_owners_of(zones: &[i64]) -> Vec<Option<(String, u8)>> {
    unsafe { refresh_zone_owners() };
    let c = ZONE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(c) = c.as_ref() else { return vec![None; zones.len()] };
    zones
        .iter()
        .map(|&z| {
            let i = usize::try_from(z).ok()?;
            Some((c.zone_line.get(i)?.clone()?, c.owners.get(i).copied().flatten()?))
        })
        .collect()
}

static ORIG_REFUND_SELECTION: AtomicUsize = AtomicUsize::new(0);

/// How far a unit may stand from its board line's point (lines carry 3 decimals).
const UNIT_LINE_EPS: f32 = 1.0;

/// An Odin `[dynamic]i64` at `data_rva` with its length at `len_rva`.
unsafe fn read_i64_list(data_rva: usize, len_rva: usize) -> Vec<i64> {
    unsafe {
        let data = *game::ptr_at::<*const i64>(data_rva);
        let len = *game::ptr_at::<i64>(len_rva);
        if data.is_null() || !(1..=100_000).contains(&len) {
            return Vec::new();
        }
        std::slice::from_raw_parts(data, len as usize).to_vec()
    }
}

/// Where unit id `id` stands in board coordinates (its position plus the world origin), and as
/// stored.
unsafe fn unit_points(id: i64) -> Option<((f32, f32), (f32, f32))> {
    unsafe {
        let map = *game::ptr_at::<*const i32>(rva::UNIT_ID_MAP);
        let map_len = *game::ptr_at::<i64>(rva::UNIT_ID_MAP_LEN);
        if map.is_null() || id < 0 || id >= map_len || map_len > 10_000_000 {
            return None;
        }
        unit_points_at(i64::from(*map.add(id as usize)))
    }
}

/// `unit_points` for a unit index (not an id).
unsafe fn unit_points_at(idx: i64) -> Option<((f32, f32), (f32, f32))> {
    unsafe {
        let count = *game::ptr_at::<i64>(rva::UNIT_COUNT);
        let pos = *game::ptr_at::<*const [f32; 2]>(rva::UNIT_POS);
        if idx < 0 || idx >= count || pos.is_null() {
            return None;
        }
        let [x, y] = *pos.add(idx as usize);
        let [ox, oy] = *game::ptr_at::<[f32; 2]>(rva::WORLD_ORIGIN);
        Some(((x + ox, y + oy), (x, y)))
    }
}

/// The builder of the unit at `(abs, raw)` (`unit_points`), from the board's unit lines
/// (`players::unit_lines`).
pub(crate) fn unit_builder(pts: ((f32, f32), (f32, f32)), lines: &[(&str, (f32, f32))], lookup: &dyn Fn(&str) -> Option<u8>) -> Option<u8> {
    let (abs, raw) = pts;
    players::unit_owner_in(abs, lines, UNIT_LINE_EPS, lookup).or_else(|| players::unit_owner_in(raw, lines, UNIT_LINE_EPS, lookup))
}

/// The stats panel's last answer: `(board data, board len, unit index, position bits)`, when, and
/// the builder. The panel asks every frame; the board is parsed again only when its text or the
/// unit changed, or 300 ms passed (the owner book can change on its own), like `ZONE_CACHE`
/// (review finding 6).
type UnitOwnerKey = (usize, isize, i64, u32, u32);
static UNIT_OWNER_CACHE: Mutex<Option<(UnitOwnerKey, u64, Option<u8>)>> = Mutex::new(None);

unsafe fn cached_unit_owner(unit: i64, pts: ((f32, f32), (f32, f32))) -> Option<u8> {
    let board_ptr = unsafe { game::ptr_at::<OdinSlice<u8>>(rva::LAST_BOARD) };
    let board_raw = unsafe { *board_ptr };
    let key = (board_raw.data as usize, board_raw.len, unit, pts.1 .0.to_bits(), pts.1 .1.to_bits());
    let now = crate::hooks::transport::now_ms();
    if let Some((k, at, owner)) = *UNIT_OWNER_CACHE.lock().unwrap_or_else(|e| e.into_inner())
        && k == key
        && now.saturating_sub(at) < 300
    {
        return owner;
    }
    let host = is_host();
    let board = unsafe { read_str(board_ptr) };
    let lines = players::unit_lines(&board);
    let own = unsafe { owned_lines() };
    let owner = {
        let st = state::lock();
        let me = lockstep::local_player_id(&st);
        let lookup = owner_lookup(&st, host, &own, me);
        unit_builder(pts, &lines, &lookup)
    };
    *UNIT_OWNER_CACHE.lock().unwrap_or_else(|e| e.into_inner()) = Some((key, now, owner));
    owner
}

static ORIG_STATS_OWNER_ROW: AtomicUsize = AtomicUsize::new(0);

/// The stats panel's object (`FN_STATS_OWNER_ROW`): unit index and zone index (-1 = none).
const PANEL_UNIT: usize = 0x2d0;
const PANEL_ZONE: usize = 0x2d8;

/// The builder of the unit or zone a stats panel shows (`PANEL_UNIT`, `PANEL_ZONE`), from the
/// caches above (the panel asks every frame).
pub(crate) unsafe fn panel_owner(panel: *const u8) -> Option<u8> {
    if panel.is_null() {
        return None;
    }
    let (unit, zone) = unsafe { (*(panel.add(PANEL_UNIT) as *const i64), *(panel.add(PANEL_ZONE) as *const i64)) };
    if unit >= 0 {
        unsafe { unit_points_at(unit) }.and_then(|pts| unsafe { cached_unit_owner(unit, pts) })
    } else if zone >= 0 {
        unsafe { zone_owner(zone) }
    } else {
        None
    }
}

/// Detour for the stats panel's "Owned by {name}" row: the builder of the unit or zone it shows.
/// D-24: when the host hovers an away player's build under `absent_builds = host_controls`,
/// temporarily rebuild the unfiltered partner index (including any host-upgraded/moved away lines)
/// so vanilla still draws "Owned by <Name> (away)", then restore the filtered index.
unsafe extern "C" fn detour_stats_owner_row(panel: *mut u8, ctx: *mut c_void) {
    type FnRow = unsafe extern "C" fn(*mut u8, *mut c_void);
    let orig: FnRow = unsafe { std::mem::transmute(ORIG_STATS_OWNER_ROW.load(Ordering::Relaxed)) };
    if !mod_session() || panel.is_null() {
        unsafe { orig(panel, ctx) };
        return;
    }
    let owner = unsafe { panel_owner(panel) };
    let name = owner.map(|o| state::lock().name_of(o));
    let show_parked_on_host = owner.is_some_and(|o| plan::parked_slot(o).is_some())
        && plan_host::host_controls_parked_in_planning();
    if let Some(n) = &name {
        unsafe { ui::begin_name_override(n) };
    }
    if show_parked_on_host {
        unsafe {
            plan_host::with_effective_owned_lines(false, || {
                plan_host::call_orig_partner_index(ctx);
            });
            orig(panel, ctx);
            plan_host::rebuild_partner_index(ctx);
        }
    } else {
        unsafe { orig(panel, ctx) };
    }
    if name.is_some() {
        unsafe { ui::end_name_override() };
    }
}

/// Detour for Refund (X) on the selection: the builders of the selected units and zones that are
/// not this player's become `{name}` for vanilla's "that belongs to {name}" flash.
/// D-24: on the host under `absent_builds = host_controls`, away players' builds are allowed to be
/// sold (not added to the "not yours" flash), and their refund delta is handed to `plan_host` to
/// split equally among every present player.
unsafe extern "C" fn detour_refund_selection(ctx: *mut c_void) {
    let orig: FnCtx = unsafe { std::mem::transmute(ORIG_REFUND_SELECTION.load(Ordering::Relaxed)) };
    if !mod_session() {
        unsafe { orig(ctx) };
        return;
    }
    let host = is_host();
    let host_ctrl = host_controls_absent() && plan_host::in_planning_now();
    let units = unsafe { read_i64_list(rva::UNIT_SELECTION, rva::UNIT_SELECTION_LEN) };
    let zones = unsafe { read_i64_list(rva::ZONE_SELECTION, rva::ZONE_SELECTION_LEN) };
    let zone_own = if zones.is_empty() { Vec::new() } else { unsafe { zone_owners_of(&zones) } };
    let unit_pts: Vec<_> = units.iter().filter_map(|&u| unsafe { unit_points(u) }).collect();
    let board = unsafe { read_str(game::ptr_at::<OdinSlice<u8>>(rva::LAST_BOARD)) };
    // Parsed once for the whole selection (review finding 6).
    let lines = players::unit_lines(&board);
    let own = unsafe { owned_lines() };
    let (names, parked_units, parked_zones, host_sel) = {
        let st = state::lock();
        let me = lockstep::local_player_id(&st);
        let lookup = owner_lookup(&st, host, &own, me);
        let mut ids: Vec<u8> = Vec::new();
        let mut pu = 0usize;
        let mut pz = 0usize;
        let mut hs = 0usize;
        for &pts in &unit_pts {
            if let Some(o) = unit_builder(pts, &lines, &lookup) {
                if host_ctrl && plan::parked_slot(o).is_some() {
                    pu += 1;
                } else if o == me {
                    hs += 1;
                } else if !ids.contains(&o) {
                    ids.push(o);
                }
            }
        }
        for o in zone_own.iter().copied().flatten() {
            if host_ctrl && plan::parked_slot(o).is_some() {
                pz += 1;
            } else if o == me {
                hs += 1;
            } else if !ids.contains(&o) {
                ids.push(o);
            }
        }
        if crate::logger::verbose() {
            mod_log!("Refund selection: {} unit(s), {} zone(s); other builders {ids:?}, parked u={pu} z={pz}.", units.len(), zones.len());
        }
        (ids.into_iter().map(|o| st.name_of(o)).collect::<Vec<_>>(), pu, pz, hs)
    };
    let parked_sel = parked_units + parked_zones;
    if host_ctrl && parked_zones == 0 {
        state::lock().pending_zone_confirm = None;
    }
    let track_parked = host_ctrl && parked_sel > 0;
    let money_before = if track_parked { unsafe { *game::ptr_at::<f32>(rva::LOCAL_MONEY) } } else { 0.0 };
    let parked_unit_val_before = if track_parked && parked_units > 0 && host_sel > 0 {
        unsafe { plan_host::measure_parked_units_value(ctx) }
    } else {
        0.0
    };
    let named = !names.is_empty();
    if named {
        unsafe { ui::begin_name_override(&players::join_names(&names)) };
    }
    unsafe { orig(ctx) };
    if named {
        unsafe { ui::end_name_override() };
    }
    if track_parked {
        let money_after = unsafe { *game::ptr_at::<f32>(rva::LOCAL_MONEY) };
        let delta = (money_after - money_before).max(0.0);
        if delta > 0.5 {
            let parked_part = if host_sel == 0 {
                delta
            } else {
                let unit_drop = if parked_units > 0 {
                    (parked_unit_val_before - unsafe { plan_host::measure_parked_units_value(ctx) }).max(0.0)
                } else {
                    0.0
                };
                if parked_zones == 0 {
                    unit_drop.min(delta)
                } else {
                    let rem = (delta - unit_drop).max(0.0);
                    (unit_drop + rem * (parked_zones as f32 / (parked_zones + host_sel) as f32)).min(delta)
                }
            };
            if parked_part > 0.5 {
                let stage = unsafe { *game::ptr_at::<i64>(rva::CAMPAIGN_STAGE) };
                plan::record_parked_refund(&mut state::lock().parked_refund_pending, stage, parked_part);
            }
        }
    }
}

/// Detour for the delete-zone confirm: the selected zones' builders (not this player) as `{name}`.
/// D-24 / B3: `FN_CONFIRM_DELETE_ZONES` opens the confirmation dialog (it does not delete the zone
/// yet); arm `pending_zone_confirm` with the selected away zone lines and their area fraction so
/// when the host clicks YES seconds later, `detour_dispatch` or `finish_host_tick` captures and
/// splits the refund across the present team.
unsafe extern "C" fn detour_confirm_delete_zones(ctx: *mut c_void) {
    let orig: FnCtx = unsafe { std::mem::transmute(ORIG_CONFIRM_ZONES.load(Ordering::Relaxed)) };
    if !mod_session() {
        unsafe { orig(ctx) };
        return;
    }
    let host_ctrl = host_controls_absent() && plan_host::in_planning_now();
    let selected = unsafe { read_i64_list(rva::ZONE_SELECTION, rva::ZONE_SELECTION_LEN) };
    // Each selected zone's own line and builder (T-106: of two identical zones, each its own).
    let matched_all = unsafe { zone_lines_and_owners_of(&selected) };
    let (names, parked_sel, host_sel, parked_lines, parked_area, host_area) = {
        let st = state::lock();
        let me = lockstep::local_player_id(&st);
        let mut ids: Vec<u8> = Vec::new();
        let mut ps = 0usize;
        let mut hs = 0usize;
        let mut plines: Vec<String> = Vec::new();
        let mut p_area = 0.0f64;
        let mut h_area = 0.0f64;
        for matched in &matched_all {
            let Some((line, o)) = matched else { continue };
            let o = *o;
            let canon = plan::canonical_p_line(line);
            let area = plan::line_size(&canon).unwrap_or(0.0);
            if host_ctrl && plan::parked_slot(o).is_some() {
                ps += 1;
                p_area += area;
                if !plines.contains(&canon) {
                    plines.push(canon);
                }
            } else if o == me {
                hs += 1;
                h_area += area;
            } else if !ids.contains(&o) {
                ids.push(o);
            }
        }
        (ids.into_iter().map(|o| st.name_of(o)).collect::<Vec<_>>(), ps, hs, plines, p_area, h_area)
    };
    let track_parked = host_ctrl && parked_sel > 0;
    let money_before = if track_parked { unsafe { *game::ptr_at::<f32>(rva::LOCAL_MONEY) } } else { 0.0 };
    let zones_len_before = if track_parked { unsafe { *game::ptr_at::<i64>(rva::ZONES_LEN) } } else { 0 };
    let named = !names.is_empty();
    if named {
        unsafe { ui::begin_name_override(&players::join_names(&names)) };
    }
    unsafe { orig(ctx) };
    if named {
        unsafe { ui::end_name_override() };
    }
    if track_parked {
        let money_after = unsafe { *game::ptr_at::<f32>(rva::LOCAL_MONEY) };
        let delta = (money_after - money_before).max(0.0);
        let stage = unsafe { *game::ptr_at::<i64>(rva::CAMPAIGN_STAGE) };
        let frac = plan::zone_confirm_fraction(parked_sel, host_sel, parked_area, host_area);
        if delta > 0.5 {
            let parked_part = (f64::from(delta) * frac) as f32;
            if parked_part > 0.5 {
                let mut st = state::lock();
                plan::record_parked_refund(&mut st.parked_refund_pending, stage, parked_part);
                st.pending_zone_confirm = None;
            }
        } else if !parked_lines.is_empty() {
            let count = parked_lines.len();
            state::lock().pending_zone_confirm = Some(plan::PendingZoneConfirm {
                stage,
                last_money: money_after,
                zones_len: zones_len_before,
                parked_lines,
                parked_fraction: frac,
                deleted_ticks_left: plan::PARKED_REFUND_TTL_TICKS,
            });
            if crate::logger::verbose() {
                mod_log!(
                    "Confirm delete zones: armed away-zone refund tracking ({count} zone(s), frac={frac:.3}, zones_len={zones_len_before}, money={money_after:.2})."
                );
            }
        }
    } else if host_ctrl {
        state::lock().pending_zone_confirm = None;
    }
}

/// Detour for the zone owner colour (Ownership View, Shift+V): the zone's builder's own colour.
unsafe extern "C" fn detour_owner_zone_color(zone: i64) -> u32 {
    let orig: FnOwnerColor = unsafe { std::mem::transmute(ORIG_OWNER_COLOR.load(Ordering::Relaxed)) };
    if !mod_session() {
        return unsafe { orig(zone) };
    }
    let owner = unsafe { zone_owner(zone) };
    let Some(owner) = owner.filter(|o| (*o as usize) < MAX_SUPPORTED_PLAYERS) else {
        return unsafe { orig(zone) };
    };
    let c = state::lock().color_of(owner);
    unsafe { with_coop_colours(c, || orig(zone)) }
}

/// Run `f` with both of vanilla's co-op colours (`COL_COOP_HOST`, `COL_COOP_GUEST`; alpha kept)
/// set to `c`, then put them back: vanilla code that picks host or guest colour for one thing
/// draws it in `c` instead.
pub(crate) unsafe fn with_coop_colours<R>(c: Rgb, f: impl FnOnce() -> R) -> R {
    unsafe {
        let host = game::ptr_at::<[f32; 4]>(rva::COL_COOP_HOST);
        let guest = game::ptr_at::<[f32; 4]>(rva::COL_COOP_GUEST);
        let (h, g) = (*host, *guest);
        let [r, gg, b, _] = c.to_rgba_f32(1.0);
        *host = [r, gg, b, h[3]];
        *guest = [r, gg, b, g[3]];
        let out = f();
        *host = h;
        *guest = g;
        out
    }
}

/// All seven or none (`hooks::create_group`), and only when vanilla's two partner-cursor
/// projections still call `FN_WORLD_TO_SCREEN` at the return addresses the detour matches on
/// (review finding 5; the same check `game::fill_rect_addr` makes for its call).
pub unsafe fn install() -> Result<usize, String> {
    let base = game::base();
    let w2s = base + rva::FN_WORLD_TO_SCREEN;
    for (ret, what) in [(rva::RET_CURSOR_PROJECT, "cursor ring"), (rva::RET_CURSOR_LABEL_PROJECT, "cursor label")] {
        let target = unsafe { game::call_target(ret) };
        if target != Some(w2s) {
            return Err(format!(
                "the {what} projection at RVA 0x{ret:x} is not a call to world_to_screen (target {})",
                target.map_or("none".to_string(), |t| format!("RVA 0x{:x}", t.wrapping_sub(base)))
            ));
        }
    }
    RET_CURSOR_PROJECT_ABS.store(base + rva::RET_CURSOR_PROJECT, Ordering::SeqCst);
    RET_CURSOR_LABEL_PROJECT_ABS.store(base + rva::RET_CURSOR_LABEL_PROJECT, Ordering::SeqCst);
    // Pings by player are optional: without the expected call there, pings keep vanilla's colours.
    if unsafe { game::call_target(rva::RET_PING_PROJECT) } == Some(w2s) {
        RET_PING_PROJECT_ABS.store(base + rva::RET_PING_PROJECT, Ordering::SeqCst);
    } else {
        mod_log!("WARN: the ping projection at RVA 0x{:x} is not a call to world_to_screen; pings keep vanilla's colours.", rva::RET_PING_PROJECT);
    }
    let made = unsafe {
        crate::hooks::create_group(&[
            (rva::FN_WORLD_TO_SCREEN, detour_world_to_screen as *mut c_void, &ORIG_WORLD_TO_SCREEN, "world_to_screen"),
            (rva::FN_UI_TEXT_PASS, detour_ui_text_pass as *mut c_void, &ORIG_UI_TEXT_PASS, "ui_text_pass"),
            (rva::FN_TOUCH_GUARD, detour_touch_guard as *mut c_void, &ORIG_TOUCH_GUARD, "touch_guard"),
            (rva::FN_CONFIRM_DELETE_ZONES, detour_confirm_delete_zones as *mut c_void, &ORIG_CONFIRM_ZONES, "confirm_delete_zones"),
            (rva::FN_REFUND_SELECTION, detour_refund_selection as *mut c_void, &ORIG_REFUND_SELECTION, "refund_selection"),
            (rva::FN_STATS_OWNER_ROW, detour_stats_owner_row as *mut c_void, &ORIG_STATS_OWNER_ROW, "stats_owner_row"),
            (rva::FN_OWNER_ZONE_COLOR, detour_owner_zone_color as *mut c_void, &ORIG_OWNER_COLOR, "owner_zone_color"),
        ])
    };
    if made.is_err() {
        RET_CURSOR_PROJECT_ABS.store(usize::MAX, Ordering::SeqCst);
        RET_CURSOR_LABEL_PROJECT_ABS.store(usize::MAX, Ordering::SeqCst);
        RET_PING_PROJECT_ABS.store(usize::MAX, Ordering::SeqCst);
    }
    made
}
