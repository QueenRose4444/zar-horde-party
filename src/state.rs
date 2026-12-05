use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

use crate::config::{ModConfig, MAX_SUPPORTED_PLAYERS};
use crate::game::PlayerStockSnapshot;
use crate::protocol::RosterEntry;

#[derive(Debug, Clone)]
pub struct PeerSlot {
    pub player_id: u8,
    pub active: bool,
    pub is_modded: bool,
    pub name: String,
    pub steam_id: u64,
    pub tcp_socket: usize,
    pub tcp_recv_buf: Vec<u8>,
    pub tcp_send_buf: Vec<u8>,
    pub ready: bool,
    pub sealed_tick: i64,
    pub expected_seq: i32,
    pub menu_paused: bool,
    pub menu_unpaused_tick: i64,
    pub last_plan_ack: i32,
    pub cursor_active: bool,
    pub cursor_x: f32,
    pub cursor_y: f32,
    pub stock: PlayerStockSnapshot,
    pub sent_initial_sync: bool,
    /// True if this peer connected while a battle was already running; excluded from current battle lockstep
    /// until the next battle/retry starts so mid-battle joins never stall active players.
    pub joined_mid_battle: bool,
}

impl PeerSlot {
    pub fn empty(player_id: u8) -> Self {
        Self {
            player_id,
            active: false,
            is_modded: false,
            name: String::new(),
            steam_id: 0,
            tcp_socket: 0,
            tcp_recv_buf: Vec::new(),
            tcp_send_buf: Vec::new(),
            ready: false,
            sealed_tick: -1,
            expected_seq: 0,
            menu_paused: false,
            menu_unpaused_tick: -1,
            last_plan_ack: 0,
            cursor_active: false,
            cursor_x: 0.0,
            cursor_y: 0.0,
            stock: PlayerStockSnapshot::default(),
            sent_initial_sync: false,
            joined_mid_battle: false,
        }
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

    /// Map of `(tick, player_id) -> state_hash` for multi-player desync verification.
    pub remote_hashes: HashMap<(i64, u8), u64>,

    /// Persistent UTF-8 buffer for formatted HUD roster string (`Ryla, Alex (3P)`),
    /// paired with saved original `peer_name` Odin slice so `coop_leave` frees Odin's own memory cleanly.
    pub roster_display_buf: Vec<u8>,
    pub saved_vanilla_peer_name: Option<(usize, isize)>,
}

impl ModState {
    pub fn new(config: ModConfig, game_dir: PathBuf) -> Self {
        let peers = std::array::from_fn(|i| PeerSlot::empty(i as u8));
        let config_mtime = std::fs::metadata(game_dir.join("zar_moreplayers.ini"))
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
            remote_hashes: HashMap::new(),
            roster_display_buf: Vec::new(),
            saved_vanilla_peer_name: None,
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
        self.remote_hashes.clear();
    }

    pub fn reset_battle(&mut self) {
        for p in &mut self.peers {
            p.sealed_tick = -1;
            p.expected_seq = 0;
            p.menu_paused = false;
            p.menu_unpaused_tick = -1;
            p.joined_mid_battle = false;
        }
        self.active_swapped_player = None;
        self.in_tick_cooldowns_swap = false;
        self.remote_hashes.clear();
    }

    /// Total active player count (including local player), at least 2 when in active co-op.
    pub fn active_player_count(&self) -> usize {
        let count = self.peers.iter().filter(|p| p.active).count();
        count.max(2)
    }

    /// Find existing slot by SteamID, or allocate the lowest free guest slot `1..max_players`.
    pub fn find_or_alloc_steam_guest(&mut self, steam_id: u64) -> Option<(u8, bool)> {
        let limit = self.session_config.max_players.min(MAX_SUPPORTED_PLAYERS);
        for i in 1..limit {
            if self.peers[i].active && self.peers[i].steam_id == steam_id {
                return Some((i as u8, false));
            }
        }
        for i in 1..limit {
            if !self.peers[i].active {
                self.peers[i] = PeerSlot::empty(i as u8);
                self.peers[i].active = true;
                self.peers[i].steam_id = steam_id;
                return Some((i as u8, true));
            }
        }
        None
    }

    /// Allocate the lowest free guest slot `1..max_players` for a newly accepted TCP socket.
    pub fn alloc_tcp_guest(&mut self, sock: usize) -> Option<u8> {
        let limit = self.session_config.max_players.min(MAX_SUPPORTED_PLAYERS);
        for i in 1..limit {
            if !self.peers[i].active {
                self.peers[i] = PeerSlot::empty(i as u8);
                self.peers[i].active = true;
                self.peers[i].tcp_socket = sock;
                return Some(i as u8);
            }
        }
        None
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

    /// Minimum `sealed_tick` across all active *remote* peers participating in the current battle.
    pub fn min_remote_sealed_tick(&self) -> i64 {
        let mut min_t = i64::MAX;
        let mut any = false;
        for p in &self.peers {
            if p.active && !p.joined_mid_battle && p.player_id != self.my_player_id {
                any = true;
                if p.sealed_tick < min_t {
                    min_t = p.sealed_tick;
                }
            }
        }
        if any { min_t } else { -1 }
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
