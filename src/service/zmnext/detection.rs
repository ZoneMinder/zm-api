//! The settings of a monitor's detector, in the pipeline zm-api makes for it.
//!
//! Three layers, each over the one before: the server's configuration, the
//! monitor's own columns (`AnalysisFPSLimit`), and what was set for this monitor
//! (the `zmnext_detection` table). A monitor with a stored pipeline runs that
//! instead, which has the settings in it.
//!
//! Settings go by zm-next's names for its `decode_detect` plugin and are checked
//! against the schema that comes with it. A model is given by name.

use std::path::{Path, PathBuf};

use rust_decimal::prelude::ToPrimitive;
use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter};
use serde_json::{json, Map, Value};

use super::control::{check, PathError, SecretRule};
use super::models::Models;
use super::{fit, installed, onnx_info, pipeline};
use crate::configure::zmnext::PipelineConfig;
use crate::entity::sea_orm_active_enums::ZoneType;
use crate::entity::{monitors, zones};
use crate::error::AppResult;

pub type Settings = Map<String, Value>;

/// What may be set for a monitor. zm-api fills in the plugin's others itself.
pub const SETTINGS: &[&str] = &[
    "model_path",
    "model_format",
    "input_size",
    "conf_threshold",
    "class_filter",
    "roi_motion",
    "motion_events",
    "motion",
    "max_fps",
    "still_after",
    "confirm_looks",
    "hw",
    "stream_filter",
];

/// The plugin that detects. A monitor with privacy zones, and every monitor on a
/// server with no GPU, runs `detect_onnx`.
fn detector(cfg: &PipelineConfig, masked: bool) -> &'static str {
    if masked || cfg.software_detect {
        "detect_onnx"
    } else {
        "decode_detect"
    }
}

/// Whether a `kind` detector takes the setting `key`. `detect_onnx` gets its
/// pictures from the stages above it and has no say in how they are decoded, only
/// how many it looks at and whether it sees those in which nothing moved.
pub fn applies(kind: &str, key: &str) -> bool {
    match kind {
        "decode_detect" => SETTINGS.contains(&key),
        "detect_onnx" => matches!(
            key,
            "model_path"
                | "model_format"
                | "input_size"
                | "conf_threshold"
                | "class_filter"
                | "roi_motion"
                | "max_fps"
                | "still_after"
                | "confirm_looks"
        ),
        _ => false,
    }
}

/// How sure a YOLO must be, unless someone says otherwise.
const CONFIDENCE: f32 = 0.35;

/// The first two layers, without the model. `fps_limit` is the monitor's
/// `AnalysisFPSLimit`, and `suited` the settings its model brings.
pub fn defaults(cfg: &PipelineConfig, fps_limit: Option<f64>, suited: Settings) -> Settings {
    let mut out = Settings::new();
    out.insert("hw".into(), json!(cfg.detect_hw));
    let side = cfg.detect_input_size.unwrap_or(640);
    out.insert("input_size".into(), json!(side));
    let confidence = shortest(cfg.detect_conf_threshold.unwrap_or(CONFIDENCE));
    out.insert("conf_threshold".into(), json!(confidence));
    out.extend(suited);
    out.insert("roi_motion".into(), json!(true));
    if let Some(fps) = fps_limit.filter(|fps| *fps > 0.0) {
        out.insert("max_fps".into(), json!(fps));
    }
    out
}

/// `0.35_f32` as 0.35, not as 0.3499999940395355.
fn shortest(v: f32) -> f64 {
    v.to_string().parse().unwrap_or(f64::from(v))
}

/// Everything wrong with `settings`, by path within them. `schema` is the
/// installed `decode_detect`'s.
pub fn problems(settings: &Settings, schema: &Value) -> Vec<PathError> {
    let mut errors = Vec::new();
    for (key, value) in settings {
        let known = SETTINGS.contains(&key.as_str());
        match schema["properties"].get(key).filter(|_| known) {
            Some(rules) => check(value, rules, key, SecretRule::ReferenceOnly, &mut errors),
            None if known => errors.push(PathError::new(
                key,
                "the zm-next installed on this server doesn't have this setting",
            )),
            None => errors.push(PathError::new(key, "can't be set for a monitor")),
        }
    }
    errors
}

