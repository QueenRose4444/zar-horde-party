//! Settings > MODS: a page in the game's own settings screen, built from its own widgets.
//!
//! Hooks (`hooks::settings_page`): the layout adds a MODS tab row under GAME FILES and, while the
//! page is open (tab 9), replaces the tab's content with ours; the menu dispatcher sends our
//! actions (0xE0..0xFE) here; the settings draw adds the free text (setting names, values, notes)
//! after the game drew its widgets. Everything a player changes is written to the mod's ini at
//! once and applied through the mod's own path (More Players: the hot-reload path).

pub mod ui;

use std::ffi::{c_void, CString};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::SystemTime;

use crate::game::{self, rva};
use crate::mod_log;
use crate::modkit::more_players;
use crate::modkit::registry::{self, Backend, Status};
use crate::modkit::settings::{Kind, SettingDef};
use crate::state;
use ui::{Align, Text, Widget};

// Page geometry, in the settings screen's pixels (vanilla: tab rows 36 high on a 42 pitch; content
// rows 34 high on a 40 pitch (the GAMEPLAY toggles, from the widget dump); `<` `>` 40 wide with the value centred between them).
const TOP: f32 = 72.0;
const SELECTOR_H: f32 = 36.0;
const SELECTOR_GAP: f32 = 10.0;
const ROW_H: f32 = 34.0;
const ROW_PITCH: f32 = 40.0;
const ARROW_W: f32 = 40.0;
const VALUE_W: f32 = 230.0;
const TEXT_DY: f32 = 9.0;
const TEXT_PAD: f32 = 8.0;
const NOTE_PITCH: f32 = 26.0;
/// Lines of one wrapped text (vanilla's two-line descriptions are 24 apart).
const WRAP_PITCH: f32 = 24.0;
/// Vanilla writes its key hints ("[Esc] back  [Tab] next tab") this far above the bottom of the
/// screen (the settings draw, 0x1402dfa03: `(height - 44) / 16`); the page's footer line goes one
/// wrapped line above them, and the notes must end there.
const KEY_HINTS_FROM_BOTTOM: f32 = 44.0;
/// The footer row on a 720-pixel-high UI (1280x720 at 100%), when the game's size can't be read.
const FOOTER_Y_720: f32 = 720.0 - KEY_HINTS_FROM_BOTTOM - WRAP_PITCH;
/// Rows that fit above the notes (10 rows use 20 of the 30 page action ids).
const MAX_ROWS: usize = 10;

#[derive(Clone, Copy, Debug)]
enum PageAction {
    Select(usize),
    Step { row: usize, dir: i32 },
}

struct Page {
    selected: usize,
    /// Values of the selected mod's settings, as its ini spells them.
    values: Vec<String>,
    values_for: Option<usize>,
    stamp: Option<SystemTime>,
    last_check_ms: u64,
    /// Why the values can't be changed right now (co-op guest), shown as a note.
    read_only: Option<String>,
    /// Extra notes from the value source (More Players: the money line).
    info: Vec<(String, (u8, u8, u8))>,
    /// Last config read from `zar-more-players.ini`, so the money summary updates dynamically with
    /// the current stage's solo grant even when the ini has not changed (D-23).
    last_cfg: Option<crate::config::ModConfig>,
    /// The last save problem, shown in red.
    error: Option<String>,
    /// Why the selected mod's ini can't be read (it exists but is not UTF-8, is locked, ...).
    /// Shown in red; every row is greyed out and nothing is saved until it reads again, so an
    /// unreadable ini is never replaced (review finding 1).
    load_error: Option<String>,
    actions: Vec<(u8, PageAction)>,
    texts: Vec<Text>,
    /// Tabs whose stock widget list was written to the debug log (calibration aid).
    dumped: u32,
    warned: bool,
}

static PAGE: Mutex<Page> = Mutex::new(Page {
    selected: 0,
    values: Vec::new(),
    values_for: None,
    stamp: None,
    last_check_ms: 0,
    read_only: None,
    info: Vec::new(),
    last_cfg: None,
    error: None,
    load_error: None,
    actions: Vec::new(),
    texts: Vec::new(),
    dumped: 0,
    warned: false,
});

fn page() -> std::sync::MutexGuard<'static, Page> {
    PAGE.lock().unwrap_or_else(|e| e.into_inner())
}

fn now_ms() -> u64 {
    unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount64() }
}

fn game_dir() -> PathBuf {
    state::lock().game_dir.clone()
}

