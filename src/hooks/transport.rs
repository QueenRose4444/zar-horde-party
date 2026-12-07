//! Unified Host-Relay Star-Topology Transport for BOTH Steam Networking Messages & Direct TCP.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use minhook::MinHook;
use windows_sys::Win32::Networking::WinSock::{
    accept, closesocket, ioctlsocket, recv, send, setsockopt, shutdown, tcp_keepalive, WSAGetLastError, FIONBIO,
    INVALID_SOCKET, IPPROTO_TCP, SD_SEND, SIO_KEEPALIVE_VALS, SOCKADDR, SOCKET, TCP_NODELAY, WSAECONNABORTED,
    WSAECONNRESET, WSAENETRESET, WSAETIMEDOUT, WSAEWOULDBLOCK,
};

use crate::config::MAX_SUPPORTED_PLAYERS;
use crate::game::{self, rva, OdinSlice, LOADOUT_BYTES};
use crate::hooks::{lockstep, plan_host, planning, players_net, save_hooks, steam_lobby, ui};
use crate::mod_log;
use crate::protocol::{
    self, decode_player_left, decode_player_loadout, decode_roster, encode_player_left,
    encode_roster, mod_msg, unwrap_envelope, vanilla_msg, wrap_envelope,
    AssignSlotMsg, BattleTable,
};
use crate::state::{self, PeerSlot};

// `WSAIoctl` is behind windows-sys's `Win32_System_IO` feature (for OVERLAPPED); declare it here.
#[link(name = "ws2_32")]
unsafe extern "system" {
    fn WSAIoctl(
        s: SOCKET,
        code: u32,
        in_buf: *const c_void,
        in_len: u32,
        out_buf: *mut c_void,
        out_len: u32,
        returned: *mut u32,
        overlapped: *mut c_void,
        completion: *const c_void,
    ) -> i32;
}

/// Guest: the vanilla peer socket keepalive was last applied to.
static GUEST_KEEPALIVE_SOCK: AtomicUsize = AtomicUsize::new(0);

/// Turn on TCP keepalive so a peer that vanishes without closing (cable, Wi-Fi) produces a socket
/// error instead of an endless wait (B8). Times come from `[network]` in the ini.
fn set_keepalive(sock: usize) {
    if sock == 0 || sock == INVALID_SOCKET {
        return;
    }
    let (idle, interval) = {
        let st = state::lock();
        (st.local_config.keepalive_idle_ms, st.local_config.keepalive_interval_ms)
    };
    if idle == 0 {
        return;
    }
    let ka = tcp_keepalive { onoff: 1, keepalivetime: idle, keepaliveinterval: interval };
    let mut returned = 0u32;
    let rc = unsafe {
        WSAIoctl(
            sock as SOCKET,
            SIO_KEEPALIVE_VALS,
            (&ka as *const tcp_keepalive).cast(),
            std::mem::size_of::<tcp_keepalive>() as u32,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
            std::ptr::null(),
        )
    };
    if rc != 0 {
        mod_log!("WARN: TCP keepalive could not be set on sock {sock:#x} (WSA error {}).", unsafe { WSAGetLastError() });
    } else {
        mod_log!("TCP keepalive on sock {sock:#x}: {idle} ms idle, {interval} ms interval.");
    }
}

pub unsafe fn close_socket(sock: usize) {
    if sock != 0 && sock != INVALID_SOCKET {
        unsafe {
            let _ = closesocket(sock as SOCKET);
        }
    }
}

/// Lockstep traffic that only battle members may receive while a battle runs (B9).
fn is_battle_traffic(kind: u8) -> bool {
    matches!(
        kind,
        vanilla_msg::SEAL
            | vanilla_msg::CMD
            | vanilla_msg::HASH
            | vanilla_msg::SPEED
            | vanilla_msg::RESUME
            | vanilla_msg::MENU_OFF
    )
}

type FnLinkSend = unsafe extern "C" fn(*const OdinSlice<u8>, *mut c_void);
type FnLinkRecv = unsafe extern "C" fn(*mut c_void);
type FnLinkClose = unsafe extern "C" fn(*mut c_void, *mut c_void);
type FnCoopLeave = unsafe extern "C" fn(*mut c_void);

static ORIG_LINK_SEND: AtomicUsize = AtomicUsize::new(0);
static ORIG_LINK_RECV: AtomicUsize = AtomicUsize::new(0);
static ORIG_LINK_CLOSE: AtomicUsize = AtomicUsize::new(0);
static ORIG_COOP_LEAVE: AtomicUsize = AtomicUsize::new(0);

static IN_COOP_LEAVE: AtomicBool = AtomicBool::new(false);
/// Messages for the local player, shown after this poll's messages were dispatched, so vanilla's
/// own "X joined" for the same Hello does not overwrite them.
static PENDING_TELLS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
/// Guest: messages held back while a Plan that refused one of this guest's edits waits to be
/// applied, with when (`players::notices_to_show`).
static HELD_TELLS: std::sync::Mutex<Vec<(String, u64)>> = std::sync::Mutex::new(Vec::new());
/// Guest (T-73): notice received while still in `"JOINING..."` (before Hello connected). Re-shown
/// right after `coop_leave` so a refusal like `"Lobby is full (4/4)"` survives vanilla's generic
/// `"the other player left"` / `"connection lost"` flash even if `NOTICE` and `BYE` arrive on
/// different frames.
static JOIN_REFUSAL_NOTICE: std::sync::Mutex<Option<(String, u64)>> = std::sync::Mutex::new(None);
/// Host (TCP, T-73): rejected extra sockets after sending `NOTICE` + `BYE` + `shutdown(SD_SEND)`,
/// kept briefly so the client reads the refusal before `closesocket` can emit RST.
static CLOSING_TCP_SOCKETS: std::sync::Mutex<Vec<(usize, u64)>> = std::sync::Mutex::new(Vec::new());

const JOIN_REFUSAL_WINDOW_MS: u64 = 5_000;
const REJECTED_TCP_LINGER_MS: u64 = 1_000;

fn take_fresh_join_notice(slot: &mut Option<(String, u64)>, now: u64) -> Option<String> {
    let (msg, at) = slot.take()?;
    (now.saturating_sub(at) <= JOIN_REFUSAL_WINDOW_MS).then_some(msg)
}

unsafe fn poll_closing_tcp_sockets() {
    let now = now_ms();
    let mut list = CLOSING_TCP_SOCKETS.lock().unwrap_or_else(|e| e.into_inner());
    let mut tmp = [0u8; 64];
    list.retain(|&(sock, at)| {
        let expired = now.saturating_sub(at) >= REJECTED_TCP_LINGER_MS;
        let done = if expired {
            true
        } else {
            let n = unsafe { recv(sock as SOCKET, tmp.as_mut_ptr(), tmp.len() as i32, 0) };
            n == 0 || (n < 0 && unsafe { WSAGetLastError() } != WSAEWOULDBLOCK)
        };
        if done {
            unsafe { close_socket(sock) };
            false
        } else {
            true
        }
    });
}

unsafe fn close_all_closing_tcp_sockets() {
    let drained: Vec<usize> = CLOSING_TCP_SOCKETS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .drain(..)
        .map(|(s, _)| s)
        .collect();
    for s in drained {
        unsafe { close_socket(s) };
    }
}

pub(crate) fn queue_tell(text: String) {
    PENDING_TELLS.lock().unwrap_or_else(|e| e.into_inner()).push(text);
}
static IN_LINK_RECV: AtomicBool = AtomicBool::new(false);

pub fn is_in_coop_leave() -> bool {
    IN_COOP_LEAVE.load(Ordering::Relaxed)
}

/// A TCP peer whose unsent bytes pass this is treated as gone (it stopped reading). Far above any
/// normal backlog: vanilla's largest message is capped at 0x100040 bytes.
const TCP_SEND_BUF_LIMIT: usize = 16 << 20;

pub fn now_ms() -> u64 {
    unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount64() }
}

/// Queue a raw framed packet (`[u32 LE len][payload]`) onto a TCP peer's send buffer and try flushing.
/// Returns `(ok, wsa_error)`: `ok == false` with `wsa_error == 0` means the send backlog passed
/// `TCP_SEND_BUF_LIMIT` (or invalid socket); non-zero is the WinSock error code (e.g. 10054/10053).
fn tcp_queue_and_flush(sock: usize, send_buf: &mut Vec<u8>, frame: &[u8]) -> (bool, i32) {
    if send_buf.len() + 4 + frame.len() > TCP_SEND_BUF_LIMIT {
        return (false, 0);
    }
    let len = frame.len() as u32;
    send_buf.extend_from_slice(&len.to_le_bytes());
    send_buf.extend_from_slice(frame);
    tcp_flush_only(sock, send_buf)
}

fn tcp_flush_only(sock: usize, send_buf: &mut Vec<u8>) -> (bool, i32) {
    if sock == 0 || sock == INVALID_SOCKET {
        return (false, 0);
    }
    while !send_buf.is_empty() {
        let chunk = send_buf.len().min(0x4000) as i32;
        let sent = unsafe { send(sock as SOCKET, send_buf.as_ptr(), chunk, 0) };
        if sent > 0 {
            send_buf.drain(..(sent as usize));
        } else {
            let err = unsafe { WSAGetLastError() };
            if err == WSAEWOULDBLOCK {
                return (true, 0);
            }
            return (false, err);
        }
    }
    (true, 0)
}

/// Hard TCP socket error or clean EOF that means the peer is gone immediately (T-54).
fn is_hard_tcp_error(err: i32) -> bool {
    matches!(err, 0 | WSAECONNRESET | WSAECONNABORTED | WSAETIMEDOUT | WSAENETRESET)
}

/// Host (TCP, T-54): decide whether a peer socket died on this poll and format the reason.
fn tcp_peer_disconnect_reason(
    ok_send: bool,
    send_err: i32,
    ok_recv: bool,
    recv_err: i32,
    send_failed: bool,
    prev_send_err: i32,
) -> Option<String> {
    if !ok_recv {
        return Some(if recv_err == 0 {
            "disconnected (EOF / connection closed)".to_string()
        } else {
            format!("disconnected (socket error {recv_err})")
        });
    }
    if !ok_send {
        return Some(if send_err == 0 {
            "disconnected (send failed)".to_string()
        } else {
            format!("disconnected (send socket error {send_err})")
        });
    }
    if send_failed {
        return Some(if prev_send_err != 0 {
            format!("disconnected (send socket error {prev_send_err})")
        } else {
            "stopped reading (send failed or backlog over the limit)".to_string()
        });
    }
    None
}