/// How long `detect_onnx` goes on reporting something that stays where it is, such
/// as a parked car, in seconds. The same as `decode_detect` when nobody says.
const STILL_AFTER: u32 = 30;

/// In how many pictures something must be found before it raises an alarm. One
/// wrong find then opens no event. zm-next's own default is 1. Its recordings
/// begin 5 seconds before the alarm, so they still have the first sight.
const CONFIRM_LOOKS: u32 = 3;

/// Whether the installed detector has the setting `key`. After going back to an
/// older zm-next it may not, and a worker refuses a setting it doesn't know.
fn installed_has(schema: Option<&Value>, key: &str) -> bool {
    // What zm-api has always sent, for a zm-next that comes without schemas.
    matches!(
        key,
        "model_path" | "hw" | "input_size" | "conf_threshold" | "roi_motion"
    ) || schema.is_some_and(|s| s["properties"].get(key).is_some())
}

/// Whether the settings pick a stream other than the camera's main one.
pub fn wants_second_stream(settings: &Settings) -> bool {
    settings
        .get("stream_filter")
        .and_then(Value::as_array)
        .is_some_and(|ids| ids.iter().any(|id| *id != json!(pipeline::MAIN_STREAM)))
}

/// A monitor's detector settings, by layer. Models are given by name.
#[derive(Debug, Clone)]
pub struct Detection {
    /// What was set for this monitor.
    pub settings: Settings,
    /// What it has without those.
    pub defaults: Settings,
    /// What its detector runs with.
    pub effective: Settings,
    /// The settings its detector takes.
    pub applies: Vec<&'static str>,
    /// The file of the model in `effective`.
    model: PathBuf,
    /// What finds the outlines motion synopsis is made from, in place of the
    /// detector.
    pub outliner: Option<Outliner>,
    /// The settings in `effective` that came with the server's own model.
    brought: Vec<String>,
}

/// A model that finds objects and their outlines.
#[derive(Debug, Clone)]
pub struct Outliner {
    pub name: String,
    pub file: PathBuf,
    pub info: onnx_info::ModelInfo,
    /// Whether a class id is known to mean the same as in the detector's model.
    pub same_classes: bool,
    pub conf_threshold: Value,
}

/// Whether `detect_seg` would raise the alarms the monitor's zones are there to
/// stop, and the detector it replaces doesn't. `takes_zones`: whether the worker's
/// plugin of that kind has zones, as `decode_detect` always did.
fn outlines_lose_zones(
    cfg: &PipelineConfig,
    zones: &[zones::Model],
    takes_zones: impl Fn(&str) -> bool,
) -> bool {
    pipeline::zones_restrict(zones)
        && (!cfg.software_detect || takes_zones("detect_onnx"))
        && !takes_zones("detect_seg")
}

/// The first of the usable models that finds outlines. `settings`: what was set
/// for the monitor, with the model at `detector` in mind.
fn outliner(models: &Models, detector: &Path, settings: &Settings) -> Option<Outliner> {
    models.usable().into_iter().find_map(|(name, file)| {
        let info = onnx_info::read(&file);
        info.outlines.then(|| Outliner {
            name,
            same_classes: info
                .known_classes()
                .is_some_and(|classes| onnx_info::read(detector).known_classes() == Some(classes)),
            // How sure a model is means something else in each family, so what suits
            // the detector stays with it. A person's choice counts.
            conf_threshold: settings
                .get("conf_threshold")
                .cloned()
                .unwrap_or_else(|| json!(shortest(CONFIDENCE))),
            file,
            info,
        })
    })
}

