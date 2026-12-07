//! The owner's training constraints (one row). Changes are validated as a whole profile.
use jiff::civil::Time;
use jiff::tz::TimeZone;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::db::Connection;
use crate::db::Json;
use crate::db::models::{SessionReminder, UserProfile, WeightUnit};
use crate::error::{Error, Result};
use crate::time::{Ts, zone};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct Profile {
    pub timezone: String,
    pub weekly_min_sessions: i64,
    pub weekly_target_sessions: i64,
    pub weekly_max_sessions: i64,
    /// Monday = 0.
    pub weekdays_allowed: Vec<i64>,
    pub minimum_full_rest_days_between_sessions: i64,
    #[serde(with = "local_time")]
    #[schemars(with = "String")]
    pub earliest_workout_start: Time,
    #[serde(with = "local_time")]
    #[schemars(with = "String")]
    pub latest_workout_finish: Time,
    pub preferred_workout_minutes: i64,
    pub minimum_workout_minutes: i64,
    pub prep_minutes: i64,
    pub commute_to_gym_minutes: i64,
    pub commute_home_minutes: i64,
    /// Rest between sets, the same for every exercise. `rest` mid-workout changes it for that workout;
    /// with `remember` it is saved here.
    pub rest_seconds: i64,
    pub crowd_preference_weight: f64,
    /// Calendar event location: calendar apps derive travel time / time-to-leave from it.
    pub gym_address: Option<String>,
    /// Preferred display/input unit (kg or lb); stored weights remain canonical kg.
    pub weight_unit: WeightUnit,
    /// Built-in session reminders: `get_ready`, `leave`, `start`, `no_show`. Default: `["leave", "no_show"]`.
    pub session_reminders: Vec<SessionReminder>,
}

impl Default for Profile {
    fn default() -> Self {
        Profile {
            timezone: "Europe/Berlin".into(),
            weekly_min_sessions: 2,
            weekly_target_sessions: 3,
            weekly_max_sessions: 3,
            weekdays_allowed: vec![0, 1, 2, 3, 4],
            minimum_full_rest_days_between_sessions: 1,
            earliest_workout_start: Time::constant(7, 0, 0, 0),
            latest_workout_finish: Time::constant(22, 0, 0, 0),
            preferred_workout_minutes: 70,
            minimum_workout_minutes: 45,
            prep_minutes: 15,
            commute_to_gym_minutes: 20,
            commute_home_minutes: 20,
            rest_seconds: 90,
            crowd_preference_weight: 1.0,
            gym_address: None,
            weight_unit: WeightUnit::Kg,
            session_reminders: vec![SessionReminder::Leave, SessionReminder::NoShow],
        }
    }
}

impl Profile {
    pub fn tz(&self) -> TimeZone {
        zone(&self.timezone).unwrap_or(TimeZone::UTC)
    }

    pub fn validate(&self) -> Result<()> {
        let fail = |m: &str| Err(Error::domain("INVALID_PROFILE", m.to_string()));
        zone(&self.timezone)?;
        let counts = [
            self.weekly_min_sessions,
            self.weekly_target_sessions,
            self.minimum_full_rest_days_between_sessions,
            self.prep_minutes,
            self.commute_to_gym_minutes,
            self.commute_home_minutes,
        ];
        if counts.iter().any(|v| *v < 0) || !(0..=7).contains(&self.weekly_max_sessions) {
            return fail("Counts and minutes can't be negative; weekly maximum is 0–7");
        }
        if [self.preferred_workout_minutes, self.minimum_workout_minutes, self.rest_seconds].iter().any(|v| *v <= 0) {
            return fail("Durations must be positive");
        }
        if !self.crowd_preference_weight.is_finite() || self.crowd_preference_weight < 0.0 {
            return fail("crowd_preference_weight must be finite and nonnegative");
        }
        if self.weekdays_allowed.iter().any(|d| !(0..=6).contains(d)) {
            return fail("Weekdays are 0 (Monday) to 6");
        }
        if !(self.weekly_min_sessions <= self.weekly_target_sessions
            && self.weekly_target_sessions <= self.weekly_max_sessions)
        {
            return fail("Weekly minimum <= target <= maximum required");
        }
        if self.minimum_workout_minutes > self.preferred_workout_minutes {
            return fail("Minimum duration exceeds preferred duration");
        }
        if self.earliest_workout_start >= self.latest_workout_finish {
            return fail("Workout bounds must fit within one local day");
        }
        let mut days = self.weekdays_allowed.clone();
        days.sort();
        days.dedup();
        if days.len() != self.weekdays_allowed.len() {
            return fail("Duplicate allowed weekdays");
        }
        if let Some(address) = &self.gym_address
            && !(3..=200).contains(&address.chars().count())
        {
            return fail("Gym address must be 3–200 characters");
        }
        let mut seen = Vec::with_capacity(self.session_reminders.len());
        for r in &self.session_reminders {
            if seen.contains(r) {
                return fail("Duplicate session reminder");
            }
            seen.push(*r);
        }
        Ok(())
    }

