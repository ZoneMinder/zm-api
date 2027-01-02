//! Validation for the stored zm-next **processing plugin graph**.
//!
//! The graph stored in `monitor_pipeline.graph_json` is the part of the pipeline
//! ZoneMinder has no schema for — everything from `decode` downward
//! (detect/track/analytics/describe/audio/outputs). Capture, credentials, the
//! `store` (recording) node, and zones are NOT part of it; they are composed in
//! at spawn from `Monitors`/`Zones` (see [`super::pipeline::compose_pipeline`]).
//!
//! Document shape: `{ "plugins": [ <node>, ... ] }`, where each node is the
//! standard `{ id?, kind, cfg?|config?, queue_depth?, children? }`. These nodes
//! become the children of the composed `capture` node.
//!
//! Validation is intentionally shallow: well-formed tree, a known plugin `kind`,
//! no capture/recording nodes (those are composed), and no secret/capture keys
//! in any `cfg`. zm-next remains the deep per-plugin validator at spawn.

use serde_json::Value;

/// Plugin kinds zm-api refuses inside a stored graph: capture is built from the
/// monitor's `Path`/creds, and `store` (recording) from its `Recording`.
const FORBIDDEN_KINDS: &[&str] = &["capture_rtsp_multi", "capture_file", "store"];

/// Plugin kinds a stored graph may use: every plugin zm-next builds, minus
/// [`FORBIDDEN_KINDS`]. Unknown kinds are rejected here early, because zm-core
/// refuses the whole pipeline when one plugin fails to load. A test checks this
/// list against `zmnext_plugins.txt`, a copy of zm-next's plugin build list.
const KNOWN_KINDS: &[&str] = &[
    "decode_ffmpeg",
    "decode_detect",
    "detect_onnx",
    "detect_openvocab",
    "detect_pose",
    "detect_seg",
    "motion_gate",
    "motion_pixel_diff",
    "zones",
    "tracker",
    "analytics_rules",
    "alert_policy",
    "describe_vlm",
    "llm_event_review",
    "audio_detect",
    "recognize_face",
    "lpr",
    "vehicle_speed",
    "output_mqtt",
    "output_webhook",
    "store_snapshot",
    "review_export",
    "overlay",
    "privacy_mask",
    "encode_ffmpeg",
    "hello",
];

/// cfg keys that must never be persisted in a stored graph: capture URLs and
/// credentials are injected at spawn and kept out of any persisted form.
const FORBIDDEN_CFG_KEYS: &[&str] = &[
    "url",
    "username",
    "password",
    "pass",
    "credentials",
    "streams",
    // Shared-inference routing is injected by zm-api at compose time (never from a
    // stored graph), so a user cannot point a monitor at an arbitrary daemon.
    "infer_endpoint",
    "gpu_id",
];

/// `(kind, key)` pairs exempt from [`FORBIDDEN_CFG_KEYS`] because the plugin's
/// own schema declares the key: a webhook target and a broker login are not
/// camera credentials. Taken from `zm-next/plugins/*/*.schema.json`.
const DECLARED_CFG_KEYS: &[(&str, &str)] =
    &[("output_webhook", "url"), ("output_mqtt", "username")];

/// The keys a node may have: the ones zm-core documents for a stored graph.
/// zm-core reads others too, and acts on them: `path` names the library to load.
const NODE_KEYS: &[&str] = &["id", "kind", "cfg", "config", "children", "queue_depth"];

/// `(kind, key)` settings naming a file or directory on this server, which the
/// server chooses: a library to load, or where images are written. Whoever may
/// edit a graph may not choose either.
const SERVER_PATH_KEYS: &[(&str, &str)] = &[
    ("decode_detect", "decode_path"),
    ("store_snapshot", "root"),
    ("motion_pixel_diff", "plate_dir"),
    ("privacy_mask", "plan"),
];

/// `(kind, key)` settings that have zm-next look a key up in a file or variable
/// of the server's. Whoever may edit a graph also says where that key is sent,
/// so they have to know it already.
const KEY_SOURCES: &[(&str, &str)] = &[
    ("describe_vlm", "api_key_file"),
    ("describe_vlm", "api_key_env"),
    ("llm_event_review", "api_key_file"),
    ("llm_event_review", "api_key_env"),
];

/// zm-next takes a folder for the `lpr` log. A graph only says whether to keep
/// one, `true` or `false`: the server chooses where.
pub(super) const LPR_LOG: (&str, &str) = ("lpr", "log_dir");

/// `(kind, key)` settings naming a host the worker connects to. One on this
/// server or the LAN is normal, a cloud metadata service never is.
const DESTINATION_HOST_KEYS: &[(&str, &str)] = &[
    ("output_webhook", "url"),
    ("llm_event_review", "server_url"),
    ("output_mqtt", "host"),
    ("describe_vlm", "server_url"),
];

