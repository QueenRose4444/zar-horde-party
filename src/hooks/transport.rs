//! Unified Host-Relay Star-Topology Transport for BOTH Steam Networking Messages & Direct TCP.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use minhook::MinHook;
use windows_sys::Win32::Networking::WinSock::{
    accept, closesocket, ioctlsocket, recv, send, setsockopt, WSAGetLastError, FIONBIO,
    INVALID_SOCKET, IPPROTO_TCP, SOCKADDR, SOCKET, TCP_NODELAY, WSAECONNRESET, WSAEWOULDBLOCK,
};

use crate::config::MAX_SUPPORTED_PLAYERS;
use crate::game::{self, rva, OdinSlice};
use crate::hooks::{planning, steam_lobby, ui};
use crate::mod_log;
use crate::protocol::{
    self, decode_player_left, decode_player_loadout, decode_roster, encode_player_left,
    encode_roster, mod_msg, unwrap_envelope, vanilla_msg, wrap_envelope, AssignSlotMsg,
};
use crate::state;

type FnLinkSend = unsafe extern "C" fn(*const OdinSlice<u8>, *mut c_void);
type FnLinkRecv = unsafe extern "C" fn(*mut c_void);
type FnLinkClose = unsafe extern "C" fn(*mut c_void, *mut c_void);
type FnCoopLeave = unsafe extern "C" fn(*mut c_void);

static ORIG_LINK_SEND: AtomicUsize = AtomicUsize::new(0);
static ORIG_LINK_RECV: AtomicUsize = AtomicUsize::new(0);
static ORIG_LINK_CLOSE: AtomicUsize = AtomicUsize::new(0);
static ORIG_COOP_LEAVE: AtomicUsize = AtomicUsize::new(0);

static IN_COOP_LEAVE: AtomicBool = AtomicBool::new(false);
static IN_LINK_RECV: AtomicBool = AtomicBool::new(false);

pub fn is_in_coop_leave() -> bool {
    IN_COOP_LEAVE.load(Ordering::Relaxed)
}

/// Queue a raw framed packet (`[u32 LE len][payload]`) onto a TCP peer's send buffer and try flushing.
fn tcp_queue_and_flush(sock: usize, send_buf: &mut Vec<u8>, frame: &[u8]) -> bool {
    let len = frame.len() as u32;
    send_buf.extend_from_slice(&len.to_le_bytes());
    send_buf.extend_from_slice(frame);
    tcp_flush_only(sock, send_buf)
}

fn tcp_flush_only(sock: usize, send_buf: &mut Vec<u8>) -> bool {
    if sock == 0 || sock == INVALID_SOCKET {
        return false;
    }
    while !send_buf.is_empty() {
        let chunk = send_buf.len().min(0x4000) as i32;
        let sent = unsafe { send(sock as SOCKET, send_buf.as_ptr(), chunk, 0) };
        if sent > 0 {
            send_buf.drain(..(sent as usize));
        } else {
            let err = unsafe { WSAGetLastError() };
            if err == WSAEWOULDBLOCK {
                return true;
            }
            return false;
        }
    }
    true
}

/// Read all available 4-byte-LE-framed messages from a non-blocking TCP socket.
/// Returns `(frames, still_alive)`.
fn tcp_poll_frames(sock: usize, recv_buf: &mut Vec<u8>) -> (Vec<Vec<u8>>, bool) {
    let mut frames = Vec::new();
    if sock == 0 || sock == INVALID_SOCKET {
        return (frames, false);
    }
    let mut tmp = [0u8; 0x4000];
    let mut alive = true;
    loop {
        let n = unsafe { recv(sock as SOCKET, tmp.as_mut_ptr(), tmp.len() as i32, 0) };
        if n > 0 {
            recv_buf.extend_from_slice(&tmp[..n as usize]);
        } else if n == 0 {
            alive = false;
            break;
        } else {
            let err = unsafe { WSAGetLastError() };
            if err != WSAEWOULDBLOCK {
                alive = false;
            }
            break;
        }
    }

    while recv_buf.len() >= 4 {
        let msg_len = u32::from_le_bytes(recv_buf[0..4].try_into().unwrap()) as usize;
        if msg_len > 0x10_0040 {
            alive = false;
            recv_buf.clear();
            break;
        }
        if recv_buf.len() < 4 + msg_len {
            break;
        }
        let payload = recv_buf[4..4 + msg_len].to_vec();
        recv_buf.drain(..4 + msg_len);
        frames.push(payload);
    }
    (frames, alive)
}

