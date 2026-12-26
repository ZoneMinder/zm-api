use crate::handlers::{monitor, monitor_detection, monitor_pipeline};
use crate::server::state::AppState;
use crate::util::middleware::auth_middleware;
use axum::{
    middleware,
    routing::{get, patch},
    Router,
};
use tracing::info;

pub fn add_monitor_routes(router: Router<AppState>) -> Router<AppState> {
    info!("Registering routes for monitors...");

    let api_prefix = "/api/v3";

    // Create a router with all monitor endpoints and apply auth middleware to all of them
    let protected_routes = Router::new()
        .route(
            &format!("{}/monitors", api_prefix),
            get(monitor::list_monitors).merge(
                axum::routing::post(monitor::create_monitor).route_layer(middleware::from_fn(
                    crate::util::middleware::require_monitor_create,
                )),
            ),
        )
        .route(
            &format!("{}/monitors/{{id}}", api_prefix),
            get(monitor::get_monitor)
                .patch(monitor::update_monitor)
                .delete(monitor::delete_monitor),
        )
        .route(
            &format!("{}/monitors/{{id}}/pipeline", api_prefix),
            get(monitor_pipeline::get_monitor_pipeline)
                .put(monitor_pipeline::put_monitor_pipeline)
                .delete(monitor_pipeline::delete_monitor_pipeline),
        )
        .route(
            &format!("{}/monitors/{{id}}/pipeline/validate", api_prefix),
            axum::routing::post(monitor_pipeline::validate_monitor_pipeline),
        )
        .route(
            &format!("{}/monitors/{{id}}/detection", api_prefix),
            get(monitor_detection::get_monitor_detection)
                .put(monitor_detection::put_monitor_detection)
                .delete(monitor_detection::delete_monitor_detection),
        )
        .route(
            &format!("{}/monitors/{{id}}/zmnext", api_prefix),
            get(monitor_pipeline::get_monitor_zmnext_status)
                .post(monitor_pipeline::enable_monitor_zmnext)
                .delete(monitor_pipeline::disable_monitor_zmnext),
        )
        .route(
            &format!("{}/monitors/{{id}}/state", api_prefix),
            patch(monitor::update_state),
        )
        .route(
            &format!("{}/monitors/{{id}}/alarm", api_prefix),
            patch(monitor::alarm_control),
        )
        .route(
            &format!("{}/monitors/{{id}}/audio-level", api_prefix),
            get(monitor::get_audio_level),
        )
        .layer(middleware::from_fn(auth_middleware));

    router.merge(protected_routes)
}

/// What the installed zm-next offers for a monitor's pipeline and detector.
pub fn add_zmnext_routes(router: Router<AppState>) -> Router<AppState> {
    let protected = Router::new()
        .route(
            "/api/v3/zmnext/plugins",
            get(monitor_detection::list_zmnext_plugins),
        )
        .route(
            "/api/v3/zmnext/models",
            get(monitor_detection::list_zmnext_models),
        )
        .layer(middleware::from_fn(auth_middleware));
    router.merge(protected)
}
