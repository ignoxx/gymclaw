//! Parse a whole-message set in either order ("9x80", "80kgx9", "9 reps at 80"). Reps first is the default;
//! a "+" marks the weight too ("+10x8", "8x+10"), and a per-side suffix is ignored ("8/side", "8 per side").
//! Bodyweight exercises also take reps alone ("13", "13 reps", "13x"), and explicit bodyweight
//! phrases ("12 reps (no weight)", "12 bw", "bw x12") log 0 kg on any reps exercise. Timed exercises take a time
//! with its unit ("25 min", "25m", "90s", "1:30"), distance exercises a distance ("2 km", "40 m").
use std::sync::LazyLock;

use regex::Regex;
use serde::Serialize;

use crate::db::models::{SetType, WeightUnit};
use crate::domain::templates::Measure;
use crate::error::Result;

/// One set to log. Serialized into the log's retry key.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SetInput {
    pub weight: f64,
    pub reps: i64,
    pub set_type: SetType,
    /// A timed set's length (reps 0, weight 0).
    pub seconds: Option<i64>,
    /// A distance set's length (reps 0, weight 0).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub meters: Option<f64>,
}

impl SetInput {
    /// Reps at a weight (0 for bodyweight).
    pub fn reps(weight: f64, reps: i64, set_type: SetType) -> Self {
        SetInput { weight, reps, set_type, seconds: None, meters: None }
    }

    /// A timed working set.
    pub fn timed(seconds: i64) -> Self {
        SetInput { seconds: Some(seconds), ..Self::reps(0.0, 0, SetType::Working) }
    }

    /// A distance working set.
    pub fn distance(meters: f64) -> Self {
        SetInput { meters: Some(meters), ..Self::reps(0.0, 0, SetType::Working) }
    }

    /// What the set measured, from which value it carries.
    pub fn measure(&self) -> Measure {
        match (self.seconds, self.meters) {
            (Some(_), _) => Measure::Time,
            (None, Some(_)) => Measure::Distance,
            (None, None) => Measure::Reps,
        }
    }

    pub fn validate(&self) -> Result<()> {
        if !self.weight.is_finite() || self.weight < 0.0 || self.reps < 0 {
            crate::bail!("INVALID_SET", "Weight must be ≥ 0, reps > 0");
        }
        let block = self.reps != 0 || self.set_type != SetType::Working;
        match (self.seconds, self.meters) {
            (None, None) if self.reps == 0 => crate::bail!("INVALID_SET", "Weight must be ≥ 0, reps > 0"),
            (Some(s), None) if !(1..=6 * 3600).contains(&s) || block => {
                crate::bail!("INVALID_SET", "A timed set is one working set of 1 s to 6 h, without reps")
            }
            (None, Some(m)) if !(m.is_finite() && m > 0.0 && m <= 1_000_000.0) || block => {
                crate::bail!("INVALID_SET", "A distance set is one working set of up to 1000 km, without reps")
            }
            (Some(_), Some(_)) => crate::bail!("INVALID_SET", "A set is a time or a distance, not both"),
            _ => Ok(()),
        }
    }
}