/// Send an already-wrapped packet to a specific guest slot `pid` on Host (handles Steam & TCP).
pub unsafe fn host_send_raw_to_peer(pid: u8, wrapped: &[u8]) {
    let link_kind = unsafe { *game::ptr_at::<u8>(rva::LINK_KIND) };
    let mut st = state::lock();
    let idx = pid as usize;
    if idx == 0 || idx >= MAX_SUPPORTED_PLAYERS || !st.peers[idx].active {
        return;
    }
    if link_kind == 3 {
        let sid = st.peers[idx].steam_id;
        drop(st);
        if sid != 0 {
            unsafe {
                let _ = steam_lobby::send_message(sid, wrapped);
            }
        }
    } else if link_kind == 2 {
        let sock = st.peers[idx].tcp_socket;
        let ok = tcp_queue_and_flush(sock, &mut st.peers[idx].tcp_send_buf, wrapped);
        if !ok {
            mod_log!("Host TCP send failed to player {pid}; marking inactive.");
        }
    }
}

/// Broadcast an already-wrapped packet from Host to all active guests except optional `exclude_pid`.
pub unsafe fn host_broadcast_raw(wrapped: &[u8], exclude_pid: Option<u8>) {
    let link_kind = unsafe { *game::ptr_at::<u8>(rva::LINK_KIND) };
    let targets: Vec<(u8, u64, usize)> = {
        let st = state::lock();
        st.peers[1..]
            .iter()
            .filter(|p| p.active && Some(p.player_id) != exclude_pid)
            .map(|p| (p.player_id, p.steam_id, p.tcp_socket))
            .collect()
    };

    if link_kind == 3 {
        for (_pid, sid, _) in targets {
            if sid != 0 {
                unsafe {
                    let _ = steam_lobby::send_message(sid, wrapped);
                }
            }
        }
    } else if link_kind == 2 {
        let mut st = state::lock();
        for (pid, _, sock) in targets {
            let p = &mut st.peers[pid as usize];
            if p.active {
                let _ = tcp_queue_and_flush(sock, &mut p.tcp_send_buf, wrapped);
            }
        }
    }
}

/// Send an already-wrapped packet from Guest to Host.
pub unsafe fn guest_send_raw_to_host(wrapped: &[u8]) {
    let link_kind = unsafe { *game::ptr_at::<u8>(rva::LINK_KIND) };
    if link_kind == 3 {
        let host_sid = unsafe { *game::ptr_at::<u64>(rva::LINK_PEER_STEAM_ID) };
        if host_sid != 0 {
            unsafe {
                let _ = steam_lobby::send_message(host_sid, wrapped);
            }
        }
    } else if link_kind == 2 {
        let sock = unsafe { *game::ptr_at::<usize>(rva::LINK_TCP_PEER) };
        let mut st = state::lock();
        let _ = tcp_queue_and_flush(sock, &mut st.peers[0].tcp_send_buf, wrapped);
    }
}

/// Send `AssignSlot`, `RosterUpdate`, and cached `Hello`/`Where`/`Rules`/`Plan` to a newly joined guest.
unsafe fn host_onboard_new_guest(pid: u8) {
    let in_battle = unsafe { *game::ptr_at::<u8>(rva::COOP_IN_BATTLE) != 0 };
    let (assign_pkt, roster_pkt, cached_hello, cached_where, cached_rules, cached_plan, existing_loadouts) = {
        let mut st = state::lock();
        st.peers[0].active = true;
        if st.peers[0].name.is_empty() {
            let local_name = unsafe { steam_lobby::local_persona_name() };
            st.peers[0].name = if local_name.is_empty() {
                "Host".to_string()
            } else {
                local_name
            };
        }
        st.peers[pid as usize].joined_mid_battle = in_battle;
        let assign = AssignSlotMsg::from_config(pid, &st.session_config).encode();
        let roster = encode_roster(&st.build_roster());
        st.peers[pid as usize].sent_initial_sync = true;
        let mut loadouts = Vec::new();
        for p in &st.peers {
            if p.active && p.player_id != pid && p.stock.initialized {
                loadouts.push((p.player_id, p.stock.loadout));
            }
        }
        (
            wrap_envelope(0, 0, &assign),
            wrap_envelope(0, 0, &roster),
            st.cached_hello.clone(),
            st.cached_where.clone(),
            st.cached_rules.clone(),
            st.cached_plan.clone(),
            loadouts,
        )
    };

    mod_log!(
        "Host onboarding new guest slot {pid} (hello={}, where={}, rules={}, plan={}, loadouts={})",
        cached_hello.is_some(),
        cached_where.is_some(),
        cached_rules.is_some(),
        cached_plan.is_some(),
        existing_loadouts.len()
    );

    unsafe {
        host_send_raw_to_peer(pid, &assign_pkt);
        if let Some(h) = cached_hello {
            host_send_raw_to_peer(pid, &wrap_envelope(0, 0, &h));
        }
        host_broadcast_raw(&roster_pkt, None);
        for (lpid, bytes) in existing_loadouts {
            let lpkt = wrap_envelope(lpid, 0, &protocol::encode_player_loadout(lpid, &bytes));
            host_send_raw_to_peer(pid, &lpkt);
        }
        if let Some(w) = cached_where {
            host_send_raw_to_peer(pid, &wrap_envelope(0, 0, &w));
        }
        if let Some(r) = cached_rules {
            host_send_raw_to_peer(pid, &wrap_envelope(0, 0, &r));
        }
        if let Some(p) = cached_plan {
            host_send_raw_to_peer(pid, &wrap_envelope(0, 0, &p));
        }
    }
}

