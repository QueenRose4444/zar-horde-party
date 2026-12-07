//! Steamworks API hooks & dynamic wrappers (works with both real `steam_api64.dll` and Goldberg GBE).

use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};

use minhook::MinHook;
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};

use crate::game::{self, rva};
use crate::mod_log;
use crate::state;

pub const STEAM_NET_SEND_RELIABLE_AUTO_RESTART: i32 = 0x28; // k_nSteamNetworkingSend_Reliable (8) | AutoRestartBrokenSession (32)

#[repr(C)]
pub struct SteamNetworkingIdentity {
    pub raw: [u8; 0x88],
}

impl Default for SteamNetworkingIdentity {
    fn default() -> Self {
        Self { raw: [0u8; 0x88] }
    }
}

/// Subset of `SteamNetworkingMessage_t` layout used by `zombies-arent-real.exe`:
/// verified in `sub_1400715b0`:
///   +0x00: `m_pData: *mut u8`
///   +0x08: `m_cbSize: i32`
///   +0x10: `m_identityPeer: SteamNetworkingIdentity` (`&v6[2]`)
#[repr(C)]
pub struct SteamNetworkingMessage {
    pub data: *mut u8,
    pub size: i32,
    pub _pad: i32,
    pub identity_peer: SteamNetworkingIdentity,
}

type FnCreateLobby = unsafe extern "C" fn(*mut c_void, i32, i32) -> u64;
type FnGetNumLobbyMembers = unsafe extern "C" fn(*mut c_void, u64) -> i32;
type FnGetLobbyMemberByIndex = unsafe extern "C" fn(*mut c_void, u64, i32) -> u64;
type FnGetLobbyOwner = unsafe extern "C" fn(*mut c_void, u64) -> u64;
type FnSetLobbyMemberLimit = unsafe extern "C" fn(*mut c_void, u64, i32) -> bool;
type FnGetSteamID = unsafe extern "C" fn(*mut c_void) -> u64;
type FnGetFriendPersonaName = unsafe extern "C" fn(*mut c_void, u64) -> *const i8;
type FnGetPersonaName = unsafe extern "C" fn(*mut c_void) -> *const i8;
type FnIdentityClear = unsafe extern "C" fn(*mut SteamNetworkingIdentity);
type FnIdentitySetSteamID64 = unsafe extern "C" fn(*mut SteamNetworkingIdentity, u64);
type FnIdentityGetSteamID64 = unsafe extern "C" fn(*const SteamNetworkingIdentity) -> u64;
type FnSendMessageToUser = unsafe extern "C" fn(
    *mut c_void,
    *const SteamNetworkingIdentity,
    *const c_void,
    u32,
    i32,
    i32,
) -> i32;
type FnReceiveMessagesOnChannel =
    unsafe extern "C" fn(*mut c_void, i32, *mut *mut SteamNetworkingMessage, i32) -> i32;
type FnAcceptSessionWithUser =
    unsafe extern "C" fn(*mut c_void, *const SteamNetworkingIdentity) -> bool;
type FnCloseSessionWithUser =
    unsafe extern "C" fn(*mut c_void, *const SteamNetworkingIdentity) -> bool;
type FnMessageRelease = unsafe extern "C" fn(*mut SteamNetworkingMessage);
type FnNetUtilsAccessor = unsafe extern "C" fn() -> *mut c_void;
type FnSetGlobalConfigInt32 = unsafe extern "C" fn(*mut c_void, i32, i32) -> bool;

static ORIG_CREATE_LOBBY: AtomicUsize = AtomicUsize::new(0);
static ORIG_ACCEPT_SESSION: AtomicUsize = AtomicUsize::new(0);
static ORIG_CLOSE_SESSION: AtomicUsize = AtomicUsize::new(0);

