//! Redacted copies of recordings: people, faces, plates or vehicles covered.

use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use garde::Validate;

use crate::dto::request::redactions::RedactionRequest;
use crate::dto::response::media_jobs::MediaJobResponse;
use crate::dto::response::redactions::RedactionPreviewResponse;
use crate::error::{AppError, AppResponseError, AppResult};
use crate::handlers::events_playback::serve_file_with_range;
use crate::server::state::AppState;
use crate::service::monitor_acl::MonitorScope;
use crate::service::redact as svc;
use crate::util::claim::UserClaims;

/// Preview an event for redaction
///
/// Queues a job that looks at the whole recording and numbers the people and
/// vehicles in it. Poll `GET /api/v3/events/{id}/redactions/{job_id}`. When it is
/// `done`, `GET /api/v3/events/{id}/redactions/{job_id}/preview` lists them.
/// Its files are deleted after a day, and with the event.
#[utoipa::path(
    post,
    path = "/api/v3/events/{id}/redactions/preview",
    operation_id = "previewEventRedaction",
    params(("id" = u64, Path, description = "Event ID")),
    responses(
        (status = 202, description = "Queued", body = MediaJobResponse),
        (status = 404, description = "Event not found", body = AppResponseError),
        (status = 409, description = "Still being recorded, a privacy zone can't be placed on this recording, or you have too many jobs waiting", body = AppResponseError),
        (status = 503, description = "zm-next isn't installed on this server", body = AppResponseError)
    ),
    tag = "Events",
    security(("jwt" = []))
)]
pub async fn create_preview(
    State(state): State<AppState>,
    Extension(claims): Extension<UserClaims>,
    scope: MonitorScope,
    Path(id): Path<u64>,
) -> AppResult<(StatusCode, Json<MediaJobResponse>)> {
    let job = svc::enqueue_preview(&state, &scope, &claims, id).await?;
    Ok((StatusCode::ACCEPTED, Json(job)))
}

/// Make a redacted copy of an event
///
/// Queues a job that makes a new video with the chosen things covered. The
/// recording is not changed. When it is `done`, `result` says what was covered,
/// and `GET /api/v3/events/{id}/redactions/{job_id}/video` has the copy until
/// `expires_at`, or until the event is deleted. A person must watch it from start to end before it leaves the
/// building: the detector can miss someone. If anything goes wrong the job
/// fails and there is no copy.
#[utoipa::path(
    post,
    path = "/api/v3/events/{id}/redactions",
    operation_id = "createEventRedaction",
    params(("id" = u64, Path, description = "Event ID")),
    request_body = RedactionRequest,
    responses(
        (status = 202, description = "Queued", body = MediaJobResponse),
        (status = 400, description = "Nothing to cover, or a number the preview doesn't have", body = AppResponseError),
        (status = 404, description = "Event or preview not found, or the preview has expired", body = AppResponseError),
        (status = 409, description = "Still being recorded, a privacy zone can't be placed on this recording, the preview isn't done, or you have too many jobs waiting", body = AppResponseError),
        (status = 503, description = "zm-next isn't installed on this server", body = AppResponseError)
    ),
    tag = "Events",
    security(("jwt" = []))
)]
pub async fn create_redaction(
    State(state): State<AppState>,
    Extension(claims): Extension<UserClaims>,
    scope: MonitorScope,
    Path(id): Path<u64>,
    Json(req): Json<RedactionRequest>,
) -> AppResult<(StatusCode, Json<MediaJobResponse>)> {
    req.validate().map_err(AppError::InvalidInputError)?;
    let job = svc::enqueue_copy(&state, &scope, &claims, id, req).await?;
    Ok((StatusCode::ACCEPTED, Json(job)))
}

/// Get a redaction job
///
/// As `GET /api/v3/jobs/{id}`, from the server that runs it, so `progress` is
/// there on a multi-server install too.
#[utoipa::path(
    get,
    path = "/api/v3/events/{id}/redactions/{job_id}",
    operation_id = "getEventRedaction",
    params(
        ("id" = u64, Path, description = "Event ID"),
        ("job_id" = u32, Path, description = "Job ID")
    ),
    responses(
        (status = 200, description = "Job", body = MediaJobResponse),
        (status = 404, description = "Not found", body = AppResponseError)
    ),
    tag = "Events",
    security(("jwt" = []))
)]
pub async fn get_redaction(
    State(state): State<AppState>,
    scope: MonitorScope,
    Path((id, job_id)): Path<(u64, u32)>,
) -> AppResult<Json<MediaJobResponse>> {
    Ok(Json(svc::job(&state, &scope, id, job_id).await?))
}

