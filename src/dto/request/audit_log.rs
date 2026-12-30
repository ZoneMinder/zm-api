use garde::Validate;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::dto::wrappers::DateTimeWrapper;
use crate::service::audit_log::Outcome;

/// Order of the entries.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, ToSchema, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum AuditSort {
    /// Oldest first.
    Asc,
    /// Newest first (default).
    #[default]
    Desc,
}

/// Which audit entries to return. All of them are optional and add up.
#[derive(Debug, Clone, Default, Deserialize, Serialize, ToSchema, Validate)]
pub struct AuditFilter {
    /// Only what the user with this id did.
    #[schema(example = 3)]
    #[garde(skip)]
    pub user_id: Option<u32>,

    /// Only what was done under this exact name, a user's or a service's.
    #[schema(example = "sam")]
    #[garde(length(max = 64))]
    pub user: Option<String>,

    /// An action (`monitor.update`), or the part before the dot for all of
    /// that kind (`monitor`, `ptz`, `auth`).
    #[schema(example = "monitor.update")]
    #[garde(length(max = 64))]
    pub action: Option<String>,

    /// Only entries about this kind of object.
    #[schema(example = "monitor")]
    #[garde(length(max = 32))]
    pub object_kind: Option<String>,

    /// Only entries about the object with this id. Use with `object_kind`.
    #[schema(example = "4")]
    #[garde(length(max = 64))]
    pub object_id: Option<String>,

    /// Only entries that ended this way.
    #[garde(skip)]
    pub result: Option<Outcome>,

    /// Only what came from this address.
    #[schema(example = "192.168.1.50")]
    #[garde(length(max = 45))]
    pub client_ip: Option<String>,

    /// Only what this server did.
    #[garde(skip)]
    pub server_id: Option<u32>,

    /// Only entries at or after this time.
    #[schema(example = "2026-12-01T00:00:00Z")]
    #[garde(skip)]
    pub start_time: Option<DateTimeWrapper>,

    /// Only entries at or before this time.
    #[schema(example = "2026-12-31T23:59:59Z")]
    #[garde(skip)]
    pub end_time: Option<DateTimeWrapper>,
}

/// Query parameters for listing audit entries.
#[derive(Debug, Clone, Default, Deserialize, Serialize, ToSchema, Validate)]
pub struct AuditQueryParams {
    /// Page number (1-indexed)
    #[schema(example = 1)]
    #[garde(range(min = 1))]
    pub page: Option<u64>,

    /// Number of items per page (default 50, max 1000)
    #[schema(example = 50)]
    #[garde(range(min = 1, max = 1000))]
    pub page_size: Option<u64>,

    /// Newest first (`desc`, the default) or oldest first (`asc`).
    #[garde(skip)]
    pub sort: Option<AuditSort>,
}
