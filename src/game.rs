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
///
/// Byte `+8` is vanilla's *machine-relative* side: `COOP_SIDE` for local commands (push_loc writes
/// `LOCKSTEP_SIDE` as a u32), `1 - COOP_SIDE` for remote ones (push_rem, 0x1400a858c). Vanilla compares
/// and indexes it at 0x14042149b, 0x1404214ec, 0x1404217c8 and 0x14042186e, so the mod leaves it alone.
/// Bytes `+9..+0xb` are written as zero by both push functions and read by nothing in vanilla (the only
/// readers of the queue/batch are push_rem, push_loc, the battle tick, runnable, lockstep_reset and
/// coop_leave); the mod stores the canonical player id in `+9`. The batch copy at 0x1404212b8/0x14042134e
/// and the sort wrapper 0x1404e1da0 copy the whole dword, so `+9` survives into execution.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CmdEntry {
    pub tick: i64,
    pub side: u8,
    pub player: u8,
    pub _pad: [u8; 2],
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

    /// The 39 charges (`0x9c` bytes) at the start of the cooldown block.
    pub fn charges(&self) -> &[u8] {
        &self.cooldowns[..crate::charges::CHARGE_BYTES]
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
    /// `tell_player(text: ^string, ctx)`: logs "told the player: %s" and copies `text` into the menu
    /// status line (0x140723028/30). Vanilla's co-op flashes go through it (e.g. 0x14000f405).
    pub const FN_TELL_PLAYER: usize = 0x048d10;
    pub const FN_COOP_PAUSE_SYNC: usize = 0x357b00;
    pub const FN_COOP_SHARE_CHECK: usize = 0x403370;
    /// `sub_1400685e0`: vanilla lockstep reset (zeroes 0x733eb0..0x733f68). Called at battle start
    /// (0x14036ea3f), battle end (0x140015a06) and co-op leave (0x14031d678), on every machine.
    pub const FN_LOCKSTEP_RESET: usize = 0x0685e0;
    /// `sub_14027cfd0`: battle init; computes local charges from 0x723510. Co-op call at 0x14036e7d0.
    pub const FN_BATTLE_LOCAL_INIT: usize = 0x27cfd0;
    /// `sub_140423be0(out *[10]u64)`: battle state hash builder (reads local + partner charges).
    pub const FN_HASH_BUILD: usize = 0x423be0;
    /// `sub_1404e4e80(a, b *Cmd_Entry) -> bool`: battle command sort comparator (side byte, then seq).
    pub const FN_CMD_LESS: usize = 0x4e4e80;
    /// `sub_140398670`: co-op planning/stage reset; clears both vanilla ready bytes (0x140398685).
    pub const FN_STAGE_RESET: usize = 0x398670;
    /// `sub_1403a5930(force u8, ctx)`: this machine's planning tick: diffs the board, then the host
    /// sends a Plan (and adds refunds of guest builds to gift/rgift, reprice), a guest sends an edit.
    pub const FN_PLAN_LOCAL_TICK: usize = 0x3a5930;
    /// `sub_140363e80(ctx)`: host battle start (checks, builds and sends START_BATTLE, runs it).
    pub const FN_HOST_START: usize = 0x363e80;
    /// `sub_14038ebe0(ctx)`: REFUND ALL; in co-op it then gives half the cash difference to the partner.
    pub const FN_REFUND_ALL: usize = 0x38ebe0;
    /// `sub_140328e40() -> u64`: hash of the rules/settings globals (contextless), compared with a
    /// READY's `[1..9]` in case 2.
    pub const FN_SETTINGS_HASH: usize = 0x328e40;
    /// `sub_1401e7600(old f32, ctx)`: vanilla's money delta path: adds `calc_stage_money(now) - old`
    /// to cash (and the stage totals) while planning.
    pub const FN_MONEY_DELTA: usize = 0x1e7600;
    /// `sub_140212680(ctx) -> f32`: the stage's starting cash. An inlined copy of
    /// `calc_stage_money` that reads the share table (0.5 in co-op) itself, so the calc detour never
    /// sees it; every stage start in co-op set the cash with vanilla's 0.5 split.
    pub const FN_STAGE_CASH: usize = 0x212680;
    /// `sub_14021ac10() -> f32`: the carried savings the host gives its co-op partner. Vanilla: a set
    /// value when 0x6bea70 is set; else, for a host in co-op whose carry is solo savings
    /// (`COOP_CARRY_FROM_COOP` 0) with `CARRY_ON`, the savings minus the host's half; else 0. The
    /// WHERE builder `sub_140118680` sends it (0x1401187eb, the f32 a guest stores at 0x140340db5
    /// and applies as its own `CARRY_SAVINGS` at 0x14019c455); `sub_1403c5880` calls it too.
    pub const FN_PARTNER_CARRY: usize = 0x21ac10;
    /// `sub_1403ed700(bool charge, ctx) -> f32` (host): value of every non-host unit minus its value
    /// at the last call (kept in 0x734310); returned only when `charge`. The local tick adds it to
    /// the reprice (0x73431c).
    pub const FN_REPRICE_CALC: usize = 0x3ed700;
    /// `sub_140358880(ctx) -> f64`: value of this machine's own units (in co-op: units not matched
    /// by the partner unit index, `sub_1403c7fb0`).
    pub const FN_OWN_UNITS_VALUE: usize = 0x358880;
    /// `sub_1403b9fa0(lines *[]string, board *string, ctx)`: rebuilds vanilla's real guest-owned
    /// list (`OWNED_LINES`, `0x7341a8`) by freeing its old Odin-allocated strings, matching `lines`
    /// against `board` (`sub_1403f0900` + `sub_1403ff060`), cloning each match with the context main
    /// allocator, and tail-calling `FN_PARTNER_INDEX` (`0x1403bcc80`). Input slices are read-only.
    pub const FN_SYNC_OWNED_LINES: usize = 0x3b9fa0;
    /// `sub_1403bcc80(ctx)`: rebuilds the partner unit index (0x7341d0, 12-byte entries) and the
    /// partner zone/wall lists (0x7341f8, 0x734220) from the owned list 0x7341a8/0x7341b0.
    pub const FN_PARTNER_INDEX: usize = 0x3bcc80;
    /// Partner unit index length (i64).
    pub const PARTNER_INDEX_LEN: usize = 0x7341d8;
    /// `sub_14017f1f0(ctx)`: the zone rebuild, called from the planning UI (zone draw, delete,
    /// undo) and the board load. With `ZONES_DIRTY` set, `BATTLE_PHASE` 0 and `BOARD_LOAD_NO_CREDIT`
    /// clear it measures `FN_OWN_UNITS_VALUE` before (0x14017f435) and after (0x140180961) the
    /// discount rebuild and does `LOCAL_MONEY -= after - before` (0x140180995). T-76 (v0.1.5).
    pub const FN_ZONE_REBUILD: usize = 0x17f1f0;
    /// u8: zones changed, the next `FN_ZONE_REBUILD` rebuilds (set at 0x14031f7c0 by a zone add,
    /// cleared by the rebuild).
    pub const ZONES_DIRTY: usize = 0x72a708;
    /// u8: set by the board load `sub_140321a70` so the rebuild it runs credits nothing.
    pub const BOARD_LOAD_NO_CREDIT: usize = 0x72a5d4;
    /// `sub_1403ee1f0(amount f32, ctx)`: the reprice flash ("+$x" over the money).
    pub const FN_REPRICE_FLASH: usize = 0x3ee1f0;
    /// Return address of the host co-op tick's `call FN_REPRICE_FLASH` (0x14039bf9a), right after
    /// it paid a guest batch's own-value change: `LOCAL_MONEY -= v150` (0x14039bf8f), `v150` =
    /// `FN_OWN_UNITS_VALUE` after the batch (0x14039bf63) minus before it (0x14039a3f0).
    pub const RET_COOP_BATCH_FLASH: usize = 0x39bf9f;
    /// `sub_14029dac0(plot i64, type u8, ctx) -> bool`: the plot/area type pick (planning UI:
    /// `sub_1403fb9b0`, `sub_1404c0310`). Returns early (no money) when `BATTLE_PHASE` != 0. Flushes
    /// the zone rebuild, measures `FN_OWN_UNITS_VALUE` before (0x14029dc7c), sets the plot's type,
    /// measures again (0x14029de60) and does `LOCAL_MONEY -= after - before` (0x14029de79), then
    /// removes the unit `sub_140285740` found on the plot, if any (no refund). T-82 (v0.1.6).
    pub const FN_PLOT_PICK: usize = 0x29dac0;
    /// `sub_14016ac00(ctx) -> i64`: this player's skill point total (35 callers). 99999 in infinite
    /// mode (returns before the split); else T = the earlier stages' SP + this stage's + extras
    /// (`0x723918`), then vanilla 2P halves it (`SP_SPLIT`). T-129 (v0.1.10).
    pub const FN_SP_TOTAL: usize = 0x16ac00;
    /// The co-op split at the end of `FN_SP_TOTAL`, RAX = T, RSP 16-aligned. 36 bytes,
    /// `hooks::skill_points::SP_SPLIT_BYTES`: `cmp [COOP_PHASE],2; jnz SP_SPLIT_END;
    /// cmp [COOP_SIDE],1; adc rax,0; rax = rax / 2` (host ceil, guest floor). Patched with a jump.
    pub const SP_SPLIT: usize = 0x16acbc; // FN_SP_TOTAL + 0xbc
    /// The epilogue right after the split (`add rsp,0x28 ... ret`); the SP stub returns here.
    pub const SP_SPLIT_END: usize = 0x16ace0; // FN_SP_TOTAL + 0xe0

    // Return addresses inside callers of swap_partner_stock & apply_battle_cmd
    pub const RET_BATTLE_START_SWAP_IN: usize = 0x36e7ef;
    pub const RET_BATTLE_START_SWAP_OUT: usize = 0x36ea35;
    pub const RET_TICK_CD_SWAP_IN: usize = 0x421227;
    pub const RET_TICK_CD_SWAP_OUT: usize = 0x421231;
    pub const RET_CMD_EXEC_SWAP_IN: usize = 0x42188d;
    pub const RET_CMD_EXEC_SWAP_OUT: usize = 0x4218a4;
    pub const RET_CMD_LOCAL_APPLY: usize = 0x421886;
    pub const RET_CMD_REMOTE_APPLY: usize = 0x42189f;
    /// Return address of the co-op battle-start call to `sub_14027cfd0` (0x14036e7d0).
    pub const RET_BATTLE_LOCAL_INIT: usize = 0x36e7d5;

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
    /// i64: first tick whose hash differed (-1 = none); vanilla sets it at 0x1400eaf9c and reports it.
    pub const LOCKSTEP_DESYNC_TICK: usize = 0x733f58;
    /// u8: out-of-order command flag (vanilla sets it at 0x1400a84fa).
    pub const LOCKSTEP_DESYNC: usize = 0x733f60; // u8

    pub const COOP_PEER_CONNECTED: usize = 0x733f68; // u8
    pub const COOP_PEER_NAME: usize = 0x733f70; // OdinSlice<u8>
    pub const COOP_IN_BATTLE: usize = 0x733f80; // u8
    /// The money the battle started with. Vanilla's retry (`sub_14023e780`) sets the money from it
    /// after its own stage-cash call; its delta path (`sub_1401e7600`) keeps it in step.
    pub const BATTLE_START_MONEY: usize = 0x723940; // f32
    /// This machine's own READY / start pressed; vanilla's host start needs it (`0x140363e80`).
    pub const COOP_LOCAL_READY: usize = 0x733f81; // u8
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
    pub const PARTNER_CHARGES: usize = 0x7343c8; // [f32; 39], PARTNER_STOCK + 0x98
    /// Host's single guest-loadout mirror (gitem source), filled from accepted guest edits.
    pub const GUEST_LOADOUT_MIRROR: usize = 0x734248; // [u8; 0x98]

    // Planning sync (Track 2 report "How vanilla planning sync works").
    /// Host: queued guest edits `[dynamic]{u32 seq, f32, string text}` (stride 0x18), appended by
    /// `sub_14029efd0` from case 0xe, drained by the coop tick.
    pub const EDIT_QUEUE: usize = 0x734128; // OdinDynArray<EditEntry>
    /// Refused edit seqs (`[dynamic]u32`), written into every Plan as `refused = %d`.
    pub const REFUSED_LIST: usize = 0x734150; // OdinDynArray<u32>
    /// Guest-owned board lines (`[dynamic]string`): on the host every guest line, on a guest its own.
    pub const OWNED_LINES: usize = 0x7341a8; // OdinDynArray<OdinSlice<u8>>
    /// Host: guest cash mirror (f32) + "known" flag; `gmoney` source at battle start.
    pub const GUEST_CASH_MIRROR: usize = 0x7342e0; // f32
    pub const GUEST_CASH_KNOWN: usize = 0x7342e4; // u8
    /// Guest: the host's cash (0x7342f0) is known (REFUND ALL's evening-out reads it on a guest).
    pub const HOST_CASH_KNOWN_ON_GUEST: usize = 0x734578; // u8
    /// Cumulative refunds owed to the partner (`gift`), and how much of the partner's gift was taken.
    pub const COOP_GIFT: usize = 0x7342f4; // f32
    pub const COOP_GTOOK: usize = 0x7342f8; // f32
    /// Partner's reported `gtook` (max), compared with `gift` at battle start.
    pub const COOP_PARTNER_GTOOK: usize = 0x7342fc; // f32
    pub const COOP_RGIFT: usize = 0x734308; // f32
    pub const COOP_RGIFT_TOOK: usize = 0x73430c; // f32
    /// Host: cumulative reprice charged to the guest; guest: reprice applied (`rtook`) + flag.
    pub const COOP_REPRICE: usize = 0x73431c; // f32
    pub const COOP_RTOOK: usize = 0x734320; // f32
    pub const COOP_RTOOK_SET: usize = 0x734324; // u8
    /// Host: the guest's acknowledged reprice (`rtook` from its edits); must equal `COOP_REPRICE` to start.
    pub const COOP_REPRICE_ACK: usize = 0x734328; // f32
    /// Set when the edit queue has entries to process (host) / a Plan arrived (guest).
    pub const COOP_EDITS_PENDING: usize = 0x7345a8; // u8
    /// u8, guest: the Plan waiting in `COOP_EDITS_PENDING` refused one of this guest's edits. The
    /// Plan handler ORs it in (0x14033feb5) before it sets `COOP_EDITS_PENDING` (0x14033fefd); the
    /// coop tick clears it (0x140399c5e) when it applies that Plan and then writes
    /// "coop.flash.plan_refused" ("{name} changed the plan at the same moment - your last change
    /// was undone") with `tell_player` (0x140399d1b).
    pub const COOP_PLAN_REFUSED: usize = 0x7345a9; // u8
    /// Host: the partner's settings hash from its READY (`sub_140328e40` value).
    pub const COOP_PEER_SETTINGS: usize = 0x7345e0; // u64
    /// Host: resend the Plan at the end of the next coop tick (set by PLAN_WANT).
    pub const COOP_RESEND_PLAN: usize = 0x7345aa; // u8
    /// The once-per-stage `coop_share` check already ran.
    pub const COOP_SHARE_DONE: usize = 0x73432c; // u8
    /// Carried money was earned in co-op (set at stage clear); vanilla passes carry 0.5 only if 0.
    pub const COOP_CARRY_FROM_COOP: usize = 0x6bea69; // u8
    /// u8: `FN_PARTNER_CARRY` returns a set value (0x1406bea6c) instead of computing it.
    pub const PARTNER_CARRY_SET: usize = 0x6bea70;
    /// u8: carried savings count this stage (stage cash reads `CARRY_SAVINGS` only then, 0x14021275c).
    pub const CARRY_ON: usize = 0x733080;
    /// f32: this player's carried savings (a guest's is the host's `FN_PARTNER_CARRY`).
    pub const CARRY_SAVINGS: usize = 0x723b94;
    /// i64: the campaign stage being played (0-based; the end screen compares it + 1 with the stage
    /// count at 0x1402c4d5e). WHERE carries it; a guest compares it at 0x14019c35b.
    pub const CAMPAIGN_STAGE: usize = 0x733078;
    /// Constants: lowest cash a player may start a battle with, and the gift-taken tolerance.
    pub const CONST_MIN_START_CASH: usize = 0x66c254; // f32
    pub const CONST_GIFT_EPS: usize = 0x66c328; // f32
    /// `calc_stage_money` grant argument table `[solo, co-op]` = [1.0, 0.5].
    pub const CONST_SHARE_TABLE: usize = 0x66c298; // [f32; 2]
    pub const COOP_IS_STEAM: usize = 0x7345e8; // u8
    pub const COOP_LOBBY_ID: usize = 0x7345f0; // u64

    // Local gameplay state
    pub const LOCAL_LOADOUT: usize = 0x723510; // [u8; 0x98]
    pub const LOCAL_COOLDOWNS: usize = 0x723a10; // [u8; 0x184]
    pub const LOCAL_MONEY: usize = 0x72b3f0; // f32
    pub const SIM_HALF_TICK: usize = 0x71e8e0; // u8

    // Inputs of the battle-start charge formula (0x14036e7ef..0x14036e9b5, see charges.rs)
    pub const CHG_INFINITE: usize = 0x74a5f0; // u8
    pub const CHG_MULT_A: usize = 0x71ad48; // i64
    pub const CHG_KIND_TABLE: usize = 0x85d0c0; // [u64; 39]
    pub const CHG_ITEM_TABLE: usize = 0x85ae00; // [u64; 19]
    pub const CHG_KIND_OF_ITEM: usize = 0x66be08; // [u8; 0x12]
    pub const CHG_ITEM_FLAT: usize = 0x71b91c; // [f32; item]
    pub const CHG_ITEM_MULT: usize = 0x71ba00; // [i64; item]
    pub const CHG_FLAT: usize = 0x66c218; // f32

    // Cursors, pings, colors
    pub const REMOTE_CURSOR_ACTIVE: usize = 0x6be9b8; // u8
    pub const REMOTE_CURSOR_X: usize = 0x6be9bc; // f32
    pub const REMOTE_CURSOR_Y: usize = 0x6be9c0; // f32
    pub const PING_RING: usize = 0x6be9d4; // 8 * 16 bytes
    pub const PING_COUNT: usize = 0x6bea58; // i64
    pub const COL_COOP_HOST: usize = 0x71b018; // [f32; 4]
    pub const COL_COOP_GUEST: usize = 0x71b028; // [f32; 4]

    // Each player as themselves (hooks::players_ui; docs in that module). Verified 2026-12-06.
    /// `sub_1403d9320(rcx, xmm1 [4]f32, ctx)`: the game screen's text pass, called once per frame
    /// from the world draw `sub_1403cabd0` (0x1403d0163); writes vanilla's one partner cursor
    /// label (0x1403d9985..0x1403d9c0e). Its result is not used (0x1403d0168 calls on at once).
    pub const FN_UI_TEXT_PASS: usize = 0x3d9320;
    /// `sub_140091280(world [2]f32 as u64, out *[2]f32) -> bool`: world point to screen pixels,
    /// false when off screen (0x1403cc043, 0x1403d9992). Contextless.
    pub const FN_WORLD_TO_SCREEN: usize = 0x091280;
    /// Return address of the `call sub_1403c4390` at 0x1403cc14e that draws one row of vanilla's
    /// partner cursor ring. `sub_1403c4390(x0, y0, x1, y1 f32, abgr u32, ctx)` appends one filled
    /// rectangle to the frame's rectangle batch (0x140735a20), flushed later in the frame. Two
    /// other functions (0x140176d80, 0x140410e20, other batches) have the same bytes, so no
    /// pattern finds it on its own: the mod reads it from this call (`fill_rect_addr`).
    pub const RET_CURSOR_RING_ROW: usize = 0x3cc153;
    /// Return address of the world draw's `call FN_WORLD_TO_SCREEN` (0x1403cc052) for vanilla's
    /// partner cursor: reached only while 0x1406be9b8 is set; on false vanilla skips the ring,
    /// disc and name box. The mod draws every player's cursor shapes there (players_ui).
    pub const RET_CURSOR_PROJECT: usize = 0x3cc057;
    /// Return address of the text pass's `call FN_WORLD_TO_SCREEN` (0x1403d99a1) before vanilla
    /// writes its partner's name; on false it skips the name.
    pub const RET_CURSOR_LABEL_PROJECT: usize = 0x3d99a6;
    /// `sub_1403d8230(old ^string, new ^string, ctx) -> int`: the planning tick's guard: nonzero
    /// (2 = a gate in a partner wall) when the change from `old` to `new` touches the partner's
    /// builds; the tick then writes "coop.flash.not_yours"/"gate_theirs" with `peer_name`
    /// (0x1403a5af1..0x1403a5c34) and undoes the change.
    pub const FN_TOUCH_GUARD: usize = 0x3d8230;
    /// `sub_140331160(ctx)`: builds the "delete safe zone(s)" confirm dialog; for a partner's zone
    /// its body is "confirm.delete_zone(s).body_coop_theirs" with `peer_name` (0x140331a2b).
    pub const FN_CONFIRM_DELETE_ZONES: usize = 0x331160;
    /// `sub_14048e600(ctx)`: Refund (X) on the selection. In co-op it first drops from the
    /// selection what this player did not build (units 0x14048ebdf.., zones 0x14048e813.., walls
    /// 0x14048e906..) and, when nothing of theirs is left, flashes "coop.flash.not_yours" with
    /// `peer_name` (0x14048eaf3); it ends in the delete-zone confirm (`FN_CONFIRM_DELETE_ZONES`).
    pub const FN_REFUND_SELECTION: usize = 0x48e600;
    /// `sub_1402744c0(panel, ctx)`: the stats panel's "Owned by {name}" row (`coop.owned_by`,
    /// `peer_name` at 0x1402747d0) for a partner's unit (`panel + 0x2d0`, a unit index, read at
    /// 0x1402744d6), zone (`+ 0x2d8`, 0x1402745fc) or hold (`+ 0x2e8`); called at 0x1402533b7.
    pub const FN_STATS_OWNER_ROW: usize = 0x2744c0;
    /// Selected units: `[dynamic]i64` unit ids (data, len), read by the refund at 0x14048ebdf.
    pub const UNIT_SELECTION: usize = 0x729d10;
    pub const UNIT_SELECTION_LEN: usize = 0x729d18; // i64, UNIT_SELECTION + 0x8
    /// Unit id -> unit index (`[]i32`, -1 = gone), read at 0x14048ebf9.
    pub const UNIT_ID_MAP: usize = 0x71d318;
    pub const UNIT_ID_MAP_LEN: usize = 0x71d320; // i64, UNIT_ID_MAP + 0x8
    /// Unit positions (`[]` packed [2]f32, relative to `WORLD_ORIGIN`) and the unit count, read by
    /// the ownership check `sub_1403c7fb0` (0x1403c7ffc, 0x1403c7fdc).
    pub const UNIT_POS: usize = 0x71d100;
    pub const UNIT_COUNT: usize = 0x71d2b8; // i64
    /// Pointer to the entity type bytes (`UNIT_COUNT` entries); a unit is type 4..=10.
    pub const UNIT_TYPES: usize = 0x71d150;
    /// i64 game state: 1..=2 while a stage is loaded (planning, battle or its results), 0 no
    /// scene, 3 the map editor, 4 the main menu (`players::is_stage_state` has the writers).
    pub const GAME_STATE: usize = 0x7228f0;
    /// i64 battle phase of the stage: 0 planning, 1 battle (set at 0x1402804c5 by the battle
    /// init), 2 won and 3 lost (`sub_140491f60(won)` sets `won ^ 3` at 0x140491fd8; a stage clear
    /// sets 2 at 0x14035b9c8 and 0x14036c60d). The results screen shows while it is 2 or 3; a
    /// retry and the next stage set 0 again (0x14023eddf, 0x140309fac).
    pub const BATTLE_PHASE: usize = 0x72b3f8;
    /// Non-null while a full-screen overlay object is up (set at 0x140020135); vanilla then skips
    /// the money delta path and hides the partner cursor (0x1401e761d, 0x1403cbebe).
    pub const PLANNING_OVERLAY: usize = 0x729c08;
    /// u8: the partner's plan key (stage) differs from ours (0x14033ff09); partner cursor hidden.
    pub const PLAN_KEY_MISMATCH: usize = 0x7345d9;
    /// The board text as last diffed by the planning tick (`string`; 0x1403a5a88, 0x1403a5b43).
    pub const LAST_BOARD: usize = 0x734550;
    /// u8: the change the next `FN_PLAN_LOCAL_TICK` diffs came from input. The input handler
    /// `sub_14000abf0` sets it with 0x734579 (`mov word [0x140734579], 0x101` at 0x14000c208) after
    /// each key down (not a repeat), key up or mouse button event in co-op while no full-screen
    /// overlay is up; the Ctrl+Z undo sets it too (0x1400f46ff). 0x734579 has the next coop tick run
    /// the local tick at once (0x1403993ca, 0x1403993fa; otherwise once a second). The local tick
    /// reads and clears it (0x1403a5a33). Set: a nonzero `FN_TOUCH_GUARD` answer (0x1403a5af1)
    /// undoes the change: `sub_1403ffc80(LAST_BOARD, 1)` (0x1403a5b5f) loads the last board back
    /// and sets `LOCAL_MONEY` to its `money =` line, then "coop.flash.not_yours" with `peer_name`,
    /// and nothing is sent. Clear: the answer (0x1403a5d42) is only logged ("the board changed on
    /// its own (no input) over %s's placement: sent as it is") and the change is committed and sent.
    pub const PLAN_INPUT_EDIT: usize = 0x73457a;
    /// Safe zones `[]Zone` data pointer (stride 0x50: `+0` corners `[^][2]f32`, `+8` corner count).
    pub const ZONES: usize = 0x72a558;
    pub const ZONES_LEN: usize = 0x72a560; // i64, ZONES + 0x8
    /// Selected zone indices (`[]i64` pointer) of the delete confirm (0x140331192).
    pub const ZONE_SELECTION: usize = 0x729d78;
    pub const ZONE_SELECTION_LEN: usize = 0x729d80; // i64, ZONE_SELECTION + 0x8
    /// `[2]f32` added to a zone's corners for board / partner-list coordinates (0x1402183d8).
    pub const WORLD_ORIGIN: usize = 0x732f18;

    // Each player in their own colour where vanilla has two (hooks::players_view). Verified
    // 2026-12-06 on v0.45.1.
    /// Return address of the `call FN_WORLD_TO_SCREEN` at 0x1403cc69d that projects each ping, right
    /// after the ping's colour was loaded into xmm12/xmm8/xmm7 by its side byte (0x1403cc635..
    /// 0x1403cc683); r12 = the ping's side byte (`PING_RING + i * 16 + 0xc`).
    pub const RET_PING_PROJECT: usize = 0x3cc6a2;
    /// `sub_1403b1040(panel, ctx)`: draws the stats panel from a copy of `panel` (0x880 bytes at
    /// `rsp + 0x3c0`); its "Owned by {name}" row (the copy's `+0x418`) is written in the partner's
    /// colour (0x1403b396a..0x1403b39ad), its only use of the co-op colours. Called from the text
    /// pass (0x1403db0aa) and 0x14021a786.
    pub const FN_STATS_PANEL_DRAW: usize = 0x3b1040;
    /// `sub_1402117c0(style *Style, ctx)`: the map's building colour style. In the Ownership View
    /// (`VIEW_MODE` 5) it marks each building holding a player's unit 1 (the host's) or 2 (a guest's)
    /// in a byte array (`style + 0x40`, length `style + 0x48`) and packs the two owner colours
    /// (`style + 0x50`, `+ 0x54`, `r | g << 8 | b << 16 | a << 24`). A unit is matched to the building
    /// whose anchor (`BUILDING_ANCHORS`) is within 0.05 of it (0x14066d140 = 0.0025, squared).
    pub const FN_BUILDING_STYLE: usize = 0x2117c0;
    /// `sub_1402241d0(building i64, style *Style) -> u32`: one building's packed colour; in the
    /// Ownership View mark 1 gives `style + 0x50`, mark 2 `style + 0x54` (0x1402241e8..). Called per
    /// vertex when the map colours are rebuilt (0x1400e6cad, 0x14001e64d).
    pub const FN_BUILDING_COLOR: usize = 0x2241d0;
    /// `sub_14035cb00(ctx)`: the main menu's buttons. Its co-op button shows `peer_name` cut to 16
    /// bytes in "{name}  CONNECTED" (`globe.coop_connected`, 0x14035f2a8..), the only read of
    /// `peer_name` there; the button grows to the left with its text.
    pub const FN_MAIN_MENU: usize = 0x35cb00;
    /// u8 view of the planning map: 2 the height view, 5 the Ownership View (Shift+V); the map
    /// legend (layout `sub_14012c390`, 0x14012c3f6) is drawn for these two only, its kind = this.
    pub const VIEW_MODE: usize = 0x726669;
    /// Buildings' anchor points (`[]` packed [2]f32, relative to `WORLD_ORIGIN`), indexed like the
    /// style's marks (0x140211b46, 0x140211d15).
    pub const BUILDING_ANCHORS: usize = 0x726490;
    pub const BUILDING_ANCHORS_LEN: usize = 0x726498; // i64, BUILDING_ANCHORS + 0x8
    /// u8: recolour every building next frame (style + `FN_BUILDING_COLOR` for each, then the map
    /// meshes; 0x14001e589..0x14001e685 and 0x1404a5b43..). Vanilla sets it on its own changes
    /// (0x1400865bf, 0x1400f7dc6, ...); it only drives the map's colours (also read at 0x14011f11a
    /// to skip the per-building update when a full one is coming).
    pub const BUILDING_RESTYLE: usize = 0x723c50;
    /// Return address of the map legend's "YOU" swatch, `call` fill-rect at 0x1403cf739 with this
    /// machine's side colour (0x1403cf64a..; Ownership View only).
    pub const RET_LEGEND_YOU_SWATCH: usize = 0x3cf73e;
    /// Return address of the fill-rect `call` at 0x1403cf9e5: the Ownership View legend's partner
    /// swatch (the partner's colour, 0x1403cf749..0x1403cf7fa, then a `jmp` here) and the height
    /// view legend's last swatch (`VIEW_MODE` 2) share it.
    pub const RET_LEGEND_PEER_SWATCH: usize = 0x3cf9ea;
    /// Return address of the `call FN_DRAW_TEXT` at 0x1403dc57c: the Ownership View legend's partner
    /// label (a copy of `peer_name`, 0x1403dc44c, at the position set at 0x1403dc468, in the light
    /// legend colour, then a `jmp` here) and the height view legend's last label share it.
    pub const RET_LEGEND_PEER_TEXT: usize = 0x3dc581;

    // Settings screen (the Mods page, see `mods_page`). docs/handoff/research/mod-platform.md §A.
    /// `sub_1401fb180(ctx)`: rebuilds the settings widget list (tab rows, BACK, then `switch(tab)`
    /// with an unchecked jump table at 0x1401fb6de). Called by draw, click and slider drag.
    pub const FN_SETTINGS_LAYOUT: usize = 0x1fb180;
    /// `sub_1402db5c0(ctx)`: draws the settings screen once per frame (calls the layout first).
    pub const FN_SETTINGS_DRAW: usize = 0x2db5c0;
    /// `sub_14038f800(action u8, ctx)`: shared menu action dispatcher; 0x82..0xFF are no-ops.
    pub const FN_MENU_DISPATCH: usize = 0x38f800;
    /// `sub_1402b2670(ctx)`: draws the labels of every listed widget (shared by 10 menu screens;
    /// the settings draw calls it at 0x1402df9e8, before its footer and the text flush).
    pub const FN_WIDGET_LABELS: usize = 0x2b2670;
    /// `sub_14032c800(arr, elem_size, align, new_cap, loc, ctx)`: Odin dynamic-array reserve.
    pub const FN_DYN_RESERVE: usize = 0x32c800;
    /// `sub_1401d8420(fmt ^string, args ^[]any, ctx)`: draws UI text at the current text position.
    pub const FN_DRAW_TEXT: usize = 0x1d8420;
    /// `sub_1405161e0(x f32, y f32)`: text position in 16-pixel units.
    pub const FN_SET_TEXT_POS: usize = 0x5161e0;
    /// `sub_140515fd0(r u8, g u8, b u8)`: text colour (alpha 255).
    pub const FN_SET_TEXT_COLOR: usize = 0x515fd0;
    /// `sub_1401340a0(ctx) -> font`: the UI font (used with `FN_TEXT_WIDTH`).
    pub const FN_UI_FONT: usize = 0x1340a0;
    /// `sub_140174110(font, ^string) -> f32`: text width in 16-pixel units (xmm0 low lane).
    pub const FN_TEXT_WIDTH: usize = 0x174110;
    /// `[dynamic]Widget` (stride 0x60) the settings screen draws and hit-tests.
    pub const SETTINGS_WIDGETS: usize = 0x735ab8;
    /// u8: the settings screen is open.
    pub const SETTINGS_VISIBLE: usize = 0x735ab0;
    /// u8: current settings tab, 0..8 in vanilla; the Mods page uses 9.
    pub const SETTINGS_TAB: usize = 0x752301;
    /// Source-location constant every widget reserve in the layout passes.
    pub const SETTINGS_LAYOUT_LOC: usize = 0x6204b0;
    /// The `"%s"` format string (`string {ptr, len}`) vanilla passes to `FN_DRAW_TEXT`.
    pub const TEXT_FORMAT_S: usize = 0x668ae8;
    /// `[2]f32` text position mirror and `u32` ABGR text colour mirror (set beside the calls).
    pub const TEXT_POS: usize = 0x6bcc28;
    /// The UI's size, from what every screen draw reads first (the settings draw at
    /// 0x1402db62e..0x1402db783, the text pass at 0x1403d99d3..0x1403d9a8a): `i32` framebuffer
    /// width and height (`sub_140514130`, `sub_140513740`), the `f32` monitor DPI scale
    /// (`sub_140513620`, 1.5 at 150%) and the `f32` UI scale setting. See `mods_page::ui::ui_scale`.
    pub const SCREEN_W: usize = 0x7682a4;
    pub const SCREEN_H: usize = 0x7682a8;
    pub const DPI_SCALE: usize = 0x7682ac;
    pub const UI_SCALE_SETTING: usize = 0x7239dc;
    pub const TEXT_COLOR: usize = 0x6bcc30;

    // ---- Co-op saves (v0.1.3; docs/handoff/research/save-hooks-v0.1.3.md) ----
    /// `sub_1403134a0(p *Progress, ctx)`: progress_save. Formats the progress struct and writes
    /// `steam_cloud/<dir>/<stem>.progress`; returns at once when the key is empty.
    pub const FN_PROGRESS_SAVE: usize = 0x3134a0;
    /// `sub_1403c5880(mode u8, ctx)`: the co-op host's snapshot of the guest group into the save's
    /// coop block, called right before progress_save (mode 0 results CONTINUE, 1 results MENU,
    /// 2 planning or battle quit). Gated on 0x6bea70 / 0x6bea78 / 0x7342e4 by mode.
    pub const FN_COOP_SNAPSHOT: usize = 0x3c5880;
    /// `sub_1401d4020(ctx)`: the resume recorder (planning or battle quit, results MENU, autosave,
    /// app close). Called only (prologue check).
    pub const FN_RESUME_RECORD: usize = 0x1d4020;
    /// `sub_1401f63f0(ctx)`: the stage-start save at results-screen CONTINUE (snapshot mode 0).
    /// Called only (prologue check).
    pub const FN_STAGE_START_SAVE: usize = 0x1f63f0;
    /// `sub_1402d2340(ctx)`: the board resume, run one main-loop frame after a campaign CONTINUE
    /// (0x733dd0); calls vanilla's co-op restore when the save has a coop block.
    pub const FN_BOARD_RESUME: usize = 0x2d2340;
    /// `sub_1403c7790(ctx)`: vanilla's co-op guest restore (owned list, guest gmoney, host cash).
    /// Called only (prologue check).
    pub const FN_COOP_RESTORE: usize = 0x3c7790;
    /// `sub_1404073b0(entry, a2 u8, resume u8, a4 u8, a5 u8, a6 u8, ctx)`: campaign start and
    /// CONTINUE (loads the progress file, sets the resume globals).
    pub const FN_CAMPAIGN_START: usize = 0x4073b0;
    /// `sub_14035b7d0(ctx)`: stage advance (results CONTINUE; a guest on WHERE). Called only.
    pub const FN_STAGE_ADVANCE: usize = 0x35b7d0;
    /// `sub_1402ed7d0(p, key, ctx)`: progress_load. Called only (prologue check).
    pub const FN_PROGRESS_LOAD: usize = 0x2ed7d0;
    /// The progress struct (campaign key `string` first). Its fields below each have their own
    /// direct references, so each is its own constant (zar_port checks them one by one).
    pub const PROGRESS: usize = 0x733590;
    /// i64 resume_stage (the file prints it as is; written only when >= 0). Offset 0x38.
    pub const PROG_RESUME_STAGE: usize = 0x7335c8;
    /// f32 resume_money: the leftover carried into the next stage. Offset 0x40.
    pub const PROG_RESUME_MONEY: usize = 0x7335d0;
    /// u8 resume_board: a mid-planning board was saved. Offset 0x310.
    pub const PROG_RESUME_BOARD: usize = 0x7338a0;
    /// f32 board_money (read only by a solo continue). Offset 0x548.
    pub const PROG_BOARD_MONEY: usize = 0x733ad8;
    /// u8 the coop_guest block is present. Offset 0x5d8.
    pub const PROG_COOP_PRESENT: usize = 0x733b68;
    /// u8 coop_guest field 1: the stage was played in co-op. Offset 0x5d9.
    pub const PROG_COOP_PLAYED: usize = 0x733b69;
    /// f32 coop_guest field 2: the guest's carry. Offset 0x5dc.
    pub const PROG_COOP_CARRY: usize = 0x733b6c;
    /// Board (14 typed dynamic arrays): the coop_guest lines. Offset 0x5e0. Filled only by
    /// vanilla's snapshot through its own parser; the mod never writes its entries.
    pub const PROG_COOP_LINES: usize = 0x733b70;
    /// f32 coop_guest field 3: the guest's planning cash (gmoney). Offset 0x810.
    pub const PROG_COOP_GMONEY: usize = 0x733da0;
    /// f32 coop_guest field 4: the host's planning cash. Offset 0x814.
    pub const PROG_COOP_HOST_CASH: usize = 0x733da4;
    /// f32 / u8: the gmoney the last START carried, and whether it carried one (the host stores
    /// them when it applies its own START, 0x14036e6a0 / 0x14036e6a8).
    pub const GUEST_GMONEY_AT_START: usize = 0x6bea74;
    pub const GUEST_GMONEY_VALID: usize = 0x6bea78;
    /// f32: the set value `FN_PARTNER_CARRY` returns when `PARTNER_CARRY_SET` is set.
    pub const PARTNER_CARRY_VALUE: usize = 0x6bea6c;
    /// f32 / u8: the guest cash a co-op restore put into the host's Plans (`gmoney`), and whether
    /// Plans carry it (cleared in the coop tick by the first guest edit with money, 0x14039bdf5).
    pub const RESTORED_GMONEY: usize = 0x7342e8;
    pub const RESTORED_GMONEY_SET: usize = 0x7342ec;
    /// u8: a board resume is pending for the next main-loop frame (set by the resume branch).
    pub const BOARD_RESUME_PENDING: usize = 0x733dd0;
    /// The flags the progress path builder reads (`paths::ProgressDirFlags`).
    pub const MODDED_DIR_OVERRIDE: usize = 0x6bea6a; // u8
    pub const MODDED_DIR_VALUE: usize = 0x6bea6b; // u8
    pub const HOST_FLAGS: usize = 0x734688; // u8
    pub const HOST_FLAGS_KNOWN: usize = 0x7346c0; // u8
    pub const MODDED_A: usize = 0x741da0; // u8
    pub const MODDED_B: usize = 0x741da2; // u8
    pub const UNMODDED: usize = 0x6bf7b8; // u8
}