    fn from_row(row: &UserProfile) -> Result<Profile> {
        let time = |s: &str| local_time::parse(s).map_err(|e| Error::domain("INVALID_PROFILE", e));
        Ok(Profile {
            timezone: row.timezone.clone(),
            weekly_min_sessions: row.weekly_min_sessions,
            weekly_target_sessions: row.weekly_target_sessions,
            weekly_max_sessions: row.weekly_max_sessions,
            weekdays_allowed: row.weekdays_allowed.0.clone(),
            minimum_full_rest_days_between_sessions: row.minimum_full_rest_days_between_sessions,
            earliest_workout_start: time(&row.earliest_workout_start)?,
            latest_workout_finish: time(&row.latest_workout_finish)?,
            preferred_workout_minutes: row.preferred_workout_minutes,
            minimum_workout_minutes: row.minimum_workout_minutes,
            prep_minutes: row.prep_minutes,
            commute_to_gym_minutes: row.commute_to_gym_minutes,
            commute_home_minutes: row.commute_home_minutes,
            rest_seconds: row.rest_seconds,
            crowd_preference_weight: row.crowd_preference_weight,
            gym_address: row.gym_address.clone(),
            weight_unit: row.weight_unit,
            session_reminders: row.session_reminders.0.clone(),
        })
    }

    fn write(&self, row: &mut UserProfile) {
        row.timezone = self.timezone.clone();
        row.weekly_min_sessions = self.weekly_min_sessions;
        row.weekly_target_sessions = self.weekly_target_sessions;
        row.weekly_max_sessions = self.weekly_max_sessions;
        row.weekdays_allowed = Json(self.weekdays_allowed.clone());
        row.minimum_full_rest_days_between_sessions = self.minimum_full_rest_days_between_sessions;
        row.earliest_workout_start = local_time::format(self.earliest_workout_start);
        row.latest_workout_finish = local_time::format(self.latest_workout_finish);
        row.preferred_workout_minutes = self.preferred_workout_minutes;
        row.minimum_workout_minutes = self.minimum_workout_minutes;
        row.prep_minutes = self.prep_minutes;
        row.commute_to_gym_minutes = self.commute_to_gym_minutes;
        row.commute_home_minutes = self.commute_home_minutes;
        row.rest_seconds = self.rest_seconds;
        row.crowd_preference_weight = self.crowd_preference_weight;
        row.gym_address = self.gym_address.clone();
        row.weight_unit = self.weight_unit;
        row.session_reminders = Json(self.session_reminders.clone());
    }
}

/// The profile, created with defaults (timezone from `GYMCLAW_TIMEZONE`) on first use.
pub fn get_profile(db: &Connection) -> Result<Profile> {
    if let Some(row) = UserProfile::get(db, 1)? {
        return Profile::from_row(&row);
    }
    let profile = Profile { timezone: crate::config::timezone_seed(), ..Profile::default() };
    let now = Ts::now();
    let mut row = UserProfile {
        id: 1,
        timezone: String::new(),
        weekly_min_sessions: 0,
        weekly_target_sessions: 0,
        weekly_max_sessions: 0,
        weekdays_allowed: Json(vec![]),
        minimum_full_rest_days_between_sessions: 0,
        earliest_workout_start: String::new(),
        latest_workout_finish: String::new(),
        preferred_workout_minutes: 0,
        minimum_workout_minutes: 0,
        prep_minutes: 0,
        commute_to_gym_minutes: 0,
        commute_home_minutes: 0,
        rest_seconds: 0,
        crowd_preference_weight: 0.0,
        gym_address: None,
        weight_unit: WeightUnit::Kg,
        session_reminders: Json(vec![]),
        ics_token: Some(crate::db::new_id().replace('-', "")),
        created_at: now,
        updated_at: now,
    };
    profile.write(&mut row);
    row.insert(db)?;
    Ok(profile)
}

/// Apply `changes` (a JSON object of profile fields) and validate the result as a whole.
pub fn update_profile(db: &Connection, changes: &Map<String, Value>) -> Result<Profile> {
    let mut merged = serde_json::to_value(get_profile(db)?)?;
    let object = merged.as_object_mut().expect("profile is an object");
    for (key, value) in changes {
        object.insert(key.clone(), value.clone());
    }
    let mut profile: Profile =
        serde_json::from_value(merged).map_err(|e| Error::domain("INVALID_PROFILE", e.to_string()))?;
    profile.timezone = profile.timezone.trim().to_string();
    profile.validate()?;
    let mut row = UserProfile::get(db, 1)?.expect("created by get_profile");
    profile.write(&mut row);
    row.updated_at = Ts::now();
    row.update(db)?;
    Ok(profile)
}

/// Local wall-clock times as "07:00:00" (input also takes "07:00").
pub mod local_time {
    use jiff::civil::Time;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn parse(text: &str) -> Result<Time, String> {
        let text = text.trim();
        let full = if text.len() == 5 { format!("{text}:00") } else { text.to_string() };
        full.parse::<Time>().map_err(|_| format!("Not a local time (HH:MM): {text}"))
    }

    pub fn format(time: Time) -> String {
        time.strftime("%H:%M:%S").to_string()
    }

    pub fn serialize<S: Serializer>(time: &Time, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&format(*time))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Time, D::Error> {
        parse(&String::deserialize(d)?).map_err(serde::de::Error::custom)
    }
}

/// Secret token for the read-only `/calendar/<token>.ics` feed, if initialized.
pub fn ics_token(db: &Connection) -> Result<Option<String>> {
    Ok(UserProfile::get(db, 1)?.and_then(|r| r.ics_token).filter(|t| !t.is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn update_profile_trims_valid_timezone_and_rejects_invalid() {
        let db = crate::db::test::db();
        let changes = json!({"timezone": " America/New_York "}).as_object().unwrap().clone();
        let updated = update_profile(&db, &changes).unwrap();
        assert_eq!(updated.timezone, "America/New_York");

        let bad = json!({"timezone": "UTC+2"}).as_object().unwrap().clone();
        let err = update_profile(&db, &bad).unwrap_err();
        assert_eq!(err.code(), "INVALID_TIMEZONE");
        assert!(err.to_string().contains("IANA"), "{err}");
    }
}
