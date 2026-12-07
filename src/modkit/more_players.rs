//! More Players' own rows on the Mods page.

use std::path::Path;

use super::registry::{Backend, ModEntry, Status};
use super::settings::{parse_choices, ActiveWhen, Kind, NumFormat, NumberSpec, SettingDef};
use crate::config::{CarryShare, ModConfig, MoneyMode, MoneyRescale, OwnershipMode, Rgb, DEFAULT_CONFIG_INI, PALETTE};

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
    let mut coop_bonus = row("economy", "coop_bonus_percent", "Co-op bonus", num(0.0, 100.0, 10.0, 0, NumFormat::PlusPercentRaw), "50");
    coop_bonus.active_when = Some(ActiveWhen::Equals("money_mode".into(), "per_player".into()));
    let mut bonus = row("economy", "extra_player_bonus", "Bonus per extra player", num(0.0, 2.0, 0.05, 2, NumFormat::PlusPercent), "0.50");
    bonus.active_when = Some(ActiveWhen::Equals("money_mode".into(), "scaled".into()));
    let mut fixed = row("economy", "fixed_per_player_share", "Money each (fixed)", num(0.05, 1.0, 0.05, 2, NumFormat::Percent), "0.50");
    fixed.active_when = Some(ActiveWhen::Equals("money_mode".into(), "fixed_per_player".into()));
    let mut rescale = row("economy", "money_rescale", "When players join/leave", Kind::Choice(parse_choices("recompute=RESCALE|keep=KEEP")), "recompute");
    rescale.active_when = Some(ActiveWhen::NotEquals("money_mode".into(), "per_player".into()));
    vec![
        row("coop", "max_players", "Max players", num(2.0, 8.0, 1.0, 0, NumFormat::Plain), "4"),
        row("coop", "ownership_mode", "Who can change builds", Kind::Choice(parse_choices("per_player=OWNER ONLY|shared=ANYONE")), "per_player"),
        row(
            "economy",
            "money_mode",
            "Money mode",
            Kind::Choice(parse_choices("per_player=PER PLAYER|scaled=SCALED|equal_split=EQUAL SPLIT|fixed_per_player=FIXED EACH")),
            "per_player",
        ),
        coop_bonus,
        bonus,
        fixed,
        row("economy", "money_multiplier", "Money multiplier", num(0.1, 5.0, 0.05, 2, NumFormat::Times), "1.00"),
        rescale,
        row("economy", "carry_share", "Host keeps solo savings", Kind::Choice(parse_choices("vanilla_half=HALF|one_over_n=1/N|keep_all=ALL")), "vanilla_half"),
        row("colors", "mine", "My colour", Kind::Choice(parse_choices(&my_color_choices())), "auto"),
    ]
}

/// The co-op save rows (their own page, "CO-OP SAVES": the More Players page is full). Ranges and
/// values are what `ModConfig::parse` accepts in `[saves]`.
pub fn saves_settings() -> Vec<SettingDef> {
    vec![
        row("saves", "player_ids", "Match players by ID", Kind::Choice(parse_choices("on=ON|off=BY JOIN ORDER")), "on"),
        row("saves", "unknown_players", "New player in a saved game", Kind::Choice(parse_choices("take_over=TAKE OVER|fresh=START FRESH")), "take_over"),
        row(
            "saves",
            "absent_builds",
            "Away players' builds",
            Kind::Choice(parse_choices("host_controls=HOST CONTROLS|locked=LOCKED")),
            "host_controls",
        ),
        row(
            "saves",
            "absent_money",
            "Away players' money",
            Kind::Choice(parse_choices("wait=WAITS FOR THEM|share_with_team=SPLIT TO TEAM")),
            "wait",
        ),
        row("saves", "start_save_solo", "Stage-start save without mod", Kind::Choice(parse_choices("vanilla_2p=HOST'S OWN|fair=WHOLE TEAM")), "vanilla_2p"),
    ]
}

/// `auto=AUTO (SLOT)|blue=BLUE|...`: the slot's own colour, then the palette.
fn my_color_choices() -> String {
    let mut spec = String::from("auto=AUTO (SLOT)");
    for (value, label, _) in PALETTE {
        spec.push('|');
        spec.push_str(value);
        spec.push('=');
        spec.push_str(label);
    }
    spec
}

/// A row each player sets for themselves, also as a co-op guest (the host's settings count for
/// everything else).
pub fn is_personal(key: &str) -> bool {
    key == "mine"
}

/// The colour a `My colour` value shows in (`auto`: None, the slot's colour is not known here).
pub fn swatch(value: &str) -> Option<Rgb> {
    crate::config::palette_index(value).map(|i| PALETTE[i].2)
}

/// The values of `settings()` for a config, as the ini spells them.
pub fn values(cfg: &ModConfig) -> Vec<String> {
    values_for(&settings(), cfg)
}