/// The offset of each progress-struct field from `rva::PROGRESS`, as measured on v0.45.1
/// (save-hooks-v0.1.3.md section 1.2). A port that moves a field differently from the struct
/// fails the unit test below.
pub const PROGRESS_FIELD_OFFSETS: &[(&str, usize, usize)] = &[
    ("PROG_RESUME_STAGE", rva::PROG_RESUME_STAGE, 0x38),
    ("PROG_RESUME_MONEY", rva::PROG_RESUME_MONEY, 0x40),
    ("PROG_RESUME_BOARD", rva::PROG_RESUME_BOARD, 0x310),
    ("PROG_BOARD_MONEY", rva::PROG_BOARD_MONEY, 0x548),
    ("PROG_COOP_PRESENT", rva::PROG_COOP_PRESENT, 0x5d8),
    ("PROG_COOP_PLAYED", rva::PROG_COOP_PLAYED, 0x5d9),
    ("PROG_COOP_CARRY", rva::PROG_COOP_CARRY, 0x5dc),
    ("PROG_COOP_LINES", rva::PROG_COOP_LINES, 0x5e0),
    ("PROG_COOP_GMONEY", rva::PROG_COOP_GMONEY, 0x810),
    ("PROG_COOP_HOST_CASH", rva::PROG_COOP_HOST_CASH, 0x814),
];

