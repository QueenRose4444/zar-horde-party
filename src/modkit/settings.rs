//! One mod setting as the Mods page shows it: a toggle, a choice or a number, stored as a
//! `key = value` line in the mod's ini. Pure logic (display text and stepping), no game calls.

#[derive(Debug, Clone, PartialEq)]
pub struct Choice {
    /// What is written to the ini.
    pub value: String,
    /// What the page shows.
    pub label: String,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum NumFormat {
    /// `4`, `1.50`
    Plain,
    /// `0.5` shows as `50%`
    Percent,
    /// `0.5` shows as `+50%`
    PlusPercent,
    /// `50` shows as `+50%` (already a percentage value, e.g. `coop_bonus_percent`)
    PlusPercentRaw,
    /// `1.25` shows as `1.25x`
    Times,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActiveWhen {
    /// Active only when setting `0` equals `1`.
    Equals(String, String),
    /// Active only when setting `0` does NOT equal `1`.
    NotEquals(String, String),
}

impl ActiveWhen {
    pub fn key(&self) -> &str {
        match self {
            Self::Equals(k, _) | Self::NotEquals(k, _) => k.as_str(),
        }
    }

    pub fn matches(&self, current: Option<&str>) -> bool {
        match self {
            Self::Equals(_, v) => current == Some(v.as_str()),
            Self::NotEquals(_, v) => current != Some(v.as_str()),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct NumberSpec {
    pub min: f64,
    pub max: f64,
    pub step: f64,
    /// Digits after the point written to the ini.
    pub decimals: u8,
    pub format: NumFormat,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    /// `true` / `false`; one ON/OFF row.
    Toggle,
    /// One of a list; `<` and `>` cycle through it.
    Choice(Vec<Choice>),
    /// `<` and `>` step it, stopping at `min` and `max`.
    Number(NumberSpec),
}

#[derive(Debug, Clone, PartialEq)]
pub struct SettingDef {
    pub section: String,
    pub key: String,
    pub label: String,
    pub kind: Kind,
    /// Used when the ini has no value (or one that does not parse).
    pub default: String,
    /// The row is greyed out unless this condition on another setting's value holds.
    pub active_when: Option<ActiveWhen>,
}

pub fn parse_bool(s: &str) -> Option<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// `"low=LOW|mid|high=HIGH"` into choices (a bare value shows in capitals).
pub fn parse_choices(spec: &str) -> Vec<Choice> {
    spec.split('|')
        .filter_map(|part| {
            let part = part.trim();
            if part.is_empty() {
                return None;
            }
            let (value, label) = match part.split_once('=') {
                Some((v, l)) => (v.trim(), l.trim()),
                None => (part, part),
            };
            (!value.is_empty()).then(|| Choice {
                value: value.to_string(),
                label: if label.is_empty() { value.to_ascii_uppercase() } else { label.to_ascii_uppercase() },
            })
        })
        .collect()
}

impl NumberSpec {
    fn parse(&self, raw: &str, default: &str) -> f64 {
        raw.trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite())
            .or_else(|| default.trim().parse::<f64>().ok())
            .unwrap_or(self.min)
    }

    /// Digits after the point that `x` needs (0..=6; 6 when it needs more).
    fn decimals_needed(x: f64) -> u8 {
        (0..=6u8)
            .find(|&d| {
                let scaled = x * 10f64.powi(i32::from(d));
                (scaled - scaled.round()).abs() < 1e-6
            })
            .unwrap_or(6)
    }

    /// The digits written to the ini: the spec's, raised to what `step`, `min` and `max` need, so
    /// a step always shows (review finding 8: step 0.25 with 0 decimals wrote `1` for 1.25 and never
    /// moved).
    pub fn write_decimals(&self) -> u8 {
        let need = Self::decimals_needed(self.step).max(Self::decimals_needed(self.min)).max(Self::decimals_needed(self.max));
        self.decimals.max(need)
    }

    pub fn write(&self, v: f64) -> String {
        format!("{:.*}", self.write_decimals() as usize, v)
    }

    fn display(&self, v: f64) -> String {
        match self.format {
            NumFormat::Plain => self.write(v),
            NumFormat::Percent => format!("{}%", (v * 100.0).round() as i64),
            NumFormat::PlusPercent => format!("+{}%", (v * 100.0).round() as i64),
            NumFormat::PlusPercentRaw => format!("+{}%", v.round() as i64),
            NumFormat::Times => format!("{v:.2}x"),
        }
    }

    /// The next grid value (multiples of `step`) in `dir`, clamped to `min..=max`; `None` when
    /// already at the end. A value between grid points moves to the nearest one in `dir`.
    fn step_from(&self, v: f64, dir: i32) -> Option<f64> {
        if !(self.step > 0.0) {
            return None;
        }
        let eps = self.step * 1e-6;
        let next = if dir > 0 {
            if v >= self.max - eps {
                return None;
            }
            (((v + eps) / self.step).floor() + 1.0) * self.step
        } else {
            if v <= self.min + eps {
                return None;
            }
            (((v - eps) / self.step).ceil() - 1.0) * self.step
        };
        Some(next.clamp(self.min, self.max))
    }
}

impl SettingDef {
    fn choice_index(choices: &[Choice], raw: &str) -> Option<usize> {
        let raw = raw.trim();
        choices.iter().position(|c| c.value.eq_ignore_ascii_case(raw))
    }

    /// The value the page works with: the ini's, or the default when missing or unusable.
    pub fn effective(&self, raw: Option<&str>) -> String {
        let raw = raw.unwrap_or("").trim();
        match &self.kind {
            Kind::Toggle => match parse_bool(raw).or_else(|| parse_bool(&self.default)) {
                Some(b) => b.to_string(),
                None => "false".into(),
            },
            Kind::Choice(cs) => match Self::choice_index(cs, raw) {
                Some(i) => cs[i].value.clone(),
                None => self.default.clone(),
            },
            Kind::Number(n) => {
                if raw.parse::<f64>().is_ok_and(f64::is_finite) {
                    raw.to_string()
                } else {
                    n.write(n.parse("", &self.default))
                }
            }
        }
    }

    /// Text for the value column (`ON`/`OFF` for toggles).
    pub fn display(&self, raw: &str) -> String {
        match &self.kind {
            Kind::Toggle => if parse_bool(raw).unwrap_or(false) { "ON" } else { "OFF" }.into(),
            Kind::Choice(cs) => match Self::choice_index(cs, raw) {
                Some(i) => cs[i].label.clone(),
                None => raw.to_ascii_uppercase(),
            },
            Kind::Number(n) => n.display(n.parse(raw, &self.default)),
        }
    }

    /// The new value after one `<` (dir < 0) or `>` (dir > 0) press, or a toggle press (dir is
    /// ignored); `None` when nothing would change.
    pub fn step(&self, raw: &str, dir: i32) -> Option<String> {
        match &self.kind {
            Kind::Toggle => Some((!parse_bool(raw).unwrap_or(false)).to_string()),
            Kind::Choice(cs) => {
                if cs.len() < 2 {
                    return None;
                }
                let n = cs.len() as i32;
                let i = Self::choice_index(cs, raw).map(|i| i as i32).unwrap_or(if dir > 0 { -1 } else { 0 });
                Some(cs[((i + dir.signum()).rem_euclid(n)) as usize].value.clone())
            }
            Kind::Number(n) => n.step_from(n.parse(raw, &self.default), dir).map(|v| n.write(v)),
        }
    }

    pub fn can_step(&self, raw: &str, dir: i32) -> bool {
        self.step(raw, dir).is_some_and(|v| v != raw.trim())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn number(min: f64, max: f64, step: f64, decimals: u8, format: NumFormat, default: &str) -> SettingDef {
        SettingDef {
            section: "s".into(),
            key: "k".into(),
            label: "K".into(),
            kind: Kind::Number(NumberSpec { min, max, step, decimals, format }),
            default: default.into(),
            active_when: None,
        }
    }

    #[test]
    fn number_steps_on_the_grid_and_stops_at_the_ends() {
        let d = number(2.0, 8.0, 1.0, 0, NumFormat::Plain, "4");
        assert_eq!(d.step("4", 1).as_deref(), Some("5"));
        assert_eq!(d.step("4", -1).as_deref(), Some("3"));
        assert_eq!(d.step("8", 1), None);
        assert_eq!(d.step("2", -1), None);
        assert!(!d.can_step("8", 1));
        assert!(d.can_step("8", -1));
        assert_eq!(d.display("6"), "6");
    }

    #[test]
    fn number_off_grid_moves_to_the_next_grid_value() {
        let d = number(0.1, 5.0, 0.05, 2, NumFormat::Times, "1.00");
        assert_eq!(d.step("1.00", 1).as_deref(), Some("1.05"));
        assert_eq!(d.step("1.00", -1).as_deref(), Some("0.95"));
        assert_eq!(d.step("1.33", 1).as_deref(), Some("1.35"));
        assert_eq!(d.step("1.33", -1).as_deref(), Some("1.30"));
        assert_eq!(d.step("0.10", -1), None);
        assert_eq!(d.step("4.98", 1).as_deref(), Some("5.00"));
        assert_eq!(d.display("1.25"), "1.25x");
        // garbage in the ini: the default is used
        assert_eq!(d.step("abc", 1).as_deref(), Some("1.05"));
        assert_eq!(d.effective(Some("abc")), "1.00");
    }

    /// Review finding 8: a step finer than the decimals still moves the value.
    #[test]
    fn number_decimals_grow_to_fit_the_step() {
        let d = number(0.0, 3.0, 0.25, 0, NumFormat::Plain, "1");
        let Kind::Number(n) = &d.kind else { unreachable!() };
        assert_eq!(n.write_decimals(), 2);
        assert_eq!(d.step("1", 1).as_deref(), Some("1.25"));
        assert_eq!(d.step("1.25", 1).as_deref(), Some("1.50"));
        assert_eq!(d.step("1", -1).as_deref(), Some("0.75"));
        assert!(d.can_step("1", 1));
        assert_eq!(d.effective(Some("junk")), "1.00");
        // Every press moves: walk the whole range both ways.
        let mut v = "0".to_string();
        let mut presses = 0;
        while let Some(next) = d.step(&v, 1) {
            assert_ne!(next, v);
            v = next;
            presses += 1;
            assert!(presses <= 12);
        }
        assert_eq!((v.as_str(), presses), ("3.00", 12));
        // Min and max count too; decimals already enough stay as they are.
        assert_eq!(number(0.5, 10.0, 1.0, 0, NumFormat::Plain, "1").step("1", 1).as_deref(), Some("2.0"));
        assert_eq!(number(2.0, 8.0, 1.0, 0, NumFormat::Plain, "4").step("4", 1).as_deref(), Some("5"));
        assert_eq!(number(0.0, 1.0, 0.1, 3, NumFormat::Plain, "0").step("0", 1).as_deref(), Some("0.100"));
    }

    #[test]
    fn percent_formats() {
        let p = number(0.0, 2.0, 0.05, 2, NumFormat::PlusPercent, "0.50");
        assert_eq!(p.display("0.5"), "+50%");
        assert_eq!(p.step("0.00", -1), None);
        let q = number(0.05, 2.0, 0.05, 2, NumFormat::Percent, "0.50");
        assert_eq!(q.display("0.75"), "75%");
        let r = number(0.0, 100.0, 10.0, 0, NumFormat::PlusPercentRaw, "50");
        assert_eq!(r.display("50"), "+50%");
        assert_eq!(r.step("50", 1).as_deref(), Some("60"));
        assert_eq!(r.step("50", -1).as_deref(), Some("40"));
        assert_eq!(r.step("100", 1), None);
        assert_eq!(r.step("0", -1), None);
        let eq = ActiveWhen::Equals("money_mode".into(), "per_player".into());
        assert!(eq.matches(Some("per_player")) && !eq.matches(Some("scaled")));
        let neq = ActiveWhen::NotEquals("money_mode".into(), "per_player".into());
        assert!(!neq.matches(Some("per_player")) && neq.matches(Some("scaled")));
    }

    #[test]
    fn choices_cycle_both_ways() {
        let d = SettingDef {
            section: "s".into(),
            key: "k".into(),
            label: "K".into(),
            kind: Kind::Choice(parse_choices("scaled=Scaled|equal_split=EQUAL SPLIT|fixed")),
            default: "scaled".into(),
            active_when: None,
        };
        assert_eq!(d.display("equal_split"), "EQUAL SPLIT");
        assert_eq!(d.display("fixed"), "FIXED");
        assert_eq!(d.display("SCALED"), "SCALED");
        assert_eq!(d.step("scaled", 1).as_deref(), Some("equal_split"));
        assert_eq!(d.step("scaled", -1).as_deref(), Some("fixed"));
        assert_eq!(d.step("fixed", 1).as_deref(), Some("scaled"));
        assert_eq!(d.effective(Some("bogus")), "scaled");
        assert_eq!(d.effective(Some("Equal_Split")), "equal_split");
    }

    #[test]
    fn toggles_flip() {
        let d = SettingDef {
            section: "s".into(),
            key: "k".into(),
            label: "K".into(),
            kind: Kind::Toggle,
            default: "true".into(),
            active_when: None,
        };
        assert_eq!(d.effective(None), "true");
        assert_eq!(d.effective(Some("no")), "false");
        assert_eq!(d.step("true", 0).as_deref(), Some("false"));
        assert_eq!(d.display("1"), "ON");
    }

    #[test]
    fn choice_spec_parsing() {
        let c = parse_choices(" a = Apple | b | =x | |c=");
        assert_eq!(
            c,
            vec![
                Choice { value: "a".into(), label: "APPLE".into() },
                Choice { value: "b".into(), label: "B".into() },
                Choice { value: "c".into(), label: "C".into() },
            ]
        );
    }
}