impl Detection {
    /// The settings of `monitor`, given the zm-next `worker` it runs on, if this
    /// server has one. `synopsis`: its pipeline has the synopsis stages.
    pub async fn load(
        db: &DatabaseConnection,
        cfg: &PipelineConfig,
        worker: Option<&Path>,
        monitor: &monitors::Model,
        synopsis: bool,
    ) -> AppResult<Self> {
        let stored = crate::repo::zmnext_detection::find(db, monitor.id).await;
        let settings = match stored.map(|text| text.map(|t| serde_json::from_str(&t))) {
            Ok(None) => Settings::new(),
            Ok(Some(Ok(settings))) => settings,
            // It still has to be captured.
            unreadable => {
                tracing::error!(
                    "monitor {}: its detection settings can't be read ({unreadable:?}); \
                     it runs without them",
                    monitor.id
                );
                Settings::new()
            }
        };
        let zones = zones::Entity::find()
            .filter(zones::Column::MonitorId.eq(monitor.id))
            .all(db)
            .await?;
        let masked = zones.iter().any(|z| z.r#type == ZoneType::Privacy);
        let models = Models::load(db, cfg).await?;
        let schema = worker.and_then(|w| installed::schema(w, detector(cfg, masked)));
        let mut detection = Self::layer(
            cfg,
            &models,
            schema.as_ref(),
            Around {
                monitor_id: monitor.id,
                fps_limit: monitor.analysis_fps_limit.and_then(|fps| fps.to_f64()),
                masked,
                // The synopsis stages need the camera opened once (see
                // `pipeline::wants_sub_stream`).
                second_stream: !synopsis && pipeline::second_stream(monitor).is_some(),
            },
            settings,
        );
        let has_outlines =
            worker.is_none_or(|w| schema.is_none() || installed::schema(w, "detect_seg").is_some());
        if synopsis {
            let found = outliner(&models, &detection.model, &detection.settings);
            let found = if masked {
                Err("it has privacy zones")
            } else if !has_outlines {
                Err("the installed zm-next has no detect_seg")
            } else if outlines_lose_zones(cfg, &zones, |kind| {
                worker.is_none_or(|w| installed::has_setting(w, kind, "zones"))
            }) {
                Err(
                    "its zones leave out part of the picture, and the installed zm-next's \
                     detect_seg has no zones",
                )
            } else {
                found.ok_or("no model that finds outlines, such as YOLO-seg, is registered")
            };
            match &found {
                Err(why) => tracing::warn!(
                    "monitor {}: its motion synopsis has no objects in it: {why}",
                    monitor.id
                ),
                Ok(outliner) => {
                    if detection.settings.contains_key("class_filter") && !outliner.same_classes {
                        tracing::warn!(
                            "monitor {}: its class filter is not used, because {} may number its \
                             classes in another way than the detector. It reports everything it \
                             finds",
                            monitor.id,
                            outliner.name
                        );
                    }
                }
            }
            detection.outliner = found.ok();
        }
        Ok(detection)
    }

    fn layer(
        cfg: &PipelineConfig,
        models: &Models,
        schema: Option<&Value>,
        around: Around,
        settings: Settings,
    ) -> Self {
        let mut own = settings.clone();
        let chosen = own.get("model_path").and_then(Value::as_str);
        let model = match chosen.map(|name| models.file(name)) {
            Some(Ok(file)) => PathBuf::from(file),
            Some(Err(why)) => {
                tracing::error!(
                    "monitor {}: {why}; it detects with the server's model",
                    around.monitor_id
                );
                // What only that model takes went with it.
                for key in ["model_path", "model_format", "input_size"] {
                    own.remove(key);
                }
                models.default_file().to_path_buf()
            }
            None => models.default_file().to_path_buf(),
        };
        let mut suited = onnx_info::read(&model).settings();
        // The configured threshold is for the configured model.
        if model == models.default_file() && cfg.detect_conf_threshold.is_some() {
            suited.remove("conf_threshold");
        }
        let brought = suited.keys().filter(|key| !own.contains_key(*key));
        let brought: Vec<String> = if model == models.default_file() {
            brought.cloned().collect()
        } else {
            Vec::new()
        };
        let mut defaults = defaults(cfg, around.fps_limit, suited);
        defaults.insert("model_path".into(), json!(models.default_name()));
        if wants_second_stream(&own) && !around.second_stream {
            own.remove("stream_filter");
        }

        let kind = detector(cfg, around.masked);
        if kind == "detect_onnx" {
            defaults.insert("still_after".into(), json!(STILL_AFTER));
        }
        defaults.insert("confirm_looks".into(), json!(CONFIRM_LOOKS));
        let applies: Vec<&'static str> = SETTINGS
            .iter()
            .copied()
            .filter(|key| applies(kind, key) && installed_has(schema, key))
            .collect();
        for layer in [&mut defaults, &mut own] {
            layer.retain(|key, _| applies.contains(&key.as_str()));
        }
        let mut effective = defaults.clone();
        effective.extend(own);
        Self {
            settings,
            defaults,
            effective,
            applies,
            model,
            outliner: None,
            brought,
        }
    }

    /// `effective` as the worker takes it, with the model's file.
    pub fn for_worker(&self) -> Settings {
        let mut out = self.effective.clone();
        out.insert("model_path".into(), json!(self.model.to_string_lossy()));
        out
    }

    /// `effective` as a stored graph takes it: a model of the monitor's own by
    /// name, and the server's by leaving it out, with what it brought. That may be
    /// another model by the time the graph runs, or on another server.
    pub fn for_graph(&self) -> Settings {
        let mut out = self.effective.clone();
        out.retain(|key, _| !self.brought.contains(key));
        if let Some(name) = out.remove("model_path") {
            if Some(&name) != self.defaults.get("model_path") {
                out.insert("model_path".into(), json!({ "$model": name }));
            }
        }
        out
    }

    /// What is wrong with the choice of model or stream, which no schema says.
    /// `schema` is the installed `decode_detect`'s.
    pub fn conflicts(
        settings: &Settings,
        models: &Models,
        schema: &Value,
        second_stream: bool,
    ) -> Vec<PathError> {
        let mut errors = Vec::new();
        let file = match settings.get("model_path").and_then(Value::as_str) {
            Some(name) => models.file(name).map(PathBuf::from),
            None => Ok(models.default_file().to_path_buf()),
        };
        match file {
            Ok(file) => {
                if settings.contains_key("model_path") {
                    let why = fit::unreadable(&file, schema);
                    errors.extend(why.map(|why| PathError::new("model_path", why)));
                }
                let set = settings.get("input_size").and_then(Value::as_u64);
                let takes = set.and_then(|_| onnx_info::read(&file).input_size);
                if let Some(side) = takes.filter(|side| set != Some(u64::from(*side))) {
                    errors.push(PathError::new(
                        "input_size",
                        format!("this model takes {side} only"),
                    ));
                }
            }
            Err(why) => errors.push(PathError::new("model_path", why)),
        }
        if let Some(id) = settings
            .get("stream_filter")
            .and_then(|s| s.get(0))
            .and_then(Value::as_u64)
        {
            if id > 1 || id == 1 && !second_stream {
                errors.push(PathError::new(
                    "stream_filter",
                    format!("the monitor has no stream {id}"),
                ));
            }
        }
        errors
    }
}

/// What the monitor has to do with its detector's settings.
#[derive(Clone, Copy)]
struct Around {
    monitor_id: u32,
    /// `AnalysisFPSLimit`.
    fps_limit: Option<f64>,
    /// It has privacy zones.
    masked: bool,
    /// Its detector can look at the camera's second stream.
    second_stream: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(v: Value) -> Settings {
        v.as_object().unwrap().clone()
    }