/// Broadcast updated roster to all guests and refresh local HUD `peer_name`.
pub unsafe fn host_broadcast_roster() {
    let (roster_pkt, display) = {
        let st = state::lock();
        let entries = st.build_roster();
        let display = protocol::format_roster_display(0, &entries);
        (wrap_envelope(0, 0, &encode_roster(&entries)), display)
    };
    unsafe {
        host_broadcast_raw(&roster_pkt, None);
        if !display.is_empty() {
            ui::set_hud_peer_name(&display);
        }
    }
}

/// Detour for `sub_1400608a0` (`link_send`).
unsafe extern "C" fn detour_link_send(slice: *const OdinSlice<u8>, ctx: *mut c_void) {
    let link_kind = unsafe { *game::ptr_at::<u8>(rva::LINK_KIND) };
    let link_state = unsafe { *game::ptr_at::<u8>(rva::LINK_STATE) };

    // Loopback test links (kind == 1) or disconnected links pass straight through.
    if link_kind != 2 && link_kind != 3 {
        let orig: FnLinkSend = unsafe { std::mem::transmute(ORIG_LINK_SEND.load(Ordering::Relaxed)) };
        unsafe { orig(slice, ctx) };
        return;
    }
    if link_state != 2 || slice.is_null() {
        return;
    }

    let payload = unsafe { (*slice).as_slice() };
    if payload.is_empty() {
        return;
    }

    let is_host = unsafe { *game::ptr_at::<u8>(rva::COOP_SIDE) == 0 };
    let msg_kind = payload[0];

    if is_host {
        // Cache key Host initialization messages for late-joining guests (Player 3, 4...).
        let target_override = {
            let mut st = state::lock();
            match msg_kind {
                vanilla_msg::HELLO => st.cached_hello = Some(payload.to_vec()),
                vanilla_msg::WHERE => st.cached_where = Some(payload.to_vec()),
                vanilla_msg::RULES => st.cached_rules = Some(payload.to_vec()),
                vanilla_msg::PLAN => st.cached_plan = Some(payload.to_vec()),
                _ => {}
            }
            st.send_target_override
        };

        // Ensure first Steam guest is registered in slot 1 if vanilla connected them first.
        if link_kind == 3 {
            let van_sid = unsafe { *game::ptr_at::<u64>(rva::LINK_PEER_STEAM_ID) };
            if van_sid != 0 {
                let mut st = state::lock();
                st.peers[0].active = true;
                let _ = st.find_or_alloc_steam_guest(van_sid);
            }
        }

        let wrapped = wrap_envelope(0, 0, payload);
        if let Some(pid) = target_override {
            unsafe { host_send_raw_to_peer(pid, &wrapped) };
        } else {
            unsafe { host_broadcast_raw(&wrapped, None) };
        }
    } else {
        let my_id = {
            let st = state::lock();
            st.my_player_id.max(1)
        };
        let wrapped = wrap_envelope(my_id, 0, payload);
        unsafe { guest_send_raw_to_host(&wrapped) };
    }
}