/// The progress struct's campaign key (`string` at its start), as bytes.
pub unsafe fn progress_key() -> Vec<u8> {
    let s = unsafe { &*ptr_at::<OdinSlice<u8>>(rva::PROGRESS) };
    if s.data.is_null() || s.len <= 0 || s.len > 4096 {
        return Vec::new();
    }
    unsafe { s.as_slice() }.to_vec()
}

/// The flags the game's progress path builder reads, from game memory.
pub unsafe fn progress_dir_flags() -> crate::paths::ProgressDirFlags {
    let b = |r: usize| unsafe { *ptr_at::<u8>(r) };
    crate::paths::ProgressDirFlags {
        sandbox: b(rva::CHG_INFINITE) != 0,
        override_set: b(rva::MODDED_DIR_OVERRIDE) != 0,
        override_value: b(rva::MODDED_DIR_VALUE) != 0,
        coop_guest: b(rva::COOP_PHASE) != 0 && b(rva::COOP_SIDE) == 1,
        host_flags_known: b(rva::HOST_FLAGS_KNOWN) != 0,
        host_flags: b(rva::HOST_FLAGS),
        modded_a: b(rva::MODDED_A) != 0,
        modded_b: b(rva::MODDED_B) != 0,
        unmodded: b(rva::UNMODDED) != 0,
    }
}