    fn schema() -> Value {
        json!({ "properties": {
            "conf_threshold": { "type": "number", "minimum": 0, "maximum": 1 },
            "stream_filter": { "type": "array", "maxItems": 1, "items": { "type": "integer" } },
            "motion": { "type": "object", "additionalProperties": false,
                        "properties": { "min_cells": { "type": "integer", "minimum": 0 } } },
            "infer_endpoint": { "type": "string" },
        }})
    }

    #[test]
    fn the_defaults_are_the_configuration_and_the_monitors_limit() {
        let cfg = PipelineConfig::default();
        assert_eq!(
            Value::Object(defaults(&cfg, None, Settings::new())),
            json!({"hw": "auto", "input_size": 640, "conf_threshold": 0.35, "roi_motion": true})
        );
        assert_eq!(
            defaults(&cfg, Some(5.0), Settings::new())["max_fps"],
            json!(5.0)
        );
        assert!(!defaults(&cfg, Some(0.0), Settings::new()).contains_key("max_fps"));
    }

    #[test]
    fn problems_are_found_by_path_within_the_settings() {
        let good = json!({"conf_threshold": 0.5, "motion": {"min_cells": 3}, "stream_filter": [1]});
        assert_eq!(problems(&map(good), &schema()), []);
        let bad = json!({"conf_threshold": 2, "motion": {"min_cells": -1, "x": 1},
            "stream_filter": [0, 1], "infer_endpoint": "/tmp/s", "still_after": 5, "zones": []});
        let mut paths: Vec<String> = problems(&map(bad), &schema())
            .into_iter()
            .map(|e| e.path)
            .collect();
        paths.sort();
        assert_eq!(
            paths,
            [
                "conf_threshold",
                "infer_endpoint",
                "motion.min_cells",
                "motion.x",
                "still_after",
                "stream_filter",
                "zones"
            ]
        );
    }

