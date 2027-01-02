//! HTTP handlers for a monitor's zm-next detector settings, and for the plugins
//! and models the installed zm-next offers.
//!
//! Reading needs view access to the monitor. Changing needs **unrestricted**
//! monitor access, as replacing its pipeline does.

use axum::extract::{Path, State};
use axum::Json;
use serde_json::Value;
use tracing::info;

use crate::dto::response::monitor_detection::{
    DetectionSettings, MonitorDetectionResponse, ZmNextModelsResponse, ZmNextPluginsResponse,
};
use crate::error::{AppError, AppResponseError, AppResult};
use crate::server::state::AppState;
use crate::service::monitor_acl::MonitorScope;
use crate::service::monitor_detection as service;

fn unrestricted(scope: &MonitorScope) -> AppResult<()> {
    if scope.is_restricted() {
        return Err(AppError::PermissionDeniedError(
            "changing a monitor's detection requires unrestricted monitor access".to_string(),
        ));
    }
    Ok(())
}

#[utoipa::path(
    get,
    path = "/api/v3/monitors/{id}/detection",
    description = "The settings of the monitor's zm-next object detector. Answers for a monitor \
        on zmc too, with `in_use` false, so that it can be set up before it is switched.",
    params(("id" = u32, Path, description = "Monitor identifier")),
    responses(
        (status = 200, description = "The detector's settings", body = MonitorDetectionResponse),
        (status = 401, description = "Unauthorized", body = AppResponseError),
        (status = 404, description = "Monitor not found", body = AppResponseError),
        (status = 500, description = "Internal server error", body = AppResponseError)
    ),
    security(("jwt" = [])),
    tag = "Monitors"
)]
pub async fn get_monitor_detection(
    State(state): State<AppState>,
    Path(id): Path<u32>,
    scope: MonitorScope,
) -> AppResult<Json<MonitorDetectionResponse>> {
    Ok(Json(service::get(&state, id, &scope).await?))
}

#[utoipa::path(
    put,
    path = "/api/v3/monitors/{id}/detection",
    description = "Replace the settings the monitor's detector has of its own. A setting left out \
        follows the server's configuration and the monitor's analysis FPS limit again. A running \
        worker gets the change at once; if it refuses, the old settings stay.",
    params(("id" = u32, Path, description = "Monitor identifier")),
    request_body(content = DetectionSettings, description = "The settings object itself, such as `{\"conf_threshold\": 0.5}`", content_type = "application/json"),
    responses(
        (status = 200, description = "Settings replaced", body = MonitorDetectionResponse),
        (status = 400, description = "A setting can't be used. `details` has a `[path, message]` pair for each, with the path relative to the settings, such as `motion.min_cells`", body = AppResponseError),
        (status = 401, description = "Unauthorized", body = AppResponseError),
        (status = 403, description = "Caller's monitor access is restricted", body = AppResponseError),
        (status = 404, description = "Monitor not found", body = AppResponseError),
        (status = 500, description = "Internal server error", body = AppResponseError),
        (status = 503, description = "zm-next is not available on this server, or too old to check settings", body = AppResponseError)
    ),
    security(("jwt" = [])),
    tag = "Monitors"
)]
pub async fn put_monitor_detection(
    State(state): State<AppState>,
    Path(id): Path<u32>,
    scope: MonitorScope,
    Json(settings): Json<Value>,
) -> AppResult<Json<MonitorDetectionResponse>> {
    unrestricted(&scope)?;
    info!("Replacing detection settings of monitor {id}.");
    Ok(Json(service::replace(&state, id, settings, &scope).await?))
}

#[utoipa::path(
    delete,
    path = "/api/v3/monitors/{id}/detection",
    description = "Remove the settings the monitor's detector has of its own.",
    params(("id" = u32, Path, description = "Monitor identifier")),
    responses(
        (status = 200, description = "Settings removed; what the detector has now", body = MonitorDetectionResponse),
        (status = 401, description = "Unauthorized", body = AppResponseError),
        (status = 403, description = "Caller's monitor access is restricted", body = AppResponseError),
        (status = 404, description = "Monitor not found", body = AppResponseError),
        (status = 500, description = "Internal server error", body = AppResponseError)
    ),
    security(("jwt" = [])),
    tag = "Monitors"
)]
pub async fn delete_monitor_detection(
    State(state): State<AppState>,
    Path(id): Path<u32>,
    scope: MonitorScope,
) -> AppResult<Json<MonitorDetectionResponse>> {
    unrestricted(&scope)?;
    info!("Removing detection settings of monitor {id}.");
    Ok(Json(service::delete(&state, id, &scope).await?))
}

#[utoipa::path(
    get,
    path = "/api/v3/zmnext/plugins",
    description = "The plugins a monitor's pipeline can be built from, with the schemas of their \
        settings. Left out are the ones zm-api adds itself: capture, recording and zones.",
    responses(
        (status = 200, description = "The installed plugins", body = ZmNextPluginsResponse),
        (status = 401, description = "Unauthorized", body = AppResponseError),
        (status = 403, description = "Forbidden", body = AppResponseError),
        (status = 503, description = "zm-next is not available on this server", body = AppResponseError)
    ),
    security(("jwt" = [])),
    tag = "Monitors"
)]
pub async fn list_zmnext_plugins(
    State(state): State<AppState>,
) -> AppResult<Json<ZmNextPluginsResponse>> {
    Ok(Json(service::plugins(&state).await?))
}

#[utoipa::path(
    get,
    path = "/api/v3/zmnext/models",
    description = "The models a zm-next detector on this server can use: the enabled ones in the \
        registry whose file is in the models directory, the detectors zm-next's download script put \
        there, and the server's default. `no_model` says how to get one when there is none.",
    responses(
        (status = 200, description = "The models, by name", body = ZmNextModelsResponse),
        (status = 401, description = "Unauthorized", body = AppResponseError),
        (status = 403, description = "Forbidden", body = AppResponseError),
        (status = 503, description = "zm-next is not available on this server", body = AppResponseError)
    ),
    security(("jwt" = [])),
    tag = "Monitors"
)]
pub async fn list_zmnext_models(
    State(state): State<AppState>,
) -> AppResult<Json<ZmNextModelsResponse>> {
    Ok(Json(service::available_models(&state).await?))
}
