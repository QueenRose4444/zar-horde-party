use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const MAX_SUPPORTED_PLAYERS: usize = 8;

/// One-line log note recorded if `ModConfig::load_or_create` migrated an older ini before
/// `logger::init` opened the log file; drained and logged in `start_mod`.
static MIGRATION_NOTE: Mutex<Option<String>> = Mutex::new(None);

/// Take any pending one-time config migration note for the startup log.
pub fn take_migration_note() -> Option<String> {
    MIGRATION_NOTE.lock().unwrap_or_else(|e| e.into_inner()).take()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoneyMode {
    /// Fixed per-player share of the solo stage grant, independent of player count (D-23 default):
    /// `0.5 * (1 + coop_bonus_percent / 100)`. Joining or leaving never rescales other players.
    PerPlayer,
    /// Total budget = 1.0 + extra_player_bonus * (N - 1), split evenly across N players.
    /// With extra_player_bonus = 0.50: 2P -> 75% each (150% total), 3P -> 66.7% each (200% total), 4P -> 62.5% each (250% total).
    /// With extra_player_bonus = 0.25: 2P -> 62.5% each (125% total), 3P -> 50% each (150% total), 4P -> 43.75% each (175% total).
    Scaled,
    /// Strict vanilla total: 100% / N per player.
    EqualSplit,
    /// Fixed fraction of stage budget per player (e.g. 0.50 or 1.00).
    FixedPerPlayer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnershipMode {
    /// Extended vanilla behavior: each player owns their own placements/zones.
    PerPlayer,
    /// Casual co-op: any player can edit or refund any placement.
    Shared,
}

/// What happens to everyone's stage money when a player joins or leaves during planning (T2-09).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoneyRescale {
    /// Every player's share is recomputed for the new player count through vanilla's own money
    /// delta path, so the team total always matches the formula.
    Recompute,
    /// Players keep the share they started the stage with; a joiner gets the share for the new count.
    Keep,
}

/// How the host's carried solo savings are shared when a co-op stage starts (T2-15). The team gets
/// them once: the host keeps its share, the guests split the rest (`ModConfig::guest_carry`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CarryShare {
    /// Vanilla 2-player behaviour: the host keeps half; the guests split the other half.
    VanillaHalf,
    /// Everyone gets 1/N.
    OneOverN,
    /// The host keeps all of it; the guests get none.
    KeepAll,
}

/// What happens to a saved player's builds when a co-op save is continued without them
/// (`[saves] absent_builds`, D-24).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbsentBuildsMode {
    /// The host can upgrade, move and sell their builds; guests cannot. Upgrades and moves keep
    /// the away player's ownership; selling splits the refund equally among the players present.
    HostControls,
    /// Their builds stay on the map, locked for everyone (still fighting).
    Locked,
}

/// What happens to a saved player's money when a co-op save is continued without them
/// (`[saves] absent_money`, D-24).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbsentMoneyMode {
    /// Their money waits in the save until they come back.
    Wait,
    /// Their money is shared equally among the players present.
    ShareWithTeam,
}

/// What a results-screen (stage-start) save holds as `resume_money` for a game without the mod
/// (`[saves] start_save_solo`). The co-op continue with the mod never reads it for the guests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartSaveSolo {
    /// The whole team's leftover: right for a solo continue, too generous for a vanilla 2P host.
    Fair,
    /// The host's own leftover: right for vanilla 2P; a solo continue loses the guests' leftovers.
    /// Never creates money when the mod is removed.
    Vanilla2p,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    pub fn to_rgba_f32(self, a: f32) -> [f32; 4] {
        [
            self.r as f32 / 255.0,
            self.g as f32 / 255.0,
            self.b as f32 / 255.0,
            a,
        ]
    }
}

/// The colours a player can pick for themselves (`[colors] mine`, the Mods page "My colour" row):
/// `(ini value, label, colour)`. The first eight are the slot defaults; all twelve are far apart
/// in hue or brightness, so two players rarely end up looking alike on the map.
pub const PALETTE: [(&str, &str, Rgb); 12] = [
    ("blue", "BLUE", Rgb::new(70, 170, 255)),
    ("orange", "ORANGE", Rgb::new(255, 140, 40)),
    ("green", "GREEN", Rgb::new(80, 220, 120)),
    ("purple", "PURPLE", Rgb::new(200, 110, 255)),
    ("gold", "GOLD", Rgb::new(255, 220, 60)),
    ("cyan", "CYAN", Rgb::new(60, 230, 230)),
    ("pink", "PINK", Rgb::new(255, 110, 180)),
    ("coral", "CORAL", Rgb::new(255, 95, 95)),
    ("red", "RED", Rgb::new(225, 35, 45)),
    ("lime", "LIME", Rgb::new(175, 240, 60)),
    ("white", "WHITE", Rgb::new(240, 240, 240)),
    ("brown", "BROWN", Rgb::new(185, 125, 70)),
];

/// `PALETTE` index of an ini value (`auto` and unknown names = None).
pub fn palette_index(value: &str) -> Option<usize> {
    let v = value.trim();
    PALETTE.iter().position(|(name, _, _)| name.eq_ignore_ascii_case(v))
}

