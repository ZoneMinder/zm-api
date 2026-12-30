//! HTTP handlers for who describes and reviews events, and for which monitors.
//!
//! The provider is the server's setting and needs the System permission. A
//! monitor's switches go like its detection settings: reading needs view access
//! to the monitor, changing needs **unrestricted** monitor access.

use axum::extract::{Path, State};
use axum::http::request::Parts;
use axum::Json;
use tracing::info;

use crate::dto::request::vision::{MonitorVisionRequest, VisionSettingsRequest};
use crate::dto::response::vision::{
    MonitorVisionResponse, VisionReloadResponse, VisionSettingsResponse, VisionTestResponse,
};
use crate::error::{AppError, AppResponseError, AppResult};
use crate::server::state::AppState;
use crate::service::monitor_acl::MonitorScope;
use crate::service::vision as service;

/// serde's own message can quote a value, and one of them is the key.
fn read(body: serde_json::Value) -> AppResult<VisionSettingsRequest> {
    serde_json::from_value(body).map_err(|_| {
        AppError::BadRequestError(
            "the body needs `provider` and `model` as text. `server_url` and `api_key` are text \
             or null, and `allow_data_collection` is true or false"
                .into(),
        )
    })
}

#[utoipa::path(
    get,
    path = "/api/v3/zmnext/vision",
    description = "Who describes and reviews events, for the whole installation, and who can be \
        chosen. The key is not in it.",
    responses(
        (status = 200, description = "The setting", body = VisionSettingsResponse),
        (status = 401, description = "Unauthorized", body = AppResponseError),
        (status = 403, description = "Forbidden", body = AppResponseError),
        (status = 500, description = "Internal server error", body = AppResponseError)
    ),
    security(("jwt" = [])),
    tag = "System"
)]
pub async fn get_vision_settings(
    State(state): State<AppState>,
    scope: MonitorScope,
) -> AppResult<Json<VisionSettingsResponse>> {
    Ok(Json(service::get(&state, &scope).await?))
}

#[utoipa::path(
    put,
    path = "/api/v3/zmnext/vision",
    description = "Replace who describes and reviews events. The key can be left out while the \
        provider and the address stay the same. Running workers of every server get the \
        change within seconds, and `problems` names a server that couldn't be told.",
    request_body(content = VisionSettingsRequest, content_type = "application/json"),
    responses(
        (status = 200, description = "Saved", body = VisionSettingsResponse),
        (status = 400, description = "Something can't be used, or a changed provider or address came without a key. `details` has a `[field, message]` pair for each", body = AppResponseError),
        (status = 401, description = "Unauthorized", body = AppResponseError),
        (status = 403, description = "Forbidden", body = AppResponseError),
        (status = 500, description = "Internal server error", body = AppResponseError)
    ),
    security(("jwt" = [])),
    tag = "System"
)]
pub async fn put_vision_settings(
    State(state): State<AppState>,
    scope: MonitorScope,
    caller: Parts,
    Json(body): Json<serde_json::Value>,
) -> AppResult<Json<VisionSettingsResponse>> {
    let request = read(body)?;
    info!("Replacing the vision provider.");
    Ok(Json(
        service::replace(&state, request, &scope, &caller).await?,
    ))
}

#[utoipa::path(
    delete,
    path = "/api/v3/zmnext/vision",
    description = "Remove who describes and reviews events, and the key. The monitors keep their \
        switches, which do nothing until somebody is set again. Running workers of every \
        server stop using it within seconds, and `problems` names a server that couldn't be \
        told.",
    responses(
        (status = 200, description = "Removed", body = VisionSettingsResponse),
        (status = 401, description = "Unauthorized", body = AppResponseError),
        (status = 403, description = "Forbidden", body = AppResponseError),
        (status = 500, description = "Internal server error", body = AppResponseError)
    ),
    security(("jwt" = [])),
    tag = "System"
)]
pub async fn delete_vision_settings(
    State(state): State<AppState>,
    scope: MonitorScope,
    caller: Parts,
) -> AppResult<Json<VisionSettingsResponse>> {
    info!("Removing the vision provider.");
    Ok(Json(service::delete(&state, &scope, &caller).await?))
}