/// Guest (TCP, T-54): choose the hard socket error (if any) from send + recv results without
/// letting a subsequent `recv()`'s `WSAEWOULDBLOCK` overwrite a send-side `10054`/`10053`.
fn guest_tcp_fatal_error(ok_send: bool, send_err: i32, ok_recv: bool, recv_err: i32) -> Option<i32> {
    if !ok_recv && is_hard_tcp_error(recv_err) {
        Some(recv_err)
    } else if !ok_send && is_hard_tcp_error(send_err) {
        Some(send_err)
    } else {
        None
    }
}

/// Host (T-54): what to tell vanilla after processing one or more non-BYE peer departures in
/// `detour_link_recv`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HostPostDeparture {
    /// Other guests remain (or vanilla session / already leaving): keep session as is.
    KeepSession,
    /// Last connected guest just died without sending BYE: dispatch a synthetic vanilla BYE so
    /// the host leaves co-op at once through the same path as a normal leave instead of keeping
    /// the dead guest shown connected for 10+ s.
    NotifyVanillaBye,
    /// Only TCP connection dropped before ever completing Hello: return LINK_STATE 2 -> 1 so the
    /// host stays listening for another guest.
    ResetTcpListening,
}

fn host_post_departure_action(
    departed_any: bool,
    vanilla: bool,
    in_coop_leave: bool,
    remaining: usize,
    coop_phase: u8,
    peer_connected: bool,
    link_kind: u8,
    link_state: u8,
) -> HostPostDeparture {
    if !departed_any || vanilla || in_coop_leave || remaining > 0 {
        return HostPostDeparture::KeepSession;
    }
    if coop_phase == 2 && peer_connected {
        HostPostDeparture::NotifyVanillaBye
    } else if link_kind == 2 && link_state == 2 {
        HostPostDeparture::ResetTcpListening
    } else {
        HostPostDeparture::KeepSession
    }
}

/// Read all available 4-byte-LE-framed messages from a non-blocking TCP socket.
/// Returns `(frames, still_alive, socket_error)` (`socket_error` 0 for a clean close).
fn tcp_poll_frames(sock: usize, recv_buf: &mut Vec<u8>) -> (Vec<Vec<u8>>, bool, i32) {
    let mut frames = Vec::new();
    if sock == 0 || sock == INVALID_SOCKET {
        return (frames, false, 0);
    }
    let mut tmp = [0u8; 0x4000];
    let mut alive = true;
    let mut sock_err = 0;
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
                sock_err = err;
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
    (frames, alive, sock_err)
}

/// Host send policy (T4-3): the host's own vanilla messages go unwrapped to guests that get vanilla
/// traffic; wrapped (relayed) and mod messages only to guests known to run this mod. An unmodded
/// game never gets anything but vanilla messages (and the one MOD_HELLO sent before we knew).
fn may_send(p: &PeerSlot, bytes: &[u8]) -> bool {
    p.active && if protocol::is_vanilla_packet(bytes) { p.gets_vanilla } else { p.is_modded }
}

/// Host: send `bytes` as they are to guest `pid`, with no policy check (MOD_HELLO, a refusing BYE).
unsafe fn host_send_unchecked(pid: u8, bytes: &[u8]) {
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
                let _ = steam_lobby::send_message(sid, bytes);
            }
        }
    } else if link_kind == 2 {
        let p = &mut st.peers[idx];
        let (ok, err) = tcp_queue_and_flush(p.tcp_socket, &mut p.tcp_send_buf, bytes);
        if !ok && !p.send_failed {
            p.send_failed = true;
            p.send_error = err;
            mod_log!("Host TCP send failed to player {pid} (socket error {err}); dropping it on the next poll.");
        }
    }
}

/// Send a packet (vanilla unwrapped, or wrapped / mod) to guest slot `pid` on the host, if the send
/// policy allows it for that guest (handles Steam & TCP).
pub unsafe fn host_send_raw_to_peer(pid: u8, bytes: &[u8]) {
    let ok = {
        let st = state::lock();
        let idx = pid as usize;
        idx != 0 && idx < MAX_SUPPORTED_PLAYERS && may_send(&st.peers[idx], bytes)
    };
    if ok {
        unsafe { host_send_unchecked(pid, bytes) };
    }
}

/// Broadcast a packet from Host to all guests it may go to, except optional `exclude_pid`.
pub unsafe fn host_broadcast_raw(bytes: &[u8], exclude_pid: Option<u8>) {
    unsafe { host_send_where(bytes, |p| Some(p.player_id) != exclude_pid) };
}

/// Host: send a vanilla message to the right guests. While a battle runs, lockstep traffic goes only
/// to battle members, so a player who joined mid-battle never sees commands for a battle they are
/// not in (B9). `exclude_pid` = the original sender of a relayed message.
pub unsafe fn host_send_vanilla(kind: u8, bytes: &[u8], exclude_pid: Option<u8>) {
    let members_only = is_battle_traffic(kind)
        && unsafe { *game::ptr_at::<u8>(rva::COOP_IN_BATTLE) } != 0
        && state::lock().battle_active;
    unsafe {
        host_send_where(bytes, |p| {
            Some(p.player_id) != exclude_pid && (!members_only || p.battle_member)
        })
    };
}

/// Send a packet to every guest for which `pred` holds and the send policy allows it.
pub unsafe fn host_send_where(bytes: &[u8], pred: impl Fn(&PeerSlot) -> bool) {
    let link_kind = unsafe { *game::ptr_at::<u8>(rva::LINK_KIND) };
    let targets: Vec<(u8, u64)> = {
        let st = state::lock();
        st.peers[1..]
            .iter()
            .filter(|p| may_send(p, bytes) && pred(p))
            .map(|p| (p.player_id, p.steam_id))
            .collect()
    };

    if link_kind == 3 {
        for (_pid, sid) in targets {
            if sid != 0 {
                unsafe {
                    let _ = steam_lobby::send_message(sid, bytes);
                }
            }
        }
    } else if link_kind == 2 {
        let mut st = state::lock();
        for (pid, _) in targets {
            let p = &mut st.peers[pid as usize];
            if p.active {
                let (ok, err) = tcp_queue_and_flush(p.tcp_socket, &mut p.tcp_send_buf, bytes);
                if !ok && !p.send_failed {
                    p.send_failed = true;
                    p.send_error = err;
                    mod_log!("Host TCP send failed to player {pid} (socket error {err}); dropping it on the next poll.");
                }
            }
        }
    }
}

/// Send a packet from Guest to Host. Once the session is plain vanilla 2P (the host has no mod),
/// only vanilla messages go out.
pub unsafe fn guest_send_raw_to_host(bytes: &[u8]) {
    if state::vanilla_session() && !protocol::is_vanilla_packet(bytes) {
        return;
    }
    unsafe { guest_send_unchecked(bytes) };
}

unsafe fn guest_send_unchecked(bytes: &[u8]) {
    let link_kind = unsafe { *game::ptr_at::<u8>(rva::LINK_KIND) };
    if link_kind == 3 {
        let host_sid = unsafe { *game::ptr_at::<u64>(rva::LINK_PEER_STEAM_ID) };
        if host_sid != 0 {
            unsafe {
                let _ = steam_lobby::send_message(host_sid, bytes);
            }
        }
    } else if link_kind == 2 {
        let sock = unsafe { *game::ptr_at::<usize>(rva::LINK_TCP_PEER) };
        let mut st = state::lock();
        let p = &mut st.peers[0];
        let (ok, err) = tcp_queue_and_flush(sock, &mut p.tcp_send_buf, bytes);
        if !ok && !p.send_failed {
            p.send_failed = true;
            p.send_error = err;
            mod_log!("Guest TCP send to the host failed (socket error {err}).");
        }
    }
}

/// MOD_HELLO, with this player's own ID (`[identity] player_id`) for a host on direct TCP: over
/// Steam the host uses the transport's Steam ID and ignores it.
fn mod_hello_packet() -> Vec<u8> {
    let (max, id) = {
        let st = state::lock();
        (st.session_config.max_players.min(255) as u8, st.local_config.player_id)
    };
    match id {
        Some(player_id) => {
            let name = unsafe { steam_lobby::local_persona_name() };
            protocol::encode_mod_hello_with_identity(max, &protocol::HelloIdentity { player_id, name })
        }
        None => protocol::encode_mod_hello(max),
    }
}

/// Host: is `pid` the guest vanilla's own link talks to (0x733ea8 on Steam, the socket at 0x733e50
/// on TCP)?
unsafe fn is_vanilla_peer(st: &state::ModState, pid: u8) -> bool {
    let p = &st.peers[pid as usize];
    match unsafe { *game::ptr_at::<u8>(rva::LINK_KIND) } {
        3 => p.steam_id != 0 && p.steam_id == unsafe { *game::ptr_at::<u64>(rva::LINK_PEER_STEAM_ID) },
        2 => p.tcp_socket != 0 && p.tcp_socket == unsafe { *game::ptr_at::<usize>(rva::LINK_TCP_PEER) },
        _ => false,
    }
}