/// `(in a co-op session, this machine is a guest)`.
fn coop_role() -> (bool, bool) {
    let phase = unsafe { *game::ptr_at::<u8>(rva::COOP_PHASE) };
    let side = unsafe { *game::ptr_at::<u8>(rva::COOP_SIDE) };
    (phase != 0, phase != 0 && side != 0)
}

fn mtime(p: &std::path::Path) -> Option<SystemTime> {
    std::fs::metadata(p).and_then(|m| m.modified()).ok()
}

/// Reload the selected mod's values when the mod, the ini or the co-op role changed (at most every
/// 300 ms while the page is open).
fn refresh_values(pg: &mut Page) {
    let now = now_ms();
    let forced = pg.values_for != Some(pg.selected);
    if !forced && now.saturating_sub(pg.last_check_ms) < 300 {
        return;
    }
    pg.last_check_ms = now;
    let (in_session, guest) = coop_role();
    let mods = registry::lock();
    let Some(m) = mods.get(pg.selected) else { return };
    match &m.backend {
        Backend::MorePlayers => {
            let show_money = m.settings.iter().any(|s| s.key == "money_mode");
            let solo_grant = crate::hooks::planning::solo_stage_grant();
            if guest {
                let (cfg, modded) = {
                    let st = state::lock();
                    // The host's settings, with this player's own colour (a personal row).
                    let mut cfg = st.session_config.clone();
                    cfg.my_color = st.local_config.my_color;
                    (cfg, st.host_modded)
                };
                pg.values = more_players::values_for(&m.settings, &cfg);
                // One line each (49 characters fit), so the notes end above the key hints.
                pg.read_only = Some(if state::vanilla_session() || modded == Some(false) {
                    "The host has no More Players: vanilla 2P rules.".into()
                } else {
                    "Host's settings, read only (My colour is yours).".into()
                });
                pg.info.clear();
                if show_money {
                    pg.info.push((more_players::money_summary(&cfg, solo_grant), ui::GREY));
                    // A host without this mod (or an older one) gives vanilla SP.
                    let sp = if state::vanilla_session() || modded == Some(false) { 0 } else { cfg.sp_coop_bonus_percent };
                    pg.info.push((more_players::sp_summary(sp), ui::GREY));
                }
                // The host gave this player's pick to someone who joined first: say what it shows as.
                let note = {
                    let st = state::lock();
                    st.my_colour_note(crate::hooks::lockstep::local_player_id(&st))
                };
                if let Some(n) = note {
                    pg.info.push((n, ui::YELLOW));
                }
                pg.stamp = None;
                pg.load_error = None;
            } else {
                let path = crate::paths::config_path(&game_dir());
                let stamp = mtime(&path);
                let stale = pg.load_error.is_some() || pg.read_only.is_some() || pg.values.is_empty();
                if forced || stamp != pg.stamp || stale {
                    match crate::ini_edit::read_file(&path) {
                        Ok(text) => {
                            let cfg = text.map(|t| crate::config::ModConfig::parse(&t)).unwrap_or_default();
                            pg.values = more_players::values_for(&m.settings, &cfg);
                            pg.last_cfg = Some(cfg);
                            pg.load_error = None;
                        }
                        Err(e) => {
                            if pg.values_for != Some(pg.selected) || pg.values.is_empty() {
                                pg.values = more_players::values_for(&m.settings, &crate::config::ModConfig::default());
                                pg.last_cfg = None;
                            }
                            note_load_error(pg, e);
                        }
                    }
                    pg.stamp = stamp;
                }
                pg.read_only = None;
                pg.info.clear();
                if show_money
                    && let Some(cfg) = &pg.last_cfg
                {
                    pg.info.push((more_players::money_summary(cfg, solo_grant), ui::GREY));
                    pg.info.push((more_players::sp_summary(cfg.sp_coop_bonus_percent), ui::GREY));
                }
                if in_session {
                    pg.info.push(("Hosting: changes apply now, for everyone.".into(), ui::GREY));
                }
            }
        }
        Backend::Ini { path, .. } => {
            let stamp = mtime(path);
            if forced || stamp != pg.stamp || pg.values.is_empty() || pg.load_error.is_some() {
                let read = crate::ini_edit::read_file(path);
                if read.is_ok() || pg.values_for != Some(pg.selected) || pg.values.is_empty() {
                    // On a read error the rows show the defaults (greyed out), never saved.
                    let text = read.as_ref().ok().cloned().flatten().unwrap_or_default();
                    pg.values = m
                        .settings
                        .iter()
                        .map(|d| d.effective(crate::ini_edit::get(&text, &d.section, &d.key).as_deref()))
                        .collect();
                }
                match read {
                    Ok(_) => pg.load_error = None,
                    Err(e) => note_load_error(pg, e),
                }
                pg.stamp = stamp;
            }
            pg.read_only = None;
            pg.info.clear();
        }
        Backend::None => {
            pg.values.clear();
            pg.read_only = None;
            pg.load_error = None;
            pg.info.clear();
        }
    }
    pg.values_for = Some(pg.selected);
}