static FN_GET_NUM_MEMBERS: AtomicUsize = AtomicUsize::new(0);
static FN_GET_MEMBER_BY_INDEX: AtomicUsize = AtomicUsize::new(0);
static FN_GET_LOBBY_OWNER: AtomicUsize = AtomicUsize::new(0);
static FN_SET_MEMBER_LIMIT: AtomicUsize = AtomicUsize::new(0);
static FN_GET_STEAM_ID: AtomicUsize = AtomicUsize::new(0);
static FN_GET_FRIEND_NAME: AtomicUsize = AtomicUsize::new(0);
static FN_GET_PERSONA_NAME: AtomicUsize = AtomicUsize::new(0);
static FN_ID_CLEAR: AtomicUsize = AtomicUsize::new(0);
static FN_ID_SET64: AtomicUsize = AtomicUsize::new(0);
static FN_ID_GET64: AtomicUsize = AtomicUsize::new(0);
static FN_SEND_MSG: AtomicUsize = AtomicUsize::new(0);
static FN_RECV_MSG: AtomicUsize = AtomicUsize::new(0);
static FN_MSG_RELEASE: AtomicUsize = AtomicUsize::new(0);
static FN_NET_UTILS: AtomicUsize = AtomicUsize::new(0);
static FN_SET_GLOBAL_I32: AtomicUsize = AtomicUsize::new(0);
/// The `steam_connect_timeout_ms` last handed to Steam (usize::MAX = not yet).
static APPLIED_CONNECT_TIMEOUT: AtomicUsize = AtomicUsize::new(usize::MAX);

/// `k_ESteamNetworkingConfig_TimeoutInitial` (steamnetworkingtypes.h).
const CONFIG_TIMEOUT_INITIAL: i32 = 24;

/// Member limit to pass to `ISteamMatchmaking::CreateLobby`: only raises vanilla's 2-player cap
/// to `configured_max` (`2..=MAX_SUPPORTED_PLAYERS`); any other limit passes through unchanged.
pub fn lobby_member_limit(vanilla_max: i32, configured_max: usize) -> i32 {
    let desired = configured_max.clamp(2, crate::config::MAX_SUPPORTED_PLAYERS) as i32;
    if vanilla_max == 2 { desired } else { vanilla_max }
}

unsafe extern "C" fn detour_create_lobby(
    matchmaking: *mut c_void,
    lobby_type: i32,
    max_members: i32,
) -> u64 {
    let configured = {
        let st = state::lock();
        st.local_config.max_players
    };
    let patched = lobby_member_limit(max_members, configured);
    unsafe { ensure_connect_timeout() };
    mod_log!(
        "Steam CreateLobby intercepted: lobby_type={lobby_type}, max_members {max_members} -> {patched}"
    );
    let orig: FnCreateLobby = unsafe { std::mem::transmute(ORIG_CREATE_LOBBY.load(Ordering::Relaxed)) };
    unsafe { orig(matchmaking, lobby_type, patched) }
}

/// Pass-through. The host used to allocate a guest slot here, but vanilla calls this for its first
/// guest just before `link_close` (0x14000ea5f, then 0x14000eaf4), whose cleanup then closed the very
/// session it had accepted, dropping that guest's Hello (T4-4 / I-08). Slots are now allocated when
/// vanilla's link to that guest is up (`transport`) and by the lobby poll.
unsafe extern "C" fn detour_accept_session(
    net_msgs: *mut c_void,
    identity: *const SteamNetworkingIdentity,
) -> bool {
    let orig: FnAcceptSessionWithUser =
        unsafe { std::mem::transmute(ORIG_ACCEPT_SESSION.load(Ordering::Relaxed)) };
    unsafe { orig(net_msgs, identity) }
}

/// Prevent vanilla's 2-player lobby handler from closing an active guest's Steam session
/// when a 3rd/4th player joins the same lobby. Only allow closing when our mod isn't keeping them.
unsafe extern "C" fn detour_close_session(
    net_msgs: *mut c_void,
    identity: *const SteamNetworkingIdentity,
) -> bool {
    let sid = unsafe { identity_get_steam_id64(identity) };
    let leaving = crate::hooks::transport::is_in_coop_leave();
    if !leaving && sid != 0 && !state::vanilla_session() {
        let st = state::lock();
        let still_active = st.peers[1..].iter().any(|p| p.active && p.steam_id == sid);
        if still_active {
            mod_log!("Guarded Steam CloseSessionWithUser for still-active guest steam_id={sid}");
            return true;
        }
    }
    let orig: FnCloseSessionWithUser =
        unsafe { std::mem::transmute(ORIG_CLOSE_SESSION.load(Ordering::Relaxed)) };
    unsafe { orig(net_msgs, identity) }
}

