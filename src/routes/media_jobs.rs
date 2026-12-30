use crate::handlers::media_jobs as h;
use crate::server::state::AppState;
use crate::util::middleware::{auth_middleware, signed_or_header_middleware};
use axum::{middleware, routing::get, Router};

/// An event's video files: with the streaming routes, outside compression.
/// Events-gated by the caller (View to read, Edit to generate or delete).
///
/// The videos sit in the event's directory, so every route is relayed to the
/// server that holds it (multi-server, see `cluster::forward`). The relay is
/// inside the authentication, as the monitor relays are.
pub fn add_event_video_routes(router: Router<AppState>, state: AppState) -> Router<AppState> {
    let to_storage_owner = || {
        middleware::from_fn_with_state(
            state.clone(),
            crate::cluster::forward::forward_to_storage_owner,
        )
    };
    let protected = Router::new()
        .route(
            "/api/v3/events/{id}/videos",
            get(h::list_videos)
                .post(h::generate_video)
                .route_layer(to_storage_owner()),
        )
        .route(
            "/api/v3/events/{id}/videos/{name}",
            axum::routing::delete(h::delete_video).route_layer(to_storage_owner()),
        )
        .layer(middleware::from_fn(auth_middleware));
    // Downloads also take a signed URL, for a plain link in a page.
    let download = Router::new()
        .route(
            "/api/v3/events/{id}/videos/{name}",
            get(h::download_video).route_layer(to_storage_owner()),
        )
        .layer(middleware::from_fn(signed_or_header_middleware));
    router.merge(protected.merge(download))
}

/// The media job queue (Events-gated by the caller). A redaction is relayed to the
/// server that runs it.
pub fn add_job_routes(router: Router<AppState>, state: AppState) -> Router<AppState> {
    let to_job_server =
        middleware::from_fn_with_state(state, crate::cluster::forward::forward_to_job_server);
    let protected = Router::new()
        .route("/api/v3/jobs", get(h::list_jobs))
        .route(
            "/api/v3/jobs/{id}",
            get(h::get_job)
                .delete(h::delete_job)
                .route_layer(to_job_server),
        )
        .layer(middleware::from_fn(auth_middleware));
    router.merge(protected)
}
