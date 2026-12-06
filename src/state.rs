use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

use crate::config::{ModConfig, MAX_SUPPORTED_PLAYERS};
use crate::game::{PlayerStockSnapshot, LOADOUT_BYTES};
use crate::hashbook::HashBook;
use crate::plan::{OwnerBook, PlannerSlot, SaleBase, Transfer};
use crate::protocol::{BattleTable, RosterEntry};
use std::collections::VecDeque;

/// Host: the vanilla partner-slot values and owned list just before the host's own planning tick
/// (`sub_1403a5930`); whatever that tick adds to gift/rgift/reprice is given to the right guest.
#[derive(Debug, Clone)]
pub struct HostTickSnap {
    pub gift: f32,
    pub rgift: f32,
    pub reprice: f32,
    pub owned: Vec<String>,
}

/// Host: one guest's edit batch handed to vanilla. It stays open until vanilla's edit queue is
/// empty again: the coop tick can return before its edit branch while the host's UI is busy
/// (0x1403992f5..0x14039931c), and then nothing of the batch was processed yet (review finding 1).
#[derive(Debug, Clone)]
pub struct PlanBatch {
    pub sender: u8,
    /// The owned list the batch's changes are measured from (moved past the host's own planning
    /// tick when that runs first, review finding 4).
    pub before: Vec<String>,
    /// Lines the edits fed to vanilla add and remove. Vanilla's board holds them before its edit
    /// branch runs, so a host planning tick in between sees them; they are not the host's change.
    pub adds: Vec<String>,
    pub removes: Vec<String>,
    /// Money moves, applied for the edits vanilla accepts.
    pub transfers: Vec<Transfer>,
    /// Edits the host refused itself (never fed to vanilla).
    pub mod_refused: Vec<u32>,
    /// The sender's balance before each edit (seq order) and after the last one.
    pub edit_bases: Vec<(u32, SaleBase)>,
    pub last: SaleBase,
    /// Coop ticks it has waited for vanilla (for the log).
    pub waited: u32,
}

#[derive(Debug, Clone)]
pub struct PeerSlot {
    pub player_id: u8,
    /// Connected (network-level). A player who left mid-battle is inactive but may still be a
    /// battle member until the battle ends (see `left_final`).
    pub active: bool,
    /// Host: this guest sent a MOD_HELLO with our protocol version (or legacy envelopes), so it may
    /// get mod messages and relayed (wrapped) messages. Never send either to a peer without it.
    pub is_modded: bool,
    /// Host: this guest gets the host's own vanilla messages (unwrapped). True for the guest vanilla
    /// itself talks to from link-up, and for every other guest once it is onboarded.
    pub gets_vanilla: bool,
    /// Host: this guest's vanilla Hello was handled.
    pub hello_seen: bool,
    /// Last time anything arrived from this player (GetTickCount64 ms; 0 = never).
    pub last_rx_ms: u64,
    /// Host: a send to this guest failed or its send buffer overflowed: drop it on the next poll.
    pub send_failed: bool,
    pub name: String,
    pub steam_id: u64,
    pub tcp_socket: usize,
    pub tcp_recv_buf: Vec<u8>,
    pub tcp_send_buf: Vec<u8>,
    pub ready: bool,
    pub sealed_tick: i64,
    /// Latest "current tick" this player reported in a SEAL (bytes 9..17), for the speed governor.
    pub them_at: i64,
    pub expected_seq: i32,
    pub menu_paused: bool,
    pub menu_unpaused_tick: i64,
    pub last_plan_ack: i32,
    pub cursor_active: bool,
    pub cursor_x: f32,
    pub cursor_y: f32,
    /// Battle stock (loadout + cooldowns) of a *remote* player; set only from the battle table at
    /// battle start, then changed only by that player's own commands and cooldown ticks.
    pub stock: PlayerStockSnapshot,
    /// Latest planning loadout announced by this player (PLAYER_LOADOUT, sent before every READY).
    pub loadout: [u8; LOADOUT_BYTES],
    pub loadout_known: bool,
    pub sent_initial_sync: bool,
    /// In the current battle's lockstep (listed in the battle table). Players who join during a
    /// battle are spectators until the next battle on every machine.
    pub battle_member: bool,
    /// Set when a battle member left mid-battle: the last tick they sealed. Their slot keeps its
    /// stock and stays in the lockstep minimum until every machine has their seals up to this tick.
    pub left_final: Option<i64>,
}

