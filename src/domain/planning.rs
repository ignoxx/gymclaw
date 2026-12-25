//! Pure week planner: deterministic slots; maximize session count first, then
//! aggregate score. Recovery uses local calendar dates, not elapsed 24-hour periods. The search keeps
//! the best slot per day, then considers all weekday combinations (at most 128 per week). No provider
//! data means unknown crowd, never fabricated occupancy.
//!
//! - Candidates every 15 minutes, at the preferred and then the minimum duration. A slot needs the
//!   workout inside the local window, prep not in the past, and the whole block from prep to getting
//!   home free (half-open intervals, so touching appointments are fine).
//! - Existing sessions count toward the weekly target and max, and toward recovery.
//! - Equal scores keep the earliest candidate, preferred duration first.
//! - An impossible minimum is reported (`minimum_met`, `shortfall`), never met by relaxing a rule.
use jiff::SignedDuration;
use jiff::civil::Date;
use serde::Serialize;

use crate::domain::profile::Profile;
use crate::error::Result;
use crate::time::Ts;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Interval {
    pub start: Ts,
    pub end: Ts,
}

/// Half-open intervals [start, end) overlap.
pub fn overlaps(start: Ts, end: Ts, other: &Interval) -> bool {
    start < other.end && other.start < end
}

/// Planner inputs for one slot start. Missing signals score neutral.
#[derive(Clone, Debug, serde::Serialize)]
pub struct SlotSignal {
    pub start: Ts,
    pub crowd: Option<f64>,
    pub confidence: f64,
    pub preferred_time: f64,
}

/// Candidate starts are this far apart.
pub const STEP_MINUTES: i64 = 15;
/// Below crowd_preference_weight (default 1): habits break ties, a quiet slot still beats a busy habitual one.
const PREFERRED_TIME_WEIGHT: f64 = 0.4;
const UNCERTAINTY_WEIGHT: f64 = 0.5;
const SHORTENED_DURATION_PENALTY: f64 = 1.0;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ScoreParts {
    pub crowd: f64,
    pub preferred_time: f64,
    pub uncertainty: f64,
    pub duration: f64,
}

