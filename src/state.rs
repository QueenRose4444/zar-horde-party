use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

use crate::config::{ModConfig, MAX_SUPPORTED_PLAYERS};
use crate::game::{PlayerStockSnapshot, LOADOUT_BYTES};
use crate::hashbook::HashBook;
use crate::plan::{OwnerBook, ParkedRefundPending, PendingZoneConfirm, PlannerSlot, SaleBase, Transfer};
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
    /// Canonical `"p ..."` board lines from `LAST_BOARD` before the host tick (D-24).
    pub board: Vec<String>,
    /// Host's `LOCAL_MONEY` before the host tick (D-24).
    pub money: f32,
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
    /// When it was opened (GetTickCount64 ms), for the stuck-queue watchdog (review finding 11).
    pub opened_ms: u64,
    /// The sender left before the batch finished (review finding 4): its slot may already hold a
    /// newcomer, who must not get this batch's lines, refusals, balance or money moves.
    pub orphaned: bool,
    /// Host rescales applied to the sender's cash mirror while the batch was open. Vanilla sets
    /// the mirror from the batch's edits when it processes them (in the frame they were fed in),
    /// which drops these; `finish_batch` adds them back (review finding 2).
    pub cash_moved: f32,
    /// Edits handed to vanilla (0 = all refused by the host: vanilla never touched the mirror).
    pub fed: usize,
    /// Watchdog WARN lines written so far.
    pub warned: u64,
    /// B-DUP notices for the sender (its edits the host refused as exact copies), sent after the
    /// batch's Plan.
    pub notices: Vec<String>,
}

impl PlanBatch {
    pub fn new(sender: u8, before: Vec<String>, now_ms: u64) -> Self {
        Self {
            sender,
            before,
            adds: Vec::new(),
            removes: Vec::new(),
            transfers: Vec::new(),
            mod_refused: Vec::new(),
            edit_bases: Vec::new(),
            last: SaleBase::default(),
            waited: 0,
            opened_ms: now_ms,
            orphaned: false,
            cash_moved: 0.0,
            fed: 0,
            warned: 0,
            notices: Vec::new(),
        }
    }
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
    /// In the game as a player: on the host, a guest whose Hello was handled (onboarded or
    /// accepted as plain vanilla 2P); on a guest, everyone in the host's roster and itself. A
    /// connection that has not said Hello yet is not a player (review finding 7).
    pub joined: bool,
    /// Host: when this slot was taken (GetTickCount64 ms), for the Hello timeout.
    pub since_ms: u64,
    /// Last time anything arrived from this player (GetTickCount64 ms; 0 = never).
    pub last_rx_ms: u64,
    /// Host: a send to this guest failed or its send buffer overflowed: drop it on the next poll.
    pub send_failed: bool,
    /// Last WinSock error observed on a failed send (`0` = backlog limit or clean close).
    pub send_error: i32,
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
    /// The colour this player picked for itself (`PLAYER_COLORS`); None = not heard yet, shown in
    /// its slot's default colour. Cosmetic only.
    pub color: Option<crate::config::Rgb>,
    /// The colour this player shows as on every screen: the host's table, where a colour two
    /// players want goes to the one who joined first (`players::resolve_colors`). None = not
    /// resolved yet (then `color`, else the slot default). Never written back to `color`.
    pub shown: Option<crate::config::Rgb>,
    /// Battle stock (loadout + cooldowns) of a *remote* player; set only from the battle table at
    /// battle start, then changed only by that player's own commands and cooldown ticks.
    pub stock: PlayerStockSnapshot,
    /// Latest planning loadout announced by this player (PLAYER_LOADOUT, sent before every READY).
    pub loadout: [u8; LOADOUT_BYTES],
    pub loadout_known: bool,
    pub sent_initial_sync: bool,
    /// Host, Steam: AcceptSessionWithUser succeeded for this guest. On real Steam the guest's
    /// session request arrives after the lobby poll sees it, so the host keeps trying until this
    /// is set or the guest has spoken (B-RS1).
    pub steam_accepted: bool,
    /// In the current battle's lockstep (listed in the battle table). Players who join during a
    /// battle are spectators until the next battle on every machine.
    pub battle_member: bool,
    /// Set when a battle member left mid-battle: the last tick they sealed. Their slot keeps its
    /// stock and stays in the lockstep minimum until every machine has their seals up to this tick.
    pub left_final: Option<i64>,
    /// Host: the player ID this guest stated in its MOD_HELLO (direct TCP; over Steam the
    /// transport's `steam_id` is used instead and a stated one is ignored).
    pub player_key: Option<u128>,
    /// Host: this guest's last CASH_REPORT and when it came (GetTickCount64 ms): its own money,
    /// which the host otherwise knows only from its edits.
    pub cash_report: Option<(crate::protocol::CashReport, u64)>,
}