impl PeerSlot {
    pub fn empty(player_id: u8) -> Self {
        Self {
            player_id,
            active: false,
            is_modded: false,
            gets_vanilla: false,
            hello_seen: false,
            last_rx_ms: 0,
            send_failed: false,
            name: String::new(),
            steam_id: 0,
            tcp_socket: 0,
            tcp_recv_buf: Vec::new(),
            tcp_send_buf: Vec::new(),
            ready: false,
            sealed_tick: -1,
            them_at: -1,
            expected_seq: 0,
            menu_paused: false,
            menu_unpaused_tick: -1,
            last_plan_ack: 0,
            cursor_active: false,
            cursor_x: 0.0,
            cursor_y: 0.0,
            stock: PlayerStockSnapshot::default(),
            loadout: [0u8; LOADOUT_BYTES],
            loadout_known: false,
            sent_initial_sync: false,
            battle_member: false,
            left_final: None,
        }
    }

    /// A member who left mid-battle and whose final seals have all arrived: no longer limits anyone.
    pub fn finished_leaving(&self) -> bool {
        matches!(self.left_final, Some(f) if self.sealed_tick >= f)
    }

    /// Kept only so the current battle stays deterministic; must not be reused for a new player.
    pub fn is_battle_ghost(&self) -> bool {
        !self.active && self.battle_member && self.left_final.is_some()
    }
}

pub struct ModState {
    /// Local user config loaded from `zar_moreplayers.ini`.
    pub local_config: ModConfig,
    /// Active session config (on Host == local_config; on Guest synced from Host via AssignSlot).
    pub session_config: ModConfig,
    /// Game directory + last modified time for live `zar_moreplayers.ini` hot-reload.
    pub game_dir: PathBuf,
    pub config_mtime: Option<SystemTime>,
    pub last_config_poll_ms: u64,

    /// Assigned player ID (`0` on Host, `1..N-1` on Guest).
    pub my_player_id: u8,
    /// Sender ID of the message currently being dispatched inside `coop_handle_msg`.
    pub current_msg_sender: u8,

    /// All player slots `0..MAX_SUPPORTED_PLAYERS`.
    /// On Host: slot 0 is local Host, slots 1..N-1 are connected Guests.
    /// On Guest: slot 0 is Host, other slots reflect RosterUpdate + battle stocks.
    pub peers: [PeerSlot; MAX_SUPPORTED_PLAYERS],

    /// On Host in TCP mode: listening socket kept open after first guest joins so guests 2..N-1 can join!
    pub host_tcp_listen_socket: usize,

    /// Last `Hello` (`0x01`), `Where` (`0x10`), `Rules` (`0x11`), and `Plan` (`0x0d`) packets sent by Host,
    /// cached so late-joining guests (Player 3, Player 4) immediately receive Host's handshake, stage, rules, and board!
    pub cached_hello: Option<Vec<u8>>,
    pub cached_where: Option<Vec<u8>>,
    pub cached_rules: Option<Vec<u8>>,
    pub cached_plan: Option<Vec<u8>>,

    /// Queue of `(sender_id, raw_vanilla_payload)` waiting to be fed into `coop_handle_msg` on the main thread.
    pub pending_dispatch: Vec<(u8, Vec<u8>)>,

    /// Target filter when `link_send` is called (None = broadcast to all active guests; Some(pid) = single peer).
    pub send_target_override: Option<u8>,

    /// Per-player battle stock swap tracking inside `swap_partner_stock`.
    pub active_swapped_player: Option<u8>,
    pub in_tick_cooldowns_swap: bool,

