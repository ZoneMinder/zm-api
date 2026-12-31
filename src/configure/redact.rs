//! Configuration for redacted copies of recordings (`[redact]`).
//!
//! zm-next's `zm-redact`, from beside the worker, does the work. The section
//! says which models it uses, how hard it may work and how long the result is
//! kept.

use serde::Deserialize;
use std::path::PathBuf;

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct RedactConfig {
    /// Where previews and copies are kept, never beside the recording. Unset:
    /// `redacted` in zm-api's state directory.
    pub dir: PathBuf,
    /// Days a finished copy is kept. A preview is kept for a day, or for this
    /// long if that is less.
    pub keep_days: u32,
    /// The model that finds people and vehicles. Unset: the worker's
    /// (`[zmnext.pipeline].model_path`). Nobody waits for this live, so a larger
    /// one that misses fewer people is worth its time.
    pub model_path: Option<PathBuf>,
    /// Processor threads for detection and decoding.
    pub threads: u32,
    /// Look at the picture in `tiles` by `tiles` parts as well as whole. Unset:
    /// 2 for a large picture, else 1. 1 is five times as fast and misses more
    /// small people.
    pub tiles: Option<u32>,
    /// Minutes a job may run before it is stopped. Unset: 15, and 20 times the
    /// length of the recording, but 12 hours at most.
    pub max_minutes: Option<u32>,
    /// Settings for zm-next's `recognize_face`, to look for faces as well. A
    /// person's head is covered without it.
    pub face: Option<serde_json::Value>,
    /// Settings for zm-next's `lpr`, to cover plates. Without it the whole
    /// vehicle is covered.
    pub plate: Option<serde_json::Value>,
}

impl Default for RedactConfig {
    fn default() -> Self {
        Self {
            dir: crate::service::media_job_store::state_dir().join("redacted"),
            keep_days: 7,
            model_path: None,
            threads: 4,
            tiles: None,
            max_minutes: None,
            face: None,
            plate: None,
        }
    }
}