    #[test]
    fn a_detector_gets_only_what_it_takes() {
        let cfg = PipelineConfig::default();
        let models = Models::new(&cfg, Vec::new());
        let own = map(json!({"hw": "cpu", "conf_threshold": 0.5, "max_fps": 5, "motion": {}}));
        let layer = |schema: Option<&Value>, masked| {
            let around = Around { masked, ..PLAIN };
            let d = Detection::layer(&cfg, &models, schema, around, own.clone());
            assert_eq!(d.settings, own, "kept for when they apply");
            for key in d.effective.keys() {
                assert!(d.applies.contains(&key.as_str()), "{key}");
            }
            (d.applies, d.effective)
        };
        // This schema has no max_fps.
        let (applies, effective) = layer(Some(&schema()), false);
        assert!(applies.contains(&"motion") && !applies.contains(&"max_fps"));
        assert!(effective.contains_key("motion") && !effective.contains_key("max_fps"));
        let (applies, _) = layer(None, false);
        assert!(applies.contains(&"hw") && !applies.contains(&"motion"));
        let (applies, effective) = layer(Some(&schema()), true);
        let takes = ["model_path", "input_size", "conf_threshold", "roi_motion"];
        assert_eq!(applies, takes);
        assert_eq!(effective["conf_threshold"], 0.5);
        let software = PipelineConfig {
            software_detect: true,
            ..Default::default()
        };
        let d = Detection::layer(&software, &models, Some(&schema()), PLAIN, own.clone());
        assert_eq!(d.applies, takes, "a server with no GPU");
        // From the zm-next whose `detect_onnx` has them.
        let mut newer = schema();
        newer["properties"]["max_fps"] = json!({"type": "number"});
        newer["properties"]["still_after"] = json!({"type": "number"});
        let limited = Around {
            fps_limit: Some(3.0),
            ..PLAIN
        };
        let d = Detection::layer(&software, &models, Some(&newer), limited, Settings::new());
        assert_eq!(d.effective["max_fps"], 3.0);
        assert_eq!(d.effective["still_after"], 30);
    }

    /// A person's own value wins, and an older detector isn't sent it.
    #[test]
    fn how_often_something_must_be_seen_is_a_setting() {
        let models = Models::new(&PipelineConfig::default(), Vec::new());
        let mut newer = schema();
        newer["properties"]["confirm_looks"] =
            json!({"type": "integer", "minimum": 1, "maximum": 10});
        let own = map(json!({"confirm_looks": 1}));
        assert_eq!(problems(&own, &newer), []);
        assert_eq!(problems(&own, &schema())[0].path, "confirm_looks");
        let wrong = map(json!({"confirm_looks": 11}));
        assert_eq!(problems(&wrong, &newer)[0].path, "confirm_looks");
        for software_detect in [false, true] {
            let cfg = PipelineConfig {
                software_detect,
                ..Default::default()
            };
            let layer = |schema: &Value, own: &Settings| {
                Detection::layer(&cfg, &models, Some(schema), PLAIN, own.clone()).effective
            };
            assert_eq!(layer(&newer, &own)["confirm_looks"], 1);
            assert_eq!(layer(&newer, &Settings::new())["confirm_looks"], 3);
            assert!(!layer(&schema(), &own).contains_key("confirm_looks"));
            assert!(!layer(&schema(), &Settings::new()).contains_key("confirm_looks"));
        }
    }