    /// Battle table received (guest) or built (host) for the next battle start; consumed at the start.
    pub pending_table: Option<BattleTable>,
    /// Host: serial of the last battle table sent.
    pub battle_seq: u32,
    /// True from the battle-start stock setup until vanilla's lockstep reset in the same start path.
    pub battle_start_in_progress: bool,
    /// True while a battle set up from a table (or the fallback) is running on this machine.
    pub battle_active: bool,
    /// Remote player whose hashes are also fed to vanilla's single-partner checker.
    pub hash_primary: Option<u8>,
    /// Per-tick hash cross-check against every remote battle member.
    pub hash_book: HashBook,
    /// Players already reported as desynced this battle (bit per player id).
    pub desync_reported: u8,
    /// Host: roster changed inside a game hook; broadcast it on the next network poll.
    pub roster_dirty: bool,

    /// Persistent UTF-8 buffer for formatted HUD roster string (`Ryla, Alex (3P)`),
    /// paired with saved original `peer_name` Odin slice so `coop_leave` frees Odin's own memory cleanly.
    pub roster_display_buf: Vec<u8>,
    pub saved_vanilla_peer_name: Option<(usize, isize)>,

    // ---- Per-player planning (host side, T2-02..T2-05, T2-11, T2-16) ----
    /// Each guest's copy of vanilla's single "partner" planning slots.
    pub planners: [PlannerSlot; MAX_SUPPORTED_PLAYERS],
    /// Guest edits (PLAN_EDIT payloads) held back so vanilla processes one sender's batch per tick.
    pub plan_edits: VecDeque<(u8, Vec<u8>)>,
    /// Guest whose values are in vanilla's partner slots right now.
    pub plan_resident: Option<u8>,
    /// The guest batch vanilla is processing (see `PlanBatch`).
    pub plan_batch: Option<PlanBatch>,
    /// A battle start was put off while guest edits were pending; try again when they are done.
    pub start_deferred: bool,
    /// Host: each guest's (and `ORPHAN`'s / unknown builders') unit value at the last reprice
    /// check, and the per-builder split of the last reprice vanilla charged (review finding 6).
    pub reprice_base: Vec<(u8, f32)>,
    pub reprice_split: Option<Vec<(u8, f32)>>,
    /// Who built each guest-side board line.
    pub owners: OwnerBook,
    /// Set while the host's own planning tick runs (see `HostTickSnap`).
    pub host_tick_snap: Option<HostTickSnap>,

    // ---- Money scaling across player-count changes (T2-09, T2-10), every machine ----
    /// Player count the current stage money was granted for (None = take the next tick's count).
    pub money_n: Option<usize>,
    /// Player count of the last stage cash vanilla worked out (`detour_stage_cash`), until the
    /// next rescale check decides whether the money is that cash (review finding 12, see
    /// `planning::money_rescale_tick`).
    pub stage_cash_n: Option<usize>,
    /// (grant share, carry share) of the last co-op money calculation. Kept across `reset_session`:
    /// vanilla removes the old co-op share after leaving co-op (T2-10).
    pub last_coop_shares: Option<(f32, f32)>,
    /// Log-once flags.
    pub logged_share_skip: bool,

    /// Guest: what the host's MOD_HELLO said (None = none seen yet; Some(false) = other version).
    pub host_modded: Option<bool>,
    /// Host (Steam): guests that left or were dropped but may still be listed in the lobby for a
    /// while. They are not re-added until they have left the lobby (T4-5/T4-6).
    pub departed_sids: Vec<u64>,
}

/// The session is plain vanilla 2-player co-op with an unmodded (or other-version) game: every hook
/// passes straight through to the game. Set when that game's Hello arrives, cleared on leave.
static VANILLA_SESSION: AtomicBool = AtomicBool::new(false);

pub fn vanilla_session() -> bool {
    VANILLA_SESSION.load(Ordering::Relaxed)
}

pub fn set_vanilla_session(on: bool) {
    VANILLA_SESSION.store(on, Ordering::SeqCst);
}

