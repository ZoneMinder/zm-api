use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::dto::wrappers::DateTimeWrapper;
use crate::entity::audit_log::Model;
use crate::service::audit_log::Change;

/// One thing somebody did.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AuditEntryResponse {
    #[schema(example = 812)]
    pub id: i64,
    /// When, in UTC.
    pub time: DateTimeWrapper,
    /// `user`, `service` (a part of ZoneMinder, not a person) or `unknown` (a
    /// failed sign-in under a name no account has).
    #[schema(example = "user")]
    pub actor: String,
    /// The user's id. It may since have been deleted.
    #[schema(example = 3)]
    pub user_id: Option<u32>,
    /// The user's name at the time, or the service's name.
    #[schema(example = "sam")]
    pub user_name: Option<String>,
    /// What the user showed: `password` (signing in), `session` (a signed-in
    /// client), `link` (a link someone shared, which acts for the user who
    /// made it) or `media_token` (a player's token).
    #[schema(example = "session")]
    pub credential: Option<String>,
    /// The client's address. Behind a proxy, what the proxy reported if
    /// `server.middleware.trusted_proxies` lists it, else the proxy's own.
    #[schema(example = "192.168.1.50")]
    pub client_ip: Option<String>,
    /// What was done, as `kind.verb`.
    #[schema(example = "monitor.update")]
    pub action: String,
    /// What kind of object it was done to.
    #[schema(example = "monitor")]
    pub object_kind: String,
    /// The object's id. Two ids joined by `/` for an object named by a pair.
    #[schema(example = "4")]
    pub object_id: Option<String>,
    /// The object's name at the time.
    #[schema(example = "Front door")]
    pub object_name: Option<String>,
    /// `success`, `partial` (some of the servers did it), `denied` (the user
    /// may not), `failed`, or `unknown` (the client left before the answer).
    #[schema(example = "success")]
    pub result: String,
    /// The HTTP status of the answer.
    #[schema(example = 200)]
    pub status: Option<u16>,
    /// The fields that changed. Empty when nothing did, and for actions that
    /// are not a change.
    pub changes: Vec<Change>,
    /// More about the action, by name. Which names depends on the action.
    #[schema(value_type = Object, example = json!({"command": "move/left"}))]
    pub details: serde_json::Map<String, serde_json::Value>,
    /// The server that did it, in a multi-server install.
    pub server_id: Option<u32>,
}

impl From<Model> for AuditEntryResponse {
    fn from(m: Model) -> Self {
        let changes = m.changes.as_deref();
        let details = m.details.as_deref();
        Self {
            id: m.id,
            time: DateTimeWrapper(crate::util::time::utc_instant(m.created_at)),
            actor: m.actor,
            user_id: m.user_id,
            user_name: m.user_name,
            credential: m.credential,
            client_ip: m.client_ip,
            action: m.action,
            object_kind: m.object_kind,
            object_id: m.object_id,
            object_name: m.object_name,
            result: m.result,
            status: m.status,
            changes: changes
                .and_then(|json| serde_json::from_str(json).ok())
                .unwrap_or_default(),
            details: details
                .and_then(|json| serde_json::from_str(json).ok())
                .unwrap_or_default(),
            server_id: m.server_id,
        }
    }
}

/// A page of audit entries.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PaginatedAuditResponse {
    pub items: Vec<AuditEntryResponse>,
    /// Total number of matching entries
    pub total: u64,
    /// Number of items per page
    pub per_page: u64,
    /// Current page number (1-indexed)
    pub current_page: u64,
    /// Last page number
    pub last_page: u64,
}
