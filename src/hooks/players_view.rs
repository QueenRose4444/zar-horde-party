//! Each player in their own colour where vanilla knows only two (host and guest), and the main
//! menu's co-op button for three or more players. Cosmetic only: nothing here touches the battle
//! simulation, its commands or its state hash.
//!
//! - Pings: the mod records who sent each ping in a byte vanilla leaves unused (`+0xd` of the
//!   ping, `players::PING_SENDER_AT`): its own pings after `FN_COOP_PING_SEND`, received ones after
//!   vanilla's MARK handler (`planning::dispatch_vanilla_msg`). The world_to_screen stub in
//!   `players_ui` then draws each recorded ping in its sender's colour (`PING_RGB`). The ping ring
//!   is read only by its expiry, the two writers, the session reset and the draw (checked in the
//!   v0.45.1 disassembly; the battle hash `sub_140423be0` reads none of it).
//! - Ownership View (Shift+V): a building holding a player's unit is tinted in its builder's colour
//!   (`FN_BUILDING_STYLE` marks host or guest; the mod finds the unit's board line and builder).
//!   Its legend shows "YOU" in this player's colour, the other players' swatch in stripes of their
//!   colours and, with three or more players, each name in its colour.
//! - Stats panel: its "Owned by {name}" row is written in the builder's colour.
//! - Main menu: with three or more players the co-op button says "3P  CONNECTED" (vanilla cuts the
//!   roster label at 16 bytes).

use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;

use crate::config::{Rgb, MAX_SUPPORTED_PLAYERS};
use crate::game::{self, rva, OdinSlice};
use crate::hooks::lockstep;
use crate::hooks::players_ui::{self, mod_session};
use crate::mod_log;
use crate::mods_page::ui::{draw_texts, text_width, Align, Text};
use crate::players;
use crate::state::{self, ModState};

// ---------------------------------------------------------------- pings

/// Each player's ping colour for the world_to_screen stub: per player id `[r, g, b, valid]`, the
/// first three `f32` bits in 0..1 (vanilla's colour floats), `valid` nonzero in a modded session.
/// Kept by `refresh_ping_colours` once a frame.
pub static PING_RGB: [AtomicU32; 4 * MAX_SUPPORTED_PLAYERS] = [const { AtomicU32::new(0) }; 4 * MAX_SUPPORTED_PLAYERS];

/// Once a frame (after the text pass): every player's colour, or none outside a modded session.
/// A colour that changed while the Ownership View is up recolours its buildings.
pub fn refresh_ping_colours(modded: bool) {
    if !modded {
        for k in 0..MAX_SUPPORTED_PLAYERS {
            PING_RGB[k * 4 + 3].store(0, Ordering::Relaxed);
        }
        return;
    }
    let colours: Vec<Rgb> = {
        let st = state::lock();
        (0..MAX_SUPPORTED_PLAYERS as u8).map(|p| st.color_of(p)).collect()
    };
    let mut changed = false;
    for (k, c) in colours.into_iter().enumerate() {
        let [r, g, b, _] = c.to_rgba_f32(1.0);
        for (i, v) in [r.to_bits(), g.to_bits(), b.to_bits(), 1].into_iter().enumerate() {
            changed |= PING_RGB[k * 4 + i].swap(v, Ordering::Relaxed) != v;
        }
    }
    if changed && ownership_view() {
        unsafe { request_restyle() };
    }
}

/// Record `sender` in the ping vanilla just added (`players::fresh_ping_index`); nothing when it
/// added none. Game thread only (vanilla's own pings are written there).
pub unsafe fn mark_fresh_ping(sender: u8) {
    if (sender as usize) >= MAX_SUPPORTED_PLAYERS {
        return;
    }
    unsafe {
        let count = *game::ptr_at::<i64>(rva::PING_COUNT);
        let ring = game::ptr_at::<u8>(rva::PING_RING);
        let entry = |i: usize| {
            let e = ring.add(i * players::PING_STRIDE);
            (std::ptr::read_unaligned(e.add(8) as *const f32), *e.add(players::PING_SENDER_AT))
        };
        if let Some(i) = players::fresh_ping_index(count, entry) {
            *ring.add(i * players::PING_STRIDE + players::PING_SENDER_AT) = players::ping_sender_byte(sender);
        }
    }
}