impl ModState {
    pub fn new(config: ModConfig, game_dir: PathBuf) -> Self {
        let peers = std::array::from_fn(|i| PeerSlot::empty(i as u8));
        let config_mtime = std::fs::metadata(crate::paths::config_path(&game_dir))
            .and_then(|m| m.modified())
            .ok();
        Self {
            session_config: config.clone(),
            local_config: config,
            game_dir,
            config_mtime,
            last_config_poll_ms: 0,
            my_player_id: 0,
            current_msg_sender: 1,
            peers,
            host_tcp_listen_socket: 0,
            cached_hello: None,
            cached_where: None,
            cached_rules: None,
            cached_plan: None,
            pending_dispatch: Vec::new(),
            send_target_override: None,
            active_swapped_player: None,
            in_tick_cooldowns_swap: false,
            pending_table: None,
            battle_seq: 0,
            battle_start_in_progress: false,
            battle_active: false,
            hash_primary: None,
            hash_book: HashBook::default(),
            desync_reported: 0,
            roster_dirty: false,
            roster_display_buf: Vec::new(),
            saved_vanilla_peer_name: None,
            planners: std::array::from_fn(|_| PlannerSlot::default()),
            plan_edits: VecDeque::new(),
            plan_resident: None,
            plan_batch: None,
            start_deferred: false,
            reprice_base: Vec::new(),
            reprice_split: None,
            owners: OwnerBook::default(),
            host_tick_snap: None,
            money_n: None,
            stage_cash_n: None,
            last_coop_shares: None,
            logged_share_skip: false,
            host_modded: None,
            departed_sids: Vec::new(),
        }
    }

    pub fn reset_session(&mut self) {
        self.session_config = self.local_config.clone();
        self.my_player_id = 0;
        self.current_msg_sender = 1;
        for i in 0..MAX_SUPPORTED_PLAYERS {
            self.peers[i] = PeerSlot::empty(i as u8);
        }
        self.host_tcp_listen_socket = 0;
        self.cached_hello = None;
        self.cached_where = None;
        self.cached_rules = None;
        self.cached_plan = None;
        self.pending_dispatch.clear();
        self.send_target_override = None;
        self.active_swapped_player = None;
        self.in_tick_cooldowns_swap = false;
        self.pending_table = None;
        self.battle_start_in_progress = false;
        self.battle_active = false;
        self.hash_primary = None;
        self.hash_book.clear();
        self.desync_reported = 0;
        self.roster_dirty = false;
        self.reset_planning();
        self.money_n = None;
        self.stage_cash_n = None;
        self.host_modded = None;
        self.departed_sids.clear();
        // The roster label belongs to the session that ended: a later session (vanilla 2P too)
        // must show vanilla's own peer name (T4-7b). coop_leave restored vanilla's pointer first.
        self.roster_display_buf = Vec::new();
        self.saved_vanilla_peer_name = None;
        set_vanilla_session(false);
    }

    /// Forget every guest's planning state (session end).
    pub fn reset_planning(&mut self) {
        for p in &mut self.planners {
            *p = PlannerSlot::default();
        }
        self.plan_edits.clear();
        self.plan_resident = None;
        self.plan_batch = None;
        self.start_deferred = false;
        self.reprice_base.clear();
        self.reprice_split = None;
        self.owners.clear();
        self.host_tick_snap = None;
        self.logged_share_skip = false;
    }

    /// Vanilla's stage reset (`sub_140398670`) cleared its partner slots and edit queue: do the same
    /// for every guest's copy. Ownership is kept (a retry restores the same board) and pruned later.
    pub fn stage_reset_planning(&mut self) {
        for p in &mut self.planners {
            p.stage_reset();
        }
        self.plan_edits.clear();
        // Vanilla emptied its edit queue: a batch still open there is gone (its money moves too).
        self.plan_batch = None;
        self.start_deferred = false;
        self.reprice_base.clear();
        self.reprice_split = None;
        // `money_n` stays: a retry puts back the battle's starting money, which vanilla's delta
        // path kept in step with every rescale (planning::money_rescale_tick).
        self.logged_share_skip = false;
    }