/// Keep a read error for the page (logged once per new message).
/// Where the footer line goes: one wrapped line above vanilla's key hints, which follow the
/// bottom of the screen in UI pixels (1036 at 1080p 100%, 779 at 1080p on a 150% monitor). A
/// fixed row (it was 652, right for 1280x720 only) dropped notes and the footer that fitted.
fn footer_y() -> f32 {
    unsafe { ui::ui_size() }.map_or(FOOTER_Y_720, |(_, h)| footer_y_for(h))
}

fn footer_y_for(ui_height: f32) -> f32 {
    (ui_height - KEY_HINTS_FROM_BOTTOM - WRAP_PITCH).max(0.0)
}

fn note_load_error(pg: &mut Page, e: String) {
    let msg = format!("{e}. Nothing is saved until the file can be read again.");
    if pg.load_error.as_deref() != Some(msg.as_str()) {
        mod_log!("Mods page: {msg}");
        pg.load_error = Some(msg);
    }
}

/// Which notes to show, for notes of `(lines, droppable)` starting at `start_y`: all of them when
/// the last line starts at `last_y` or above; else droppable ones are left out, last first, until
/// they fit (notes that are not droppable always stay).
fn fit_notes(notes: &[(usize, bool)], start_y: f32, last_y: f32) -> Vec<bool> {
    let last_line = |keep: &[bool]| {
        let mut y = start_y;
        let mut last = f32::NEG_INFINITY;
        for (&(lines, _), _) in notes.iter().zip(keep).filter(|(_, k)| **k) {
            last = y + lines.saturating_sub(1) as f32 * WRAP_PITCH;
            y = last + NOTE_PITCH;
        }
        last
    };
    let mut keep = vec![true; notes.len()];
    for i in (0..notes.len()).rev() {
        if last_line(&keep) <= last_y {
            break;
        }
        if notes[i].1 {
            keep[i] = false;
        }
    }
    keep
}

/// `text` split at spaces into lines no wider than `max_w` pixels (a single longer word is cut).
unsafe fn wrap(ctx: *mut c_void, text: &str, max_w: f32) -> Vec<String> {
    wrap_with(text, |s| unsafe { ui::text_width(ctx, s) } <= max_w)
}