#[derive(Debug, Clone)]
pub struct ModConfig {
    pub max_players: usize,
    pub money_mode: MoneyMode,
    /// Used when `money_mode = per_player` (D-23): 0..=100, default 50 (75% of a solo grant each).
    /// `0` = vanilla 2P (50% each), `100` = full solo grant each (100%).
    pub coop_bonus_percent: u8,
    /// Co-op bonus on skill points (T-129, D-38): 0..=100, default 25. Each player's SP total is
    /// `max(vanilla half, round(T * 0.5 * (1 + b / 100)))` of the solo total T, in every money
    /// mode. `0` = exactly vanilla 2P (host rounds up, guests round down).
    pub sp_coop_bonus_percent: u8,
    pub extra_player_bonus: f32,
    pub fixed_per_player_share: f32,
    pub money_multiplier: f32,
    pub money_rescale: MoneyRescale,
    pub carry_share: CarryShare,
    pub ownership_mode: OwnershipMode,
    pub debug_log: bool,
    pub allow_unknown_build: bool,
    /// Start before the game's own code (`early_init`): hooks, then `mods/*.dll` and
    /// `scripts/*.asi`, on the game's main thread at its entry point. false = on a thread of its
    /// own beside the game, as v0.1.0 did.
    pub early_start: bool,
    /// Move an away (parked) player's reprice share off the host during zone rebuild, plot pick,
    /// and guest-batch brackets (`[advanced] away_reprice_credit`, default `false`). Off by
    /// default because vanilla's Ctrl+Z undo and touch-guard undo restore the host's money from
    /// vanilla's own records without reversing a moved away share; with it `false` the host keeps
    /// an away share as in v0.1.4.
    pub away_reprice_credit: bool,
    /// Default colour of each player slot (p1 = host, p2 = first guest, ...): used for a player
    /// who keeps `mine = auto`, and for any player whose own colour has not arrived yet.
    pub player_colors: [Rgb; MAX_SUPPORTED_PLAYERS],
    /// This player's own colour, an index into `PALETTE` (`[colors] mine`); None = `auto`, the
    /// colour of the slot this player has in the session. Sent to everyone in co-op (T-10).
    pub my_color: Option<usize>,
    /// TCP keepalive on co-op sockets: idle time before the first probe, in ms (0 = off).
    /// Windows sends 10 probes, so a silent drop is noticed after about idle + 10 * interval.
    pub keepalive_idle_ms: u32,
    /// TCP keepalive probe interval in ms.
    pub keepalive_interval_ms: u32,
    /// During a battle: a player whose lockstep this machine is waiting on and from whom nothing
    /// arrived for this long is treated as gone (0 = off). Catches a frozen or silently dropped
    /// player that TCP keepalive misses because the other side keeps sending.
    pub battle_stall_timeout_ms: u32,
    /// During a battle: a player that has not sealed any tick of it yet is still loading it. It
    /// is not held to `battle_stall_timeout_ms`, only to this (0 = wait as long as it takes; its
    /// connection dropping still ends the wait). Review finding 13.
    pub battle_load_timeout_ms: u32,
    /// Host: a connection that took a player slot and has not said Hello after this long is
    /// dropped, so a stuck join does not keep the slot (0 = never). Review finding 7.
    pub hello_timeout_ms: u32,
    /// Steam: how long a new Steam connection may take to set up before it fails
    /// (`k_ESteamNetworkingConfig_TimeoutInitial`, Steam's default 10 000 ms). Real Steam took
    /// up to 7.1 s to deliver a guest's session request (T-101), so the default is raised.
    /// 0 = leave Steam's own value.
    pub steam_connect_timeout_ms: u32,
    /// Co-op saves (v0.1.3, host setting): match players to their saved builds and money by a
    /// stable player ID (SteamID64 over Steam, `[identity] player_id` over direct IP). false =
    /// by join order, as before.
    pub player_ids: bool,
    /// A player whose ID is not in the save: takes over an absent saved player, or starts fresh.
    pub unknown_players: crate::coop_book::UnknownPlayers,
    pub absent_builds: AbsentBuildsMode,
    pub absent_money: AbsentMoneyMode,
    pub start_save_solo: StartSaveSolo,
    /// This player's own ID for direct-IP co-op (`[identity] player_id`, 32 hex digits), made once
    /// on first launch. Never synced as a setting; sent in the mod's hello.
    pub player_id: Option<u128>,
}

impl Default for ModConfig {
    fn default() -> Self {
        Self {
            max_players: 4,
            money_mode: MoneyMode::PerPlayer,
            coop_bonus_percent: 50,
            sp_coop_bonus_percent: 25,
            extra_player_bonus: 0.50,
            fixed_per_player_share: 0.50,
            money_multiplier: 1.0,
            money_rescale: MoneyRescale::Recompute,
            carry_share: CarryShare::VanillaHalf,
            ownership_mode: OwnershipMode::PerPlayer,
            debug_log: true,
            allow_unknown_build: false,
            early_start: true,
            away_reprice_credit: false,
            player_colors: [
                Rgb::new(70, 170, 255),  // P1 Host: Blue (vanilla)
                Rgb::new(255, 140, 40),  // P2 Guest 1: Orange (vanilla)
                Rgb::new(80, 220, 120),  // P3 Guest 2: Green
                Rgb::new(200, 110, 255), // P4 Guest 3: Purple
                Rgb::new(255, 220, 60),  // P5 Guest 4: Gold
                Rgb::new(60, 230, 230),  // P6 Guest 5: Cyan
                Rgb::new(255, 110, 180), // P7 Guest 6: Pink
                Rgb::new(255, 95, 95),   // P8 Guest 7: Coral
            ],
            my_color: None,
            keepalive_idle_ms: 5000,
            keepalive_interval_ms: 1000,
            battle_stall_timeout_ms: 30_000,
            battle_load_timeout_ms: 0,
            hello_timeout_ms: 120_000,
            steam_connect_timeout_ms: 30_000,
            player_ids: true,
            unknown_players: crate::coop_book::UnknownPlayers::TakeOver,
            absent_builds: AbsentBuildsMode::HostControls,
            absent_money: AbsentMoneyMode::Wait,
            start_save_solo: StartSaveSolo::Vanilla2p,
            player_id: None,
        }
    }
}

pub const DEFAULT_CONFIG_INI: &str = r#"# Zombies Aren't Real -- More Players Co-op Mod (mods/configs/zar-more-players.ini)
# winhttp.dll goes beside zombies-arent-real.exe; this file lives in mods/configs/ (created on first launch).
# Remove winhttp.dll at any time to return to 100% vanilla with no save impact.
# Host settings automatically sync to all connected guests.

[coop]
# Maximum players allowed in a co-op lobby (2 to 8). Default: 4
max_players = 4

# Ownership mode during planning:
#   per_player = each player owns their own walls/zones/units (like vanilla 2P): only the builder
#                can move or sell them, and each player's money is their own
#   shared     = guests can also move or sell each other's builds; a sale's refund always goes
#                back to the player who paid for it (no money moves between wallets)
ownership_mode = per_player

[economy]
# How stage money is set in co-op (final per-player share is capped at 100% of a solo grant,
# because the game clamps each player's planning money every frame to the solo grant cap):
#   per_player       = every player gets a fixed share of the solo stage grant:
#                      50% * (1 + coop_bonus_percent / 100). Joining or leaving never changes
#                      anyone else's money.
#   scaled           = total budget = (1.0 + extra_player_bonus * (N - 1)), split evenly across N players
#   equal_split      = strict vanilla 100% / N per player (50% each for 2P, 33.3% each for 3P, 25% each for 4P)
#   fixed_per_player = every player gets fixed_per_player_share of the stage budget
money_mode = per_player

# Used when money_mode = per_player (0 to 100, default 50):
#   0   = vanilla 2-player (50% of a solo grant each)
#   50  = +50% co-op bonus (75% of a solo grant each)
#   100 = full solo grant each (100% each)
coop_bonus_percent = 50

# Co-op bonus on skill points (SP), in every money mode (0 to 100, default 25). Each player gets
# 50% * (1 + sp_coop_bonus_percent / 100) of a solo player's SP, rounded, never less than vanilla:
#   0   = vanilla 2-player (half each: the host rounds up, guests round down)
#   25  = 62.5% of a solo player's SP each
#   100 = a solo player's SP each
# The host's value counts; a guest with an older mod version keeps vanilla SP.
sp_coop_bonus_percent = 25

# Used when money_mode = scaled:
#   0.50 (default) = +50% stage budget per extra player (2P: 75% each / 150% total; 3P: 66.7% each / 200% total; 4P: 62.5% each / 250% total)
#   0.25           = +25% stage budget per extra player (2P: 62.5% each / 125% total; 3P: 50% each / 150% total; 4P: 43.75% each / 175% total)
#   0.00           = same as equal_split (100% total)
extra_player_bonus = 0.50