static ORIG_PING_SEND: AtomicUsize = AtomicUsize::new(0);

/// Detour for this machine's own ping (`FN_COOP_PING_SEND`): vanilla adds it to the ring and sends
/// MARK; the mod records this player as its sender.
unsafe extern "C" fn detour_ping_send(at: u64, ctx: *mut c_void) -> u64 {
    type FnPing = unsafe extern "C" fn(u64, *mut c_void) -> u64;
    let orig: FnPing = unsafe { std::mem::transmute(ORIG_PING_SEND.load(Ordering::Relaxed)) };
    let r = unsafe { orig(at, ctx) };
    if mod_session() {
        let me = lockstep::local_player_id(&state::lock());
        unsafe { mark_fresh_ping(me) };
    }
    r
}

// ---------------------------------------------------------------- stats panel

static ORIG_STATS_PANEL_DRAW: AtomicUsize = AtomicUsize::new(0);

/// Detour for the stats panel draw: its "Owned by" row (the only thing there in the co-op colours)
/// in the builder's colour.
unsafe extern "C" fn detour_stats_panel_draw(panel: *mut u8, ctx: *mut c_void) {
    type FnDraw = unsafe extern "C" fn(*mut u8, *mut c_void);
    let orig: FnDraw = unsafe { std::mem::transmute(ORIG_STATS_PANEL_DRAW.load(Ordering::Relaxed)) };
    let owner = if mod_session() { unsafe { players_ui::panel_owner(panel) } } else { None };
    match owner.filter(|o| (*o as usize) < MAX_SUPPORTED_PLAYERS) {
        Some(o) => {
            let c = state::lock().color_of(o);
            unsafe { players_ui::with_coop_colours(c, || orig(panel, ctx)) };
        }
        None => unsafe { orig(panel, ctx) },
    }
}

// ---------------------------------------------------------------- Ownership View buildings

/// The Ownership View (`rva::VIEW_MODE`).
const VIEW_OWNERSHIP: u8 = 5;
/// Byte offsets in vanilla's building style (`rva::FN_BUILDING_STYLE`).
const STYLE_MARKS: usize = 0x40;
const STYLE_MARKS_LEN: usize = 0x48;
const STYLE_OWNER_A: usize = 0x50;
const STYLE_OWNER_B: usize = 0x54;

/// The builders' colours of the marked buildings, for the style whose marks are at `marks`.
struct BuildingColours {
    /// `(board data, board len, marks len)`, when, and the marks they were worked out for.
    key: (usize, isize, i64),
    at_ms: u64,
    marks_copy: Vec<u8>,
    marks: usize,
    /// The building style call (`STYLE_GEN`) these colours were last checked against.
    generation: u64,
    colours: Vec<Option<Rgb>>,
}

static BUILDING_COLOURS: Mutex<Option<BuildingColours>> = Mutex::new(None);
/// Counts vanilla's building style calls. The colours are used only for the style call that
/// checked them last: the marks come from the per-frame temp allocator (`[ctx+0x10]` at
/// 0x1402119df), so their address alone does not tell one style from another (review T-49
/// finding 1).
static STYLE_GEN: AtomicU64 = AtomicU64::new(0);
/// The board key and marks the last worked-out colours were for: the restyle retries start afresh
/// only when these change, not on every vanilla recomputation (review T-49 finding 2).
type StyleInput = ((usize, isize, i64), Vec<u8>);
static LAST_STYLE_INPUT: Mutex<Option<StyleInput>> = Mutex::new(None);

/// Forget the builders' colours (outside a modded session, and when a session ends): vanilla 2P or
/// solo then colours every building as vanilla does.
pub fn clear_building_colours() {
    *BUILDING_COLOURS.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *LAST_STYLE_INPUT.lock().unwrap_or_else(|e| e.into_inner()) = None;
    UNKNOWN_SINCE_MS.store(0, Ordering::Relaxed);
    RESTYLE_TRIES.store(0, Ordering::Relaxed);
}
static ORIG_BUILDING_STYLE: AtomicUsize = AtomicUsize::new(0);
static ORIG_BUILDING_COLOR: AtomicUsize = AtomicUsize::new(0);
static LOGGED_STYLE: AtomicUsize = AtomicUsize::new(0);