/// Every setting a stored graph may give each plugin: the ones zm-next's
/// plugins read, minus those the server sets ([`SERVER_PATH_KEYS`], shared
/// inference) and [`KEY_SOURCES`]. A list of what is allowed and not of what isn't, so that a
/// setting zm-next adds is refused until somebody has looked at what it does.
/// A test checks it against zm-next's schemas.
const CFG_KEYS: &[(&str, &[&str])] = &[
    (
        "decode_ffmpeg",
        &[
            "threads",
            "stream_filter",
            "scale",
            "output_format",
            "codec",
            "hw_decode",
            "hwaccel",
            "gpu_output",
            "flush_on_stop",
        ],
    ),
    (
        "decode_detect",
        &[
            "model_path",
            "model_format",
            "input_size",
            "conf_threshold",
            "roi_motion",
            "motion_events",
            "motion",
            "zones",
            "class_names",
            "class_filter",
            "stream_filter",
            "max_fps",
            "still_after",
            "confirm_looks",
            "hw",
            "codec",
        ],
    ),
    (
        "detect_onnx",
        &[
            "model_path",
            "model_format",
            "input_size",
            "max_fps",
            "still_after",
            "confirm_looks",
            "zones",
            "low_priority",
            "conf_threshold",
            "frame_width",
            "frame_height",
            "reid",
            "reid_model_path",
            "reid_input_w",
            "reid_input_h",
            "ep",
            "openvino_device",
            "threads",
            "tiles",
            "class_filter",
            "stream_filter",
            "class_names",
            "roi_motion",
            "motion_downscale",
            "motion_threshold",
            "motion_min_changed",
            "max_regions",
            "full_sweep_sec",
            "shared_engine",
            "shared_max_batch",
            "shared_max_wait_us",
        ],
    ),
    (
        "detect_openvocab",
        &[
            "model_path",
            "prompts",
            "conf_threshold",
            "ep",
            "frame_width",
            "frame_height",
            "input_size",
            "stream_filter",
        ],
    ),
    (
        "detect_pose",
        &[
            "model_path",
            "conf_threshold",
            "ep",
            "frame_width",
            "frame_height",
            "input_size",
            "iou_threshold",
            "keypoint_names",
            "stream_filter",
        ],
    ),
    (
        "detect_seg",
        &[
            "model_path",
            "confirm_looks",
            "class_filter",
            "class_names",
            "conf_threshold",
            "emit_soft_mask",
            "ep",
            "event_type",
            "frame_width",
            "frame_height",
            "input_size",
            "iou_threshold",
            "mask_dim",
            "mask_format",
            "num_classes",
            "soft_mask_max_edge",
            "stream_filter",
            "zones",
        ],
    ),
    (
        "motion_gate",
        &[
            "background_seconds",
            "cooldown_frames",
            "downscale",
            "frame_width",
            "frame_height",
            "gate",
            "min_changed_pixels",
            "motion_events",
            "pixel_threshold",
            "probe_interval",
            "stream_filter",
        ],
    ),
    (
        "motion_pixel_diff",
        &[
            "frame_width",
            "frame_height",
            "threshold",
            "min_pixels",
            "downscale",
            "out_width",
            "out_height",
            "zone_aware",
            "enable_background_update",
            "background_learning_rate",
            "enable_motion_map",
            "enable_filtering",
            "plate_export",
            "plate_refresh_secs",
            "plate_on_illum_change",
            "monitor_id",
        ],
    ),
    (
        "zones",
        &["monitor_id", "frame_width", "frame_height", "zones"],
    ),
    (
        "tracker",
        &[
            "iou_threshold",
            "max_age",
            "min_hits",
            "class_gated",
            "appearance_threshold",
            "appearance_weight",
            "embed_alpha",
            "det_high_thresh",
            "low_iou_threshold",
            "ocm_weight",
        ],
    ),
    ("analytics_rules", &["rules"]),
    (
        "alert_policy",
        &[
            "classes",
            "cooldown_sec",
            "move_frac",
            "realert_on_move",
            "stationary_sec",
            "stream_filter",
        ],
    ),
    (
        "describe_vlm",
        &[
            "provider",
            "server_url",
            "model",
            "api_key",
            "allow_data_collection",
            "prompt",
            "frames",
            "frame_interval_ms",
            "json_output",
            "max_tokens",
            "frame_width",
            "frame_height",
            "interval_sec",
            "stream_filter",
            "trigger_types",
        ],
    ),
    (
        "llm_event_review",
        &[
            "provider",
            "server_url",
            "model",
            "api_key",
            "allow_data_collection",
            "frame_width",
            "frame_height",
            "prompt",
            "normal_activity",
            "max_pixels",
            "timeout_sec",
            "enable_thinking",
            "montage",
            "montage_frames",
            "montage_cols",
            "montage_window_sec",
            "montage_sample_fps",
            "montage_max_pixels",
            "store_max_pixels",
            "montage_crop",
            "montage_crop_margin",
            "montage_crop_min_frac",
            "montage_prompt",
            "narrate",
            "narrator_idle_sec",
            "narrator_min_captions",
            "narrator_prompt",
            "debounce_sec",
            "classes",
            "stream_filter",
            "trigger_events",
        ],
    ),
    (
        "audio_detect",
        &[
            "model_path",
            "audio_stream_id",
            "codec",
            "conf_threshold",
            "fmax",
            "fmin",
            "hop_length",
            "hop_sec",
            "ignore",
            "input_type",
            "labels",
            "mel_log10",
            "mel_log_offset",
            "mel_slaney",
            "n_fft",
            "n_mels",
            "sample_rate",
            "top_k",
            "window_sec",
        ],
    ),
    (
        "recognize_face",
        &[
            "detector_model_path",
            "embedder_model_path",
            "gallery",
            "conf_threshold",
            "embed_mean",
            "embed_scale",
            "embed_size",
            "ep",
            "frame_width",
            "frame_height",
            "input_size",
            "match_threshold",
            "stream_filter",
        ],
    ),
    (
        "lpr",
        &[
            "detector_model_path",
            "ocr_model_path",
            "ep",
            "find_in",
            "line",
            "formats",
            "watchlist",
            "conf_threshold",
            "log_dir",
            "keep_days",
            "allow_unmasked",
            "frame_width",
            "frame_height",
            "stream_filter",
        ],
    ),
    (
        "vehicle_speed",
        &[
            "calibration",
            "zone",
            "classes",
            "stream_id",
            "limit_kmh",
            "speed_factor",
            "min_frames",
            "min_distance_m",
            "max_margin_pct",
            "calibration_error_pct",
        ],
    ),
    (
        "output_mqtt",
        &[
            "host",
            "port",
            "base_topic",
            "client_id",
            "username",
            "password",
            "qos",
        ],
    ),
    (
        "output_webhook",
        &["url", "timeout_ms", "auth_header", "event_types"],
    ),
    (
        "store_snapshot",
        &[
            "allow_unmasked",
            "trigger_types",
            "min_interval_ms",
            "jpeg_quality",
            "frame_width",
            "frame_height",
            "stream_filter",
        ],
    ),
    (
        "review_export",
        &[
            "monitor_id",
            "frame_width",
            "frame_height",
            "sample_fps",
            "cutout_max_edge",
            "feather",
            "ring_size",
            "max_samples",
            "stream_filter",
        ],
    ),
    (
        "overlay",
        &[
            "color",
            "draw_labels",
            "event_types",
            "frame_width",
            "frame_height",
            "label_scale",
            "stream_filter",
            "thickness",
            "ttl_ms",
        ],
    ),
    (
        "privacy_mask",
        &[
            "frame_width",
            "frame_height",
            "mode",
            "blur_size",
            "stream_filter",
            "units",
            "on_size_mismatch",
            "regions",
            "dynamic",
        ],
    ),
    (
        "encode_ffmpeg",
        &[
            "codec",
            "hwaccel",
            "encoder",
            "bitrate",
            "gop",
            "fps",
            "preset",
            "tune",
            "frame_width",
            "frame_height",
            "stream_filter",
            "output_stream_id",
            "output_audio",
        ],
    ),
    ("hello", &[]),
];