# Used when money_mode = fixed_per_player (e.g. 0.50 = half, 1.00 = full budget each)
fixed_per_player_share = 0.50

# Global multiplier applied on top of co-op stage money (1.0 = normal, 1.25 = +25% more).
# The final per-player share is always capped at 1.0 (100% of a solo grant) to stay under the
# game's per-frame planning money cap.
money_multiplier = 1.00

# When a player joins or leaves during planning (ignored when money_mode = per_player):
#   recompute = everyone's stage money is rescaled to the new player count (the team total always
#               matches the formula above; someone who already spent can go below zero)
#   keep      = players keep what they started with; only the new player gets the new share
money_rescale = recompute

# The host's savings carried from solo play when a co-op stage starts. The team gets them once:
# the host keeps a share and the guests split the rest equally.
#   vanilla_half = the host keeps half, the guests split the other half (2 players: vanilla)
#   one_over_n   = everyone gets 1/N
#   keep_all     = the host keeps all of it, the guests get none
carry_share = vanilla_half

[colors]
# Your own colour in co-op: your cursor and name label on the other players' screens, and your
# builds in Ownership View (Shift+V). Everyone in the session sees the colour you pick here.
#   auto = the default colour of your player slot below (p1 = host, p2 = first guest, ...)
#   or one of: blue, orange, green, purple, gold, cyan, pink, coral, red, lime, white, brown
# Also on Settings > MODS > MORE PLAYERS ("My colour"), which a guest can change too.
mine = auto
# Default colour of each player slot (R G B, 0-255), for players who keep "auto"
p1 = 70 170 255
p2 = 255 140 40
p3 = 80 220 120
p4 = 200 110 255
p5 = 255 220 60
p6 = 60 230 230
p7 = 255 110 180
p8 = 255 95 95

[network]
# TCP keepalive on direct (IP) co-op connections, so a player whose connection drops without
# closing (cable pulled, Wi-Fi lost) is treated as having left instead of freezing the battle.
# A dead connection is noticed after about keepalive_idle_ms + 10 * keepalive_interval_ms.
# keepalive_idle_ms = 0 turns it off.
keepalive_idle_ms = 5000
keepalive_interval_ms = 1000
# During a battle, a player everyone is waiting on who has sent nothing for this many ms is
# treated as having left, so the others can play on (direct and Steam co-op). 0 turns it off.
battle_stall_timeout_ms = 30000
# A player still loading the battle (nothing of it sent yet) is waited for this many ms before it
# is treated as having left. 0 = wait as long as it takes (a dropped connection still counts).
battle_load_timeout_ms = 0
# Host: a connection that has not finished joining (no Hello from its game) after this many ms is
# dropped, so it does not keep a player slot. 0 = never.
hello_timeout_ms = 120000
# Steam co-op: how long a new connection may take to set up before it fails (Steam's own default
# is 10000). Joining over Steam has taken up to 7 seconds. 0 = leave Steam's value.
steam_connect_timeout_ms = 30000

[saves]
# Per-player co-op saves (the host's settings count). The mod keeps who built what and each
# player's money beside the game's save (mods/saves/), so a co-op game can be continued with the
# same, fewer, more or different players.
# player_ids = on: players are matched to their own saved builds and money by a stable ID (their
#   SteamID over Steam, [identity] player_id below over direct IP), whatever order they join in.
#   off: matched by join order (the first guest gets the first guest's builds, ...).
player_ids = on
# A player whose ID is not in the save:
#   take_over = takes over the builds and money of a saved player who is not here (lowest first)
#   fresh     = starts with the normal stage money for the new player count
unknown_players = take_over
# Saved players' builds when they are not here:
#   host_controls = the host can upgrade, move and sell their builds (guests cannot); upgrades and
#                   moves stay theirs when they return; selling splits the refund among the team
#   locked        = their builds stay on the map, locked for everyone (alias: keep)
absent_builds = host_controls
# Saved players' money when they are not here:
#   wait            = their saved money waits in the save until they come back
#   share_with_team = their saved money is shared equally among the players here (alias: refund_to_team)
absent_money = wait
# What a results-screen save keeps as the host's carried money for a game WITHOUT this mod:
#   vanilla_2p = the host's own leftover (removing the mod never creates money; a solo continue
#                loses the guests' leftovers)
#   fair       = the whole team's leftover (right for a solo continue; a vanilla 2-player host
#                then starts with more than its own share)
start_save_solo = vanilla_2p

[identity]
# This player's own ID for direct-IP co-op saves (made on first launch). Keep it to keep your
# builds in co-op saves; delete the line to become a new player.

[debug]
# Write a diagnostic log to mods/logs/zar-more-players-<pid>.log (the newest 10 are kept)
debug_log = true

[advanced]
# The mod only patches game builds it was made for. After a game update it stays off until it is
# updated. true = try anyway on an unknown build if every code signature still matches (at your own risk).
allow_unknown_build = false
# true = start the mod (its hooks, then mods/*.dll and scripts/*.asi) before the game's own code
# runs, like Ultimate ASI Loader does. false = start it on a thread of its own beside the game
# (how v0.1.0 started; .asi plugins then start while the game is already running).
early_start = true
# Move an away (parked) player's reprice share from the host's cash to their parked money when a
# zone rebuild, plot pick, or guest batch reprices away units under absent_builds = host_controls.
# Off by default: vanilla's Ctrl+Z undo and touch-guard undo restore the host's money from
# vanilla's own records without reversing a moved away share, which can create or destroy money.
# When false, the host keeps an away reprice share (as in v0.1.4).
away_reprice_credit = false
"#;

impl ModConfig {
    /// Compute per-player stage money grant fraction for `player_count` connected players.
    ///
    /// Clamped to at most `1.0` (100% of a solo grant) across every mode: the game clamps each
    /// player's planning money every frame to the sum of the solo stage grants so far, so any
    /// share above `1.0` can be silently cut by the game.
    pub fn per_player_grant_share(&self, player_count: usize) -> f32 {
        let n = player_count.clamp(1, MAX_SUPPORTED_PLAYERS) as f32;
        if player_count <= 1 {
            return 1.0;
        }
        let base_share = match self.money_mode {
            MoneyMode::PerPlayer => {
                0.5 * (1.0 + f32::from(self.coop_bonus_percent.min(100)) / 100.0)
            }
            MoneyMode::EqualSplit => 1.0 / n,
            MoneyMode::FixedPerPlayer => self.fixed_per_player_share.clamp(0.05, 5.0),
            MoneyMode::Scaled => {
                let extra = (n - 1.0).max(0.0);
                let total = (1.0 + self.extra_player_bonus.max(0.0) * extra).max(0.1);
                total / n
            }
        };
        (base_share * self.money_multiplier.clamp(0.05, 10.0)).clamp(0.01, 1.0)
    }