fn ownership_view() -> bool {
    unsafe { *game::ptr_at::<u8>(rva::VIEW_MODE) == VIEW_OWNERSHIP }
}

/// The building's anchor in board coordinates (plus the world origin) and as stored.
unsafe fn anchor_points(b: usize) -> Option<((f32, f32), (f32, f32))> {
    unsafe {
        let data = *game::ptr_at::<*const [f32; 2]>(rva::BUILDING_ANCHORS);
        let len = *game::ptr_at::<i64>(rva::BUILDING_ANCHORS_LEN);
        if data.is_null() || b as i64 >= len || len > 10_000_000 {
            return None;
        }
        let [x, y] = *data.add(b);
        let [ox, oy] = *game::ptr_at::<[f32; 2]>(rva::WORLD_ORIGIN);
        (x.is_finite() && y.is_finite()).then_some(((x + ox, y + oy), (x, y)))
    }
}

/// Detour for the building style: after vanilla marked the buildings holding a player's unit,
/// work out each one's builder (the board line of the unit at its anchor) and keep their colours
/// for `detour_building_color`.
unsafe extern "C" fn detour_building_style(style: *mut u8, ctx: *mut c_void) {
    type FnStyle = unsafe extern "C" fn(*mut u8, *mut c_void);
    let orig: FnStyle = unsafe { std::mem::transmute(ORIG_BUILDING_STYLE.load(Ordering::Relaxed)) };
    unsafe { orig(style, ctx) };
    // Every style call, ours or not, makes the colours kept so far stale until checked again.
    let generation = STYLE_GEN.fetch_add(1, Ordering::Relaxed) + 1;
    if style.is_null() || !mod_session() || !ownership_view() {
        return;
    }
    let (marks, len) = unsafe { (*(style.add(STYLE_MARKS) as *const *const u8), *(style.add(STYLE_MARKS_LEN) as *const i64)) };
    if marks.is_null() || !(1..=10_000_000).contains(&len) {
        return;
    }
    if LOGGED_STYLE.swap(1, Ordering::Relaxed) == 0 {
        let (a, b) = unsafe { (*(style.add(STYLE_OWNER_A) as *const u32), *(style.add(STYLE_OWNER_B) as *const u32)) };
        let (h, g) = unsafe { (*game::ptr_at::<[f32; 4]>(rva::COL_COOP_HOST), *game::ptr_at::<[f32; 4]>(rva::COL_COOP_GUEST)) };
        mod_log!("Ownership View: building owner colours 0x{a:08x} / 0x{b:08x} (host {h:?}, guest {g:?}), {len} buildings.");
    }
    let marks_now = unsafe { std::slice::from_raw_parts(marks, len as usize) };
    let board_ptr = unsafe { game::ptr_at::<OdinSlice<u8>>(rva::LAST_BOARD) };
    let board_raw = unsafe { *board_ptr };
    let key = (board_raw.data as usize, board_raw.len, len);
    let now = crate::hooks::transport::now_ms();
    {
        let mut c = BUILDING_COLOURS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = c.as_mut()
            && c.key == key
            && c.marks_copy == marks_now
            && now.saturating_sub(c.at_ms) < 300
        {
            c.marks = marks as usize;
            c.generation = generation;
            return;
        }
    }
    let host = players_ui::is_host();
    let board = unsafe { players_ui::read_str(board_ptr) };
    let lines = players::unit_lines(&board);
    let own = unsafe { players_ui::owned_lines() };
    // (builder found, its colour): a co-op save's away or shared owner is found but has no
    // player colour, so vanilla's stays and the building is not retried as unknown.
    let found: Vec<(bool, Option<Rgb>)> = {
        let st = state::lock();
        let me = lockstep::local_player_id(&st);
        let lookup = players_ui::owner_lookup(&st, host, &own, me);
        marks_now
            .iter()
            .enumerate()
            .map(|(b, &m)| {
                if m != 1 && m != 2 {
                    return (false, None);
                }
                let Some(pts) = (unsafe { anchor_points(b) }) else { return (false, None) };
                // The unit stands within 0.05 of the anchor; its line is the nearest within 1.0.
                match players_ui::unit_builder(pts, &lines, &lookup) {
                    Some(owner) => (true, ((owner as usize) < MAX_SUPPORTED_PLAYERS).then(|| st.color_of(owner))),
                    None => (false, None),
                }
            })
            .collect()
    };
    let colours: Vec<Option<Rgb>> = found.iter().map(|f| f.1).collect();
    let marked = marks_now.iter().filter(|&&m| m == 1 || m == 2).count();
    let known = found.iter().filter(|f| f.0).count();
    if crate::logger::verbose() {
        mod_log!("Ownership View: {marked} building(s) hold a player's unit; builder known for {known}.");
    }
    // A changed board or set of marked buildings starts the retries afresh; vanilla recomputing
    // the same style (it does so on its own, 0x1404a5b90 and others) does not.
    {
        let mut last = LAST_STYLE_INPUT.lock().unwrap_or_else(|e| e.into_inner());
        let same = last.as_ref().is_some_and(|(k, m)| *k == key && m.as_slice() == marks_now);
        if !same {
            RESTYLE_TRIES.store(0, Ordering::Relaxed);
            *last = Some((key, marks_now.to_vec()));
        }
    }
    UNKNOWN_SINCE_MS.store(if known < marked { now.max(1) } else { 0 }, Ordering::Relaxed);
    *BUILDING_COLOURS.lock().unwrap_or_else(|e| e.into_inner()) = Some(BuildingColours {
        key,
        at_ms: now,
        marks_copy: marks_now.to_vec(),
        marks: marks as usize,
        generation,
        colours,
    });
}

