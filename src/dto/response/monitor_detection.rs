//! Response DTOs for a monitor's zm-next detector settings, and for what they
//! can be chosen from.

use serde::Serialize;
use serde_json::Value;
use utoipa::ToSchema;

use crate::service::zmnext::detection::Settings;
use crate::service::zmnext::models::NoModel;

/// Settings of a monitor's object detector, by zm-next's names for them. Each
/// one is optional. Their limits and texts are in the `decode_detect` schema
/// from `GET /zmnext/plugins`.
#[derive(Debug, Clone, Default, Serialize, ToSchema)]
pub struct DetectionSettings {
    /// A model by name, one of `GET /zmnext/models`. Never a path.
    pub model_path: Option<String>,
    /// How zm-next reads the model's results. The model's file says, so leave it
    /// out unless zm-next can't tell.
    pub model_format: Option<String>,
    /// Side of the square picture the model gets. A model built for one size
    /// takes only that, and brings it along when it is chosen.
    pub input_size: Option<u32>,
    /// 0 to 1. A model brings the one that suits it.
    pub conf_threshold: Option<f64>,
    /// Class ids to report: places in the model's `class_names`. Empty: all.
    pub class_filter: Option<Vec<u32>>,
    pub roi_motion: Option<bool>,
    pub motion_events: Option<bool>,
    #[schema(value_type = Option<Object>)]
    pub motion: Option<Value>,
    /// 0: every picture.
    pub max_fps: Option<f64>,
    /// Seconds. 0: never.
    pub still_after: Option<f64>,
    /// In how many pictures something must be found before it raises an alarm or
    /// starts a recording. 1: at once.
    pub confirm_looks: Option<u32>,
    pub hw: Option<String>,
    /// `[0]` for the main stream, `[1]` for the second one. Empty: the smallest.
    pub stream_filter: Option<Vec<u32>>,
}

/// A monitor's detector settings, by layer.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct MonitorDetectionResponse {
    pub monitor_id: u32,
    /// What was set for this monitor.
    #[schema(value_type = DetectionSettings)]
    pub settings: Settings,
    /// What the detector runs with: `defaults` with `settings` on top. A setting
    /// in neither has the default in zm-next's schema. Filled in as well for a
    /// monitor that doesn't detect now.
    #[schema(value_type = DetectionSettings)]
    pub effective: Settings,
    /// What it has without `settings`, from the server's configuration and the
    /// monitor's analysis FPS limit.
    #[schema(value_type = DetectionSettings)]
    pub defaults: Settings,
    /// The settings this monitor's detector takes, by name. Fewer for a monitor
    /// with privacy zones, which runs another detector, and where zm-next is
    /// older. `settings` keeps the others, which do nothing for now.
    #[schema(value_type = Vec<String>)]
    pub applies: Vec<&'static str>,
    /// Whether these settings are the ones that count. False for a monitor that
    /// isn't on zm-next, and for one with a stored pipeline, which has settings
    /// of its own.
    pub in_use: bool,
}

/// The plugins a pipeline can be built from.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ZmNextPluginsResponse {
    /// `null` when zm-next doesn't say and no worker is running.
    pub zm_next_version: Option<String>,
    pub plugins: Vec<ZmNextPlugin>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ZmNextPlugin {
    pub kind: String,
    pub version: Option<String>,
    /// The JSON Schema of the plugin's settings, as zm-next wrote it, with two
    /// changes. `x-server: true` marks a setting zm-api won't take from a client,
    /// and `decode_detect`'s `hw` lists only what this server can use.
    #[schema(value_type = Object)]
    pub schema: Value,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ZmNextModelsResponse {
    pub models: Vec<ZmNextModel>,
    /// The name of the model a detector gets when it isn't given one. It isn't
    /// in `models` when its file is missing.
    pub default: String,
    /// Set when the default model isn't installed.
    pub no_model: Option<NoModel>,
}

/// A detection model on this server.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ZmNextModel {
    /// What to call it, in detector settings and in a pipeline's
    /// `{"$model": "<name>"}`.
    pub name: String,
    /// Bytes.
    pub size: Option<u64>,
    /// Side of the square picture it takes, or `null` when it takes any size or
    /// doesn't say.
    pub input_size: Option<u32>,
    /// A class's id is its place in the list. `null` when unknown.
    pub class_names: Option<Vec<String>>,
    /// An SPDX name such as `Apache-2.0`, or `null` when unknown. Ask a person
    /// who picks an `AGPL-3.0` model whether they can keep to it.
    pub license: Option<String>,
    /// The settings a stage gets with this model unless it is given others.
    #[schema(value_type = Object)]
    pub settings: Settings,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_documented_settings_are_the_ones_accepted() {
        let doc = serde_json::to_value(DetectionSettings::default()).unwrap();
        let mut documented: Vec<&String> = doc.as_object().unwrap().keys().collect();
        documented.sort();
        let mut accepted = crate::service::zmnext::detection::SETTINGS.to_vec();
        accepted.sort();
        assert_eq!(documented, accepted);
    }
}