const NUMBER: &str = r"\d+(?:[.,]\d+)?";
static PAIR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"^(\+\s*)?({NUMBER})\s*(kg|lbs?|reps?)?\s*[x×*]\s*(\+\s*)?({NUMBER})\s*(kg|lbs?|reps?)?$"))
        .expect("valid regex")
});
static AT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"^(\d+)\s*reps?\s*(?:at|@)\s*({NUMBER})\s*(kg|lbs?)?$")).expect("valid regex")
});
static REPS_ONLY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(\d+)\s*(?:reps?|[x×*])?$").expect("valid regex"));
const MAX_PLAUSIBLE_REPS: f64 = 30.0;
static DURATION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"^({NUMBER})\s*(h|hrs?|hours?|m|mins?|minutes?|s|secs?|seconds?)$|^(\d+):([0-5]\d)$"))
        .expect("valid regex")
});
static DISTANCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"^({NUMBER})\s*(km|kilomet(?:er|re)s?|m|met(?:er|re)s?)$")).expect("valid regex")
});
/// "/side", "per side", "each side", "a side", "each": reps per side say nothing the exercise doesn't.
static PER_SIDE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s*(?:/\s*side|(?:per|each|a)\s+side|each)\b").expect("valid regex"));
/// Explicit bodyweight markers ("bw", "bodyweight", "no weight", "without weight", "unweighted"),
/// optionally parenthesised or joined by ×/x/* ("bwx12", "12xbw").
static BODYWEIGHT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\(?\s*(?:\b(?:body\s*weight|no\s+weight|without\s+weight|unweighted|bw)\b|(?:\b|[x×*])bw(?:\b|[x×*]))\s*\)?",
    )
    .expect("valid regex")
});

/// Extract reps when the message explicitly marks bodyweight. Returns `None` if no bodyweight marker
/// is present or if anything besides a single positive rep count remains.
fn parse_bodyweight(clean: &str) -> Option<i64> {
    if !BODYWEIGHT.is_match(clean) {
        return None;
    }
    let stripped = BODYWEIGHT.replace_all(clean, " ");
    let rest = stripped.trim().trim_matches(|c: char| matches!(c, 'x' | '×' | '*')).trim();
    let m = REPS_ONLY.captures(rest)?;
    m[1].parse::<i64>().ok().filter(|&r| r > 0)
}

/// A time with its unit in seconds: "25 min", "25m", "1.5h", "90s", "1:30" (minutes:seconds). A bare
/// number is not a time: on a reps card it means reps.
fn parse_duration(text: &str) -> Option<i64> {
    let clean = text.trim().to_lowercase();
    let m = DURATION.captures(&clean)?;
    let seconds = if let (Some(minutes), Some(secs)) = (m.get(3), m.get(4)) {
        minutes.as_str().parse::<f64>().ok()? * 60.0 + secs.as_str().parse::<f64>().ok()?
    } else {
        let unit = match &m[2][..1] {
            "h" => 3600.0,
            "m" => 60.0,
            _ => 1.0,
        };
        number(&m[1]) * unit
    };
    Some(seconds.round() as i64).filter(|s| *s > 0)
}

/// A distance in meters: "2 km", "2.5km", "500 meters". A bare "m" is meters only when `m_is_meters`
/// (a distance exercise); elsewhere "25m" is minutes.
fn parse_distance(text: &str, m_is_meters: bool) -> Option<f64> {
    let clean = text.trim().to_lowercase();
    let m = DISTANCE.captures(&clean)?;
    let meters = match &m[2] {
        "m" if !m_is_meters => return None,
        unit if unit.starts_with('k') => number(&m[1]) * 1000.0,
        _ => number(&m[1]),
    };
    Some(meters).filter(|m| m.is_finite() && *m > 0.0)
}

/// A time or distance block as a working set, for exercises done for time or distance. On a distance
/// exercise "40 m" is meters, elsewhere minutes.
pub fn parse_block(text: &str, measure: Measure) -> Option<SetInput> {
    let distance = parse_distance(text, measure == Measure::Distance).map(SetInput::distance);
    distance.or_else(|| parse_duration(text).map(SetInput::timed))
}

/// Explicit warmup prefix/suffix ("w 10x45", "wu 8x40", "warmup 10x45kg", "10x45 warmup", "10x45 (w)").
static WARMUP_PREFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:warm[\s-]?up|warm|wu|w)\s+").expect("valid regex"));
static WARMUP_SUFFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s+(?:\((?:warm[\s-]?up|warm|wu|w)\)|warm[\s-]?up|wu)$").expect("valid regex"));
/// Multi-set separators: semicolon, newline, or comma followed by whitespace (never matches European
/// decimal commas like `8x72,5`).
static MULTI_SEP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[;\n]|,\s+").expect("valid regex"));
const MAX_MULTI_SETS: usize = 8;