/// When the last restyle left a marked building's builder unknown (0 = none), and how many
/// restyles the mod asked for since.
static UNKNOWN_SINCE_MS: AtomicU64 = AtomicU64::new(0);
static RESTYLE_TRIES: AtomicUsize = AtomicUsize::new(0);

/// Have vanilla recolour every building next frame (`rva::BUILDING_RESTYLE`), working the
/// builders out again. Game thread only (the map is drawn there).
unsafe fn request_restyle() {
    *BUILDING_COLOURS.lock().unwrap_or_else(|e| e.into_inner()) = None;
    unsafe { *game::ptr_at::<u8>(rva::BUILDING_RESTYLE) = 1 };
}

/// Once a frame (after the text pass): a building whose builder was not known yet (a guest can
/// get the host's owner map a moment after the board) is coloured again a few times
/// (`players::RESTYLE_WAITS_MS`).
pub fn restyle_tick(modded: bool) {
    if !modded {
        if BUILDING_COLOURS.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
            clear_building_colours();
        }
        UNKNOWN_SINCE_MS.store(0, Ordering::Relaxed);
        return;
    }
    if !ownership_view() {
        UNKNOWN_SINCE_MS.store(0, Ordering::Relaxed);
        return;
    }
    let since = UNKNOWN_SINCE_MS.load(Ordering::Relaxed);
    let now = crate::hooks::transport::now_ms();
    let tries = RESTYLE_TRIES.load(Ordering::Relaxed);
    if players::restyle_due(since, now, tries) {
        RESTYLE_TRIES.store(tries + 1, Ordering::Relaxed);
        UNKNOWN_SINCE_MS.store(now.max(1), Ordering::Relaxed);
        if crate::logger::verbose() {
            mod_log!("Ownership View: a builder is not known yet; recolouring the buildings (try {}).", tries + 1);
        }
        unsafe { request_restyle() };
    }
}

