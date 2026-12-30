//! HTTP handlers for a monitor's zm-next processing graph (the "free graph").
//!
//! `GET` returns the stored graph, or the one made from the monitor's settings
//! (monitor view access required). `PUT`/`DELETE`
//! replace/remove it and require **unrestricted** monitor access (reconfiguring
//! a monitor's AI pipeline is admin-equivalent, mirroring `create_monitor`).

use axum::extract::{Path, State};
use axum::Json;
use serde_json::Value;
use tracing::{info, warn};

use crate::dto::response::monitor_pipeline::MonitorPipelineResponse;
use crate::error::{AppError, AppResponseError, AppResult};
use crate::server::state::AppState;
use crate::service;
use crate::service::monitor_acl::MonitorScope;

#[utoipa::path(
    get,
    path = "/api/v3/monitors/{id}/pipeline",
    params(("id" = u32, Path, description = "Monitor identifier")),
    responses(
        (status = 200, description = "The monitor's processing graph. `stored` is false when it has none stored and this is the one made from its settings", body = MonitorPipelineResponse),
        (status = 401, description = "Unauthorized", body = AppResponseError),
        (status = 404, description = "Monitor not found", body = AppResponseError),
        (status = 500, description = "Internal server error", body = AppResponseError)
    ),
    security(("jwt" = [])),
    tag = "Monitors"
)]
pub async fn get_monitor_pipeline(
    State(state): State<AppState>,
    Path(id): Path<u32>,
    scope: MonitorScope,
) -> AppResult<Json<MonitorPipelineResponse>> {
    tracing::debug!("Viewing zm-next pipeline graph for monitor {id}.");
    Ok(Json(
        service::monitor_pipeline::get(&state, id, &scope).await?,
    ))
}

#[utoipa::path(
    put,
    path = "/api/v3/monitors/{id}/pipeline",
    description = "Replace the monitor's processing graph. A setting that takes a model \
        (`model_path` and the like) names one from `/zmnext/models` or an enabled one from \
        `/ai/models`, as \
        `{\"$model\": \"<name>\"}`; a file path is refused. Leave `model_path` out of an \
        object detector to use the server's configured model. The error for an unknown \
        name lists the models there are.",
    params(("id" = u32, Path, description = "Monitor identifier")),
    responses(
        (status = 200, description = "Graph replaced", body = MonitorPipelineResponse),
        (status = 400, description = "Invalid graph", body = AppResponseError),
        (status = 401, description = "Unauthorized", body = AppResponseError),
        (status = 403, description = "Caller's monitor access is restricted", body = AppResponseError),
        (status = 404, description = "Monitor not found", body = AppResponseError),
        (status = 500, description = "Internal server error", body = AppResponseError)
    ),
    security(("jwt" = [])),
    tag = "Monitors"
)]
pub async fn put_monitor_pipeline(
    State(state): State<AppState>,
    Path(id): Path<u32>,
    scope: MonitorScope,
    Json(graph): Json<Value>,
) -> AppResult<Json<MonitorPipelineResponse>> {
    // Reconfiguring a monitor's AI pipeline is admin-equivalent (see create_monitor).
    if scope.is_restricted() {
        return Err(AppError::PermissionDeniedError(
            "editing a monitor pipeline requires unrestricted monitor access".to_string(),
        ));
    }
    info!("Replacing zm-next pipeline graph for monitor {id}.");
    match service::monitor_pipeline::replace(&state, id, graph, &scope).await {
        Ok(resp) => Ok(Json(resp)),
        Err(e) => {
            warn!("Failed to replace monitor {id} pipeline graph: {e:?}.");
            Err(e)
        }
    }
}

#[utoipa::path(
    delete,
    path = "/api/v3/monitors/{id}/pipeline",
    params(("id" = u32, Path, description = "Monitor identifier")),
    responses(
        (status = 200, description = "Graph removed (reverts to the default pipeline)"),
        (status = 401, description = "Unauthorized", body = AppResponseError),
        (status = 403, description = "Caller's monitor access is restricted", body = AppResponseError),
        (status = 404, description = "Monitor not found", body = AppResponseError),
        (status = 500, description = "Internal server error", body = AppResponseError)
    ),
    security(("jwt" = [])),
    tag = "Monitors"
)]
pub async fn delete_monitor_pipeline(
    State(state): State<AppState>,
    Path(id): Path<u32>,
    scope: MonitorScope,
) -> AppResult<Json<()>> {
    if scope.is_restricted() {
        return Err(AppError::PermissionDeniedError(
            "deleting a monitor pipeline requires unrestricted monitor access".to_string(),
        ));
    }
    info!("Deleting zm-next pipeline graph for monitor {id}.");
    service::monitor_pipeline::delete(&state, id, &scope).await?;
    Ok(Json(()))
}

