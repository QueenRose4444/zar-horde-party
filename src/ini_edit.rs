//! Read and change single `key = value` lines of an ini text, keeping everything else as it was.
//!
//! The Mods page saves one setting at a time this way, so a player's comments, blank lines, key
//! order and line endings survive. The rules match `ModConfig::parse`: `#` starts a comment
//! anywhere on a line, section and key names are case-insensitive, and a key given twice in a
//! section counts with its last value (so `set` rewrites every copy).

/// The `[section]` name of a header line, lower-cased.
fn header(line: &str) -> Option<String> {
    let l = line.split('#').next().unwrap_or("").trim();
    (l.starts_with('[') && l.ends_with(']') && l.len() >= 2)
        .then(|| l[1..l.len() - 1].trim().to_ascii_lowercase())
}

/// `(key lower-cased, value)` of a `key = value` line.
fn key_value(line: &str) -> Option<(String, String)> {
    let l = line.split('#').next().unwrap_or("").trim();
    if l.is_empty() || l.starts_with('[') {
        return None;
    }
    let (k, v) = l.split_once('=')?;
    Some((k.trim().to_ascii_lowercase(), v.trim().to_string()))
}

/// The value of `key` in `[section]` (the last one if given twice), without any comment.
pub fn get(text: &str, section: &str, key: &str) -> Option<String> {
    let (section, key) = (section.to_ascii_lowercase(), key.to_ascii_lowercase());
    let mut cur = String::new();
    let mut found = None;
    for line in text.lines() {
        if let Some(h) = header(line) {
            cur = h;
        } else if cur == section {
            if let Some((k, v)) = key_value(line) {
                if k == key {
                    found = Some(v);
                }
            }
        }
    }
    found
}