/// Send `AssignSlot`, `RosterUpdate`, and (to a guest vanilla is not already talking to) MOD_HELLO and
/// the cached `Hello`/`Where`/`Rules`/`Plan` to a newly joined modded guest.
unsafe fn host_onboard_new_guest(pid: u8) {
    players_net::on_guest_onboarded();
    // Its co-op save slot first: the WHERE and Plan below carry its own savings and cash.
    unsafe { save_hooks::on_guest_joined(pid) };
    let in_battle = unsafe { *game::ptr_at::<u8>(rva::COOP_IN_BATTLE) != 0 };
    if in_battle {
        mod_log!("Guest slot {pid} joined during a battle: spectator until the next battle starts.");
    }
    let (assign_pkt, cached_hello, cached_where, cached_rules, cached_plan, existing_loadouts, vanilla_sync) = {
        let mut st = state::lock();
        st.peers[0].active = true;
        if st.peers[0].name.is_empty() {
            let local_name = unsafe { steam_lobby::local_persona_name() };
            st.peers[0].name = if local_name.is_empty() { "Host".to_string() } else { local_name };
        }
        let assign = AssignSlotMsg::from_config(pid, &st.session_config).encode();
        let p = &mut st.peers[pid as usize];
        p.sent_initial_sync = true;
        // The guest vanilla talks to already got (or is about to get) vanilla's own Hello/Where/...
        let vanilla_sync = !p.gets_vanilla;
        p.gets_vanilla = true;
        let mut loadouts = Vec::new();
        for p in &st.peers {
            if p.active && p.player_id != pid && p.loadout_known {
                loadouts.push((p.player_id, p.loadout));
            }
        }
        (
            wrap_envelope(0, 0, &assign),
            st.cached_hello.clone(),
            st.cached_where.clone(),
            st.cached_rules.clone(),
            st.cached_plan.clone(),
            loadouts,
            vanilla_sync,
        )
    };

    mod_log!(
        "Host onboarding new guest slot {pid} (hello={}, where={}, rules={}, plan={}, loadouts={}, vanilla_sync={vanilla_sync})",
        cached_hello.is_some(),
        cached_where.is_some(),
        cached_rules.is_some(),
        cached_plan.is_some(),
        existing_loadouts.len()
    );

    unsafe {
        // MOD_HELLO first, so the guest knows this host is modded before any Hello from it.
        host_send_unchecked(pid, &mod_hello_packet());
        host_send_raw_to_peer(pid, &assign_pkt);
        if vanilla_sync {
            if let Some(h) = cached_hello {
                host_send_raw_to_peer(pid, &h);
            }
        }
        host_broadcast_roster();
        for (lpid, bytes) in existing_loadouts {
            let lpkt = wrap_envelope(lpid, 0, &protocol::encode_player_loadout(lpid, &bytes));
            host_send_raw_to_peer(pid, &lpkt);
        }
        if vanilla_sync {
            if let Some(w) = cached_where {
                host_send_raw_to_peer(pid, &save_hooks::where_for(pid, &w));
            }
            if let Some(r) = cached_rules {
                host_send_raw_to_peer(pid, &r);
            }
            if let Some(p) = cached_plan {
                host_send_raw_to_peer(pid, &plan_host::plan_for_new_guest(&p, pid));
            }
        }
    }
}