    #[test]
    fn a_second_stream_is_any_but_the_first() {
        let picks = |v: Value| wants_second_stream(&map(json!({ "stream_filter": v })));
        assert!(picks(json!([1])));
        assert!(!picks(json!([0])) && !picks(json!([])));
        assert!(!wants_second_stream(&Settings::new()));
    }

    const PLAIN: Around = Around {
        monitor_id: 1,
        fps_limit: None,
        masked: false,
        second_stream: false,
    };

    #[test]
    fn a_model_brings_the_settings_that_suit_it() {
        use super::onnx_info::fake;
        let dir = tempfile::tempdir().unwrap();
        for (name, bytes) in [
            ("default", fake::d_fine()),
            ("tiny", fake::yolox(416)),
            ("yolo", fake::yolo26("")),
        ] {
            std::fs::write(dir.path().join(format!("{name}.onnx")), bytes).unwrap();
        }
        let mut cfg = PipelineConfig {
            model_path: dir.path().join("default.onnx"),
            ..Default::default()
        };
        let schema = json!({"properties": {"model_format": {}}});
        let runs = |cfg: &PipelineConfig, schema: Option<&Value>, settings: Value| {
            let names = ["tiny", "yolo", "gone"].map(|n| (n.to_string(), format!("{n}.onnx")));
            let models = Models::new(cfg, names.to_vec());
            let d = Detection::layer(cfg, &models, schema, PLAIN, map(settings));
            let get = |key| d.effective.get(key).cloned().unwrap_or_default();
            json!([
                get("input_size"),
                get("conf_threshold"),
                get("model_format")
            ])
        };
        let new = Some(&schema);
        assert_eq!(runs(&cfg, new, json!({})), json!([640, 0.5, "d_fine"]));
        let tiny = json!({"model_path": "tiny"});
        assert_eq!(runs(&cfg, new, tiny.clone()), json!([416, 0.5, "yolox"]));
        let yolo = json!({"model_path": "yolo"});
        assert_eq!(runs(&cfg, new, yolo), json!([640, 0.35, "nms_free"]));
        // An older zm-next doesn't have the format.
        assert_eq!(runs(&cfg, None, json!({})), json!([640, 0.5, null]));
        // A person's own choice wins, for a monitor and for the server.
        let own = json!({"conf_threshold": 0.25});
        assert_eq!(runs(&cfg, new, own), json!([640, 0.25, "d_fine"]));
        let gone = json!({"model_path": "gone", "input_size": 320, "model_format": "yolox"});
        assert_eq!(runs(&cfg, new, gone), json!([640, 0.5, "d_fine"]));
        cfg.detect_conf_threshold = Some(0.3);
        assert_eq!(runs(&cfg, new, json!({})), json!([640, 0.3, "d_fine"]));
        assert_eq!(runs(&cfg, new, tiny), json!([416, 0.5, "yolox"]));
    }

    /// A stored graph that names no model runs the server's, whichever that is
    /// then, so it can't hold what suits today's.
    #[test]
    fn a_graph_holds_nothing_the_servers_model_brought() {
        use super::onnx_info::fake;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("default.onnx"), fake::d_fine()).unwrap();
        std::fs::write(dir.path().join("tiny.onnx"), fake::yolox(416)).unwrap();
        let mut cfg = PipelineConfig {
            model_path: dir.path().join("default.onnx"),
            ..Default::default()
        };
        let schema = json!({"properties": {"model_format": {}}});
        let graph = |cfg: &PipelineConfig, settings: Value| {
            let models = Models::new(cfg, vec![("tiny".into(), "tiny.onnx".into())]);
            let d = Detection::layer(cfg, &models, Some(&schema), PLAIN, map(settings));
            let mut out = d.for_graph();
            out.remove("roi_motion");
            out.remove("hw");
            Value::Object(out)
        };
        assert_eq!(graph(&cfg, json!({})), json!({}));
        assert_eq!(
            graph(&cfg, json!({"conf_threshold": 0.5})),
            json!({"conf_threshold": 0.5}),
            "somebody's own"
        );
        assert_eq!(
            graph(&cfg, json!({"model_path": "tiny"})),
            json!({"model_path": {"$model": "tiny"}, "model_format": "yolox",
                   "input_size": 416, "conf_threshold": 0.5})
        );
        cfg.detect_conf_threshold = Some(0.3);
        let configured = graph(&cfg, json!({}));
        assert_eq!(configured, json!({"conf_threshold": 0.3}));
    }