pub unsafe fn install() -> Result<usize, String> {
    let steam_mod = unsafe { GetModuleHandleA(b"steam_api64.dll\0".as_ptr()) };
    if steam_mod.is_null() {
        mod_log!("WARN: steam_api64.dll not loaded yet; Steam hooks skipped.");
        return Ok(0);
    }

    macro_rules! resolve {
        ($slot:expr, $name:literal) => {
            if let Some(f) = unsafe { GetProcAddress(steam_mod, concat!($name, "\0").as_ptr()) } {
                $slot.store(f as usize, Ordering::SeqCst);
            } else {
                mod_log!("WARN: steam_api64.dll missing export {}", $name);
            }
        };
    }

    resolve!(FN_GET_NUM_MEMBERS, "SteamAPI_ISteamMatchmaking_GetNumLobbyMembers");
    resolve!(FN_GET_MEMBER_BY_INDEX, "SteamAPI_ISteamMatchmaking_GetLobbyMemberByIndex");
    resolve!(FN_GET_LOBBY_OWNER, "SteamAPI_ISteamMatchmaking_GetLobbyOwner");
    resolve!(FN_SET_MEMBER_LIMIT, "SteamAPI_ISteamMatchmaking_SetLobbyMemberLimit");
    resolve!(FN_GET_STEAM_ID, "SteamAPI_ISteamUser_GetSteamID");
    resolve!(FN_GET_FRIEND_NAME, "SteamAPI_ISteamFriends_GetFriendPersonaName");
    resolve!(FN_GET_PERSONA_NAME, "SteamAPI_ISteamFriends_GetPersonaName");
    resolve!(FN_ID_CLEAR, "SteamAPI_SteamNetworkingIdentity_Clear");
    resolve!(FN_ID_SET64, "SteamAPI_SteamNetworkingIdentity_SetSteamID64");
    resolve!(FN_ID_GET64, "SteamAPI_SteamNetworkingIdentity_GetSteamID64");
    resolve!(FN_SEND_MSG, "SteamAPI_ISteamNetworkingMessages_SendMessageToUser");
    resolve!(FN_RECV_MSG, "SteamAPI_ISteamNetworkingMessages_ReceiveMessagesOnChannel");
    resolve!(FN_MSG_RELEASE, "SteamAPI_SteamNetworkingMessage_t_Release");
    resolve!(FN_NET_UTILS, "SteamAPI_SteamNetworkingUtils_SteamAPI_v004");
    resolve!(FN_SET_GLOBAL_I32, "SteamAPI_ISteamNetworkingUtils_SetGlobalConfigValueInt32");

    let mut installed = 0usize;

    if let Some(target) =
        unsafe { GetProcAddress(steam_mod, b"SteamAPI_ISteamMatchmaking_CreateLobby\0".as_ptr()) }
    {
        let orig = unsafe {
            MinHook::create_hook(target as *mut c_void, detour_create_lobby as *mut c_void)
                .map_err(|e| format!("CreateLobby hook: {e:?}"))?
        };
        ORIG_CREATE_LOBBY.store(orig as usize, Ordering::SeqCst);
        installed += 1;
    }

    if let Some(target) = unsafe {
        GetProcAddress(
            steam_mod,
            b"SteamAPI_ISteamNetworkingMessages_AcceptSessionWithUser\0".as_ptr(),
        )
    } {
        let orig = unsafe {
            MinHook::create_hook(target as *mut c_void, detour_accept_session as *mut c_void)
                .map_err(|e| format!("AcceptSession hook: {e:?}"))?
        };
        ORIG_ACCEPT_SESSION.store(orig as usize, Ordering::SeqCst);
        installed += 1;
    }

    if let Some(target) = unsafe {
        GetProcAddress(
            steam_mod,
            b"SteamAPI_ISteamNetworkingMessages_CloseSessionWithUser\0".as_ptr(),
        )
    } {
        let orig = unsafe {
            MinHook::create_hook(target as *mut c_void, detour_close_session as *mut c_void)
                .map_err(|e| format!("CloseSession hook: {e:?}"))?
        };
        ORIG_CLOSE_SESSION.store(orig as usize, Ordering::SeqCst);
        installed += 1;
    }

    Ok(installed)
}

