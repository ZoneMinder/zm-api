//! Natural-language / semantic event search routes.
//!
//! JSON endpoints (safe to compress), gated like the rest of the Events feature
//! and additionally bounded by row-level [`MonitorScope`](crate::service::monitor_acl::MonitorScope)
//! ACL inside each handler.

use axum::{middleware, routing::get, Router};

use crate::handlers;
use crate::server::state::AppState;
use crate::util::middleware::{auth_middleware, authenticated_middleware};

/// Add the search routes (JWT-protected) to the router.
pub fn add_search_routes(router: Router<AppState>) -> Router<AppState> {
    router
        .route("/api/v3/search", get(handlers::search::search_events))
        .route(
            "/api/v3/events/{id}/similar",
            get(handlers::search::similar_events),
        )
        .layer(middleware::from_fn(auth_middleware))
}

/// Whether search is on. A client asks before it shows a search box, for
/// whoever is signed in.
pub fn add_search_status_routes(router: Router<AppState>, state: AppState) -> Router<AppState> {
    router
        .route(
            "/api/v3/search/status",
            get(handlers::search::search_status),
        )
        .layer(middleware::from_fn_with_state(
            state,
            authenticated_middleware,
        ))
}

/// How far the index is, for an administrator: it counts every monitor's
/// events.
pub fn add_search_index_routes(router: Router<AppState>) -> Router<AppState> {
    router
        .route(
            "/api/v3/search/index",
            get(handlers::search::search_index_progress),
        )
        .layer(middleware::from_fn(auth_middleware))
}