/// Detour for one building's colour: a marked building whose builder is known gets the builder's
/// colour (vanilla's alpha and its own darkening of selected buildings kept).
unsafe extern "C" fn detour_building_color(b: i64, style: *mut u8) -> u32 {
    type FnColor = unsafe extern "C" fn(i64, *mut u8) -> u32;
    let orig: FnColor = unsafe { std::mem::transmute(ORIG_BUILDING_COLOR.load(Ordering::Relaxed)) };
    if style.is_null() || b < 0 || !mod_session() || !ownership_view() {
        return unsafe { orig(b, style) };
    }
    let marks = unsafe { *(style.add(STYLE_MARKS) as *const usize) };
    let generation = STYLE_GEN.load(Ordering::Relaxed);
    let colour = {
        let c = BUILDING_COLOURS.lock().unwrap_or_else(|e| e.into_inner());
        c.as_ref()
            .filter(|c| c.generation == generation && c.marks == marks && marks != 0)
            .and_then(|c| c.colours.get(b as usize).copied().flatten())
    };
    let Some(colour) = colour else { return unsafe { orig(b, style) } };
    unsafe {
        let pa = style.add(STYLE_OWNER_A) as *mut u32;
        let pb = style.add(STYLE_OWNER_B) as *mut u32;
        let (a, bb) = (*pa, *pb);
        *pa = players::repack_keep_alpha(colour, a);
        *pb = players::repack_keep_alpha(colour, bb);
        let out = orig(b, style);
        *pa = a;
        *pb = bb;
        out
    }
}

// ---------------------------------------------------------------- main menu

static ORIG_MAIN_MENU: AtomicUsize = AtomicUsize::new(0);

/// Detour for the main menu's buttons: with three or more players the co-op button shows the
/// player count ("3P  CONNECTED") instead of a roster label cut at 16 bytes.
unsafe extern "C" fn detour_main_menu(ctx: *mut c_void) {
    unsafe { crate::hooks::steam_lobby::ensure_connect_timeout() };
    type FnMenu = unsafe extern "C" fn(*mut c_void);
    let orig: FnMenu = unsafe { std::mem::transmute(ORIG_MAIN_MENU.load(Ordering::Relaxed)) };
    let in_coop = unsafe { *game::ptr_at::<u8>(rva::COOP_PHASE) } != 0 && !state::vanilla_session();
    let label = if in_coop {
        let n = state::lock().peers.iter().filter(|p| ModState::is_player(p)).count();
        players::menu_roster_label(n)
    } else {
        None
    };
    match label {
        Some(l) => unsafe {
            crate::hooks::ui::begin_name_override(&l);
            orig(ctx);
            crate::hooks::ui::end_name_override();
        },
        None => unsafe { orig(ctx) },
    }
}

// ---------------------------------------------------------------- Ownership View legend

static ORIG_FILL_RECT: AtomicUsize = AtomicUsize::new(0);
static ORIG_DRAW_TEXT: AtomicUsize = AtomicUsize::new(0);
/// Absolute return addresses the legend stubs match (`rva::RET_LEGEND_*`); MAX = not matched.
static RET_YOU_SWATCH_ABS: AtomicUsize = AtomicUsize::new(usize::MAX);
static RET_PEER_SWATCH_ABS: AtomicUsize = AtomicUsize::new(usize::MAX);
static RET_PEER_TEXT_ABS: AtomicUsize = AtomicUsize::new(usize::MAX);

type FnFillRect = unsafe extern "C" fn(f32, f32, f32, f32, u32, *mut c_void);
type FnDrawText = unsafe extern "C" fn(*const OdinSlice<u8>, *const OdinSlice<OdinAny>, *mut c_void);

/// Odin's `any` (`FN_DRAW_TEXT`'s arguments).
#[repr(C)]
#[derive(Clone, Copy)]
struct OdinAny {
    data: *const c_void,
    id: u64,
}

/// Vanilla's light legend text colour (0x1403dc335..0x1403dc341).
const LEGEND_TEXT: Rgb = Rgb::new(0xdc, 0xdc, 0xe2);

/// Fill-rect (`game::fill_rect_addr`, called for every UI rectangle): only the legend's two owner
/// swatches are taken over, told apart by their return address; the Win64 arguments (four `f32` in
/// xmm0..xmm3, colour and context on the stack) go to the handler untouched.
#[unsafe(naked)]
unsafe extern "C" fn detour_fill_rect() {
    core::arch::naked_asm!(
        "mov rax, qword ptr [rsp]",
        "cmp rax, qword ptr [rip + {ret_you}]",
        "jne 2f",
        "jmp {you}",
        "2:",
        "cmp rax, qword ptr [rip + {ret_peer}]",
        "jne 3f",
        "jmp {peer}",
        "3:",
        "jmp qword ptr [rip + {orig}]",
        ret_you = sym RET_YOU_SWATCH_ABS,
        ret_peer = sym RET_PEER_SWATCH_ABS,
        you = sym legend_you_swatch,
        peer = sym legend_peer_swatch,
        orig = sym ORIG_FILL_RECT,
    );
}

