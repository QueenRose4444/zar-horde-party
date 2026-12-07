//! The network side of each player shown as themselves: colours, cursors and build owners travel
//! as mod messages (cosmetic only: never part of the battle, its commands or its state hash).
//!
//! - Colours: a guest sends its own colour (`PLAYER_COLORS`, one entry) once it has its slot and
//!   whenever it changes; the host settles clashes (two players who want the same colour: the
//!   later joiner shows the next free one, `players::resolve_colors`) and sends every player's
//!   shown colour to every modded guest when the table changes, so all machines show the same
//!   colours. Nobody's own saved pick changes; a guest whose pick is shown as another is told.
//! - Cursors: each guest's vanilla CURSOR goes to the host only; the host sends each modded guest
//!   the other guests' cursors in one `CURSORS` message, at most every `CURSOR_BATCH_MS` and only
//!   when one moved. The host's own cursor goes to everyone as vanilla's CURSOR.
//! - Owners: the host sends its owner book as `OWNER_MAP` (line hash -> player) when it changes,
//!   with its own board lines as the host's (they are `p ` lines too in a stage's planning).

use crate::config::MAX_SUPPORTED_PLAYERS;
use crate::game::{self, rva, OdinSlice};
use crate::hooks::{lockstep, players_ui, transport};
use crate::mod_log;
use crate::players;
use crate::protocol::{self, mod_msg, wrap_envelope, CursorEntry};
use crate::state::{self, ModState};

/// Shortest gap between two CURSORS batches from the host (about 15 a second).
pub const CURSOR_BATCH_MS: u64 = 66;
/// How often the host looks for a change in its owner book to send.
pub const OWNER_MAP_CHECK_MS: u64 = 250;

/// A mod message about players. Returns false when `payload` is another kind.
pub fn handle(is_host: bool, sender_id: u8, payload: &[u8]) -> bool {
    match payload.first().copied() {
        Some(mod_msg::PLAYER_COLORS) => {
            if let Some(entries) = protocol::decode_player_colors(payload) {
                let mut st = state::lock();
                if is_host {
                    // A guest announces only its own colour (empty = `auto`, follow assigned slot;
                    // the host trusts the transport id).
                    let idx = sender_id as usize;
                    if idx > 0 && idx < MAX_SUPPORTED_PLAYERS {
                        let pick = entries.iter().find(|(pid, _)| *pid == sender_id).map(|&(_, c)| c);
                        if st.peers[idx].color != pick {
                            st.peers[idx].color = pick;
                            st.colors_dirty = true;
                            match pick {
                                Some(c) => mod_log!("Player {sender_id} picked colour {},{},{}.", c.r, c.g, c.b),
                                None => mod_log!("Player {sender_id} switched to auto (slot) colour."),
                            }
                        }
                    }
                } else if sender_id == 0 {
                    // The host's table: the colour each player shows as (clashes settled there,
                    // `players::resolve_colors`), this player's own included; its own pick stays.
                    let me = lockstep::local_player_id(&st);
                    st.colour_pick_unconfirmed = false;
                    for (pid, c) in entries {
                        if pid != me {
                            st.peers[pid as usize].color = Some(c);
                        }
                        st.peers[pid as usize].shown = Some(c);
                    }
                    let note = st.take_new_colour_note(me);
                    drop(st);
                    if let Some(n) = note {
                        mod_log!("My colour is shown as another: {n}");
                        transport::queue_tell(format!("CO-OP: {n}"));
                    }
                }
            }
            true
        }
        Some(mod_msg::CURSORS) => {
            if !is_host
                && sender_id == 0
                && let Some(entries) = protocol::decode_cursors(payload)
            {
                let mut st = state::lock();
                let me = lockstep::local_player_id(&st);
                for e in entries {
                    // The host's own cursor comes as vanilla's CURSOR.
                    if e.player_id != me && e.player_id != 0 {
                        let p = &mut st.peers[e.player_id as usize];
                        p.cursor_active = e.active;
                        p.cursor_x = e.x;
                        p.cursor_y = e.y;
                    }
                }
            }
            true
        }
        Some(mod_msg::OWNER_MAP) => {
            if !is_host
                && sender_id == 0
                && let Some(entries) = protocol::decode_owner_map(payload)
            {
                let n = entries.len();
                state::lock().owner_map = players::owner_map_from(&entries);
                if crate::logger::verbose() {
                    mod_log!("Owner map from the host: {n} build line(s).");
                }
            }
            true
        }
        Some(mod_msg::AWAY_NAMES) => {
            if !is_host
                && sender_id == 0
                && let Some(entries) = protocol::decode_away_names(payload)
            {
                let mut st = state::lock();
                st.away_names = std::array::from_fn(|_| String::new());
                for (slot, name) in entries {
                    if (slot as usize) < MAX_SUPPORTED_PLAYERS {
                        st.away_names[slot as usize] = name;
                    }
                }
            }
            true
        }
        _ => false,
    }
}

/// Host: a guest was onboarded; it needs the colour table, away slot names, and the owner map.
pub fn on_guest_onboarded() {
    let mut st = state::lock();
    st.colors_dirty = true;
    st.away_names_sent = None;
    st.owner_map_digest_sent = None;
    st.owner_map_checked_ms = 0;
}