impl PeerSlot {
    pub fn empty(player_id: u8) -> Self {
        Self {
            player_id,
            active: false,
            is_modded: false,
            gets_vanilla: false,
            hello_seen: false,
            joined: false,
            since_ms: 0,
            last_rx_ms: 0,
            send_failed: false,
            send_error: 0,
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
            color: None,
            shown: None,
            stock: PlayerStockSnapshot::default(),
            loadout: [0u8; LOADOUT_BYTES],
            loadout_known: false,
            sent_initial_sync: false,
            steam_accepted: false,
            battle_member: false,
            left_final: None,
            player_key: None,
            cash_report: None,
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

/// Host (F4 / B1 / stage terms): a guest whose save-slot assignment is held until planning returns
/// (joined during battle/results) or until this stage's money terms exist (`wait_for_terms`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingSaveJoin {
    pub pid: u8,
    pub wait_for_terms: bool,
    /// `CAMPAIGN_STAGE` when the join was deferred (B1: if the stage advances before flush, wait
    /// until the guest loads the new stage and sends its `CASH_REPORT` for that stage).
    pub joined_stage: i64,
    /// True when held because the guest joined during battle/results (deferred delivery semantics);
    /// false when joined in planning and held only because stage money terms were not ready yet.
    pub from_battle_or_results: bool,
}

/// Host (Steam, T-73): once-only decision for a Steam peer with no active slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotlessSteamAction {
    /// Already active, already refused/departed, or invalid sid (`0`): drop silently.
    Ignore,
    /// Lobby is at `max_players`; newly recorded in `departed_sids` so refusal + log happen once.
    RefuseFull { occupied: usize, max_players: usize },
    /// Lobby is not full (stray peer outside lobby): log once, then drop silently.
    DropUnknownOnce,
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
    /// One player's name, put in `peer_name` while vanilla writes a text about that player only
    /// ("{name} is ready", "that belongs to {name}"; `ui::begin_name_override`).
    pub name_override_buf: Vec<u8>,
    pub name_override_active: bool,

    // ---- Each player as themselves (names, colours, cursors; cosmetic only) ----
    /// Guest: who built each guest-side board line (`players::line_hash` of the `p ...` text ->
    /// the builder of each copy of that line, oldest first, T-106), from the host's OWNER_MAP
    /// (`players::owner_map_from`).
    pub owner_map: std::collections::HashMap<u64, Vec<u8>>,
    /// Host: digest of the last OWNER_MAP sent, and when the book was last checked.
    pub owner_map_digest_sent: Option<u64>,
    pub owner_map_checked_ms: u64,
    /// Host: the colour table changed (a guest's colour arrived, a guest joined): send it out.
    pub colors_dirty: bool,
    /// Guest: the own colour pick last sent to the host (`None` = not sent yet, `Some(None)` =
    /// sent `auto` so colour follows the assigned save slot, `Some(Some(rgb))` = explicit pick).
    pub my_color_sent: Option<Option<crate::config::Rgb>>,
    /// Guest (B4): saved slot names synced from the host (`AWAY_NAMES`), for `"<Name> (away)"`.
    pub away_names: [String; MAX_SUPPORTED_PLAYERS],
    /// Host (B4): last `AWAY_NAMES` snapshot sent to modded guests.
    pub away_names_sent: Option<Vec<(u8, String)>>,
    /// Guest: the colour-clash note last told to the player (`my_colour_note`).
    pub colour_note_told: Option<String>,
    /// Guest: its own pick changed after the host's last colour table, so that table's `shown`
    /// may be for the old pick; no clash note until the next table (review T-49 finding 4).
    pub colour_pick_unconfirmed: bool,
    /// Host: a guest's cursor moved since the last CURSORS batch, and when that went out.
    pub cursors_changed: bool,
    pub cursor_batch_ms: u64,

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
    /// Host: each guest's (and `ORPHAN`'s / parked / unknown builders') unit value at the last
    /// reprice check, and the per-builder split of the last reprice vanilla charged (review finding 6, T-76).
    pub reprice_base: Vec<(u8, f32)>,
    pub reprice_split: Option<crate::plan::RepriceSplit>,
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
    /// Guest: the `money_n` last sent to the host as MONEY_FRAME (review finding 2).
    pub money_frame_sent: Option<usize>,
    /// Guest: Plans from the host its vanilla took since this session began (B-DUP; counted the
    /// way the host counts them, `PlannerSlot::plans_sent`; `planning::note_plan_stored`).
    pub plans_taken: u32,
    /// Guest: the last of those reported to the host as applied (PLAN_APPLIED,
    /// `planning::report_plan_applied`).
    pub plan_applied_sent: u32,
    /// The money is this stage's money for `money_n` players: a stage's cash was worked out since
    /// the game last left a stage. Rescales wait for it (T-32).
    pub money_live: bool,
    /// (grant share, carry share) of the last co-op money calculation. Kept across `reset_session`:
    /// vanilla removes the old co-op share after leaving co-op (T2-10).
    pub last_coop_shares: Option<(f32, f32)>,
    /// Log-once flags.
    pub logged_share_skip: bool,

    /// Guest: what the host's MOD_HELLO said (None = none seen yet; Some(false) = other version).
    pub host_modded: Option<bool>,
    /// Host (Steam): guests that left or were dropped but may still be listed in the lobby for a
    /// while. They are not re-added until they have left the lobby (T4-5/T4-6). Also holds peers
    /// refused for a full lobby (T-73) so they are refused and logged once until they leave.
    pub departed_sids: Vec<u64>,
    /// Host (Steam, T-73): `(sid, replied_on_rx)` for peers refused for a full lobby while still
    /// in the lobby, so if an early refusal sent at discovery arrived before the peer opened its
    /// session, its first incoming message gets one quiet resend (no second log line).
    pub refused_full_sids: Vec<(u64, bool)>,
    /// Host (Steam, T-73): unknown slotless peers already logged once while not full, so stray
    /// messages never spam the log.
    pub dropped_unknown_sids: Vec<u64>,

    /// Host: who holds which slot of the co-op save, and the slots of players who are away
    /// (`coop_save`). None until a continue loads one or the first save or join needs one.
    pub saves: Option<crate::coop_save::SaveSession>,
    /// Guest: the last CASH_REPORT sent to the host (so it is sent only on a change).
    pub cash_report_sent: Option<crate::protocol::CashReport>,
    /// Guest (B1): the `CAMPAIGN_STAGE` and timestamp (`GetTickCount64` ms) of the last
    /// `detour_stage_cash` call on this machine, so `guest_cash_report_tick` never reports a new
    /// stage before stage cash has been computed and settled.
    pub stage_cash_stage: Option<i64>,
    pub stage_cash_at_ms: u64,
    /// Host (F15): skip moving `restore_cash` on the single initial continue rescale tick (where
    /// `restore_cash` was already computed for `n_now`), then move it on every later rescale.
    pub skip_next_restore_move: bool,
    /// Host (F4): guests whose save-slot assignment / reclaim / unpark is held until planning
    /// returns (and, when `wait_for_terms` is true, until this stage's money terms are ready).
    pub pending_save_joins: Vec<PendingSaveJoin>,
    /// Host (D-24): refund added directly to `LOCAL_MONEY` when the host sold away players'
    /// build(s) outside `detour_local_tick`. Expires after a few host ticks, on the first board
    /// diff with no parked removal, on `!host_controls`/`!has_parked`, or on stage end.
    pub parked_refund_pending: Option<ParkedRefundPending>,
    /// Host (D-24, B3): armed when `FN_CONFIRM_DELETE_ZONES` opens the zone-refund confirm dialog
    /// for a selection containing an away player's zone.
    pub pending_zone_confirm: Option<PendingZoneConfirm>,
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
            name_override_buf: Vec::new(),
            name_override_active: false,
            owner_map: std::collections::HashMap::new(),
            owner_map_digest_sent: None,
            owner_map_checked_ms: 0,
            colors_dirty: false,
            my_color_sent: None,
            away_names: std::array::from_fn(|_| String::new()),
            away_names_sent: None,
            colour_note_told: None,
            colour_pick_unconfirmed: false,
            cursors_changed: false,
            cursor_batch_ms: 0,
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
            money_frame_sent: None,
            plans_taken: 0,
            plan_applied_sent: 0,
            money_live: false,
            last_coop_shares: None,
            logged_share_skip: false,
            host_modded: None,
            departed_sids: Vec::new(),
            refused_full_sids: Vec::new(),
            dropped_unknown_sids: Vec::new(),
            saves: None,
            cash_report_sent: None,
            stage_cash_stage: None,
            stage_cash_at_ms: 0,
            skip_next_restore_move: false,
            pending_save_joins: Vec::new(),
            parked_refund_pending: None,
            pending_zone_confirm: None,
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
        self.money_frame_sent = None;
        self.plans_taken = 0;
        self.plan_applied_sent = 0;
        self.money_live = false;
        self.host_modded = None;
        self.departed_sids.clear();
        self.refused_full_sids.clear();
        self.dropped_unknown_sids.clear();
        self.saves = None;
        self.cash_report_sent = None;
        self.stage_cash_stage = None;
        self.stage_cash_at_ms = 0;
        self.skip_next_restore_move = false;
        self.pending_save_joins.clear();
        self.parked_refund_pending = None;
        self.pending_zone_confirm = None;
        // The roster label belongs to the session that ended: a later session (vanilla 2P too)
        // must show vanilla's own peer name (T4-7b). coop_leave restored vanilla's pointer first.
        self.roster_display_buf = Vec::new();
        self.saved_vanilla_peer_name = None;
        self.name_override_buf = Vec::new();
        self.name_override_active = false;
        self.owner_map.clear();
        self.owner_map_digest_sent = None;
        self.owner_map_checked_ms = 0;
        self.colors_dirty = false;
        self.my_color_sent = None;
        self.away_names = std::array::from_fn(|_| String::new());
        self.away_names_sent = None;
        self.colour_note_told = None;
        self.colour_pick_unconfirmed = false;
        // The Ownership View's builder colours belong to the session that ended (review T-49
        // finding 1): vanilla 2P or solo next must show vanilla's two colours.
        crate::hooks::players_view::clear_building_colours();
        self.cursors_changed = false;
        self.cursor_batch_ms = 0;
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
        self.parked_refund_pending = None;
        self.pending_zone_confirm = None;
    }