/// Cancel or delete a redaction
///
/// Stops a waiting or running job. Deletes a finished one, its files and its
/// record. For the user who asked for it, and for those who may edit the event.
#[utoipa::path(
    delete,
    path = "/api/v3/events/{id}/redactions/{job_id}",
    operation_id = "deleteEventRedaction",
    params(
        ("id" = u64, Path, description = "Event ID"),
        ("job_id" = u32, Path, description = "Job ID")
    ),
    responses(
        (status = 204, description = "Cancelled or deleted"),
        (status = 403, description = "Someone else asked for it", body = AppResponseError),
        (status = 404, description = "Not found", body = AppResponseError)
    ),
    tag = "Events",
    security(("jwt" = []))
)]
pub async fn delete_redaction(
    State(state): State<AppState>,
    Extension(claims): Extension<UserClaims>,
    scope: MonitorScope,
    Path((id, job_id)): Path<(u64, u32)>,
) -> AppResult<StatusCode> {
    svc::delete(&state, &scope, &claims, id, job_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Who and what a preview found
///
/// `tracks` are the numbered people and vehicles, `frames` the pictures that
/// show them.
#[utoipa::path(
    get,
    path = "/api/v3/events/{id}/redactions/{job_id}/preview",
    operation_id = "getEventRedactionPreview",
    params(
        ("id" = u64, Path, description = "Event ID"),
        ("job_id" = u32, Path, description = "Job ID of the preview")
    ),
    responses(
        (status = 200, description = "Preview", body = RedactionPreviewResponse),
        (status = 404, description = "Not found, or it has expired", body = AppResponseError),
        (status = 409, description = "The job isn't done", body = AppResponseError)
    ),
    tag = "Events",
    security(("jwt" = []))
)]
pub async fn get_preview(
    State(state): State<AppState>,
    scope: MonitorScope,
    Path((id, job_id)): Path<(u64, u32)>,
) -> AppResult<Json<RedactionPreviewResponse>> {
    Ok(Json(svc::preview(&state, &scope, id, job_id).await?))
}

/// One of a preview's pictures
#[utoipa::path(
    get,
    path = "/api/v3/events/{id}/redactions/{job_id}/frames/{name}",
    operation_id = "getEventRedactionFrame",
    params(
        ("id" = u64, Path, description = "Event ID"),
        ("job_id" = u32, Path, description = "Job ID of the preview"),
        ("name" = String, Path, description = "The picture's name, from the preview")
    ),
    responses(
        (status = 200, description = "The picture", content_type = "image/jpeg", body = Vec<u8>),
        (status = 404, description = "Not found, or it has expired", body = AppResponseError),
        (status = 409, description = "The job isn't done", body = AppResponseError)
    ),
    tag = "Events",
    security(("jwt" = []))
)]
pub async fn get_frame(
    State(state): State<AppState>,
    scope: MonitorScope,
    Path((id, job_id, name)): Path<(u64, u32, String)>,
) -> AppResult<Response> {
    let path = svc::frame(&state, &scope, id, job_id, &name).await?;
    let picture = tokio::fs::read(path).await?;
    Ok(([(header::CONTENT_TYPE, "image/jpeg")], picture).into_response())
}

/// Download a redacted copy
///
/// Takes byte ranges, so a page can play it for the person who checks it.
#[utoipa::path(
    get,
    path = "/api/v3/events/{id}/redactions/{job_id}/video",
    operation_id = "downloadEventRedaction",
    params(
        ("id" = u64, Path, description = "Event ID"),
        ("job_id" = u32, Path, description = "Job ID of the copy")
    ),
    responses(
        (status = 200, description = "The copy", content_type = "video/mp4", body = Vec<u8>),
        (status = 206, description = "A part of it", content_type = "video/mp4", body = Vec<u8>),
        (status = 404, description = "Not found, or it has expired", body = AppResponseError),
        (status = 409, description = "The job isn't done", body = AppResponseError)
    ),
    tag = "Events",
    security(("jwt" = []))
)]
pub async fn download_redaction(
    State(state): State<AppState>,
    scope: MonitorScope,
    Path((id, job_id)): Path<(u64, u32)>,
    headers: HeaderMap,
) -> AppResult<Response> {
    let (path, name) = svc::copy(&state, &scope, id, job_id).await?;
    let mut res = serve_file_with_range(&path, &headers).await?;
    if res.status().is_success() {
        let h = res.headers_mut();
        if name.ends_with(".mkv") {
            h.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("video/x-matroska"),
            );
        }
        if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{name}\"")) {
            h.insert(header::CONTENT_DISPOSITION, v);
        }
    }
    Ok(res)
}