impl ScoreParts {
    fn total(&self) -> f64 {
        self.crowd + self.preferred_time + self.uncertainty + self.duration
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Candidate {
    pub start: Ts,
    pub end: Ts,
    pub prep_start: Ts,
    pub leave_home: Ts,
    pub home_at: Ts,
    pub crowd: Option<f64>,
    pub confidence: f64,
    pub score: f64,
    pub score_parts: Option<ScoreParts>,
}

impl Candidate {
    /// A workout from `start` to `end` with its get-ready, leave-home and home-again times; unscored.
    pub fn at(start: Ts, end: Ts, profile: &Profile) -> Candidate {
        Candidate {
            start,
            end,
            prep_start: start.mins(-(profile.prep_minutes + profile.commute_to_gym_minutes)),
            leave_home: start.mins(-profile.commute_to_gym_minutes),
            home_at: end.mins(profile.commute_home_minutes),
            crowd: None,
            confidence: 0.0,
            score: 0.0,
            score_parts: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Plan {
    pub sessions: Vec<Candidate>,
    pub minimum_met: bool,
    pub shortfall: i64,
}

#[derive(Default)]
pub struct Inputs {
    /// Time no slot may touch, prep and travel included.
    pub busy: Vec<Interval>,
    /// Sessions that count toward the week and need recovery around them.
    pub existing: Vec<Interval>,
    /// Skipped sessions: they count toward the week (the owner chose not to make them up) but were never
    /// trained, so they need no recovery around them.
    pub skipped: Vec<Interval>,
    pub signals: Vec<SlotSignal>,
}

/// Weeks are keyed by their Monday.
pub fn require_monday(week_start: Date) -> crate::error::Result<()> {
    if week_start.weekday() != jiff::civil::Weekday::Monday {
        crate::bail!("INVALID_WEEK", "week_start must be Monday");
    }
    Ok(())
}

pub fn weekday(day: Date) -> i64 {
    day.weekday().to_monday_zero_offset() as i64
}

pub fn recovery_ok(start: Ts, end: Ts, other: &Interval, profile: &Profile) -> bool {
    let tz = profile.tz();
    let (first, last) = (start.local(&tz).date(), end.local(&tz).date());
    let (other_first, other_last) = (other.start.local(&tz).date(), other.end.local(&tz).date());
    let required = profile.minimum_full_rest_days_between_sessions + 1;
    let days = |a: Date, b: Date| (a - b).get_days() as i64;
    days(first, other_last) >= required || days(other_first, last) >= required
}

pub fn generate_candidates(profile: &Profile, week_start: Date, inputs: &Inputs, now: Ts) -> Result<Vec<Candidate>> {
    require_monday(week_start)?;
    let tz = profile.tz();
    let mut durations = vec![profile.preferred_workout_minutes, profile.minimum_workout_minutes];
    durations.sort_unstable_by(|a, b| b.cmp(a));
    durations.dedup();
    let step = SignedDuration::from_mins(STEP_MINUTES);
    let signals: std::collections::HashMap<Ts, &SlotSignal> = inputs.signals.iter().map(|s| (s.start, s)).collect();
    let neutral = SlotSignal { start: now, crowd: None, confidence: 0.0, preferred_time: 0.0 };
    let mut result = Vec::new();
    for offset in 0..7 {
        let day = week_start.checked_add(jiff::Span::new().days(offset))?;
        if !profile.weekdays_allowed.contains(&weekday(day)) {
            continue;
        }
        let earliest = Ts(day.to_datetime(profile.earliest_workout_start).to_zoned(tz.clone())?.timestamp());
        let latest = Ts(day.to_datetime(profile.latest_workout_finish).to_zoned(tz.clone())?.timestamp());
        // Iterate real instants: skips nonexistent spring times, keeps both fall folds.
        let mut start = earliest;
        while start < latest {
            let local = start.local(&tz);
            if local.date() != day || local.time() < profile.earliest_workout_start {
                start = start + step;
                continue;
            }
            for &duration in &durations {
                let slot = Candidate::at(start, start.mins(duration), profile);
                if slot.prep_start < now || slot.end > latest {
                    continue;
                }
                if inputs.busy.iter().any(|b| overlaps(slot.prep_start, slot.home_at, b)) {
                    continue;
                }
                if inputs.existing.iter().any(|s| !recovery_ok(slot.start, slot.end, s, profile)) {
                    continue;
                }
                let signal = signals.get(&start).copied().unwrap_or(&neutral);
                let confidence = if signal.crowd.is_some() { signal.confidence } else { 0.0 };
                let parts = ScoreParts {
                    crowd: signal.crowd.map_or(0.0, |c| profile.crowd_preference_weight * (1.0 - c)),
                    preferred_time: PREFERRED_TIME_WEIGHT * signal.preferred_time,
                    uncertainty: -UNCERTAINTY_WEIGHT * (1.0 - confidence),
                    duration: -SHORTENED_DURATION_PENALTY * (profile.preferred_workout_minutes - duration) as f64
                        / profile.preferred_workout_minutes as f64,
                };
                result.push(Candidate {
                    crowd: signal.crowd,
                    confidence,
                    score: parts.total(),
                    score_parts: Some(parts),
                    ..slot
                });
            }
            start = start + step;
        }
    }
    Ok(result)
}

pub fn plan_week(profile: &Profile, week_start: Date, inputs: &Inputs, now: Ts) -> Result<Plan> {
    let tz = profile.tz();
    let week_end = week_start.checked_add(jiff::Span::new().days(7))?;
    let existing_count = inputs
        .existing
        .iter()
        .chain(&inputs.skipped)
        .filter(|s| (week_start..week_end).contains(&s.start.local(&tz).date()))
        .count() as i64;
    let capacity = (profile.weekly_target_sessions.min(profile.weekly_max_sessions) - existing_count).max(0) as usize;
    let candidates = generate_candidates(profile, week_start, inputs, now)?;
    let mut by_day: std::collections::BTreeMap<Date, Candidate> = Default::default();
    for candidate in candidates {
        let day = candidate.start.local(&tz).date();
        if by_day.get(&day).is_none_or(|current| candidate.score > current.score) {
            by_day.insert(day, candidate);
        }
    }
    let days: Vec<Date> = by_day.keys().copied().collect();
    let rest = profile.minimum_full_rest_days_between_sessions;
    let mut best: Vec<Date> = Vec::new();
    let mut best_key = (-1i64, f64::NEG_INFINITY);
    for size in 0..=capacity.min(days.len()) {
        for selected in combinations(&days, size) {
            if selected.windows(2).any(|w| ((w[1] - w[0]).get_days() as i64) <= rest) {
                continue;
            }
            let key = (size as i64, selected.iter().fold(0.0, |sum, d| sum + by_day[d].score));
            if key.0 > best_key.0 || key.0 == best_key.0 && key.1 > best_key.1 {
                best = selected;
                best_key = key;
            }
        }
    }
    let sessions: Vec<Candidate> = best.iter().map(|d| by_day[d].clone()).collect();
    let total = existing_count + sessions.len() as i64;
    Ok(Plan {
        sessions,
        minimum_met: total >= profile.weekly_min_sessions,
        shortfall: (profile.weekly_target_sessions - total).max(0),
    })
}

/// All `size`-subsets in lexicographic order, like itertools.combinations.
fn combinations<T: Copy>(items: &[T], size: usize) -> Vec<Vec<T>> {
    if size == 0 {
        return vec![vec![]];
    }
    let mut out = Vec::new();
    for (i, &first) in items.iter().enumerate() {
        for mut rest in combinations(&items[i + 1..], size - 1) {
            rest.insert(0, first);
            out.push(rest);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::zone;

    const WEEK: Date = jiff::civil::date(2026, 10, 12);

    fn at(day: i8, hour: i8, minute: i8) -> Ts {
        Ts(jiff::civil::date(2026, 10, day)
            .at(hour, minute, 0, 0)
            .to_zoned(zone("Europe/Berlin").unwrap())
            .unwrap()
            .timestamp())
    }

    fn signal(start: Ts, crowd: f64, confidence: f64, preferred_time: f64) -> SlotSignal {
        SlotSignal { start, crowd: Some(crowd), confidence, preferred_time }
    }

    fn days(plan: &Plan) -> Vec<i64> {
        plan.sessions.iter().map(|c| weekday(c.start.local(&zone("Europe/Berlin").unwrap()).date())).collect()
    }

    fn plan(profile: &Profile, inputs: Inputs) -> Plan {
        plan_week(profile, WEEK, &inputs, at(11, 0, 0)).unwrap()
    }

    #[test]
    fn maximizes_target_sessions_across_allowed_days_and_window() {
        // Session count beats a single perfect Tuesday slot.
        let p = plan(
            &Profile::default(),
            Inputs { signals: vec![signal(at(13, 12, 0), 0.0, 1.0, 1.0)], ..Inputs::default() },
        );
        assert_eq!(days(&p), [0, 2, 4]);
        assert!(p.minimum_met && p.shortfall == 0);

        // Within a day, quiet beats habitual, and habit breaks crowd ties.
        let single = Profile {
            weekdays_allowed: vec![0],
            weekly_min_sessions: 1,
            weekly_target_sessions: 1,
            weekly_max_sessions: 1,
            ..Profile::default()
        };
        let busy_habit = signal(at(12, 13, 0), 2.0 / 3.0, 0.9, 0.9);
        let quiet = signal(at(12, 16, 0), 1.0 / 3.0, 0.9, 0.2);
        assert_eq!(
            plan(&single, Inputs { signals: vec![busy_habit.clone(), quiet.clone()], ..Inputs::default() }).sessions[0]
                .start,
            quiet.start
        );
        let tied = SlotSignal { crowd: Some(2.0 / 3.0), ..quiet };
        assert_eq!(
            plan(&single, Inputs { signals: vec![busy_habit.clone(), tied], ..Inputs::default() }).sessions[0].start,
            busy_habit.start
        );

        // Narrow window falls back to minimum workout duration and reports shortfall.
        let tight = Profile {
            weekdays_allowed: vec![0],
            earliest_workout_start: jiff::civil::time(19, 0, 0, 0),
            latest_workout_finish: jiff::civil::time(19, 45, 0, 0),
            ..Profile::default()
        };
        let short = plan(&tight, Inputs::default());
        assert_eq!(short.sessions[0].end - short.sessions[0].start, SignedDuration::from_mins(45));
        assert!(!short.minimum_met && short.shortfall == 2);
        assert_eq!(
            plan_week(&Profile::default(), jiff::civil::date(2026, 10, 13), &Inputs::default(), at(11, 0, 0))
                .unwrap_err()
                .code(),
            "INVALID_WEEK"
        );
    }

    #[test]
    fn avoids_busy_intervals_with_prep_and_commute_buffers() {
        let p = Profile {
            earliest_workout_start: jiff::civil::time(19, 0, 0, 0),
            latest_workout_finish: jiff::civil::time(20, 10, 0, 0),
            weekdays_allowed: vec![0],
            minimum_workout_minutes: 70,
            ..Profile::default()
        };
        let cands = |busy: &[Interval]| {
            generate_candidates(&p, WEEK, &Inputs { busy: busy.to_vec(), ..Inputs::default() }, at(11, 0, 0)).unwrap()
        };
        assert!(cands(&[Interval { start: at(12, 18, 40), end: at(12, 19, 0) }]).is_empty());
        assert!(cands(&[Interval { start: at(12, 20, 20), end: at(12, 21, 0) }]).is_empty());
        let ok = cands(&[
            Interval { start: at(12, 18, 0), end: at(12, 18, 25) },
            Interval { start: at(12, 20, 30), end: at(12, 21, 0) },
        ]);
        assert_eq!(ok.len(), 1);
        assert_eq!(
            (ok[0].start - ok[0].prep_start, ok[0].home_at - ok[0].end),
            (SignedDuration::from_mins(35), SignedDuration::from_mins(20))
        );

        let now = at(12, 19, 0);
        let future = generate_candidates(&Profile::default(), WEEK, &Inputs::default(), now).unwrap();
        assert!(!future.is_empty() && future.iter().all(|c| c.prep_start >= now));

        let blocked = plan(
            &Profile::default(),
            Inputs { busy: vec![Interval { start: at(12, 0, 0), end: at(19, 0, 0) }], ..Inputs::default() },
        );
        assert!(blocked.sessions.is_empty() && !blocked.minimum_met && blocked.shortfall == 3);
    }

    #[test]
    fn enforces_minimum_full_rest_days_across_weeks_and_skipped_slots() {
        let sunday = vec![Interval { start: at(11, 0, 0), end: at(11, 0, 20) }];
        let after_sunday = plan(&Profile::default(), Inputs { existing: sunday.clone(), ..Inputs::default() });
        assert_eq!(after_sunday.sessions.len(), 2);
        assert!(!days(&after_sunday).contains(&0));

        // Skipped Sunday needs no recovery; skipped Monday still counts toward weekly target.
        assert_eq!(days(&plan(&Profile::default(), Inputs { skipped: sunday, ..Inputs::default() })), [0, 2, 4]);
        let monday = vec![Interval { start: at(12, 11, 0), end: at(12, 12, 0) }];
        assert_eq!(plan(&Profile::default(), Inputs { skipped: monday, ..Inputs::default() }).sessions.len(), 2);

        // Existing sessions count toward weekly_max_sessions.
        let existing: Vec<Interval> =
            after_sunday.sessions.iter().map(|c| Interval { start: c.start, end: c.end }).collect();
        let capped =
            Profile { weekly_min_sessions: 1, weekly_target_sessions: 2, weekly_max_sessions: 2, ..Profile::default() };
        let full = plan(&capped, Inputs { existing, ..Inputs::default() });
        assert!(full.sessions.is_empty() && full.minimum_met && full.shortfall == 0);
    }
}
