use axum::routing::get;
use axum::Router;

use crate::handlers::audit_log;
use crate::server::state::AppState;

/// Read only, by design: nothing may change or remove an entry.
pub fn add_audit_log_routes(router: Router<AppState>) -> Router<AppState> {
    router
        .route("/api/v3/audit", get(audit_log::list_audit_entries))
        .route("/api/v3/audit/export", get(audit_log::export_audit_entries))
}