    /// Vanilla's stage reset (`sub_140398670`) cleared its partner slots and edit queue: do the same
    /// for every guest's copy. Ownership is kept (a retry restores the same board) and pruned later.
    pub fn stage_reset_planning(&mut self) {
        for p in &mut self.planners {
            p.stage_reset();
        }
        // The held-back edits go with vanilla's; a guest's money-frame notes stay (its money is
        // still for the count it said, review finding 2).
        self.plan_edits.retain(|(_, p)| crate::protocol::decode_money_frame(p).is_some());
        self.apply_ready_frames();
        // Vanilla emptied its edit queue: a batch still open there is gone (its money moves too).
        self.plan_batch = None;
        self.start_deferred = false;
        self.reprice_base.clear();
        self.reprice_split = None;
        // `money_n` stays: a retry puts back the battle's starting money, which vanilla's delta
        // path kept in step with every rescale (planning::money_rescale_tick).
        self.logged_share_skip = false;
        self.skip_next_restore_move = false;
        self.parked_refund_pending = None;
        self.pending_zone_confirm = None;
    }

    /// True when guest `pid` currently has a deferred save-slot join queued.
    pub fn has_pending_save_join(&self, pid: u8) -> bool {
        self.pending_save_joins.iter().any(|j| j.pid == pid)
    }

    /// Queue a deferred save-slot join for `pid`. Returns `true` if newly added or updated.
    pub fn queue_pending_save_join(
        &mut self,
        pid: u8,
        wait_for_terms: bool,
        joined_stage: i64,
        from_battle_or_results: bool,
    ) -> bool {
        if let Some(j) = self.pending_save_joins.iter_mut().find(|j| j.pid == pid) {
            let mut changed = false;
            if wait_for_terms && !j.wait_for_terms {
                j.wait_for_terms = true;
                changed = true;
            }
            if from_battle_or_results && !j.from_battle_or_results {
                j.from_battle_or_results = true;
                changed = true;
            }
            return changed;
        }
        self.pending_save_joins.push(PendingSaveJoin {
            pid,
            wait_for_terms,
            joined_stage,
            from_battle_or_results,
        });
        true
    }

    /// Keep `reprice_base` aligned whenever build ownership keys are reassigned (guest leave ->
    /// parked, rejoin/reclaim, or orphan), so a key rename never looks like a +/- unit-value
    /// delta on the next `detour_reprice_calc` (T-76).
    pub fn reassign_reprice_base(&mut self, from: u8, to: u8) {
        if from == to {
            return;
        }
        let mut moved = 0.0f32;
        self.reprice_base.retain(|&(k, v)| {
            if k == from {
                moved += v;
                false
            } else {
                true
            }
        });
        if moved != 0.0 {
            match self.reprice_base.iter_mut().find(|(k, _)| *k == to) {
                Some((_, v)) => *v += moved,
                None => self.reprice_base.push((to, moved)),
            }
        }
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
        self.reassign_reprice_base(pid, crate::plan::ORPHAN);
        // Its batch may still be open in vanilla: it finishes as nobody's (review finding 4).
        if let Some(b) = self.plan_batch.as_mut().filter(|b| b.sender == pid) {
            b.orphaned = true;
        }
        if self.plan_resident == Some(pid) {
            // Its live values are discarded; the next guest made resident overwrites them.
            self.plan_resident = None;
        }
        // The guests left may all be ready now (or one who was not is gone): the coop tick asks
        // vanilla's battle start again (review finding 10).
        self.start_deferred = true;
    }

    /// Guests in the game (not the host, not a connection still before its Hello), in id order.
    pub fn active_guests(&self) -> Vec<u8> {
        self.peers[1..].iter().filter(|p| Self::is_player(p)).map(|p| p.player_id).collect()
    }

    /// A player in the game: connected, and the host or joined (review finding 7). Slot 0 is the
    /// host on every machine (on the host itself, the local player).
    pub fn is_player(p: &PeerSlot) -> bool {
        p.active && (p.player_id == 0 || p.joined)
    }

    /// Host: a guest's MONEY_FRAME (its money is now for `n` players). It belongs between the
    /// guest's edits: behind any of its edits still held back, else it applies at once.
    pub fn queue_money_frame(&mut self, pid: u8, n: usize) {
        let idx = pid as usize;
        if idx == 0 || idx >= MAX_SUPPORTED_PLAYERS {
            return;
        }
        if self.plan_edits.iter().any(|(s, _)| *s == pid) {
            self.plan_edits.push_back((pid, crate::protocol::encode_money_frame(n)));
        } else {
            self.planners[idx].money_n = Some(n);
        }
    }

