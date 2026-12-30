//! Routes for what zm-next's analysis stages found. Row-level ACL is enforced
//! inside each handler through
//! [`MonitorScope`](crate::service::monitor_acl::MonitorScope).

use axum::{middleware, routing::get, Router};

use crate::handlers::results;
use crate::server::state::AppState;
use crate::util::middleware::auth_middleware;

pub fn add_result_routes(router: Router<AppState>) -> Router<AppState> {
    router
        .route("/api/v3/plates", get(results::list_plates))
        .route("/api/v3/speeds", get(results::list_speeds))
        .route("/api/v3/faces", get(results::list_faces))
        .route("/api/v3/reviews", get(results::list_reviews))
        .route(
            "/api/v3/events/{id}/results",
            get(results::get_event_results),
        )
        .layer(middleware::from_fn(auth_middleware))
}
