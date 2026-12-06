use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Image base of `zombies-arent-real.exe` at runtime (ASLR-adjusted).
static GAME_BASE: AtomicUsize = AtomicUsize::new(0);

pub fn set_base(base: usize) {
    GAME_BASE.store(base, Ordering::SeqCst);
}

pub fn base() -> usize {
    GAME_BASE.load(Ordering::Relaxed)
}

#[inline]
pub unsafe fn ptr_at<T>(rva: usize) -> *mut T {
    (base() + rva) as *mut T
}

/// Odin slice (`[]T`) layout on x86-64: `{ data: *mut T, len: isize }`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct OdinSlice<T> {
    pub data: *mut T,
    pub len: isize,
}

impl<T> OdinSlice<T> {
    pub unsafe fn as_slice<'a>(&self) -> &'a [T] {
        if self.data.is_null() || self.len <= 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(self.data, self.len as usize) }
        }
    }
}

/// Odin `[dynamic]T` layout on x86-64: `{ data, len, cap, allocator (16 bytes) }`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct OdinDynArray<T> {
    pub data: *mut T,
    pub len: isize,
    pub cap: isize,
    pub alloc_proc: *mut c_void,
    pub alloc_data: *mut c_void,
}

/// Lockstep `Cmd_Entry` stored in `g_coop.lockstep.cmd_queue` (`0x733ee0`), stride `0x20`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CmdEntry {
    pub tick: i64,
    pub side: u32,
    pub seq: i32,
    pub payload_ptr: *mut u8,
    pub payload_len: usize,
}

/// Exact battle stock snapshot (`0x98` loadout + `0x184` cooldowns/charges = `0x21c` bytes).
pub const LOADOUT_BYTES: usize = 0x98;
pub const COOLDOWN_BYTES: usize = 0x184;
pub const TOTAL_STOCK_BYTES: usize = LOADOUT_BYTES + COOLDOWN_BYTES;

#[derive(Debug, Clone, Copy)]
pub struct PlayerStockSnapshot {
    pub loadout: [u8; LOADOUT_BYTES],
    pub cooldowns: [u8; COOLDOWN_BYTES],
    pub initialized: bool,
}

impl Default for PlayerStockSnapshot {
    fn default() -> Self {
        Self {
            loadout: [0u8; LOADOUT_BYTES],
            cooldowns: [0u8; COOLDOWN_BYTES],
            initialized: false,
        }
    }
}

impl PlayerStockSnapshot {
    pub unsafe fn capture_local() -> Self {
        let mut s = Self::default();
        unsafe {
            std::ptr::copy_nonoverlapping(
                ptr_at::<u8>(rva::LOCAL_LOADOUT),
                s.loadout.as_mut_ptr(),
                LOADOUT_BYTES,
            );
            std::ptr::copy_nonoverlapping(
                ptr_at::<u8>(rva::LOCAL_COOLDOWNS),
                s.cooldowns.as_mut_ptr(),
                COOLDOWN_BYTES,
            );
        }
        s.initialized = true;
        s
    }

    pub unsafe fn capture_vanilla_partner() -> Self {
        let mut s = Self::default();
        unsafe {
            let p = ptr_at::<u8>(rva::PARTNER_STOCK);
            std::ptr::copy_nonoverlapping(p, s.loadout.as_mut_ptr(), LOADOUT_BYTES);
            std::ptr::copy_nonoverlapping(
                p.add(LOADOUT_BYTES),
                s.cooldowns.as_mut_ptr(),
                COOLDOWN_BYTES,
            );
        }
        s.initialized = true;
        s
    }

    pub unsafe fn swap_with_local(&mut self) {
        let local_l = unsafe { std::slice::from_raw_parts_mut(ptr_at::<u8>(rva::LOCAL_LOADOUT), LOADOUT_BYTES) };
        let local_c = unsafe { std::slice::from_raw_parts_mut(ptr_at::<u8>(rva::LOCAL_COOLDOWNS), COOLDOWN_BYTES) };
        for i in 0..LOADOUT_BYTES {
            std::mem::swap(&mut local_l[i], &mut self.loadout[i]);
        }
        for i in 0..COOLDOWN_BYTES {
            std::mem::swap(&mut local_c[i], &mut self.cooldowns[i]);
        }
    }
}