/// T-101: give a new Steam connection `[network] steam_connect_timeout_ms` to set up instead of
/// Steam's 10 s (the guest's session request has taken up to 7.1 s to reach the host). Global, so
/// it applies to every session made after it; called before vanilla's sends, at lobby creation
/// and from the menu, and again only when the setting changes. 0 = leave Steam's value.
pub unsafe fn ensure_connect_timeout() {
    let Some(want) = state::try_lock().map(|st| st.local_config.steam_connect_timeout_ms as usize) else {
        return;
    };
    if APPLIED_CONNECT_TIMEOUT.load(Ordering::Relaxed) == want || want == 0 {
        return;
    }
    let (fu, fs) = (FN_NET_UTILS.load(Ordering::Relaxed), FN_SET_GLOBAL_I32.load(Ordering::Relaxed));
    if fu == 0 || fs == 0 || !unsafe { steam_ready() } {
        return;
    }
    let accessor: FnNetUtilsAccessor = unsafe { std::mem::transmute(fu) };
    let utils = unsafe { accessor() };
    if utils.is_null() {
        return;
    }
    let set: FnSetGlobalConfigInt32 = unsafe { std::mem::transmute(fs) };
    let ok = unsafe { set(utils, CONFIG_TIMEOUT_INITIAL, want as i32) };
    // Mark it either way: a Steam that refuses it (an emulator) is not asked every frame.
    APPLIED_CONNECT_TIMEOUT.store(want, Ordering::Relaxed);
    mod_log!("Steam connect timeout (TimeoutInitial) set to {want} ms: ok={ok}.");
}

/// Same test vanilla makes at every Steam call site (e.g. 0x1400bbd2b): Steam up and the
/// matchmaking, networking-messages and user interfaces present (T4-17).
pub unsafe fn steam_ready() -> bool {
    let ok = unsafe { *game::ptr_at::<u8>(rva::STEAM_OK) == 1 };
    let mm = unsafe { !(*game::ptr_at::<*mut c_void>(rva::STEAM_MATCHMAKING)).is_null() };
    let nm = unsafe { !(*game::ptr_at::<*mut c_void>(rva::STEAM_NET_MESSAGES)).is_null() };
    let user = unsafe { !(*game::ptr_at::<*mut c_void>(rva::STEAM_USER)).is_null() };
    ok && mm && nm && user
}

/// `ISteamMatchmaking::SetLobbyMemberLimit` (host only; caps who can still join).
pub unsafe fn set_lobby_member_limit(lobby_id: u64, max_members: i32) -> bool {
    let f = FN_SET_MEMBER_LIMIT.load(Ordering::Relaxed);
    let mm = unsafe { *game::ptr_at::<*mut c_void>(rva::STEAM_MATCHMAKING) };
    if f == 0 || mm.is_null() || lobby_id == 0 {
        return false;
    }
    let func: FnSetLobbyMemberLimit = unsafe { std::mem::transmute(f) };
    unsafe { func(mm, lobby_id, max_members) }
}

pub unsafe fn my_steam_id() -> u64 {
    let f = FN_GET_STEAM_ID.load(Ordering::Relaxed);
    let user = unsafe { *game::ptr_at::<*mut c_void>(rva::STEAM_USER) };
    if f == 0 || user.is_null() {
        return 0;
    }
    let func: FnGetSteamID = unsafe { std::mem::transmute(f) };
    unsafe { func(user) }
}