    #[test]
    fn a_model_brings_its_input_size_along() {
        use super::onnx_info::fake::picture_model;
        use std::path::Path;
        let dir = tempfile::tempdir().unwrap();
        let cfg = PipelineConfig {
            model_path: dir.path().join("default.onnx"),
            ..Default::default()
        };
        for (file, side) in [("default", None), ("small", Some(320)), ("any", None)] {
            let file = dir.path().join(format!("{file}.onnx"));
            std::fs::write(file, picture_model(side, None)).unwrap();
        }
        let names = ["small", "any", "gone"];
        let registered = names.map(|n| (n.to_string(), format!("{n}.onnx")));
        let models = Models::new(&cfg, registered.to_vec());
        let sizes = |settings: Value| {
            let d = Detection::layer(&cfg, &models, None, PLAIN, map(settings));
            (d.effective["input_size"].clone(), d.for_worker())
        };
        let (size, worker) = sizes(json!({"model_path": "small"}));
        assert_eq!(size, 320);
        let file = worker["model_path"].as_str().unwrap();
        assert!(Path::new(file).ends_with("small.onnx"), "{file}");
        assert_eq!(sizes(json!({"model_path": "any"})).0, 640);
        assert_eq!(
            sizes(json!({"model_path": "any", "input_size": 960})).0,
            960
        );
        // Gone since it was chosen: back to the server's, with its size.
        let (size, worker) = sizes(json!({"model_path": "gone", "input_size": 960}));
        assert_eq!(size, 640);
        assert_eq!(worker["model_path"], json!(cfg.model_path));

        let wrong = |settings: Value| -> Vec<String> {
            let found = Detection::conflicts(&map(settings), &models, &Value::Null, false);
            found.into_iter().map(|e| e.path).collect()
        };
        assert_eq!(
            wrong(json!({"model_path": "small", "input_size": 640})),
            ["input_size"]
        );
        assert!(wrong(json!({"model_path": "small", "input_size": 320})).is_empty());
        assert!(wrong(json!({"input_size": 960, "stream_filter": [0]})).is_empty());
        assert_eq!(wrong(json!({"model_path": "gone"})), ["model_path"]);
        assert_eq!(wrong(json!({"stream_filter": [1]})), ["stream_filter"]);
    }

    #[test]
    fn a_model_that_finds_outlines_is_found_among_the_others() {
        use super::onnx_info::fake::{picture_model, with_outputs};
        let dir = tempfile::tempdir().unwrap();
        let cfg = PipelineConfig {
            model_path: dir.path().join("default.onnx"),
            ..Default::default()
        };
        let coco = Some("{0: 'person', 1: 'bicycle'}");
        let write = |name: &str, bytes| std::fs::write(dir.path().join(name), bytes).unwrap();
        write("default.onnx", picture_model(Some(640), coco));
        write("pose.onnx", picture_model(Some(640), coco));
        let names = ["pose", "seg"].map(|n| (n.to_string(), format!("{n}.onnx")));
        let models = Models::new(&cfg, names.to_vec());
        let none = Settings::new();
        assert!(outliner(&models, &cfg.model_path, &none).is_none());

        write("seg.onnx", with_outputs(Some(320), coco, &[3, 4]));
        let found = outliner(&models, &cfg.model_path, &none).unwrap();
        assert_eq!((found.name.as_str(), found.same_classes), ("seg", true));
        assert_eq!(found.info.input_size, Some(320));
        write("default.onnx", picture_model(None, Some("{0: 'deer'}")));
        let found = outliner(&models, &cfg.model_path, &none).unwrap();
        assert!(!found.same_classes);
    }