/// What a face in `recognize_face`'s `gallery` may have. zm-next also reads
/// `image_path`, a file on this server.
const GALLERY_KEYS: &[&str] = &["name", "embedding"];

fn known_cfg_key(kind: &str, key: &str) -> bool {
    CFG_KEYS
        .iter()
        .any(|(k, keys)| *k == kind && keys.contains(&key))
}

/// Whether a stored graph may use the plugin `kind`.
pub fn may_use(kind: &str) -> bool {
    KNOWN_KINDS.contains(&kind)
}

/// Whether a stored graph may give a `kind` node the setting `key`.
pub fn may_set(kind: &str, key: &str) -> bool {
    super::secrets::is_secret_key(kind, key)
        || DECLARED_CFG_KEYS.contains(&(kind, key))
        || known_cfg_key(kind, key)
            && !SERVER_PATH_KEYS.contains(&(kind, key))
            && !FORBIDDEN_CFG_KEYS.contains(&key)
}

/// Validate a stored processing-graph document. Returns a human-readable reason
/// on the first problem found.
pub fn validate_graph(doc: &Value) -> Result<(), String> {
    let plugins = doc
        .get("plugins")
        .and_then(Value::as_array)
        .ok_or("graph must be an object with a `plugins` array")?;
    if plugins.is_empty() {
        return Err("graph `plugins` must not be empty".to_string());
    }
    for node in plugins {
        validate_node(node)?;
    }
    Ok(())
}