/// Verified RVAs for `zombies-arent-real.exe` (7,861,760 bytes, image base `0x140000000`).
pub mod rva {
    // Functions
    pub const FN_COOP_INVITE: usize = 0x05cc10;
    pub const FN_COOP_JOIN_LOBBY: usize = 0x07f0a0;
    pub const FN_LINK_SEND: usize = 0x0608a0;
    pub const FN_LINK_RECV: usize = 0x0715b0;
    pub const FN_LINK_CLOSE: usize = 0x0bbc90;
    pub const FN_COOP_LEAVE: usize = 0x31d420;
    pub const FN_COOP_HANDLE_MSG: usize = 0x33e2e0;
    pub const FN_COOP_TICK: usize = 0x3991b0;
    pub const FN_COOP_APPLY_PLAN: usize = 0x36ddb0;
    pub const FN_COOP_PLAN_EDIT: usize = 0x3a5930;
    pub const FN_CALC_STAGE_MONEY: usize = 0x1cea90;
    pub const FN_LOCKSTEP_RUNNABLE: usize = 0x427aa0;
    pub const FN_LOCKSTEP_PUSH_REM: usize = 0x0a8440;
    pub const FN_LOCKSTEP_PUSH_LOC: usize = 0x413ad0;
    pub const FN_LOCKSTEP_REM_HASH: usize = 0x0e31f0;
    pub const FN_LOCKSTEP_CHK_HASH: usize = 0x0eae60;
    pub const FN_SWAP_PARTNER_STK: usize = 0x385aa0;
    pub const FN_APPLY_BATTLE_CMD: usize = 0x2388e0;
    pub const FN_TICK_COOLDOWNS: usize = 0x1c6870;
    pub const FN_OWNER_ZONE_COLOR: usize = 0x218390;
    pub const FN_COOP_PING_SEND: usize = 0x077ea0;
    pub const FN_COOP_PAUSE_SYNC: usize = 0x357b00;
    pub const FN_COOP_SHARE_CHECK: usize = 0x403370;

    // Return addresses inside callers of swap_partner_stock & apply_battle_cmd
    pub const RET_BATTLE_START_SWAP_IN: usize = 0x36e7ef;
    pub const RET_BATTLE_START_SWAP_OUT: usize = 0x36ea35;
    pub const RET_TICK_CD_SWAP_IN: usize = 0x421227;
    pub const RET_TICK_CD_SWAP_OUT: usize = 0x421231;
    pub const RET_CMD_EXEC_SWAP_IN: usize = 0x42188d;
    pub const RET_CMD_EXEC_SWAP_OUT: usize = 0x4218a4;
    pub const RET_CMD_LOCAL_APPLY: usize = 0x421886;
    pub const RET_CMD_REMOTE_APPLY: usize = 0x42189f;

    // Steam interface pointers in .bss
    pub const STEAM_MATCHMAKING: usize = 0x6bc8b0;
    pub const STEAM_NET_MESSAGES: usize = 0x6bc8b8;
    // Verified 2026-12-06: sub_1401a1a30 stores SteamUser023 at 0x6bc8c0; ISteamFriends calls use 0x6bc908.
    pub const STEAM_USER: usize = 0x6bc8c0;
    pub const STEAM_OK: usize = 0x6bc8f8;
    pub const STEAM_FRIENDS: usize = 0x6bc908;

    // Co-op globals (`g_coop`)
    pub const COOP_PHASE: usize = 0x733df8; // u8: 0=Off, 1=Waiting, 2=Active
    pub const COOP_SIDE: usize = 0x733df9; // u8: 0=Host, 1=Guest
    pub const LINK_KIND: usize = 0x733e00; // u8: 1=Loopback, 2=TCP, 3=Steam
    pub const LINK_STATE: usize = 0x733e01; // u8: 0=None, 1=Connecting/Listening, 2=Connected, 3=Closed
    pub const LINK_ERR_PTR: usize = 0x733e08;
    pub const LINK_ERR_LEN: usize = 0x733e10;
    pub const LINK_RECV_QUEUE: usize = 0x733e20; // OdinDynArray<OdinSlice<u8>>
    pub const LINK_TCP_LISTEN: usize = 0x733e48; // SOCKET
    pub const LINK_TCP_PEER: usize = 0x733e50; // SOCKET
    pub const LINK_TCP_RECV_BUF: usize = 0x733e58; // OdinDynArray<u8>
    pub const LINK_TCP_SEND_BUF: usize = 0x733e80; // OdinDynArray<u8>
    pub const LINK_PEER_STEAM_ID: usize = 0x733ea8; // u64

    // Lockstep globals
    pub const LOCKSTEP_SIDE: usize = 0x733eb0; // u8
    pub const LOCKSTEP_DELAY: usize = 0x733eb8; // i64
    pub const LOCKSTEP_SEALED_LOCAL: usize = 0x733ec0; // i64
    pub const LOCKSTEP_SEALED_REMOTE: usize = 0x733ec8; // i64
    pub const LOCKSTEP_THEM_AT: usize = 0x733ed0; // i64
    pub const LOCKSTEP_LOCAL_SEQ: usize = 0x733ed8; // i32
    pub const LOCKSTEP_EXP_REM_SEQ: usize = 0x733edc; // i32
    pub const LOCKSTEP_CMD_QUEUE: usize = 0x733ee0; // OdinDynArray<CmdEntry>
    pub const LOCKSTEP_LOC_HASHES: usize = 0x733f08; // OdinDynArray<(i64, u64)>
    pub const LOCKSTEP_REM_HASHES: usize = 0x733f30; // OdinDynArray<(i64, u64)>
    pub const LOCKSTEP_DESYNC: usize = 0x733f60; // u8