    /// A class filter goes by number, so it only moves to a model that is known
    /// to number its classes the same way.
    #[test]
    fn a_class_filter_moves_between_models_that_are_known_to_agree() {
        use super::onnx_info::fake::{d_fine, picture_model, with_outputs, yolox};
        use crate::migration::upstream::zm_1_39_17::COCO;
        let names: Vec<String> = (0..)
            .zip(COCO)
            .map(|(i, n)| format!("{i}: '{n}'"))
            .collect();
        let coco = format!("{{{}}}", names.join(", "));
        let dir = tempfile::tempdir().unwrap();
        let same = |file: &str, detector: Vec<u8>, seg_names: Option<&str>| {
            let detector_file = dir.path().join(file);
            std::fs::write(&detector_file, detector).unwrap();
            let seg = with_outputs(Some(320), seg_names, &[3, 4]);
            std::fs::write(dir.path().join("seg.onnx"), seg).unwrap();
            let cfg = PipelineConfig {
                model_path: detector_file.clone(),
                ..Default::default()
            };
            let models = Models::new(&cfg, vec![("seg".into(), "seg.onnx".into())]);
            let found = outliner(&models, &detector_file, &Settings::new());
            found.unwrap().same_classes
        };
        let coco = Some(coco.as_str());
        assert!(same("d_fine_s.onnx", d_fine(), coco));
        assert!(same("yolox_s.onnx", yolox(640), coco));
        // Someone's own D-FINE may find anything.
        assert!(!same("mine.onnx", d_fine(), coco));
        assert!(!same("d_fine_s.onnx", d_fine(), Some("{0: 'deer'}")));
        // Two files that say nothing agree on nothing.
        assert!(!same("d_fine_s.onnx", d_fine(), None));
        assert!(!same("other.onnx", picture_model(Some(640), None), None));
    }

    /// D-FINE's 0.5 is not YOLO-seg's 0.5, but a person's is what they asked for.
    #[test]
    fn outlines_are_left_out_only_when_they_would_ignore_zones() {
        use crate::entity::sea_orm_active_enums::Units;
        let zone = |coords| pipeline::tests::zone_model(Units::Percent, ZoneType::Active, coords);
        let half = [zone("0,0 50,0 50,100 0,100")];
        let whole = [zone("0,0 100,0 100,100 0,100")];
        let lost = |software_detect, zones: &[zones::Model], have: &[&str]| {
            let cfg = PipelineConfig {
                software_detect,
                ..Default::default()
            };
            outlines_lose_zones(&cfg, zones, |kind| have.contains(&kind))
        };
        assert!(lost(false, &half, &[]));
        assert!(!lost(false, &whole, &[]));
        assert!(!lost(false, &half, &["detect_onnx", "detect_seg"]));
        // Without a GPU an older detector has no zones to lose.
        assert!(!lost(true, &half, &[]));
        assert!(lost(true, &half, &["detect_onnx"]));
    }

    #[test]
    fn only_a_confidence_someone_chose_goes_to_the_outlines_model() {
        use super::onnx_info::fake::{d_fine, with_outputs};
        let dir = tempfile::tempdir().unwrap();
        let cfg = PipelineConfig {
            model_path: dir.path().join("d_fine_s.onnx"),
            // For the model it stands next to.
            detect_conf_threshold: Some(0.7),
            ..Default::default()
        };
        std::fs::write(&cfg.model_path, d_fine()).unwrap();
        let seg = with_outputs(Some(320), None, &[3, 4]);
        std::fs::write(dir.path().join("seg.onnx"), seg).unwrap();
        let models = Models::new(&cfg, vec![("seg".into(), "seg.onnx".into())]);
        let confidence = |settings: Value| {
            let found = outliner(&models, &cfg.model_path, settings.as_object().unwrap());
            found.unwrap().conf_threshold
        };
        assert_eq!(confidence(json!({})), 0.35);
        assert_eq!(confidence(json!({"conf_threshold": 0.6})), 0.6);
    }
}