/// Ready a stored graph for composing: settings go under `cfg`, where the
/// values zm-api adds go too, and settings not in [`CFG_KEYS`] come out. A graph
/// saved before those were refused then runs without them, instead of failing
/// validation and losing the rest of its settings.
pub fn prepare_stored(doc: &mut Value) {
    fn walk(node: &mut Value) {
        let kind = node
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if let Some(obj) = node.as_object_mut() {
            // With both, validation refuses the node.
            if !obj.contains_key("cfg") {
                if let Some(config) = obj.remove("config") {
                    obj.insert("cfg".to_string(), config);
                }
            }
        }
        if let Some(cfg) = node.get_mut("cfg").and_then(Value::as_object_mut) {
            cfg.retain(|key, value| {
                let known = known_cfg_key(&kind, key)
                    && ((kind.as_str(), key.as_str()) != LPR_LOG || value.is_boolean());
                if !known {
                    tracing::warn!("stored pipeline: leaving out `{kind}` setting {key:?}");
                }
                known
            });
            if kind == "recognize_face" {
                let faces = cfg.get_mut("gallery").and_then(Value::as_array_mut);
                for face in faces.into_iter().flatten() {
                    if let Some(face) = face.as_object_mut() {
                        face.retain(|key, _| GALLERY_KEYS.contains(&key.as_str()));
                    }
                }
            }
        }
        if let Some(children) = node.get_mut("children").and_then(Value::as_array_mut) {
            children.iter_mut().for_each(walk);
        }
    }
    if let Some(plugins) = doc.get_mut("plugins").and_then(Value::as_array_mut) {
        plugins.iter_mut().for_each(walk);
    }
}

/// Whether `v` is, or holds at any depth, a `$secret` reference.
fn holds_reference(v: &Value) -> bool {
    match v {
        Value::Object(map) => map.contains_key("$secret") || map.values().any(holds_reference),
        Value::Array(items) => items.iter().any(holds_reference),
        _ => false,
    }
}

fn validate_node(node: &Value) -> Result<(), String> {
    let obj = node
        .as_object()
        .ok_or("each plugin node must be a JSON object")?;

    let kind = obj
        .get("kind")
        .and_then(Value::as_str)
        .ok_or("each plugin node needs a non-empty string `kind`")?;
    if kind.is_empty() {
        return Err("plugin `kind` must not be empty".to_string());
    }
    if FORBIDDEN_KINDS.contains(&kind) {
        return Err(format!(
            "`{kind}` is composed by zm-api and cannot appear in a stored graph"
        ));
    }
    if !KNOWN_KINDS.contains(&kind) {
        return Err(format!("unknown plugin kind `{kind}`"));
    }

    if let Some(key) = obj.keys().find(|k| !NODE_KEYS.contains(&k.as_str())) {
        return Err(format!("`{kind}` node may not have `{key}`"));
    }
    let id = obj.get("id").and_then(Value::as_str).unwrap_or_default();
    if id.starts_with(super::pipeline::OWN_ID) {
        return Err(format!("`{kind}` node: only zm-api gives ids like {id:?}"));
    }
    // zm-core and zm-api would each have to pick one; they needn't agree.
    if obj.contains_key("cfg") && obj.contains_key("config") {
        return Err(format!("`{kind}` node: give cfg or config, not both"));
    }

    // Reject capture/secret keys in either `cfg` or `config`.
    if let Some(cfg) = obj.get("cfg").or_else(|| obj.get("config")) {
        let cfg_obj = cfg
            .as_object()
            .ok_or_else(|| format!("`{kind}` cfg must be an object"))?;
        for (key, value) in cfg_obj {
            if super::secrets::is_secret_key(kind, key) {
                // A literal is moved into the secret store on save; a
                // reference keeps the stored value.
                if !value.is_string() && super::secrets::reference_name(value).is_none() {
                    return Err(format!(
                        "`{kind}` `{key}` must be a string or a {{\"$secret\": \"<name>\"}} reference"
                    ));
                }
                continue;
            }
            if holds_reference(value) {
                return Err(format!(
                    "`{kind}` `{key}` is not a secret and may not hold a $secret reference"
                ));
            }
            if SERVER_PATH_KEYS.contains(&(kind, key.as_str())) {
                return Err(format!(
                    "`{kind}` cfg may not contain `{key}`: the server sets it"
                ));
            }
            if KEY_SOURCES.contains(&(kind, key.as_str())) {
                return Err(format!(
                    "`{kind}` cfg may not contain `{key}`: give the key itself, as `api_key`"
                ));
            }
            if (kind, key.as_str()) == LPR_LOG && !value.is_boolean() {
                return Err(format!(
                    "`{kind}` `{key}` must be true or false: the server chooses the folder"
                ));
            }
            if DESTINATION_HOST_KEYS.contains(&(kind, key.as_str()))
                && value
                    .as_str()
                    .is_some_and(crate::util::net_guard::names_metadata_service)
            {
                return Err(format!(
                    "`{kind}` `{key}` must not point at a cloud metadata service"
                ));
            }
            if super::models::is_model_key(kind, key) && super::models::model_name(value).is_none()
            {
                return Err(super::models::not_a_reference(kind, key));
            }
            if (kind, key.as_str()) == ("recognize_face", "gallery") {
                let faces = value.as_array().into_iter().flatten();
                if let Some(other) = faces
                    .filter_map(Value::as_object)
                    .flat_map(|face| face.keys())
                    .find(|k| !GALLERY_KEYS.contains(&k.as_str()))
                {
                    return Err(format!("a `{kind}` gallery entry may not have {other:?}"));
                }
            }
            if DECLARED_CFG_KEYS.contains(&(kind, key.as_str())) {
                continue;
            }
            if FORBIDDEN_CFG_KEYS.contains(&key.as_str()) {
                return Err(format!(
                    "`{kind}` cfg may not contain `{key}` — capture/credentials are injected at spawn, never stored"
                ));
            }
            if !known_cfg_key(kind, key) {
                return Err(format!("`{kind}` has no setting {key:?}"));
            }
        }
    }

    if let Some(children) = obj.get("children") {
        let arr = children
            .as_array()
            .ok_or("`children` must be an array when present")?;
        for child in arr {
            validate_node(child)?;
        }
    }
    Ok(())
}

