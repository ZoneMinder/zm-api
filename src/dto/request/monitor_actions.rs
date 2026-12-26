//! Requests for ZoneMinder 1.39.30's MonitorActions (#179).

use garde::Validate;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// When an action fires. zmc fires the event and alarm triggers; a client
/// runs `Manual` with `POST /monitors/{id}/actions/{action_id}/run`; cron runs
/// `Schedule` at `schedule` (ZoneMinder 1.39.42), from the web user's crontab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub enum TriggerOn {
    EventStart,
    EventEnd,
    Alarm,
    AlarmEnd,
    Manual,
    Schedule,
}

impl TriggerOn {
    pub const ALL: [Self; 6] = [
        Self::EventStart,
        Self::EventEnd,
        Self::Alarm,
        Self::AlarmEnd,
        Self::Manual,
        Self::Schedule,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::EventStart => "EventStart",
            Self::EventEnd => "EventEnd",
            Self::Alarm => "Alarm",
            Self::AlarmEnd => "AlarmEnd",
            Self::Manual => "Manual",
            Self::Schedule => "Schedule",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.as_str() == s)
    }
}

/// What the action does to the target monitor's device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub enum ActionType {
    LightOn,
    LightOff,
    IndicatorLightOn,
    IndicatorLightOff,
    AudioPlay,
    AudioStop,
}

impl ActionType {
    pub const ALL: [Self; 6] = [
        Self::LightOn,
        Self::LightOff,
        Self::IndicatorLightOn,
        Self::IndicatorLightOff,
        Self::AudioPlay,
        Self::AudioStop,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::LightOn => "LightOn",
            Self::LightOff => "LightOff",
            Self::IndicatorLightOn => "IndicatorLightOn",
            Self::IndicatorLightOff => "IndicatorLightOff",
            Self::AudioPlay => "AudioPlay",
            Self::AudioStop => "AudioStop",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.as_str() == s)
    }
}

/// A time of day a scheduled action runs at, on every day or on some days of
/// the week. In the server's time zone, as cron reads it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema, Validate)]
pub struct ActionTime {
    #[garde(range(max = 23))]
    #[schema(maximum = 23)]
    pub hour: u8,
    #[garde(range(max = 59))]
    #[schema(maximum = 59)]
    pub minute: u8,
    /// 0 is Sunday and 6 Saturday. Empty or left out: every day.
    #[serde(default)]
    #[garde(length(max = 7), inner(range(max = 6)))]
    pub days_of_week: Vec<u8>,
}

impl ActionTime {
    /// The cron spec for it.
    pub fn to_cron(&self) -> String {
        let days: std::collections::BTreeSet<u8> = self.days_of_week.iter().copied().collect();
        let days = if days.is_empty() {
            "*".to_string()
        } else {
            let days: Vec<String> = days.iter().map(u8::to_string).collect();
            days.join(",")
        };
        format!("{} {} * * {days}", self.minute, self.hour)
    }
}

#[derive(Debug, Serialize, Deserialize, ToSchema, Validate)]
pub struct CreateMonitorActionRequest {
    /// Defaults to `EventStart`, as in ZoneMinder.
    #[garde(skip)]
    pub trigger_on: Option<TriggerOn>,
    /// Five-field cron spec (`30 22 * * *`). When `trigger_on` is `Schedule`,
    /// give this or `at`; ignored otherwise. Standard fields with `*`, lists,
    /// ranges and steps; no names.
    #[garde(inner(length(max = 64)))]
    pub schedule: Option<String>,
    /// The time to run at, in place of a `schedule`.
    #[garde(dive)]
    pub at: Option<ActionTime>,
    #[garde(skip)]
    pub action_type: ActionType,
    /// The monitor whose device is driven; often not this one.
    #[garde(skip)]
    pub target_monitor_id: u32,
    /// The sound to play, for `AudioPlay`; within the target control's
    /// `min_audio_file..=max_audio_file`.
    #[garde(skip)]
    pub audio_file: Option<u32>,
    #[garde(inner(length(chars, max = 64)))]
    pub label: Option<String>,
    /// Defaults to true.
    #[garde(skip)]
    pub enabled: Option<bool>,
    #[garde(skip)]
    pub sequence: Option<u16>,
}

#[derive(Debug, Default, Serialize, Deserialize, ToSchema, Validate)]
pub struct UpdateMonitorActionRequest {
    #[garde(skip)]
    pub trigger_on: Option<TriggerOn>,
    /// See [`CreateMonitorActionRequest::schedule`]; this or `at` is required
    /// when the action is, or becomes, `Schedule` and has none yet.
    #[garde(inner(length(max = 64)))]
    pub schedule: Option<String>,
    /// The time to run at, in place of a `schedule`.
    #[garde(dive)]
    pub at: Option<ActionTime>,
    #[garde(skip)]
    pub action_type: Option<ActionType>,
    #[garde(skip)]
    pub target_monitor_id: Option<u32>,
    /// `null` clears it; omit to leave it unchanged.
    #[serde(default, deserialize_with = "crate::dto::serde_helpers::double_option")]
    #[schema(value_type = Option<u32>)]
    #[garde(skip)]
    pub audio_file: Option<Option<u32>>,
    #[garde(inner(length(chars, max = 64)))]
    pub label: Option<String>,
    #[garde(skip)]
    pub enabled: Option<bool>,
    #[garde(skip)]
    pub sequence: Option<u16>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_of_day_becomes_a_cron_spec() {
        let at = |hour, minute, days: &[u8]| ActionTime {
            hour,
            minute,
            days_of_week: days.to_vec(),
        };
        assert_eq!(at(22, 30, &[]).to_cron(), "30 22 * * *");
        assert_eq!(at(0, 5, &[5, 1, 5]).to_cron(), "5 0 * * 1,5");
        assert!(at(23, 59, &[0, 6]).validate().is_ok());
        for bad in [at(24, 0, &[]), at(0, 60, &[]), at(0, 0, &[7])] {
            assert!(bad.validate().is_err(), "{bad:?}");
        }
    }
}
