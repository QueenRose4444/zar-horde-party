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
//!     uint32_t decimals;          /* NUMBER: digits after the point written to the ini */
//! } ZarSetting;
//!
//! typedef struct {
//!     uint32_t abi;               /* ZAR_MOD_ABI */
//!     const char *name;           /* shown on the Mods page */
//!     const char *version;
//!     const char *description;    /* one short line, may be NULL */
//!     const ZarSetting *settings; /* may be NULL when setting_count is 0 */
//!     uint32_t setting_count;     /* at most 11 rows are shown */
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

use std::ffi::{c_char, CStr};

use super::settings::{parse_choices, Kind, NumFormat, NumberSpec, SettingDef};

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

unsafe fn text(p: *const c_char) -> String {
    if p.is_null() {
        return String::new();
    }
    unsafe { CStr::from_ptr(p) }.to_string_lossy().trim().to_string()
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
        let (section, key, label) = unsafe { (text(s.section), text(s.key), text(s.label)) };
        let default = unsafe { text(s.default_value) };
        let bad = |why: &str| format!("setting {i} ({section}.{key}): {why}");
        if section.is_empty() || key.is_empty() || section.contains(['[', ']', '#']) || key.contains(['=', '#']) {
            out.skipped.push(bad("empty or invalid section/key"));
            continue;
        }
        let kind = match s.kind {
            0 => Kind::Toggle,
            1 => {
                let cs = parse_choices(&unsafe { text(s.choices) });
                if cs.is_empty() {
                    out.skipped.push(bad("choice without choices"));
                    continue;
                }
                Kind::Choice(cs)
            }
            2 => {
                let ok = s.min.is_finite() && s.max.is_finite() && s.step.is_finite() && s.min < s.max && s.step > 0.0;
                if !ok {
                    out.skipped.push(bad("number needs finite min < max and step > 0"));
                    continue;
                }
                Kind::Number(NumberSpec {
                    min: s.min,
                    max: s.max,
                    step: s.step,
                    decimals: s.decimals.min(6) as u8,
                    format: NumFormat::Plain,
                })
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
}