/// Odin `typeid` of `string`, for the `any` arguments of `FN_DRAW_TEXT` (seen at 0x1402dbbb3).
pub const TYPEID_STRING: u64 = 0x0e28_5d33_3f62_babf;

/// Read an Odin `[dynamic]string` (e.g. `OWNED_LINES`) into owned Rust strings.
pub unsafe fn read_string_list(rva: usize) -> Vec<String> {
    let arr = unsafe { &*ptr_at::<OdinDynArray<OdinSlice<u8>>>(rva) };
    if arr.data.is_null() || arr.len <= 0 || arr.len > 100_000 {
        return Vec::new();
    }
    let items = unsafe { std::slice::from_raw_parts(arr.data, arr.len as usize) };
    items
        .iter()
        .map(|s| String::from_utf8_lossy(unsafe { s.as_slice() }).into_owned())
        .collect()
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
        name: "partner_carry",
        rva: rva::FN_PARTNER_CARRY,
        prologue: &[0x80, 0x3D, 0x59, 0x3E, 0x4A, 0x00, 0x00, 0x74, 0x09, 0xF3, 0x0F, 0x10, 0x05],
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
    // Bytes below read from the v0.45.1 exe (SHA-256 e5ccb4af...) on 2026-12-06.
    HookSpec {
        name: "apply_battle_cmd",
        rva: rva::FN_APPLY_BATTLE_CMD,
        prologue: &[0x56, 0x57, 0x53, 0x48, 0x81, 0xEC, 0x10, 0x08, 0x00, 0x00, 0x44, 0x0F, 0x29, 0x9C],
    },
    HookSpec {
        name: "lockstep_rem_hash",
        rva: rva::FN_LOCKSTEP_REM_HASH,
        prologue: &[0x56, 0x57, 0x48, 0x83, 0xEC, 0x38, 0x48, 0x89, 0xD6, 0x48, 0x89, 0xCF],
    },
    HookSpec {
        name: "lockstep_reset",
        rva: rva::FN_LOCKSTEP_RESET,
        prologue: &[0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x40, 0x48, 0x89, 0xCE],
    },
    HookSpec {
        name: "battle_local_init",
        rva: rva::FN_BATTLE_LOCAL_INIT,
        prologue: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81, 0xEC, 0xD8,
            0x0A, 0x00, 0x00,
        ],
    },
    HookSpec {
        name: "hash_build",
        rva: rva::FN_HASH_BUILD,
        prologue: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81, 0xEC, 0x60,
            0x02, 0x00, 0x00,
        ],
    },
    HookSpec {
        // The whole comparator: `movzx eax,[rdx+8]; cmp [rcx+8],al; jnz; mov eax,[rcx+0xc]; cmp eax,[rdx+0xc]; setc al; ret`.
        name: "cmd_less",
        rva: rva::FN_CMD_LESS,
        prologue: &[
            0x0F, 0xB6, 0x42, 0x08, 0x38, 0x41, 0x08, 0x75, 0x06, 0x8B, 0x41, 0x0C, 0x3B, 0x42, 0x0C, 0x0F,
            0x92, 0xC0, 0xC3,
        ],
    },
    HookSpec {
        name: "stage_reset",
        rva: rva::FN_STAGE_RESET,
        prologue: &[0x41, 0x57, 0x41, 0x56, 0x41, 0x54, 0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x58],
    },
    // Per-player planning hooks (bytes read from the v0.45.1 exe on 2026-12-06).
    HookSpec {
        name: "coop_tick",
        rva: rva::FN_COOP_TICK,
        prologue: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81, 0xEC, 0xB8,
            0x08, 0x00, 0x00,
        ],
    },
    HookSpec {
        name: "plan_local_tick",
        rva: rva::FN_PLAN_LOCAL_TICK,
        prologue: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81, 0xEC, 0xA8,
            0x05, 0x00, 0x00,
        ],
    },
    HookSpec {
        name: "host_start",
        rva: rva::FN_HOST_START,
        prologue: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81, 0xEC, 0x78,
            0x01, 0x00, 0x00,
        ],
    },
    HookSpec {
        name: "coop_share_check",
        rva: rva::FN_COOP_SHARE_CHECK,
        prologue: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81, 0xEC, 0xA8,
            0x02, 0x00, 0x00,
        ],
    },
    HookSpec {
        name: "refund_all",
        rva: rva::FN_REFUND_ALL,
        prologue: &[0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x81, 0xEC, 0x98, 0x01, 0x00, 0x00],
    },
    // Called, not hooked: checked so an update that moves them disables the mod.
    HookSpec {
        name: "stage_cash",
        rva: rva::FN_STAGE_CASH,
        prologue: &[0x56, 0x57, 0x48, 0x83, 0xEC, 0x38, 0x0F, 0x29, 0x74, 0x24, 0x20, 0x48, 0x89, 0xCE],
    },
    HookSpec {
        name: "settings_hash",
        rva: rva::FN_SETTINGS_HASH,
        prologue: &[0x56, 0x57, 0x48, 0x81, 0xEC, 0x68, 0x07, 0x00, 0x00, 0x48, 0xBF, 0xCD, 0x8C, 0x55, 0xED],
    },
    HookSpec {
        name: "reprice_calc",
        rva: rva::FN_REPRICE_CALC,
        prologue: &[0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x70, 0x66, 0x0F, 0x29, 0x74, 0x24, 0x60, 0x0F, 0x57, 0xC0],
    },
    HookSpec {
        name: "own_units_value",
        rva: rva::FN_OWN_UNITS_VALUE,
        prologue: &[0x56, 0x57, 0x48, 0x83, 0xEC, 0x38, 0x66, 0x0F, 0x29, 0x74, 0x24, 0x20, 0x48, 0x89, 0xCE],
    },
    HookSpec {
        name: "zone_rebuild",
        rva: rva::FN_ZONE_REBUILD,
        prologue: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81, 0xEC, 0x98,
            0x04, 0x00, 0x00,
        ],
    },
    HookSpec {
        name: "plot_pick",
        rva: rva::FN_PLOT_PICK,
        prologue: &[
            0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81, 0xEC, 0xC8, 0x00, 0x00, 0x00, 0x66,
            0x0F, 0x29, 0xB4, 0x24, 0xB0, 0x00, 0x00, 0x00,
        ],
    },
    HookSpec {
        name: "reprice_flash",
        rva: rva::FN_REPRICE_FLASH,
        prologue: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x54, 0x56, 0x57, 0x53, 0x48, 0x81, 0xEC, 0xB8, 0x01, 0x00, 0x00,
            0x44, 0x0F, 0x29, 0x94, 0x24, 0xA0, 0x01, 0x00, 0x00,
        ],
    },
    HookSpec {
        name: "sync_owned_lines (called only)",
        rva: rva::FN_SYNC_OWNED_LINES,
        prologue: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81, 0xEC, 0xB8,
            0x01, 0x00, 0x00,
        ],
    },
    HookSpec {
        name: "partner_index",
        rva: rva::FN_PARTNER_INDEX,
        prologue: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xEC, 0x68,
            0x0F, 0x29, 0x74, 0x24, 0x50, 0x48, 0x89, 0xCE, 0x80, 0x3D,
        ],
    },
    HookSpec {
        name: "money_delta",
        rva: rva::FN_MONEY_DELTA,
        prologue: &[0x48, 0x83, 0xEC, 0x38, 0x0F, 0x29, 0x74, 0x24, 0x20, 0x48, 0x8B, 0x05, 0xE0, 0xB2, 0x53, 0x00],
    },
    // Settings screen / Mods page (bytes read from the v0.45.1 exe on 2026-12-06).
    HookSpec {
        name: "settings_layout",
        rva: rva::FN_SETTINGS_LAYOUT,
        prologue: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81, 0xEC, 0x18,
            0x02, 0x00, 0x00,
        ],
    },
    HookSpec {
        name: "settings_draw",
        rva: rva::FN_SETTINGS_DRAW,
        prologue: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81, 0xEC, 0xC8,
            0x08, 0x00, 0x00,
        ],
    },
    HookSpec {
        name: "menu_dispatch",
        rva: rva::FN_MENU_DISPATCH,
        prologue: &[
            0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x81, 0xEC, 0x58, 0x01, 0x00, 0x00, 0x0F, 0x29, 0xB4, 0x24,
            0x40, 0x01, 0x00, 0x00, 0x0F, 0xB6, 0xF9,
        ],
    },
    HookSpec {
        name: "widget_labels",
        rva: rva::FN_WIDGET_LABELS,
        prologue: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81, 0xEC, 0xF8,
            0x01, 0x00, 0x00,
        ],
    },
    // Called, not hooked.
    HookSpec {
        name: "dyn_reserve",
        rva: rva::FN_DYN_RESERVE,
        prologue: &[0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x68, 0x4C, 0x89, 0xCE, 0x48, 0x89, 0xD0],
    },
    HookSpec {
        name: "draw_text",
        rva: rva::FN_DRAW_TEXT,
        prologue: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81, 0xEC, 0xD8,
            0x00, 0x00, 0x00,
        ],
    },
    HookSpec {
        name: "set_text_pos",
        rva: rva::FN_SET_TEXT_POS,
        prologue: &[0x48, 0x8B, 0x05, 0x09, 0x53, 0x25, 0x00, 0x48, 0x85, 0xC0, 0x74, 0x0A],
    },
    HookSpec {
        name: "set_text_color",
        rva: rva::FN_SET_TEXT_COLOR,
        prologue: &[0x4C, 0x8B, 0x0D, 0x19, 0x55, 0x25, 0x00, 0x4D, 0x85, 0xC9, 0x74, 0x26, 0x45, 0x0F, 0xB6, 0xC0],
    },
    HookSpec {
        name: "ui_font",
        rva: rva::FN_UI_FONT,
        prologue: &[0x48, 0x83, 0xEC, 0x38, 0x48, 0x89, 0xC8, 0x80, 0x3D],
    },
    HookSpec {
        name: "text_width",
        rva: rva::FN_TEXT_WIDTH,
        prologue: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xEC, 0x58,
            0x0F, 0x29, 0x74, 0x24, 0x40,
        ],
    },
    // Each player as themselves (bytes read from the v0.45.1 exe on 2026-12-06).
    HookSpec {
        name: "ui_text_pass",
        rva: rva::FN_UI_TEXT_PASS,
        prologue: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0xB8, 0x58, 0x20, 0x00, 0x00,
        ],
    },
    HookSpec {
        name: "touch_guard",
        rva: rva::FN_TOUCH_GUARD,
        prologue: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81, 0xEC, 0xE8,
            0x03, 0x00, 0x00,
        ],
    },
    HookSpec {
        name: "confirm_delete_zones",
        rva: rva::FN_CONFIRM_DELETE_ZONES,
        prologue: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81, 0xEC, 0xE8,
            0x01, 0x00, 0x00,
        ],
    },
    HookSpec {
        name: "stats_owner_row",
        rva: rva::FN_STATS_OWNER_ROW,
        prologue: &[0x41, 0x57, 0x41, 0x56, 0x41, 0x54, 0x56, 0x57, 0x53, 0x48, 0x81, 0xEC, 0xD8, 0x00, 0x00, 0x00],
    },
    HookSpec {
        name: "refund_selection",
        rva: rva::FN_REFUND_SELECTION,
        prologue: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81, 0xEC, 0xD8,
            0x00, 0x00, 0x00,
        ],
    },
    HookSpec {
        name: "world_to_screen",
        rva: rva::FN_WORLD_TO_SCREEN,
        prologue: &[0x56, 0x57, 0x48, 0x81, 0xEC, 0xE8, 0x00, 0x00, 0x00, 0x44, 0x0F, 0x29, 0x8C, 0x24, 0xD0],
    },
    // Each player in their own colour (hooks::players_view; bytes read from the v0.45.1 exe on
    // 2026-12-06).
    HookSpec {
        name: "coop_ping_send",
        rva: rva::FN_COOP_PING_SEND,
        prologue: &[0x41, 0x57, 0x41, 0x56, 0x41, 0x54, 0x56, 0x57, 0x53, 0x48, 0x81, 0xEC, 0xB8, 0x00, 0x00, 0x00],
    },
    HookSpec {
        name: "stats_panel_draw",
        rva: rva::FN_STATS_PANEL_DRAW,
        prologue: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81, 0xEC, 0xE8,
            0x0C, 0x00, 0x00,
        ],
    },
    HookSpec {
        name: "building_style",
        rva: rva::FN_BUILDING_STYLE,
        prologue: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81, 0xEC, 0xA8,
            0x01, 0x00, 0x00,
        ],
    },
    HookSpec {
        name: "building_color",
        rva: rva::FN_BUILDING_COLOR,
        prologue: &[0x56, 0x57, 0x55, 0x53, 0x48, 0x8B, 0x05, 0x4D, 0xFA, 0x4F, 0x00, 0x8B, 0x1C, 0x88],
    },
    HookSpec {
        name: "main_menu",
        rva: rva::FN_MAIN_MENU,
        prologue: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81, 0xEC, 0x98,
            0x04, 0x00, 0x00,
        ],
    },
    // ---- Co-op saves (v0.1.3): hooked, then called-only functions whose behaviour the hooks rely on.
    HookSpec {
        name: "progress_save",
        rva: rva::FN_PROGRESS_SAVE,
        prologue: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81, 0xEC, 0xB8,
            0x02, 0x00, 0x00,
        ],
    },
    HookSpec {
        name: "coop_snapshot",
        rva: rva::FN_COOP_SNAPSHOT,
        prologue: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81, 0xEC, 0xC8,
            0x00, 0x00, 0x00,
        ],
    },
    HookSpec {
        name: "board_resume",
        rva: rva::FN_BOARD_RESUME,
        prologue: &[
            0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x50, 0x0F, 0x29, 0x7C, 0x24, 0x40, 0x0F, 0x29, 0x74, 0x24,
            0x30, 0x48, 0x89, 0xCE,
        ],
    },
    HookSpec {
        name: "campaign_start",
        rva: rva::FN_CAMPAIGN_START,
        prologue: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81, 0xEC, 0xC8,
            0x0C, 0x00, 0x00,
        ],
    },
    HookSpec {
        name: "resume_record (called only)",
        rva: rva::FN_RESUME_RECORD,
        prologue: &[
            0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x81, 0xEC, 0x78, 0x02, 0x00, 0x00, 0x0F, 0x29, 0xBC, 0x24,
            0x60, 0x02, 0x00, 0x00,
        ],
    },
    HookSpec {
        name: "stage_start_save (called only)",
        rva: rva::FN_STAGE_START_SAVE,
        prologue: &[
            0x56, 0x57, 0x53, 0x48, 0x81, 0xEC, 0x50, 0x02, 0x00, 0x00, 0x80, 0x3D, 0x67, 0x86, 0x4C, 0x00,
            0x00, 0x74, 0x0B,
        ],
    },
    HookSpec {
        name: "coop_restore (called only)",
        rva: rva::FN_COOP_RESTORE,
        prologue: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81, 0xEC, 0x28,
            0x01, 0x00, 0x00,
        ],
    },
    HookSpec {
        name: "stage_advance (called only)",
        rva: rva::FN_STAGE_ADVANCE,
        prologue: &[
            0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x30, 0x48, 0x89, 0xCE, 0x80, 0x3D, 0x17, 0x86, 0x3D, 0x00,
            0x00, 0x74, 0x10,
        ],
    },
    HookSpec {
        name: "progress_load",
        rva: rva::FN_PROGRESS_LOAD,
        prologue: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81, 0xEC, 0x68,
            0x02, 0x00, 0x00,
        ],
    },
];

