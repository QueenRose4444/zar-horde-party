//! The C ABI a mod DLL (or `.asi`) can export to put its settings on the Mods page.
//!
//! Version 1, kept small on purpose; a later version can add fields after `abi` changes.
//!
//! ```c
//! #include <stdint.h>
//! #define ZAR_MOD_ABI 1
//! enum { ZAR_SETTING_TOGGLE = 0, ZAR_SETTING_CHOICE = 1, ZAR_SETTING_NUMBER = 2 };
//!
//! typedef struct {
//!     const char *section;        /* ini section, e.g. "main" */
//!     const char *key;            /* ini key */
//!     const char *label;          /* row label on the Mods page */
//!     uint32_t kind;              /* ZAR_SETTING_* */
//!     const char *choices;        /* CHOICE: "value=LABEL|value=LABEL" (a bare value shows in capitals) */
//!     const char *default_value;  /* used while the ini has no value */
//!     double min, max, step;      /* NUMBER */
//!     uint32_t decimals;          /* NUMBER: digits after the point written to the ini (raised
//!                                    to what step, min and max need; at most 6) */
//! } ZarSetting;
//!
//! typedef struct {
//!     uint32_t abi;               /* ZAR_MOD_ABI */
//!     const char *name;           /* shown on the Mods page */
//!     const char *version;
//!     const char *description;    /* one short line, may be NULL */
//!     const ZarSetting *settings; /* may be NULL when setting_count is 0 */
//!     uint32_t setting_count;     /* at most 64; the page shows the first 10 */
//!     void (*settings_changed)(const char *ini_path); /* may be NULL */
//! } ZarModInfo;
//!
//! __declspec(dllexport) const ZarModInfo *zar_mod_info(void);
//! ```
//!
//! The loader calls `zar_mod_info` once, right after loading the DLL, and copies everything, so the
//! strings only have to live until it returns. The page keeps the values in
//! `mods/configs/<dll file name without extension>.ini` and writes one key at a time; then it calls
//! `settings_changed` (on the game's main thread) with that ini's full path.
//!
//! Text rules (a row that breaks them is skipped and logged): section and key must not be empty
//! and must not hold `[`, `]`, `=`, `#` or a control character (a line break would write a second
//! ini line); choice values must not hold `#`, `[`, `]` or a control character (`#` starts a
//! comment, so the value would not read back). Control characters in names and labels are shown
//! as spaces.

use std::ffi::{c_char, CStr};

use super::settings::{parse_choices, Choice, Kind, NumFormat, NumberSpec, SettingDef};

pub const ZAR_MOD_ABI: u32 = 1;
pub const EXPORT_NAME: &[u8] = b"zar_mod_info\0";
pub const MAX_SETTINGS: u32 = 64;

#[repr(C)]
pub struct ZarSetting {
    pub section: *const c_char,
    pub key: *const c_char,
    pub label: *const c_char,
    pub kind: u32,
    pub choices: *const c_char,
    pub default_value: *const c_char,
    pub min: f64,
    pub max: f64,
    pub step: f64,
    pub decimals: u32,
}

pub type SettingsChanged = unsafe extern "C" fn(*const c_char);

#[repr(C)]
pub struct ZarModInfo {
    pub abi: u32,
    pub name: *const c_char,
    pub version: *const c_char,
    pub description: *const c_char,
    pub settings: *const ZarSetting,
    pub setting_count: u32,
    pub settings_changed: Option<SettingsChanged>,
}

pub type ZarModInfoFn = unsafe extern "C" fn() -> *const ZarModInfo;

/// What the loader keeps from a mod's `zar_mod_info`.
pub struct ModInfo {
    pub name: String,
    pub version: String,
    pub description: String,
    pub settings: Vec<SettingDef>,
    pub changed: Option<SettingsChanged>,
    /// Settings that were skipped, with the reason (logged by the loader).
    pub skipped: Vec<String>,
}

/// A C string, trimmed, with control characters (line breaks, tabs) turned into spaces.
unsafe fn text(p: *const c_char) -> String {
    if p.is_null() {
        return String::new();
    }
    let s = unsafe { CStr::from_ptr(p) }.to_string_lossy();
    s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect::<String>().trim().to_string()
}

/// The raw C string (trimmed, control characters kept), for the checks below.
unsafe fn raw_text(p: *const c_char) -> String {
    if p.is_null() {
        return String::new();
    }
    unsafe { CStr::from_ptr(p) }.to_string_lossy().trim().to_string()
}