pub unsafe fn local_persona_name() -> String {
    let f = FN_GET_PERSONA_NAME.load(Ordering::Relaxed);
    let friends = unsafe { *game::ptr_at::<*mut c_void>(rva::STEAM_FRIENDS) };
    if f == 0 || friends.is_null() {
        return String::new();
    }
    let func: FnGetPersonaName = unsafe { std::mem::transmute(f) };
    let p = unsafe { func(friends) };
    if p.is_null() {
        return String::new();
    }
    unsafe { std::ffi::CStr::from_ptr(p) }
        .to_string_lossy()
        .into_owned()
}

pub unsafe fn friend_persona_name(steam_id: u64) -> String {
    let f = FN_GET_FRIEND_NAME.load(Ordering::Relaxed);
    let friends = unsafe { *game::ptr_at::<*mut c_void>(rva::STEAM_FRIENDS) };
    if f == 0 || friends.is_null() || steam_id == 0 {
        return String::new();
    }
    let func: FnGetFriendPersonaName = unsafe { std::mem::transmute(f) };
    let p = unsafe { func(friends, steam_id) };
    if p.is_null() {
        return String::new();
    }
    unsafe { std::ffi::CStr::from_ptr(p) }
        .to_string_lossy()
        .into_owned()
}

pub unsafe fn lobby_members(lobby_id: u64) -> Vec<u64> {
    let fn_num = FN_GET_NUM_MEMBERS.load(Ordering::Relaxed);
    let fn_get = FN_GET_MEMBER_BY_INDEX.load(Ordering::Relaxed);
    let mm = unsafe { *game::ptr_at::<*mut c_void>(rva::STEAM_MATCHMAKING) };
    if fn_num == 0 || fn_get == 0 || mm.is_null() || lobby_id == 0 {
        return Vec::new();
    }
    let get_num: FnGetNumLobbyMembers = unsafe { std::mem::transmute(fn_num) };
    let get_by_idx: FnGetLobbyMemberByIndex = unsafe { std::mem::transmute(fn_get) };
    let n = unsafe { get_num(mm, lobby_id) };
    if n <= 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(n as usize);
    for i in 0..n {
        let sid = unsafe { get_by_idx(mm, lobby_id, i) };
        if sid != 0 {
            out.push(sid);
        }
    }
    out
}

pub unsafe fn lobby_owner(lobby_id: u64) -> u64 {
    let fn_own = FN_GET_LOBBY_OWNER.load(Ordering::Relaxed);
    let mm = unsafe { *game::ptr_at::<*mut c_void>(rva::STEAM_MATCHMAKING) };
    if fn_own == 0 || mm.is_null() || lobby_id == 0 {
        return 0;
    }
    let func: FnGetLobbyOwner = unsafe { std::mem::transmute(fn_own) };
    unsafe { func(mm, lobby_id) }
}

pub unsafe fn make_identity(steam_id: u64) -> SteamNetworkingIdentity {
    let mut id = SteamNetworkingIdentity::default();
    let fn_clear = FN_ID_CLEAR.load(Ordering::Relaxed);
    let fn_set = FN_ID_SET64.load(Ordering::Relaxed);
    if fn_clear != 0 && fn_set != 0 {
        let clear: FnIdentityClear = unsafe { std::mem::transmute(fn_clear) };
        let set64: FnIdentitySetSteamID64 = unsafe { std::mem::transmute(fn_set) };
        unsafe {
            clear(&mut id);
            set64(&mut id, steam_id);
        }
    }
    id
}

pub unsafe fn identity_get_steam_id64(id: *const SteamNetworkingIdentity) -> u64 {
    let fn_get = FN_ID_GET64.load(Ordering::Relaxed);
    if fn_get == 0 || id.is_null() {
        return 0;
    }
    let func: FnIdentityGetSteamID64 = unsafe { std::mem::transmute(fn_get) };
    unsafe { func(id) }
}