    /// Apply every held-back MONEY_FRAME that no held-back edit of the same guest is ahead of.
    pub fn apply_ready_frames(&mut self) {
        let mut blocked = [false; MAX_SUPPORTED_PLAYERS];
        let mut keep = VecDeque::with_capacity(self.plan_edits.len());
        while let Some((s, p)) = self.plan_edits.pop_front() {
            let idx = (s as usize).min(MAX_SUPPORTED_PLAYERS - 1);
            match crate::protocol::decode_money_frame(&p) {
                Some(n) if !blocked[idx] => self.planners[idx].money_n = Some(n),
                Some(_) => keep.push_back((s, p)),
                None => {
                    blocked[idx] = true;
                    keep.push_back((s, p));
                }
            }
        }
        self.plan_edits = keep;
    }

    /// Host: guests whose READY carried another settings hash than `current` (vanilla's start
    /// refuses to start then, 0x140363f19; review finding 6). A guest that never sent one is not
    /// ready, so it is not listed.
    pub fn settings_mismatch(&self, current: u64) -> Vec<u8> {
        self.active_guests()
            .into_iter()
            .filter(|&g| self.planners[g as usize].settings_hash.is_some_and(|h| h != current))
            .collect()
    }

    /// Host: connections that took a slot `timeout_ms` ago or more and never said Hello (0 = off).
    pub fn hello_overdue(&self, now_ms: u64, timeout_ms: u64) -> Vec<u8> {
        if timeout_ms == 0 {
            return Vec::new();
        }
        self.peers[1..]
            .iter()
            .filter(|p| p.active && !p.joined && p.since_ms != 0 && now_ms.saturating_sub(p.since_ms) >= timeout_ms)
            .map(|p| p.player_id)
            .collect()
    }

    /// During a battle: the players this machine waits on (their last seal is at or below `tick`)
    /// from whom nothing arrived for too long. The host checks its guests, a guest only the host.
    /// A player that has not sealed any tick of this battle yet is still loading it: it is
    /// timed out only by `load_ms` (0 = never), not by the stall limit (review finding 13).
    pub fn stalled_players(&self, is_host: bool, me: u8, tick: i64, now_ms: u64, stall_ms: u64, load_ms: u64) -> Vec<u8> {
        if stall_ms == 0 || !self.battle_active {
            return Vec::new();
        }
        self.peers
            .iter()
            .filter(|p| {
                let limit = if p.sealed_tick < 0 { load_ms } else { stall_ms };
                p.active
                    && p.battle_member
                    && p.player_id != me
                    && p.left_final.is_none()
                    && (if is_host { p.player_id != 0 } else { p.player_id == 0 })
                    && p.sealed_tick <= tick
                    && p.last_rx_ms != 0
                    && limit != 0
                    && now_ms.saturating_sub(p.last_rx_ms) > limit
            })
            .map(|p| p.player_id)
            .collect()
    }