/// Poll Steam lobby membership on Host so Players 2..N are discovered & accepted automatically.
unsafe fn host_poll_steam_lobby_members() {
    let is_steam = unsafe { *game::ptr_at::<u8>(rva::COOP_IS_STEAM) != 0 };
    let lobby_id = unsafe { *game::ptr_at::<u64>(rva::COOP_LOBBY_ID) };
    if !is_steam || lobby_id == 0 || !unsafe { steam_lobby::steam_ready() } {
        return;
    }
    let my_sid = unsafe { steam_lobby::my_steam_id() };
    let members = unsafe { steam_lobby::lobby_members(lobby_id) };
    if members.is_empty() {
        return;
    }

    let mut newly_added = Vec::new();
    {
        let mut st = state::lock();
        st.peers[0].active = true;
        st.peers[0].steam_id = my_sid;
        for &sid in &members {
            if sid == 0 || sid == my_sid {
                continue;
            }
            if let Some((pid, is_new)) = st.find_or_alloc_steam_guest(sid) {
                if is_new {
                    let pname = unsafe { steam_lobby::friend_persona_name(sid) };
                    if !pname.is_empty() {
                        st.peers[pid as usize].name = pname;
                    }
                    newly_added.push((pid, sid));
                }
            }
        }

        // Detect members who left the Steam lobby.
        let mut left_pids = Vec::new();
        for p in &mut st.peers[1..] {
            if p.active && p.steam_id != 0 && !members.contains(&p.steam_id) {
                left_pids.push(p.player_id);
                *p = state::PeerSlot::empty(p.player_id);
            }
        }
        drop(st);
        for pid in left_pids {
            mod_log!("Steam lobby member slot {pid} left.");
            unsafe {
                host_broadcast_raw(&wrap_envelope(0, 0, &encode_player_left(pid)), None);
                host_broadcast_roster();
            }
        }
    }

    for (pid, sid) in newly_added {
        mod_log!("Discovered new Steam lobby member slot {pid} (steam_id={sid})");
        unsafe {
            let _ = steam_lobby::accept_session(sid);
            // If vanilla hasn't transitioned link to connected yet, let slot 1 kick off vanilla session.
            if *game::ptr_at::<u8>(rva::LINK_KIND) == 3
                && *game::ptr_at::<u8>(rva::LINK_STATE) == 2
            {
                host_onboard_new_guest(pid);
            }
        }
    }
}

/// Poll Host TCP listening socket & accept up to `max_players - 1` simultaneous guest connections.
unsafe fn host_poll_tcp_accept() {
    // Steal vanilla's listen socket on first sight so vanilla never closes it after Guest 1!
    let van_listen = unsafe { *game::ptr_at::<usize>(rva::LINK_TCP_LISTEN) };
    let listen_sock = {
        let mut st = state::lock();
        if van_listen != 0 && van_listen != INVALID_SOCKET {
            st.host_tcp_listen_socket = van_listen;
            unsafe {
                *game::ptr_at::<usize>(rva::LINK_TCP_LISTEN) = 0;
            }
            mod_log!("Host TCP listen socket captured (sock={van_listen:#x}) for multi-guest accept.");
        }
        st.host_tcp_listen_socket
    };

    if listen_sock == 0 || listen_sock == INVALID_SOCKET {
        return;
    }

    loop {
        let mut addr_buf = [0u8; 128];
        let mut addr_len = addr_buf.len() as i32;
        let client = unsafe {
            accept(
                listen_sock as SOCKET,
                addr_buf.as_mut_ptr() as *mut SOCKADDR,
                &mut addr_len,
            )
        };
        if client == INVALID_SOCKET {
            break;
        }

        // Configure non-blocking + TCP_NODELAY just like vanilla.
        let mut nonblock: u32 = 1;
        let nodelay: i32 = 1;
        unsafe {
            let _ = ioctlsocket(client, FIONBIO, &mut nonblock);
            let _ = setsockopt(
                client,
                IPPROTO_TCP,
                TCP_NODELAY,
                (&nodelay as *const i32) as *const u8,
                std::mem::size_of::<i32>() as i32,
            );
        }

        let allocated = {
            let mut st = state::lock();
            st.peers[0].active = true;
            st.alloc_tcp_guest(client as usize)
        };

        match allocated {
            Some(pid) => {
                mod_log!("Host TCP accepted guest slot {pid} (sock={:#x})", client);
                let link_state_ptr = unsafe { game::ptr_at::<u8>(rva::LINK_STATE) };
                if unsafe { *link_state_ptr != 2 } {
                    // First guest transitions vanilla Host link to Connected so vanilla emits Hello/Where/Rules/Plan.
                    unsafe {
                        *game::ptr_at::<usize>(rva::LINK_TCP_PEER) = client as usize;
                        *link_state_ptr = 2;
                    }
                    // Still send AssignSlot immediately so Guest 1 knows its player_id and synced config!
                    let assign = {
                        let st = state::lock();
                        wrap_envelope(0, 0, &AssignSlotMsg::from_config(pid, &st.session_config).encode())
                    };
                    unsafe { host_send_raw_to_peer(pid, &assign) };
                } else {
                    // Guest 2..N: onboard immediately with AssignSlot + Roster + cached Where/Rules/Plan!
                    unsafe { host_onboard_new_guest(pid) };
                }
            }
            None => {
                mod_log!("Host TCP lobby full; rejecting extra connection.");
                unsafe {
                    let _ = closesocket(client);
                }
            }
        }
    }
}