    /// A guest's planning state goes away with them: their queued edits are dropped and their builds
    /// stay on the board as nobody's (`ORPHAN`).
    pub fn forget_planner(&mut self, pid: u8) {
        let idx = pid as usize;
        if idx == 0 || idx >= MAX_SUPPORTED_PLAYERS {
            return;
        }
        self.planners[idx] = PlannerSlot::default();
        self.plan_edits.retain(|(s, _)| *s != pid);
        self.owners.orphan_player(pid);
        if self.plan_resident == Some(pid) {
            // Its live values are discarded; the next guest made resident overwrites them.
            self.plan_resident = None;
        }
        // The guests left may all be ready now (or one who was not is gone): the coop tick asks
        // vanilla's battle start again (review finding 10).
        self.start_deferred = true;
    }

    /// Active guests (not the host), in player-id order.
    pub fn active_guests(&self) -> Vec<u8> {
        self.peers[1..].iter().filter(|p| p.active).map(|p| p.player_id).collect()
    }

    /// Mirror of vanilla's lockstep reset (`sub_1400685e0`), run on every machine right after it.
    ///
    /// `starting` = the reset inside the battle-start path (after the battle table was applied):
    /// keep the new battle membership. Otherwise (battle end, leave): the battle is over, so drop
    /// membership and any slots kept only for a player who left mid-battle.
    pub fn reset_battle(&mut self, starting: bool) {
        for p in &mut self.peers {
            p.sealed_tick = -1;
            p.them_at = -1;
            p.expected_seq = 0;
            p.menu_paused = false;
            p.menu_unpaused_tick = -1;
            if !starting {
                if p.is_battle_ghost() {
                    let id = p.player_id;
                    *p = PeerSlot::empty(id);
                }
                p.battle_member = false;
                p.left_final = None;
            }
        }
        if !starting {
            self.battle_active = false;
            self.hash_primary = None;
        }
        self.active_swapped_player = None;
        self.in_tick_cooldowns_swap = false;
        self.hash_book.clear();
        self.desync_reported = 0;
    }

    /// Clear every READY flag (vanilla clears its own at battle start, stage reset and retry).
    /// Returns whether anything changed.
    pub fn clear_ready_all(&mut self) -> bool {
        let mut changed = false;
        for p in &mut self.peers {
            if p.ready {
                p.ready = false;
                changed = true;
            }
        }
        changed
    }

    /// Total active player count (including local player), at least 2 when in active co-op.
    pub fn active_player_count(&self) -> usize {
        let count = self.peers.iter().filter(|p| p.active).count();
        count.max(2)
    }

    /// Battle members in player-id order.
    pub fn battle_members(&self) -> Vec<u8> {
        self.peers.iter().filter(|p| p.battle_member).map(|p| p.player_id).collect()
    }

    /// Battle members other than this machine's player (`my_id` = `lockstep::local_player_id`) that
    /// still run cooldown ticks and commands.
    pub fn remote_members(&self, my_id: u8) -> ([u8; MAX_SUPPORTED_PLAYERS], usize) {
        let mut out = [0u8; MAX_SUPPORTED_PLAYERS];
        let mut n = 0;
        for p in &self.peers {
            if p.battle_member && p.player_id != my_id {
                out[n] = p.player_id;
                n += 1;
            }
        }
        (out, n)
    }

    /// Active guest slot of a Steam id (never allocates).
    pub fn find_steam_guest(&self, steam_id: u64) -> Option<u8> {
        if steam_id == 0 {
            return None;
        }
        self.peers[1..]
            .iter()
            .find(|p| p.active && p.steam_id == steam_id)
            .map(|p| p.player_id)
    }

    /// Find existing slot by SteamID, or allocate the lowest free guest slot `1..max_players`.
    /// A guest that left is not re-added while it is still listed in `departed_sids`.
    pub fn find_or_alloc_steam_guest(&mut self, steam_id: u64) -> Option<(u8, bool)> {
        if steam_id == 0 {
            return None;
        }
        if let Some(pid) = self.find_steam_guest(steam_id) {
            return Some((pid, false));
        }
        if self.departed_sids.contains(&steam_id) {
            return None;
        }
        let limit = self.session_config.max_players.min(MAX_SUPPORTED_PLAYERS);
        for i in 1..limit {
            if !self.peers[i].active && !self.peers[i].is_battle_ghost() {
                self.peers[i] = PeerSlot::empty(i as u8);
                self.peers[i].active = true;
                self.peers[i].steam_id = steam_id;
                self.forget_planner(i as u8);
                return Some((i as u8, true));
            }
        }
        None
    }

