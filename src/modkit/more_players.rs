//! More Players' own rows on the Mods page.

use std::path::Path;

use super::registry::{Backend, ModEntry, Status};
use super::settings::{parse_choices, Kind, NumFormat, NumberSpec, SettingDef};
use crate::config::{CarryShare, ModConfig, MoneyMode, MoneyRescale, OwnershipMode, DEFAULT_CONFIG_INI};

fn row(section: &str, key: &str, label: &str, kind: Kind, default: &str) -> SettingDef {
    SettingDef {
        section: section.into(),
        key: key.into(),
        label: label.into(),
        kind,
        default: default.into(),
        active_when: None,
    }
}

fn num(min: f64, max: f64, step: f64, decimals: u8, format: NumFormat) -> Kind {
    Kind::Number(NumberSpec { min, max, step, decimals, format })
}

/// The rows, in page order. Ranges stay inside what `ModConfig::parse` accepts.
pub fn settings() -> Vec<SettingDef> {
    let mut bonus = row("economy", "extra_player_bonus", "Bonus per extra player", num(0.0, 2.0, 0.05, 2, NumFormat::PlusPercent), "0.50");
    bonus.active_when = Some(("money_mode".into(), "scaled".into()));
    let mut fixed = row("economy", "fixed_per_player_share", "Money each (fixed)", num(0.05, 2.0, 0.05, 2, NumFormat::Percent), "0.50");
    fixed.active_when = Some(("money_mode".into(), "fixed_per_player".into()));
    vec![
        row("coop", "max_players", "Max players", num(2.0, 8.0, 1.0, 0, NumFormat::Plain), "4"),
        row("coop", "ownership_mode", "Who can change builds", Kind::Choice(parse_choices("per_player=OWNER ONLY|shared=ANYONE")), "per_player"),
        row("economy", "money_mode", "Money mode", Kind::Choice(parse_choices("scaled=SCALED|equal_split=EQUAL SPLIT|fixed_per_player=FIXED EACH")), "scaled"),
        bonus,
        fixed,
        row("economy", "money_multiplier", "Money multiplier", num(0.1, 5.0, 0.05, 2, NumFormat::Times), "1.00"),
        row("economy", "money_rescale", "When players join/leave", Kind::Choice(parse_choices("recompute=RESCALE|keep=KEEP")), "recompute"),
        row("economy", "carry_share", "Host keeps solo savings", Kind::Choice(parse_choices("vanilla_half=HALF|one_over_n=1/N|keep_all=ALL")), "vanilla_half"),
    ]
}

/// The values of `settings()` for a config, as the ini spells them.
pub fn values(cfg: &ModConfig) -> Vec<String> {
    settings()
        .iter()
        .map(|d| match d.key.as_str() {
            "max_players" => cfg.max_players.to_string(),
            "ownership_mode" => match cfg.ownership_mode {
                OwnershipMode::PerPlayer => "per_player",
                OwnershipMode::Shared => "shared",
            }
            .into(),
            "money_mode" => match cfg.money_mode {
                MoneyMode::Scaled => "scaled",
                MoneyMode::EqualSplit => "equal_split",
                MoneyMode::FixedPerPlayer => "fixed_per_player",
            }
            .into(),
            "extra_player_bonus" => format!("{:.2}", cfg.extra_player_bonus),
            "fixed_per_player_share" => format!("{:.2}", cfg.fixed_per_player_share),
            "money_multiplier" => format!("{:.2}", cfg.money_multiplier),
            "money_rescale" => match cfg.money_rescale {
                MoneyRescale::Recompute => "recompute",
                MoneyRescale::Keep => "keep",
            }
            .into(),
            "carry_share" => match cfg.carry_share {
                CarryShare::VanillaHalf => "vanilla_half",
                CarryShare::OneOverN => "one_over_n",
                CarryShare::KeepAll => "keep_all",
            }
            .into(),
            _ => d.default.clone(),
        })
        .collect()
}

/// One line on what each player gets: `Stage money each: 2P 75%, 3P 67%, 4P 63%`.
pub fn money_summary(cfg: &ModConfig) -> String {
    let top = cfg.max_players.clamp(2, 4);
    let parts: Vec<String> = (2..=top)
        .map(|n| format!("{n}P {}%", (cfg.per_player_grant_share(n) * 100.0).round() as i64))
        .collect();
    format!("Stage money each: {}", parts.join(", "))
}

/// The ini text with one value changed (the shipped default text when the file is missing).
pub fn edited_ini(current: Option<&str>, def: &SettingDef, value: &str) -> String {
    crate::ini_edit::set(current.unwrap_or(DEFAULT_CONFIG_INI), &def.section, &def.key, value)
}

/// Save one value to `mods/configs/zar-more-players.ini` and apply it at once.
pub fn save_and_apply(game_dir: &Path, def: &SettingDef, value: &str) -> Result<(), String> {
    let path = crate::paths::config_path(game_dir);
    let current = std::fs::read_to_string(&path).ok();
    let text = edited_ini(current.as_deref(), def, value);
    std::fs::write(&path, text).map_err(|e| format!("could not write {}: {e}", path.display()))?;
    unsafe { crate::hooks::transport::reload_config_now() };
    Ok(())
}

pub fn entry() -> ModEntry {
    ModEntry {
        name: "More Players".into(),
        name_upper: "MORE PLAYERS".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        description: "Co-op for 3 to 8 players".into(),
        file: "winhttp.dll".into(),
        status: Status::Builtin,
        settings: settings(),
        backend: Backend::MorePlayers,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_match_rows_and_parse_back() {
        let defs = settings();
        let d = ModConfig::default();
        let v = values(&d);
        assert_eq!(v.len(), defs.len());
        assert_eq!(v[0], "4");
        // Every default value is one the row can show, and stepping writes what the parser reads.
        let mut text = DEFAULT_CONFIG_INI.to_string();
        for (def, val) in defs.iter().zip(&v) {
            assert_eq!(&def.effective(Some(val)), val, "{}", def.key);
            let next = def.step(val, 1).unwrap();
            text = crate::ini_edit::set(&text, &def.section, &def.key, &next);
        }
        let c = ModConfig::parse(&text);
        let after = values(&c);
        for ((def, before), now) in defs.iter().zip(&v).zip(&after) {
            assert_eq!(Some(now.clone()), def.step(before, 1), "{}", def.key);
        }
        assert_eq!(c.max_players, 5);
        assert_eq!(c.ownership_mode, OwnershipMode::Shared);
        assert_eq!(c.money_mode, MoneyMode::EqualSplit);
        assert!((c.money_multiplier - 1.05).abs() < 1e-6);
    }

    #[test]
    fn edited_ini_uses_the_shipped_text_when_missing() {
        let defs = settings();
        let t = edited_ini(None, &defs[0], "3");
        assert_eq!(ModConfig::parse(&t).max_players, 3);
        assert!(t.contains("[network]"));
    }

    #[test]
    fn summary_line() {
        assert_eq!(money_summary(&ModConfig::default()), "Stage money each: 2P 75%, 3P 67%, 4P 63%");
    }
}
