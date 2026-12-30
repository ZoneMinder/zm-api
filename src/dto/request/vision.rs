//! Requests for who describes and reviews events, and for which monitors.

use serde::Deserialize;
use utoipa::ToSchema;

/// Who looks at the pictures of the whole installation.
#[derive(Clone, Deserialize, ToSchema)]
pub struct VisionSettingsRequest {
    /// One of `providers` in `GET /zmnext/vision`.
    #[schema(example = "local")]
    pub provider: String,
    /// The name of a model of theirs that takes pictures.
    #[schema(example = "qwen3-vl")]
    pub model: String,
    /// Left out, null or empty: the provider's own address. A base address that
    /// ends in `/v1` will do.
    #[schema(example = "http://192.168.1.20:8080/v1")]
    pub server_url: Option<String>,
    /// Only for `openrouter`: also use companies that keep the pictures or learn
    /// from them. Off when left out.
    #[serde(default)]
    pub allow_data_collection: bool,
    /// Left out: the stored key stays, which takes the same provider and address.
    /// Null or empty: the stored key is removed. No answer ever has the key.
    #[serde(default, deserialize_with = "crate::dto::serde_helpers::double_option")]
    #[schema(value_type = Option<String>, write_only)]
    pub api_key: Option<Option<String>>,
}

/// The key must not get into a log.
impl std::fmt::Debug for VisionSettingsRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VisionSettingsRequest")
            .field("provider", &self.provider)
            .field("model", &self.model)
            .field("api_key", &self.api_key.is_some())
            .finish_non_exhaustive()
    }
}

/// What to do for a monitor.
#[derive(Debug, Clone, Copy, Deserialize, ToSchema)]
pub struct MonitorVisionRequest {
    /// Write a sentence about what is in the picture when something is found.
    pub describe_events: bool,
    /// Have each object that is followed looked at again, and rated.
    pub review_events: bool,
}
