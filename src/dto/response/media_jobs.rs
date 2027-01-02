//! Responses for the media job queue (#187).

use serde::Serialize;
use utoipa::ToSchema;

use crate::dto::response::redactions::RedactionResult;
use crate::dto::wrappers::DateTimeWrapper;
use crate::entity::media_jobs::Model;

/// How far a running job is. Only redactions report it. In a list of jobs, only
/// those that run on the server that was asked.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct MediaJobProgress {
    /// `prepare`, `scan`, `preview`, `mask`, `write` or `verify`.
    pub stage: String,
    /// Of the whole job, from 0 to 1.
    pub done: f64,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct MediaJobResponse {
    pub id: u32,
    /// `video`, `redact_preview` or `redact`.
    pub kind: String,
    pub event_id: u64,
    pub monitor_id: u32,
    /// The parameters the job was queued with. For a redaction,
    /// `requested_by` is the name of the user who asked.
    #[schema(value_type = Object)]
    pub params: serde_json::Value,
    /// `queued`, `running`, `done`, `failed` or `cancelled`.
    pub status: String,
    /// For a video, the file name in the event's directory. For a redaction,
    /// the name of its result.
    pub output: Option<String>,
    pub error: Option<String>,
    pub progress: Option<MediaJobProgress>,
    /// For a finished redacted copy, what was covered and with which model.
    pub result: Option<RedactionResult>,
    /// When the files of a finished redaction are deleted, or with its event if that
    /// is sooner. This record stays.
    pub expires_at: Option<DateTimeWrapper>,
    pub created_by: Option<u32>,
    pub created_at: DateTimeWrapper,
    pub started_at: Option<DateTimeWrapper>,
    pub finished_at: Option<DateTimeWrapper>,
}

fn utc(t: sea_orm::prelude::DateTime) -> DateTimeWrapper {
    DateTimeWrapper(crate::util::time::utc_instant(t))
}

impl From<&Model> for MediaJobResponse {
    fn from(m: &Model) -> Self {
        let mut params = serde_json::from_str(&m.params).unwrap_or(serde_json::Value::Null);
        if let Some(params) = params.as_object_mut() {
            params.remove(crate::service::media_job_store::SERVER);
        }
        let result = if m.kind == crate::service::redact::KIND_COPY {
            params
                .as_object_mut()
                .and_then(|p| p.remove("result"))
                .and_then(|r| serde_json::from_value(r).ok())
        } else {
            None
        };
        Self {
            id: m.id,
            kind: m.kind.clone(),
            event_id: m.event_id,
            monitor_id: m.monitor_id,
            params,
            status: m.status.clone(),
            output: m.output.clone(),
            error: m.error.clone(),
            progress: None,
            result,
            expires_at: None,
            created_by: m.created_by,
            created_at: utc(m.created_at),
            started_at: m.started_at.map(utc),
            finished_at: m.finished_at.map(utc),
        }
    }
}

/// A video file in an event's directory.
#[derive(Debug, Serialize, ToSchema)]
pub struct EventVideoResponse {
    pub name: String,
    pub size_bytes: u64,
    /// The file's extension.
    pub format: String,
    /// The event's own recording (`DefaultVideo`); it can't be deleted here.
    pub recorded: bool,
    /// From a generated file's name (zmvideo.pl's `-r`, `-R`, `-s` and `-S`
    /// parts), when present.
    pub rate: Option<f64>,
    pub fps: Option<f64>,
    pub scale: Option<f64>,
    pub size: Option<String>,
}