/// Strips an explicit warmup tag (`w `, `wu `, `warm `, `warmup `, `warm-up `, or trailing `(w)`/`warmup`).
fn strip_warmup(clean: &str) -> (&str, bool) {
    if let Some(m) = WARMUP_PREFIX.find(clean) {
        return (clean[m.end()..].trim(), true);
    }
    if let Some(m) = WARMUP_SUFFIX.find(clean) {
        return (clean[..m.start()].trim(), true);
    }
    (clean, false)
}

/// Split a multi-set shorthand message (`8x80, 8x80, 7x80`, `w 10x40; 8x80`, newline-separated) into
/// individual trimmed set chunks without splitting European decimal commas (`8x72,5`).
pub fn split_chunks(text: &str) -> Vec<&str> {
    MULTI_SEP.split(text.trim()).map(str::trim).filter(|s| !s.is_empty()).collect()
}

fn looks_like_single_set(text: &str) -> bool {
    let lowered = PER_SIDE.replace_all(&text.trim().to_lowercase(), "").trim().to_string();
    let (clean, _) = strip_warmup(&lowered);
    parse_bodyweight(clean).is_some()
        || [&PAIR, &AT, &REPS_ONLY].iter().any(|r| r.is_match(clean))
        || parse_block(clean, Measure::Distance).is_some()
}

/// Whether a whole message reads as one or more sets (reps and weight, optional warmup tag, reps
/// alone, a time or a distance, or up to 8 comma/semicolon/newline-separated sets), so it goes to
/// the coach before the agent. Ambiguous pairs ("8x8") count: the coach asks.
pub fn looks_like_set(text: &str) -> bool {
    let chunks = split_chunks(text);
    !chunks.is_empty() && chunks.len() <= MAX_MULTI_SETS && chunks.iter().all(|c| looks_like_single_set(c))
}

fn ambiguous<T>() -> Result<T> {
    crate::bail!("AMBIGUOUS_SET", "How many reps and what weight? E.g. 9x80.")
}

fn number(text: &str) -> f64 {
    text.replace(',', ".").parse().unwrap_or(f64::NAN)
}

