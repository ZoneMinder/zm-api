//! Requests for redacted copies of recordings.

use garde::Validate;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// What a redacted copy covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum Cover {
    /// Whole people.
    People,
    /// The heads of all people, and any other face found.
    Faces,
    /// Plates, or the whole vehicle where no plate finder is set up.
    Plates,
    /// Whole vehicles, bicycles and motorcycles.
    Vehicles,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum CoverStyle {
    /// Black. It can't be undone.
    #[default]
    Solid,
    /// Large blocks of one colour.
    Pixelate,
}

fn yes() -> bool {
    true
}

/// `POST /api/v3/events/{id}/redactions`
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, Validate)]
#[serde(deny_unknown_fields)]
pub struct RedactionRequest {
    /// What to cover, at least one. The monitor's privacy zones are always
    /// covered.
    #[garde(length(min = 1, max = 4))]
    pub cover: Vec<Cover>,
    /// The numbers of the people and vehicles to leave visible, from the
    /// preview in `preview_job_id`.
    #[garde(length(max = 200))]
    #[serde(default)]
    pub keep: Vec<u32>,
    /// A finished preview of this event. Needed with `keep`. Without `keep` it
    /// saves looking at the recording again.
    #[garde(skip)]
    pub preview_job_id: Option<u32>,
    #[garde(skip)]
    #[serde(default)]
    pub style: CoverStyle,
    /// Keep the sound.
    #[garde(skip)]
    #[serde(default)]
    pub sound: bool,
    /// With `people` or `faces`, also cover the windows of moving vehicles and
    /// the space above a cycle, where a person is seldom detected.
    #[garde(skip)]
    #[serde(default = "yes")]
    pub occupants: bool,
}
