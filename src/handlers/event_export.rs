//! `POST /api/v3/events/export` (#30).

use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderValue};
use axum::response::{IntoResponse, Response};
use axum::Json;
use garde::Validate;

use crate::dto::request::event_export::EventExportRequest;
use crate::error::{AppError, AppResponseError, AppResult};
use crate::server::state::AppState;
use crate::service::event_export as svc;
use crate::service::monitor_acl::MonitorScope;
use crate::util::claim::UserClaims;
use crate::util::slots::UserSlots;
use crate::util::stall::StallGuard;

/// Export events as a zip
///
/// Streams a zip, built as it goes, with a `{event_id}/` folder per event
/// holding the parts asked for: `details` (`event.json`), `frames`
/// (`frames.json`), `images`, `video` and `misc` (the event directory's other
/// files). Every id is checked first: one that doesn't exist or isn't
/// visible to the caller is a 404 and nothing is sent.
/// The most exports written at once. One reads up to 500 events' recordings
/// off the disks the cameras are recording to, and it takes only View access
/// to start one, so without a limit a viewer could start enough to stall
/// recording.
const MAX_CONCURRENT_EXPORTS: usize = 4;

/// Of those, how many one user may have.
const MAX_EXPORTS_PER_USER: usize = 2;

/// How long a client may stop reading before its export is given up.
const EXPORT_STALL: std::time::Duration = std::time::Duration::from_secs(60);

static EXPORT_SLOTS: once_cell::sync::Lazy<std::sync::Arc<UserSlots>> =
    once_cell::sync::Lazy::new(Default::default);

#[utoipa::path(
    post,
    path = "/api/v3/events/export",
    operation_id = "exportEvents",
    request_body = EventExportRequest,
    responses(
        (status = 200, description = "The zip", content_type = "application/zip", body = Vec<u8>),
        (status = 400, description = "No ids, or more than 500", body = AppResponseError),
        (status = 404, description = "An event doesn't exist or isn't visible", body = AppResponseError)
    ),
    tag = "Events",
    security(("jwt" = []))
)]
pub async fn export_events(
    State(state): State<AppState>,
    scope: MonitorScope,
    claims: UserClaims,
    Json(req): Json<EventExportRequest>,
) -> AppResult<Response> {
    req.validate().map_err(AppError::InvalidInputError)?;
    // Taken before any work, held until the archive is written.
    let slot = EXPORT_SLOTS
        .try_acquire(MAX_CONCURRENT_EXPORTS, claims.uid, MAX_EXPORTS_PER_USER)
        .ok_or_else(|| {
            AppError::ServiceUnavailableError(format!(
                "{MAX_CONCURRENT_EXPORTS} exports, or {MAX_EXPORTS_PER_USER} of yours, are \
                 already running; try again when one finishes"
            ))
        })?;
    crate::service::audit_log::note("event_ids", req.ids.clone());
    let exports = svc::prepare(&state, &scope, &req.ids).await?;
    let (writer, reader) = tokio::io::duplex(64 * 1024);
    let writer = StallGuard::new(writer, EXPORT_STALL);
    let (state_for_write, parts) = (state.clone(), req.parts());
    tokio::spawn(async move {
        let _slot = slot;
        svc::write(state_for_write, exports, parts, writer).await;
    });

    let name = format!(
        "attachment; filename=\"zm-events-{}.zip\"",
        crate::util::time::local_now().strftime("%Y%m%d-%H%M%S")
    );
    let mut res = Body::from_stream(tokio_util::io::ReaderStream::new(reader)).into_response();
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/zip"),
    );
    if let Ok(v) = HeaderValue::from_str(&name) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(res)
}