/// The first bytes of the fill-rect function (`rva::RET_CURSOR_RING_ROW`), v0.45.1.
pub const FILL_RECT_PROLOGUE: &[u8] = &[0x56, 0x48, 0x83, 0xEC, 0x70, 0x44, 0x0F, 0x29, 0x4C, 0x24, 0x60, 0x44, 0x0F, 0x29, 0x44];

/// The absolute target of the `call rel32` that returns to `ret_rva` (None when no E8 call ends
/// there).
pub unsafe fn call_target(ret_rva: usize) -> Option<usize> {
    let p = unsafe { ptr_at::<u8>(ret_rva - 5) };
    if unsafe { *p } != 0xE8 {
        return None;
    }
    let rel = unsafe { std::ptr::read_unaligned(p.add(1) as *const i32) };
    Some((base() + ret_rva).wrapping_add_signed(rel as isize))
}

/// The fill-rect function, found through vanilla's cursor-ring call and checked against its
/// first bytes (None, logged once, when it does not match: other players' cursors are then not
/// drawn; nothing else depends on it).
pub fn fill_rect_addr() -> Option<usize> {
    static ADDR: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
    *ADDR.get_or_init(|| {
        let found = unsafe { call_target(rva::RET_CURSOR_RING_ROW) }.filter(|&a| {
            let head = unsafe { std::slice::from_raw_parts(a as *const u8, FILL_RECT_PROLOGUE.len()) };
            head == FILL_RECT_PROLOGUE
        });
        match found {
            Some(a) => crate::mod_log!("Fill-rect found at RVA 0x{:x} (through the cursor-ring call).", a - base()),
            None => crate::mod_log!("WARN: fill-rect not found at the cursor-ring call; other players' cursors are not drawn."),
        }
        found
    })
}

