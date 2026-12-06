use std::fs;
use std::path::{Path, PathBuf};

pub const MAX_SUPPORTED_PLAYERS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoneyMode {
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

/// How much of the host's carried solo savings the host keeps when a co-op stage starts (T2-15).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CarryShare {
    /// Vanilla 2-player behaviour: the host keeps half.
    VanillaHalf,
    /// The host keeps 1/N.
    OneOverN,
    /// The host keeps all of it.
    KeepAll,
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

#[derive(Debug, Clone)]
pub struct ModConfig {
    pub max_players: usize,
    pub money_mode: MoneyMode,
    pub extra_player_bonus: f32,
    pub fixed_per_player_share: f32,
    pub money_multiplier: f32,
    pub money_rescale: MoneyRescale,
    pub carry_share: CarryShare,
    pub ownership_mode: OwnershipMode,
    pub debug_log: bool,
    pub allow_unknown_build: bool,
    pub player_colors: [Rgb; MAX_SUPPORTED_PLAYERS],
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
}

impl Default for ModConfig {
    fn default() -> Self {
        Self {
            max_players: 4,
            money_mode: MoneyMode::Scaled,
            extra_player_bonus: 0.50,
            fixed_per_player_share: 0.50,
            money_multiplier: 1.0,
            money_rescale: MoneyRescale::Recompute,
            carry_share: CarryShare::VanillaHalf,
            ownership_mode: OwnershipMode::PerPlayer,
            debug_log: true,
            allow_unknown_build: false,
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
            keepalive_idle_ms: 5000,
            keepalive_interval_ms: 1000,
            battle_stall_timeout_ms: 30_000,
            battle_load_timeout_ms: 0,
            hello_timeout_ms: 120_000,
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
# How stage money scales with N players in co-op:
#   scaled           = total budget = (1.0 + extra_player_bonus * (N - 1)), split evenly across N players
#   equal_split      = strict vanilla 100% / N per player (50% each for 2P, 33.3% each for 3P, 25% each for 4P)
#   fixed_per_player = every player gets fixed_per_player_share of the stage budget
money_mode = scaled

# Used when money_mode = scaled:
#   0.50 (default) = +50% stage budget per extra player (2P: 75% each / 150% total; 3P: 66.7% each / 200% total; 4P: 62.5% each / 250% total)
#   0.25           = +25% stage budget per extra player (2P: 62.5% each / 125% total; 3P: 50% each / 150% total; 4P: 43.75% each / 175% total)
#   0.00           = same as equal_split (100% total)
extra_player_bonus = 0.50

# Used when money_mode = fixed_per_player (e.g. 0.50 = half, 1.00 = full budget each)
fixed_per_player_share = 0.50

# Global multiplier applied on top of co-op stage money (1.0 = normal, 1.25 = +25% more)
money_multiplier = 1.00

# When a player joins or leaves during planning:
#   recompute = everyone's stage money is rescaled to the new player count (the team total always
#               matches the formula above; someone who already spent can go below zero)
#   keep      = players keep what they started with; only the new player gets the new share
money_rescale = recompute

# Host's carried savings from solo play when a co-op stage starts:
#   vanilla_half = the host keeps half (like vanilla 2-player)
#   one_over_n   = the host keeps 1/N
#   keep_all     = the host keeps all of it
carry_share = vanilla_half

[colors]
# Player colors (R G B, 0-255) for cursors, pings, and Ownership View (Shift+V)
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

[debug]
# Write a diagnostic log to mods/logs/zar-more-players-<pid>.log (the newest 10 are kept)
debug_log = true

[advanced]
# The mod only patches game builds it was made for. After a game update it stays off until it is
# updated. true = try anyway on an unknown build if every code signature still matches (at your own risk).
allow_unknown_build = false
"#;

impl ModConfig {
    /// Compute per-player stage money grant fraction for `player_count` connected players.
    pub fn per_player_grant_share(&self, player_count: usize) -> f32 {
        let n = player_count.clamp(1, MAX_SUPPORTED_PLAYERS) as f32;
        if player_count <= 1 {
            return 1.0;
        }
        let base_share = match self.money_mode {
            MoneyMode::EqualSplit => 1.0 / n,
            MoneyMode::FixedPerPlayer => self.fixed_per_player_share.clamp(0.05, 5.0),
            MoneyMode::Scaled => {
                let extra = (n - 1.0).max(0.0);
                let total = (1.0 + self.extra_player_bonus.max(0.0) * extra).max(0.1);
                total / n
            }
        };
        (base_share * self.money_multiplier.clamp(0.05, 10.0)).max(0.01)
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

    pub fn load_or_create(game_dir: &Path) -> Self {
        let path: PathBuf = crate::paths::config_path(game_dir);
        if !path.exists() {
            let _ = fs::write(&path, DEFAULT_CONFIG_INI);
            return Self::default();
        }
        match fs::read_to_string(&path) {
            Ok(text) => Self::parse(&text),
            Err(_) => Self::default(),
        }
    }

    pub fn parse(text: &str) -> Self {
        let mut cfg = Self::default();
        let mut section = String::new();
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
                        "equal_split" | "equal" => MoneyMode::EqualSplit,
                        "fixed_per_player" | "fixed" => MoneyMode::FixedPerPlayer,
                        _ => MoneyMode::Scaled,
                    };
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
                ("debug", "debug_log") => {
                    cfg.debug_log = matches!(val.to_ascii_lowercase().as_str(), "true" | "1" | "yes");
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_scaled_bonus_50pct() {
        let cfg = ModConfig::default();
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
        // the shipped ini parses back to the defaults
        let shipped = ModConfig::parse(DEFAULT_CONFIG_INI);
        assert_eq!(shipped.money_rescale, MoneyRescale::Recompute);
        assert_eq!(shipped.carry_share, CarryShare::VanillaHalf);
        assert_eq!((shipped.battle_load_timeout_ms, shipped.hello_timeout_ms), (0, 120_000));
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
}
