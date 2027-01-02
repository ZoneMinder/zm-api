use crate::cluster::forward;
use crate::handlers::redactions as h;
use crate::server::state::AppState;
use crate::util::middleware::{auth_middleware, signed_or_header_middleware};
use axum::{
    middleware,
    routing::{get, post},
    Router,
};

/// Redacted copies of an event: with the streaming routes, outside compression.
///
/// The caller gates them at Events View for every method. Whoever may watch an
/// event may ask for a copy that shows less of it, and nothing here changes the
/// event. A new job goes where the event's files are. The routes of one that is
/// there are relayed to the server that runs it and keeps its files.
pub fn add_event_redaction_routes(router: Router<AppState>, state: AppState) -> Router<AppState> {
    let to_storage_owner =
        middleware::from_fn_with_state(state.clone(), forward::forward_to_storage_owner);
    let to_preview_server =
        middleware::from_fn_with_state(state.clone(), forward::forward_to_preview_server);
    let to_job_server =
        || middleware::from_fn_with_state(state.clone(), forward::forward_to_job_server);
    let protected = Router::new()
        .route(
            "/api/v3/events/{id}/redactions",
            post(h::create_redaction).route_layer(to_preview_server),
        )
        .route(
            "/api/v3/events/{id}/redactions/preview",
            post(h::create_preview).route_layer(to_storage_owner),
        )
        .route(
            "/api/v3/events/{id}/redactions/{job_id}",
            get(h::get_redaction)
                .delete(h::delete_redaction)
                .route_layer(to_job_server()),
        )
        .route(
            "/api/v3/events/{id}/redactions/{job_id}/preview",
            get(h::get_preview).route_layer(to_job_server()),
        )
        .layer(middleware::from_fn(auth_middleware));
    // These also take a signed URL, for `<img>` and `<video>`.
    let media = Router::new()
        .route(
            "/api/v3/events/{id}/redactions/{job_id}/frames/{name}",
            get(h::get_frame).route_layer(to_job_server()),
        )
        .route(
            "/api/v3/events/{id}/redactions/{job_id}/video",
            get(h::download_redaction).route_layer(to_job_server()),
        )
        .layer(middleware::from_fn(signed_or_header_middleware));
    router.merge(protected.merge(media))
}