/// Process a single received packet (unwrapping `"ZM"` envelope if present).
/// Returns `Some((sender_id, vanilla_payload))` if it should be dispatched to `coop_handle_msg`.
unsafe fn process_incoming_packet(
    is_host: bool,
    transport_sender_id: u8,
    raw: Vec<u8>,
) -> Option<(u8, Vec<u8>)> {
    let (sender_id, payload) = match unwrap_envelope(&raw) {
        Some(env) => {
            if is_host {
                let mut st = state::lock();
                if (transport_sender_id as usize) < MAX_SUPPORTED_PLAYERS {
                    st.peers[transport_sender_id as usize].is_modded = true;
                }
                (transport_sender_id, env.payload.to_vec())
            } else {
                (env.sender_id, env.payload.to_vec())
            }
        }
        None => (transport_sender_id, raw),
    };

    if payload.is_empty() {
        return None;
    }

    let kind = payload[0];

    // Handle mod-only control messages (0x80+).
    if kind >= 0x80 {
        match kind {
            mod_msg::ASSIGN_SLOT => {
                if let Some(msg) = AssignSlotMsg::decode(&payload) {
                    mod_log!(
                        "Guest received AssignSlot: my_id={}, max_players={}, money_mode={:?}, extra_bonus={:.2}, mult={:.2}, ownership={:?}",
                        msg.your_player_id,
                        msg.max_players,
                        msg.money_mode,
                        msg.extra_player_bonus,
                        msg.money_multiplier,
                        msg.ownership_mode
                    );
                    let mut st = state::lock();
                    st.my_player_id = msg.your_player_id;
                    st.session_config.max_players = (msg.max_players as usize).clamp(2, MAX_SUPPORTED_PLAYERS);
                    st.session_config.money_mode = msg.money_mode;
                    st.session_config.extra_player_bonus = msg.extra_player_bonus;
                    st.session_config.fixed_per_player_share = msg.fixed_per_player_share;
                    st.session_config.money_multiplier = msg.money_multiplier;
                    st.session_config.ownership_mode = msg.ownership_mode;
                    st.peers[0].active = true;
                    if (msg.your_player_id as usize) < MAX_SUPPORTED_PLAYERS {
                        st.peers[msg.your_player_id as usize].active = true;
                    }
                }
            }
            mod_msg::ROSTER_UPDATE => {
                if let Some(entries) = decode_roster(&payload) {
                    let display = {
                        let mut st = state::lock();
                        for p in &mut st.peers {
                            p.active = false;
                        }
                        for e in &entries {
                            let idx = e.player_id as usize;
                            if idx < MAX_SUPPORTED_PLAYERS {
                                st.peers[idx].active = true;
                                st.peers[idx].ready = e.ready;
                                st.peers[idx].name = e.name.clone();
                            }
                        }
                        protocol::format_roster_display(st.my_player_id, &entries)
                    };
                    if !display.is_empty() {
                        unsafe { ui::set_hud_peer_name(&display) };
                    }
                }
            }
            mod_msg::PLAYER_LOADOUT => {
                if let Some((pid, bytes)) = decode_player_loadout(&payload) {
                    if (pid as usize) < MAX_SUPPORTED_PLAYERS && bytes.len() == game::LOADOUT_BYTES {
                        let mut st = state::lock();
                        st.peers[pid as usize].stock.loadout.copy_from_slice(bytes);
                        st.peers[pid as usize].stock.initialized = true;
                        mod_log!("Synced battle loadout for player {pid} ({} bytes)", bytes.len());
                    }
                    if is_host {
                        let relay = wrap_envelope(sender_id, 0, &payload);
                        unsafe { host_broadcast_raw(&relay, Some(sender_id)) };
                    }
                }
            }
            mod_msg::PLAYER_LEFT => {
                if let Some(pid) = decode_player_left(&payload) {
                    mod_log!("Player {pid} left the session.");
                    let display = {
                        let mut st = state::lock();
                        if (pid as usize) < MAX_SUPPORTED_PLAYERS {
                            st.peers[pid as usize] = state::PeerSlot::empty(pid);
                        }
                        let entries = st.build_roster();
                        protocol::format_roster_display(st.my_player_id, &entries)
                    };
                    if !display.is_empty() {
                        unsafe { ui::set_hud_peer_name(&display) };
                    }
                }
            }
            _ => {}
        }
        return None;
    }

    // Host relays broadcast-worthy vanilla packets from one guest to all OTHER guests!
    if is_host && protocol::should_host_relay_to_other_guests(kind) {
        let relay = wrap_envelope(sender_id, 0, &payload);
        unsafe { host_broadcast_raw(&relay, Some(sender_id)) };
    }

    // Host updates guest name from Hello and sends AssignSlot/Roster if not sent yet.
    if is_host && kind == vanilla_msg::HELLO {
        let need_onboard = {
            let mut st = state::lock();
            if let Some(nm) = protocol::parse_vanilla_hello_name(&payload) {
                if (sender_id as usize) < MAX_SUPPORTED_PLAYERS {
                    st.peers[sender_id as usize].name = nm;
                }
            }
            let idx = sender_id as usize;
            idx < MAX_SUPPORTED_PLAYERS && !st.peers[idx].sent_initial_sync
        };
        if need_onboard {
            unsafe { host_onboard_new_guest(sender_id) };
        } else {
            unsafe { host_broadcast_roster() };
        }
    }

    Some((sender_id, payload))
}