/// Read the live inputs of the battle-start charge formula (all equal on every machine).
pub unsafe fn read_charge_inputs() -> crate::charges::ChargeInputs {
    use crate::charges::{ChargeInputs, KIND_ENTRIES, LOADOUT_SLOTS};
    unsafe {
        let mut kind_table = [0u64; KIND_ENTRIES];
        std::ptr::copy_nonoverlapping(ptr_at::<u64>(rva::CHG_KIND_TABLE), kind_table.as_mut_ptr(), KIND_ENTRIES);
        let mut item_table = [0u64; LOADOUT_SLOTS];
        std::ptr::copy_nonoverlapping(ptr_at::<u64>(rva::CHG_ITEM_TABLE), item_table.as_mut_ptr(), LOADOUT_SLOTS);
        let mut kind_of_item = [0u8; 0x12];
        std::ptr::copy_nonoverlapping(ptr_at::<u8>(rva::CHG_KIND_OF_ITEM), kind_of_item.as_mut_ptr(), 0x12);
        let mut item_flat_flag = [0f32; LOADOUT_SLOTS];
        let mut item_mult = [0i64; LOADOUT_SLOTS];
        for i in 0..LOADOUT_SLOTS {
            let item = item_table[i] as u8 as usize;
            item_flat_flag[i] = *ptr_at::<f32>(rva::CHG_ITEM_FLAT + item * 4);
            item_mult[i] = *ptr_at::<i64>(rva::CHG_ITEM_MULT + item * 8);
        }
        ChargeInputs {
            infinite: *ptr_at::<u8>(rva::CHG_INFINITE) != 0,
            mult_a: *ptr_at::<i64>(rva::CHG_MULT_A),
            kind_table,
            item_table,
            kind_of_item,
            item_flat_flag,
            item_mult,
            flat_charge: *ptr_at::<f32>(rva::CHG_FLAT),
        }
    }
}

pub unsafe fn verify_prologue(spec: &HookSpec) -> bool {
    let ptr = unsafe { ptr_at::<u8>(spec.rva) };
    let actual = unsafe { std::slice::from_raw_parts(ptr, spec.prologue.len()) };
    actual == spec.prologue
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_fields_sit_at_their_measured_offsets() {
        for &(name, field, off) in PROGRESS_FIELD_OFFSETS {
            assert_eq!(field.checked_sub(rva::PROGRESS), Some(off), "{name}");
        }
        // Every hooked save function has a prologue check, and no RVA is listed twice.
        for f in [rva::FN_PROGRESS_SAVE, rva::FN_COOP_SNAPSHOT, rva::FN_BOARD_RESUME, rva::FN_CAMPAIGN_START, rva::FN_PROGRESS_LOAD] {
            assert_eq!(HOOK_SPECS.iter().filter(|s| s.rva == f).count(), 1, "{f:#x}");
        }
        let mut rvas: Vec<usize> = HOOK_SPECS.iter().map(|s| s.rva).collect();
        rvas.sort_unstable();
        let n = rvas.len();
        rvas.dedup();
        assert_eq!(rvas.len(), n, "a HookSpec RVA is listed twice");
    }
}
