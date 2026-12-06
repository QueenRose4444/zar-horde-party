//! Read and change single `key = value` lines of an ini text, keeping everything else as it was.
//!
//! The Mods page saves one setting at a time this way, so a player's comments, blank lines, key
//! order and line endings survive. The rules match `ModConfig::parse`: `#` starts a comment
//! anywhere on a line, section and key names are case-insensitive, and a key given twice in a
//! section counts with its last value (so `set` rewrites every copy).
//!
//! On disk (`read_file`, `write_file_atomic`, `set_in_file`): only a missing file counts as "no
//! ini". Any other read error (a file that is not UTF-8, a sharing violation) is an error, so a
//! save never mistakes an unreadable ini for a missing one and replaces it. Writes go to a temp
//! file beside the ini and are renamed over it, so a failed write never leaves half a file.

use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

/// The text of the ini at `path`: `Ok(None)` when the file does not exist, an error for anything
/// else that stops it being read.
pub fn read_file(path: &Path) -> Result<Option<String>, String> {
    match std::fs::read_to_string(path) {
        Ok(t) => Ok(Some(t)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("could not read {}: {e}", path.display())),
    }
}

fn temp_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push(format!(".{}.tmp", std::process::id()));
    path.with_file_name(name)
}

/// Write `text` to `path` through `<name>.<pid>.tmp` in the same folder and a rename over the old
/// file (the folder is created when missing). The temp file is removed when anything fails.
pub fn write_file_atomic(path: &Path, text: &str) -> Result<(), String> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = temp_path(path);
    let written = std::fs::File::create(&tmp).and_then(|mut f| {
        f.write_all(text.as_bytes())?;
        f.sync_all()
    });
    // std's rename replaces an existing file on Windows (MoveFileExW, MOVEFILE_REPLACE_EXISTING).
    let result = written.and_then(|()| std::fs::rename(&tmp, path));
    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("could not write {}: {e}", path.display()));
    }
    Ok(())
}

/// Set one key in the ini file at `path` (`missing_text` is the starting text when the file does
/// not exist). Nothing is written when the file exists but cannot be read.
pub fn set_in_file(path: &Path, section: &str, key: &str, value: &str, missing_text: &str) -> Result<(), String> {
    let current = read_file(path)?;
    let text = set(current.as_deref().unwrap_or(missing_text), section, key, value);
    write_file_atomic(path, &text)
}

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

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let d = std::env::temp_dir().join(format!("zar-ini-test-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn leftovers(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp"))
            .collect()
    }

    /// Review finding 1: a file that exists but can't be read is never replaced.
    #[test]
    fn unreadable_ini_is_never_overwritten() {
        let d = temp_dir("unreadable");
        let p = d.join("mod.ini");
        // An ANSI (cp1252) comment: not UTF-8, so read_to_string fails with InvalidData.
        let bytes: &[u8] = b"# caf\xe9 settings\r\n[main]\r\nspeed = 2\r\n";
        std::fs::write(&p, bytes).unwrap();
        let err = read_file(&p).unwrap_err();
        assert!(err.contains("could not read"), "{err}");
        let err = set_in_file(&p, "main", "speed", "3", "[main]\n").unwrap_err();
        assert!(err.contains("could not read"), "{err}");
        assert_eq!(std::fs::read(&p).unwrap(), bytes);
        assert!(leftovers(&d).is_empty());
        // A folder where the file should be: also an error, not "missing".
        let q = d.join("dir.ini");
        std::fs::create_dir_all(&q).unwrap();
        assert!(read_file(&q).is_err());
        assert!(set_in_file(&q, "main", "x", "1", "").is_err());
        assert!(q.is_dir());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn missing_ini_starts_from_the_given_text_and_existing_keeps_crlf_and_comments() {
        let d = temp_dir("write");
        let p = d.join("configs").join("mod.ini");
        assert_eq!(read_file(&p).unwrap(), None);
        set_in_file(&p, "coop", "max_players", "6", DEFAULT_CONFIG_INI).unwrap();
        let t = std::fs::read_to_string(&p).unwrap();
        assert_eq!(ModConfig::parse(&t).max_players, 6);
        assert!(t.contains("[network]"));
        std::fs::write(&p, "# mine\r\n[a]\r\nx = 1  # note\r\n").unwrap();
        set_in_file(&p, "a", "x", "2", "").unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "# mine\r\n[a]\r\nx = 2  # note\r\n");
        assert!(leftovers(p.parent().unwrap()).is_empty());
        let _ = std::fs::remove_dir_all(&d);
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