/// Poll `zar_moreplayers.ini` (~1s interval) for live hot-reload without restarting the game.
unsafe fn poll_config_hot_reload(is_host: bool) {
    let now_ms = unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount64() };
    let reloaded_cfg = {
        let mut st = state::lock();
        if now_ms.saturating_sub(st.last_config_poll_ms) < 1000 {
            return;
        }
        st.last_config_poll_ms = now_ms;
        let ini_path = crate::paths::config_path(&st.game_dir);
        let mtime = std::fs::metadata(&ini_path).and_then(|m| m.modified()).ok();
        if mtime.is_some() && mtime != st.config_mtime {
            st.config_mtime = mtime;
            std::fs::read_to_string(&ini_path).ok().map(|txt| {
                let new_cfg = crate::config::ModConfig::parse(&txt);
                st.local_config = new_cfg.clone();
                if is_host {
                    st.session_config = new_cfg.clone();
                }
                new_cfg
            })
        } else {
            None
        }
    };
    if let Some(cfg) = reloaded_cfg {
        mod_log!(
            "Hot-reloaded zar_moreplayers.ini: max_players={}, money_mode={:?}, extra_bonus={:.2}, mult={:.2}",
            cfg.max_players,
            cfg.money_mode,
            cfg.extra_player_bonus,
            cfg.money_multiplier
        );
        if is_host {
            let pids: Vec<u8> = {
                let st = state::lock();
                st.peers[1..]
                    .iter()
                    .filter(|p| p.active)
                    .map(|p| p.player_id)
                    .collect()
            };
            for pid in pids {
                let pkt = wrap_envelope(0, 0, &AssignSlotMsg::from_config(pid, &cfg).encode());
                unsafe { host_send_raw_to_peer(pid, &pkt) };
            }
        }
    }
}