/// Once per network poll, in a modded session: send what changed.
pub unsafe fn tick(is_host: bool) {
    if state::vanilla_session() {
        return;
    }
    if is_host {
        unsafe { host_tick(transport::now_ms()) };
    } else {
        unsafe { guest_tick() };
    }
}

fn any_modded_guest(st: &ModState) -> bool {
    st.peers[1..].iter().any(|p| ModState::is_player(p) && p.is_modded)
}

unsafe fn host_tick(now: u64) {
    let (colors, away_names, cursors, owners) = {
        let mut st = state::lock();
        let mine = st.local_config.my_color.and_then(|i| crate::config::PALETTE.get(i).map(|p| p.2));
        if st.peers[0].color != mine {
            st.peers[0].color = mine;
            st.colors_dirty = true;
        }
        // Two players who want the same colour: the one who joined later shows another.
        if st.resolve_shown_colors() {
            st.colors_dirty = true;
        }
        let modded = any_modded_guest(&st);

        let colors = (st.colors_dirty && modded).then(|| {
            st.colors_dirty = false;
            wrap_envelope(0, 0, &protocol::encode_player_colors(&st.color_table()))
        });

        let away_entries = st.away_name_entries();
        let away_names = (modded && st.away_names_sent.as_ref() != Some(&away_entries)).then(|| {
            st.away_names_sent = Some(away_entries.clone());
            wrap_envelope(0, 0, &protocol::encode_away_names(&away_entries))
        });

        let mut cursors = Vec::new();
        if players::batch_due(st.cursors_changed, st.cursor_batch_ms, now, CURSOR_BATCH_MS) {
            st.cursors_changed = false;
            st.cursor_batch_ms = now;
            let guests: Vec<(CursorEntry, bool)> = st.peers[1..]
                .iter()
                .filter(|p| ModState::is_player(p))
                .map(|p| {
                    let e = CursorEntry { player_id: p.player_id, active: p.cursor_active, x: p.cursor_x, y: p.cursor_y };
                    (e, p.is_modded)
                })
                .collect();
            for (to, modded) in &guests {
                if !modded {
                    continue;
                }
                let others: Vec<CursorEntry> =
                    guests.iter().map(|(e, _)| *e).filter(|e| e.player_id != to.player_id).collect();
                if !others.is_empty() {
                    cursors.push((to.player_id, wrap_envelope(0, 0, &protocol::encode_cursors(&others))));
                }
            }
        }

        let mut owners = None;
        if modded && now.saturating_sub(st.owner_map_checked_ms) >= OWNER_MAP_CHECK_MS {
            st.owner_map_checked_ms = now;
            // The guests' lines first (they matter most if the map is ever cut), then the host's
            // own, so a guest can tell a host build from another guest's on its way.
            let mut entries = st.owner_map_entries();
            let (board, guest_lines) = unsafe {
                (
                    players_ui::read_str(game::ptr_at::<OdinSlice<u8>>(rva::LAST_BOARD)),
                    game::read_string_list(rva::OWNED_LINES),
                )
            };
            let host_lines = players::host_line_entries(&board, &guest_lines, &entries);
            entries.extend(host_lines);
            let digest = players::owner_map_digest(&entries);
            if st.owner_map_digest_sent != Some(digest) {
                st.owner_map_digest_sent = Some(digest);
                if entries.len() > protocol::OWNER_MAP_MAX {
                    mod_log!("WARN: owner map has {} lines; only {} are sent.", entries.len(), protocol::OWNER_MAP_MAX);
                }
                owners = Some(wrap_envelope(0, 0, &protocol::encode_owner_map(&entries)));
            }
        }
        (colors, away_names, cursors, owners)
    };
    unsafe {
        if let Some(p) = colors {
            transport::host_broadcast_raw(&p, None);
        }
        if let Some(p) = away_names {
            transport::host_broadcast_raw(&p, None);
        }
        for (pid, p) in cursors {
            transport::host_send_raw_to_peer(pid, &p);
        }
        if let Some(p) = owners {
            transport::host_broadcast_raw(&p, None);
        }
    }
}

unsafe fn guest_tick() {
    let pkt = {
        let mut st = state::lock();
        // Only once this guest has its slot from a modded host.
        if st.host_modded != Some(true) || st.my_player_id == 0 {
            return;
        }
        let me = lockstep::local_player_id(&st);
        let pick = st.local_config.my_color.and_then(|i| crate::config::PALETTE.get(i).map(|p| p.2));
        st.peers[me as usize].color = pick;
        if st.my_color_sent == Some(pick) {
            return;
        }
        // A pick changed after the first one was sent: until the host's next table, the shown
        // colour is for the old pick (the very first pick or `auto` has no clash note).
        st.colour_pick_unconfirmed = st.my_color_sent.is_some() && pick.is_some();
        st.my_color_sent = Some(pick);
        let entries: Vec<(u8, crate::config::Rgb)> = pick.into_iter().map(|c| (me, c)).collect();
        match pick {
            Some(c) => mod_log!("Sending my colour {},{},{} (slot {me}).", c.r, c.g, c.b),
            None => mod_log!("Sending my colour auto (slot {me})."),
        }
        wrap_envelope(me, 0, &protocol::encode_player_colors(&entries))
    };
    unsafe { transport::guest_send_raw_to_host(&pkt) };
}