    /// Players whose battle load has taken longer than `warn_ms` (for one log line each).
    pub fn slow_loaders(&self, me: u8, now_ms: u64, warn_ms: u64) -> Vec<u8> {
        self.peers
            .iter()
            .filter(|p| {
                p.active
                    && p.battle_member
                    && p.player_id != me
                    && p.left_final.is_none()
                    && p.sealed_tick < 0
                    && p.last_rx_ms != 0
                    && now_ms.saturating_sub(p.last_rx_ms) > warn_ms
            })
            .map(|p| p.player_id)
            .collect()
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

    /// Players in the game (including the local player), at least 2 in co-op. A connection
    /// before its Hello does not count (review finding 7): it does not rescale anyone's money.
    pub fn active_player_count(&self) -> usize {
        let count = self.peers.iter().filter(|p| Self::is_player(p)).count();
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

    /// `(occupied_slots, max_players)` including the host slot `0` and any active guest or
    /// mid-battle ghost holding a slot in `1..max_players` (T-73).
    pub fn guest_capacity_status(&self) -> (usize, usize) {
        let limit = self.session_config.max_players.clamp(2, MAX_SUPPORTED_PLAYERS);
        let guests = self.peers[1..limit]
            .iter()
            .filter(|p| p.active || p.is_battle_ghost())
            .count();
        (1 + guests, limit)
    }

    /// Host (Steam, T-73): decide once-only handling for a peer `sid` that has no active slot.
    pub fn classify_slotless_steam_peer(&mut self, sid: u64) -> SlotlessSteamAction {
        if sid == 0 || self.find_steam_guest(sid).is_some() || self.departed_sids.contains(&sid) {
            return SlotlessSteamAction::Ignore;
        }
        let (occupied, max_players) = self.guest_capacity_status();
        if occupied >= max_players {
            self.departed_sids.push(sid);
            if !self.refused_full_sids.iter().any(|&(s, _)| s == sid) {
                self.refused_full_sids.push((sid, false));
            }
            SlotlessSteamAction::RefuseFull { occupied, max_players }
        } else if self.dropped_unknown_sids.contains(&sid) {
            SlotlessSteamAction::Ignore
        } else {
            if self.dropped_unknown_sids.len() < 64 {
                self.dropped_unknown_sids.push(sid);
            }
            SlotlessSteamAction::DropUnknownOnce
        }
    }

    /// Host (Steam, T-73): if `sid` was already refused at lobby discovery and just sent its first
    /// message (confirming its session is open), return `Some((occupied, max_players))` once so the
    /// host can quietly resend `NOTICE` + `BYE` without logging a second time.
    pub fn take_full_refusal_rx_resend(&mut self, sid: u64) -> Option<(usize, usize)> {
        let entry = self.refused_full_sids.iter_mut().find(|(s, _)| *s == sid)?;
        if entry.1 {
            return None;
        }
        entry.1 = true;
        Some(self.guest_capacity_status())
    }

    /// Find existing slot by SteamID, or allocate the lowest free guest slot `1..max_players`.
    /// A guest that left is not re-added while it is still listed in `departed_sids`.
    /// Host, Steam (B-RS1): guests still in the lobby whose session the host has not accepted yet
    /// and who have not spoken. Real Steam delivers a member's session request 0.4-0.6 s after the
    /// lobby shows it, so one accept at discovery finds nothing pending and vanilla then ignores the
    /// request ("not from the peer nor a member of my lobby"); the host retries these every poll.
    pub fn pending_steam_accepts(&self, members: &[u64]) -> Vec<(u8, u64)> {
        let limit = self.session_config.max_players.min(MAX_SUPPORTED_PLAYERS);
        (1..limit)
            .filter_map(|i| {
                let p = &self.peers[i];
                let waiting = p.active
                    && p.steam_id != 0
                    && !p.steam_accepted
                    && !p.hello_seen
                    && !p.is_modded
                    && members.contains(&p.steam_id);
                waiting.then_some((i as u8, p.steam_id))
            })
            .collect()
    }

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

    /// The name shown for player `pid` (`plan::ORPHAN`: a player who left).
    pub fn name_of(&self, pid: u8) -> String {
        if let Some(slot) = crate::plan::parked_slot(pid) {
            if let Some(name) = self.saves.as_ref().and_then(|s| s.slot_name(slot)) {
                return format!("{name} (away)");
            }
            if let Some(name) = self.away_names.get(slot as usize).filter(|n| !n.trim().is_empty()) {
                return format!("{name} (away)");
            }
        }
        let name = self.peers.get(pid as usize).map(|p| p.name.as_str()).unwrap_or("");
        crate::players::display_name(pid, name)
    }

    /// Host (B4): saved slot names from `st.saves` to broadcast to modded guests (`AWAY_NAMES`).
    pub fn away_name_entries(&self) -> Vec<(u8, String)> {
        let Some(s) = self.saves.as_ref() else {
            return Vec::new();
        };
        let mut out: Vec<(u8, String)> = s
            .book
            .slots
            .iter()
            .filter(|r| (r.slot as usize) < MAX_SUPPORTED_PLAYERS && !r.name.trim().is_empty())
            .map(|r| (r.slot, r.name.clone()))
            .collect();
        out.sort_by_key(|(slot, _)| *slot);
        out
    }

    /// Slot index whose default colour player `pid` uses when set to `auto`: their assigned save
    /// slot when a co-op save session is active (so colours follow save slots across continues and
    /// reclaims, B5), else their session slot `pid`.
    pub fn effective_color_slot(&self, pid: u8) -> u8 {
        self.saves.as_ref().and_then(|s| s.slot_of(pid)).unwrap_or(pid)
    }

    /// Player `pid`'s colour on this machine: the one it picked (heard over the network, or this
    /// machine's own), else its save/session slot's default from this machine's ini.
    pub fn color_of(&self, pid: u8) -> crate::config::Rgb {
        self.peers
            .get(pid as usize)
            .and_then(|p| p.shown.or(p.color))
            .unwrap_or_else(|| self.local_config.slot_color(self.effective_color_slot(pid)))
    }

    /// Host: the colour each player wants, in the order clashes are settled: the host first, then
    /// the guests in the order they joined (`since_ms`, then slot). Players set to `auto`
    /// (`p.color == None`) derive their wanted colour from their save slot (`effective_color_slot`).
    pub fn wanted_colors(&self) -> Vec<(u8, crate::config::Rgb)> {
        let mut guests: Vec<&PeerSlot> = self.peers[1..].iter().filter(|p| Self::is_player(p)).collect();
        guests.sort_by_key(|p| (p.since_ms, p.player_id));
        let want = |p: &PeerSlot| {
            p.color
                .unwrap_or_else(|| self.local_config.slot_color(self.effective_color_slot(p.player_id)))
        };
        std::iter::once(&self.peers[0]).chain(guests).map(|p| (p.player_id, want(p))).collect()
    }

    /// Host: settle every player's shown colour (`players::resolve_colors`). True when one changed.
    pub fn resolve_shown_colors(&mut self) -> bool {
        let shown = crate::players::resolve_colors(&self.wanted_colors());
        let mut changed = false;
        for (i, p) in self.peers.iter_mut().enumerate() {
            let now = shown.iter().find(|(pid, _)| *pid as usize == i).map(|&(_, c)| c);
            if p.shown != now {
                p.shown = now;
                changed = true;
            }
        }
        changed
    }

    /// Guest: the note for this player when its own pick shows as another colour (the host gave it
    /// to a player who joined earlier). None when everyone sees the pick.
    pub fn my_colour_note(&self, me: u8) -> Option<String> {
        if self.colour_pick_unconfirmed {
            return None;
        }
        let mine = self.peers.get(me as usize)?;
        let (pick, shown) = (mine.color?, mine.shown?);
        let holder = self
            .peers
            .iter()
            .find(|p| p.player_id != me && Self::is_player(p) && self.color_of(p.player_id) == pick)
            .map(|p| self.name_of(p.player_id));
        crate::players::colour_clash_note(pick, shown, holder.as_deref())
    }

    /// Guest, after the host's colour table: the clash note when it is not the one last told
    /// (None when it was told already or there is none now). The host's first table can come
    /// before this player's own pick reaches it, so the note shows up only with a later one.
    pub fn take_new_colour_note(&mut self, me: u8) -> Option<String> {
        let note = self.my_colour_note(me);
        if note == self.colour_note_told {
            return None;
        }
        self.colour_note_told.clone_from(&note);
        note
    }

    /// Host: every player in the game with the colour it shows as here (`PLAYER_COLORS` table), so
    /// every machine shows the same colours, slot defaults included.
    pub fn color_table(&self) -> Vec<(u8, crate::config::Rgb)> {
        self.peers.iter().filter(|p| Self::is_player(p)).map(|p| (p.player_id, self.color_of(p.player_id))).collect()
    }

    /// Who built a guest-side (`p ...`) board line: the host's owner book, or on a guest the
    /// owner map the host sent.
    pub fn guest_line_owner(&self, line: &str, is_host: bool) -> Option<u8> {
        self.guest_line_owner_nth(line, 0, is_host)
    }

    /// The builder of copy `k` of identical guest-side board lines (T-106; 0 = the first copy on
    /// the board). On a guest, a copy past the map's list has the list's last builder.
    pub fn guest_line_owner_nth(&self, line: &str, k: usize, is_host: bool) -> Option<u8> {
        if is_host {
            self.owners.nth(line, k)
        } else {
            let v = self.owner_map.get(&crate::players::line_hash(line))?;
            v.get(k).or(v.last()).copied()
        }
    }

    /// Host: the owner book as `OWNER_MAP` entries, one per copy of a line (T-106), sorted by line
    /// so equal books encode alike; a line's copies keep their order (oldest first).
    pub fn owner_map_entries(&self) -> Vec<(u64, u8)> {
        let mut v: Vec<(u64, u8)> = self.owners.iter().map(|(l, p)| (crate::players::line_hash(l), p)).collect();
        v.sort_by_key(|e| e.0);
        v
    }

    /// Build roster list for `ROSTER_UPDATE`.
    pub fn build_roster(&self) -> Vec<RosterEntry> {
        self.peers
            .iter()
            .filter(|p| Self::is_player(p))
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

    /// Check if ALL guests in the game (slots `1..N-1`) are ready. A connection that has not said
    /// Hello yet does not hold the start up (review finding 7).
    pub fn all_guests_ready(&self) -> bool {
        let mut any = false;
        for p in &self.peers[1..] {
            if Self::is_player(p) {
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

/// `lock` that never waits: None while the state is held (e.g. by this thread further up the
/// stack). For callers inside vanilla functions the mod itself may call with the lock held.
pub fn try_lock() -> Option<std::sync::MutexGuard<'static, ModState>> {
    match STATE.get()?.try_lock() {
        Ok(g) => Some(g),
        Err(std::sync::TryLockError::Poisoned(p)) => Some(p.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => None,
    }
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
    fn steam_accept_retried_until_accepted_or_spoken() {
        // B-RS1: the second guest's session request arrives after discovery; keep retrying it.
        let mut st = ModState::new(ModConfig::default(), PathBuf::from("."));
        st.find_or_alloc_steam_guest(111);
        st.find_or_alloc_steam_guest(222);
        st.find_or_alloc_steam_guest(333);
        let members = [10, 111, 222, 333];
        assert_eq!(st.pending_steam_accepts(&members), vec![(1, 111), (2, 222), (3, 333)]);
        st.peers[1].steam_accepted = true; // accepted
        st.peers[2].is_modded = true; // its MOD_HELLO got through (vanilla accepted it)
        assert_eq!(st.pending_steam_accepts(&members), vec![(3, 333)]);
        assert!(st.pending_steam_accepts(&[10, 111, 222]).is_empty()); // 333 left the lobby
        st.peers[3].hello_seen = true;
        assert!(st.pending_steam_accepts(&members).is_empty());
        // A fresh slot starts unaccepted.
        st.mark_departed(1, None, false);
        st.find_or_alloc_steam_guest(444);
        assert_eq!(st.pending_steam_accepts(&[444]), vec![(1, 444)]);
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
    fn connections_before_hello_are_not_players() {
        // Review finding 7: host + two joined guests, and a third connection still before Hello.
        let mut st = ModState::new(ModConfig::default(), PathBuf::from("."));
        st.peers[0].active = true;
        for g in [1usize, 2] {
            st.peers[g].active = true;
            st.peers[g].joined = true;
            st.peers[g].ready = true;
        }
        assert_eq!(st.alloc_tcp_guest(7), Some(3));
        assert_eq!(st.active_player_count(), 3); // no early rescale for the newcomer
        assert!(st.all_guests_ready()); // it does not hold the start up
        assert_eq!(st.active_guests(), vec![1, 2]);
        assert_eq!(st.build_roster().iter().map(|e| e.player_id).collect::<Vec<_>>(), vec![0, 1, 2]);
        st.peers[3].joined = true; // its Hello
        assert_eq!(st.active_player_count(), 4);
        assert!(!st.all_guests_ready());
        // A refused join never counted, so the count never moved (no double rescale).
        st.mark_departed(3, None, false);
        assert_eq!(st.active_player_count(), 3);
    }

    #[test]
    fn hello_timeout_drops_only_connections_that_never_joined() {
        let mut st = ModState::new(ModConfig::default(), PathBuf::from("."));
        st.alloc_tcp_guest(5);
        st.alloc_tcp_guest(6);
        st.peers[1].since_ms = 1_000;
        st.peers[2].since_ms = 1_000;
        st.peers[2].joined = true;
        assert!(st.hello_overdue(100_000, 120_000).is_empty());
        assert_eq!(st.hello_overdue(121_000, 120_000), vec![1]);
        assert!(st.hello_overdue(500_000, 0).is_empty()); // 0 = off
    }

    #[test]
    fn a_player_still_loading_the_battle_is_not_stalled() {
        // Review finding 13: player 2 has sent nothing since the battle started (still loading).
        let mut st = state(0, &[0, 1, 2]);
        st.peers[1].sealed_tick = 3;
        st.peers[1].last_rx_ms = 1_000;
        st.peers[2].sealed_tick = -1;
        st.peers[2].last_rx_ms = 1_000;
        assert_eq!(st.stalled_players(true, 0, 5, 40_000, 30_000, 0), vec![1]);
        assert_eq!(st.slow_loaders(0, 70_000, 60_000), vec![2]);
        // With a load limit set, a load longer than it counts.
        assert_eq!(st.stalled_players(true, 0, 5, 40_000, 30_000, 120_000), vec![1]);
        assert_eq!(st.stalled_players(true, 0, 5, 130_000, 30_000, 120_000), vec![1, 2]);
        // A guest checks only the host.
        let mut g = state(1, &[0, 1, 2]);
        g.peers[0].sealed_tick = -1;
        g.peers[0].last_rx_ms = 1_000;
        assert!(g.stalled_players(false, 1, 0, 40_000, 30_000, 0).is_empty());
        g.peers[0].sealed_tick = 0;
        assert_eq!(g.stalled_players(false, 1, 0, 40_000, 30_000, 0), vec![0]);
    }

    #[test]
    fn start_needs_every_guest_ready_with_the_hosts_settings() {
        // Review finding 6.
        let mut st = ModState::new(ModConfig::default(), PathBuf::from("."));
        for g in [1usize, 2, 3] {
            st.peers[g].active = true;
            st.peers[g].joined = true;
        }
        st.planners[1].settings_hash = Some(7);
        st.planners[2].settings_hash = Some(9);
        assert_eq!(st.settings_mismatch(7), vec![2]); // 3 never sent one: not ready, not listed
        assert!(st.settings_mismatch(7).iter().all(|g| *g != 3));
        assert_eq!(st.settings_mismatch(9), vec![1]);
    }

    #[test]
    fn money_frames_keep_their_place_between_a_guests_edits() {
        // Review finding 2: a guest's MONEY_FRAME belongs after its edits that are still held back.
        let mut st = ModState::new(ModConfig::default(), PathBuf::from("."));
        st.queue_money_frame(1, 4); // nothing held back: applies at once
        assert_eq!(st.planners[1].money_n, Some(4));
        st.plan_edits.push_back((1, vec![0x0e, 1]));
        st.plan_edits.push_back((2, vec![0x0e, 2]));
        st.queue_money_frame(1, 3); // behind player 1's held-back edit
        st.queue_money_frame(2, 3); // behind player 2's
        st.queue_money_frame(3, 3); // player 3 has none held back
        assert_eq!((st.planners[1].money_n, st.planners[3].money_n), (Some(4), Some(3)));
        assert_eq!(st.plan_edits.len(), 4);
        // Player 1's edit goes to vanilla (taken out of the queue): its frame note applies next.
        st.plan_edits.retain(|(s, p)| !(*s == 1 && p[0] == 0x0e));
        st.apply_ready_frames();
        assert_eq!(st.planners[1].money_n, Some(3));
        assert_eq!(st.planners[2].money_n, None); // still behind player 2's edit
        // A stage reset drops the held-back edits but not the frame notes.
        st.stage_reset_planning();
        assert_eq!(st.planners[2].money_n, Some(3));
        assert!(st.plan_edits.is_empty());
    }

    #[test]
    fn a_batch_whose_sender_leaves_is_orphaned_for_good() {
        // Review finding 4: player 2's batch is open in vanilla when player 2 leaves; a newcomer
        // takes slot 2 before the batch finishes.
        let mut st = ModState::new(ModConfig::default(), PathBuf::from("."));
        st.alloc_tcp_guest(5);
        st.alloc_tcp_guest(6);
        st.plan_batch = Some(PlanBatch::new(2, Vec::new(), 0));
        st.mark_departed(2, None, false);
        assert!(st.plan_batch.as_ref().unwrap().orphaned);
        assert_eq!(st.alloc_tcp_guest(7), Some(2)); // the newcomer
        assert!(st.plan_batch.as_ref().unwrap().orphaned);
        // Another guest's batch is not touched by someone else leaving.
        st.plan_batch = Some(PlanBatch::new(1, Vec::new(), 0));
        st.mark_departed(2, None, false);
        assert!(!st.plan_batch.as_ref().unwrap().orphaned);
    }

    #[test]
    fn names_colours_and_owners_per_player() {
        let mut st = ModState::new(ModConfig::default(), PathBuf::from("."));
        st.peers[0].name = "Rose".into();
        assert_eq!(st.name_of(0), "Rose");
        assert_eq!(st.name_of(2), "Player 3");
        assert_eq!(st.name_of(crate::plan::ORPHAN), "a player who left");
        // Slot default until the player's own colour arrives.
        assert_eq!(st.color_of(2), st.local_config.player_colors[2]);
        let lime = crate::config::Rgb::new(175, 240, 60);
        st.peers[2].color = Some(lime);
        assert_eq!(st.color_of(2), lime);
        // Only players in the game are in the table.
        assert!(st.color_table().is_empty());
        st.peers[2].active = true;
        st.peers[2].joined = true;
        assert_eq!(st.color_table(), vec![(2, lime)]);
        // A new player in the slot starts with no colour.
        st.mark_departed(2, None, false);
        assert_eq!(st.peers[2].color, None);
        assert_eq!(st.peers[2].shown, None);
        // Owners: the book on the host, the hashed map on a guest.
        let line = "p zone = 3 1.000 2.000 3.000 4.000 5.000 6.000 1 1 1";
        st.owners.set(line, 1);
        assert_eq!(st.guest_line_owner(line, true), Some(1));
        assert_eq!(st.guest_line_owner(line, false), None);
        st.owner_map = crate::players::owner_map_from(&st.owner_map_entries());
        assert_eq!(st.guest_line_owner(line, false), Some(1));
        st.reset_session();
        assert!(st.owner_map.is_empty() && !st.money_live && !st.name_override_active);
    }

    #[test]
    fn a_colour_clash_is_told_once_when_it_starts() {
        use crate::config::Rgb;
        let (orange, green) = (Rgb::new(255, 140, 40), Rgb::new(80, 220, 120));
        let mut st = ModState::new(ModConfig::default(), PathBuf::from("."));
        for p in 1..=2 {
            st.peers[p].active = true;
            st.peers[p].joined = true;
        }
        // Guest 2 (player id 2). The host's first table came before this player's pick reached it.
        st.peers[1].shown = Some(orange);
        st.peers[2].shown = Some(green);
        assert_eq!(st.take_new_colour_note(2), None);
        // Its pick (orange, player 2's) is set; the next table still shows it green: told now.
        st.peers[2].color = Some(orange);
        assert_eq!(st.take_new_colour_note(2).as_deref(), Some("ORANGE is Player 2's: you show as GREEN."));
        // Further tables with the same answer say nothing more.
        assert_eq!(st.take_new_colour_note(2), None);
        // The clash ends (player 2 left): nothing to tell; a new clash is told again.
        st.peers[2].shown = Some(orange);
        assert_eq!(st.take_new_colour_note(2), None);
        st.peers[2].shown = Some(green);
        assert!(st.take_new_colour_note(2).is_some());
        st.reset_session();
        assert_eq!(st.colour_note_told, None);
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

    #[test]
    fn away_names_sync_to_guest_and_colours_follow_save_slots_after_reclaim() {
        use crate::coop_book::{AssignConfig, Joiner, PlayerId, UnknownPlayers};
        use crate::coop_save::SaveSession;

        // B4: guest without st.saves shows synced away name instead of "Player 4 (away)".
        let mut guest = ModState::new(ModConfig::default(), PathBuf::from("."));
        assert_eq!(guest.name_of(crate::plan::parked_owner(3)), "Player 4 (away)");
        guest.away_names[3] = "ZAR-P4".into();
        assert_eq!(guest.name_of(crate::plan::parked_owner(3)), "ZAR-P4 (away)");
        guest.reset_session();
        assert_eq!(guest.name_of(crate::plan::parked_owner(3)), "Player 4 (away)");

        // B5: after reclaim, ZAR-P4 (session 4 -> save slot 3) gets slot-4 purple and
        // ZAR-LATE (session 3 -> displaced to save slot 4) gets slot-5 gold/yellow.
        let mut host = ModState::new(ModConfig::default(), PathBuf::from("."));
        for pid in 0..=4usize {
            host.peers[pid].active = true;
            host.peers[pid].joined = true;
            host.peers[pid].since_ms = (pid as u64) * 1000;
            host.peers[pid].color = None; // everyone on `auto`
        }
        let cfg = AssignConfig { player_ids: true, unknown: UnknownPlayers::TakeOver, fresh_cash: 0.0 };
        let j = |s, id, name: &str| Joiner { session_slot: s, id: Some(PlayerId::Steam(id)), name: name.into(), provisional: false };
        let mut sess = SaveSession::new("Miami__FL", &j(0, 1, "ZAR-P1"), cfg);
        sess.add_slot(1, &j(1, 2, "ZAR-P2"), 1);
        sess.add_slot(2, &j(2, 3, "ZAR-P3"), 2);
        // Save slot 3 belongs to ZAR-P4; ZAR-LATE provisionally took it at session 3, then ZAR-P4
        // joined at session 4 and reclaimed save slot 3 while ZAR-LATE got fresh save slot 4.
        sess.add_slot(4, &j(4, 4, "ZAR-P4"), 3);
        sess.add_slot(3, &j(3, 5, "ZAR-LATE"), 4);
        host.saves = Some(sess);

        assert_eq!(host.away_name_entries().iter().find(|(s, _)| *s == 3).map(|(_, n)| n.as_str()), Some("ZAR-P4"));
        assert!(host.resolve_shown_colors());
        let purple = host.local_config.slot_color(3);
        let gold = host.local_config.slot_color(4);
        assert_ne!(purple, gold);
        assert_eq!(host.color_of(4), purple, "reclaiming ZAR-P4 must show in save slot 3's purple");
        assert_eq!(host.color_of(3), gold, "displaced ZAR-LATE must show in save slot 4's gold");

        // An explicit manual colour pick still overrides the save slot default.
        let cyan = crate::config::PALETTE[5].2;
        host.peers[3].color = Some(cyan);
        assert!(host.resolve_shown_colors());
        assert_eq!(host.color_of(3), cyan);
        assert_eq!(host.color_of(4), purple);
    }

    #[test]
    fn slotless_steam_peer_refused_once_when_full_and_dropped_once_when_stray() {
        let mut st = ModState::new(ModConfig::default(), PathBuf::from("."));
        st.session_config.max_players = 4;
        assert_eq!(st.guest_capacity_status(), (1, 4));
        // Stray peer while lobby still has room: logged once, then silent.
        assert_eq!(st.classify_slotless_steam_peer(9001), SlotlessSteamAction::DropUnknownOnce);
        assert_eq!(st.classify_slotless_steam_peer(9001), SlotlessSteamAction::Ignore);

        // Fill slots 1..=3 (4 players total with host).
        assert_eq!(st.find_or_alloc_steam_guest(101), Some((1, true)));
        assert_eq!(st.find_or_alloc_steam_guest(102), Some((2, true)));
        assert_eq!(st.find_or_alloc_steam_guest(103), Some((3, true)));
        assert_eq!(st.guest_capacity_status(), (4, 4));

        // 5th player enters full lobby: refused + logged once; repeated PINGs are silent.
        assert_eq!(st.find_or_alloc_steam_guest(104), None);
        assert_eq!(
            st.classify_slotless_steam_peer(104),
            SlotlessSteamAction::RefuseFull { occupied: 4, max_players: 4 }
        );
        // First incoming message from an already-refused peer gets one quiet resend, then none.
        assert_eq!(st.take_full_refusal_rx_resend(104), Some((4, 4)));
        assert_eq!(st.take_full_refusal_rx_resend(104), None);
        assert_eq!(st.classify_slotless_steam_peer(104), SlotlessSteamAction::Ignore);
        assert_eq!(st.classify_slotless_steam_peer(104), SlotlessSteamAction::Ignore);
        assert!(st.departed_sids.contains(&104));

        // Active guest is never treated as slotless.
        assert_eq!(st.classify_slotless_steam_peer(102), SlotlessSteamAction::Ignore);
        assert_eq!(st.classify_slotless_steam_peer(0), SlotlessSteamAction::Ignore);

        // Once 104 leaves the lobby, departed_sids & refused_full_sids drop it; retrying refuses once again.
        st.departed_sids.retain(|&s| s != 104);
        st.refused_full_sids.retain(|&(s, _)| s != 104);
        assert_eq!(
            st.classify_slotless_steam_peer(104),
            SlotlessSteamAction::RefuseFull { occupied: 4, max_players: 4 }
        );

        // If a slot opens (slot 3 leaves outside battle) and 104 left the lobby, 104 can join now.
        st.mark_departed(3, None, false);
        st.departed_sids.retain(|&s| s != 104);
        st.refused_full_sids.retain(|&(s, _)| s != 104);
        assert_eq!(st.guest_capacity_status(), (3, 4));
        assert_eq!(st.find_or_alloc_steam_guest(104), Some((3, true)));

        // A mid-battle ghost still occupies its slot until battle end.
        st.battle_active = true;
        st.peers[3].battle_member = true;
        st.mark_departed(3, Some(10), true);
        assert_eq!(st.guest_capacity_status(), (4, 4));
        assert_eq!(
            st.classify_slotless_steam_peer(105),
            SlotlessSteamAction::RefuseFull { occupied: 4, max_players: 4 }
        );

        st.reset_session();
        assert!(st.dropped_unknown_sids.is_empty());
        assert!(st.refused_full_sids.is_empty());
        assert!(st.departed_sids.is_empty());
    }

    #[test]
    fn reassign_reprice_base_tracks_park_and_rejoin_without_spurious_delta() {
        let mut st = ModState::new(ModConfig::default(), PathBuf::from("."));
        let p4 = crate::plan::parked_owner(3);
        st.reprice_base = vec![(1, 205.2), (3, 300.0)];
        // Guest 3 leaves -> parked as 243: baseline moves cleanly from 3 to 243.
        st.reassign_reprice_base(3, p4);
        assert_eq!(st.reprice_base, vec![(1, 205.2), (p4, 300.0)]);
        // Guest rejoins into slot 2 -> baseline moves cleanly from 243 to 2.
        st.reassign_reprice_base(p4, 2);
        assert_eq!(st.reprice_base, vec![(1, 205.2), (2, 300.0)]);
        // Merging into an existing key sums their baselines.
        st.reassign_reprice_base(2, 1);
        assert_eq!(st.reprice_base, vec![(1, 505.2)]);
    }

    #[test]
    fn t106_owner_map_carries_each_copy_of_identical_lines() {
        let mut st = ModState::new(ModConfig::default(), PathBuf::from("."));
        let l = "p zone = 4 10.000 10.000 20.000 10.000 20.000 0.000 10.000 0.000 1 1 1 1";
        let g = "p garrison = 1.000 2.000 1";
        st.owners.add(l, 3);
        st.owners.add(l, 1);
        st.owners.set(g, 3);
        let entries = st.owner_map_entries();
        assert_eq!(entries.len(), 3, "{entries:?}");
        // The guest's map keeps both copies of the zone, in the book's order.
        st.owner_map = crate::players::owner_map_from(&entries);
        assert_eq!(st.owner_map[&crate::players::line_hash(l)], vec![3, 1]);
        assert_eq!(st.guest_line_owner_nth(l, 0, false), Some(3));
        assert_eq!(st.guest_line_owner_nth(l, 1, false), Some(1));
        assert_eq!(st.guest_line_owner_nth(l, 2, false), Some(1));
        assert_eq!(st.guest_line_owner(g, false), Some(3));
        // On the host the book answers per copy.
        assert_eq!(st.guest_line_owner_nth(l, 1, true), Some(1));
        assert_eq!(st.guest_line_owner_nth(l, 2, true), None);
    }
}