/// zm-next's plugin kinds, from the checked-in copy of its plugin build list.
#[cfg(test)]
pub(crate) fn zmnext_plugin_kinds() -> std::collections::BTreeSet<&'static str> {
    include_str!("zmnext_plugins.txt")
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeSet;

    /// Fails when `KNOWN_KINDS` drifts from zm-next: a plugin was added or
    /// removed there, or a kind here never existed.
    #[test]
    fn known_kinds_match_zm_next_plugins() {
        let zmnext = zmnext_plugin_kinds();
        let ours: BTreeSet<&str> = KNOWN_KINDS.iter().chain(FORBIDDEN_KINDS).copied().collect();
        let missing: Vec<_> = zmnext.difference(&ours).collect();
        let stale: Vec<_> = ours.difference(&zmnext).collect();
        assert!(
            missing.is_empty() && stale.is_empty(),
            "KNOWN_KINDS + FORBIDDEN_KINDS out of sync with zmnext_plugins.txt: \
             missing {missing:?}, not in zm-next {stale:?}"
        );
    }

    /// Fails when `zmnext_plugins.txt` itself is stale. Runs only with
    /// `ZMNEXT_SRC` pointing at a zm-next checkout.
    #[test]
    fn zmnext_plugins_copy_matches_zm_next() {
        let Ok(src) = std::env::var("ZMNEXT_SRC") else {
            return;
        };
        let cmake = std::fs::read_to_string(format!("{src}/plugins/CMakeLists.txt"))
            .expect("read zm-next plugins/CMakeLists.txt");
        let actual: BTreeSet<&str> = cmake
            .lines()
            .filter_map(|l| l.trim().strip_prefix("zm_add_plugin(")?.strip_suffix(')'))
            // What follows the name is about the build.
            .filter_map(|l| l.split_whitespace().next())
            .collect();
        assert_eq!(
            zmnext_plugin_kinds(),
            actual,
            "refresh src/service/zmnext/zmnext_plugins.txt from {src}/plugins/CMakeLists.txt"
        );
    }

    #[test]
    fn plugin_secrets_are_allowed_as_strings_or_references() {
        let doc = json!({ "plugins": [ { "kind": "decode_detect", "children": [
            { "kind": "output_mqtt", "cfg": { "username": "u", "password": "p" } },
            { "kind": "output_webhook", "cfg": { "auth_header": { "$secret": "notify.auth_header" } } },
            { "kind": "llm_event_review", "cfg": { "api_key": "sk" } }
        ] } ] });
        assert!(validate_graph(&doc).is_ok(), "{:?}", validate_graph(&doc));

        let bad =
            json!({ "plugins": [ { "kind": "output_webhook", "cfg": { "auth_header": 42 } } ] });
        assert!(validate_graph(&bad).unwrap_err().contains("reference"));
        // Camera-style credentials stay forbidden everywhere else.
        let cam = json!({ "plugins": [ { "kind": "decode_detect", "cfg": { "password": "p" } } ] });
        assert!(validate_graph(&cam).is_err());
    }

    #[test]
    fn plugins_accept_the_keys_their_schema_declares() {
        let doc = json!({ "plugins": [ { "kind": "decode_detect", "children": [
            { "kind": "output_webhook", "cfg": { "url": "https://hooks.example/zm" } },
            { "kind": "output_mqtt", "cfg": { "username": "u" } }
        ] } ] });
        assert!(validate_graph(&doc).is_ok(), "{:?}", validate_graph(&doc));

        // The exemption is per kind: `url` stays forbidden on other plugins.
        let other =
            json!({ "plugins": [ { "kind": "output_mqtt", "cfg": { "url": "rtsp://cam" } } ] });
        assert!(validate_graph(&other).unwrap_err().contains("url"));
    }

    #[test]
    fn rejects_kinds_zm_next_removed() {
        for kind in ["output_webrtc", "output_mse", "plate_export"] {
            let doc = json!({ "plugins": [ { "kind": kind } ] });
            assert!(
                validate_graph(&doc)
                    .unwrap_err()
                    .contains("unknown plugin kind"),
                "{kind} should be rejected"
            );
        }
    }

    #[test]
    fn accepts_a_valid_processing_graph() {
        let doc = json!({
            "plugins": [
                { "id": "detect", "kind": "decode_detect", "cfg": { "conf_threshold": 0.4 },
                  "children": [
                      { "id": "track", "kind": "tracker", "cfg": { "max_age": 30 },
                        "children": [ { "id": "rules", "kind": "analytics_rules", "cfg": {} } ] }
                  ] }
            ]
        });
        assert!(validate_graph(&doc).is_ok());
    }

    #[test]
    fn rejects_missing_or_empty_plugins() {
        assert!(validate_graph(&json!({})).is_err());
        assert!(validate_graph(&json!({ "plugins": [] })).is_err());
        assert!(validate_graph(&json!({ "plugins": "nope" })).is_err());
    }

    #[test]
    fn rejects_capture_and_store_kinds() {
        let cap = json!({ "plugins": [ { "kind": "capture_rtsp_multi" } ] });
        assert!(validate_graph(&cap)
            .unwrap_err()
            .contains("capture_rtsp_multi"));
        let store = json!({ "plugins": [ { "kind": "store", "cfg": {} } ] });
        assert!(validate_graph(&store).unwrap_err().contains("store"));
    }

    #[test]
    fn rejects_unknown_kind() {
        let doc = json!({ "plugins": [ { "kind": "detect_aliens" } ] });
        assert!(validate_graph(&doc)
            .unwrap_err()
            .contains("unknown plugin kind"));
    }

    #[test]
    fn rejects_secret_or_capture_keys_in_cfg() {
        for key in [
            "url",
            "username",
            "password",
            "pass",
            "credentials",
            "streams",
        ] {
            let doc = json!({ "plugins": [ { "kind": "detect_onnx", "cfg": { key: "x" } } ] });
            assert!(
                validate_graph(&doc).is_err(),
                "expected `{key}` in cfg to be rejected"
            );
        }
        // store_snapshot is allowed (distinct from the composed `store`); a
        // benign cfg key passes.
        let ok =
            json!({ "plugins": [ { "kind": "store_snapshot", "cfg": { "min_interval_ms": 5 } } ] });
        assert!(validate_graph(&ok).is_ok());
    }

    fn one(node: Value) -> Result<(), String> {
        validate_graph(&json!({ "plugins": [
            { "kind": "decode_detect", "children": [node] }
        ] }))
    }

    /// zm-core loads the library a node's `path` names.
    #[test]
    fn rejects_node_keys_zm_core_acts_on_but_zm_api_does_not_know() {
        for key in ["path", "worker_stream", "allow_unmasked_live", "typo"] {
            let err = one(json!({ "kind": "hello", key: "/tmp/evil.so" })).unwrap_err();
            assert!(err.contains(key), "{err}");
        }
        assert!(one(json!({
            "id": "a", "kind": "hello", "cfg": {}, "queue_depth": 4, "children": []
        }))
        .is_ok());
    }

    /// zm-core reads `config` first and this check read `cfg` first, so a node
    /// with both was checked on one and run on the other.
    #[test]
    fn rejects_a_node_with_both_cfg_and_config() {
        let err = one(json!({
            "kind": "detect_onnx", "cfg": {}, "config": { "infer_endpoint": "/tmp/x.sock" }
        }))
        .unwrap_err();
        assert!(err.contains("not both"), "{err}");
        assert!(one(json!({ "kind": "detect_onnx", "config": { "url": "x" } })).is_err());
        assert!(one(json!({ "kind": "detect_onnx", "cfg": "x" })).is_err());
    }

    #[test]
    fn rejects_paths_the_server_chooses() {
        for (kind, key) in SERVER_PATH_KEYS {
            let err = one(json!({ "kind": kind, "cfg": { *key: "/srv/x" } })).unwrap_err();
            assert!(err.contains(key), "{err}");
        }
    }

    /// A file or a variable of the server's would be sent to whichever address
    /// the same graph names.
    #[test]
    fn a_vision_key_is_given_and_never_looked_up_on_the_server() {
        for kind in ["describe_vlm", "llm_event_review"] {
            assert_eq!(
                one(json!({ "kind": kind, "cfg": { "provider": "openai", "api_key": "sk" } })),
                Ok(())
            );
            for key in ["api_key_file", "api_key_env"] {
                for cfg_key in ["cfg", "config"] {
                    let node = json!({ "kind": kind, cfg_key: { key: "x" } });
                    let err = one(node.clone()).unwrap_err();
                    assert!(err.contains(key) && err.contains("`api_key`"), "{err}");
                    let mut old = json!({ "plugins": [node] });
                    prepare_stored(&mut old);
                    assert_eq!(old["plugins"][0]["cfg"], json!({}));
                }
                assert!(!may_set(kind, key));
            }
        }
    }

    /// Whether to log number plates is the graph's choice, where isn't.
    #[test]
    fn the_plate_log_is_a_switch() {
        for on in [true, false] {
            assert!(one(json!({ "kind": "lpr", "cfg": { "log_dir": on } })).is_ok());
        }
        let folder = json!({ "kind": "lpr", "cfg": { "log_dir": "/etc", "keep_days": 3 } });
        let err = one(folder.clone()).unwrap_err();
        assert!(err.contains("true or false"), "{err}");
        let mut old = json!({ "plugins": [folder] });
        prepare_stored(&mut old);
        assert_eq!(old["plugins"][0]["cfg"], json!({ "keep_days": 3 }));
    }

    /// A graph saved before those keys were refused still runs, without them.
    #[test]
    fn dropping_server_paths_makes_an_old_graph_valid() {
        let mut g = json!({ "plugins": [ { "kind": "decode_detect",
            "cfg": { "decode_path": "/tmp/evil.so", "conf_threshold": 0.4 },
            "children": [ { "kind": "store_snapshot", "config": { "root": "/etc" } } ] } ] });
        assert!(validate_graph(&g).is_err());
        prepare_stored(&mut g);
        assert!(validate_graph(&g).is_ok());
        assert_eq!(g["plugins"][0]["cfg"], json!({ "conf_threshold": 0.4 }));
        // `config` is where zm-core would look first, past what we add to `cfg`.
        assert_eq!(
            g["plugins"][0]["children"][0],
            json!({ "kind": "store_snapshot", "cfg": {} })
        );
    }

    /// The value is put wherever the reference sits, so one under any other key
    /// would copy a secret into a setting that isn't treated as one.
    #[test]
    fn rejects_secret_references_outside_secret_keys() {
        let secret = json!({ "$secret": "notify.auth_header" });
        assert!(one(json!({ "kind": "output_mqtt", "cfg": { "base_topic": secret } })).is_err());
        assert!(one(json!({ "kind": "zones", "cfg": { "zones": [{ "name": secret }] } })).is_err());
        assert!(one(json!({ "kind": "output_webhook", "cfg": { "auth_header": secret } })).is_ok());
    }

    #[test]
    fn rejects_metadata_services_as_a_destination() {
        for (kind, key) in [
            ("output_webhook", "url"),
            ("llm_event_review", "server_url"),
            ("output_mqtt", "host"),
            ("describe_vlm", "server_url"),
        ] {
            let bad = json!({ "kind": kind, "cfg": { key: "http://169.254.169.254/latest" } });
            assert!(one(bad).unwrap_err().contains(key));
            // A model or broker on this host is normal.
            let ok = json!({ "kind": kind, "cfg": { key: "http://127.0.0.1:8000/v1" } });
            assert!(one(ok).is_ok());
        }
    }

    #[test]
    fn a_model_is_named_and_never_a_path() {
        for (kind, key) in super::super::models::MODEL_KEYS {
            for bad in [
                json!("/etc/passwd"),
                json!(""),
                json!(7),
                json!({ "$model": "" }),
                json!({ "$model": "a", "path": "/etc/passwd" }),
            ] {
                let err = one(json!({ "kind": kind, "cfg": { *key: bad } })).unwrap_err();
                assert!(err.contains(key) && err.contains("$model"), "{err}");
            }
            let named = json!({ "kind": kind, "cfg": { *key: { "$model": "a" } } });
            assert_eq!(one(named), Ok(()));
        }
    }

    #[test]
    fn a_face_gallery_may_not_name_files() {
        let gallery =
            |face: Value| json!({ "kind": "recognize_face", "cfg": { "gallery": [face] } });
        assert_eq!(
            one(gallery(json!({ "name": "Al", "embedding": [0.1] }))),
            Ok(())
        );
        let with_file = gallery(json!({ "name": "Al", "image_path": "/etc/passwd" }));
        assert!(one(with_file.clone()).unwrap_err().contains("image_path"));
        let mut old = json!({ "plugins": [with_file] });
        prepare_stored(&mut old);
        assert_eq!(
            old["plugins"][0]["cfg"]["gallery"],
            json!([{ "name": "Al" }])
        );
    }

    #[test]
    fn a_setting_nobody_has_looked_at_is_refused() {
        let node = json!({ "kind": "tracker", "cfg": { "max_age": 3, "debug_dump": "/x" } });
        assert!(one(node.clone()).unwrap_err().contains("debug_dump"));
        // In a graph saved earlier it is left out, and the rest kept.
        let mut old = json!({ "plugins": [node] });
        prepare_stored(&mut old);
        assert_eq!(old["plugins"][0]["cfg"], json!({ "max_age": 3 }));
        assert_eq!(validate_graph(&old), Ok(()));
    }

    /// What zm-next gained with its detectors, sound models and vision providers.
    #[test]
    fn accepts_the_settings_of_zm_nexts_new_models() {
        for (kind, cfg) in [
            ("decode_detect", json!({ "model_format": "yolox" })),
            ("detect_onnx", json!({ "model_format": "d_fine" })),
            ("decode_detect", json!({ "confirm_looks": 3 })),
            ("detect_onnx", json!({ "confirm_looks": 3 })),
            ("detect_seg", json!({ "confirm_looks": 3 })),
            (
                "audio_detect",
                json!({ "input_type": "ced", "window_sec": 2, "hop_sec": 1 }),
            ),
            (
                "describe_vlm",
                json!({ "provider": "openrouter", "allow_data_collection": false }),
            ),
            (
                "llm_event_review",
                json!({ "normal_activity": "The dog.", "allow_data_collection": true }),
            ),
            (
                "analytics_rules",
                json!({ "rules": [ { "type": "sound", "sounds": ["Glass"], "seconds": 5 } ] }),
            ),
        ] {
            assert_eq!(one(json!({ "kind": kind, "cfg": cfg })), Ok(()), "{kind}");
        }
    }

    /// The lists have to agree on every plugin, and nothing the server sets may
    /// be let in by the allowlist.
    #[test]
    fn the_allowlist_covers_every_plugin_and_no_server_setting() {
        let listed: BTreeSet<&str> = CFG_KEYS.iter().map(|(k, _)| *k).collect();
        assert_eq!(listed, KNOWN_KINDS.iter().copied().collect());
        assert_eq!(listed.len(), CFG_KEYS.len(), "a kind is listed twice");
        for (kind, key) in SERVER_PATH_KEYS.iter().chain(KEY_SOURCES) {
            assert!(!known_cfg_key(kind, key), "{kind}.{key}");
        }
        for (kind, keys) in CFG_KEYS {
            for key in *keys {
                assert!(
                    !FORBIDDEN_CFG_KEYS.contains(key)
                        || DECLARED_CFG_KEYS.contains(&(kind, key))
                        || super::super::secrets::is_secret_key(kind, key),
                    "{kind}.{key}"
                );
                assert!(
                    !key.contains("path") || super::super::models::is_model_key(kind, key),
                    "{kind}.{key} looks like a file and is neither a model nor refused"
                );
            }
        }
        let listed_all = super::super::models::MODEL_KEYS
            .iter()
            .chain(DESTINATION_HOST_KEYS)
            .chain(DECLARED_CFG_KEYS)
            .chain(super::super::secrets::SECRET_KEYS);
        for (kind, key) in listed_all {
            assert!(known_cfg_key(kind, key), "{kind}.{key}");
        }
    }

    /// Fails when a zm-next plugin gained or lost a setting. Runs only with
    /// `ZMNEXT_SRC` pointing at a zm-next checkout. A new one belongs in
    /// `CFG_KEYS` once it is known not to name a file, a host or a command, and
    /// otherwise in the list for what it does name.
    #[test]
    fn the_allowlist_matches_zm_nexts_schemas() {
        let Ok(src) = std::env::var("ZMNEXT_SRC") else {
            return;
        };
        let mut checked = 0;
        for (kind, keys) in CFG_KEYS {
            let file = format!("{src}/plugins/{kind}/{kind}.schema.json");
            let Ok(text) = std::fs::read_to_string(&file) else {
                continue;
            };
            let schema: Value = serde_json::from_str(&text).unwrap();
            let theirs: BTreeSet<&str> = schema["properties"]
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .filter(|k| !SERVER_PATH_KEYS.contains(&(kind, k)))
                .filter(|k| !KEY_SOURCES.contains(&(kind, k)))
                .filter(|k| !matches!(*k, "infer_endpoint" | "gpu_id"))
                .collect();
            assert_eq!(theirs, keys.iter().copied().collect(), "{kind}");
            checked += 1;
        }
        assert!(checked > 0, "no plugin schemas under {src}");
    }

    #[test]
    fn rejects_secret_keys_in_nested_children() {
        let doc = json!({
            "plugins": [ { "kind": "decode_detect", "children": [
                { "kind": "output_webhook", "cfg": { "password": "leak" } }
            ] } ]
        });
        assert!(validate_graph(&doc).is_err());
    }
}