pub unsafe fn accept_session(steam_id: u64) -> bool {
    let fn_acc = ORIG_ACCEPT_SESSION.load(Ordering::Relaxed);
    let nm = unsafe { *game::ptr_at::<*mut c_void>(rva::STEAM_NET_MESSAGES) };
    if fn_acc == 0 || nm.is_null() || steam_id == 0 {
        return false;
    }
    let id = unsafe { make_identity(steam_id) };
    let func: FnAcceptSessionWithUser = unsafe { std::mem::transmute(fn_acc) };
    unsafe { func(nm, &id) }
}

pub unsafe fn close_session_force(steam_id: u64) {
    let fn_cls = ORIG_CLOSE_SESSION.load(Ordering::Relaxed);
    let nm = unsafe { *game::ptr_at::<*mut c_void>(rva::STEAM_NET_MESSAGES) };
    if fn_cls == 0 || nm.is_null() || steam_id == 0 {
        return;
    }
    let id = unsafe { make_identity(steam_id) };
    let func: FnCloseSessionWithUser = unsafe { std::mem::transmute(fn_cls) };
    unsafe {
        let _ = func(nm, &id);
    }
}

pub unsafe fn send_message(steam_id: u64, data: &[u8]) -> bool {
    let fn_send = FN_SEND_MSG.load(Ordering::Relaxed);
    let nm = unsafe { *game::ptr_at::<*mut c_void>(rva::STEAM_NET_MESSAGES) };
    if fn_send == 0 || nm.is_null() || steam_id == 0 || data.is_empty() {
        return false;
    }
    let id = unsafe { make_identity(steam_id) };
    let func: FnSendMessageToUser = unsafe { std::mem::transmute(fn_send) };
    let res = unsafe {
        func(
            nm,
            &id,
            data.as_ptr() as *const c_void,
            data.len() as u32,
            STEAM_NET_SEND_RELIABLE_AUTO_RESTART,
            0,
        )
    };
    res == 1 // k_EResultOK
}

/// Drain up to `max_batch` pending Steam Networking Messages on channel 0.
pub unsafe fn receive_messages() -> Vec<(u64, Vec<u8>)> {
    let fn_recv = FN_RECV_MSG.load(Ordering::Relaxed);
    let fn_rel = FN_MSG_RELEASE.load(Ordering::Relaxed);
    let nm = unsafe { *game::ptr_at::<*mut c_void>(rva::STEAM_NET_MESSAGES) };
    if fn_recv == 0 || fn_rel == 0 || nm.is_null() {
        return Vec::new();
    }
    let recv_fn: FnReceiveMessagesOnChannel = unsafe { std::mem::transmute(fn_recv) };
    let rel_fn: FnMessageRelease = unsafe { std::mem::transmute(fn_rel) };

    let mut out = Vec::new();
    let mut ptrs: [*mut SteamNetworkingMessage; 32] = [std::ptr::null_mut(); 32];
    loop {
        let n = unsafe { recv_fn(nm, 0, ptrs.as_mut_ptr(), ptrs.len() as i32) };
        if n <= 0 {
            break;
        }
        for i in 0..(n as usize) {
            let msg = ptrs[i];
            if msg.is_null() {
                continue;
            }
            let sid = unsafe { identity_get_steam_id64(&(*msg).identity_peer) };
            let sz = unsafe { (*msg).size };
            if sz > 0 && (sz as usize) <= 0x10_0040 && unsafe { !(*msg).data.is_null() } {
                let slice = unsafe { std::slice::from_raw_parts((*msg).data, sz as usize) };
                out.push((sid, slice.to_vec()));
            }
            unsafe { rel_fn(msg) };
        }
        if (n as usize) < ptrs.len() {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_lobby_only_raises_vanillas_two_player_limit() {
        assert_eq!(lobby_member_limit(2, 4), 4);
        assert_eq!(lobby_member_limit(2, 8), 8);
        assert_eq!(lobby_member_limit(2, 2), 2);
        assert_eq!(lobby_member_limit(2, 99), crate::config::MAX_SUPPORTED_PLAYERS as i32);
        assert_eq!(lobby_member_limit(2, 1), 2);
        assert_eq!(lobby_member_limit(6, 4), 6);
    }
}