#[utoipa::path(
    post,
    path = "/api/v3/zmnext/vision/reload",
    description = "Give the workers of this server the saved setting. The server that saved it \
        asks the others for this by itself.",
    responses(
        (status = 200, description = "They get it within seconds", body = VisionReloadResponse),
        (status = 401, description = "Unauthorized", body = AppResponseError),
        (status = 403, description = "Forbidden", body = AppResponseError),
        (status = 500, description = "Internal server error", body = AppResponseError)
    ),
    security(("jwt" = [])),
    tag = "System"
)]
pub async fn reload_vision_settings(
    State(state): State<AppState>,
) -> AppResult<Json<VisionReloadResponse>> {
    let workers = service::tell_workers(&state).await?;
    Ok(Json(VisionReloadResponse { workers }))
}

#[utoipa::path(
    post,
    path = "/api/v3/zmnext/vision/test",
    description = "Send a provider one picture that zm-api draws, never a camera's, and return \
        what it says about it. Without a body, or with an empty object, it tests the saved \
        setting. With the body of the PUT it tests that without saving it. It takes up to 30 \
        seconds, and a company charges for it as for any picture.",
    request_body(content = Option<VisionSettingsRequest>, content_type = "application/json"),
    responses(
        (status = 200, description = "How it went, also when the provider gave no answer", body = VisionTestResponse),
        (status = 400, description = "Nothing is set, or something can't be used. `details` has a `[field, message]` pair for each", body = AppResponseError),
        (status = 401, description = "Unauthorized", body = AppResponseError),
        (status = 403, description = "Forbidden", body = AppResponseError),
        (status = 409, description = "Another test is running", body = AppResponseError),
        (status = 500, description = "Internal server error", body = AppResponseError)
    ),
    security(("jwt" = [])),
    tag = "System"
)]
pub async fn test_vision_settings(
    State(state): State<AppState>,
    body: Option<Json<serde_json::Value>>,
) -> AppResult<Json<VisionTestResponse>> {
    let body = body.map(|Json(body)| body);
    let empty = |body: &serde_json::Value| {
        body.is_null() || body.as_object().is_some_and(|fields| fields.is_empty())
    };
    let request = match body.filter(|body| !empty(body)) {
        Some(body) => Some(read(body)?),
        None => None,
    };
    info!("Testing the vision provider.");
    Ok(Json(service::test(&state, request).await?))
}

#[utoipa::path(
    get,
    path = "/api/v3/monitors/{id}/vision",
    description = "Whether the monitor's events are described and reviewed. Answers for a monitor \
        on zmc too, with `in_use` false.",
    params(("id" = u32, Path, description = "Monitor identifier")),
    responses(
        (status = 200, description = "The monitor's switches", body = MonitorVisionResponse),
        (status = 401, description = "Unauthorized", body = AppResponseError),
        (status = 404, description = "Monitor not found", body = AppResponseError),
        (status = 500, description = "Internal server error", body = AppResponseError)
    ),
    security(("jwt" = [])),
    tag = "Monitors"
)]
pub async fn get_monitor_vision(
    State(state): State<AppState>,
    Path(id): Path<u32>,
    scope: MonitorScope,
) -> AppResult<Json<MonitorVisionResponse>> {
    Ok(Json(service::get_monitor(&state, id, &scope).await?))
}

#[utoipa::path(
    put,
    path = "/api/v3/monitors/{id}/vision",
    description = "Switch the descriptions and the review of the monitor's events on or off. A \
        running worker gets the change at once.",
    params(("id" = u32, Path, description = "Monitor identifier")),
    request_body(content = MonitorVisionRequest, content_type = "application/json"),
    responses(
        (status = 200, description = "Saved", body = MonitorVisionResponse),
        (status = 401, description = "Unauthorized", body = AppResponseError),
        (status = 403, description = "Caller's monitor access is restricted", body = AppResponseError),
        (status = 404, description = "Monitor not found", body = AppResponseError),
        (status = 500, description = "Internal server error", body = AppResponseError)
    ),
    security(("jwt" = [])),
    tag = "Monitors"
)]
pub async fn put_monitor_vision(
    State(state): State<AppState>,
    Path(id): Path<u32>,
    scope: MonitorScope,
    Json(request): Json<MonitorVisionRequest>,
) -> AppResult<Json<MonitorVisionResponse>> {
    if scope.is_restricted() {
        return Err(AppError::PermissionDeniedError(
            "changing what is done with a monitor's events requires unrestricted monitor access"
                .to_string(),
        ));
    }
    info!("Changing the event descriptions of monitor {id}.");
    Ok(Json(
        service::replace_monitor(&state, id, request, &scope).await?,
    ))
}