/// `text` with `key` in `[section]` set to `value`. An existing line keeps its indentation, key
/// spelling and inline comment. A missing key is added after the last setting of its section; a
/// missing section is added at the end.
pub fn set(text: &str, section: &str, key: &str, value: &str) -> String {
    let nl = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let (section_l, key_l) = (section.to_ascii_lowercase(), key.to_ascii_lowercase());
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let mut cur = String::new();
    let mut replaced = false;
    let mut section_seen = false;
    // Index after which a missing key goes: the last key line of the section, else its header.
    let mut insert_at: Option<usize> = None;
    for (i, line) in lines.iter_mut().enumerate() {
        if let Some(h) = header(line) {
            cur = h;
            if cur == section_l {
                section_seen = true;
                insert_at = Some(i);
            }
            continue;
        }
        if cur != section_l {
            continue;
        }
        let Some((k, _)) = key_value(line) else { continue };
        insert_at = Some(i);
        if k != key_l {
            continue;
        }
        let indent: String = line.chars().take_while(|c| c.is_whitespace()).collect();
        let raw_key = line.split('=').next().unwrap_or(key).trim().to_string();
        let comment = line.find('#').map(|p| line[p..].to_string());
        *line = match comment {
            Some(c) => format!("{indent}{raw_key} = {value}  {c}"),
            None => format!("{indent}{raw_key} = {value}"),
        };
        replaced = true;
    }
    if !replaced {
        let new_line = format!("{key} = {value}");
        match (section_seen, insert_at) {
            (true, Some(i)) => lines.insert(i + 1, new_line),
            _ => {
                if lines.last().is_some_and(|l| !l.trim().is_empty()) {
                    lines.push(String::new());
                }
                lines.push(format!("[{section}]"));
                lines.push(new_line);
            }
        }
    }
    let mut out = lines.join(nl);
    if text.is_empty() || text.ends_with('\n') || !replaced {
        out.push_str(nl);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{CarryShare, ModConfig, MoneyMode, MoneyRescale, OwnershipMode, DEFAULT_CONFIG_INI};

    /// The v0.1.0 ini players still have (no rescale/carry keys, no [network]/[advanced]).
    const OLD_INI: &str = "# old header\n[coop]\nmax_players = 4\n# comment\nownership_mode = per_player\n\n[economy]\nmoney_mode = scaled\nextra_player_bonus = 0.50\nmoney_multiplier = 1.00\n\n[debug]\ndebug_log = true\n";

    #[test]
    fn get_reads_last_value_without_comment() {
        let t = "[a]\nx = 1\n[b]\nx = 2 # two\nX = 3\n";
        assert_eq!(get(t, "a", "x").as_deref(), Some("1"));
        assert_eq!(get(t, "B", "x").as_deref(), Some("3"));
        assert_eq!(get(t, "c", "x"), None);
    }

    #[test]
    fn set_existing_key_changes_only_that_line() {
        let out = set(OLD_INI, "economy", "money_multiplier", "1.25");
        let before: Vec<&str> = OLD_INI.lines().collect();
        let after: Vec<&str> = out.lines().collect();
        assert_eq!(before.len(), after.len());
        for (b, a) in before.iter().zip(&after) {
            if b.starts_with("money_multiplier") {
                assert_eq!(*a, "money_multiplier = 1.25");
            } else {
                assert_eq!(b, a);
            }
        }
        assert!(out.ends_with('\n'));
    }

    #[test]
    fn set_keeps_indent_key_spelling_and_inline_comment() {
        let out = set("[Coop]\n  Max_Players = 4   # 2 to 8\n", "coop", "max_players", "6");
        assert_eq!(out, "[Coop]\n  Max_Players = 6  # 2 to 8\n");
    }

    #[test]
    fn set_missing_key_goes_after_last_key_of_section() {
        let out = set(OLD_INI, "economy", "carry_share", "keep_all");
        let lines: Vec<&str> = out.lines().collect();
        let i = lines.iter().position(|l| *l == "carry_share = keep_all").unwrap();
        assert_eq!(lines[i - 1], "money_multiplier = 1.00");
        assert_eq!(get(&out, "economy", "carry_share").as_deref(), Some("keep_all"));
    }

    #[test]
    fn set_missing_section_is_appended() {
        let out = set(OLD_INI, "network", "keepalive_idle_ms", "0");
        assert!(out.ends_with("\n[network]\nkeepalive_idle_ms = 0\n"));
        assert!(out.starts_with(OLD_INI));
        let empty = set("", "main", "on", "true");
        assert_eq!(empty, "[main]\non = true\n");
    }

    #[test]
    fn duplicate_keys_are_all_rewritten() {
        let out = set("[a]\nx = 1\nx = 2\n", "a", "x", "9");
        assert_eq!(out, "[a]\nx = 9\nx = 9\n");
    }

    #[test]
    fn crlf_is_kept() {
        let out = set("[a]\r\nx = 1\r\n", "a", "x", "2");
        assert_eq!(out, "[a]\r\nx = 2\r\n");
    }

    /// Every key the Mods page writes, through `set`, then back through the real parser.
    #[test]
    fn round_trip_through_mod_config() {
        for base in [DEFAULT_CONFIG_INI, OLD_INI] {
            let mut t = base.to_string();
            for (s, k, v) in [
                ("coop", "max_players", "6"),
                ("coop", "ownership_mode", "shared"),
                ("economy", "money_mode", "fixed_per_player"),
                ("economy", "extra_player_bonus", "0.25"),
                ("economy", "fixed_per_player_share", "0.75"),
                ("economy", "money_multiplier", "1.30"),
                ("economy", "money_rescale", "keep"),
                ("economy", "carry_share", "one_over_n"),
            ] {
                t = set(&t, s, k, v);
                assert_eq!(get(&t, s, k).as_deref(), Some(v), "{k}");
            }
            let c = ModConfig::parse(&t);
            assert_eq!(c.max_players, 6);
            assert_eq!(c.ownership_mode, OwnershipMode::Shared);
            assert_eq!(c.money_mode, MoneyMode::FixedPerPlayer);
            assert!((c.extra_player_bonus - 0.25).abs() < 1e-6);
            assert!((c.fixed_per_player_share - 0.75).abs() < 1e-6);
            assert!((c.money_multiplier - 1.30).abs() < 1e-6);
            assert_eq!(c.money_rescale, MoneyRescale::Keep);
            assert_eq!(c.carry_share, CarryShare::OneOverN);
            // Comments and the untouched settings survive.
            let comments = |s: &str| s.lines().filter(|l| l.trim_start().starts_with('#')).count();
            assert_eq!(comments(&t), comments(base));
            assert!(c.debug_log);
            // Setting the same values again changes nothing.
            let again = set(&t, "coop", "max_players", "6");
            assert_eq!(again, t);
        }
    }
}