/// Broadcast updated roster to all modded guests and refresh local HUD `peer_name`.
pub unsafe fn host_broadcast_roster() {
    if state::vanilla_session() {
        return;
    }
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

/// Host, Steam: make sure the guest vanilla's link talks to (0x733ea8) has a slot that gets the
/// host's vanilla messages. Never re-adds a guest that left (T4-5).
unsafe fn host_ensure_steam_vanilla_peer() {
    let van_sid = unsafe { *game::ptr_at::<u64>(rva::LINK_PEER_STEAM_ID) };
    if van_sid == 0 {
        return;
    }
    let mut st = state::lock();
    st.peers[0].active = true;
    if let Some((pid, is_new)) = st.find_or_alloc_steam_guest(van_sid) {
        let newly = {
            let p = &mut st.peers[pid as usize];
            let newly = !p.gets_vanilla;
            p.gets_vanilla = true;
            if p.last_rx_ms == 0 {
                p.last_rx_ms = now_ms();
            }
            if p.since_ms == 0 {
                p.since_ms = now_ms();
            }
            newly
        };
        drop(st);
        if newly {
            mod_log!("Host: Steam guest {van_sid} (vanilla's own peer) is slot {pid}{}.", if is_new { " (new)" } else { "" });
        }
    }
}

/// Detour for `sub_1400608a0` (`link_send`).
unsafe extern "C" fn detour_link_send(slice: *const OdinSlice<u8>, ctx: *mut c_void) {
    unsafe { steam_lobby::ensure_connect_timeout() };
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
    let vanilla = state::vanilla_session();

    // The local battle hash: `sub_140422cf0` sends it right after computing it ([1..9] tick,
    // [9..17] hash, the layout the receiver reads at 0x14033e4c9). Check it against every remote player.
    if msg_kind == vanilla_msg::HASH && payload.len() >= 17 {
        let tick = i64::from_le_bytes(payload[1..9].try_into().unwrap());
        let hash = u64::from_le_bytes(payload[9..17].try_into().unwrap());
        lockstep::record_local_hash(tick, hash);
    }

    if is_host {
        if link_kind == 3 {
            unsafe { host_ensure_steam_vanilla_peer() };
        }
        if vanilla {
            // Plain 2P: vanilla's message, unwrapped, to the one guest.
            unsafe { host_send_where(payload, |_| true) };
            return;
        }
        // Cache key Host initialization messages for late-joining guests (Player 3, 4...).
        let target_override = {
            let mut st = state::lock();
            match msg_kind {
                vanilla_msg::HELLO => {
                    st.cached_hello = Some(payload.to_vec());
                    // The name the guests' vanilla shows for the host.
                    if let Some(nm) = protocol::parse_vanilla_hello_name(payload) {
                        if !nm.is_empty() {
                            st.peers[0].name = nm;
                        }
                    }
                }
                vanilla_msg::WHERE => st.cached_where = Some(payload.to_vec()),
                vanilla_msg::RULES => st.cached_rules = Some(payload.to_vec()),
                vanilla_msg::PLAN => st.cached_plan = Some(payload.to_vec()),
                _ => {}
            }
            st.send_target_override
        };

        if msg_kind == vanilla_msg::HELLO {
            // MOD_HELLO goes just ahead of the Hello on the same ordered stream (T4-3).
            let hello = mod_hello_packet();
            let pids: Vec<u8> = {
                let st = state::lock();
                st.peers[1..].iter().filter(|p| p.active && p.gets_vanilla).map(|p| p.player_id).collect()
            };
            for pid in pids {
                unsafe { host_send_unchecked(pid, &hello) };
            }
        }

        if matches!(msg_kind, vanilla_msg::WHERE | vanilla_msg::PLAN) {
            // A continue's save is read before its first WHERE or Plan goes out.
            unsafe { save_hooks::load_if_pending(ctx, "first WHERE/Plan") };
        }
        if msg_kind == vanilla_msg::START_BATTLE {
            unsafe { host_start_battle(payload) };
        } else if msg_kind == vanilla_msg::WHERE && unsafe { save_hooks::host_send_where_per_guest(payload, target_override) } {
            // Each guest (or targeted guest, missed item (a)) got its own carried savings.
        } else if msg_kind == vanilla_msg::PLAN {
            // Every guest gets its own Plan: own lines, ack, refused list, gift, reprice (T2-02..05).
            unsafe { plan_host::host_send_plan(payload, target_override) };
        } else if let Some(pid) = target_override {
            unsafe { host_send_raw_to_peer(pid, payload) };
        } else {
            unsafe { host_send_vanilla(msg_kind, payload, None) };
        }
    } else {
        if !vanilla {
            if msg_kind == vanilla_msg::HELLO {
                // Tell the host this game is modded, just ahead of the Hello (an unmodded host drops it).
                unsafe { guest_send_unchecked(&mod_hello_packet()) };
            }
            // READY(1): the loadout this player readies with goes to the host just ahead of the READY on
            // the same ordered stream, so the host's battle table always has it (B3).
            if msg_kind == vanilla_msg::READY && payload.len() >= 18 && payload[17] != 0 {
                unsafe { planning::broadcast_local_loadout() };
            }
        }
        // A player's own vanilla messages go unwrapped: the host knows who sent them (T4-3).
        unsafe { guest_send_raw_to_host(payload) };
    }
}

/// Host: vanilla is sending START_BATTLE (`sub_140363e80` sends it before it runs the battle start
/// itself, 0x14036420f/0x140364225). Build the battle table (host's loadout now + each ready guest's
/// loadout from its pre-READY announcement), keep it for the local start, and send table then
/// START_BATTLE to each battle member only. Active guests who are not ready (joined after the others
/// readied) sit this battle out as spectators on every machine (B3, B9).
unsafe fn host_start_battle(start_payload: &[u8]) {
    let (table, targets, spectators) = {
        let mut st = state::lock();
        st.battle_seq = st.battle_seq.wrapping_add(1);
        let mut host_loadout = [0u8; LOADOUT_BYTES];
        unsafe {
            std::ptr::copy_nonoverlapping(game::ptr_at::<u8>(rva::LOCAL_LOADOUT), host_loadout.as_mut_ptr(), LOADOUT_BYTES);
        }
        st.peers[0].loadout = host_loadout;
        st.peers[0].loadout_known = true;
        let mut entries = vec![(0u8, host_loadout)];
        let mut targets = Vec::new();
        let mut spectators = Vec::new();
        for p in &st.peers[1..] {
            // A connection that has not said Hello is not in the game (review finding 7).
            if !state::ModState::is_player(p) {
                continue;
            }
            if !p.ready {
                spectators.push(p.player_id);
                continue;
            }
            let l = if p.loadout_known {
                p.loadout
            } else {
                // A guest that never announced a loadout (older mod): its own loadout mirror from
                // its plan edits (vanilla's single mirror holds only one guest's).
                mod_log!("WARN: no loadout announced by player {}; using its loadout from its plan edits.", p.player_id);
                st.planners[p.player_id as usize].loadout
            };
            entries.push((p.player_id, l));
            targets.push(p.player_id);
        }
        let table = BattleTable { battle_seq: st.battle_seq, entries };
        st.pending_table = Some(table.clone());
        (table, targets, spectators)
    };
    mod_log!(
        "Host starting battle #{}: members {:?}, spectators {:?}.",
        table.battle_seq,
        table.entries.iter().map(|e| e.0).collect::<Vec<_>>(),
        spectators
    );
    // Takeovers of co-op save slots by the members are final now.
    unsafe { save_hooks::on_battle_start(&targets) };
    let table_pkt = wrap_envelope(0, 0, &table.encode());
    for pid in targets {
        // Each member's START carries its own cash and loadout, not the last editor's (T2-04).
        let start = plan_host::start_for(start_payload, pid, &table);
        unsafe {
            host_send_raw_to_peer(pid, &table_pkt);
            host_send_raw_to_peer(pid, &start);
        }
    }
}

/// Host: guest `pid` is gone (TCP closed, Bye, left the Steam lobby, timed out, refused). Every frame
/// received from them was already relayed and dispatched, so their sealed tick is final: tell
/// everyone, with that tick, so all machines keep their slot in the lockstep until exactly that
/// point (B8). Also closes their socket or Steam session (T4-6), keeps a Steam guest from being
/// re-added while it is still listed in the lobby (T4-5), and moves vanilla's own link off them.
pub unsafe fn host_handle_departure(pid: u8, reason: &str) -> bool {
    unsafe { host_departure(pid, reason, true) }
}

/// `close_steam` = false keeps a Steam session open so a last message (a refusing BYE) still gets
/// there; it is closed once that guest has left the lobby (`host_steam_discover`). Returns `true`
/// when `pid` was active and has now been departed.
unsafe fn host_departure(pid: u8, reason: &str, close_steam: bool) -> bool {
    let idx = pid as usize;
    if idx == 0 || idx >= MAX_SUPPORTED_PLAYERS {
        return false;
    }
    let in_battle = unsafe { *game::ptr_at::<u8>(rva::COOP_IN_BATTLE) } != 0;
    let (sock, sid, kept) = {
        let mut st = state::lock();
        if !st.peers[idx].active {
            return false;
        }
        let sock = st.peers[idx].tcp_socket;
        let sid = st.peers[idx].steam_id;
        if sid != 0 && !st.departed_sids.contains(&sid) {
            st.departed_sids.push(sid);
        }
        // Their co-op save slot waits for them, money and builds (before the slot is emptied).
        unsafe { save_hooks::on_guest_leaving(&mut st, pid) };
        (sock, sid, st.mark_departed(pid, None, in_battle))
    };
    if let Some(fin) = kept {
        unsafe { lockstep::on_member_departed(pid, fin) };
    }
    mod_log!("Host: guest slot {pid} {reason}.");
    if state::vanilla_session() {
        // Plain 2P: the one guest is gone; vanilla shows "link broken" and leaves, as it would.
        unsafe { *game::ptr_at::<u8>(rva::LINK_STATE) = 3 };
    }
    unsafe {
        if sock != 0 && sock != INVALID_SOCKET {
            close_socket(sock);
            // Vanilla's link_close closes 0x733e50 when it is non-zero (0x1400bbd14): never let it
            // close a handle number Windows may have reused for another socket (review item 5).
            let van_peer = game::ptr_at::<usize>(rva::LINK_TCP_PEER);
            if *van_peer == sock {
                *van_peer = 0;
            }
        }
        if sid != 0 {
            let van_sid = game::ptr_at::<u64>(rva::LINK_PEER_STEAM_ID);
            if *van_sid == sid && !state::vanilla_session() {
                // Vanilla tears the whole session down when its one peer leaves (T4-2): point it at a
                // guest that is still here before its lobby/session events arrive.
                let next = {
                    let st = state::lock();
                    st.peers[1..]
                        .iter()
                        .find(|p| p.active && p.gets_vanilla && p.steam_id != 0 && p.steam_id != sid)
                        .map(|p| (p.player_id, p.steam_id))
                };
                if let Some((npid, nsid)) = next {
                    *van_sid = nsid;
                    mod_log!("Host: vanilla's Steam peer moved from {sid} to slot {npid} ({nsid}).");
                }
            }
            if *van_sid != sid && close_steam {
                steam_lobby::close_session_force(sid);
            }
        }
        host_broadcast_raw(&wrap_envelope(0, 0, &encode_player_left(pid, kept)), None);
        host_broadcast_roster();
    }
    true
}

/// Host: drop guest `pid` that may not stay (an unmodded game in a modded session): a vanilla BYE
/// first, so its game leaves cleanly, then the usual departure.
unsafe fn host_refuse_guest(pid: u8, reason: &str) {
    unsafe {
        host_send_unchecked(pid, &[vanilla_msg::BYE]);
        host_departure(pid, reason, false);
    }
}

/// Host (Steam, T-73): send the lobby-full notice + vanilla BYE to a slotless peer.
unsafe fn host_send_full_steam_refusal(sid: u64, occupied: usize, max_players: usize, log: bool) {
    let notice = crate::players::lobby_full_notice(occupied, max_players);
    if log {
        let pname = unsafe { steam_lobby::friend_persona_name(sid) };
        mod_log!("Host: lobby is full ({occupied}/{max_players}); refusing Steam peer {sid} ({pname:?}).");
    }
    unsafe {
        let _ = steam_lobby::accept_session(sid);
        if !state::vanilla_session() {
            let pkt = wrap_envelope(0, 0, &protocol::encode_notice(&notice));
            let _ = steam_lobby::send_message(sid, &pkt);
        }
        let _ = steam_lobby::send_message(sid, &[vanilla_msg::BYE]);
    }
}

/// Host, Steam: allocate slots for lobby members not seen yet and accept their sessions. Their
/// MOD_HELLO and Hello then onboard them (`process_incoming_packet`).
unsafe fn host_steam_discover(members: &[u64]) {
    let my_sid = unsafe { steam_lobby::my_steam_id() };
    let mut newly_added = Vec::new();
    let mut full_refusals = Vec::new();
    {
        let mut st = state::lock();
        st.peers[0].active = true;
        st.peers[0].steam_id = my_sid;
        // A guest that left can come back once it is out of the lobby; its session is closed then
        // at the latest (a refused guest's was kept open for the BYE).
        let gone: Vec<u64> = st.departed_sids.iter().copied().filter(|s| !members.contains(s)).collect();
        st.departed_sids.retain(|s| members.contains(s));
        st.refused_full_sids.retain(|&(s, _)| members.contains(&s));
        for sid in gone {
            unsafe { steam_lobby::close_session_force(sid) };
        }
        for &sid in members {
            if sid == 0 || sid == my_sid {
                continue;
            }
            if let Some((pid, true)) = st.find_or_alloc_steam_guest(sid) {
                st.peers[pid as usize].last_rx_ms = now_ms();
                st.peers[pid as usize].since_ms = now_ms();
                newly_added.push((pid, sid));
            } else if let state::SlotlessSteamAction::RefuseFull { occupied, max_players } =
                st.classify_slotless_steam_peer(sid)
            {
                full_refusals.push((sid, occupied, max_players));
            }
        }
    }
    for (pid, sid) in newly_added {
        let pname = unsafe { steam_lobby::friend_persona_name(sid) };
        if !pname.is_empty() {
            let mut st = state::lock();
            if st.peers[pid as usize].name.is_empty() {
                st.peers[pid as usize].name = pname.clone();
            }
        }
        mod_log!("Discovered new Steam lobby member slot {pid} (steam_id={sid}, name {pname:?}); waiting for its Hello.");
    }
    // Accept every waiting guest's session, the new ones and those whose request had not arrived
    // at the last poll (B-RS1: on real Steam it comes 0.4-0.6 s after the lobby shows the member).
    let pending = state::lock().pending_steam_accepts(members);
    for (pid, sid) in pending {
        if unsafe { steam_lobby::accept_session(sid) } {
            let mut st = state::lock();
            let p = &mut st.peers[pid as usize];
            if p.active && p.steam_id == sid {
                p.steam_accepted = true;
                drop(st);
                mod_log!("Accepted Steam session of slot {pid} (steam_id={sid}).");
            }
        }
    }
    for (sid, occupied, max_players) in full_refusals {
        unsafe { host_send_full_steam_refusal(sid, occupied, max_players, true) };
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
        set_keepalive(client as usize);

        let allocated = {
            let mut st = state::lock();
            st.peers[0].active = true;
            let pid = st.alloc_tcp_guest(client as usize);
            if let Some(pid) = pid {
                st.peers[pid as usize].last_rx_ms = now_ms();
                st.peers[pid as usize].since_ms = now_ms();
            }
            pid
        };

        match allocated {
            Some(pid) => {
                mod_log!("Host TCP accepted guest slot {pid} (sock={:#x})", client);
                let link_state_ptr = unsafe { game::ptr_at::<u8>(rva::LINK_STATE) };
                if unsafe { *link_state_ptr != 2 } {
                    // First guest: vanilla's own link. State 1 -> 2 inside link_recv makes vanilla send
                    // its Hello next (0x14000ec46..0x14000ec5b), with our MOD_HELLO just ahead of it.
                    unsafe {
                        *game::ptr_at::<usize>(rva::LINK_TCP_PEER) = client as usize;
                        *link_state_ptr = 2;
                    }
                    state::lock().peers[pid as usize].gets_vanilla = true;
                }
                // Guests 2..N: onboarded when their MOD_HELLO + Hello arrive.
            }
            None => {
                let (occupied, max_players) = state::lock().guest_capacity_status();
                let notice = crate::players::lobby_full_notice(occupied, max_players);
                mod_log!("Host TCP lobby full ({occupied}/{max_players}); refusing extra connection.");
                let mut buf = Vec::with_capacity(64);
                let pkt = wrap_envelope(0, 0, &protocol::encode_notice(&notice));
                let _ = tcp_queue_and_flush(client as usize, &mut buf, &pkt);
                let _ = tcp_queue_and_flush(client as usize, &mut buf, &[vanilla_msg::BYE]);
                unsafe {
                    let _ = shutdown(client, SD_SEND);
                }
                let mut list = CLOSING_TCP_SOCKETS.lock().unwrap_or_else(|e| e.into_inner());
                if list.len() >= 8 {
                    let (old, _) = list.remove(0);
                    unsafe { close_socket(old) };
                }
                list.push((client as usize, now_ms()));
            }
        }
    }
}

/// Host: a guest's Hello came without a matching MOD_HELLO (no mod, or another version). If it is
/// vanilla's own peer and nobody else has joined, the session becomes plain vanilla 2P; otherwise
/// that guest is refused. Returns whether its Hello goes on to vanilla.
unsafe fn host_on_unmodded_hello(pid: u8, name: &str) -> bool {
    let link_kind = unsafe { *game::ptr_at::<u8>(rva::LINK_KIND) };
    let (vpeer, others_onboarded, others) = {
        let st = state::lock();
        let others: Vec<u8> = st.peers[1..]
            .iter()
            .filter(|p| p.active && p.player_id != pid)
            .map(|p| p.player_id)
            .collect();
        let onboarded = others.iter().any(|&o| st.peers[o as usize].sent_initial_sync);
        (unsafe { is_vanilla_peer(&st, pid) }, onboarded, others)
    };
    let who = if name.is_empty() { format!("Player {}", pid + 1) } else { name.to_string() };
    if vpeer && !others_onboarded {
        // A roster label may already be in `peer_name` (an earlier joiner was refused and the
        // roster went out): vanilla's Hello is about to free `peer_name`, so give it its own
        // buffer back before the session turns vanilla (review finding 1).
        unsafe { ui::restore_hud_peer_name() };
        state::set_vanilla_session(true);
        mod_log!(
            "Host: {who} (slot {pid}) has no More Players mod (or another version): plain vanilla 2-player co-op; {} other connecting guest(s) dropped.",
            others.len()
        );
        for o in others {
            unsafe { host_refuse_guest(o, "dropped: this game became a plain 2-player game") };
        }
        let listen = std::mem::replace(&mut state::lock().host_tcp_listen_socket, 0);
        if listen != 0 && listen != INVALID_SOCKET {
            unsafe { close_socket(listen) };
        }
        if link_kind == 3 {
            let lobby = unsafe { *game::ptr_at::<u64>(rva::COOP_LOBBY_ID) };
            let ok = unsafe { steam_lobby::set_lobby_member_limit(lobby, 2) };
            mod_log!("Host: Steam lobby {lobby} capped to 2 members (ok={ok}).");
        }
        queue_tell(crate::players::no_mod_notice(&who));
        true
    } else {
        unsafe { host_refuse_guest(pid, "refused: no More Players mod (or another version) in a modded game") };
        queue_tell(crate::players::refused_no_mod_notice(&who));
        false
    }
}

/// Process a single received packet (unwrapping a `"ZM"` envelope if present).
/// Returns `Some((sender_id, vanilla_payload))` if it should be dispatched to `coop_handle_msg`.
unsafe fn process_incoming_packet(
    is_host: bool,
    transport_sender_id: u8,
    raw: Vec<u8>,
) -> Option<(u8, Vec<u8>)> {
    let vanilla = state::vanilla_session();
    {
        let mut st = state::lock();
        let idx = transport_sender_id as usize;
        // Host: frames polled together with ones that got this guest refused or dropped earlier
        // in the same poll are not processed (review finding 9): the slot is gone (or, on Steam,
        // a late message must not act for a slot that is empty now).
        if is_host && (idx == 0 || idx >= MAX_SUPPORTED_PLAYERS || !st.peers[idx].active) {
            drop(st);
            if crate::logger::verbose() {
                mod_log!("Host: dropped a {}-byte frame from slot {transport_sender_id}, which is no longer connected.", raw.len());
            }
            return None;
        }
        if idx < MAX_SUPPORTED_PLAYERS {
            st.peers[idx].last_rx_ms = now_ms();
        }
    }

    // MOD_HELLO travels unwrapped (it must be harmless to an unmodded game).
    if let Some((proto, max)) = protocol::decode_mod_hello(&raw) {
        let ours = proto == protocol::MOD_PROTO_VERSION;
        let mut st = state::lock();
        if is_host {
            let idx = transport_sender_id as usize;
            let ident = protocol::decode_mod_hello_identity(&raw);
            if idx > 0 && idx < MAX_SUPPORTED_PLAYERS {
                st.peers[idx].is_modded = ours;
                if let Some(i) = &ident {
                    st.peers[idx].player_key = Some(i.player_id);
                    if st.peers[idx].name.is_empty() && !i.name.trim().is_empty() {
                        st.peers[idx].name = i.name.trim().to_string();
                    }
                }
            }
            drop(st);
            mod_log!(
                "Host: MOD_HELLO from slot {transport_sender_id}: protocol {proto} (mine {}), max_players {max}, stated ID {}.",
                protocol::MOD_PROTO_VERSION,
                ident.map_or("none".to_string(), |i| format!("local:{:032x}", i.player_id))
            );
        } else if st.host_modded.is_none() || !ours {
            st.host_modded = Some(ours);
            drop(st);
            mod_log!("Guest: MOD_HELLO from the host: protocol {proto} (mine {}), max_players {max}.", protocol::MOD_PROTO_VERSION);
        }
        return None;
    }

    let (sender_id, payload) = match unwrap_envelope(&raw) {
        Some(env) => {
            let mut st = state::lock();
            if is_host {
                // A legacy (pre-handshake) modded guest wraps everything.
                if (transport_sender_id as usize) < MAX_SUPPORTED_PLAYERS && !st.peers[transport_sender_id as usize].hello_seen {
                    st.peers[transport_sender_id as usize].is_modded = true;
                }
                (transport_sender_id, env.payload.to_vec())
            } else {
                if st.host_modded.is_none() {
                    // A legacy (pre-handshake) modded host wraps everything.
                    st.host_modded = Some(true);
                }
                (env.sender_id, env.payload.to_vec())
            }
        }
        None => (transport_sender_id, raw),
    };

    if payload.is_empty() {
        return None;
    }

    let kind = payload[0];

    if vanilla {
        // Plain 2P: vanilla messages only, straight to vanilla.
        return protocol::is_vanilla_packet(&payload).then_some((sender_id, payload));
    }

    // Guest: the host's Hello decides the session kind (its MOD_HELLO came just before it).
    if !is_host && kind == vanilla_msg::HELLO && sender_id == 0 {
        *JOIN_REFUSAL_NOTICE.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let modded = state::lock().host_modded == Some(true);
        if !modded {
            state::set_vanilla_session(true);
            mod_log!("Guest: the host has no More Players mod (or another version): plain vanilla 2-player co-op.");
            return Some((sender_id, payload));
        }
    }

    // Handle mod-only control messages (0x80+).
    if kind >= 0x80 {
        // Colours, cursors and build owners (players_net).
        if players_net::handle(is_host, sender_id, &payload) {
            return None;
        }
        match kind {
            // Only the host assigns slots: a guest must never change the host's id.
            mod_msg::ASSIGN_SLOT if is_host => {
                mod_log!("WARN: AssignSlot from player {sender_id} ignored on the host.");
            }
            mod_msg::ASSIGN_SLOT => {
                if let Some(msg) = AssignSlotMsg::decode(&payload) {
                    mod_log!(
                        "Guest received AssignSlot: my_id={}, max_players={}, money_mode={:?}, coop_bonus={}%, sp_bonus={}%, extra_bonus={:.2}, mult={:.2}, ownership={:?}, rescale={:?}, carry={:?}, absent_builds={:?}, absent_money={:?}",
                        msg.your_player_id,
                        msg.max_players,
                        msg.money_mode,
                        msg.coop_bonus_percent,
                        msg.sp_coop_bonus_percent,
                        msg.extra_player_bonus,
                        msg.money_multiplier,
                        msg.ownership_mode,
                        msg.money_rescale,
                        msg.carry_share,
                        msg.absent_builds,
                        msg.absent_money
                    );
                    let mut st = state::lock();
                    st.my_player_id = msg.your_player_id;
                    st.session_config.max_players = (msg.max_players as usize).clamp(2, MAX_SUPPORTED_PLAYERS);
                    st.session_config.money_mode = msg.money_mode;
                    st.session_config.coop_bonus_percent = msg.coop_bonus_percent.min(100);
                    st.session_config.sp_coop_bonus_percent = msg.sp_coop_bonus_percent.min(100);
                    st.session_config.extra_player_bonus = msg.extra_player_bonus;
                    st.session_config.fixed_per_player_share = msg.fixed_per_player_share;
                    st.session_config.money_multiplier = msg.money_multiplier;
                    st.session_config.ownership_mode = msg.ownership_mode;
                    st.session_config.money_rescale = msg.money_rescale;
                    st.session_config.carry_share = msg.carry_share;
                    st.session_config.player_ids = msg.player_ids;
                    st.session_config.unknown_players = msg.unknown_players;
                    st.session_config.absent_builds = msg.absent_builds;
                    st.session_config.absent_money = msg.absent_money;
                    st.session_config.start_save_solo = msg.start_save_solo;
                    st.peers[0].active = true;
                    st.peers[0].joined = true;
                    if (msg.your_player_id as usize) < MAX_SUPPORTED_PLAYERS {
                        st.peers[msg.your_player_id as usize].active = true;
                        st.peers[msg.your_player_id as usize].joined = true;
                    }
                }
            }
            mod_msg::ROSTER_UPDATE if !is_host => {
                if let Some(entries) = decode_roster(&payload) {
                    let display = {
                        let mut st = state::lock();
                        for p in &mut st.peers {
                            p.active = false;
                            p.joined = false;
                        }
                        // The host's roster lists the players in the game only (review finding 7).
                        for e in &entries {
                            let idx = e.player_id as usize;
                            if idx < MAX_SUPPORTED_PLAYERS {
                                st.peers[idx].active = true;
                                st.peers[idx].joined = true;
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
                    // A guest may only announce its own loadout (the host trusts the transport id).
                    let pid = if is_host { sender_id } else { pid };
                    if (pid as usize) < MAX_SUPPORTED_PLAYERS && bytes.len() == LOADOUT_BYTES {
                        let mut st = state::lock();
                        st.peers[pid as usize].loadout.copy_from_slice(bytes);
                        st.peers[pid as usize].loadout_known = true;
                        mod_log!("Planning loadout from player {pid} recorded.");
                    }
                }
            }
            // Must stay in order with this guest's PLAN_EDITs, which are queued at dispatch
            // (after this poll's frames are read): handed on with them (review finding 2).
            mod_msg::MONEY_FRAME if is_host && protocol::decode_money_frame(&payload).is_some() => {
                return Some((sender_id, payload));
            }
            mod_msg::BATTLE_TABLE => {
                if !is_host {
                    if let Some(t) = BattleTable::decode(&payload) {
                        mod_log!(
                            "Battle table #{} received: members {:?}.",
                            t.battle_seq,
                            t.entries.iter().map(|e| e.0).collect::<Vec<_>>()
                        );
                        state::lock().pending_table = Some(t);
                    } else {
                        mod_log!("WARN: malformed battle table ignored.");
                    }
                }
            }
            mod_msg::CASH_REPORT if is_host => {
                if let Some(r) = protocol::decode_cash_report(&payload) {
                    save_hooks::on_cash_report(sender_id, r);
                }
            }
            // B-DUP: handled at once; it carries the guest's edit seq, so its order against the
            // guest's held-back edits does not matter (`PlannerSlot::plan_applied`).
            mod_msg::PLAN_APPLIED if is_host => {
                if let Some((no, seq)) = protocol::decode_plan_applied(&payload) {
                    plan_host::on_plan_applied(sender_id, no, seq);
                }
            }
            mod_msg::CASH_ADJUST if !is_host && sender_id == 0 => {
                if let Some((serial, delta)) = protocol::decode_cash_adjust(&payload) {
                    unsafe { save_hooks::on_cash_adjust(serial, delta) };
                }
            }
            mod_msg::NOTICE if !is_host && sender_id == 0 => {
                if let Some(text) = protocol::decode_notice(&payload) {
                    if unsafe { *game::ptr_at::<u8>(rva::COOP_PEER_CONNECTED) } == 0 {
                        *JOIN_REFUSAL_NOTICE.lock().unwrap_or_else(|e| e.into_inner()) = Some((text.clone(), now_ms()));
                    }
                    queue_tell(text);
                }
            }
            mod_msg::PLAYER_LEFT if !is_host => {
                if let Some((pid, final_sealed)) = decode_player_left(&payload) {
                    let in_battle = unsafe { *game::ptr_at::<u8>(rva::COOP_IN_BATTLE) } != 0;
                    let (kept, display) = {
                        let mut st = state::lock();
                        let kept = st.mark_departed(pid, final_sealed, in_battle);
                        let entries = st.build_roster();
                        (kept, protocol::format_roster_display(st.my_player_id, &entries))
                    };
                    mod_log!("Player {pid} left the session (final sealed tick {final_sealed:?}).");
                    if let Some(fin) = kept {
                        unsafe { lockstep::on_member_departed(pid, fin) };
                    }
                    if !display.is_empty() {
                        unsafe { ui::set_hud_peer_name(&display) };
                    }
                }
            }
            _ => {}
        }
        return None;
    }

    if !protocol::is_vanilla_packet(&payload) {
        return None;
    }

    // Host: a guest's first Hello. Modded: onboard it. Unmodded: plain 2P or refuse (T4-3).
    if is_host && kind == vanilla_msg::HELLO {
        let idx = sender_id as usize;
        if idx == 0 || idx >= MAX_SUPPORTED_PLAYERS {
            return None;
        }
        let name = protocol::parse_vanilla_hello_name(&payload).unwrap_or_default();
        let (first, modded, onboarded) = {
            let mut st = state::lock();
            let p = &mut st.peers[idx];
            if !name.is_empty() {
                p.name = name.clone();
            }
            let first = !p.hello_seen;
            p.hello_seen = true;
            (first, p.is_modded, p.sent_initial_sync)
        };
        if first && !modded {
            let accepted = unsafe { host_on_unmodded_hello(sender_id, &name) };
            if accepted {
                // Plain vanilla 2P: this guest is the one player besides the host.
                state::lock().peers[idx].joined = true;
            }
            return accepted.then_some((sender_id, payload));
        }
        // A modded guest is a player from its Hello on (review finding 7): it now counts for the
        // money split and the READY gate, and the roster below lists it.
        state::lock().peers[idx].joined = true;
        if !onboarded {
            unsafe { host_onboard_new_guest(sender_id) };
        } else {
            unsafe { host_broadcast_roster() };
        }
    }

    // Host relays broadcast-worthy vanilla packets from one guest to all OTHER guests
    // (lockstep traffic only to battle members while a battle runs).
    if is_host && protocol::should_host_relay_to_other_guests(kind) {
        let relay = wrap_envelope(sender_id, 0, &payload);
        unsafe { host_send_vanilla(kind, &relay, Some(sender_id)) };
    }

    Some((sender_id, payload))
}

/// Logged once per battle: a player still loading it after this long (they are not timed out).
const SLOW_LOAD_WARN_MS: u64 = 60_000;
/// Bit per player already logged as a slow loader this battle.
static SLOW_LOAD_LOGGED: AtomicUsize = AtomicUsize::new(0);

/// During a battle: players this machine is waiting on (their last seal is at or below the current
/// battle tick) from whom nothing arrived for `battle_stall_timeout_ms` (review item 5). The host
/// checks its guests; a guest checks only the host (the host times out the other guests). A
/// player that has sealed nothing of this battle yet is still loading it: only
/// `battle_load_timeout_ms` applies to it (0 = never, the default; review finding 13).
fn stalled_players(is_host: bool) -> Vec<u8> {
    if state::vanilla_session() || unsafe { *game::ptr_at::<u8>(rva::COOP_IN_BATTLE) } == 0 {
        SLOW_LOAD_LOGGED.store(0, Ordering::Relaxed);
        return Vec::new();
    }
    let tick = unsafe { *game::ptr_at::<i64>(rva::COOP_TICK) };
    let now = now_ms();
    let st = state::lock();
    let stall = u64::from(st.local_config.battle_stall_timeout_ms);
    let load = u64::from(st.local_config.battle_load_timeout_ms);
    let me = lockstep::local_player_id(&st);
    for pid in st.slow_loaders(me, now, SLOW_LOAD_WARN_MS) {
        let bit = 1usize << pid;
        if SLOW_LOAD_LOGGED.fetch_or(bit, Ordering::Relaxed) & bit == 0 {
            mod_log!("Player {pid} is still loading the battle after {} s; waiting for it.", SLOW_LOAD_WARN_MS / 1000);
        }
    }
    st.stalled_players(is_host, me, tick, now, stall, load)
}

/// Poll `mods/configs/zar-more-players.ini` (~1s interval) for live hot-reload without restarting the game.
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
                let max_changed = is_host && st.session_config.max_players != new_cfg.max_players;
                st.local_config = new_cfg.clone();
                if is_host {
                    if st.session_config.ownership_mode != new_cfg.ownership_mode
                        || st.session_config.absent_builds != new_cfg.absent_builds
                    {
                        // Each guest's Plan shows other guests' builds as its own (shared) or not,
                        // and host control of away builds changes the host's partner index (D-24).
                        unsafe { *game::ptr_at::<u8>(rva::COOP_RESEND_PLAN) = 1 };
                        if st.session_config.absent_builds != new_cfg.absent_builds {
                            plan_host::mark_partner_index_dirty();
                        }
                    }
                    // F19: keep active save session's AssignConfig synced with hot-reloaded settings.
                    if let Some(s) = st.saves.as_mut() {
                        s.cfg.player_ids = new_cfg.player_ids;
                        s.cfg.unknown = new_cfg.unknown_players;
                    }
                    st.session_config = new_cfg.clone();
                }
                (new_cfg, max_changed)
            })
        } else {
            None
        }
    };
    if let Some((cfg, max_changed)) = reloaded_cfg {
        mod_log!(
            "Hot-reloaded zar-more-players.ini: max_players={}, money_mode={:?}, coop_bonus={}%, sp_bonus={}%, extra_bonus={:.2}, mult={:.2}, ownership={:?}, absent_builds={:?}, absent_money={:?}",
            cfg.max_players,
            cfg.money_mode,
            cfg.coop_bonus_percent,
            cfg.sp_coop_bonus_percent,
            cfg.extra_player_bonus,
            cfg.money_multiplier,
            cfg.ownership_mode,
            cfg.absent_builds,
            cfg.absent_money
        );
        if is_host {
            if max_changed && !state::vanilla_session() && unsafe { steam_lobby::steam_ready() } {
                let is_steam = unsafe { *game::ptr_at::<u8>(rva::COOP_IS_STEAM) != 0 };
                let lobby = unsafe { *game::ptr_at::<u64>(rva::COOP_LOBBY_ID) };
                if is_steam && lobby != 0 {
                    let ok = unsafe { steam_lobby::set_lobby_member_limit(lobby, cfg.max_players as i32) };
                    mod_log!("Host: Steam lobby {lobby} member limit updated to {} (ok={ok}).", cfg.max_players);
                }
            }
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

/// Apply the ini now (the Mods page just saved a change). In a co-op session this is the
/// hot-reload path above, run at once (a host re-sends its settings to every guest); outside a
/// session it only refreshes this machine's copy, which the next session starts from.
pub unsafe fn reload_config_now() {
    let in_session = unsafe { *game::ptr_at::<u8>(rva::COOP_PHASE) } != 0;
    if in_session {
        let is_host = unsafe { *game::ptr_at::<u8>(rva::COOP_SIDE) } == 0;
        {
            let mut st = state::lock();
            st.config_mtime = None;
            st.last_config_poll_ms = 0;
        }
        unsafe { poll_config_hot_reload(is_host) };
        return;
    }
    let cfg = {
        let mut st = state::lock();
        let ini_path = crate::paths::config_path(&st.game_dir);
        let Ok(txt) = std::fs::read_to_string(&ini_path) else { return };
        st.config_mtime = std::fs::metadata(&ini_path).and_then(|m| m.modified()).ok();
        let cfg = crate::config::ModConfig::parse(&txt);
        st.local_config = cfg.clone();
        st.session_config = cfg.clone();
        cfg
    };
    mod_log!(
        "Applied the ini (not in a session): max_players={}, money_mode={:?}, coop_bonus={}%, sp_bonus={}%, extra_bonus={:.2}, mult={:.2}, ownership={:?}, absent_builds={:?}, absent_money={:?}",
        cfg.max_players,
        cfg.money_mode,
        cfg.coop_bonus_percent,
        cfg.sp_coop_bonus_percent,
        cfg.extra_player_bonus,
        cfg.money_multiplier,
        cfg.ownership_mode,
        cfg.absent_builds,
        cfg.absent_money
    );
}

/// Host, Steam, at the start of `link_recv`: vanilla's queue handler (frame start, before this hook)
/// set the link to state 3 because its one peer (0x733ea8) left the lobby or its session failed
/// (kind 5 at 0x14000e8bd, kind 7 at 0x14000e869). The state-3 check after this hook (0x14000ef6a)
/// would then end the session for everyone (T4-2). If another guest is still here, point vanilla at
/// it and keep the link up. Returns the old peer's slot, to be handled as a departure once its last
/// queued messages were dispatched.
unsafe fn host_steam_keep_link_up() -> Option<u8> {
    let old = unsafe { *game::ptr_at::<u64>(rva::LINK_PEER_STEAM_ID) };
    let (old_pid, next) = {
        let st = state::lock();
        let next = st.peers[1..]
            .iter()
            .find(|p| p.active && p.gets_vanilla && p.steam_id != 0 && p.steam_id != old)
            .map(|p| (p.player_id, p.steam_id));
        (st.find_steam_guest(old), next)
    };
    let (npid, nsid) = next?;
    unsafe {
        *game::ptr_at::<u64>(rva::LINK_PEER_STEAM_ID) = nsid;
        *game::ptr_at::<u8>(rva::LINK_STATE) = 2;
        *game::ptr_at::<usize>(rva::LINK_ERR_PTR) = 0;
        *game::ptr_at::<usize>(rva::LINK_ERR_LEN) = 0;
    }
    mod_log!(
        "Host: vanilla's Steam peer {old} (slot {old_pid:?}) is gone; link kept up for the others, vanilla now talks to slot {npid} ({nsid})."
    );
    old_pid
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
    let vanilla = state::vanilla_session();
    unsafe { poll_config_hot_reload(is_host) };
    let mut to_dispatch: Vec<(u8, Vec<u8>)> = Vec::new();
    // Host: guests that are gone, handled only after their last frames were relayed and dispatched,
    // so PLAYER_LEFT carries their final sealed tick (B8).
    let mut host_departures: Vec<(u8, String)> = Vec::new();

    if is_host {
        if link_kind == 2 {
            // TCP Host: accept new guests + poll all active guest sockets.
            if !vanilla {
                unsafe { host_poll_tcp_accept() };
                unsafe { poll_closing_tcp_sockets() };
            }

            let raw_packets: Vec<(u8, Vec<u8>)> = {
                let mut st = state::lock();
                let mut pkts = Vec::new();
                for p in &mut st.peers[1..] {
                    if !p.active || p.tcp_socket == 0 {
                        continue;
                    }
                    let (ok_send, send_err) = tcp_flush_only(p.tcp_socket, &mut p.tcp_send_buf);
                    let (frames, ok_recv, recv_err) = tcp_poll_frames(p.tcp_socket, &mut p.tcp_recv_buf);
                    for f in frames {
                        pkts.push((p.player_id, f));
                    }
                    if let Some(why) = tcp_peer_disconnect_reason(
                        ok_send,
                        send_err,
                        ok_recv,
                        recv_err,
                        p.send_failed,
                        p.send_error,
                    ) {
                        host_departures.push((p.player_id, why));
                    }
                }
                pkts
            };

            for (pid, pkt) in raw_packets {
                if let Some(item) = unsafe { process_incoming_packet(true, pid, pkt) } {
                    to_dispatch.push(item);
                }
            }
        } else if link_kind == 3 {
            // Steam Host: lobby members, then drain all Steam Networking Messages, then departures.
            let mut lost_peer = None;
            if !vanilla && unsafe { *game::ptr_at::<u8>(rva::LINK_STATE) } == 3 {
                lost_peer = unsafe { host_steam_keep_link_up() };
            }
            let link_state = unsafe { *game::ptr_at::<u8>(rva::LINK_STATE) };
            if link_state == 2 && unsafe { steam_lobby::steam_ready() } {
                let is_steam = unsafe { *game::ptr_at::<u8>(rva::COOP_IS_STEAM) != 0 };
                let lobby_id = unsafe { *game::ptr_at::<u64>(rva::COOP_LOBBY_ID) };
                let members = if is_steam && lobby_id != 0 && !vanilla {
                    unsafe { steam_lobby::lobby_members(lobby_id) }
                } else {
                    Vec::new()
                };
                if !members.is_empty() {
                    unsafe { host_steam_discover(&members) };
                }
                let msgs = unsafe { steam_lobby::receive_messages() };
                for (sid, raw) in msgs {
                    // Only players with a slot: a departed guest's late message must not re-add it (T4-5).
                    let pid = state::lock().find_steam_guest(sid);
                    match pid {
                        Some(pid) => {
                            if let Some(item) = unsafe { process_incoming_packet(true, pid, raw) } {
                                to_dispatch.push(item);
                            }
                        }
                        None => {
                            let (action, rx_resend) = {
                                let mut st = state::lock();
                                let action = st.classify_slotless_steam_peer(sid);
                                let rx_resend = if action == state::SlotlessSteamAction::Ignore {
                                    st.take_full_refusal_rx_resend(sid)
                                } else {
                                    None
                                };
                                (action, rx_resend)
                            };
                            match action {
                                state::SlotlessSteamAction::RefuseFull { occupied, max_players } => {
                                    unsafe { host_send_full_steam_refusal(sid, occupied, max_players, true) };
                                }
                                state::SlotlessSteamAction::DropUnknownOnce => {
                                    mod_log!(
                                        "Host: dropped a {}-byte Steam message from {sid}, who has no slot (further drops from this peer are silent).",
                                        raw.len()
                                    );
                                }
                                state::SlotlessSteamAction::Ignore => {
                                    if let Some((occupied, max_players)) = rx_resend {
                                        unsafe { host_send_full_steam_refusal(sid, occupied, max_players, false) };
                                    }
                                }
                            }
                        }
                    }
                }
                if !members.is_empty() {
                    let st = state::lock();
                    for p in &st.peers[1..] {
                        if p.active && p.steam_id != 0 && !members.contains(&p.steam_id) {
                            host_departures.push((p.player_id, "left the Steam lobby".to_string()));
                        }
                    }
                }
            }
            if let Some(pid) = lost_peer {
                if !host_departures.iter().any(|(p, _)| *p == pid) {
                    host_departures.push((pid, "lost (left the lobby or its Steam session failed)".to_string()));
                }
            }
        }
    } else {
        // Guest (both Steam & TCP): receive packets from Host, unwrap envelope, dispatch.
        let link_state = unsafe { *game::ptr_at::<u8>(rva::LINK_STATE) };
        if link_kind == 2 && link_state == 2 {
            let sock = unsafe { *game::ptr_at::<usize>(rva::LINK_TCP_PEER) };
            if GUEST_KEEPALIVE_SOCK.swap(sock, Ordering::Relaxed) != sock {
                set_keepalive(sock);
            }
            // F11: build the identity-carrying MOD_HELLO before taking `state::lock()` when a
            // pre-hook Hello is queued in `LINK_TCP_SEND_BUF` (CLI `--coop-join` / `early_start=false`).
            let pre_hello_pkt = {
                let van_send = unsafe { &*game::ptr_at::<game::OdinDynArray<u8>>(rva::LINK_TCP_SEND_BUF) };
                if !van_send.data.is_null() && van_send.len > 4 && !state::vanilla_session() {
                    let pre = unsafe { std::slice::from_raw_parts(van_send.data, van_send.len as usize) };
                    (pre[4] == vanilla_msg::HELLO).then(mod_hello_packet)
                } else {
                    None
                }
            };
            let mut pre_hello_patched = false;
            let (frames, ok_send, send_err, ok_recv, recv_err, send_failed, prev_send_err) = {
                let mut st = state::lock();
                // Drain any bytes vanilla queued in LINK_TCP_SEND_BUF before our hooks finished installing (e.g. CLI --coop-join Hello).
                let van_send = unsafe { &mut *game::ptr_at::<game::OdinDynArray<u8>>(rva::LINK_TCP_SEND_BUF) };
                if !van_send.data.is_null() && van_send.len > 0 {
                    let pre = unsafe { std::slice::from_raw_parts(van_send.data, van_send.len as usize) };
                    // That Hello went out before `detour_link_send` could put our MOD_HELLO ahead of it:
                    // do it here, or the host takes this game for an unmodded one.
                    if let Some(hello) = pre_hello_pkt.as_ref() {
                        st.peers[0].tcp_send_buf.extend_from_slice(&(hello.len() as u32).to_le_bytes());
                        st.peers[0].tcp_send_buf.extend_from_slice(hello);
                        pre_hello_patched = true;
                    }
                    st.peers[0].tcp_send_buf.extend_from_slice(pre);
                    van_send.len = 0;
                }
                let (ok_send, send_err) = tcp_flush_only(sock, &mut st.peers[0].tcp_send_buf);
                let (frames, ok_recv, recv_err) = tcp_poll_frames(sock, &mut st.peers[0].tcp_recv_buf);
                (frames, ok_send, send_err, ok_recv, recv_err, st.peers[0].send_failed, st.peers[0].send_error)
            };
            if pre_hello_patched {
                mod_log!("Guest: Hello queued before the hooks were up; MOD_HELLO sent ahead of it.");
            }
            if let Some(err) = guest_tcp_fatal_error(ok_send, send_err, ok_recv, recv_err) {
                mod_log!("Guest: connection to host lost (socket error {err}).");
                unsafe {
                    *game::ptr_at::<u8>(rva::LINK_STATE) = 3;
                }
            } else if send_failed {
                mod_log!("Guest: send to the host failed (socket error {prev_send_err}): link lost.");
                unsafe {
                    *game::ptr_at::<u8>(rva::LINK_STATE) = 3;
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
            if is_host && let Some(n) = protocol::decode_money_frame(&payload) {
                plan_host::queue_money_frame(sender_id, n);
                continue;
            }
            unsafe {
                planning::dispatch_vanilla_msg(sender_id, &mut payload, ctx);
            }
        }
    }

    let mut tells = std::mem::take(&mut *PENDING_TELLS.lock().unwrap_or_else(|e| e.into_inner()));
    if !is_host && !vanilla {
        // B-DUP finding 3: the host's notice for a refused edit comes with the Plan that refuses
        // it; vanilla's "your last change was undone" line, written when it applies that Plan,
        // would cover a notice shown now. Hold it until the Plan was applied.
        let (waiting, refused) =
            unsafe { (*game::ptr_at::<u8>(rva::COOP_EDITS_PENDING) != 0, *game::ptr_at::<u8>(rva::COOP_PLAN_REFUSED) != 0) };
        let mut held = HELD_TELLS.lock().unwrap_or_else(|e| e.into_inner());
        let queued = tells.len();
        tells = crate::players::notices_to_show(tells, &mut held, waiting, refused, now_ms());
        if queued > 0 && waiting && refused {
            mod_log!("Guest: {queued} notice(s) held until vanilla applies the Plan that refused an edit of ours.");
        }
    }
    for t in tells {
        unsafe { ui::tell_player(&t, ctx) };
    }

    // A player everyone waits on in a battle who has sent nothing for too long (review item 5).
    let stalled = stalled_players(is_host);
    if !stalled.is_empty() {
        let secs = state::lock().local_config.battle_stall_timeout_ms / 1000;
        if is_host {
            for pid in stalled {
                if !host_departures.iter().any(|(p, _)| *p == pid) {
                    host_departures.push((pid, format!("timed out: nothing received for {secs} s while the battle waited on it")));
                }
            }
        } else if unsafe { *game::ptr_at::<u8>(rva::LINK_STATE) } == 2 {
            mod_log!("Guest: nothing from the host for {secs} s while the battle waited on it: link lost.");
            unsafe { *game::ptr_at::<u8>(rva::LINK_STATE) = 3 };
        }
    }

    // Host: connections that took a slot but never said Hello (review finding 7). They are not
    // players (no money split, no READY gate), but would keep the slot forever.
    if is_host && !state::vanilla_session() {
        let (overdue, secs) = {
            let st = state::lock();
            let t = u64::from(st.local_config.hello_timeout_ms);
            (st.hello_overdue(now_ms(), t), t / 1000)
        };
        for pid in overdue {
            if !host_departures.iter().any(|(p, _)| *p == pid) {
                host_departures.push((pid, format!("timed out: no Hello within {secs} s of connecting")));
            }
        }
    }

    // Host: guests that are gone, now that their last frames went through.
    let mut departed_any = false;
    for (pid, reason) in host_departures {
        if unsafe { host_handle_departure(pid, &reason) } {
            departed_any = true;
        }
    }
    if is_host {
        let remaining = {
            let st = state::lock();
            st.peers[1..].iter().filter(|p| p.active).count()
        };
        let action = host_post_departure_action(
            departed_any,
            state::vanilla_session(),
            IN_COOP_LEAVE.load(Ordering::Relaxed),
            remaining,
            unsafe { *game::ptr_at::<u8>(rva::COOP_PHASE) },
            unsafe { *game::ptr_at::<u8>(rva::COOP_PEER_CONNECTED) } != 0,
            link_kind,
            unsafe { *game::ptr_at::<u8>(rva::LINK_STATE) },
        );
        match action {
            HostPostDeparture::NotifyVanillaBye => {
                mod_log!("Host: last guest disconnected; notifying vanilla (BYE) immediately.");
                let mut bye = [vanilla_msg::BYE];
                unsafe { planning::call_orig_handle_msg(&mut bye, ctx) };
            }
            HostPostDeparture::ResetTcpListening => {
                mod_log!("Host: unconnected TCP peer dropped; returning link to listening.");
                unsafe { *game::ptr_at::<u8>(rva::LINK_STATE) = 1 };
            }
            HostPostDeparture::KeepSession => {}
        }
        let dirty = std::mem::replace(&mut state::lock().roster_dirty, false);
        if dirty && unsafe { *game::ptr_at::<u8>(rva::COOP_PHASE) } != 0 {
            unsafe { host_broadcast_roster() };
        }
    }
    // Colours, the other guests' cursors and build owners, when they changed.
    if !IN_COOP_LEAVE.load(Ordering::Relaxed) && unsafe { *game::ptr_at::<u8>(rva::COOP_PHASE) } != 0 {
        unsafe { players_net::tick(is_host) };
    }

    IN_LINK_RECV.store(false, Ordering::SeqCst);
}

/// Detour for `sub_1400bbc90` (`link_close`).
///
/// The extra guests' sockets and Steam sessions are closed only when the whole session ends
/// (`coop_leave`). Vanilla also calls `link_close` on the global link while it adopts its first
/// Steam guest (0x14000eaf4) and on the guest join paths (0x14000e92e, 0x14031bf70); cleaning up
/// there closed the session vanilla had just accepted (T4-4). The old "multi-guest guard" here could
/// never fire (T4-14) and is gone.
unsafe extern "C" fn detour_link_close(link: *mut c_void, ctx: *mut c_void) {
    let is_global_link = (link as usize) == unsafe { game::ptr_at::<u8>(rva::LINK_KIND) as usize };
    if is_global_link && IN_COOP_LEAVE.load(Ordering::Relaxed) {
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
            sids.extend(st.departed_sids.drain(..));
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
            close_all_closing_tcp_sockets();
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
    crate::hooks::planning::forget_carry_split();
    // Notices held for a refusing Plan are about the session just left.
    HELD_TELLS.lock().unwrap_or_else(|e| e.into_inner()).clear();
    // F9: clear module-level save/planning statics (including ADJUST_SERIAL) so the next session starts clean.
    save_hooks::reset_session();
    plan_host::reset_session();
    IN_COOP_LEAVE.store(false, Ordering::SeqCst);
    mod_log!("Co-op session left and mod state reset.");
    // T-73: if a joining guest was just refused (e.g. "Lobby is full (4/4)"), re-apply that
    // notice after vanilla's BYE / connection-lost flash so the player sees the real reason.
    if let Some(msg) = take_fresh_join_notice(
        &mut *JOIN_REFUSAL_NOTICE.lock().unwrap_or_else(|e| e.into_inner()),
        now_ms(),
    ) {
        PENDING_TELLS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|t| t != &msg);
        unsafe { ui::tell_player(&msg, ctx) };
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn send_policy_never_gives_an_unmodded_peer_mod_traffic() {
        let vanilla_pkt = [vanilla_msg::PLAN, 1, 2];
        let relayed = wrap_envelope(2, 0, &[vanilla_msg::SEAL, 0]);
        let roster = wrap_envelope(0, 0, &encode_roster(&[]));
        let mut p = PeerSlot::empty(1);
        p.active = true;
        // Connected, nothing known yet: nothing goes out.
        assert!(!may_send(&p, &vanilla_pkt) && !may_send(&p, &relayed));
        // Vanilla's own peer, unmodded: the host's vanilla messages only.
        p.gets_vanilla = true;
        assert!(may_send(&p, &vanilla_pkt));
        assert!(!may_send(&p, &relayed) && !may_send(&p, &roster));
        assert!(!may_send(&p, &protocol::encode_mod_hello(4)));
        // Modded: everything.
        p.is_modded = true;
        assert!(may_send(&p, &relayed) && may_send(&p, &roster));
        p.active = false;
        assert!(!may_send(&p, &vanilla_pkt));
    }

    #[test]
    fn join_refusal_notice_survives_within_window_and_expires_after() {
        let mut slot = Some(("Lobby is full (4/4)".to_string(), 10_000));
        assert_eq!(take_fresh_join_notice(&mut slot, 10_500).as_deref(), Some("Lobby is full (4/4)"));
        // Consumed once.
        assert_eq!(take_fresh_join_notice(&mut slot, 10_600), None);
        // Expired notice is dropped.
        let mut old = Some(("Lobby is full (4/4)".to_string(), 10_000));
        assert_eq!(take_fresh_join_notice(&mut old, 10_000 + JOIN_REFUSAL_WINDOW_MS + 1), None);
        assert!(old.is_none());
    }

    #[test]
    fn hard_tcp_errors_trigger_immediate_disconnect_and_last_guest_notifies_vanilla() {
        // Hard errors (10054, 10053, EOF 0, timeout, netreset) are fatal on host and guest.
        for err in [0, WSAECONNRESET, WSAECONNABORTED, WSAETIMEDOUT, WSAENETRESET] {
            assert!(is_hard_tcp_error(err), "expected hard error for {err}");
        }
        assert!(!is_hard_tcp_error(WSAEWOULDBLOCK));

        // Host disconnect reason preserves exact error from recv, send, or prior send_failed.
        assert_eq!(tcp_peer_disconnect_reason(true, 0, true, 0, false, 0), None);
        assert!(tcp_peer_disconnect_reason(true, 0, false, WSAECONNRESET, false, 0).unwrap().contains("10054"));
        assert!(tcp_peer_disconnect_reason(true, 0, false, WSAECONNABORTED, false, 0).unwrap().contains("10053"));
        assert!(tcp_peer_disconnect_reason(true, 0, false, 0, false, 0).unwrap().contains("EOF"));
        assert!(tcp_peer_disconnect_reason(false, WSAECONNRESET, true, 0, false, 0).unwrap().contains("10054"));
        assert!(tcp_peer_disconnect_reason(true, 0, true, 0, true, WSAECONNRESET).unwrap().contains("10054"));

        // Guest preserves a send-side 10054 even when recv returned WSAEWOULDBLOCK (ok_recv = true).
        assert_eq!(guest_tcp_fatal_error(false, WSAECONNRESET, true, 0), Some(WSAECONNRESET));
        assert_eq!(guest_tcp_fatal_error(true, 0, false, 0), Some(0));
        assert_eq!(guest_tcp_fatal_error(true, 0, true, 0), None);

        // Host post-departure:
        // - remaining guests > 0 -> keep session alive (roster updated by host_departure).
        assert_eq!(
            host_post_departure_action(true, false, false, 1, 2, true, 2, 2),
            HostPostDeparture::KeepSession
        );
        // - last connected guest died without BYE -> notify vanilla BYE immediately (fixes 10+ s hang).
        assert_eq!(
            host_post_departure_action(true, false, false, 0, 2, true, 2, 2),
            HostPostDeparture::NotifyVanillaBye
        );
        // - duplicate departure after BYE already left -> KeepSession (no double BYE).
        assert_eq!(
            host_post_departure_action(false, false, false, 0, 0, false, 2, 0),
            HostPostDeparture::KeepSession
        );
        // - unconnected TCP peer died before Hello -> back to listening (LINK_STATE = 1).
        assert_eq!(
            host_post_departure_action(true, false, false, 0, 1, false, 2, 2),
            HostPostDeparture::ResetTcpListening
        );
        // - vanilla 2P session -> host_departure already set LINK_STATE = 3.
        assert_eq!(
            host_post_departure_action(true, true, false, 0, 2, true, 2, 3),
            HostPostDeparture::KeepSession
        );
    }
}