/// `text` split at spaces into lines that `fits`. A single word that does not fit on a line is
/// cut, after its last `\` or `/` that fits when it has one (a file path then breaks between
/// folders, not inside a folder name), else after the last character that fits.
fn wrap_with(text: &str, fits: impl Fn(&str) -> bool) -> Vec<String> {
    let mut lines = Vec::new();
    let mut cur = String::new();
    for word in text.split(' ') {
        let candidate = if cur.is_empty() { word.to_string() } else { format!("{cur} {word}") };
        if fits(&candidate) || cur.is_empty() {
            cur = candidate;
        } else {
            lines.push(std::mem::take(&mut cur));
            cur = word.to_string();
        }
        while !fits(&cur) && cur.chars().count() > 1 {
            // One word wider than the line: cut it.
            let mut head: String = cur.clone();
            while !fits(&head) && head.chars().count() > 1 {
                head.pop();
            }
            if let Some(i) = head.rfind(['\\', '/']).filter(|&i| i > 0 && i + 1 < head.len()) {
                head.truncate(i + 1);
            }
            let rest = cur[head.len()..].to_string();
            lines.push(head);
            cur = rest;
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    lines
}

/// Width of the value column between `<` and `>` so the longest value label on the tab fits with
/// padding without colliding with the arrow buttons or the row labels on the left (B6).
fn value_col_width(min_value_w: f32, max_val_text_w: f32, max_label_text_w: f32, content_w: f32) -> f32 {
    let want = (max_val_text_w + 2.0 * TEXT_PAD).max(min_value_w);
    let available = (content_w - max_label_text_w - 2.0 * TEXT_PAD - 2.0 * ARROW_W - 12.0).max(min_value_w);
    want.min(available)
}

fn button(x0: f32, y0: f32, x1: f32, y1: f32, action: u8, label: crate::game::OdinSlice<u8>, rgba: [f32; 4], disabled: bool) -> Widget {
    let mut w = ui::blank();
    w.x0 = x0;
    w.y0 = y0;
    w.x1 = x1;
    w.y1 = y1;
    w.kind = ui::KIND_BUTTON;
    w.action = action;
    w.label = label;
    w.rgba = rgba;
    w.disabled = u8::from(disabled);
    w
}

struct Builder {
    widgets: Vec<Widget>,
    texts: Vec<Text>,
    actions: Vec<(u8, PageAction)>,
    next: u8,
    out_of_actions: bool,
}

impl Builder {
    fn action(&mut self, a: PageAction) -> Option<u8> {
        if self.next > ui::ACT_PAGE_LAST {
            self.out_of_actions = true;
            return None;
        }
        let id = self.next;
        self.next += 1;
        self.actions.push((id, a));
        Some(id)
    }

    fn text(&mut self, x: f32, y: f32, text: impl Into<String>, rgb: (u8, u8, u8), align: Align) {
        self.texts.push(Text { x, y, text: text.into(), rgb, align });
    }
}

/// The page's widgets for content box `left..right` (texts and actions go to `PAGE`).
unsafe fn build(ctx: *mut c_void, left: f32, right: f32) -> Vec<Widget> {
    let mut pg = page();
    let count = registry::lock().len();
    if pg.selected >= count {
        pg.selected = 0;
    }
    refresh_values(&mut pg);
    let mut b = Builder { widgets: Vec::new(), texts: Vec::new(), actions: Vec::new(), next: ui::ACT_PAGE_FIRST, out_of_actions: false };
    let mods = registry::lock();
    if mods.is_empty() {
        b.text(left + TEXT_PAD, TOP + TEXT_DY, "No mods are loaded.", ui::GREY, Align::Left);
        pg.texts = b.texts;
        pg.actions = b.actions;
        return b.widgets;
    }

    // Selector: one button per mod, like the tab column but in a row (wraps when it is full).
    let (mut x, mut y) = (left, TOP);
    for (i, m) in mods.iter().enumerate() {
        let w = (unsafe { ui::text_width(ctx, &m.name_upper) } + 32.0).max(120.0);
        if x > left && x + w > right {
            x = left;
            y += SELECTOR_H + 6.0;
        }
        let Some(id) = b.action(PageAction::Select(i)) else { break };
        let rgba = if i == pg.selected { ui::RGBA_TAB_SELECTED } else { ui::RGBA_TAB };
        b.widgets.push(button(x, y, x + w, y + SELECTOR_H, id, ui::label_borrowed(&m.name_upper), rgba, false));
        x += w + SELECTOR_GAP;
    }
    y += SELECTOR_H + 14.0;

    let m = &mods[pg.selected];
    let mut head = m.name.clone();
    if !m.version.is_empty() {
        head.push_str(&format!(" v{}", m.version));
    }
    b.text(left + TEXT_PAD, y + 4.0, head, ui::GREEN, Align::Left);
    y += NOTE_PITCH;
    let max_w = right - left - 2.0 * TEXT_PAD;
    let mut info: Vec<(String, (u8, u8, u8))> = Vec::new();
    if !m.description.is_empty() {
        info.push((m.description.clone(), ui::GREY));
    }
    match &m.status {
        Status::Failed(why) => info.push((format!("{} failed to load: {why}", m.file), ui::RED)),
        _ => info.push((format!("File: {}", m.file), ui::GREY)),
    }
    for (line, rgb) in info {
        for part in unsafe { wrap(ctx, &line, max_w) } {
            b.text(left + TEXT_PAD, y + 4.0, part, rgb, Align::Left);
            y += WRAP_PITCH;
        }
    }
    y += 12.0;

    // Settings rows.
    let read_only = pg.read_only.is_some();
    let unreadable = pg.load_error.is_some();
    let value_of = |key: &str| -> Option<&str> {
        m.settings.iter().position(|d| d.key == key).and_then(|i| pg.values.get(i)).map(String::as_str)
    };
    let (mut max_val_w, mut max_label_w) = (0.0f32, 0.0f32);
    for (row, def) in m.settings.iter().enumerate().take(MAX_ROWS) {
        if matches!(def.kind, Kind::Toggle) {
            continue;
        }
        max_label_w = max_label_w.max(unsafe { ui::text_width(ctx, &def.label) });
        if let Kind::Choice(choices) = &def.kind {
            for c in choices {
                max_val_w = max_val_w.max(unsafe { ui::text_width(ctx, &c.label) });
            }
        }
        if let Some(raw) = pg.values.get(row) {
            max_val_w = max_val_w.max(unsafe { ui::text_width(ctx, &def.display(raw)) });
        }
    }
    let value_w = value_col_width(VALUE_W, max_val_w, max_label_w, right - left);
    let arrow_l = right - ARROW_W - value_w - ARROW_W;
    let arrow_r = right - ARROW_W;
    let value_x = arrow_l + ARROW_W + value_w / 2.0;
    for (row, def) in m.settings.iter().enumerate().take(MAX_ROWS) {
        let Some(raw) = pg.values.get(row).cloned() else { break };
        let active = def.active_when.as_ref().is_none_or(|w| w.matches(value_of(w.key())));
        let personal = matches!(m.backend, Backend::MorePlayers) && more_players::is_personal(&def.key);
        let enabled = active && (!read_only || personal) && !unreadable;
        let (label_rgb, mut value_rgb) = if enabled { (ui::WHITE, ui::YELLOW) } else { (ui::GREY, ui::GREY) };
        if personal && let Some(c) = more_players::swatch(&raw) {
            value_rgb = (c.r, c.g, c.b);
        }
        match def.kind {
            Kind::Toggle => {
                let Some(id) = b.action(PageAction::Step { row, dir: 1 }) else { break };
                let mut w = button(left, y, right, y + ROW_H, id, ui::label_borrowed(&def.label), [0.0; 4], !enabled);
                w.kind = ui::KIND_TOGGLE;
                w.on = u8::from(crate::modkit::settings::parse_bool(&raw).unwrap_or(false));
                b.widgets.push(w);
            }
            Kind::Choice(_) | Kind::Number(_) => {
                b.text(left + TEXT_PAD, y + TEXT_DY, def.label.clone(), label_rgb, Align::Left);
                b.text(value_x, y + TEXT_DY, def.display(&raw), value_rgb, Align::Center);
                for (dir, x0, label) in [(-1, arrow_l, "<"), (1, arrow_r, ">")] {
                    let Some(id) = b.action(PageAction::Step { row, dir }) else { break };
                    let off = !enabled || !def.can_step(&raw, dir);
                    b.widgets.push(button(x0, y, x0 + ARROW_W, y + ROW_H, id, ui::label_of(label), ui::RGBA_GREEN, off));
                }
            }
        }
        y += ROW_PITCH;
    }

    // Notes: `(text, colour, droppable)`. The vanilla key hints ("[Esc] back  [Tab] next tab") sit
    // on the row below `footer_y()`, so notes that would reach it drop the droppable ones first.
    y += 6.0;
    let mut notes: Vec<(String, (u8, u8, u8), bool)> = pg.info.iter().map(|(t, c)| (t.clone(), *c, false)).collect();
    if let Some(r) = &pg.read_only {
        notes.push((r.clone(), ui::YELLOW, false));
    }
    match &m.backend {
        Backend::MorePlayers => notes.push(("Saved in mods/configs/zar-more-players.ini".into(), ui::GREY, true)),
        Backend::Ini { path, .. } => {
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            notes.push((format!("Saved in mods/configs/{name}"), ui::GREY, true));
        }
        Backend::None if matches!(m.status, Status::Failed(_)) => {}
        Backend::None => notes.push(("This mod has no settings on this page.".into(), ui::GREY, true)),
    }
    if m.settings.len() > MAX_ROWS {
        notes.push((format!("{} more setting(s): edit the ini.", m.settings.len() - MAX_ROWS), ui::GREY, false));
    }
    if let Some(e) = &pg.load_error {
        notes.push((e.clone(), ui::RED, false));
    }
    if let Some(e) = &pg.error {
        notes.push((e.clone(), ui::RED, false));
    }
    let wrapped: Vec<(Vec<String>, (u8, u8, u8), bool)> =
        notes.into_iter().map(|(n, rgb, d)| (unsafe { wrap(ctx, &n, max_w) }, rgb, d)).collect();
    let shape: Vec<(usize, bool)> = wrapped.iter().map(|(parts, _, d)| (parts.len(), *d)).collect();
    let footer = footer_y();
    let keep = fit_notes(&shape, y, footer);
    for ((parts, rgb, _), kept) in wrapped.into_iter().zip(keep) {
        if !kept {
            continue;
        }
        let count = parts.len();
        for (i, part) in parts.into_iter().enumerate() {
            b.text(left + TEXT_PAD, y, part, rgb, Align::Left);
            y += if i + 1 < count { WRAP_PITCH } else { NOTE_PITCH };
        }
    }
    drop(mods);

    let (loaded, failed) = registry::load_counts();
    let footer_text = if loaded + failed == 0 {
        "Add mods: DLLs in mods/, .asi plugins in scripts/".to_string()
    } else if failed == 0 {
        format!("{loaded} mod file(s) loaded from mods/ and scripts/")
    } else {
        format!("{loaded} loaded, {failed} failed: see mods/logs/mod-loader.log")
    };
    // Only where it clears the key hints (seen at 1280x720 on a guest's read-only page, where it
    // was written over them); a failed file is listed in red in the row of mods anyway.
    if y <= footer {
        b.text(left + TEXT_PAD, footer, footer_text, if failed > 0 { ui::RED } else { ui::GREY }, Align::Left);
    }

    if b.out_of_actions && !pg.warned {
        pg.warned = true;
        mod_log!("Mods page: more buttons than free action ids; some rows are not shown.");
    }
    pg.texts = b.texts;
    pg.actions = b.actions;
    b.widgets
}

/// Log a tab's stock widget list once (debug log only): rectangles, kinds, actions and colours,
/// so the page geometry can be checked against vanilla after a game update.
unsafe fn dump_once(tab: u8, items: &[Widget]) {
    if !crate::logger::verbose() || tab >= 32 {
        return;
    }
    {
        let mut pg = page();
        if pg.dumped & (1 << tab) != 0 {
            return;
        }
        pg.dumped |= 1 << tab;
    }
    mod_log!("Settings tab {tab}: {} widgets", items.len());
    for (i, w) in items.iter().enumerate() {
        let label = String::from_utf8_lossy(unsafe { w.label.as_slice() }).into_owned();
        mod_log!(
            "  [{i:2}] kind {} act 0x{:02x} ({:.0},{:.0})-({:.0},{:.0}) on {} val {:.2} rgba ({:.2},{:.2},{:.2},{:.2}) dis {} \"{label}\"",
            w.kind, w.action, w.x0, w.y0, w.x1, w.y1, w.on, w.value, w.rgba[0], w.rgba[1], w.rgba[2], w.rgba[3], w.disabled
        );
    }
}

/// After the game's layout: add the MODS tab row and, when the page is open, our page in place of
/// the stock tab content. `open` = the tab was 9 (the original ran with tab 1).
pub unsafe fn after_layout(ctx: *mut c_void, open: bool) {
    let list = unsafe { ui::widgets() };
    if list.data.is_null() || list.len <= 0 {
        return;
    }
    let len = list.len as usize;
    let items = unsafe { std::slice::from_raw_parts_mut(list.data, len) };
    let find = |act: u8| items.iter().position(|w| w.kind == ui::KIND_BUTTON && w.action == act);
    let (Some(back), Some(gf)) = (find(ui::ACT_BACK), find(ui::ACT_TAB_GAME_FILES)) else {
        let mut pg = page();
        if !pg.warned {
            pg.warned = true;
            mod_log!("Mods page: BACK or GAME FILES row not found in the settings list; no MODS tab.");
        }
        return;
    };
    if !open {
        unsafe { dump_once(ui::tab(), items) };
    }
    // The page keeps the list up to BACK; GAME FILES must be in that part (review finding 8).
    if open && gf > back {
        let mut pg = page();
        if !pg.warned {
            pg.warned = true;
            mod_log!("Mods page: GAME FILES comes after BACK in the settings list; page not shown.");
        }
        return;
    }
    let pitch = if gf > 0 && (ui::ACT_TAB_FIRST..=ui::ACT_TAB_ADMIN).contains(&items[gf - 1].action) {
        items[gf].y0 - items[gf - 1].y0
    } else {
        42.0
    };

    let mut len = len;
    let mut page_widgets = Vec::new();
    if open {
        // Content box from the AUDIO page's full-width toggle row; else vanilla's 1280-wide numbers.
        let (left, right) = items[back + 1..]
            .iter()
            .find(|w| w.kind == ui::KIND_TOGGLE && w.x1 - w.x0 > 400.0)
            .map(|w| (w.x0, w.x1))
            .unwrap_or((items[back].x0 + 344.0, items[back].x0 + 1144.0));
        len = back + 1;
        for w in items[..len].iter_mut() {
            if w.action == ui::ACT_TAB_AUDIO {
                w.rgba = ui::RGBA_TAB;
            }
        }
        list.len = len as isize;
        page_widgets = unsafe { build(ctx, left, right) };
    }

    if !unsafe { ui::reserve(len + 1 + page_widgets.len(), ctx) } {
        return;
    }
    let list = unsafe { ui::widgets() };
    let p = list.data;
    let Some(tail) = len.checked_sub(gf + 1) else { return };
    unsafe {
        // Insert the MODS row right after GAME FILES; later tab rows (ADMIN) move down one row.
        std::ptr::copy(p.add(gf + 1), p.add(gf + 2), tail);
        let mut row = *p.add(gf);
        row.action = ui::ACT_OPEN_MODS;
        row.label = ui::label_of("MODS");
        row.y0 += pitch;
        row.y1 += pitch;
        row.rgba = if open { ui::RGBA_TAB_SELECTED } else { ui::RGBA_TAB };
        row.disabled = 0;
        *p.add(gf + 1) = row;
        len += 1;
        for i in gf + 2..len {
            let w = &mut *p.add(i);
            if w.kind == ui::KIND_BUTTON && w.action == ui::ACT_TAB_ADMIN {
                w.y0 += pitch;
                w.y1 += pitch;
            }
        }
        for w in &page_widgets {
            *p.add(len) = *w;
            len += 1;
        }
        list.len = len as isize;
    }
}

/// A click on one of our widgets (0xE0..0xFE) while the settings screen is open.
pub unsafe fn on_action(action: u8) {
    if action == ui::ACT_OPEN_MODS {
        unsafe { ui::set_tab(ui::MODS_TAB) };
        let mut pg = page();
        pg.values_for = None;
        pg.error = None;
        return;
    }
    if unsafe { ui::tab() } != ui::MODS_TAB {
        return;
    }
    let act = page().actions.iter().find(|(id, _)| *id == action).map(|(_, a)| *a);
    match act {
        Some(PageAction::Select(i)) => {
            let mut pg = page();
            if pg.selected != i {
                pg.selected = i;
                pg.values_for = None;
                pg.error = None;
            }
        }
        Some(PageAction::Step { row, dir }) => apply_step(row, dir),
        None => {}
    }
}

/// What a press changes, collected under the locks and used after they are released.
struct Change {
    mod_name: String,
    def: SettingDef,
    old: String,
    new: String,
    target: Target,
}

enum Target {
    MorePlayers,
    Ini { path: PathBuf, changed: Option<crate::modkit::abi::SettingsChanged> },
}

fn apply_step(row: usize, dir: i32) {
    let change = {
        let pg = page();
        let mods = registry::lock();
        let Some(m) = mods.get(pg.selected) else { return };
        let (Some(def), Some(old)) = (m.settings.get(row), pg.values.get(row)) else { return };
        let personal = matches!(m.backend, Backend::MorePlayers) && more_players::is_personal(&def.key);
        if (pg.read_only.is_some() && !personal) || pg.load_error.is_some() {
            return;
        }
        let Some(new) = def.step(old, dir) else { return };
        let target = match &m.backend {
            Backend::MorePlayers => Target::MorePlayers,
            Backend::Ini { path, changed } => Target::Ini { path: path.clone(), changed: *changed },
            Backend::None => return,
        };
        Change { mod_name: m.name.clone(), def: def.clone(), old: old.clone(), new, target }
    };
    let result = match &change.target {
        Target::MorePlayers => more_players::save_and_apply(&game_dir(), &change.def, &change.new),
        Target::Ini { path, changed } => save_mod_ini(path, &change.def, &change.new).map(|()| {
            if let Some(cb) = changed {
                if let Ok(c) = CString::new(path.to_string_lossy().into_owned()) {
                    unsafe { cb(c.as_ptr()) };
                }
            }
        }),
    };
    let mut pg = page();
    match result {
        Ok(()) => {
            mod_log!(
                "Mods page: {} {}.{} = {} (was {})",
                change.mod_name, change.def.section, change.def.key, change.new, change.old
            );
            if let Some(v) = pg.values.get_mut(row) {
                v.clone_from(&change.new);
            }
            pg.error = None;
            // Re-read from disk on the next frame (the source of truth), whatever the throttle.
            pg.values_for = None;
        }
        Err(e) => {
            mod_log!("Mods page: saving {}.{} failed: {e}", change.def.section, change.def.key);
            pg.error = Some(e);
        }
    }
}

/// A mod's ini: a missing file starts empty; one that exists but can't be read is left alone.
fn save_mod_ini(path: &std::path::Path, def: &SettingDef, value: &str) -> Result<(), String> {
    crate::ini_edit::set_in_file(path, &def.section, &def.key, value, "")
}

/// After the game drew the settings screen: our free text, when the Mods page is open.
pub unsafe fn after_draw(ctx: *mut c_void) {
    let texts = page().texts.clone();
    unsafe { ui::draw_texts(ctx, &texts) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_paths_break_between_folders() {
        let fits = |s: &str| s.chars().count() <= 20;
        assert_eq!(wrap_with("short words fit here", fits), vec!["short words fit here"]);
        assert_eq!(
            wrap_with(r"could not read D:\games\zar\mods\configs\x.ini: bad", fits),
            vec!["could not read", r"D:\games\zar\mods\", r"configs\x.ini: bad"]
        );
        // No separator: cut where it stops fitting.
        assert_eq!(wrap_with("abcdefghijklmnopqrstuvwxyz", fits), vec!["abcdefghijklmnopqrst", "uvwxyz"]);
    }

    #[test]
    fn footer_sits_one_line_above_the_key_hints() {
        assert_eq!(footer_y_for(720.0), 652.0);
        assert_eq!(footer_y_for(1080.0), 1012.0);
        // 1080p on a 150% monitor: 822.9 UI pixels high.
        assert!((footer_y_for(1080.0 / 1.3125) - 754.86).abs() < 0.01);
    }

    #[test]
    fn notes_end_above_the_key_hints() {
        // The guest's read-only page at 1280x720: money, read only, Saved in from y 574.
        let page = [(1, false), (1, false), (1, true)];
        assert_eq!(fit_notes(&page, 574.0, FOOTER_Y_720), vec![true, true, true]);
        // One more line (a colour note): Saved in starts at 652, the last line that fits.
        let page = [(1, false), (1, false), (1, false), (1, true)];
        assert_eq!(fit_notes(&page, 574.0, FOOTER_Y_720), vec![true; 4]);
        // Two more: it would start at 678, on the key hints' row, so it goes.
        let page = [(1, false), (1, false), (1, false), (1, false), (1, true)];
        assert_eq!(fit_notes(&page, 574.0, FOOTER_Y_720), vec![true, true, true, true, false]);
        let page = [(1, false), (2, false), (2, false), (1, true)];
        assert_eq!(fit_notes(&page, 574.0, FOOTER_Y_720), vec![true, true, true, false]);
        // Notes that are not droppable always stay, even past the line.
        let page = [(5, false), (1, false)];
        assert_eq!(fit_notes(&page, 574.0, FOOTER_Y_720), vec![true, true]);
        assert!(fit_notes(&[], 574.0, FOOTER_Y_720).is_empty());
    }

    #[test]
    fn value_column_widens_to_fit_long_choice_labels_without_overlap() {
        // Short values keep the default VALUE_W.
        assert_eq!(value_col_width(VALUE_W, 120.0, 260.0, 800.0), VALUE_W);
        // A long choice value widens the column with 2 * TEXT_PAD margin when space allows.
        assert_eq!(value_col_width(VALUE_W, 270.0, 300.0, 800.0), 270.0 + 2.0 * TEXT_PAD);
        // Very narrow content box clamps so the left arrow never overlaps the row label.
        assert_eq!(value_col_width(VALUE_W, 350.0, 420.0, 800.0), 800.0 - 420.0 - 2.0 * TEXT_PAD - 2.0 * ARROW_W - 12.0);
        // Every Co-op Saves choice label fits cleanly inside value_col_width with padding at 720p & 1080p.
        let defs = more_players::saves_settings();
        let est = |s: &str| s.chars().count() as f32 * 15.5;
        let max_label = defs.iter().map(|d| est(&d.label)).fold(0.0f32, f32::max);
        let max_val = defs
            .iter()
            .filter_map(|d| match &d.kind {
                Kind::Choice(cs) => cs.iter().map(|c| est(&c.label)).reduce(f32::max),
                _ => None,
            })
            .fold(0.0f32, f32::max);
        for content_w in [800.0f32, 1200.0f32] {
            let w = value_col_width(VALUE_W, max_val, max_label, content_w);
            assert!(
                w >= max_val + 2.0 * TEXT_PAD,
                "Co-op Saves value ({max_val}) must fit in column ({w}) at content_w={content_w}"
            );
        }
    }
}