/// Draw text (`FN_DRAW_TEXT`, called for all UI text): only the legend's partner label is taken
/// over, told apart by its return address.
#[unsafe(naked)]
unsafe extern "C" fn detour_draw_text() {
    core::arch::naked_asm!(
        "mov rax, qword ptr [rsp]",
        "cmp rax, qword ptr [rip + {ret_text}]",
        "jne 2f",
        "jmp {label}",
        "2:",
        "jmp qword ptr [rip + {orig}]",
        ret_text = sym RET_PEER_TEXT_ABS,
        label = sym legend_peer_text,
        orig = sym ORIG_DRAW_TEXT,
    );
}

/// The other players in roster order (by id), with their names and colours.
fn other_players(st: &ModState, me: u8) -> Vec<(String, Rgb)> {
    let mut ids: Vec<u8> = st.peers.iter().filter(|p| ModState::is_player(p) && p.player_id != me).map(|p| p.player_id).collect();
    ids.sort_unstable();
    ids.into_iter().map(|p| (st.name_of(p), st.color_of(p))).collect()
}

/// The legend's "YOU" swatch in this player's colour (vanilla: the host's or the guests' colour).
unsafe extern "C" fn legend_you_swatch(x0: f32, y0: f32, x1: f32, y1: f32, abgr: u32, ctx: *mut c_void) {
    let fill: FnFillRect = unsafe { std::mem::transmute(ORIG_FILL_RECT.load(Ordering::Relaxed)) };
    let abgr = if mod_session() && ownership_view() {
        let st = state::lock();
        players::repack_keep_alpha(st.color_of(lockstep::local_player_id(&st)), abgr)
    } else {
        abgr
    };
    unsafe { fill(x0, y0, x1, y1, abgr, ctx) };
}

/// The legend's partner swatch: one stripe per other player, each in its colour (the height
/// view's swatch, which shares the call, is left alone).
unsafe extern "C" fn legend_peer_swatch(x0: f32, y0: f32, x1: f32, y1: f32, abgr: u32, ctx: *mut c_void) {
    let fill: FnFillRect = unsafe { std::mem::transmute(ORIG_FILL_RECT.load(Ordering::Relaxed)) };
    let others: Vec<Rgb> = if mod_session() && ownership_view() {
        let st = state::lock();
        other_players(&st, lockstep::local_player_id(&st)).into_iter().map(|(_, c)| c).collect()
    } else {
        Vec::new()
    };
    let stripes = players::swatch_stripes(x0, x1, others.len());
    if stripes.is_empty() {
        unsafe { fill(x0, y0, x1, y1, abgr, ctx) };
        return;
    }
    for ((a, b), c) in stripes.into_iter().zip(others) {
        unsafe { fill(a, y0, b, y1, players::repack_keep_alpha(c, abgr), ctx) };
    }
}

/// The string an `FN_DRAW_TEXT` call prints when it is one `string` argument.
unsafe fn single_string_arg(args: *const OdinSlice<OdinAny>) -> Option<String> {
    if args.is_null() {
        return None;
    }
    let a = unsafe { *args };
    if a.len != 1 || a.data.is_null() {
        return None;
    }
    let any = unsafe { &*a.data };
    (any.id == game::TYPEID_STRING && !any.data.is_null()).then(|| unsafe { players_ui::read_str(any.data.cast()) })
}