/// The values of any of our rows (`settings()` or `saves_settings()`) for a config.
pub fn values_for(defs: &[SettingDef], cfg: &ModConfig) -> Vec<String> {
    let saves = crate::config::saves_values(cfg);
    defs.iter()
        .map(|d| match d.key.as_str() {
            "max_players" => cfg.max_players.to_string(),
            "ownership_mode" => match cfg.ownership_mode {
                OwnershipMode::PerPlayer => "per_player",
                OwnershipMode::Shared => "shared",
            }
            .into(),
            "money_mode" => match cfg.money_mode {
                MoneyMode::PerPlayer => "per_player",
                MoneyMode::Scaled => "scaled",
                MoneyMode::EqualSplit => "equal_split",
                MoneyMode::FixedPerPlayer => "fixed_per_player",
            }
            .into(),
            "coop_bonus_percent" => cfg.coop_bonus_percent.to_string(),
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
            "mine" => cfg.my_color_value().into(),
            k if d.section == "saves" => saves.iter().find(|(key, _)| *key == k).map_or_else(|| d.default.clone(), |(_, v)| (*v).to_string()),
            _ => d.default.clone(),
        })
        .collect()
}

/// Format a rounded dollar amount with comma thousands separators (`4917.0` -> `"$4,917"`).
pub fn format_dollars(amount: f64) -> String {
    let n = amount.round().max(0.0) as u64;
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + 1);
    out.push('$');
    let len = digits.len();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (len - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Summary note on what each player gets (D-23):
/// - Constant-share modes (`per_player`, `fixed_per_player`): `"Each player gets 75% of a solo stage's money"`,
///   plus `" (about $4,917 each this stage)"` when the current stage's solo grant is known.
/// - Player-count modes (`scaled`, `equal_split`): `"Stage money each: 2P 75%, 3P 67%, 4P 63%"`
///   (with `(~$...)` estimates when `solo_grant` is known).
pub fn money_summary(cfg: &ModConfig, solo_grant: Option<f64>) -> String {
    let solo = solo_grant.filter(|&g| g.is_finite() && g > 0.0);
    match cfg.money_mode {
        MoneyMode::PerPlayer | MoneyMode::FixedPerPlayer => {
            let share = cfg.per_player_grant_share(2);
            let pct = (share * 100.0).round() as i64;
            let base = format!("Each player gets {pct}% of a solo stage's money");
            match solo {
                Some(g) => format!("{base} (about {} each this stage)", format_dollars(g * f64::from(share))),
                None => base,
            }
        }
        MoneyMode::Scaled | MoneyMode::EqualSplit => {
            let top = cfg.max_players.clamp(2, 4);
            let parts: Vec<String> = (2..=top)
                .map(|n| {
                    let share = cfg.per_player_grant_share(n);
                    let pct = (share * 100.0).round() as i64;
                    match solo {
                        Some(g) => format!("{n}P {pct}% (~{})", format_dollars(g * f64::from(share))),
                        None => format!("{n}P {pct}%"),
                    }
                })
                .collect();
            format!("Stage money each: {}", parts.join(", "))
        }
    }
}

/// The skill-point note under the money line (T-129): what each player gets of a solo player's SP
/// with `sp_coop_bonus_percent = b` (one line: 49 characters fit).
pub fn sp_summary(b: u8) -> String {
    let b = b.min(100);
    if b == 0 {
        return "Skill points each: 50% of solo (as in vanilla)".into();
    }
    let pct = (50.0 * (1.0 + f64::from(b) / 100.0)).round() as i64;
    format!("Skill points each: {pct}% of solo (vanilla 50%)")
}

/// The ini text with one value changed (the shipped default text when the file is missing).
pub fn edited_ini(current: Option<&str>, def: &SettingDef, value: &str) -> String {
    crate::ini_edit::set(current.unwrap_or(DEFAULT_CONFIG_INI), &def.section, &def.key, value)
}

/// Save one value to `mods/configs/zar-more-players.ini` and apply it at once. A missing ini starts
/// from the shipped text; an ini that exists but can't be read is left alone (an error).
pub fn save_and_apply(game_dir: &Path, def: &SettingDef, value: &str) -> Result<(), String> {
    let path = crate::paths::config_path(game_dir);
    crate::ini_edit::set_in_file(&path, &def.section, &def.key, value, DEFAULT_CONFIG_INI)?;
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

/// The CO-OP SAVES page: the same ini and the same host-controlled sync as More Players.
pub fn saves_entry() -> ModEntry {
    ModEntry {
        name: "Co-op Saves".into(),
        name_upper: "CO-OP SAVES".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        description: "Per-player co-op saves (part of More Players)".into(),
        file: "winhttp.dll".into(),
        status: Status::Builtin,
        settings: saves_settings(),
        backend: Backend::MorePlayers,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saves_rows_step_and_parse_back() {
        let defs = saves_settings();
        let d = ModConfig::default();
        let v = values_for(&defs, &d);
        assert_eq!(v, vec!["on", "take_over", "host_controls", "wait", "vanilla_2p"]);
        let mut text = DEFAULT_CONFIG_INI.to_string();
        for (def, val) in defs.iter().zip(&v) {
            assert_eq!(&def.effective(Some(val)), val, "{}", def.key);
            text = crate::ini_edit::set(&text, &def.section, &def.key, &def.step(val, 1).unwrap());
        }
        let c = ModConfig::parse(&text);
        assert_eq!(values_for(&defs, &c), vec!["off", "fresh", "locked", "share_with_team", "fair"]);
        assert!(!c.player_ids);
    }

    #[test]
    fn values_match_rows_and_parse_back() {
        let defs = settings();
        let d = ModConfig::default();
        let v = values(&d);
        assert_eq!(v.len(), defs.len());
        assert_eq!(defs.len(), 10);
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
        assert_eq!(c.money_mode, MoneyMode::Scaled);
        assert_eq!(c.coop_bonus_percent, 60);
        assert!((c.money_multiplier - 1.05).abs() < 1e-6);
        // `auto` steps to the first palette colour.
        assert_eq!(c.my_color, Some(0));
        assert_eq!(c.my_color_value(), "blue");
    }

    #[test]
    fn my_colour_row_is_personal_and_steps_through_the_palette() {
        let defs = settings();
        let mine = defs.iter().find(|d| d.key == "mine").unwrap();
        assert!(is_personal(&mine.key));
        assert!(defs.iter().filter(|d| is_personal(&d.key)).count() == 1);
        assert_eq!(mine.display("auto"), "AUTO (SLOT)");
        assert_eq!(mine.step("auto", -1).as_deref(), Some(PALETTE[PALETTE.len() - 1].0));
        assert_eq!(mine.step(PALETTE[PALETTE.len() - 1].0, 1).as_deref(), Some("auto"));
        assert_eq!(swatch("green"), Some(PALETTE[2].2));
        assert_eq!(swatch("auto"), None);
        // Every palette value reads back as the same colour.
        for (value, _, rgb) in PALETTE {
            let t = edited_ini(None, mine, value);
            let c = ModConfig::parse(&t);
            assert_eq!(c.my_rgb(3), rgb, "{value}");
            assert_eq!(values(&c).last().map(String::as_str), Some(value));
        }
        // And `auto` is the slot's colour.
        let c = ModConfig::parse(&edited_ini(None, mine, "auto"));
        assert_eq!(c.my_rgb(3), c.slot_color(3));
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
        let def = ModConfig::default();
        assert_eq!(
            money_summary(&def, None),
            "Each player gets 75% of a solo stage's money"
        );
        assert_eq!(
            money_summary(&def, Some(6556.0)),
            "Each player gets 75% of a solo stage's money (about $4,917 each this stage)"
        );
        let scaled = ModConfig::parse("[economy]\nmoney_mode = scaled\nextra_player_bonus = 0.50\n");
        assert_eq!(money_summary(&scaled, None), "Stage money each: 2P 75%, 3P 67%, 4P 63%");
        assert_eq!(format_dollars(4917.0), "$4,917");
        assert_eq!(format_dollars(500.0), "$500");
        assert_eq!(format_dollars(1_234_567.0), "$1,234,567");
    }

    #[test]
    fn sp_summary_line() {
        assert_eq!(sp_summary(25), "Skill points each: 63% of solo (vanilla 50%)");
        assert_eq!(sp_summary(50), "Skill points each: 75% of solo (vanilla 50%)");
        assert_eq!(sp_summary(100), "Skill points each: 100% of solo (vanilla 50%)");
        assert_eq!(sp_summary(0), "Skill points each: 50% of solo (as in vanilla)");
        assert_eq!(sp_summary(250), sp_summary(100));
        for b in 0..=100 {
            assert!(sp_summary(b).len() <= 49, "b={b}");
        }
        assert_eq!(sp_summary(ModConfig::default().sp_coop_bonus_percent), sp_summary(25));
    }

    #[test]
    fn greyed_out_rows_follow_money_mode() {
        let defs = settings();
        let active_for = |mode: &str| -> Vec<&str> {
            defs.iter()
                .filter(|d| d.active_when.as_ref().is_none_or(|w| w.matches(Some(mode))))
                .map(|d| d.key.as_str())
                .collect()
        };
        let pp = active_for("per_player");
        assert!(pp.contains(&"coop_bonus_percent"));
        assert!(!pp.contains(&"extra_player_bonus"));
        assert!(!pp.contains(&"fixed_per_player_share"));
        assert!(!pp.contains(&"money_rescale"));
        let sc = active_for("scaled");
        assert!(!sc.contains(&"coop_bonus_percent"));
        assert!(sc.contains(&"extra_player_bonus"));
        assert!(!sc.contains(&"fixed_per_player_share"));
        assert!(sc.contains(&"money_rescale"));
        let fx = active_for("fixed_per_player");
        assert!(!fx.contains(&"coop_bonus_percent"));
        assert!(!fx.contains(&"extra_player_bonus"));
        assert!(fx.contains(&"fixed_per_player_share"));
        assert!(fx.contains(&"money_rescale"));
    }
}