#[utoipa::path(
    post,
    path = "/api/v3/monitors/{id}/pipeline/validate",
    params(("id" = u32, Path, description = "Monitor identifier")),
    request_body(content = Object, description = "A processing graph, `{ \"plugins\": [...] }`", content_type = "application/json"),
    responses(
        (status = 200, description = "Validation result; `errors` locate each problem by path", body = crate::dto::response::monitor_pipeline::PipelineValidationResponse),
        (status = 401, description = "Unauthorized", body = AppResponseError),
        (status = 404, description = "Monitor not found", body = AppResponseError)
    ),
    security(("jwt" = [])),
    tag = "Monitors"
)]
pub async fn validate_monitor_pipeline(
    State(state): State<AppState>,
    Path(id): Path<u32>,
    scope: MonitorScope,
    Json(graph): Json<Value>,
) -> AppResult<Json<crate::dto::response::monitor_pipeline::PipelineValidationResponse>> {
    Ok(Json(
        service::monitor_pipeline::validate(&state, id, &graph, &scope).await?,
    ))
}

#[utoipa::path(
    get,
    path = "/api/v3/monitors/{id}/zmnext",
    params(("id" = u32, Path, description = "Monitor identifier")),
    responses(
        (status = 200, description = "The monitor's zm-next worker state; `worker.failure_reason` says why supervision stopped restarting it", body = crate::dto::response::monitor_pipeline::ZmNextWorkerStatusResponse),
        (status = 401, description = "Unauthorized", body = AppResponseError),
        (status = 404, description = "Monitor not found", body = AppResponseError)
    ),
    security(("jwt" = [])),
    tag = "Monitors"
)]
pub async fn get_monitor_zmnext_status(
    State(state): State<AppState>,
    Path(id): Path<u32>,
    scope: MonitorScope,
) -> AppResult<Json<crate::dto::response::monitor_pipeline::ZmNextWorkerStatusResponse>> {
    Ok(Json(
        service::monitor_pipeline::worker_status(&state, id, &scope).await?,
    ))
}

#[utoipa::path(
    post,
    path = "/api/v3/monitors/{id}/zmnext",
    params(("id" = u32, Path, description = "Monitor identifier")),
    responses(
        (status = 200, description = "Monitor switched to zm-next, with the graph it runs. `stored` is false when that is the default made from its settings", body = MonitorPipelineResponse),
        (status = 401, description = "Unauthorized", body = AppResponseError),
        (status = 403, description = "Caller's monitor access is restricted", body = AppResponseError),
        (status = 404, description = "Monitor not found", body = AppResponseError),
        (status = 500, description = "Internal server error", body = AppResponseError),
        (status = 503, description = "zm-next is off, not installed, or daemon control is passive", body = AppResponseError)
    ),
    security(("jwt" = [])),
    tag = "Monitors"
)]
pub async fn enable_monitor_zmnext(
    State(state): State<AppState>,
    Path(id): Path<u32>,
    scope: MonitorScope,
) -> AppResult<Json<MonitorPipelineResponse>> {
    if scope.is_restricted() {
        return Err(AppError::PermissionDeniedError(
            "switching a monitor to zm-next requires unrestricted monitor access".to_string(),
        ));
    }
    info!("Switching monitor {id} to zm-next.");
    match service::monitor_pipeline::enable_zmnext(&state, id, &scope).await {
        Ok(resp) => Ok(Json(resp)),
        Err(e) => {
            warn!("Failed to switch monitor {id} to zm-next: {e:?}.");
            Err(e)
        }
    }
}

#[utoipa::path(
    delete,
    path = "/api/v3/monitors/{id}/zmnext",
    params(("id" = u32, Path, description = "Monitor identifier")),
    responses(
        (status = 200, description = "Monitor reverted to legacy zmc/zma (graph kept dormant)"),
        (status = 401, description = "Unauthorized", body = AppResponseError),
        (status = 403, description = "Caller's monitor access is restricted", body = AppResponseError),
        (status = 404, description = "Monitor not found", body = AppResponseError),
        (status = 500, description = "Internal server error", body = AppResponseError)
    ),
    security(("jwt" = [])),
    tag = "Monitors"
)]
pub async fn disable_monitor_zmnext(
    State(state): State<AppState>,
    Path(id): Path<u32>,
    scope: MonitorScope,
) -> AppResult<Json<()>> {
    if scope.is_restricted() {
        return Err(AppError::PermissionDeniedError(
            "reverting a monitor from zm-next requires unrestricted monitor access".to_string(),
        ));
    }
    info!("Reverting monitor {id} from zm-next.");
    service::monitor_pipeline::disable_zmnext(&state, id, &scope).await?;
    Ok(Json(()))
}