/// The legend's partner label: with three or more players it is the roster label ("Ryla, Alex
/// (3P)"), drawn here name by name in each player's colour from vanilla's text position
/// (`rva::TEXT_POS`, 16-pixel units). Anything else is drawn by vanilla.
unsafe extern "C" fn legend_peer_text(fmt: *const OdinSlice<u8>, args: *const OdinSlice<OdinAny>, ctx: *mut c_void) {
    let draw: FnDrawText = unsafe { std::mem::transmute(ORIG_DRAW_TEXT.load(Ordering::Relaxed)) };
    let runs = if mod_session() && ownership_view() {
        unsafe { single_string_arg(args) }.and_then(|label| {
            let st = state::lock();
            let others = other_players(&st, lockstep::local_player_id(&st));
            players::legend_runs(&label, &others, others.len() + 1, LEGEND_TEXT)
        })
    } else {
        None
    };
    let Some(runs) = runs else {
        unsafe { draw(fmt, args, ctx) };
        return;
    };
    let [tx, ty] = unsafe { *game::ptr_at::<[f32; 2]>(rva::TEXT_POS) };
    let (mut x, y) = (tx * 16.0, ty * 16.0);
    let mut texts = Vec::with_capacity(runs.len());
    for (s, c) in runs {
        let w = unsafe { text_width(ctx, &s) };
        texts.push(Text { x, y, text: s, rgb: (c.r, c.g, c.b), align: Align::Left });
        x += w;
    }
    unsafe { draw_texts(ctx, &texts) };
}

/// The legend hooks, all three pieces or none: fill-rect (found through vanilla's cursor ring,
/// `game::fill_rect_addr`, before any hook changes its first bytes) and `FN_DRAW_TEXT`, each only
/// when vanilla's calls still return where the stubs look.
unsafe fn install_legend() -> Result<usize, String> {
    let base = game::base();
    let fill = game::fill_rect_addr().ok_or("fill-rect not found")?;
    let draw = base + rva::FN_DRAW_TEXT;
    for (ret, target, what) in [
        (rva::RET_LEGEND_YOU_SWATCH, fill, "YOU swatch"),
        (rva::RET_LEGEND_PEER_SWATCH, fill, "partner swatch"),
        (rva::RET_LEGEND_PEER_TEXT, draw, "partner label"),
    ] {
        if unsafe { game::call_target(ret) } != Some(target) {
            return Err(format!("the legend's {what} at RVA 0x{ret:x} is not the expected call"));
        }
    }
    RET_YOU_SWATCH_ABS.store(base + rva::RET_LEGEND_YOU_SWATCH, Ordering::SeqCst);
    RET_PEER_SWATCH_ABS.store(base + rva::RET_LEGEND_PEER_SWATCH, Ordering::SeqCst);
    RET_PEER_TEXT_ABS.store(base + rva::RET_LEGEND_PEER_TEXT, Ordering::SeqCst);
    let made = unsafe {
        crate::hooks::create_group(&[
            (fill - base, detour_fill_rect as *mut c_void, &ORIG_FILL_RECT, "fill_rect"),
            (rva::FN_DRAW_TEXT, detour_draw_text as *mut c_void, &ORIG_DRAW_TEXT, "draw_text"),
        ])
    };
    if made.is_err() {
        for r in [&RET_YOU_SWATCH_ABS, &RET_PEER_SWATCH_ABS, &RET_PEER_TEXT_ABS] {
            r.store(usize::MAX, Ordering::SeqCst);
        }
    }
    made
}

/// All five or none (`hooks::create_group`), then the legend's two (optional: without them the
/// legend keeps vanilla's two colours).
pub unsafe fn install() -> Result<usize, String> {
    let n = unsafe {
        crate::hooks::create_group(&[
            (rva::FN_COOP_PING_SEND, detour_ping_send as *mut c_void, &ORIG_PING_SEND, "coop_ping_send"),
            (rva::FN_STATS_PANEL_DRAW, detour_stats_panel_draw as *mut c_void, &ORIG_STATS_PANEL_DRAW, "stats_panel_draw"),
            (rva::FN_BUILDING_STYLE, detour_building_style as *mut c_void, &ORIG_BUILDING_STYLE, "building_style"),
            (rva::FN_BUILDING_COLOR, detour_building_color as *mut c_void, &ORIG_BUILDING_COLOR, "building_color"),
            (rva::FN_MAIN_MENU, detour_main_menu as *mut c_void, &ORIG_MAIN_MENU, "main_menu"),
        ])?
    };
    match unsafe { install_legend() } {
        Ok(m) => Ok(n + m),
        Err(e) => {
            mod_log!("WARN: Ownership View legend hooks not installed ({e}); the legend keeps vanilla's two colours.");
            Ok(n)
        }
    }
}