    /// True when joining, leaving, or continuing at a different player count should rescale other
    /// players' stage money (F10, D-23: never under `MoneyMode::PerPlayer` or `MoneyRescale::Keep`).
    pub fn should_rescale(&self) -> bool {
        self.money_rescale == MoneyRescale::Recompute && self.money_mode != MoneyMode::PerPlayer
    }

    /// The colour player `pid` shows as when it keeps `auto` (its slot's default).
    pub fn slot_color(&self, pid: u8) -> Rgb {
        self.player_colors[(pid as usize).min(MAX_SUPPORTED_PLAYERS - 1)]
    }

    /// This player's own colour while it has slot `my_id`: the one picked, else the slot default.
    pub fn my_rgb(&self, my_id: u8) -> Rgb {
        match self.my_color {
            Some(i) if i < PALETTE.len() => PALETTE[i].2,
            _ => self.slot_color(my_id),
        }
    }

    /// The ini value of `my_color` (`auto` or a palette name).
    pub fn my_color_value(&self) -> &'static str {
        match self.my_color {
            Some(i) if i < PALETTE.len() => PALETTE[i].0,
            _ => "auto",
        }
    }

    /// Share of the host's solo-earned carried money the host keeps in co-op (vanilla passes 0.5).
    pub fn per_player_carry_share(&self, player_count: usize) -> f32 {
        let n = player_count.clamp(1, MAX_SUPPORTED_PLAYERS) as f32;
        match self.carry_share {
            CarryShare::VanillaHalf => 0.5,
            CarryShare::OneOverN => 1.0 / n,
            CarryShare::KeepAll => 1.0,
        }
    }

    /// The host's own part of its carried savings as vanilla's stage cash works it out (rounded up).
    pub fn host_carry_kept(savings: f32, share: f32) -> f32 {
        (f64::from(savings) * f64::from(share)).ceil() as f32
    }

    /// What each guest gets of the host's solo savings `savings` when a co-op stage starts with
    /// `player_count` players. The team gets the savings once: the host keeps its share
    /// (`per_player_carry_share`) and the guests split the rest equally. `vanilla_partner` is what
    /// vanilla gives its one partner (the savings minus vanilla's rounded half), so `vanilla_half`
    /// with 2 players is exactly vanilla.
    pub fn guest_carry(&self, savings: f32, vanilla_partner: f32, player_count: usize) -> f32 {
        let n = player_count.clamp(1, MAX_SUPPORTED_PLAYERS);
        if n < 2 {
            return vanilla_partner;
        }
        let guests = (n - 1) as f32;
        let out = match self.carry_share {
            CarryShare::VanillaHalf => vanilla_partner / guests,
            // What the host's stage cash gives the host: vanilla rounds its carry term up (seen
            // live: 3111 x f32 1/3 = 1037.00003 gave the host 1038), so the guests split the rest.
            _ => (savings - Self::host_carry_kept(savings, self.per_player_carry_share(n))) / guests,
        };
        out.max(0.0)
    }

    /// One-time v0.1.3 migration for an ini written by an older version (no `coop_bonus_percent`
    /// key): if `[economy]` still has the untouched old defaults (`money_mode = scaled`,
    /// `extra_player_bonus = 0.50`, `money_multiplier = 1.00`), switch once to
    /// `money_mode = per_player` and write `coop_bonus_percent = 50` via `ini_edit::set`, keeping
    /// comments and formatting. Any other mode, bonus, or multiplier is left untouched.
    pub fn migrate_ini_text(text: &str) -> Option<String> {
        if crate::ini_edit::get(text, "economy", "coop_bonus_percent").is_some() {
            return None;
        }
        let mode = crate::ini_edit::get(text, "economy", "money_mode")?;
        if !mode.eq_ignore_ascii_case("scaled") {
            return None;
        }
        let parsed = Self::parse(text);
        if (parsed.extra_player_bonus - 0.50).abs() > 1e-4
            || (parsed.money_multiplier - 1.00).abs() > 1e-4
        {
            return None;
        }
        let updated = crate::ini_edit::set(text, "economy", "money_mode", "per_player");
        let updated = crate::ini_edit::set(&updated, "economy", "coop_bonus_percent", "50");
        Some(updated)
    }

    pub fn load_or_create(game_dir: &Path) -> Self {
        let path: PathBuf = crate::paths::config_path(game_dir);
        if !path.exists() {
            let _ = fs::write(&path, DEFAULT_CONFIG_INI);
        }
        let mut cfg = match crate::ini_edit::read_file(&path) {
            Ok(Some(text)) => {
                if let Some(migrated) = Self::migrate_ini_text(&text) {
                    if crate::ini_edit::write_file_atomic(&path, &migrated).is_ok() {
                        *MIGRATION_NOTE.lock().unwrap_or_else(|e| e.into_inner()) = Some(
                            "Migrated zar-more-players.ini: untouched old defaults (money_mode = scaled, extra_player_bonus = 0.50, money_multiplier = 1.00) switched to money_mode = per_player (coop_bonus_percent = 50)."
                                .to_string(),
                        );
                        Self::parse(&migrated)
                    } else {
                        Self::parse(&text)
                    }
                } else {
                    Self::parse(&text)
                }
            }
            _ => Self::default(),
        };
        if cfg.player_id.is_none() {
            // The ID is made once and kept in the player's own ini (D-12). A file that can't be
            // written keeps a per-launch ID (logged by the caller as "no saved ID").
            let id = new_player_id();
            let text = format!("{id:032x}");
            if crate::ini_edit::set_in_file(&path, "identity", "player_id", &text, DEFAULT_CONFIG_INI).is_ok() {
                cfg.player_id = Some(id);
            }
        }
        cfg
    }

    pub fn parse(text: &str) -> Self {
        let mut cfg = Self::default();
        let mut section = String::new();
        let mut absent_money_explicit = false;
        for raw_line in text.lines() {
            let line = raw_line.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                section = line[1..line.len() - 1].trim().to_ascii_lowercase();
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            match (section.as_str(), key.as_str()) {
                ("coop", "max_players") => {
                    if let Ok(n) = val.parse::<usize>() {
                        cfg.max_players = n.clamp(2, MAX_SUPPORTED_PLAYERS);
                    }
                }
                ("coop", "ownership_mode") => {
                    cfg.ownership_mode = match val.to_ascii_lowercase().as_str() {
                        "shared" => OwnershipMode::Shared,
                        _ => OwnershipMode::PerPlayer,
                    };
                }
                ("economy", "money_mode") => {
                    cfg.money_mode = match val.to_ascii_lowercase().as_str() {
                        "scaled" => MoneyMode::Scaled,
                        "equal_split" | "equal" => MoneyMode::EqualSplit,
                        "fixed_per_player" | "fixed" => MoneyMode::FixedPerPlayer,
                        _ => MoneyMode::PerPlayer,
                    };
                }
                ("economy", "coop_bonus_percent") => {
                    if let Ok(f) = val.parse::<f32>()
                        && f.is_finite()
                    {
                        cfg.coop_bonus_percent = f.round().clamp(0.0, 100.0) as u8;
                    }
                }
                ("economy", "sp_coop_bonus_percent") => {
                    if let Ok(f) = val.parse::<f32>()
                        && f.is_finite()
                    {
                        cfg.sp_coop_bonus_percent = f.round().clamp(0.0, 100.0) as u8;
                    }
                }
                ("economy", "extra_player_bonus") => {
                    if let Ok(f) = val.parse::<f32>() {
                        cfg.extra_player_bonus = f.clamp(0.0, 4.0);
                    }
                }
                ("economy", "fixed_per_player_share") => {
                    if let Ok(f) = val.parse::<f32>() {
                        cfg.fixed_per_player_share = f.clamp(0.05, 5.0);
                    }
                }
                ("economy", "money_multiplier") => {
                    if let Ok(f) = val.parse::<f32>() {
                        cfg.money_multiplier = f.clamp(0.05, 10.0);
                    }
                }
                ("economy", "money_rescale") => {
                    cfg.money_rescale = match val.to_ascii_lowercase().as_str() {
                        "keep" => MoneyRescale::Keep,
                        _ => MoneyRescale::Recompute,
                    };
                }
                ("economy", "carry_share") => {
                    cfg.carry_share = match val.to_ascii_lowercase().as_str() {
                        "one_over_n" | "1/n" => CarryShare::OneOverN,
                        "keep_all" => CarryShare::KeepAll,
                        _ => CarryShare::VanillaHalf,
                    };
                }
                ("advanced", "allow_unknown_build") => {
                    cfg.allow_unknown_build = matches!(val.to_ascii_lowercase().as_str(), "true" | "1" | "yes");
                }
                ("advanced", "early_start") => {
                    cfg.early_start = !matches!(val.to_ascii_lowercase().as_str(), "false" | "0" | "no" | "off");
                }
                ("advanced", "away_reprice_credit") => {
                    cfg.away_reprice_credit = matches!(val.to_ascii_lowercase().as_str(), "true" | "1" | "yes");
                }
                ("network", "keepalive_idle_ms") => {
                    if let Ok(n) = val.parse::<u32>() {
                        cfg.keepalive_idle_ms = n.min(600_000);
                    }
                }
                ("network", "battle_stall_timeout_ms") => {
                    if let Ok(n) = val.parse::<u32>() {
                        cfg.battle_stall_timeout_ms = if n == 0 { 0 } else { n.clamp(5_000, 600_000) };
                    }
                }
                ("network", "battle_load_timeout_ms") => {
                    if let Ok(n) = val.parse::<u32>() {
                        cfg.battle_load_timeout_ms = if n == 0 { 0 } else { n.clamp(30_000, 3_600_000) };
                    }
                }
                ("network", "steam_connect_timeout_ms") => {
                    if let Ok(n) = val.parse::<u32>() {
                        cfg.steam_connect_timeout_ms = if n == 0 { 0 } else { n.clamp(10_000, 120_000) };
                    }
                }
                ("network", "hello_timeout_ms") => {
                    if let Ok(n) = val.parse::<u32>() {
                        cfg.hello_timeout_ms = if n == 0 { 0 } else { n.clamp(10_000, 3_600_000) };
                    }
                }
                ("network", "keepalive_interval_ms") => {
                    if let Ok(n) = val.parse::<u32>() {
                        cfg.keepalive_interval_ms = n.clamp(100, 60_000);
                    }
                }
                ("saves", "player_ids") => {
                    cfg.player_ids = !matches!(val.to_ascii_lowercase().as_str(), "off" | "false" | "0" | "no");
                }
                ("saves", "unknown_players") => {
                    cfg.unknown_players = match val.to_ascii_lowercase().as_str() {
                        "fresh" => crate::coop_book::UnknownPlayers::Fresh,
                        _ => crate::coop_book::UnknownPlayers::TakeOver,
                    };
                }
                ("saves", "absent_builds") => {
                    match val.to_ascii_lowercase().as_str() {
                        "locked" | "keep" => cfg.absent_builds = AbsentBuildsMode::Locked,
                        // Legacy v0.1.3-pre value: `absent_builds = refund_to_team` moved to
                        // `absent_money = share_with_team`, leaving `absent_builds` at its default.
                        "refund_to_team" => {
                            cfg.absent_builds = AbsentBuildsMode::HostControls;
                            if !absent_money_explicit {
                                cfg.absent_money = AbsentMoneyMode::ShareWithTeam;
                            }
                        }
                        _ => cfg.absent_builds = AbsentBuildsMode::HostControls,
                    }
                }
                ("saves", "absent_money") => {
                    absent_money_explicit = true;
                    cfg.absent_money = match val.to_ascii_lowercase().as_str() {
                        "share_with_team" | "refund_to_team" => AbsentMoneyMode::ShareWithTeam,
                        _ => AbsentMoneyMode::Wait,
                    };
                }
                ("saves", "start_save_solo") => {
                    cfg.start_save_solo = match val.to_ascii_lowercase().as_str() {
                        "fair" => StartSaveSolo::Fair,
                        _ => StartSaveSolo::Vanilla2p,
                    };
                }
                ("identity", "player_id") => {
                    let v = val.trim();
                    if v.len() == 32 && v.bytes().all(|b| b.is_ascii_hexdigit()) {
                        cfg.player_id = u128::from_str_radix(v, 16).ok().filter(|&id| id != 0);
                    }
                }
                ("debug", "debug_log") => {
                    cfg.debug_log = matches!(val.to_ascii_lowercase().as_str(), "true" | "1" | "yes");
                }
                ("colors", "mine") => {
                    cfg.my_color = palette_index(val);
                }
                ("colors", key_name) if key_name.starts_with('p') => {
                    if let Ok(idx) = key_name[1..].parse::<usize>() {
                        if (1..=MAX_SUPPORTED_PLAYERS).contains(&idx) {
                            let parts: Vec<u8> = val
                                .split_whitespace()
                                .filter_map(|p| p.parse::<u8>().ok())
                                .collect();
                            if parts.len() >= 3 {
                                cfg.player_colors[idx - 1] = Rgb::new(parts[0], parts[1], parts[2]);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        cfg
    }
}

/// A new random 128-bit player ID (never 0). `RandomState` keys come from the OS random source;
/// the process id, time and a counter are mixed in so two IDs made at once differ.
pub fn new_player_id() -> u128 {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let half = |salt: u64| {
        let mut h = RandomState::new().build_hasher();
        h.write_u128(nanos);
        h.write_u32(std::process::id());
        h.write_u64(n);
        h.write_u64(salt);
        h.finish()
    };
    let id = (u128::from(half(1)) << 64) | u128::from(half(2));
    if id == 0 { 1 } else { id }
}

/// The ini value of each co-op save setting (`[saves]`).
pub fn saves_values(cfg: &ModConfig) -> [(&'static str, &'static str); 5] {
    [
        ("player_ids", if cfg.player_ids { "on" } else { "off" }),
        (
            "unknown_players",
            match cfg.unknown_players {
                crate::coop_book::UnknownPlayers::TakeOver => "take_over",
                crate::coop_book::UnknownPlayers::Fresh => "fresh",
            },
        ),
        (
            "absent_builds",
            match cfg.absent_builds {
                AbsentBuildsMode::HostControls => "host_controls",
                AbsentBuildsMode::Locked => "locked",
            },
        ),
        (
            "absent_money",
            match cfg.absent_money {
                AbsentMoneyMode::Wait => "wait",
                AbsentMoneyMode::ShareWithTeam => "share_with_team",
            },
        ),
        (
            "start_save_solo",
            match cfg.start_save_solo {
                StartSaveSolo::Fair => "fair",
                StartSaveSolo::Vanilla2p => "vanilla_2p",
            },
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saves_settings_and_identity() {
        let d = ModConfig::parse(DEFAULT_CONFIG_INI);
        // D-17 / D-24 defaults: IDs on, take over, host_controls, wait, vanilla_2p.
        assert!(d.player_ids);
        assert_eq!(d.unknown_players, crate::coop_book::UnknownPlayers::TakeOver);
        assert_eq!(d.absent_builds, AbsentBuildsMode::HostControls);
        assert_eq!(d.absent_money, AbsentMoneyMode::Wait);
        assert_eq!(d.start_save_solo, StartSaveSolo::Vanilla2p);
        assert_eq!(d.player_id, None);
        let c = ModConfig::parse(
            "[saves]\nplayer_ids = off\nunknown_players = fresh\nabsent_builds = locked\nabsent_money = share_with_team\nstart_save_solo = fair\n[identity]\nplayer_id = 0123456789abcdefFEDCBA9876543210\n",
        );
        assert!(!c.player_ids);
        assert_eq!(c.unknown_players, crate::coop_book::UnknownPlayers::Fresh);
        assert_eq!(c.absent_builds, AbsentBuildsMode::Locked);
        assert_eq!(c.absent_money, AbsentMoneyMode::ShareWithTeam);
        assert_eq!(c.start_save_solo, StartSaveSolo::Fair);
        assert_eq!(c.player_id, Some(0x0123_4567_89ab_cdef_fedc_ba98_7654_3210));
        assert_eq!(
            saves_values(&c).map(|(_, v)| v),
            ["off", "fresh", "locked", "share_with_team", "fair"]
        );
        assert_eq!(
            saves_values(&d).map(|(_, v)| v),
            ["on", "take_over", "host_controls", "wait", "vanilla_2p"]
        );
        // Aliases: keep -> Locked, absent_builds = refund_to_team -> absent_money = ShareWithTeam
        // (with absent_builds at default HostControls), absent_money = refund_to_team -> ShareWithTeam,
        // removed give_host -> default HostControls.
        assert_eq!(ModConfig::parse("[saves]\nabsent_builds = keep\n").absent_builds, AbsentBuildsMode::Locked);
        assert_eq!(ModConfig::parse("[saves]\nabsent_builds = give_host\n").absent_builds, AbsentBuildsMode::HostControls);
        let legacy_ref = ModConfig::parse("[saves]\nabsent_builds = refund_to_team\n");
        assert_eq!(legacy_ref.absent_builds, AbsentBuildsMode::HostControls);
        assert_eq!(legacy_ref.absent_money, AbsentMoneyMode::ShareWithTeam);
        // Explicit absent_money overrides legacy absent_builds = refund_to_team in either order.
        let explicit_after = ModConfig::parse("[saves]\nabsent_builds = refund_to_team\nabsent_money = wait\n");
        assert_eq!((explicit_after.absent_builds, explicit_after.absent_money), (AbsentBuildsMode::HostControls, AbsentMoneyMode::Wait));
        let explicit_before = ModConfig::parse("[saves]\nabsent_money = wait\nabsent_builds = refund_to_team\n");
        assert_eq!((explicit_before.absent_builds, explicit_before.absent_money), (AbsentBuildsMode::HostControls, AbsentMoneyMode::Wait));
        assert_eq!(ModConfig::parse("[saves]\nabsent_money = refund_to_team\n").absent_money, AbsentMoneyMode::ShareWithTeam);
        // A malformed or zero ID is no ID (a new one is made).
        for bad in ["123", "zz23456789abcdeffedcba9876543210", "00000000000000000000000000000000"] {
            assert_eq!(ModConfig::parse(&format!("[identity]\nplayer_id = {bad}\n")).player_id, None, "{bad}");
        }
        // New IDs differ and are never 0.
        let (a, b) = (new_player_id(), new_player_id());
        assert!(a != 0 && b != 0 && a != b);
    }

    #[test]
    fn a_new_ini_gets_a_player_id_once() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("zar-cfg-{}-{nanos}", std::process::id()));
        crate::paths::prepare(&dir);
        let first = ModConfig::load_or_create(&dir);
        let id = first.player_id.expect("an ID is made on first launch");
        // Kept: the next launch reads the same one.
        assert_eq!(ModConfig::load_or_create(&dir).player_id, Some(id));
        let text = std::fs::read_to_string(crate::paths::config_path(&dir)).unwrap();
        assert!(text.contains(&format!("player_id = {id:032x}")));
        // The shipped settings are still all there.
        assert_eq!(ModConfig::parse(&text).max_players, 4);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_per_player_mode_and_bonus() {
        let cfg = ModConfig::default();
        assert_eq!(cfg.money_mode, MoneyMode::PerPlayer);
        assert_eq!(cfg.coop_bonus_percent, 50);
        assert!(!cfg.should_rescale());
        // Same 75% share at every player count >= 2.
        for n in 2..=MAX_SUPPORTED_PLAYERS {
            assert!((cfg.per_player_grant_share(n) - 0.75).abs() < 1e-6, "n={n}");
        }
        // 0% bonus = vanilla 2P (50% each), 100% bonus = full solo grant each.
        let van = ModConfig::parse("[economy]\nmoney_mode = per_player\ncoop_bonus_percent = 0\n");
        assert!((van.per_player_grant_share(2) - 0.50).abs() < 1e-6);
        assert!((van.per_player_grant_share(4) - 0.50).abs() < 1e-6);
        let full = ModConfig::parse("[economy]\nmoney_mode = per_player\ncoop_bonus_percent = 100\n");
        assert!((full.per_player_grant_share(2) - 1.0).abs() < 1e-6);
        assert!((full.per_player_grant_share(6) - 1.0).abs() < 1e-6);
        // Out-of-range bonus clamps to 0..=100.
        assert_eq!(ModConfig::parse("[economy]\ncoop_bonus_percent = 250\n").coop_bonus_percent, 100);
        assert_eq!(ModConfig::parse("[economy]\ncoop_bonus_percent = -10\n").coop_bonus_percent, 0);
        // Shipped ini parses to the new default.
        let shipped = ModConfig::parse(DEFAULT_CONFIG_INI);
        assert_eq!(shipped.money_mode, MoneyMode::PerPlayer);
        assert_eq!(shipped.coop_bonus_percent, 50);
    }

    #[test]
    fn sp_coop_bonus_default_parse_and_clamp() {
        // D-38: 25 by default, also for an ini written before the setting existed.
        assert_eq!(ModConfig::default().sp_coop_bonus_percent, 25);
        assert_eq!(ModConfig::parse("[economy]\ncoop_bonus_percent = 50\n").sp_coop_bonus_percent, 25);
        let shipped = ModConfig::parse(DEFAULT_CONFIG_INI);
        assert_eq!(shipped.sp_coop_bonus_percent, 25);
        assert!(DEFAULT_CONFIG_INI.contains("\nsp_coop_bonus_percent = 25\n"));
        // Its own key, independent of the money bonus.
        let c = ModConfig::parse("[economy]\ncoop_bonus_percent = 100\nsp_coop_bonus_percent = 0\n");
        assert_eq!((c.coop_bonus_percent, c.sp_coop_bonus_percent), (100, 0));
        assert_eq!(ModConfig::parse("[economy]\nsp_coop_bonus_percent = 50\n").sp_coop_bonus_percent, 50);
        assert_eq!(ModConfig::parse("[economy]\nsp_coop_bonus_percent = 37.6\n").sp_coop_bonus_percent, 38);
        assert_eq!(ModConfig::parse("[economy]\nsp_coop_bonus_percent = 250\n").sp_coop_bonus_percent, 100);
        assert_eq!(ModConfig::parse("[economy]\nsp_coop_bonus_percent = -10\n").sp_coop_bonus_percent, 0);
        // Junk keeps the default; the key outside [economy] is not it.
        assert_eq!(ModConfig::parse("[economy]\nsp_coop_bonus_percent = lots\n").sp_coop_bonus_percent, 25);
        assert_eq!(ModConfig::parse("[economy]\nsp_coop_bonus_percent = nan\n").sp_coop_bonus_percent, 25);
        assert_eq!(ModConfig::parse("[coop]\nsp_coop_bonus_percent = 80\n").sp_coop_bonus_percent, 25);
    }

    #[test]
    fn share_capped_at_solo_grant_across_all_modes() {
        let pp = ModConfig::parse("[economy]\nmoney_mode = per_player\ncoop_bonus_percent = 80\nmoney_multiplier = 2.0\n");
        assert!((pp.per_player_grant_share(3) - 1.0).abs() < 1e-6);
        let sc = ModConfig::parse("[economy]\nmoney_mode = scaled\nextra_player_bonus = 2.0\nmoney_multiplier = 1.5\n");
        assert!((sc.per_player_grant_share(2) - 1.0).abs() < 1e-6);
        assert!((sc.per_player_grant_share(4) - 1.0).abs() < 1e-6);
        let eq = ModConfig::parse("[economy]\nmoney_mode = equal_split\nmoney_multiplier = 5.0\n");
        assert!((eq.per_player_grant_share(2) - 1.0).abs() < 1e-6);
        let fx = ModConfig::parse("[economy]\nmoney_mode = fixed_per_player\nfixed_per_player_share = 1.5\n");
        assert!((fx.per_player_grant_share(3) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn should_rescale_respects_mode_and_setting() {
        assert!(!ModConfig::default().should_rescale());
        let scaled_recompute = ModConfig::parse("[economy]\nmoney_mode = scaled\nmoney_rescale = recompute\n");
        assert!(scaled_recompute.should_rescale());
        let scaled_keep = ModConfig::parse("[economy]\nmoney_mode = scaled\nmoney_rescale = keep\n");
        assert!(!scaled_keep.should_rescale());
        let eq_recompute = ModConfig::parse("[economy]\nmoney_mode = equal_split\nmoney_rescale = recompute\n");
        assert!(eq_recompute.should_rescale());
    }

    #[test]
    fn scaled_bonus_50pct() {
        let cfg = ModConfig::parse("[economy]\nmoney_mode = scaled\nextra_player_bonus = 0.50\n");
        assert!((cfg.per_player_grant_share(2) - 0.75).abs() < 1e-5);
        assert!((cfg.per_player_grant_share(3) - (2.0 / 3.0)).abs() < 1e-5);
        assert!((cfg.per_player_grant_share(4) - 0.625).abs() < 1e-5);
    }

    #[test]
    fn scaled_bonus_25pct() {
        let cfg = ModConfig::parse("[economy]\nmoney_mode = scaled\nextra_player_bonus = 0.25\n");
        assert!((cfg.per_player_grant_share(2) - 0.625).abs() < 1e-5);
        assert!((cfg.per_player_grant_share(3) - 0.50).abs() < 1e-5);
        assert!((cfg.per_player_grant_share(4) - (1.75 / 4.0)).abs() < 1e-5);
    }

    #[test]
    fn equal_split_and_multiplier() {
        let cfg = ModConfig::parse(
            "[coop]\nmax_players = 6\nownership_mode = shared\n[economy]\nmoney_mode = equal_split\nmoney_multiplier = 1.5\n",
        );
        assert_eq!(cfg.max_players, 6);
        assert_eq!(cfg.ownership_mode, OwnershipMode::Shared);
        assert!((cfg.per_player_grant_share(3) - 0.50).abs() < 1e-5);
    }

    #[test]
    fn rescale_and_carry_settings() {
        let d = ModConfig::default();
        assert_eq!(d.money_rescale, MoneyRescale::Recompute);
        assert!((d.per_player_carry_share(3) - 0.5).abs() < 1e-6);
        let c = ModConfig::parse("[economy]
money_rescale = keep
carry_share = one_over_n
");
        assert_eq!(c.money_rescale, MoneyRescale::Keep);
        assert!((c.per_player_carry_share(4) - 0.25).abs() < 1e-6);
        let k = ModConfig::parse("[economy]
carry_share = keep_all
");
        assert!((k.per_player_carry_share(4) - 1.0).abs() < 1e-6);
        // Bug B (live, 3P, host carrying 3111 solo savings): the team gets the savings once in
        // every mode, and vanilla_half in 2P is vanilla's own split.
        let (s, van) = (3111.0f32, 1555.0f32);
        assert_eq!(d.guest_carry(s, van, 2), van);
        assert_eq!(d.guest_carry(s, van, 3), van / 2.0);
        let kept = |cfg: &ModConfig, n| ModConfig::host_carry_kept(s, cfg.per_player_carry_share(n));
        assert_eq!(kept(&c, 3), 1038.0);
        for (cfg, n, host) in [(&d, 3usize, s - van), (&c, 3, kept(&c, 3)), (&k, 3, s), (&c, 4, kept(&c, 4)), (&k, 2, s)] {
            let team = host + (n - 1) as f32 * cfg.guest_carry(s, van, n);
            assert!((team - s).abs() < 0.01, "{:?} {n}: {team}", cfg.carry_share);
        }
        assert!((c.guest_carry(s, van, 3) - 1036.5).abs() < 0.01);
        assert_eq!(k.guest_carry(s, van, 3), 0.0);
        assert_eq!(c.guest_carry(s, van, 1), van);
        // the shipped ini parses back to the defaults
        let shipped = ModConfig::parse(DEFAULT_CONFIG_INI);
        assert_eq!(shipped.money_rescale, MoneyRescale::Recompute);
        assert_eq!(shipped.carry_share, CarryShare::VanillaHalf);
        assert_eq!((shipped.battle_load_timeout_ms, shipped.hello_timeout_ms), (0, 120_000));
        assert!(shipped.early_start && d.early_start);
        assert!(!ModConfig::parse("[advanced]
early_start = false
").early_start);
    }

    #[test]
    fn colour_config() {
        // The shipped ini: auto, and the eight slot defaults are the first eight palette colours.
        let shipped = ModConfig::parse(DEFAULT_CONFIG_INI);
        assert_eq!(shipped.my_color, None);
        assert_eq!(shipped.my_color_value(), "auto");
        for (i, c) in shipped.player_colors.iter().enumerate() {
            assert_eq!(*c, PALETTE[i].2, "p{}", i + 1);
        }
        // auto = the colour of the slot the player has now.
        assert_eq!(shipped.my_rgb(0), Rgb::new(70, 170, 255));
        assert_eq!(shipped.my_rgb(2), Rgb::new(80, 220, 120));
        // A picked colour, whatever the slot; names are case-blind; unknown = auto.
        let c = ModConfig::parse("[colors]\nmine = Lime\np3 = 1 2 3\n");
        assert_eq!(c.my_color, palette_index("lime"));
        assert_eq!(c.my_rgb(5), Rgb::new(175, 240, 60));
        assert_eq!(c.my_color_value(), "lime");
        assert_eq!(c.slot_color(2), Rgb::new(1, 2, 3));
        assert_eq!(c.slot_color(200), c.player_colors[MAX_SUPPORTED_PLAYERS - 1]);
        assert_eq!(ModConfig::parse("[colors]\nmine = mauve\n").my_color, None);
        // Every palette name parses back to itself, and no two colours are the same.
        for (i, (name, label, rgb)) in PALETTE.iter().enumerate() {
            assert_eq!(palette_index(name), Some(i));
            assert_eq!(label.to_ascii_lowercase(), *name);
            assert!(PALETTE.iter().filter(|p| p.2 == *rgb).count() == 1, "{name}");
        }
    }

    #[test]
    fn load_and_hello_timeouts() {
        let c = ModConfig::parse("[network]
battle_load_timeout_ms = 90000
hello_timeout_ms = 0
");
        assert_eq!((c.battle_load_timeout_ms, c.hello_timeout_ms), (90_000, 0));
        let c = ModConfig::parse("[network]
battle_load_timeout_ms = 5
hello_timeout_ms = 5
");
        assert_eq!((c.battle_load_timeout_ms, c.hello_timeout_ms), (30_000, 10_000));
    }

    #[test]
    fn steam_connect_timeout() {
        assert_eq!(ModConfig::default().steam_connect_timeout_ms, 30_000);
        let get = |v: &str| ModConfig::parse(&format!("[network]\nsteam_connect_timeout_ms = {v}\n")).steam_connect_timeout_ms;
        assert_eq!((get("0"), get("5"), get("45000"), get("999999"), get("x")), (0, 10_000, 45_000, 120_000, 30_000));
    }

    #[test]
    fn config_migration_switches_untouched_old_defaults_once_and_keeps_comments() {
        let old_default = "# player header\r\n[economy]\r\n# mode comment\r\nmoney_mode = scaled  # inline\r\nextra_player_bonus = 0.50\r\nmoney_multiplier = 1.00\r\n";
        let migrated = ModConfig::migrate_ini_text(old_default).expect("untouched old defaults migrate");
        let parsed = ModConfig::parse(&migrated);
        assert_eq!(parsed.money_mode, MoneyMode::PerPlayer);
        assert_eq!(parsed.coop_bonus_percent, 50);
        // Comments, inline comment, and CRLF survive intact.
        assert!(migrated.contains("# player header\r\n"));
        assert!(migrated.contains("# mode comment\r\n"));
        assert!(migrated.contains("money_mode = per_player  # inline\r\n"));
        assert!(migrated.contains("coop_bonus_percent = 50\r\n"));
        // Switches only once: running again is a no-op, even if the player later picks `scaled` again.
        assert_eq!(ModConfig::migrate_ini_text(&migrated), None);
        let player_reverted = crate::ini_edit::set(&migrated, "economy", "money_mode", "scaled");
        assert_eq!(ModConfig::migrate_ini_text(&player_reverted), None);

        // Player choices (different bonus, different multiplier, or different mode) are left alone.
        for custom in [
            "[economy]\nmoney_mode = scaled\nextra_player_bonus = 0.25\nmoney_multiplier = 1.00\n",
            "[economy]\nmoney_mode = scaled\nextra_player_bonus = 0.50\nmoney_multiplier = 1.25\n",
            "[economy]\nmoney_mode = equal_split\nextra_player_bonus = 0.50\nmoney_multiplier = 1.00\n",
            "[economy]\nmoney_mode = fixed_per_player\nfixed_per_player_share = 0.50\n",
            DEFAULT_CONFIG_INI,
        ] {
            assert_eq!(ModConfig::migrate_ini_text(custom), None, "{custom}");
        }

        // End-to-end on disk via `load_or_create`: migrates once, writes ini, emits one log note.
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("zar-mig-{}-{nanos}", std::process::id()));
        crate::paths::prepare(&dir);
        let path = crate::paths::config_path(&dir);
        std::fs::write(&path, old_default).unwrap();
        let _ = take_migration_note();
        let first = ModConfig::load_or_create(&dir);
        assert_eq!(first.money_mode, MoneyMode::PerPlayer);
        assert_eq!(first.coop_bonus_percent, 50);
        let note = take_migration_note().expect("migration note recorded once");
        assert!(note.contains("per_player"), "{note}");
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(on_disk.contains("# player header\r\n"));
        assert!(on_disk.contains("money_mode = per_player  # inline\r\n"));
        // Next launch: no second migration or note.
        let second = ModConfig::load_or_create(&dir);
        assert_eq!(second.money_mode, MoneyMode::PerPlayer);
        assert_eq!(take_migration_note(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn advanced_away_reprice_credit_defaults_false() {
        assert!(!ModConfig::default().away_reprice_credit);
        assert!(!ModConfig::parse(DEFAULT_CONFIG_INI).away_reprice_credit);
        assert!(!ModConfig::parse("").away_reprice_credit);
        for truthy in ["true", "TRUE", "1", "yes", "Yes"] {
            let cfg = ModConfig::parse(&format!("[advanced]\naway_reprice_credit = {truthy}\n"));
            assert!(cfg.away_reprice_credit, "{truthy}");
        }
        for falsy in ["false", "0", "no", "off", "bogus"] {
            let cfg = ModConfig::parse(&format!("[advanced]\naway_reprice_credit = {falsy}\n"));
            assert!(!cfg.away_reprice_credit, "{falsy}");
        }
    }
}