    /// Allocate the lowest free guest slot `1..max_players` for a newly accepted TCP socket.
    pub fn alloc_tcp_guest(&mut self, sock: usize) -> Option<u8> {
        let limit = self.session_config.max_players.min(MAX_SUPPORTED_PLAYERS);
        for i in 1..limit {
            if !self.peers[i].active && !self.peers[i].is_battle_ghost() {
                self.peers[i] = PeerSlot::empty(i as u8);
                self.peers[i].active = true;
                self.peers[i].tcp_socket = sock;
                self.forget_planner(i as u8);
                return Some(i as u8);
            }
        }
        None
    }

    /// A player left. During a battle a member's slot is kept (stock, seals) until the battle ends,
    /// so every machine treats the leave at the same lockstep point; otherwise the slot is emptied.
    /// `final_sealed` = the host's last seal tick from them (None = use what this machine has).
    /// Returns the final tick used when the slot was kept.
    pub fn mark_departed(&mut self, pid: u8, final_sealed: Option<i64>, in_battle: bool) -> Option<i64> {
        let idx = pid as usize;
        if idx >= MAX_SUPPORTED_PLAYERS {
            return None;
        }
        let keep = in_battle && self.battle_active && self.peers[idx].battle_member;
        self.forget_planner(pid);
        if !keep {
            self.peers[idx] = PeerSlot::empty(pid);
            return None;
        }
        let p = &mut self.peers[idx];
        let fin = final_sealed.unwrap_or(p.sealed_tick);
        p.left_final = Some(fin);
        p.active = false;
        p.ready = false;
        p.menu_paused = false;
        p.tcp_socket = 0;
        p.steam_id = 0;
        p.tcp_recv_buf.clear();
        p.tcp_send_buf.clear();
        p.cursor_active = false;
        Some(fin)
    }

    /// Build roster list for `ROSTER_UPDATE`.
    pub fn build_roster(&self) -> Vec<RosterEntry> {
        self.peers
            .iter()
            .filter(|p| p.active)
            .map(|p| RosterEntry {
                player_id: p.player_id,
                ready: p.ready,
                name: if p.name.is_empty() {
                    if p.player_id == 0 {
                        "Host".to_string()
                    } else {
                        format!("Player {}", p.player_id + 1)
                    }
                } else {
                    p.name.clone()
                },
            })
            .collect()
    }

    /// Minimum `sealed_tick` across the remote battle members that still limit this machine.
    /// `None` = nobody limits it (every other member left and all their seals arrived).
    pub fn min_remote_sealed_tick(&self, my_id: u8) -> Option<i64> {
        self.peers
            .iter()
            .filter(|p| p.battle_member && p.player_id != my_id && !p.finished_leaving())
            .map(|p| p.sealed_tick)
            .min()
    }

    /// Slowest remote member's reported current tick (for vanilla's catch-up speed, `sub_140427b80`).
    pub fn min_remote_them_at(&self, my_id: u8) -> Option<i64> {
        self.peers
            .iter()
            .filter(|p| p.battle_member && p.player_id != my_id && p.left_final.is_none())
            .map(|p| p.them_at)
            .min()
    }

    /// Check if ALL active guests (slots `1..N-1`) are ready.
    pub fn all_guests_ready(&self) -> bool {
        let mut any = false;
        for p in &self.peers[1..] {
            if p.active {
                any = true;
                if !p.ready {
                    return false;
                }
            }
        }
        any
    }
}

static STATE: OnceLock<Mutex<ModState>> = OnceLock::new();

pub fn init(config: ModConfig, game_dir: PathBuf) {
    let _ = STATE.get_or_init(|| Mutex::new(ModState::new(config, game_dir)));
}