/// A section or key name that `ini_edit` writes as one line and reads back as the same name.
pub fn valid_ini_name(s: &str) -> bool {
    !s.is_empty() && !s.chars().any(|c| c.is_control() || matches!(c, '[' | ']' | '=' | '#'))
}

/// A value written to the ini that reads back unchanged (`#` would start a comment).
pub fn valid_ini_value(s: &str) -> bool {
    !s.chars().any(|c| c.is_control() || matches!(c, '[' | ']' | '#'))
}

/// Copy a mod's `ZarModInfo`. Errors describe why the whole info was refused.
pub unsafe fn read_info(p: *const ZarModInfo) -> Result<ModInfo, String> {
    if p.is_null() {
        return Err("zar_mod_info returned NULL".into());
    }
    let info = unsafe { &*p };
    if info.abi != ZAR_MOD_ABI {
        return Err(format!("zar_mod_info abi {} (this loader knows {ZAR_MOD_ABI})", info.abi));
    }
    let mut out = ModInfo {
        name: unsafe { text(info.name) },
        version: unsafe { text(info.version) },
        description: unsafe { text(info.description) },
        settings: Vec::new(),
        changed: info.settings_changed,
        skipped: Vec::new(),
    };
    if info.setting_count > MAX_SETTINGS {
        return Err(format!("setting_count {} is over {MAX_SETTINGS}", info.setting_count));
    }
    if info.setting_count > 0 && info.settings.is_null() {
        return Err("setting_count > 0 but settings is NULL".into());
    }
    for i in 0..info.setting_count as usize {
        let s = unsafe { &*info.settings.add(i) };
        let (section, key, label) = unsafe { (raw_text(s.section), raw_text(s.key), text(s.label)) };
        let default = unsafe { text(s.default_value) };
        let bad = |why: &str| format!("setting {i} ({}.{}): {why}", section.escape_debug(), key.escape_debug());
        if !valid_ini_name(&section) || !valid_ini_name(&key) {
            out.skipped.push(bad("empty section/key, or one with [ ] = # or a control character"));
            continue;
        }
        let kind = match s.kind {
            0 => Kind::Toggle,
            1 => {
                let cs = parse_choices(&unsafe { raw_text(s.choices) });
                if cs.is_empty() {
                    out.skipped.push(bad("choice without choices"));
                    continue;
                }
                if let Some(c) = cs.iter().find(|c| !valid_ini_value(&c.value)) {
                    out.skipped.push(bad(&format!("choice value {:?} has [ ] # or a control character", c.value)));
                    continue;
                }
                let cs = cs
                    .into_iter()
                    .map(|c| Choice { label: c.label.chars().map(|ch| if ch.is_control() { ' ' } else { ch }).collect(), ..c })
                    .collect();
                Kind::Choice(cs)
            }
            2 => {
                let ok = s.min.is_finite() && s.max.is_finite() && s.step.is_finite() && s.min < s.max && s.step > 0.0;
                if !ok {
                    out.skipped.push(bad("number needs finite min < max and step > 0"));
                    continue;
                }
                let spec = NumberSpec {
                    min: s.min,
                    max: s.max,
                    step: s.step,
                    decimals: s.decimals.min(6) as u8,
                    format: NumFormat::Plain,
                };
                if spec.write(s.min + s.step) == spec.write(s.min) {
                    out.skipped.push(bad("step is too small to show in 6 decimals"));
                    continue;
                }
                Kind::Number(spec)
            }
            k => {
                out.skipped.push(bad(&format!("unknown kind {k}")));
                continue;
            }
        };
        let label = if label.is_empty() { key.clone() } else { label };
        out.settings.push(SettingDef { section, key, label, kind, default, active_when: None });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_matches_the_c_header() {
        assert_eq!(std::mem::size_of::<ZarSetting>(), 80);
        assert_eq!(std::mem::offset_of!(ZarSetting, choices), 32);
        assert_eq!(std::mem::offset_of!(ZarSetting, min), 48);
        assert_eq!(std::mem::offset_of!(ZarSetting, decimals), 72);
        assert_eq!(std::mem::size_of::<ZarModInfo>(), 56);
        assert_eq!(std::mem::offset_of!(ZarModInfo, settings), 32);
        assert_eq!(std::mem::offset_of!(ZarModInfo, setting_count), 40);
        assert_eq!(std::mem::offset_of!(ZarModInfo, settings_changed), 48);
    }

    #[test]
    fn reads_a_mod_info_and_skips_bad_rows() {
        let settings = [
            ZarSetting {
                section: c"main".as_ptr(),
                key: c"enabled".as_ptr(),
                label: c"Enabled".as_ptr(),
                kind: 0,
                choices: std::ptr::null(),
                default_value: c"true".as_ptr(),
                min: 0.0,
                max: 0.0,
                step: 0.0,
                decimals: 0,
            },
            ZarSetting {
                section: c"main".as_ptr(),
                key: c"speed".as_ptr(),
                label: std::ptr::null(),
                kind: 2,
                choices: std::ptr::null(),
                default_value: c"1.0".as_ptr(),
                min: 0.5,
                max: 3.0,
                step: 0.25,
                decimals: 2,
            },
            ZarSetting {
                section: c"main".as_ptr(),
                key: c"broken".as_ptr(),
                label: c"Broken".as_ptr(),
                kind: 2,
                choices: std::ptr::null(),
                default_value: std::ptr::null(),
                min: 3.0,
                max: 1.0,
                step: 0.0,
                decimals: 0,
            },
        ];
        let info = ZarModInfo {
            abi: 1,
            name: c"Test".as_ptr(),
            version: c"1.0".as_ptr(),
            description: std::ptr::null(),
            settings: settings.as_ptr(),
            setting_count: 3,
            settings_changed: None,
        };
        let m = unsafe { read_info(&info) }.unwrap();
        assert_eq!(m.name, "Test");
        assert_eq!(m.settings.len(), 2);
        assert_eq!(m.settings[1].label, "speed");
        assert_eq!(m.skipped.len(), 1);
        let wrong = ZarModInfo { abi: 2, ..info };
        assert!(unsafe { read_info(&wrong) }.is_err());
    }

    fn row(section: &'static CStr, key: &'static CStr, kind: u32, choices: Option<&'static CStr>) -> ZarSetting {
        ZarSetting {
            section: section.as_ptr(),
            key: key.as_ptr(),
            label: c"Label\nwith a break".as_ptr(),
            kind,
            choices: choices.map_or(std::ptr::null(), CStr::as_ptr),
            default_value: c"a".as_ptr(),
            min: 0.0,
            max: 1.0,
            step: 0.25,
            decimals: 0,
        }
    }

    /// Review finding 8: nothing that would break or not read back from the ini gets through.
    #[test]
    fn rows_that_would_corrupt_the_ini_are_skipped() {
        let settings = [
            row(c"main", c"ok", 1, Some(c"a=A|b=B")),
            row(c"main", c"two\nlines", 0, None),
            row(c"main", c"[evil]", 0, None),
            row(c"ma]in", c"x", 0, None),
            row(c"main", c"has#hash", 0, None),
            row(c"main", c"choice_hash", 1, Some(c"a|b#c")),
            row(c"main", c"choice_break", 1, Some(c"a|b\nc")),
            row(c"main", c"choice_bracket", 1, Some(c"a|[b]")),
            row(c"main", c"num", 2, None),
            ZarSetting { step: 1e-9, ..row(c"main", c"tiny", 2, None) },
        ];
        let info = ZarModInfo {
            abi: 1,
            name: c"Bad\r\nName".as_ptr(),
            version: std::ptr::null(),
            description: c"one\nline".as_ptr(),
            settings: settings.as_ptr(),
            setting_count: settings.len() as u32,
            settings_changed: None,
        };
        let m = unsafe { read_info(&info) }.unwrap();
        let keys: Vec<&str> = m.settings.iter().map(|d| d.key.as_str()).collect();
        assert_eq!(keys, ["ok", "num"]);
        assert_eq!(m.skipped.len(), settings.len() - 2, "{:?}", m.skipped);
        assert!(!m.name.chars().any(char::is_control) && !m.description.contains('\n'));
        assert_eq!(m.settings[0].label, "Label with a break");
        // The number row writes enough decimals for its step.
        assert_eq!(m.settings[1].step("0", 1).as_deref(), Some("0.25"));
        // Whatever passed reads back through ini_edit unchanged.
        let mut t = String::new();
        for d in &m.settings {
            let v = d.step(&d.effective(None), 1).unwrap();
            t = crate::ini_edit::set(&t, &d.section, &d.key, &v);
            assert_eq!(crate::ini_edit::get(&t, &d.section, &d.key), Some(v));
        }
        assert!(valid_ini_name("max_players") && !valid_ini_name("") && !valid_ini_name("a=b"));
        assert!(valid_ini_value("") && valid_ini_value("1.25") && !valid_ini_value("x#y"));
    }
}