/// Detour for `sub_1400715b0` (`link_recv`).
unsafe extern "C" fn detour_link_recv(ctx: *mut c_void) {
    let link_kind = unsafe { *game::ptr_at::<u8>(rva::LINK_KIND) };
    if link_kind != 2 && link_kind != 3 {
        let orig: FnLinkRecv = unsafe { std::mem::transmute(ORIG_LINK_RECV.load(Ordering::Relaxed)) };
        unsafe { orig(ctx) };
        return;
    }

    if IN_LINK_RECV.swap(true, Ordering::SeqCst) {
        return;
    }

    let is_host = unsafe { *game::ptr_at::<u8>(rva::COOP_SIDE) == 0 };
    unsafe { poll_config_hot_reload(is_host) };
    let mut to_dispatch: Vec<(u8, Vec<u8>)> = Vec::new();

    if is_host {
        if link_kind == 2 {
            // TCP Host: accept new guests + poll all active guest sockets.
            unsafe { host_poll_tcp_accept() };

            let mut disconnected = Vec::new();
            let raw_packets: Vec<(u8, Vec<u8>)> = {
                let mut st = state::lock();
                let mut pkts = Vec::new();
                for p in &mut st.peers[1..] {
                    if !p.active || p.tcp_socket == 0 {
                        continue;
                    }
                    let ok_send = tcp_flush_only(p.tcp_socket, &mut p.tcp_send_buf);
                    let (frames, alive) = tcp_poll_frames(p.tcp_socket, &mut p.tcp_recv_buf);
                    for f in frames {
                        pkts.push((p.player_id, f));
                    }
                    if !ok_send || !alive {
                        disconnected.push((p.player_id, p.tcp_socket));
                        *p = state::PeerSlot::empty(p.player_id);
                    }
                }
                pkts
            };

            for (pid, sock) in disconnected {
                mod_log!("Host TCP guest slot {pid} disconnected.");
                unsafe {
                    let _ = closesocket(sock as SOCKET);
                    host_broadcast_raw(&wrap_envelope(0, 0, &encode_player_left(pid)), None);
                    host_broadcast_roster();
                }
            }

            for (pid, pkt) in raw_packets {
                if let Some(item) = unsafe { process_incoming_packet(true, pid, pkt) } {
                    to_dispatch.push(item);
                }
            }
        } else if link_kind == 3 {
            // Steam Host: discover all lobby members & drain all Steam Networking Messages.
            unsafe { host_poll_steam_lobby_members() };
            let link_state = unsafe { *game::ptr_at::<u8>(rva::LINK_STATE) };
            if link_state == 2 && unsafe { steam_lobby::steam_ready() } {
                let msgs = unsafe { steam_lobby::receive_messages() };
                for (sid, raw) in msgs {
                    let pid = {
                        let mut st = state::lock();
                        st.find_or_alloc_steam_guest(sid).map(|(pid, _)| pid)
                    };
                    if let Some(pid) = pid {
                        if let Some(item) = unsafe { process_incoming_packet(true, pid, raw) } {
                            to_dispatch.push(item);
                        }
                    }
                }
            }
        }
    } else {
        // Guest (both Steam & TCP): receive packets from Host, unwrap envelope, dispatch.
        let link_state = unsafe { *game::ptr_at::<u8>(rva::LINK_STATE) };
        if link_kind == 2 && link_state == 2 {
            let sock = unsafe { *game::ptr_at::<usize>(rva::LINK_TCP_PEER) };
            let (frames, alive) = {
                let mut st = state::lock();
                // Drain any bytes vanilla queued in LINK_TCP_SEND_BUF before our hooks finished installing (e.g. CLI --coop-join Hello).
                let van_send = unsafe { &mut *game::ptr_at::<game::OdinDynArray<u8>>(rva::LINK_TCP_SEND_BUF) };
                if !van_send.data.is_null() && van_send.len > 0 {
                    let pre = unsafe { std::slice::from_raw_parts(van_send.data, van_send.len as usize) };
                    st.peers[0].tcp_send_buf.extend_from_slice(pre);
                    van_send.len = 0;
                }
                let ok_send = tcp_flush_only(sock, &mut st.peers[0].tcp_send_buf);
                let (frames, ok_recv) = tcp_poll_frames(sock, &mut st.peers[0].tcp_recv_buf);
                (frames, ok_send && ok_recv)
            };
            if !alive {
                let err = unsafe { WSAGetLastError() };
                if err == WSAECONNRESET || err == 0 {
                    unsafe {
                        *game::ptr_at::<u8>(rva::LINK_STATE) = 3;
                    }
                }
            }
            for raw in frames {
                if let Some(item) = unsafe { process_incoming_packet(false, 0, raw) } {
                    to_dispatch.push(item);
                }
            }
        } else if link_kind == 3 && link_state == 2 && unsafe { steam_lobby::steam_ready() } {
            let host_sid = unsafe { *game::ptr_at::<u64>(rva::LINK_PEER_STEAM_ID) };
            let msgs = unsafe { steam_lobby::receive_messages() };
            for (sid, raw) in msgs {
                if host_sid == 0 || sid == host_sid {
                    if let Some(item) = unsafe { process_incoming_packet(false, 0, raw) } {
                        to_dispatch.push(item);
                    }
                }
            }
        }
    }

    // Dispatch all vanilla payloads directly into `coop_handle_msg` with exact `current_msg_sender`!
    if !IN_COOP_LEAVE.load(Ordering::Relaxed) {
        for (sender_id, mut payload) in to_dispatch {
            unsafe {
                planning::dispatch_vanilla_msg(sender_id, &mut payload, ctx);
            }
        }
    }

    IN_LINK_RECV.store(false, Ordering::SeqCst);
}

