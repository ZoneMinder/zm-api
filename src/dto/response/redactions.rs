//! Responses for redacted copies of recordings.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// A detection model a copy was made with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RedactionModel {
    /// The file's name.
    pub file: String,
    pub sha256: String,
}

/// A person or vehicle left visible in a copy.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct RedactionKept {
    pub number: u32,
    /// How much of them shows where the detector saw them, 0 to 1. It is low when
    /// others who must be hidden are in the way.
    pub shown: f64,
}

/// What was done to make a redacted copy. The job keeps it after the copy
/// itself is gone.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RedactionResult {
    /// What to tell whoever made the copy, before they hand it on.
    #[serde(default)]
    pub notice: String,
    pub bytes: u64,
    pub frames: u64,
    pub seconds: f64,
    /// Frames with something covered. Privacy zones are not counted.
    pub frames_covered_in_part: u64,
    /// Frames covered whole, because no detector could look at them.
    pub frames_covered_whole: u64,
    /// The people and vehicles left visible.
    #[serde(default)]
    pub kept: Vec<RedactionKept>,
    /// `plate` or `vehicle` when plates were asked for.
    pub plates_covered_by: Option<String>,
    /// Whether the windows of moving vehicles and the space above cycles were
    /// covered too.
    pub occupants_covered: bool,
    /// Whether the copy has sound.
    pub sound: bool,
    /// The monitor's privacy zones, all covered.
    #[serde(default)]
    pub privacy_zones: u32,
    /// By what they look for: `objects`, `faces`, `plates`.
    pub models: BTreeMap<String, RedactionModel>,
}

/// Someone or something in a preview picture.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RedactionBox {
    pub number: u32,
    /// Left, top, width and height, in percent of the picture.
    #[serde(rename = "box")]
    pub rect: [f64; 4],
}

/// A picture of a preview, with the numbers drawn on it.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RedactionFrame {
    /// The picture's name, for
    /// `GET /api/v3/events/{id}/redactions/{job_id}/frames/{name}`.
    #[serde(rename = "name", alias = "file")]
    pub name: String,
    /// Seconds from the start of the recording.
    pub seconds: f64,
    pub width: u32,
    pub height: u32,
    pub tracks: Vec<RedactionBox>,
}

/// A person or vehicle, from one unbroken sighting. The same person can have
/// more than one number: where they were out of sight or passed someone else, a
/// new one starts.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RedactionTrack {
    /// What `keep` takes.
    pub number: u32,
    /// `person`, `vehicle` or `cycle`.
    pub kind: String,
    pub from_seconds: f64,
    pub to_seconds: f64,
    /// The names of the pictures that show it.
    pub frames: Vec<String>,
}

/// `GET /api/v3/events/{id}/redactions/{job_id}/preview`
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RedactionPreviewResponse {
    pub seconds: f64,
    pub frames: Vec<RedactionFrame>,
    pub tracks: Vec<RedactionTrack>,
}