/// A working set of reps and weight (returned in canonical kg). Order is decided by unit words or "+",
/// then rep plausibility (only one side above 30 is the weight), then closeness to `expected_weight`
/// (in canonical kg, compared in the input unit), then reps-first.
pub fn parse_set(
    text: &str,
    expected_weight: Option<f64>,
    bodyweight: bool,
    default_unit: WeightUnit,
) -> Result<SetInput> {
    let lowered = PER_SIDE.replace_all(&text.trim().to_lowercase(), "").trim().to_string();
    let (clean, is_warmup) = strip_warmup(&lowered);
    let set_type = if is_warmup { SetType::Warmup } else { SetType::Working };
    let set = |weight: f64, reps: i64| Ok(SetInput::reps(weight, reps, set_type));
    let explicit_unit = |u: Option<&str>| match u {
        Some("kg") => Some(WeightUnit::Kg),
        Some("lb" | "lbs") => Some(WeightUnit::Lb),
        _ => None,
    };
    if BODYWEIGHT.is_match(clean) {
        return match parse_bodyweight(clean) {
            Some(reps) => set(0.0, reps),
            None => ambiguous(),
        };
    }
    if bodyweight
        && let Some(m) = REPS_ONLY.captures(clean)
        && let Ok(reps) = m[1].parse::<i64>()
        && reps > 0
    {
        return set(0.0, reps);
    }
    if let Some(m) = AT.captures(clean) {
        let Ok(reps) = m[1].parse::<i64>() else { return ambiguous() };
        if reps <= 0 {
            return ambiguous();
        }
        let weight = number(&m[2]);
        if !weight.is_finite() {
            return ambiguous();
        }
        let unit = explicit_unit(m.get(3).map(|u| u.as_str())).unwrap_or(default_unit);
        return set(unit.to_kg(weight), reps);
    }
    let Some(m) = PAIR.captures(clean) else { return ambiguous() };
    let (a, b) = (number(&m[2]), number(&m[5]));
    // "+" marks the weight like a unit word does: "+10x8" is 8 reps with 10 added.
    let unit = |plus: usize, unit: usize| m.get(unit).map(|u| u.as_str()).or(m.get(plus).map(|_| "+"));
    let (left, right) = (unit(1, 3), unit(4, 6));
    let weight_unit = |u: Option<&str>| matches!(u, Some("kg" | "lb" | "lbs" | "+"));
    let rep_unit = |u: Option<&str>| u.is_some_and(|u| u.starts_with("rep"));
    if (weight_unit(left) && weight_unit(right)) || (rep_unit(left) && rep_unit(right)) {
        return ambiguous();
    }
    let parsed_unit = explicit_unit(left).or_else(|| explicit_unit(right)).unwrap_or(default_unit);
    let expected_display = expected_weight.map(|kg| parsed_unit.to_display(kg));
    let integer = |v: f64| v.fract() == 0.0;
    let (weight, reps) = if weight_unit(left) || rep_unit(right) {
        (a, b)
    } else if weight_unit(right) || rep_unit(left) {
        (b, a)
    } else if !integer(a) || !integer(b) {
        if !integer(a) { (a, b) } else { (b, a) }
    } else if (a > MAX_PLAUSIBLE_REPS) != (b > MAX_PLAUSIBLE_REPS) {
        if a > MAX_PLAUSIBLE_REPS { (a, b) } else { (b, a) }
    } else if let Some(expected) = expected_display.filter(|e| (a - e).abs() != (b - e).abs()) {
        if (a - expected).abs() < (b - expected).abs() { (a, b) } else { (b, a) }
    } else {
        (b, a)
    };
    if !integer(reps) || reps <= 0.0 {
        return ambiguous();
    }
    set(parsed_unit.to_kg(weight), reps as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(weight: f64, reps: i64) -> SetInput {
        SetInput::reps(weight, reps, SetType::Working)
    }

    #[test]
    fn parses_warmup_markers_and_multi_set_shorthand_without_breaking_decimal_comma() {
        for raw in ["w 10x45", "wu 10x45kg", "warmup 10x45", "warm-up 10x45", "10x45 warmup", "10x45 (w)"] {
            assert!(looks_like_set(raw), "{raw}");
            assert_eq!(
                parse_set(raw, Some(80.0), false, WeightUnit::Kg).unwrap(),
                SetInput::reps(45.0, 10, SetType::Warmup),
                "{raw}"
            );
        }
        assert!(looks_like_set("8x80, 8x80, 7x80"));
        assert!(looks_like_set("w 10x40; 8x80; 8x80"));
        assert!(looks_like_set("8x72,5, 8x72,5"));
        assert_eq!(split_chunks("8x72,5"), vec!["8x72,5"]);
        assert_eq!(split_chunks("8x72,5, 8x72,5"), vec!["8x72,5", "8x72,5"]);
        assert!(!looks_like_set("8x80, skipped the last one"));
    }

    #[test]
    fn weighted_sets_units_and_disambiguation() {
        let cases = [
            // reps×weight, weight×reps, units, separators, decimal comma, added weight, per-side
            ("80x9", None, WeightUnit::Kg, set(80.0, 9)),
            ("9x80", None, WeightUnit::Kg, set(80.0, 9)),
            ("80 KG × 9", None, WeightUnit::Kg, set(80.0, 9)),
            ("9 reps at 80kg", None, WeightUnit::Kg, set(80.0, 9)),
            ("80kgx9 reps", None, WeightUnit::Kg, set(80.0, 9)),
            ("8x72,5", None, WeightUnit::Kg, set(72.5, 8)),
            ("72,5x8", None, WeightUnit::Kg, set(72.5, 8)),
            ("+10x8", None, WeightUnit::Kg, set(10.0, 8)),
            ("8/side x 10kg", None, WeightUnit::Kg, set(10.0, 8)),
            ("+10 x 8 per side", None, WeightUnit::Kg, set(10.0, 8)),
            // lb explicit & default unit conversion; explicit kg beats default lb
            ("135lb x 8", None, WeightUnit::Kg, set(61.23, 8)),
            ("8 reps at 135 lb", None, WeightUnit::Kg, set(61.23, 8)),
            ("8x135", None, WeightUnit::Lb, set(61.23, 8)),
            ("8x60kg", None, WeightUnit::Lb, set(60.0, 8)),
            // expected_weight disambiguates ambiguous pairs; implausible reps (>30) beat stale target
            ("10x12", Some(10.0), WeightUnit::Kg, set(10.0, 12)),
            ("10x12", None, WeightUnit::Kg, set(12.0, 10)),
            ("49x10", Some(10.0), WeightUnit::Kg, set(49.0, 10)),
        ];
        for (input, expected, unit, want) in cases {
            assert!(looks_like_set(input), "looks_like_set({input:?})");
            let got = parse_set(input, expected, false, unit).unwrap();
            assert_eq!(got, want, "{input:?}");
            assert!(got.validate().is_ok(), "{input:?}");
        }
    }

    #[test]
    fn bodyweight_time_and_distance_sets() {
        for (input, reps) in [("13", 13), ("13 reps", 13), ("13x", 13), ("8/side", 8), ("8 per side", 8)] {
            assert_eq!(parse_set(input, None, true, WeightUnit::Kg).unwrap(), set(0.0, reps), "{input:?}");
        }
        for phrase in ["12 reps (no weight)", "12 bw", "12 bodyweight", "bw x12", "12xbw", "12 unweighted"] {
            assert!(looks_like_set(phrase), "{phrase:?}");
            assert_eq!(parse_set(phrase, Some(40.0), false, WeightUnit::Kg).unwrap(), set(0.0, 12), "{phrase:?}");
        }
        let blocks = [
            ("25 min", Measure::Time, SetInput::timed(1500)),
            ("25m", Measure::Time, SetInput::timed(1500)),
            ("1.5h", Measure::Time, SetInput::timed(5400)),
            ("1:30", Measure::Time, SetInput::timed(90)),
            ("40 m", Measure::Time, SetInput::timed(2400)),
            ("40 m", Measure::Distance, SetInput::distance(40.0)),
            ("2 km", Measure::Time, SetInput::distance(2000.0)),
            ("2.5km", Measure::Distance, SetInput::distance(2500.0)),
            ("500 meters", Measure::Distance, SetInput::distance(500.0)),
        ];
        for (input, measure, want) in blocks {
            assert!(looks_like_set(input), "{input:?}");
            assert_eq!(parse_block(input, measure), Some(want), "{input:?}");
        }
    }

    #[test]
    fn rejects_invalid_ambiguous_and_chat_inputs() {
        for bad in [
            "how long do I rest?",
            "80x9 then 80x10",
            "did 12 reps (no weight) today",
            "12,5",
            "80,5",
            "12 kg bw",
            "12x40 bw",
            "no weight",
            "-80x9",
            "80x9?",
            "80/9",
        ] {
            assert!(!looks_like_set(bad), "should not look like a set: {bad:?}");
            assert!(parse_set(bad, Some(40.0), true, WeightUnit::Kg).is_err(), "{bad:?}");
        }
        for ambiguous in ["80", "9 reps", "80kg x 9kg", "80lb x 9kg", "+8x+10", "25 min"] {
            assert!(parse_set(ambiguous, None, false, WeightUnit::Kg).is_err(), "{ambiguous:?}");
        }
        for bad_block in ["40", "10x40", "0 min", "1:75", "25 min 30"] {
            assert_eq!(parse_block(bad_block, Measure::Distance), None, "{bad_block:?}");
        }
    }
}