/// Detour for `sub_1400bbc90` (`link_close`).
unsafe extern "C" fn detour_link_close(link: *mut c_void, ctx: *mut c_void) {
    let is_global_link = (link as usize) == unsafe { game::ptr_at::<u8>(rva::LINK_KIND) as usize };
    if is_global_link && !IN_COOP_LEAVE.load(Ordering::Relaxed) {
        // Guard against Steam lobby handler closing/re-initializing global link while we have >1 active guests!
        let has_extra_guests = {
            let st = state::lock();
            st.peers[1..].iter().filter(|p| p.active).count() >= 1
        };
        let is_host = unsafe { *game::ptr_at::<u8>(rva::COOP_SIDE) == 0 };
        let link_state = unsafe { *game::ptr_at::<u8>(rva::LINK_STATE) };
        if is_host && has_extra_guests && link_state == 2 {
            mod_log!("Guarded link_close on active multi-guest Host session.");
            return;
        }
    }

    if is_global_link {
        let (listen, socks, sids) = {
            let mut st = state::lock();
            let listen = st.host_tcp_listen_socket;
            st.host_tcp_listen_socket = 0;
            let mut socks = Vec::new();
            let mut sids = Vec::new();
            for p in &mut st.peers[1..] {
                if p.tcp_socket != 0 {
                    socks.push(p.tcp_socket);
                    p.tcp_socket = 0;
                }
                if p.steam_id != 0 {
                    sids.push(p.steam_id);
                    p.steam_id = 0;
                }
                p.active = false;
            }
            (listen, socks, sids)
        };
        unsafe {
            if listen != 0 && listen != INVALID_SOCKET {
                let _ = closesocket(listen as SOCKET);
            }
            let van_peer = *game::ptr_at::<usize>(rva::LINK_TCP_PEER);
            for s in socks {
                if s != 0 && s != INVALID_SOCKET && s != van_peer {
                    let _ = closesocket(s as SOCKET);
                }
            }
            let van_sid = *game::ptr_at::<u64>(rva::LINK_PEER_STEAM_ID);
            for sid in sids {
                if sid != 0 && sid != van_sid {
                    steam_lobby::close_session_force(sid);
                }
            }
        }
    }

    let orig: FnLinkClose = unsafe { std::mem::transmute(ORIG_LINK_CLOSE.load(Ordering::Relaxed)) };
    unsafe { orig(link, ctx) };
}

/// Detour for `sub_14031d420` (`coop_leave`).
unsafe extern "C" fn detour_coop_leave(ctx: *mut c_void) {
    IN_COOP_LEAVE.store(true, Ordering::SeqCst);
    // Restore original Odin-allocated `peer_name` pointer before vanilla frees it!
    unsafe { ui::restore_hud_peer_name() };

    let orig: FnCoopLeave = unsafe { std::mem::transmute(ORIG_COOP_LEAVE.load(Ordering::Relaxed)) };
    unsafe { orig(ctx) };

    {
        let mut st = state::lock();
        st.reset_session();
    }
    IN_COOP_LEAVE.store(false, Ordering::SeqCst);
    mod_log!("Co-op session left and mod state reset.");
}

pub unsafe fn install() -> Result<usize, String> {
    let pairs: &[(&str, usize, *mut c_void, &AtomicUsize)] = &[
        ("link_send", rva::FN_LINK_SEND, detour_link_send as *mut c_void, &ORIG_LINK_SEND),
        ("link_recv", rva::FN_LINK_RECV, detour_link_recv as *mut c_void, &ORIG_LINK_RECV),
        ("link_close", rva::FN_LINK_CLOSE, detour_link_close as *mut c_void, &ORIG_LINK_CLOSE),
        ("coop_leave", rva::FN_COOP_LEAVE, detour_coop_leave as *mut c_void, &ORIG_COOP_LEAVE),
    ];

    for &(name, fn_rva, detour, slot) in pairs {
        let target = unsafe { game::ptr_at::<c_void>(fn_rva) };
        let orig = unsafe {
            MinHook::create_hook(target, detour).map_err(|e| format!("{name} hook: {e:?}"))?
        };
        slot.store(orig as usize, Ordering::SeqCst);
    }
    Ok(pairs.len())
}
