//! Responses about who describes and reviews events, and for which monitors.

use serde::Serialize;
use utoipa::ToSchema;

use super::daemon::ServerResult;

/// Who looks at the pictures, for the whole installation.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct VisionSettingsResponse {
    pub configured: bool,
    pub provider: Option<String>,
    pub model: Option<String>,
    /// Null: the provider's own address.
    pub server_url: Option<String>,
    pub allow_data_collection: bool,
    /// Whether a key is stored. The key itself is in no answer.
    pub has_key: bool,
    /// Whether the pictures leave this network: always for a company, and
    /// otherwise by the address. A name that can't be looked up counts as leaving.
    /// Null when nothing is set.
    pub pictures_leave_network: Option<bool>,
    /// Cameras on zm-next that have either switched on and take it from here.
    /// They send their pictures to another provider as soon as it is saved.
    pub cameras_on: u32,
    /// The same for cameras the caller may not see, which aren't in `cameras_on`.
    pub cameras_on_hidden: u32,
    /// Why it doesn't work as it is, in words for the operator.
    pub problems: Vec<String>,
    pub providers: Vec<VisionProvider>,
    /// Only after a change, and with several servers: how each of the others took it.
    /// `problems` names those whose cameras still use the old setting.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub servers: Vec<ServerResult>,
}

/// What a server did with a setting that was changed on another.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct VisionReloadResponse {
    /// Monitors of this server that are given the setting.
    pub workers: u32,
}

/// A provider that can be chosen.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct VisionProvider {
    pub name: &'static str,
    pub label: &'static str,
    /// False: a key is optional.
    pub needs_key: bool,
    pub needs_address: bool,
    /// Where it is when no address is given.
    pub default_address: Option<&'static str>,
    /// Null: the address decides.
    pub pictures_leave_network: Option<bool>,
}

/// How a test went.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct VisionTestResponse {
    pub ok: bool,
    /// What the model said about the picture.
    pub answer: Option<String>,
    /// What the picture shows.
    pub picture: &'static str,
    pub took_ms: u64,
    pub error: Option<VisionTestError>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct VisionTestError {
    /// `wrong_key`, `unknown_model`, `no_credit`, `too_many_requests`,
    /// `no_answer`, `address_refused`, `refused`, `server_error` or `unreadable`.
    pub code: &'static str,
    pub message: &'static str,
}

/// What is done with a monitor's events.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct MonitorVisionResponse {
    pub monitor_id: u32,
    pub describe_events: bool,
    pub review_events: bool,
    /// False for a monitor that isn't on zm-next, and for one with a stored
    /// pipeline, which has stages of its own. The switches do nothing there.
    pub in_use: bool,
    /// Who looks at the pictures. Null when nobody is set.
    pub provider: Option<String>,
    pub pictures_leave_network: Option<bool>,
    /// Why something that is switched on doesn't work, in words for the operator.
    pub problems: Vec<String>,
}