    pub const COOP_PEER_CONNECTED: usize = 0x733f68; // u8
    pub const COOP_PEER_NAME: usize = 0x733f70; // OdinSlice<u8>
    pub const COOP_IN_BATTLE: usize = 0x733f80; // u8
    pub const COOP_PEER_READY: usize = 0x733f82; // u8
    pub const COOP_TICK: usize = 0x733f88; // i64
    pub const COOP_MENU_PAUSED: usize = 0x734050; // [u8; 2]
    pub const COOP_MENU_UNPAUSED: usize = 0x734058; // [i64; 2]
    pub const COOP_RESUME_TICK: usize = 0x734070; // i64
    pub const COOP_SEND_BUF: usize = 0x7340a0; // OdinDynArray<u8>
    pub const COOP_PLAN_VER: usize = 0x734118; // i32
    pub const COOP_EDIT_SEQ: usize = 0x73411c; // i32
    pub const COOP_ACK_EDIT: usize = 0x734120; // i32
    pub const PARTNER_STOCK: usize = 0x734330; // [u8; 0x21c]
    pub const COOP_IS_STEAM: usize = 0x7345e8; // u8
    pub const COOP_LOBBY_ID: usize = 0x7345f0; // u64

    // Local gameplay state
    pub const LOCAL_LOADOUT: usize = 0x723510; // [u8; 0x98]
    pub const LOCAL_COOLDOWNS: usize = 0x723a10; // [u8; 0x184]
    pub const LOCAL_MONEY: usize = 0x72b3f0; // f32
    pub const SIM_HALF_TICK: usize = 0x71e8e0; // u8

    // Cursors, pings, colors
    pub const REMOTE_CURSOR_ACTIVE: usize = 0x6be9b8; // u8
    pub const REMOTE_CURSOR_X: usize = 0x6be9bc; // f32
    pub const REMOTE_CURSOR_Y: usize = 0x6be9c0; // f32
    pub const PING_RING: usize = 0x6be9d4; // 8 * 16 bytes
    pub const PING_COUNT: usize = 0x6bea58; // i64
    pub const COL_COOP_HOST: usize = 0x71b018; // [f32; 4]
    pub const COL_COOP_GUEST: usize = 0x71b028; // [f32; 4]
}

/// Prologue byte signatures for startup safety verification (fail-safe on game updates).
pub struct HookSpec {
    pub name: &'static str,
    pub rva: usize,
    pub prologue: &'static [u8],
}

pub const HOOK_SPECS: &[HookSpec] = &[
    HookSpec {
        name: "link_send",
        rva: rva::FN_LINK_SEND,
        prologue: &[0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x81, 0xEC, 0xA0, 0x01],
    },
    HookSpec {
        name: "link_recv",
        rva: rva::FN_LINK_RECV,
        prologue: &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53],
    },
    HookSpec {
        name: "link_close",
        rva: rva::FN_LINK_CLOSE,
        prologue: &[0x41, 0x57, 0x41, 0x56, 0x41, 0x54, 0x56, 0x57, 0x53, 0x48, 0x81, 0xEC],
    },
    HookSpec {
        name: "coop_leave",
        rva: rva::FN_COOP_LEAVE,
        prologue: &[0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81, 0xEC, 0xD8],
    },
    HookSpec {
        name: "coop_handle_msg",
        rva: rva::FN_COOP_HANDLE_MSG,
        prologue: &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53],
    },
    HookSpec {
        name: "calc_stage_money",
        rva: rva::FN_CALC_STAGE_MONEY,
        prologue: &[0x56, 0x57, 0x48, 0x83, 0xEC, 0x58, 0x44, 0x0F, 0x29, 0x44, 0x24, 0x40],
    },
    HookSpec {
        name: "lockstep_runnable",
        rva: rva::FN_LOCKSTEP_RUNNABLE,
        prologue: &[0x56, 0x57, 0x80, 0x3D, 0xD7, 0xC4, 0x30, 0x00, 0x00, 0x0F, 0x84, 0xBB],
    },
    HookSpec {
        name: "lockstep_push_rem",
        rva: rva::FN_LOCKSTEP_PUSH_REM,
        prologue: &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53],
    },
    HookSpec {
        name: "lockstep_push_loc",
        rva: rva::FN_LOCKSTEP_PUSH_LOC,
        prologue: &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53],
    },
    HookSpec {
        name: "swap_partner_stk",
        rva: rva::FN_SWAP_PARTNER_STK,
        prologue: &[0x48, 0x83, 0xEC, 0x68, 0x44, 0x0F, 0x29, 0x5C, 0x24, 0x50, 0x44, 0x0F],
    },
    HookSpec {
        name: "tick_cooldowns",
        rva: rva::FN_TICK_COOLDOWNS,
        prologue: &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53],
    },
    HookSpec {
        name: "owner_zone_color",
        rva: rva::FN_OWNER_ZONE_COLOR,
        prologue: &[0x41, 0x56, 0x56, 0x57, 0x53, 0x80, 0x3D, 0x5C, 0xBA, 0x51, 0x00, 0x02],
    },
];

pub unsafe fn verify_prologue(spec: &HookSpec) -> bool {
    let ptr = unsafe { ptr_at::<u8>(spec.rva) };
    let actual = unsafe { std::slice::from_raw_parts(ptr, spec.prologue.len()) };
    actual == spec.prologue
}