pub fn lock() -> std::sync::MutexGuard<'static, ModState> {
    STATE
        .get()
        .expect("ModState not initialized")
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(my_id: u8, members: &[u8]) -> ModState {
        let mut st = ModState::new(ModConfig::default(), PathBuf::from("."));
        st.my_player_id = my_id;
        st.battle_active = true;
        for &m in members {
            st.peers[m as usize].active = true;
            st.peers[m as usize].battle_member = true;
        }
        st
    }

    #[test]
    fn min_sealed_over_members_only() {
        let mut st = state(1, &[0, 1, 2]);
        st.peers[0].sealed_tick = 40;
        st.peers[1].sealed_tick = 5; // local, ignored
        st.peers[2].sealed_tick = 30;
        st.peers[3].active = true; // joined mid-battle: spectator, ignored
        st.peers[3].sealed_tick = -1;
        assert_eq!(st.min_remote_sealed_tick(st.my_player_id), Some(30));
    }

    #[test]
    fn leaver_limits_until_final_seal_then_drops_out() {
        let mut st = state(0, &[0, 1, 2]);
        st.peers[1].sealed_tick = 50;
        st.peers[2].sealed_tick = 20;
        assert_eq!(st.mark_departed(2, Some(26), true), Some(26));
        assert!(!st.peers[2].active && st.peers[2].battle_member);
        assert_eq!(st.min_remote_sealed_tick(st.my_player_id), Some(20)); // still waiting for seals up to 26
        st.peers[2].sealed_tick = 26;
        assert_eq!(st.min_remote_sealed_tick(st.my_player_id), Some(50));
        assert_eq!(st.alloc_tcp_guest(99), Some(3)); // the kept slot is not reused mid-battle
        st.reset_battle(false); // battle end
        assert!(!st.peers[2].battle_member && st.peers[2].left_final.is_none());
        assert_eq!(st.alloc_tcp_guest(100), Some(2));
    }

    #[test]
    fn everyone_else_left_means_no_limit() {
        let mut st = state(0, &[0, 1]);
        st.peers[1].sealed_tick = 12;
        st.mark_departed(1, Some(12), true);
        assert_eq!(st.min_remote_sealed_tick(st.my_player_id), None);
    }

    #[test]
    fn leave_outside_battle_empties_slot() {
        let mut st = state(0, &[0, 1]);
        st.battle_active = false;
        assert_eq!(st.mark_departed(1, Some(3), false), None);
        assert!(!st.peers[1].battle_member);
    }

    #[test]
    fn departed_steam_guest_is_not_re_added() {
        let mut st = ModState::new(ModConfig::default(), PathBuf::from("."));
        assert_eq!(st.find_or_alloc_steam_guest(111), Some((1, true)));
        assert_eq!(st.find_or_alloc_steam_guest(222), Some((2, true)));
        assert_eq!(st.find_or_alloc_steam_guest(111), Some((1, false)));
        st.mark_departed(1, None, false);
        st.departed_sids.push(111);
        assert_eq!(st.find_steam_guest(111), None);
        assert_eq!(st.find_or_alloc_steam_guest(111), None); // late message / still in the lobby
        st.departed_sids.clear(); // left the lobby, then came back
        assert_eq!(st.find_or_alloc_steam_guest(111), Some((1, true)));
        assert_eq!(st.find_or_alloc_steam_guest(0), None);
    }

    #[test]
    fn reset_session_clears_roster_label_and_vanilla_mode() {
        let mut st = ModState::new(ModConfig::default(), PathBuf::from("."));
        st.roster_display_buf = b"A, B (3P)".to_vec();
        st.saved_vanilla_peer_name = Some((1, 2));
        st.host_modded = Some(true);
        set_vanilla_session(true);
        st.reset_session();
        assert!(st.roster_display_buf.is_empty() && st.saved_vanilla_peer_name.is_none());
        assert!(st.host_modded.is_none() && !vanilla_session());
    }

    #[test]
    fn start_reset_keeps_members_and_clears_counters() {
        let mut st = state(2, &[0, 1, 2]);
        st.peers[1].sealed_tick = 900;
        st.peers[1].expected_seq = 77;
        st.peers[1].ready = true;
        st.reset_battle(true);
        assert_eq!(st.peers[1].sealed_tick, -1);
        assert_eq!(st.peers[1].expected_seq, 0);
        assert!(st.peers[1].battle_member);
        assert!(st.clear_ready_all());
        assert!(!st.clear_ready_all());
    }
}
