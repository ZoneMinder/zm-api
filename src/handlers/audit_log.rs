use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::Json;
use garde::Validate;

use crate::dto::request::audit_log::{AuditFilter, AuditQueryParams};
use crate::dto::response::audit_log::PaginatedAuditResponse;
use crate::error::{AppError, AppResponseError, AppResult};
use crate::server::state::AppState;
use crate::service::audit_log::query;

/// List audit entries: who did what, newest first.
///
/// For administrators (System Edit). There is no endpoint to change or remove
/// an entry; they go when they are older than `audit_log.retention_days`.
///
/// Filters add up. `action` takes a whole action (`monitor.update`) or the
/// part before the dot for all of that kind (`monitor`).
#[utoipa::path(
    get,
    path = "/api/v3/audit",
    operation_id = "listAuditEntries",
    tag = "Audit log",
    params(
        ("page" = Option<u64>, Query, description = "Page number (1-indexed)", example = 1),
        ("page_size" = Option<u64>, Query, description = "Number of items per page (default 50, max 1000)", example = 50),
        ("sort" = Option<String>, Query, description = "desc (default, newest first) or asc", example = "desc"),
        ("user_id" = Option<u32>, Query, description = "Only what this user did", example = 3),
        ("user" = Option<String>, Query, description = "Only what was done under this exact user or service name", example = "sam"),
        ("action" = Option<String>, Query, description = "An action (monitor.update), or the part before the dot for all of that kind (monitor, ptz, auth)", example = "monitor.update"),
        ("object_kind" = Option<String>, Query, description = "Only entries about this kind of object", example = "monitor"),
        ("object_id" = Option<String>, Query, description = "Only entries about this object; use with object_kind", example = "4"),
        ("result" = Option<String>, Query, description = "success|partial|denied|failed|unknown", example = "denied"),
        ("client_ip" = Option<String>, Query, description = "Only what came from this address", example = "192.168.1.50"),
        ("server_id" = Option<u32>, Query, description = "Only what this server did"),
        ("start_time" = Option<String>, Query, description = "Only entries at or after this time (RFC 3339)", example = "2026-12-01T00:00:00Z"),
        ("end_time" = Option<String>, Query, description = "Only entries at or before this time (RFC 3339)", example = "2026-12-31T23:59:59Z")
    ),
    responses(
        (status = 200, description = "A page of audit entries", body = PaginatedAuditResponse),
        (status = 400, description = "Bad filter", body = AppResponseError),
        (status = 401, description = "Unauthorized", body = AppResponseError),
        (status = 403, description = "Not an administrator (System Edit required)", body = AppResponseError),
        (status = 500, description = "Internal server error", body = AppResponseError)
    ),
    security(("jwt" = []))
)]
pub async fn list_audit_entries(
    State(state): State<AppState>,
    Query(params): Query<AuditQueryParams>,
    Query(filter): Query<AuditFilter>,
) -> AppResult<Json<PaginatedAuditResponse>> {
    params.validate().map_err(AppError::InvalidInputError)?;
    filter.validate().map_err(AppError::InvalidInputError)?;
    Ok(Json(query::list(&state, &params, &filter).await?))
}

/// Download audit entries as a CSV file, newest first.
///
/// Takes the same filters as the list and returns every match, not a page.
/// `changes` and `details` are JSON in their cells. A cell that a spreadsheet
/// would run as a formula has a `'` in front. The export is itself an entry.
#[utoipa::path(
    get,
    path = "/api/v3/audit/export",
    operation_id = "exportAuditEntries",
    tag = "Audit log",
    params(
        ("user_id" = Option<u32>, Query, description = "Only what this user did", example = 3),
        ("user" = Option<String>, Query, description = "Only what was done under this exact user or service name", example = "sam"),
        ("action" = Option<String>, Query, description = "An action (monitor.update), or the part before the dot for all of that kind (monitor, ptz, auth)", example = "monitor.update"),
        ("object_kind" = Option<String>, Query, description = "Only entries about this kind of object", example = "monitor"),
        ("object_id" = Option<String>, Query, description = "Only entries about this object; use with object_kind", example = "4"),
        ("result" = Option<String>, Query, description = "success|partial|denied|failed|unknown", example = "denied"),
        ("client_ip" = Option<String>, Query, description = "Only what came from this address", example = "192.168.1.50"),
        ("server_id" = Option<u32>, Query, description = "Only what this server did"),
        ("start_time" = Option<String>, Query, description = "Only entries at or after this time (RFC 3339)", example = "2026-12-01T00:00:00Z"),
        ("end_time" = Option<String>, Query, description = "Only entries at or before this time (RFC 3339)", example = "2026-12-31T23:59:59Z")
    ),
    responses(
        (status = 200, description = "The entries, one a line", body = String, content_type = "text/csv"),
        (status = 400, description = "Bad filter", body = AppResponseError),
        (status = 401, description = "Unauthorized", body = AppResponseError),
        (status = 403, description = "Not an administrator (System Edit required)", body = AppResponseError)
    ),
    security(("jwt" = []))
)]
pub async fn export_audit_entries(
    State(state): State<AppState>,
    Query(filter): Query<AuditFilter>,
) -> AppResult<Response> {
    filter.validate().map_err(AppError::InvalidInputError)?;
    let entries = query::csv(&state, &filter).await?;
    let today = crate::util::time::utc_now().date();
    Ok((
        [
            (header::CONTENT_TYPE, "text/csv; charset=utf-8".to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"audit-{today}.csv\""),
            ),
        ],
        Body::from_stream(entries),
    )
        .into_response())
}
