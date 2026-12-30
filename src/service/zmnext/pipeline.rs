//! Generates a zm-next worker pipeline JSON from a Monitor row and its Zones.
//!
//! zm-next consumes a recursive plugin tree — `{id, kind, cfg, children}` under
//! a top-level `{name, root, plugins}` — and never reads the database itself;
//! zm-api is the sole DB reader and hands the worker a fully-resolved pipeline
//! in-memory over the worker's stdin (`--pipeline -`), so the config — camera
//! credentials included — never lands on disk. The shape is a
//! `capture_rtsp_multi` root with
//! `decode_detect`, `store`, and (optionally) `output_mqtt` as **siblings**
//! under it. `store` is zm-next's merged recorder (it folded the old
//! `store_filesystem` + `store_event` into one mode-switched plugin); it hangs
//! off `capture` — not under `decode_detect` — so it records the captured main
//! stream rather than the detector's substream (triggers reach it over
//! zm-next's process-global event bus regardless of tree position). A monitor
//! with a `SecondPath` has that captured too, to detect on
//! ([`wants_sub_stream`]).
//!
//! The Monitor's `Path` column may hold a full RTSP URL with credentials
//! embedded. [`split_url_credentials`] strips any userinfo so the worker
//! receives a credential-free `url` plus separate `username`/`password` fields,
//! keeping secrets out of logs and any persisted form. ZoneMinder Zones are
//! translated into a best-effort `zones` array on the detect stage (polygon
//! points + pixel thresholds); evolution is additive, so unknown keys are
//! harmless.
//!
//! The generator works on small plain inputs ([`ZoneSpec`]) rather than the
//! `monitors`/`zones` entities directly, so it is fully unit-testable; the thin
//! [`zone_specs_from_models`] mapper bridges the SeaORM models at the call site.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::vision;
use crate::configure::zmnext::PipelineConfig;
use crate::entity::sea_orm_active_enums::{Analysing, CheckMethod, Recording, Units, ZoneType};
use crate::entity::zones;

/// Split any RTSP userinfo out of `url`, returning `(clean_url, credentials)`.
/// The returned credentials are percent-decoded (raw); the clean URL preserves
/// everything else verbatim (scheme, host, port, path, query) — deliberately
/// done with plain string slicing rather than a URL parser so RTSP query params
/// (e.g. `?transportmode=mcast`) are not normalized or re-encoded. Returns
/// `(url, None)` when there is no `scheme://` or no userinfo.
pub fn split_url_credentials(url: &str) -> (String, Option<(String, String)>) {
    let Some(scheme_end) = url.find("://") else {
        return (url.to_string(), None);
    };
    let host_start = scheme_end + 3;
    let rest = &url[host_start..];
    // The authority ends at the first '/', '?' or '#'; userinfo is everything
    // before the last '@' within it.
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let Some(at) = authority.rfind('@') else {
        return (url.to_string(), None);
    };
    let userinfo = &authority[..at];
    let (user_enc, pass_enc) = match userinfo.split_once(':') {
        Some((u, p)) => (u, p),
        None => (userinfo, ""),
    };
    let decode = |s: &str| {
        urlencoding::decode(s)
            .map(|c| c.into_owned())
            .unwrap_or_else(|_| s.to_string())
    };
    let clean = format!("{}{}", &url[..host_start], &rest[at + 1..]);
    (clean, Some((decode(user_enc), decode(pass_enc))))
}

/// Recording mode for the merged `store` plugin, derived from the monitor's
/// `Recording` and `Analysing` settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreMode {
    /// No recording at all: live view and detection only. The generated
    /// pipeline omits the `store` plugin entirely.
    None,
    /// Gapless segment recording (what `Function` called `Record`).
    Continuous,
    /// Triggered pre/post-roll clips only (`Modect`, `Nodect`).
    Event,
    /// Continuous segments that also note what triggered in them, in the same
    /// file (`Mocord`).
    Both,
}

impl StoreMode {
    /// ZoneMinder 1.37 split `Function` into `Capturing`, `Analysing` and
    /// `Recording`, and its capture process has read only those since.
    pub fn from_monitor(recording: &Recording, analysing: &Analysing) -> Self {
        match (recording, analysing) {
            (Recording::None, _) => StoreMode::None,
            (Recording::OnMotion, _) => StoreMode::Event,
            (Recording::Always, Analysing::None) => StoreMode::Continuous,
            (Recording::Always, Analysing::Always) => StoreMode::Both,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            StoreMode::None => "none",
            StoreMode::Continuous => "continuous",
            StoreMode::Event => "event",
            StoreMode::Both => "both",
        }
    }

    /// Whether this mode emits a `store` node at all.
    pub fn records(self) -> bool {
        !matches!(self, StoreMode::None)
    }

    fn records_continuous(self) -> bool {
        matches!(self, StoreMode::Continuous | StoreMode::Both)
    }

    fn records_events(self) -> bool {
        matches!(self, StoreMode::Event | StoreMode::Both)
    }
}

/// What the generated pipeline looks for in the video. Only the default
/// pipeline follows this; a stored graph says for itself what it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Analysis {
    /// `Analysing` is `None`: decode nothing, just capture (and record).
    Off,
    /// Object detection.
    Detect,
    /// Object detection plus the stages motion synopsis is rendered from.
    Synopsis,
}

impl Analysis {
    pub fn from_monitor(analysing: &Analysing, synopsis: bool) -> Self {
        match (analysing, synopsis) {
            (Analysing::None, _) => Analysis::Off,
            (Analysing::Always, false) => Analysis::Detect,
            (Analysing::Always, true) => Analysis::Synopsis,
        }
    }
}

/// A ZoneMinder zone reduced to what a zm-next zone-consumer needs.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ZoneSpec {
    pub name: String,
    /// Raw `Coords` string ("x1,y1 x2,y2 ...").
    pub coords: String,
    /// ZoneMinder zone type carried through verbatim ("Active"/"Inclusive"/
    /// "Exclusive"/"Preclusive") — zm-next's `zones` plugin understands these. See
    /// the type→ROI reinterpretation note in `docs/ZMNEXT_PROVISIONING_PLAN.md`.
    pub zm_type: String,
    pub min_pixel_threshold: Option<u16>,
    pub max_pixel_threshold: Option<u16>,
    /// `coords` are 0-100 of the frame (`Zones.Units = 'Percent'`, what
    /// ZoneMinder 1.37 and later store), not pixels.
    pub percent: bool,
    /// The same polygon as 0-100 of the frame, when it is known: as stored
    /// for a percent zone, or worked out from the monitor's size for a
    /// pixel zone. `decode_detect` gets this form, because it scales percent
    /// to the frame it decodes, which need not be the monitor's size (#321).
    pub percent_coords: Option<String>,
    /// The row's id and other limits, in pixels, by ZoneMinder's column names, for
    /// the `zones` plugin.
    pub limits: serde_json::Map<String, Value>,
}

/// Map a ZoneMinder `ZoneType` to the string the zm-next `zones` plugin expects.
fn zone_type_str(t: &ZoneType) -> &'static str {
    match t {
        ZoneType::Active => "Active",
        ZoneType::Inclusive => "Inclusive",
        ZoneType::Exclusive => "Exclusive",
        ZoneType::Preclusive => "Preclusive",
        ZoneType::Inactive => "Inactive",
        ZoneType::Privacy => "Privacy",
    }
}

/// Reduce SeaORM zone models to [`ZoneSpec`]s. The generator routes `Privacy`
/// zones to a `privacy_mask` stage ([`privacy_regions`]) and the rest to the
/// `zones`/detect stage. An Inactive zone is one of the rest: nothing inside it
/// counts, so leaving it out would raise the alarms it is there to stop.
///
/// Percent coordinates become pixels of the `width` x `height` frame here,
/// because the `zones` plugin reads pixels only. With no frame size known (0)
/// they stay percent. `decode_detect` and `privacy_mask` get the percent form
/// wherever it is known ([`detect_zones`], [`privacy_regions`]).
pub fn zone_specs_from_models(zones: &[zones::Model], width: u32, height: u32) -> Vec<ZoneSpec> {
    zones
        .iter()
        .map(|z| {
            let percent = matches!(z.units, Units::Percent);
            let sized = width > 0 && height > 0;
            let coords = if percent && sized {
                percent_to_pixels(&z.coords, width, height)
            } else {
                z.coords.clone()
            };
            let percent_coords = if percent {
                Some(z.coords.clone())
            } else if sized {
                Some(pixels_to_percent(&z.coords, width, height))
            } else {
                None
            };
            let area = if percent {
                polygon_area(&parse_coords(&coords))
            } else {
                100.0 // the limits are pixel counts already
            };
            let limits = zone_limits(z, area);
            ZoneSpec {
                name: z.name.clone(),
                coords,
                zm_type: zone_type_str(&z.r#type).to_string(),
                min_pixel_threshold: z.min_pixel_threshold,
                max_pixel_threshold: z.max_pixel_threshold,
                percent: percent && !sized,
                percent_coords,
                limits,
            }
        })
        .collect()
}

/// A zone row's id and limits by ZoneMinder's column names. ZoneMinder keeps
/// the pixel limits of a percent zone as a share of its area (`Zone::Build`);
/// `area` turns them into pixels. Unset ones are left to the plugin's defaults.
fn zone_limits(z: &zones::Model, area: f64) -> serde_json::Map<String, Value> {
    use rust_decimal::prelude::ToPrimitive;
    let pixels = |v: Option<rust_decimal::Decimal>| {
        v.and_then(|d| d.to_f64())
            .map(|v| json!((v.max(0.0) * area / 100.0).round() as u64))
    };
    let check = match z.check_method {
        CheckMethod::AlarmedPixels => "AlarmedPixels",
        CheckMethod::FilteredPixels => "FilteredPixels",
        CheckMethod::Blobs => "Blobs",
    };
    [
        ("Id", Some(json!(z.id))),
        ("CheckMethod", Some(json!(check))),
        ("MinAlarmPixels", pixels(z.min_alarm_pixels)),
        ("MaxAlarmPixels", pixels(z.max_alarm_pixels)),
        ("FilterX", z.filter_x.map(|v| json!(v))),
        ("FilterY", z.filter_y.map(|v| json!(v))),
        ("MinFilterPixels", pixels(z.min_filter_pixels)),
        ("MaxFilterPixels", pixels(z.max_filter_pixels)),
        ("MinBlobPixels", pixels(z.min_blob_pixels)),
        ("MaxBlobPixels", pixels(z.max_blob_pixels)),
        ("MinBlobs", z.min_blobs.map(|v| json!(v))),
        ("MaxBlobs", z.max_blobs.map(|v| json!(v))),
    ]
    .into_iter()
    .filter_map(|(k, v)| Some((k.to_string(), v?)))
    .collect()
}

/// Area of a polygon (the shoelace formula).
fn polygon_area(points: &[[f64; 2]]) -> f64 {
    let next = points.iter().cycle().skip(1);
    let twice: f64 = points
        .iter()
        .zip(next)
        .map(|([x1, y1], [x2, y2])| x1 * y2 - x2 * y1)
        .sum();
    twice.abs() / 2.0
}

/// Rewrite a percent `Coords` string as whole pixels of the frame.
fn percent_to_pixels(coords: &str, width: u32, height: u32) -> String {
    parse_coords(coords)
        .into_iter()
        .map(|[x, y]| {
            let px = (x / 100.0 * f64::from(width)).round();
            let py = (y / 100.0 * f64::from(height)).round();
            format!("{px},{py}")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Rewrite a pixel `Coords` string as percentages of the frame, to two
/// decimals as ZoneMinder stores them.
fn pixels_to_percent(coords: &str, width: u32, height: u32) -> String {
    parse_coords(coords)
        .into_iter()
        .map(|[x, y]| {
            let px = x / f64::from(width) * 100.0;
            let py = y / f64::from(height) * 100.0;
            format!("{px:.2},{py:.2}")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Build the pipeline JSON document for one monitor.
///
/// * `source_url` — the **credential-free** capture RTSP URL (the monitor's
///   `Path` with any userinfo stripped, via [`split_url_credentials`]).
/// * `username` / `password` — RTSP credentials delivered as separate fields so
///   they never appear in the (logged/persisted) URL. Empty ⇒ omitted; the
///   capture plugin composes a transient credentialed URL only at open time.
/// * `mode` — recording mode for the merged `store` plugin.
/// * `analysis` — what the pipeline looks for ([`Analysis`]).
/// * `events_root` — media root the `store` plugin writes under. **Must be on
///   the same filesystem as the directory zm-api hands back in
///   `assign_recording`**, because the worker renames the in-progress file into
///   that directory with an open fd (a cross-fs target fails and the clip keeps
///   the worker's own name).
// Builder-style generator: each parameter is an independent, named pipeline
// input. Bundling them into a struct would not improve clarity here.
#[allow(clippy::too_many_arguments)]
pub fn generate_pipeline(
    monitor_id: u32,
    source_url: &str,
    username: &str,
    password: &str,
    zones: &[ZoneSpec],
    cfg: &PipelineConfig,
    mode: StoreMode,
    events_root: &Path,
    analysis: Analysis,
) -> Value {
    // Privacy zones can't be masked on a passthrough recording (store records the
    // compressed capture). When any are present, switch to a transcode topology so
    // the mask reaches detection, live, AND the stored clip.
    let Ok(privacy) = privacy_regions(zones) else {
        return capture_only(monitor_id, source_url, username, password, cfg);
    };
    if !privacy.is_empty() {
        return build_privacy_transcode_pipeline(
            monitor_id,
            source_url,
            username,
            password,
            cfg,
            mode,
            events_root,
            zones,
            privacy,
            analysis,
        );
    }
    let synopsis = analysis == Analysis::Synopsis;

    let mut detect_cfg = Value::Object(super::detection::defaults(cfg, None, Default::default()));
    detect_cfg["model_path"] = json!(cfg.model_path.to_string_lossy());
    let zone_specs = detect_zones(zones);
    if !zone_specs.is_empty() {
        detect_cfg["zones"] = Value::Array(zone_specs);
    }

    // The merged `store` plugin (zm-next folded store_filesystem + store_event
    // into one). Common keys always; segment / event keys only for the modes
    // that use them. Every segment and every clip is one ZM event and runs the
    // id-assignment handshake.
    // `store` and `output_mqtt` are siblings of `decode_detect` under `capture`,
    // not children of it: in zm-next, EVENTs (triggers, assign_recording) flow
    // on a process-global bus regardless of tree position, while tree position
    // only decides which FRAMES a plugin sees. `store` must record the captured
    // (main) stream, so it hangs off `capture`; were it under `decode_detect` it
    // would record whatever that stage is fed (the low-res substream).
    let mut capture_children = Vec::new();
    if analysis != Analysis::Off && cfg.software_detect {
        capture_children.push(software_detector(cfg, zones, None));
    } else if analysis != Analysis::Off {
        capture_children.push(json!({
            "id": "detect",
            "kind": "decode_detect",
            "cfg": detect_cfg,
            "queue_depth": 2,
        }));
    }
    let synopsis = synopsis.then(|| synopsis_nodes(monitor_id));
    // `StoreMode::None` records nothing — omit the store node.
    if mode.records() {
        let mut nodes = capture_children.clone();
        nodes.extend(synopsis.iter().flatten().cloned());
        let store = build_store_node(monitor_id, cfg, mode, events_root, &nodes);
        capture_children.push(store);
    }
    capture_children.extend(synopsis.into_iter().flatten());
    if let Some((host, port)) = mqtt_host_port(cfg.mqtt_url.as_deref()) {
        capture_children.push(json!({
            "id": "notify",
            "kind": "output_mqtt",
            "cfg": { "host": host, "port": port, "base_topic": "zm-next" },
            "queue_depth": 8,
        }));
    }

    let capture = build_capture_node(
        source_url,
        username,
        password,
        &cfg.rtsp_transport,
        capture_children,
    );
    pipeline_doc(monitor_id, capture)
}

/// The synopsis ingredient stages (#128) that need no other model, as zm-next's
/// `pipelines/synopsis_smoke.template.json` lays them out, with cfg keys from
/// the plugins' schemas:
///
/// * `review_export` samples object cutouts from **decoded RGB** frames, so it
///   sits under its own `decode_ffmpeg(rgb24)`; on each event clip it writes
///   the cutouts and the latest plate under the event and emits 0x0306
///   `review_assets`. (Under `capture` it was fed compressed packets and
///   produced nothing.)
/// * The outlines it cuts along come from [`outline_objects`], on a server that has
///   a model for them.
/// * Background plates come from `motion_pixel_diff`'s `plate_export`, behind
///   a `decode_ffmpeg(gray)`.
///
/// Both need the decoded frame size, and `motion_pixel_diff` a plate
/// directory; [`fill_monitor_frame`] sets those when the pipeline is composed,
/// so a graph seeded or stored before they were known still gets them.
fn synopsis_nodes(monitor_id: u32) -> [Value; 2] {
    [
        json!({
            "id": "decode_review",
            "kind": "decode_ffmpeg",
            "cfg": { "output_format": "rgb24" },
            "queue_depth": 4,
            "children": [{
                "id": "review",
                "kind": "review_export",
                "cfg": { "monitor_id": monitor_id },
                "queue_depth": 4,
            }],
        }),
        json!({
            "id": "decode_plates",
            "kind": "decode_ffmpeg",
            "cfg": { "output_format": "gray" },
            "queue_depth": 4,
            "children": [{
                "id": PLATES,
                "kind": "motion_pixel_diff",
                "cfg": { "monitor_id": monitor_id, "plate_export": true, "plate_refresh_secs": 120 },
                "queue_depth": 4,
            }],
        }),
    ]
}

/// Let `outliner` find the objects of a pipeline with the synopsis stages, in
/// place of its detector: synopsis cuts objects out by their outlines, and
/// `review_export` takes only what a `tracker` has given a number. One model does
/// both, as in zm-next's `pipelines/synopsis_smoke.template.json`, since a second
/// detector would double the work. It always runs on the processor, so it gets the
/// gate of [`software_detector`] above it, which keeps it idle on a still picture,
/// and the detector's zones. A pipeline of any other shape is left alone, and then this gives `false`.
///
/// `model` is the model as `doc` takes it, a path or a `{"$model": name}`.
pub fn outline_objects(
    doc: &mut Value,
    outliner: &super::detection::Outliner,
    model: Value,
    cfg: &PipelineConfig,
) -> bool {
    let stages = |nodes: &mut Vec<Value>| {
        let detects = |n: &Value| n["kind"] == "decode_detect" || is_detectors_decoder(n);
        let Some(at) = nodes.iter().position(detects) else {
            return false;
        };
        let Some(review) = nodes.iter().position(|n| {
            n["kind"] == "decode_ffmpeg" && n["children"][0]["kind"] == "review_export"
        }) else {
            return false;
        };
        let own_stages = |n: &Value| n["kind"] == "detect_onnx";
        let detector = first_node(&nodes[at], &own_stages).unwrap_or(&nodes[at]);
        let gated = match first_node(&nodes[at], &is_detector_gate) {
            Some(gate) => cfg_value(gate, "gate"),
            None => cfg_value(detector, "roi_motion"),
        };
        let gated = gated.cloned().unwrap_or(json!(true));
        let mut seg = json!({
            "model_path": model,
            // The mask rides in the detection event the tracker passes on.
            "event_type": "detection",
            "emit_soft_mask": true,
            "soft_mask_max_edge": 64,
            // It runs on nothing else yet.
            "ep": if cfg_value(detector, "hw") == Some(&json!("coreml")) { "coreml" } else { "cpu" },
            "conf_threshold": outliner.conf_threshold,
        });
        if let Some(side) = outliner.info.input_size {
            seg["input_size"] = json!(side);
        }
        if let Some(names) = &outliner.info.class_names {
            seg["class_names"] = json!(names);
        }
        if let Some(classes) = cfg_value(detector, "class_filter").filter(|_| outliner.same_classes)
        {
            seg["class_filter"] = classes.clone();
        }
        if let Some(zones) = cfg_value(detector, "zones") {
            seg["zones"] = zones.clone();
        }
        let mut stage = detector_gate(
            cfg,
            json!({
                "id": detector["id"],
                "kind": "detect_seg",
                "cfg": seg,
                "queue_depth": 1,
                "children": [{
                    "id": "track",
                    "kind": "tracker",
                    "cfg": { "iou_threshold": 0.3, "max_age": 30, "min_hits": 3 },
                    "queue_depth": 2,
                }],
            }),
        );
        set_cfg(&mut stage, "gate", gated);
        let Some(children) = nodes[review]["children"].as_array_mut() else {
            return false;
        };
        children.insert(0, stage);
        nodes.remove(at);
        true
    };

    let capture = doc["plugins"][0]["kind"] == "capture_rtsp_multi";
    let nodes = if capture {
        doc.pointer_mut("/plugins/0/children")
    } else {
        doc.get_mut("plugins")
    };
    nodes.and_then(Value::as_array_mut).is_some_and(stages)
}

/// The stage that decodes pictures for [`add_vision`] and for nothing else.
const VISION_DECODER: &str = "decode_vision";

/// The longest side of the pictures a vision model gets. More costs more to send
/// and to look at, and a sentence about the picture gets no better from it.
const VISION_SIDE: u32 = 960;

fn looks(node: &Value) -> bool {
    node["kind"] == vision::DESCRIBE || node["kind"] == vision::REVIEW
}

/// Add the stages that describe and review events to a pipeline zm-api makes.
/// Gives `false`, and adds nothing, when it has no detector to set them off or no
/// place where the privacy zones are masked.
///
/// They work on decoded pictures, so they go where the detector gets its own.
/// `decode_detect` decodes for itself, so beside that they get a decoder. A review
/// follows an object by the detector's boxes and has to see the same stream in the
/// same size, so there both use the camera's main one.
pub fn add_vision(doc: &mut Value, plan: &vision::Plan) -> bool {
    let masked = has_kind(&doc["plugins"][0], "privacy_mask");
    let tracked = has_kind(&doc["plugins"][0], "tracker");
    let mut stages = Vec::new();
    if let Some(cfg) = &plan.describe {
        stages.push(json!({
            "id": "describe", "kind": vision::DESCRIBE, "cfg": cfg, "queue_depth": 2,
        }));
    }
    if let Some(cfg) = &plan.review {
        if !tracked {
            stages.push(json!({
                "id": "track", "kind": "tracker", "cfg": {}, "queue_depth": 2,
            }));
        }
        stages.push(json!({
            "id": "alerts", "kind": "alert_policy", "cfg": {}, "queue_depth": 2,
        }));
        stages.push(json!({
            "id": "review_events", "kind": vision::REVIEW, "cfg": cfg, "queue_depth": 2,
        }));
    }
    let Some(nodes) = doc
        .pointer_mut("/plugins/0/children")
        .and_then(Value::as_array_mut)
    else {
        return false;
    };

    let synopsis = |n: &Value| n["children"][0]["kind"] == "review_export";
    let decoder = nodes.iter().position(is_detectors_decoder);
    if let Some(at) = decoder.or_else(|| nodes.iter().position(synopsis)) {
        let mut place = &mut nodes[at];
        if masked {
            if place["children"][0]["kind"] != "privacy_mask" {
                return false;
            }
            place = &mut place["children"][0];
        }
        let children = place["children"].as_array_mut();
        children.map(|c| c.extend(stages)).is_some()
    } else if let Some(at) = nodes.iter().position(|n| n["kind"] == "decode_detect") {
        if masked {
            return false;
        }
        let mut cfg = json!({ "output_format": "rgb24" });
        if plan.review.is_some() {
            cfg["stream_filter"] = json!([MAIN_STREAM]);
            set_cfg(&mut nodes[at], "stream_filter", json!([MAIN_STREAM]));
        }
        nodes.push(json!({
            "id": VISION_DECODER, "kind": "decode_ffmpeg", "cfg": cfg, "queue_depth": 4,
            "children": stages,
        }));
        true
    } else {
        false
    }
}

/// Have the detector's gate look at the same points of a picture that is `times`
/// as large, so that it takes the same work and notices the same things.
fn widen_gate(node: &mut Value, times: f64) {
    /// `motion_gate`'s own.
    const DOWNSCALE: f64 = 4.0;
    if is_detector_gate(node) {
        let step = (DOWNSCALE * times).round();
        set_cfg(node, "downscale", json!(step as u32));
    }
    let children = node.get_mut("children").and_then(Value::as_array_mut);
    for child in children.into_iter().flatten() {
        widen_gate(child, times);
    }
}

/// Whether a monitor's zones keep any part of the picture from raising an
/// alarm. ZoneMinder gives a new monitor one zone that covers it all.
pub fn zones_restrict(zones: &[zones::Model]) -> bool {
    let whole = |z: &zones::Model| {
        matches!(z.units, Units::Percent)
            && polygon_area(&parse_coords(&z.coords)) >= 0.99 * 100.0 * 100.0
    };
    let adds = |z: &zones::Model| matches!(z.r#type, ZoneType::Active | ZoneType::Inclusive);
    let open = zones.iter().all(adds) && zones.iter().any(whole);
    !(zones.is_empty() || open)
}

/// What only the monitor knows about a pipeline made for it.
pub struct MonitorFrame {
    pub monitor_id: u32,
    /// The size of the main stream's pictures, 0 when unknown.
    pub width: u32,
    pub height: u32,
    pub plate_dir: PathBuf,
    /// Where `lpr` keeps its log, for a graph that asks for one.
    pub plate_log_dir: PathBuf,
    pub snapshot_dir: PathBuf,
    /// The monitor runs a stored graph, not the generated pipeline.
    pub stored: bool,
    /// `RecordAudio`.
    pub record_audio: bool,
    /// The installed `store` can record without the sound it gets.
    pub store_can_leave_sound_out: bool,
}

/// Whether `node` decodes the pictures for zm-api's own [`software_detector`].
fn is_detectors_decoder(node: &Value) -> bool {
    node["kind"] == "decode_ffmpeg" && any_node(node, &is_detector_gate)
}

/// The `input_size` of the detector below `node`.
fn model_side(node: &Value) -> u32 {
    let below = || {
        let children = node["children"].as_array().into_iter().flatten();
        children.map(model_side).max()
    };
    cfg_value(node, "input_size")
        .and_then(Value::as_u64)
        .and_then(|side| u32::try_from(side).ok())
        .or_else(below)
        .filter(|side| *side > 0)
        .unwrap_or(640)
}

/// The size to decode a camera's pictures at for a model that looks at `side`
/// pixels: no bigger than it uses, and in the camera's shape. A camera whose size
/// isn't known yet is taken for a wide one; the detector finds things all the
/// same, a little squashed when it isn't.
fn detector_picture(camera: Option<(u32, u32)>, side: u32) -> (u32, u32) {
    let (width, height) = camera.unwrap_or((1920, 1080));
    let longest = width.max(height);
    if longest <= side {
        return (width, height);
    }
    let fit = |length: u32| {
        let halved = f64::from(length) * f64::from(side) / f64::from(longest) / 2.0;
        (halved.round() as u32).max(1) * 2
    };
    (fit(width), fit(height))
}

/// The size of a stage's pictures, `None` when unknown.
type Size = Option<(u32, u32)>;

/// The size of the pictures a `decode_ffmpeg` makes from pictures of size
/// `main` in the main stream. `None` when it decodes another stream.
fn decoded_size(node: &Value, main: Size, streams: usize) -> Size {
    let scale = cfg_value(node, "scale").and_then(Value::as_str);
    let side = |s: &str| s.parse().ok().filter(|side| *side > 0);
    match scale.unwrap_or("orig") {
        "720p" => return Some((1280, 720)),
        scale => {
            if let Some((w, h)) = scale.split_once('x') {
                if let (Some(w), Some(h)) = (side(w), side(h)) {
                    return Some((w, h));
                }
            }
        }
    }
    let stream = cfg_value(node, "stream_filter")
        .and_then(|ids| ids.get(0))
        .and_then(Value::as_u64);
    match stream {
        Some(MAIN_STREAM) => main,
        None if streams < 2 => main,
        _ => None,
    }
}

/// How many streams of the camera the pipeline reads.
fn stream_count(doc: &Value) -> usize {
    doc.pointer("/plugins/0/cfg/streams")
        .and_then(Value::as_array)
        .map_or(1, Vec::len)
}

/// Give the stages of a pipeline what only the monitor knows: the size of the
/// pictures they get, their directories, and the name `output_mqtt` gives the
/// broker (which drops a client when another connects by the same name). A size
/// or name already set in the graph is kept, a directory never is.
pub fn fill_monitor_frame(doc: &mut Value, monitor: &MonitorFrame) {
    /// Whether a `kind` stage has to be told the size of its pictures. The
    /// `lpr` and `privacy_mask` stages find it out themselves.
    fn needs_size(kind: &str, stored: bool) -> bool {
        match kind {
            "review_export" | "motion_pixel_diff" | "detect_seg" => true,
            "lpr" | "privacy_mask" => false,
            "motion_gate" | "detect_onnx" | "encode_ffmpeg" => true,
            vision::DESCRIBE | vision::REVIEW => true,
            _ => stored && super::graph::may_set(kind, "frame_width"),
        }
    }

    fn walk(
        node: &mut Value,
        size: Size,
        main: Size,
        streams: usize,
        own_size: bool,
        monitor: &MonitorFrame,
    ) {
        let kind = node["kind"].as_str().unwrap_or_default().to_string();
        let is_unset = |node: &Value, key: &str| {
            cfg_value(node, key).is_none_or(|v| v.as_u64().unwrap_or(0) == 0)
        };
        // The one stage zm-next won't start without a size. 0: not known.
        let size_or_none = size.or((kind == "review_export").then_some((0, 0)));
        if let Some((width, height)) = size_or_none.filter(|_| needs_size(&kind, monitor.stored)) {
            for (key, side) in [("frame_width", width), ("frame_height", height)] {
                if is_unset(node, key) {
                    set_cfg(node, key, json!(side));
                }
            }
        }
        match kind.as_str() {
            "store_snapshot" => set_cfg(node, "root", json!(monitor.snapshot_dir)),
            // The recording and the socket take their sound from the encoder too.
            "encode_ffmpeg" if is_own_encoder(node) => {
                let kept_out = monitor.store_can_leave_sound_out || !has_kind(node, "store");
                if monitor.record_audio || kept_out {
                    set_cfg(node, "output_audio", json!(true));
                }
            }
            // Only when it is off, since an older store doesn't know the setting.
            "store" if !monitor.record_audio => {
                set_cfg(node, "record_audio", json!(false));
            }
            "motion_pixel_diff" if cfg_value(node, "plate_export") == Some(&json!(true)) => {
                set_cfg(node, "plate_dir", json!(monitor.plate_dir));
            }
            "lpr" => {
                let log = cfg_value(node, "log_dir") == Some(&json!(true));
                if let Some(cfg) = node.get_mut("cfg").and_then(Value::as_object_mut) {
                    cfg.remove("log_dir");
                }
                if log {
                    set_cfg(node, "log_dir", json!(monitor.plate_log_dir));
                }
            }
            "output_mqtt" => {
                let name = cfg_value(node, "client_id").and_then(Value::as_str);
                if name.is_none_or(str::is_empty) {
                    let name = format!("zm-next-{}", monitor.monitor_id);
                    set_cfg(node, "client_id", json!(name));
                }
            }
            _ => {}
        }
        // The synopsis (not `own_size`) cuts its pictures out by the detector's
        // boxes, so there the detector keeps the size of the main stream.
        if own_size && is_detectors_decoder(node) && cfg_value(node, "scale").is_none() {
            let (mut width, mut height) = detector_picture(main, model_side(node));
            if any_node(node, &looks) {
                let detectors = width;
                (width, height) = detector_picture(main, model_side(node).max(VISION_SIDE));
                if width > detectors {
                    widen_gate(node, f64::from(width) / f64::from(detectors));
                }
            }
            set_cfg(node, "scale", json!(format!("{width}x{height}")));
        }
        if node["id"] == VISION_DECODER && !monitor.stored {
            let (width, height) = if has_kind(node, vision::REVIEW) {
                // As large as the detector's boxes are for.
                main.unwrap_or((1920, 1080))
            } else {
                detector_picture(main, VISION_SIDE)
            };
            set_cfg(node, "scale", json!(format!("{width}x{height}")));
        }
        // The synopsis stages do nothing without a size, and need to have the same.
        if !own_size && main.is_none() && kind == "decode_ffmpeg" {
            let own =
                |n: &Value| n["kind"] == "review_export" || makes_plates(n) || is_detector_gate(n);
            if any_node(node, &own) && cfg_value(node, "scale").is_none() {
                set_cfg(node, "scale", json!("1920x1080"));
            }
        }
        // An encoder has to know the size beforehand, so its pictures are made that
        // size, whatever the camera sends.
        if kind == "decode_ffmpeg" && any_node(node, &is_own_encoder) {
            let (width, height) = main.unwrap_or_else(|| {
                tracing::warn!(
                    "monitor {} has privacy zones and no known size, so it is recorded at \
                     1920x1080. Set its width and height to the camera's",
                    monitor.monitor_id
                );
                (1920, 1080)
            });
            set_cfg(
                node,
                "scale",
                json!(format!("{}x{}", width & !1, height & !1)),
            );
        }
        let size = match kind.as_str() {
            "decode_ffmpeg" => decoded_size(node, main, streams),
            _ => size,
        };
        let children = node.get_mut("children").and_then(Value::as_array_mut);
        for child in children.into_iter().flatten() {
            walk(child, size, main, streams, own_size, monitor);
        }
    }

    let main = (monitor.width > 0 && monitor.height > 0).then_some((monitor.width, monitor.height));
    let streams = stream_count(doc);
    let own_size = !any_node(&doc["plugins"][0], &|n| n["kind"] == "review_export");
    let plugins = doc.get_mut("plugins").and_then(Value::as_array_mut);
    for node in plugins.into_iter().flatten() {
        walk(node, main, main, streams, own_size, monitor);
    }
}

/// The processing part of the generated pipeline, which a monitor with no
/// stored graph runs: everything but the capture and `store` nodes and the
/// monitor's zones, which [`compose_pipeline`] adds to a stored graph anyway.
/// A starting point for the operator's own graph.
/// Returns `{ "plugins": [ <processing node>, ... ] }`.
pub fn default_processing_graph(cfg: &PipelineConfig, analysis: Analysis) -> Value {
    // Reuse the default generator (single source of truth) with throwaway
    // capture/store inputs, then keep only the processing children.
    let full = generate_pipeline(
        0,
        "",
        "",
        "",
        &[],
        cfg,
        StoreMode::Continuous,
        Path::new(""),
        analysis,
    );
    let mut processing: Vec<Value> = full
        .get("plugins")
        .and_then(|p| p.get(0))
        .and_then(|c| c.get("children"))
        .and_then(Value::as_array)
        .map(|children| {
            children
                .iter()
                .filter(|n| n.get("kind").and_then(Value::as_str) != Some("store"))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    // Leaving the model out means the configured one, and a graph names models
    // by their registered names, never by path. What suits the model goes too.
    fn without_model(node: &mut Value) {
        if let Some(cfg) = node.get_mut("cfg").and_then(Value::as_object_mut) {
            for key in ["model_path", "input_size", "conf_threshold"] {
                cfg.remove(key);
            }
        }
        let children = node.get_mut("children").and_then(Value::as_array_mut);
        children.into_iter().flatten().for_each(without_model);
    }
    processing.iter_mut().for_each(without_model);
    json!({ "plugins": processing })
}

/// The graph a monitor with none stored runs, so that storing it changes nothing
/// but its zones: with the monitor's detector settings, and the stream its
/// detector looks at. `sub_stream`: the worker opens the camera's second stream.
pub fn monitor_processing_graph(
    cfg: &PipelineConfig,
    analysis: Analysis,
    detection: &super::detection::Detection,
    sub_stream: bool,
) -> Value {
    let mut graph = default_processing_graph(cfg, analysis);
    let mut settings = detection.for_graph();
    // A stored graph gets the second stream only if it asks for it.
    let generated = json!({"plugins": [{"children": graph["plugins"].clone()}]});
    if sub_stream
        && detection.applies.contains(&"stream_filter")
        && !settings.contains_key("stream_filter")
        && wants_sub_stream(&generated, false)
    {
        settings.insert("stream_filter".into(), json!([SUB_STREAM]));
    }
    if sub_stream && wants_sub_stream(&generated, false) {
        let nodes = graph["plugins"].as_array_mut().into_iter().flatten();
        for node in nodes.filter(|node| is_detectors_decoder(node)) {
            set_cfg(node, "stream_filter", json!([SUB_STREAM]));
        }
    }
    set_detection(&mut graph, &settings);
    if let Some(outliner) = &detection.outliner {
        // Off when the monitor analyses nothing: then there is no detector either.
        let _ = outline_objects(
            &mut graph,
            outliner,
            json!({ "$model": outliner.name }),
            cfg,
        );
    }
    graph
}

/// Compose a worker pipeline from a **stored processing graph** (the free graph)
/// plus the monitor-derived capture + store nodes. Capture/credentials and the
/// `store` recorder are always re-derived here (never persisted); the stored
/// graph supplies the processing plugins, which become `capture`'s children. ZM
/// `zones` are injected into any `zones` node in the graph (the motion-path
/// consumer) and any `decode_detect` node that has none of its own; object-path
/// rules (`analytics_rules`) are configured in the graph directly and left
/// untouched.
///
/// The graph should already be validated ([`super::graph::validate_graph`]);
/// returns `None` if it has no `plugins` array so the caller can fall back to
/// [`generate_pipeline`].
#[allow(clippy::too_many_arguments)]
pub fn compose_pipeline(
    monitor_id: u32,
    source_url: &str,
    username: &str,
    password: &str,
    graph_doc: &Value,
    zones: &[ZoneSpec],
    cfg: &PipelineConfig,
    mode: StoreMode,
    events_root: &Path,
) -> Option<Value> {
    let mut nodes: Vec<Value> = graph_doc.get("plugins")?.as_array()?.clone();
    let Ok(privacy) = privacy_regions(zones) else {
        let doc = capture_only(monitor_id, source_url, username, password, cfg);
        return Some(doc);
    };

    let given = MonitorZones {
        detect: detect_zones(zones),
        rows: zones_plugin_rows(zones),
        privacy,
    };
    for node in &mut nodes {
        inject_zone_config(node, &given);
    }

    // The recorder is composed from the monitor's settings, never stored.
    // `StoreMode::None` records nothing — omit the store node.
    let store = mode
        .records()
        .then(|| build_store_node(monitor_id, cfg, mode, events_root, &nodes));
    let mut encoded = None;
    if given.privacy.is_empty() {
        nodes.extend(store);
    } else {
        let taken = |id: u64| {
            let gives = |n: &Value| cfg_value(n, "output_stream_id") == Some(&json!(id));
            nodes.iter().any(|n| any_node(n, &gives))
        };
        let stream = (MASKED_STREAM..).find(|id| !taken(*id))?;
        for node in &mut nodes {
            mask_kept_pictures(node, &given.privacy, None);
        }
        nodes.push(encoded_video(stream, given.privacy, store));
        encoded = Some(stream);
    }

    let transport = &cfg.rtsp_transport;
    let mut capture = build_capture_node(source_url, username, password, transport, nodes);
    if let Some(stream) = encoded {
        capture["worker_stream"] = json!(stream);
    }
    Some(pipeline_doc(monitor_id, capture))
}

/// Whether `node` keeps or sends the pictures it gets.
fn keeps_pictures(node: &Value) -> bool {
    let on = |key| cfg_value(node, key).is_some_and(|v| *v != json!(false) && *v != json!(""));
    match node["kind"].as_str().unwrap_or_default() {
        "store_snapshot" | "review_export" | vision::DESCRIBE | vision::REVIEW => true,
        "lpr" => on("log_dir"),
        "motion_pixel_diff" => on("plate_export"),
        _ => false,
    }
}

/// Put the monitor's zones right above the stages of a stored graph that keep or
/// send pictures, and above its own masks. `gpu`: whether the pictures `node` gets
/// are on the GPU, `None` when it gets none. A mask drops those, so only what keeps
/// pictures goes below one then.
fn mask_kept_pictures(node: &mut Value, privacy: &[Value], gpu: Option<bool>) {
    let gpu = match node["kind"] == "decode_ffmpeg" {
        true => Some(cfg_value(node, "gpu_output") == Some(&json!(true))),
        false => gpu,
    };
    let Some(children) = node.get_mut("children").and_then(Value::as_array_mut) else {
        return;
    };
    let goes_below = |child: &Value| {
        gpu.is_some_and(|gpu| keeps_pictures(child) || (!gpu && child["kind"] == "privacy_mask"))
    };
    let (below, mut beside): (Vec<_>, Vec<_>) =
        std::mem::take(children).into_iter().partition(goes_below);
    for child in &mut beside {
        mask_kept_pictures(child, privacy, gpu);
    }
    if !below.is_empty() {
        beside.push(build_privacy_mask_node(privacy.to_vec(), below));
    }
    *children = beside;
}

/// Hide in [`encoded_video`] what the masks of a stored graph hide as well.
/// `width` and `height`: the size of the main stream's pictures, 0 when unknown.
/// `false` when an area can't be placed, because the size of its picture isn't
/// known.
pub fn hide_what_the_graph_hides(doc: &mut Value, width: u32, height: u32) -> bool {
    fn collect(node: &Value, size: Size, main: Size, streams: usize, out: &mut Vec<Option<Value>>) {
        let size = match node["kind"] == "decode_ffmpeg" {
            true => decoded_size(node, main, streams),
            false => size,
        };
        let areas = cfg_value(node, "regions").and_then(Value::as_array);
        for area in areas
            .into_iter()
            .flatten()
            .filter(|_| node["kind"] == "privacy_mask")
        {
            if cfg_value(node, "units") == Some(&json!("percent")) {
                out.push(Some(area.clone()));
                continue;
            }
            let percent = |point: &Value| {
                let (width, height) = size?;
                let part = |v: &Value, side: u32| Some(v.as_f64()? * 100.0 / f64::from(side));
                Some(point_json([
                    part(&point[0], width)?,
                    part(&point[1], height)?,
                ]))
            };
            let points = area.as_array().into_iter().flatten().map(percent);
            out.push(points.collect::<Option<Vec<_>>>().map(Value::from));
        }
        for child in node["children"].as_array().into_iter().flatten() {
            collect(child, size, main, streams, out);
        }
    }

    let main = (width > 0 && height > 0).then_some((width, height));
    let streams = stream_count(doc);
    let children = doc.pointer_mut("/plugins/0/children");
    let Some(children) = children.and_then(Value::as_array_mut) else {
        return true;
    };
    let Some(at) = children.iter().position(|n| any_node(n, &is_own_encoder)) else {
        return true;
    };
    let mut areas = Vec::new();
    for (_, node) in children.iter().enumerate().filter(|(i, _)| *i != at) {
        collect(node, main, main, streams, &mut areas);
    }
    let regions = children[at].pointer_mut("/children/0/cfg/regions");
    let Some(regions) = regions.and_then(Value::as_array_mut) else {
        return true;
    };
    let placed = areas.iter().all(Option::is_some);
    for area in areas.into_iter().flatten() {
        // Also the monitor's zones, which are above the graph's masks.
        if !regions.contains(&area) {
            regions.push(area);
        }
    }
    placed
}

/// Whether `node`, or a stage below it, listens for all of AudioSet's sounds.
fn names_every_sound(node: &Value) -> bool {
    let file = node["cfg"]["model_path"].as_str().map(Path::new);
    let model = file.filter(|_| node["kind"] == "audio_detect");
    model.is_some_and(|file| super::onnx_info::read(file).sound.is_some())
        || node["children"]
            .as_array()
            .is_some_and(|nodes| nodes.iter().any(names_every_sound))
}

/// Whether `node`, or a stage below it, has an `analytics_rules` rule for sounds.
fn has_sound_rule(node: &Value) -> bool {
    any_node(node, &|node| {
        let rules = cfg_value(node, "rules").and_then(Value::as_array);
        node["kind"] == "analytics_rules"
            && rules.is_some_and(|rules| rules.iter().any(|rule| rule["type"] == "sound"))
    })
}

/// Record on the sounds a rule names, not on every sound. A model that names
/// AudioSet's sounds always hears something, a passing car or a breeze, so beside
/// a `sound` rule the sounds don't count by themselves, unless the configuration
/// says otherwise. Without such a rule they are what a recording starts on, so
/// this comes once the rules a worker doesn't know are left out.
pub fn let_rules_pick_sounds(doc: &mut Value, cfg: &PipelineConfig) {
    let node = &mut doc["plugins"][0];
    if cfg.trigger_types != PipelineConfig::default().trigger_types
        || !names_every_sound(node)
        || !has_sound_rule(node)
    {
        return;
    }
    fn swap(node: &mut Value) {
        if node["kind"] == "store" {
            let types = node.pointer_mut("/cfg/trigger_types");
            let types = types.and_then(Value::as_array_mut).into_iter().flatten();
            for kind in types.filter(|kind| *kind == "audio_event") {
                *kind = json!("analytics");
            }
        }
        let children = node.get_mut("children").and_then(Value::as_array_mut);
        children.into_iter().flatten().for_each(swap);
    }
    swap(node);
}

/// The id of the `motion_gate` zm-api puts above its own detector, and how it
/// knows that one again in a stored graph.
const DETECTOR_GATE: &str = "detector_gate";

/// The id of the stage that makes the synopsis's background plates.
const PLATES: &str = "plates";

fn is_detector_gate(node: &Value) -> bool {
    node["kind"] == "motion_gate" && node["id"] == DETECTOR_GATE
}

/// The stage that makes the background plates of [`synopsis_nodes`].
fn makes_plates(node: &Value) -> bool {
    node["kind"] == "motion_pixel_diff" && node["id"] == PLATES
}

/// The first of `node` and the stages below it that passes `test`.
fn first_node<'a>(node: &'a Value, test: &dyn Fn(&Value) -> bool) -> Option<&'a Value> {
    if test(node) {
        return Some(node);
    }
    let children = node["children"].as_array().into_iter().flatten();
    children.into_iter().find_map(|n| first_node(n, test))
}

/// Whether `node`, or a stage below it, passes `test`.
fn any_node(node: &Value, test: &dyn Fn(&Value) -> bool) -> bool {
    first_node(node, test).is_some()
}

/// Whether a recording starts on what a detector finds. Movement the detector
/// finds nothing in then counts for nothing. Somebody who records on motion and
/// not on detections still gets that from the detector's gate.
fn detector_decides(cfg: &PipelineConfig) -> bool {
    let detections = ["detection", "tracked_detection"];
    cfg.trigger_types
        .iter()
        .any(|kind| detections.contains(&kind.as_str()))
}

/// Whether nothing reports motion but zm-api's own stages, for reasons of their
/// own: the detector's gate for every picture it lets through, and the one that
/// makes the synopsis's background plates. That is no reason to record.
fn only_own_stages_move(nodes: &[Value]) -> bool {
    let own = |node: &Value| is_detector_gate(node) || makes_plates(node);
    let reports = |node: &Value| {
        let kinds = ["motion_gate", "motion_pixel_diff", "motion_hybrid"];
        kinds.iter().any(|kind| node["kind"] == *kind) && !own(node)
            || cfg_value(node, "motion_events") == Some(&json!(true))
    };
    nodes.iter().any(|n| any_node(n, &own)) && !nodes.iter().any(|n| any_node(n, &reports))
}

/// Build the merged `store` recorder node for the monitor's recording mode.
/// `nodes`: the stages beside it, whose events start a recording.
fn build_store_node(
    monitor_id: u32,
    cfg: &PipelineConfig,
    mode: StoreMode,
    events_root: &Path,
    nodes: &[Value],
) -> Value {
    let mut store_cfg = json!({
        "mode": mode.as_str(),
        "root": events_root.to_string_lossy(),
        "monitor_id": monitor_id,
        "stream_filter": [0],
    });
    if mode.records_continuous() {
        store_cfg["max_secs"] = json!(cfg.segment_max_secs);
    }
    if mode.records_events() {
        store_cfg["pre_roll_sec"] = json!(cfg.pre_roll_sec);
        store_cfg["post_roll_sec"] = json!(cfg.post_roll_sec);
        store_cfg["max_buffer_sec"] = json!(cfg.max_buffer_sec);
        let mut types = cfg.trigger_types.clone();
        if detector_decides(cfg) && only_own_stages_move(nodes) {
            types.retain(|kind| kind != "motion");
        }
        store_cfg["trigger_types"] = json!(types);
    }
    json!({
        "id": "record",
        "kind": "store",
        "cfg": store_cfg,
        "queue_depth": 120,
    })
}

/// Build the `capture_rtsp_multi` node. Credentials ride as separate fields
/// (never baked into `url`); the capture plugin applies them as transient
/// userinfo only at `avformat_open_input` time.
fn build_capture_node(
    source_url: &str,
    username: &str,
    password: &str,
    rtsp_transport: &str,
    children: Vec<Value>,
) -> Value {
    let stream = stream_json(MAIN_STREAM, source_url, username, password, rtsp_transport);
    json!({
        "id": "capture",
        "kind": "capture_rtsp_multi",
        "cfg": { "streams": [stream] },
        "children": children,
    })
}

/// The pipeline of a monitor with a privacy zone that can't be placed
/// ([`privacy_regions`]): nothing looks at its pictures or keeps them.
fn capture_only(
    monitor_id: u32,
    source_url: &str,
    username: &str,
    password: &str,
    cfg: &PipelineConfig,
) -> Value {
    let transport = &cfg.rtsp_transport;
    let mut capture = build_capture_node(source_url, username, password, transport, vec![]);
    // Nothing makes that stream, so the socket has no video.
    capture["worker_stream"] = json!(MASKED_STREAM);
    pipeline_doc(monitor_id, capture)
}

/// The monitor's `Path`: recorded, and what the worker's socket carries.
pub(super) const MAIN_STREAM: u64 = 0;
/// The monitor's `SecondPath`.
const SUB_STREAM: u64 = 1;
/// The masked picture of a monitor with privacy zones, encoded again: recorded, and
/// what the worker's socket carries. It has a number of its own because the
/// camera's stream comes with other codec data.
const MASKED_STREAM: u64 = 100;

fn stream_json(id: u64, url: &str, username: &str, password: &str, transport: &str) -> Value {
    let mut stream = json!({
        "stream_id": id,
        "url": url,
        "transport": transport,
        "max_retry_attempts": -1,
    });
    if !username.is_empty() {
        stream["username"] = json!(username);
        stream["password"] = json!(password);
    }
    stream
}

fn takes_second_stream(node: &Value) -> bool {
    cfg_value(node, "stream_filter")
        .and_then(Value::as_array)
        .is_some_and(|ids| ids.contains(&json!(SUB_STREAM)))
}

/// Whether the detector was told to look at the second stream.
pub fn detects_on_second_stream(doc: &Value) -> bool {
    any_node(&doc["plugins"][0], &|node| {
        node["kind"] == "decode_detect" && takes_second_stream(node)
    })
}

/// Whether the worker should open the monitor's sub stream too, for `doc`.
///
/// The generated pipeline detects on it: zm-next's `decode_detect` takes the
/// camera's smallest stream when it isn't told which. Not where a
/// `decode_ffmpeg` would take the smallest as well: the masked picture that a
/// monitor with privacy zones records, and the synopsis stages, whose cutouts
/// must match the detector's outlines and the monitor's frame size, and a review
/// of events ([`add_vision`]).
///
/// A `stored` graph chose its stream when it was written, so it gets the sub
/// stream only if one of its nodes asks for it with `stream_filter`. So does a
/// generated pipeline whose detector was given a stream.
pub fn wants_sub_stream(doc: &Value, stored: bool) -> bool {
    use any_node as any;
    let Some(capture) = doc.pointer("/plugins/0") else {
        return false;
    };
    if stored {
        return any(capture, &takes_second_stream);
    }
    let takes_it = |node: &Value| {
        (node["kind"] == "decode_detect" || is_detectors_decoder(node))
            && (takes_second_stream(node)
                || cfg_value(node, "stream_filter")
                    .and_then(Value::as_array)
                    .is_none_or(Vec::is_empty))
    };
    // Describing a picture takes any stream.
    let describes = |node: &Value| node["id"] == VISION_DECODER && !has_kind(node, vision::REVIEW);
    let decodes = |node: &Value| {
        node["kind"] == "decode_ffmpeg" && !is_detectors_decoder(node) && !describes(node)
    };
    any(capture, &takes_it) && !any(capture, &decodes)
}

/// The monitor's `SecondPath`, if a worker can open it as a second stream. Only
/// RTSP: the capture plugin opens nothing else.
pub fn second_stream(monitor: &crate::entity::monitors::Model) -> Option<&str> {
    let second = monitor.second_path.as_deref()?.trim();
    let scheme = second.split_once("://")?.0;
    let main = monitor.path.as_deref().unwrap_or_default();
    (["rtsp", "rtsps"].contains(&scheme.to_ascii_lowercase().as_str())
        && split_url_credentials(second).0 != split_url_credentials(main).0)
        .then_some(second)
}

/// Have the capture open the sub stream beside the main one, and keep the main
/// one on the worker's socket, which carries one video stream.
pub fn add_sub_stream(
    doc: &mut Value,
    url: &str,
    username: &str,
    password: &str,
    rtsp_transport: &str,
) {
    let Some(capture) = doc.pointer_mut("/plugins/0") else {
        return;
    };
    if let Some(streams) = capture
        .pointer_mut("/cfg/streams")
        .and_then(Value::as_array_mut)
    {
        streams.push(stream_json(
            SUB_STREAM,
            url,
            username,
            password,
            rtsp_transport,
        ));
        if capture.get("worker_stream").is_none() {
            capture["worker_stream"] = json!(MAIN_STREAM);
        }
    }
}

/// Wrap a `capture` node in the top-level pipeline document.
fn pipeline_doc(monitor_id: u32, capture: Value) -> Value {
    json!({
        "name": format!("monitor_{monitor_id}"),
        "root": true,
        "plugins": [capture],
    })
}

/// A monitor's zones in the form each plugin that uses them takes.
struct MonitorZones {
    /// `decode_detect`'s `zones`.
    detect: Vec<Value>,
    /// The `zones` plugin's rows.
    rows: Vec<Value>,
    /// `privacy_mask`'s `regions`, in percent.
    privacy: Vec<Value>,
}

/// Recursively inject ZM zone config into the graph: detection zones into any
/// `zones` node, any `decode_detect` node without zones of its own and zm-api's own
/// detectors ([`detector_gate`]).
fn inject_zone_config(node: &mut Value, given: &MonitorZones) {
    match node.get("kind").and_then(Value::as_str) {
        Some("zones") if !given.rows.is_empty() => {
            // The plugin looks for a `zones` array inside this value.
            set_cfg(node, "zones", json!({ "zones": given.rows }));
        }
        Some("decode_detect") if !given.detect.is_empty() && cfg_value(node, "zones").is_none() => {
            set_cfg(node, "zones", json!(given.detect));
        }
        Some("motion_gate") if is_detector_gate(node) && !given.detect.is_empty() => {
            let children = node.get_mut("children").and_then(Value::as_array_mut);
            for child in children.into_iter().flatten() {
                let detects = child["kind"] == "detect_onnx" || child["kind"] == "detect_seg";
                if detects && cfg_value(child, "zones").is_none() {
                    set_cfg(child, "zones", json!(given.detect));
                }
            }
        }
        _ => {}
    }
    if let Some(children) = node.get_mut("children").and_then(Value::as_array_mut) {
        for child in children.iter_mut() {
            inject_zone_config(child, given);
        }
    }
}

fn has_kind(node: &Value, kind: &str) -> bool {
    node.get("kind").and_then(Value::as_str) == Some(kind)
        || node
            .get("children")
            .and_then(Value::as_array)
            .is_some_and(|c| c.iter().any(|n| has_kind(n, kind)))
}

/// A node's config is under `cfg`, or `config` in a graph written that way.
fn cfg_name(node: &Value) -> &'static str {
    if node.get("cfg").is_none() && node.get("config").is_some() {
        "config"
    } else {
        "cfg"
    }
}

fn cfg_value<'a>(node: &'a Value, key: &str) -> Option<&'a Value> {
    node.get(cfg_name(node))?.get(key)
}

/// Set one key of a node's config, creating the config if absent.
fn set_cfg(node: &mut Value, key: &str, value: Value) {
    let name = cfg_name(node);
    if let Some(cfg) = node
        .as_object_mut()
        .and_then(|obj| obj.entry(name).or_insert_with(|| json!({})).as_object_mut())
    {
        cfg.insert(key.to_string(), value);
    }
}

/// Detection zones as the `zones` plugin reads them: ZoneMinder's rows, in
/// pixels. A percent zone on a monitor with no size can't be, and is left out.
fn zones_plugin_rows(zones: &[ZoneSpec]) -> Vec<Value> {
    zones
        .iter()
        .filter(|z| z.zm_type != "Privacy" && !parse_coords(&z.coords).is_empty())
        .filter(|z| {
            if z.percent {
                tracing::warn!(
                    "zone {:?} is in percent and the monitor has no frame size, so motion \
                     detection ignores it. Set the monitor's width and height",
                    z.name
                );
            }
            !z.percent
        })
        .map(|z| {
            let mut row = z.limits.clone();
            row.insert("Name".into(), json!(z.name));
            row.insert("Type".into(), json!(z.zm_type));
            row.insert("Coords".into(), json!(z.coords));
            for (key, limit) in [
                ("MinPixelThreshold", z.min_pixel_threshold),
                ("MaxPixelThreshold", z.max_pixel_threshold),
            ] {
                if let Some(v) = limit {
                    row.insert(key.into(), json!(v));
                }
            }
            Value::Object(row)
        })
        .collect()
}

/// Inject shared-inference routing into a generated/composed pipeline document:
/// set `infer_endpoint` + `gpu_id` on every detect node that supports the remote
/// daemon (`decode_detect`, `detect_onnx`). Applied AFTER graph validation, so
/// these keys never live in a stored graph. No-op when there are no such detect
/// nodes. `roi_motion` is deliberately left as configured: the motion gate runs
/// locally on the worker and only motion-region crops are sent to the daemon, so
/// detection stays motion-gated (it must NOT be forced to whole-frame here).
pub fn inject_shared_inference(doc: &mut Value, endpoint: &str, gpu_id: u32) {
    fn walk(node: &mut Value, endpoint: &str, gpu_id: u32) {
        let kind = node.get("kind").and_then(Value::as_str).map(str::to_string);
        if matches!(kind.as_deref(), Some("decode_detect") | Some("detect_onnx")) {
            if let Some(obj) = node.as_object_mut() {
                let cfg = obj.entry("cfg").or_insert_with(|| json!({}));
                if let Some(c) = cfg.as_object_mut() {
                    c.insert(
                        "infer_endpoint".to_string(),
                        Value::String(endpoint.to_string()),
                    );
                    c.insert("gpu_id".to_string(), json!(gpu_id));
                }
            }
        }
        if let Some(children) = node.get_mut("children").and_then(Value::as_array_mut) {
            for child in children.iter_mut() {
                walk(child, endpoint, gpu_id);
            }
        }
    }
    if let Some(plugins) = doc.get_mut("plugins").and_then(Value::as_array_mut) {
        for p in plugins.iter_mut() {
            walk(p, endpoint, gpu_id);
        }
    }
}

/// Give the detector of a generated pipeline its settings, those it takes.
pub fn set_detection(doc: &mut Value, settings: &super::detection::Settings) {
    fn walk(node: &mut Value, settings: &super::detection::Settings) {
        let kind = node["kind"].as_str().unwrap_or_default().to_string();
        for (key, value) in settings {
            if key == "roi_motion" && kind != "decode_detect" {
                // Whether to look only when something moves, which here is up to
                // the stage above the detector.
                if is_detector_gate(node) {
                    set_cfg(node, "gate", value.clone());
                }
            } else if super::detection::applies(&kind, key) {
                set_cfg(node, key, value.clone());
            }
        }
        let children = node.get_mut("children").and_then(Value::as_array_mut);
        for child in children.into_iter().flatten() {
            walk(child, settings);
        }
        // A look at a still picture reports a parked car each time, unless the
        // detector knows what stands still.
        let knows_still =
            |n: &Value| cfg_value(n, "still_after").and_then(Value::as_f64) > Some(0.0);
        if is_detector_gate(node) && !any_node(node, &knows_still) {
            if let Some(cfg) = node.get_mut("cfg").and_then(Value::as_object_mut) {
                cfg.remove("probe_interval");
            }
        }
    }
    let plugins = doc.get_mut("plugins").and_then(Value::as_array_mut);
    for node in plugins.into_iter().flatten() {
        walk(node, settings);
    }
}

/// Whether [`inject_shared_inference`] gave this serialized pipeline a detector
/// on `zm-infer`. A stored graph can't hold the key itself.
pub fn uses_shared_inference(payload: &[u8]) -> bool {
    const KEY: &[u8] = b"\"infer_endpoint\"";
    payload.windows(KEY.len()).any(|w| w == KEY)
}

/// Turn detection [`ZoneSpec`]s into `decode_detect`'s zone JSON, excluding `Privacy`
/// zones (those drive `privacy_mask`, see [`privacy_regions`]) and dropping zones
/// whose polygon fails to parse.
fn translate_zones(zones: &[ZoneSpec]) -> Vec<Value> {
    zones
        .iter()
        .filter(|z| z.zm_type != "Privacy")
        .filter_map(|z| {
            let points = parse_coords(&z.coords);
            if points.is_empty() {
                return None;
            }
            let mut zone = json!({
                "name": z.name,
                "type": z.zm_type,
                "points": points.into_iter().map(point_json).collect::<Vec<_>>(),
            });
            // Left out when unset: the plugin's schema refuses a null.
            for (key, limit) in [
                ("min_pixel_threshold", z.min_pixel_threshold),
                ("max_pixel_threshold", z.max_pixel_threshold),
            ] {
                if let Some(v) = limit {
                    zone[key] = json!(v);
                }
            }
            if z.percent {
                zone["units"] = json!("percent");
            }
            Some(zone)
        })
        .collect()
}

/// Detection zones for `decode_detect`, in percent wherever the percent form
/// is known. The plugin scales percent to the frame it decodes, so the zone
/// stays in place when that frame is not the monitor's size: a sub stream, or
/// a `Monitors.Width`/`Height` that no longer matches the camera (#321).
fn detect_zones(zones: &[ZoneSpec]) -> Vec<Value> {
    let as_percent: Vec<ZoneSpec> = zones
        .iter()
        .map(|z| match &z.percent_coords {
            Some(coords) => ZoneSpec {
                coords: coords.clone(),
                percent: true,
                ..z.clone()
            },
            None => z.clone(),
        })
        .collect();
    translate_zones(&as_percent)
}

/// Turn `Privacy` [`ZoneSpec`]s into `privacy_mask` regions, each a polygon of
/// `[x, y]` points in percent. The plugin scales those to the frame it is fed, so
/// the mask stays in place when that frame is not the monitor's size (#321).
///
/// `Err` names a zone whose place in the picture isn't known: one in pixels on a
/// monitor with no size, or one with points that can't be read. Leaving that one
/// out would show what it hides.
pub fn privacy_regions(zones: &[ZoneSpec]) -> Result<Vec<Value>, String> {
    zones
        .iter()
        .filter(|z| z.zm_type == "Privacy")
        .map(|z| {
            let coords = z.percent_coords.as_deref();
            let points = coords.and_then(crate::service::polygon::parse_coords);
            let points = points.ok_or_else(|| z.name.clone())?;
            Ok(points.iter().map(|p| point_json([p.x, p.y])).collect())
        })
        .collect()
}

/// The privacy zones in percent of the picture, for a copy of a recording.
/// `None` when one of them can't be placed: the copy would show what it hides.
pub fn privacy_percent(zones: &[zones::Model], width: u32, height: u32) -> Option<Vec<Value>> {
    privacy_regions(&zone_specs_from_models(zones, width, height)).ok()
}

/// Build a `privacy_mask` node (PROCESS plugin on decoded frames) that blacks out
/// the given regions, with `children` hung beneath it.
fn build_privacy_mask_node(privacy: Vec<Value>, children: Vec<Value>) -> Value {
    json!({
        "id": "privacy",
        "kind": "privacy_mask",
        "cfg": { "mode": "black", "units": "percent", "regions": privacy },
        "queue_depth": 4,
        "children": children,
    })
}

/// `detect_onnx`'s name for the hardware `decode_detect` calls `hw`. It has no
/// `auto`, and loads no model when it is told to use a GPU that isn't there.
fn execution_provider(hw: &str, gpu_works: impl FnOnce() -> bool) -> &'static str {
    match hw {
        "auto" if cfg!(target_os = "macos") => "coreml",
        "auto" if gpu_works() => "cuda",
        "cuda" => "cuda",
        "metal" => "coreml",
        "openvino" => "openvino",
        _ => "cpu",
    }
}

/// Where zm-next's `detect_onnx` runs on this server, as its settings say it.
pub fn detector_hardware(cfg: &PipelineConfig) -> Value {
    let hw = match cfg.detect_hw.as_str() {
        // The server doesn't have the GPU it names.
        hw if cfg.software_detect && hw != "openvino" => "cpu",
        hw => hw,
    };
    let gpu_works = crate::configure::zmnext::nvidia_gpu_works;
    let mut out = json!({ "ep": execution_provider(hw, gpu_works) });
    if cfg.software_detect && hw == "openvino" {
        out["openvino_device"] = json!("CPU");
    }
    out
}

/// The gate above a detector on the processor, which keeps `detector` idle on a
/// still picture. It compares with the picture of some seconds ago as well, so that
/// somebody who is far away or slow is seen. A zm-next without that setting runs
/// without it ([`super::fit`]).
fn detector_gate(cfg: &PipelineConfig, detector: Value) -> Value {
    json!({
        "id": DETECTOR_GATE,
        "kind": "motion_gate",
        "cfg": {
            "gate": true,
            "background_seconds": 2,
            "motion_events": !detector_decides(cfg),
        },
        "queue_depth": 2,
        "children": [detector],
    })
}

/// The detector as stages of its own, where `decode_detect` can't be used:
/// `decode_ffmpeg → (privacy_mask →) motion_gate → detect_onnx`
/// ([`detector_gate`]). While something moves, the detector takes the newest
/// picture each time it is ready and the rest are dropped. On a processor it has
/// one thread, so a camera never takes much more than one core.
/// OpenVINO is somewhat faster there, but an older zm-next can't keep it from
/// taking every core, so that is only for who asks for it with `detect_hw`.
/// Recording goes before detecting when the processor can't do both.
/// [`fill_monitor_frame`] sets the size of the pictures.
fn software_detector(
    cfg: &PipelineConfig,
    zones: &[ZoneSpec],
    privacy: Option<Vec<Value>>,
) -> Value {
    let mut detect_cfg = detector_hardware(cfg);
    detect_cfg["model_path"] = json!(cfg.model_path.to_string_lossy());
    detect_cfg["low_priority"] = json!(true);
    if detect_cfg.get("openvino_device").is_some() {
        // Its own default, but OpenVINO only keeps to it when told.
        detect_cfg["threads"] = json!(1);
    }
    let zones = detect_zones(zones);
    if !zones.is_empty() {
        detect_cfg["zones"] = json!(zones);
    }
    let mut gate = detector_gate(
        cfg,
        json!({
            "id": "detect",
            "kind": "detect_onnx",
            "cfg": detect_cfg,
            "queue_depth": 1,
        }),
    );
    // A look now and then at a still picture. Only for a detector with
    // `still_after`: another reports a parked car each time.
    set_cfg(&mut gate, "probe_interval", json!(5));
    json!({
        "id": "decode_detector",
        "kind": "decode_ffmpeg",
        "cfg": { "output_format": "rgb24" },
        "queue_depth": 4,
        "children": [match privacy {
            Some(privacy) => build_privacy_mask_node(privacy, vec![gate]),
            None => gate,
        }],
    })
}

/// Build the pipeline of a monitor with `Privacy` zones, in two branches below the
/// capture: the detector ([`software_detector`]), and the video for the recording and
/// the worker's socket ([`encoded_video`]). Each decodes for itself, because
/// `detect_onnx` takes small rgb24 pictures and the encoder yuv420p ones of full size.
#[allow(clippy::too_many_arguments)]
fn build_privacy_transcode_pipeline(
    monitor_id: u32,
    source_url: &str,
    username: &str,
    password: &str,
    cfg: &PipelineConfig,
    mode: StoreMode,
    events_root: &Path,
    zones: &[ZoneSpec],
    privacy: Vec<Value>,
    analysis: Analysis,
) -> Value {
    let mut children = Vec::new();
    if analysis != Analysis::Off {
        children.push(software_detector(cfg, zones, Some(privacy.clone())));
    }
    let store = mode
        .records()
        .then(|| build_store_node(monitor_id, cfg, mode, events_root, &children));
    children.push(encoded_video(MASKED_STREAM, privacy, store));
    let mut capture = build_capture_node(
        source_url,
        username,
        password,
        &cfg.rtsp_transport,
        children,
    );
    capture["worker_stream"] = json!(MASKED_STREAM);
    pipeline_doc(monitor_id, capture)
}

/// How the ids start that only zm-api gives. A stored graph can't have one.
pub const OWN_ID: &str = "zm_api_";

/// The id of the encoder in [`encoded_video`], which tells it from one in a stored
/// graph.
const ENCODER: &str = "zm_api_encode_video";

/// Pictures from one keyframe to the next. A live view and a still picture start at a
/// keyframe, so a camera with 5 pictures a second must not make them wait long.
const KEYFRAME_EVERY: u32 = 20;

fn is_own_encoder(node: &Value) -> bool {
    node["kind"] == "encode_ffmpeg" && node["id"] == ENCODER
}

/// The camera's video encoded again from masked pictures, as `stream`:
/// `decode_ffmpeg → privacy_mask → encode_ffmpeg (→ store)`. The capture's
/// `worker_stream` names the same stream for the socket.
fn encoded_video(stream: u64, privacy: Vec<Value>, store: Option<Value>) -> Value {
    let store = store.map(|mut store| {
        store["cfg"]["stream_filter"] = json!([stream]);
        store
    });
    let encode = json!({
        "id": ENCODER,
        "kind": "encode_ffmpeg",
        "cfg": {
            "codec": "h264",
            "hwaccel": "none",
            "gop": KEYFRAME_EVERY,
            "output_stream_id": stream,
        },
        "queue_depth": 8,
        "children": store.into_iter().collect::<Vec<_>>(),
    });
    json!({
        "id": "decode_video",
        "kind": "decode_ffmpeg",
        "cfg": { "output_format": "yuv420p", "stream_filter": [MAIN_STREAM] },
        "queue_depth": 8,
        "children": [build_privacy_mask_node(privacy, vec![encode])],
    })
}

/// Whether [`encoded_video`] is to have the camera's sound.
pub fn encodes_sound(doc: &Value) -> bool {
    any_node(&doc["plugins"][0], &|n| {
        is_own_encoder(n) && n["cfg"]["output_audio"] == true
    })
}

/// Take [`encoded_video`] out of a pipeline for a worker that can't give it a stream
/// of its own. With `record` the recorder gets the camera's stream instead. `false`
/// when the pipeline has none.
pub fn leave_out_encoded_video(doc: &mut Value, record: bool) -> bool {
    let Some(capture) = doc.pointer_mut("/plugins/0").and_then(Value::as_object_mut) else {
        return false;
    };
    let Some(children) = capture.get_mut("children").and_then(Value::as_array_mut) else {
        return false;
    };
    let Some(at) = children.iter().position(|n| any_node(n, &is_own_encoder)) else {
        return false;
    };
    let mut branch = children.remove(at);
    let store = branch.pointer_mut("/children/0/children/0/children/0");
    if let (Some(store), true) = (store, record) {
        store["cfg"]["stream_filter"] = json!([MAIN_STREAM]);
        children.push(store.take());
    }
    capture.remove("worker_stream");
    true
}

/// Parse ZoneMinder's `Coords` string ("x1,y1 x2,y2 ...") into `[[x,y], ...]`.
///
/// Floats, because percent coordinates carry decimals ("12.50,30.00"). A
/// whole number still goes out as one, so pixel zones read as before.
fn parse_coords(coords: &str) -> Vec<[f64; 2]> {
    coords
        .split_whitespace()
        .filter_map(|pair| {
            let (x, y) = pair.split_once(',')?;
            Some([x.trim().parse().ok()?, y.trim().parse().ok()?])
        })
        .collect()
}

/// One point as JSON. A whole number goes out as an integer, so a pixel
/// zone is the same document it was before coordinates were floats.
fn point_json([x, y]: [f64; 2]) -> Value {
    fn num(v: f64) -> Value {
        if v.fract() == 0.0 && v.abs() < 1e15 {
            json!(v as i64)
        } else {
            json!(v)
        }
    }
    json!([num(x), num(y)])
}

/// Split an `mqtt://host:port` (or `host:port`) URL into host + port.
fn mqtt_host_port(url: Option<&str>) -> Option<(String, u16)> {
    let url = url?;
    let authority = url.strip_prefix("mqtt://").unwrap_or(url);
    let authority = authority.split('/').next().unwrap_or(authority);
    match authority.rsplit_once(':') {
        Some((host, port)) => Some((host.to_string(), port.parse().ok()?)),
        None => Some((authority.to_string(), 1883)),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::entity::sea_orm_active_enums::CheckMethod;
    use crate::service::zmnext::detection::Outliner;
    use crate::service::zmnext::onnx_info::ModelInfo;

    fn test_cfg() -> PipelineConfig {
        PipelineConfig {
            mqtt_url: None,
            ..PipelineConfig::default()
        }
    }

    #[test]
    fn inject_shared_inference_targets_detect_nodes_only() {
        let mut doc = json!({
            "plugins": [{
                "kind": "capture_rtsp_multi",
                "children": [
                    { "kind": "decode_detect", "cfg": { "roi_motion": true }, "children": [
                        { "kind": "tracker", "cfg": {} }
                    ]},
                    { "kind": "store", "cfg": {} }
                ]
            }]
        });
        inject_shared_inference(&mut doc, "/run/zm/zm_infer_gpu0.sock", 0);

        let det = &doc["plugins"][0]["children"][0];
        assert_eq!(det["cfg"]["infer_endpoint"], "/run/zm/zm_infer_gpu0.sock");
        assert_eq!(det["cfg"]["gpu_id"], 0);
        // roi_motion is left as configured (motion gating stays local on the worker).
        assert_eq!(det["cfg"]["roi_motion"], true);
        // Non-detect siblings/children are untouched.
        assert!(doc["plugins"][0]["children"][1]["cfg"]
            .get("infer_endpoint")
            .is_none());
        assert!(det["children"][0]["cfg"].get("infer_endpoint").is_none());
    }

    #[test]
    fn inject_shared_inference_generated_pipeline() {
        // The default generated pipeline (decode_detect under capture) gets routed.
        let doc_owned = generate_pipeline(
            7,
            "rtsp://cam/stream",
            "",
            "",
            &[],
            &test_cfg(),
            StoreMode::Continuous,
            Path::new("/tmp/events"),
            Analysis::Detect,
        );
        let mut doc = doc_owned;
        inject_shared_inference(&mut doc, "/run/zm/zm_infer_gpu0.sock", 0);
        // decode_detect hangs off capture as the first child (see generate_pipeline).
        let detect = &doc["plugins"][0]["children"][0];
        assert_eq!(detect["kind"], "decode_detect");
        assert_eq!(
            detect["cfg"]["infer_endpoint"],
            "/run/zm/zm_infer_gpu0.sock"
        );
    }

    #[test]
    fn hardware_goes_by_detect_onnxs_names() {
        let own = ["cpu", "coreml", "cuda", "dml", "directml", "openvino"];
        for hw in [
            "auto", "cpu", "cuda", "metal", "vaapi", "vulkan", "openvino",
        ] {
            assert!(own.contains(&execution_provider(hw, || true)), "{hw}");
        }
        let auto = |works| execution_provider("auto", || works);
        if cfg!(target_os = "macos") {
            assert_eq!(auto(false), "coreml");
        } else {
            assert_eq!((auto(true), auto(false)), ("cuda", "cpu"));
        }
    }

    fn on_processor() -> PipelineConfig {
        PipelineConfig {
            detect_hw: "cpu".into(),
            software_detect: true,
            ..test_cfg()
        }
    }

    fn made(cfg: &PipelineConfig, zones: &[ZoneSpec], analysis: Analysis) -> Value {
        generate_pipeline(
            7,
            "rtsp://cam/main",
            "",
            "",
            zones,
            cfg,
            StoreMode::Event,
            Path::new("/tmp/events"),
            analysis,
        )
    }

    fn find<'a>(node: &'a Value, kind: &str) -> Option<&'a Value> {
        if node["kind"] == kind {
            return Some(node);
        }
        let below = ["plugins", "children"].into_iter();
        below
            .flat_map(|key| node[key].as_array().into_iter().flatten())
            .find_map(|n| find(n, kind))
    }

    /// `decode_detect` needs a GPU. Without one zm-next has to decode the video
    /// and look at the pictures in stages of their own.
    #[test]
    fn a_server_without_a_gpu_detects_in_software() {
        let mut doc = made(&on_processor(), &[], Analysis::Detect);
        fill_monitor_frame(&mut doc, &frame(1920, 1080, false));
        assert!(!has_kind(&doc["plugins"][0], "decode_detect"), "{doc}");
        let decode = &doc["plugins"][0]["children"][0];
        assert_eq!(decode["kind"], "decode_ffmpeg");
        assert_eq!(decode["cfg"]["output_format"], "rgb24");
        assert_eq!(decode["cfg"]["scale"], "640x360", "what the model looks at");
        let gate = &decode["children"][0];
        assert_eq!(gate["kind"], "motion_gate");
        let detect = &gate["children"][0];
        assert_eq!(detect["kind"], "detect_onnx");
        assert_eq!(detect["cfg"]["ep"], "cpu");
        assert_eq!(detect["queue_depth"], 1, "it only looks at the newest one");
        for stage in [gate, detect] {
            assert_eq!(stage["cfg"]["frame_width"], 640);
            assert_eq!(stage["cfg"]["frame_height"], 360);
        }
        assert_eq!(doc["plugins"][0]["children"][1]["kind"], "store");
        assert!(!has_kind(
            &made(&on_processor(), &[], Analysis::Off),
            "motion_gate"
        ));
    }

    #[test]
    fn openvino_is_used_where_it_is_asked_for() {
        let ep = |hw: &str, software_detect| {
            let cfg = PipelineConfig {
                detect_hw: hw.into(),
                software_detect,
                ..test_cfg()
            };
            let detect = made(&cfg, &[privacy_zone()], Analysis::Detect);
            let cfg = find(&detect, "detect_onnx").unwrap()["cfg"].clone();
            json!([cfg["ep"], cfg["openvino_device"], cfg["threads"]])
        };
        assert_eq!(ep("openvino", true), json!(["openvino", "CPU", 1]));
        // zm-next's own default, an Intel GPU.
        assert_eq!(ep("openvino", false), json!(["openvino", null, null]));
        for hw in ["auto", "cpu", "cuda", "vaapi"] {
            assert_eq!(ep(hw, true), json!(["cpu", null, null]), "{hw}");
        }
    }

    /// The gate only spares the detector. Its own events are no reason to record.
    #[test]
    fn the_detectors_motion_gate_does_not_record() {
        let types = |doc: &Value| find(doc, "store").unwrap()["cfg"]["trigger_types"].clone();
        let without = json!(["detection", "audio_event", "tracked_detection"]);
        let doc = made(&on_processor(), &[], Analysis::Detect);
        assert_eq!(types(&doc), without);
        let masked = made(&test_cfg(), &[privacy_zone()], Analysis::Detect);
        assert_eq!(types(&masked), without);
        assert_eq!(
            types(&made(&test_cfg(), &[], Analysis::Detect)),
            json!(test_cfg().trigger_types)
        );

        // Storing the graph changes nothing. Somebody's own gate still counts.
        let stored = |graph: &Value| {
            let cfg = on_processor();
            compose_pipeline(
                7,
                "rtsp://c",
                "",
                "",
                graph,
                &[],
                &cfg,
                StoreMode::Event,
                Path::new("/e"),
            )
            .unwrap()
        };
        let mut graph = default_processing_graph(&on_processor(), Analysis::Detect);
        assert_eq!(types(&stored(&graph)), without);
        graph["plugins"][0]["children"][0]["id"] = json!("mine");
        assert_eq!(types(&stored(&graph)), json!(test_cfg().trigger_types));
    }

    /// The store takes an empty list for its own, which has everything in it.
    #[test]
    fn who_records_on_motion_alone_still_does() {
        for asked in [vec!["motion"], vec!["motion", "audio_event"]] {
            let cfg = PipelineConfig {
                trigger_types: asked.iter().map(|t| t.to_string()).collect(),
                ..on_processor()
            };
            let doc = made(&cfg, &[], Analysis::Detect);
            let store = find(&doc, "store").unwrap();
            assert_eq!(store["cfg"]["trigger_types"], json!(asked));
            let gate = find(&doc, "motion_gate").unwrap();
            assert_eq!(gate["cfg"]["motion_events"], true, "what it records on");
        }
        let doc = made(&on_processor(), &[], Analysis::Detect);
        assert_eq!(
            find(&doc, "motion_gate").unwrap()["cfg"],
            json!({"gate": true, "background_seconds": 2, "probe_interval": 5,
                   "motion_events": false})
        );
    }

    /// The detector on the processor looks where the monitor's zones say.
    #[test]
    fn the_software_detector_gets_the_zones() {
        let zones = zone_specs_from_models(
            &[
                zone_model(Units::Percent, ZoneType::Active, "0,0 50,0 50,50"),
                zone_model(Units::Percent, ZoneType::Privacy, "0,0 9,0 9,9"),
            ],
            1920,
            1080,
        );
        let mine = json!([{"name": "Z", "type": "Active", "units": "percent",
                           "points": [[0, 0], [50, 0], [50, 50]]}]);
        for cfg in [test_cfg(), on_processor()] {
            let doc = made(&cfg, &zones, Analysis::Detect);
            let detect = &find(&doc, "detect_onnx").unwrap()["cfg"];
            assert_eq!(detect["zones"], mine);
            assert_eq!(detect["low_priority"], true);
        }
        let graph = default_processing_graph(&on_processor(), Analysis::Detect);
        let stored = compose_pipeline(
            7,
            "",
            "",
            "",
            &graph,
            &zones[..1],
            &on_processor(),
            StoreMode::Event,
            Path::new("/e"),
        );
        let stored = stored.unwrap();
        assert_eq!(find(&stored, "detect_onnx").unwrap()["cfg"]["zones"], mine);
    }

    #[test]
    fn the_software_detector_can_be_stored() {
        let cfg = on_processor();
        let graph = default_processing_graph(&cfg, Analysis::Detect);
        crate::service::zmnext::graph::validate_graph(&graph).unwrap();
        let mut doc = compose_pipeline(
            7,
            "rtsp://cam/main",
            "",
            "",
            &graph,
            &[],
            &cfg,
            StoreMode::Event,
            Path::new("/tmp/events"),
        )
        .unwrap();
        find(&doc, "detect_onnx").unwrap();
        let mut direct = made(&cfg, &[], Analysis::Detect);
        for (doc, stored) in [(&mut doc, true), (&mut direct, false)] {
            set_detection(
                doc,
                &super::super::detection::Settings::from_iter([("model_path".into(), json!("m"))]),
            );
            fill_monitor_frame(doc, &frame(1280, 960, stored));
        }
        assert_eq!(doc, direct);
        assert_eq!(
            find(&doc, "decode_ffmpeg").unwrap()["cfg"]["scale"],
            "640x480"
        );
    }

    #[test]
    fn the_detectors_pictures_keep_the_cameras_shape() {
        assert_eq!(detector_picture(Some((1920, 1080)), 640), (640, 360));
        assert_eq!(detector_picture(Some((1080, 1920)), 640), (360, 640));
        assert_eq!(detector_picture(Some((2560, 1920)), 416), (416, 312));
        assert_eq!(detector_picture(Some((2688, 1520)), 640), (640, 362));
        assert_eq!(detector_picture(Some((352, 240)), 640), (352, 240));
        assert_eq!(detector_picture(None, 640), (640, 360), "not known yet");
    }

    fn privacy_zone() -> ZoneSpec {
        zone_specs_from_models(
            &[zone_model(
                Units::Percent,
                ZoneType::Privacy,
                "0,0 50,0 50,50",
            )],
            1920,
            1080,
        )
        .remove(0)
    }

    /// `detect_onnx` takes rgb24 pictures of the size it is told, no others.
    #[test]
    fn a_monitor_with_privacy_zones_detects_in_masked_pictures() {
        let mut doc = made(&test_cfg(), &[privacy_zone()], Analysis::Detect);
        fill_monitor_frame(&mut doc, &frame(1920, 1080, false));
        let branches = doc["plugins"][0]["children"].as_array().unwrap();
        let [detecting, recording] = &branches[..] else {
            panic!("{doc}")
        };
        assert_eq!(detecting["cfg"]["output_format"], "rgb24");
        assert_eq!(detecting["cfg"]["scale"], "640x360");
        let mask = &detecting["children"][0];
        assert_eq!(mask["kind"], "privacy_mask", "before anything looks at it");
        assert_eq!(mask["cfg"]["units"], "percent");
        let detect = find(mask, "detect_onnx").unwrap();
        assert_eq!(detect["cfg"]["frame_width"], 640);
        assert_eq!(recording["children"][0]["cfg"], mask["cfg"]);
        assert!(find(recording, "detect_onnx").is_none());

        // Pixels of a picture whose size nobody knows can't be placed on another.
        // So nothing is recorded, a zone in percent beside it or not.
        let pixels = zone_model(Units::Pixels, ZoneType::Privacy, "0,0 960,0 960,540");
        let percent = zone_model(Units::Percent, ZoneType::Privacy, "0,0 50,0 50,50");
        let broken = zone_model(Units::Percent, ZoneType::Privacy, "0,0 50,0 50;50 0,50");
        for models in [
            vec![pixels.clone()],
            vec![percent.clone(), pixels],
            vec![percent, broken],
        ] {
            let lost = zone_specs_from_models(&models, 0, 0);
            assert_eq!(privacy_regions(&lost), Err("Z".into()));
            let stored = compose_pipeline(
                7,
                "rtsp://cam/main",
                "",
                "",
                &json!({"plugins": [{"kind": "decode_detect"}]}),
                &lost,
                &test_cfg(),
                StoreMode::Event,
                Path::new("/tmp/events"),
            );
            for doc in [made(&test_cfg(), &lost, Analysis::Detect), stored.unwrap()] {
                assert_eq!(doc["plugins"][0]["children"], json!([]), "{doc}");
            }
        }
    }

    #[test]
    fn the_masked_recording_has_sound_when_the_monitor_records_it() {
        for (record_audio, sound) in [(true, json!(true)), (false, Value::Null)] {
            let mut doc = made(&test_cfg(), &[privacy_zone()], Analysis::Detect);
            let monitor = MonitorFrame {
                record_audio,
                ..frame(1920, 1080, false)
            };
            fill_monitor_frame(&mut doc, &monitor);
            let encode = &find(&doc, "encode_ffmpeg").unwrap()["cfg"];
            assert_eq!(encode["output_audio"], sound);
            // Nor does it have to be silent for a recorder that leaves the sound out.
            let monitor = MonitorFrame {
                store_can_leave_sound_out: true,
                ..monitor
            };
            fill_monitor_frame(&mut doc, &monitor);
            let encode = &find(&doc, "encode_ffmpeg").unwrap()["cfg"];
            assert_eq!(encode["output_audio"], true);
            // With no recording the sound is only heard live.
            let zone = [privacy_zone()];
            let (cfg, root) = (test_cfg(), Path::new("/e"));
            let (mode, off) = (StoreMode::None, Analysis::Off);
            let mut doc = generate_pipeline(7, "", "", "", &zone, &cfg, mode, root, off);
            fill_monitor_frame(&mut doc, &monitor);
            let encode = &find(&doc, "encode_ffmpeg").unwrap()["cfg"];
            assert_eq!(encode["output_audio"], true);
        }
    }

    /// The recorder takes the camera's sound by itself, with zones or without.
    #[test]
    fn a_recording_has_no_sound_when_the_monitor_records_none() {
        for zones in [vec![], vec![privacy_zone()]] {
            for (record_audio, sent) in [(true, Value::Null), (false, json!(false))] {
                let mut doc = made(&test_cfg(), &zones, Analysis::Detect);
                let monitor = MonitorFrame {
                    record_audio,
                    ..frame(1920, 1080, false)
                };
                fill_monitor_frame(&mut doc, &monitor);
                let store = &find(&doc, "store").unwrap()["cfg"];
                assert_eq!(store["record_audio"], sent, "{doc}");
            }
        }
    }

    /// What the worker's socket carries is what the recorder gets, and it is there
    /// for a monitor that records nothing as well.
    #[test]
    fn the_socket_carries_the_encoded_picture() {
        let zone = [privacy_zone()];
        let graph = json!({"plugins": [{"id": "d", "kind": "decode_detect", "cfg": {}}]});
        let modes = [
            StoreMode::None,
            StoreMode::Continuous,
            StoreMode::Event,
            StoreMode::Both,
        ];
        for mode in modes {
            let root = Path::new("/e");
            let cfg = test_cfg();
            let compose = |zones: &[ZoneSpec]| {
                compose_pipeline(7, "rtsp://c/m", "", "", &graph, zones, &cfg, mode, root).unwrap()
            };
            let generate = |zones: &[ZoneSpec], analysis| {
                generate_pipeline(7, "rtsp://c/m", "", "", zones, &cfg, mode, root, analysis)
            };
            for mut doc in [
                compose(&zone),
                generate(&zone, Analysis::Detect),
                generate(&zone, Analysis::Off),
            ] {
                let stored = doc_is_stored(&doc);
                fill_monitor_frame(&mut doc, &frame(1280, 720, stored));
                let capture = &doc["plugins"][0];
                let decode = capture["children"].as_array().unwrap().last().unwrap();
                assert_eq!(decode["cfg"]["scale"], "1280x720", "{doc}");
                assert_eq!(decode["cfg"]["stream_filter"], json!([MAIN_STREAM]));
                let mask = &decode["children"][0];
                assert_eq!(mask["kind"], "privacy_mask", "{doc}");
                let encode = &mask["children"][0];
                assert_eq!(encode["kind"], "encode_ffmpeg", "{doc}");
                assert_eq!(encode["cfg"]["output_stream_id"], capture["worker_stream"]);
                assert_eq!(encode["cfg"]["gop"], KEYFRAME_EVERY);
                let stores = encode["children"].as_array().unwrap();
                assert_eq!(stores.len(), usize::from(mode.records()), "{doc}");
                for store in stores {
                    let taken = &store["cfg"]["stream_filter"];
                    assert_eq!(taken, &json!([capture["worker_stream"]]));
                }
                let others = capture["children"].as_array().unwrap();
                assert!(others.iter().all(|n| n["kind"] != "store"), "{doc}");
                assert_eq!(control_errors(&doc), [], "{doc}");
            }
            for doc in [compose(&[]), generate(&[], Analysis::Detect)] {
                assert!(doc["plugins"][0].get("worker_stream").is_none(), "{doc}");
                assert!(find(&doc, "encode_ffmpeg").is_none());
            }
        }
    }

    /// A second stream beside it changes nothing about that, and neither does a
    /// graph that has an encoder already.
    #[test]
    fn the_socket_keeps_the_encoded_picture_beside_other_streams() {
        let graph = json!({"plugins": [
            {"kind": "decode_detect", "cfg": {"stream_filter": [1]}},
            {"kind": "decode_ffmpeg", "cfg": {}, "children": [
                {"kind": "encode_ffmpeg", "cfg": {"output_stream_id": 100}}]}]});
        let zone = [privacy_zone()];
        let root = Path::new("/e");
        let mode = StoreMode::Event;
        let doc = compose_pipeline(
            7,
            "rtsp://c/m",
            "",
            "",
            &graph,
            &zone,
            &test_cfg(),
            mode,
            root,
        );
        let mut doc = doc.unwrap();
        add_sub_stream(&mut doc, "rtsp://c/s", "", "", "tcp");
        let capture = &doc["plugins"][0];
        assert_eq!(capture["cfg"]["streams"].as_array().unwrap().len(), 2);
        assert_eq!(capture["worker_stream"], 101, "a number nobody else has");
        let own = capture["children"].as_array().unwrap().last().unwrap();
        let encode = find(own, "encode_ffmpeg").unwrap();
        assert_eq!(encode["cfg"]["output_stream_id"], 101);
    }

    /// Where the zones can't be placed there is no picture to encode, and none to
    /// carry.
    #[test]
    fn zones_nobody_can_place_leave_the_socket_empty() {
        let pixels = zone_model(Units::Pixels, ZoneType::Privacy, "0,0 960,0 960,540");
        let doc = made(
            &test_cfg(),
            &zone_specs_from_models(&[pixels], 0, 0),
            Analysis::Detect,
        );
        assert_eq!(doc["plugins"][0]["children"], json!([]));
        assert_eq!(doc["plugins"][0]["worker_stream"], MASKED_STREAM);
    }

    fn composed(graph: &Value, zones: &[ZoneSpec]) -> Value {
        let (cfg, root, mode) = (test_cfg(), Path::new("/e"), StoreMode::Event);
        compose_pipeline(7, "", "", "", graph, zones, &cfg, mode, root).unwrap()
    }

    /// What a stored pipeline keeps or sends gets the monitor's zones, right above
    /// that stage. The rest stays as it was stored.
    #[test]
    fn kept_pictures_of_a_stored_pipeline_have_the_zones() {
        let zone = [privacy_zone()];
        let below = |cfg: Value, nodes: Value| json!({"plugins": [{"kind": "decode_ffmpeg", "cfg": cfg, "children": nodes}]});
        let first = |doc: &Value| doc["plugins"][0]["children"][0]["children"].clone();
        let detect = json!({"kind": "detect_onnx", "children": [{"kind": "tracker"}]});
        let snapshot = json!({"kind": "store_snapshot"});
        let own = |doc: &Value| {
            let last = doc["plugins"][0]["children"].as_array().unwrap().last();
            find(last.unwrap(), "privacy_mask").unwrap()["cfg"].clone()
        };

        for cfg in [json!({}), json!({"gpu_output": true})] {
            let graph = below(cfg.clone(), json!([detect, snapshot]));
            let doc = composed(&graph, &zone);
            assert_eq!(first(&doc)[0], detect, "it gets the pictures it got: {doc}");
            let mask = &first(&doc)[1];
            assert_eq!(mask["kind"], "privacy_mask", "{doc}");
            assert_eq!(mask["children"], json!([snapshot]));
            assert_eq!(mask["cfg"], own(&doc));
            assert_eq!(control_errors(&doc), [], "{doc}");
            assert_eq!(
                first(&composed(&graph, &[])),
                graph["plugins"][0]["children"]
            );

            let deep = json!([{"kind": "motion_gate", "children": [detect, snapshot]}]);
            let doc = composed(&below(cfg, deep), &zone);
            assert_eq!(first(&doc)[0]["children"][0], detect);
            assert_eq!(first(&doc)[0]["children"][1]["children"][0], snapshot);
        }
        let nothing_kept = json!([detect, {"kind": "lpr", "cfg": {}}]);
        let doc = composed(&below(json!({}), nothing_kept.clone()), &zone);
        assert_eq!(first(&doc), nothing_kept);
        // These get no pictures there.
        let events = json!([{"kind": "describe_vlm"}, {"kind": "store_snapshot"}]);
        let doc = composed(
            &json!({"plugins": [{"kind": "decode_detect", "children": events}]}),
            &zone,
        );
        assert_eq!(first(&doc), events);
    }

    /// The monitor's zones and those of a stored mask are both hidden, whatever the
    /// stored one is set to.
    #[test]
    fn a_stored_mask_keeps_its_own_areas() {
        let stored = json!({"kind": "privacy_mask", "children": [{"kind": "store_snapshot"}],
            "cfg": {"mode": "blur", "blur_size": 1, "stream_filter": [1], "on_size_mismatch": "pass",
                    "regions": [[[0, 0], [960, 0], [960, 270]]]}});
        let graph = json!({"plugins": [{"kind": "decode_ffmpeg", "children": [stored]}]});
        let mut doc = composed(&graph, &[privacy_zone()]);
        let below = |doc: &Value| doc["plugins"][0]["children"][0]["children"].clone();
        let zones = below(&doc)[0].clone();
        assert_eq!(zones["cfg"]["regions"].as_array().unwrap().len(), 1);
        assert_eq!(zones["cfg"]["on_size_mismatch"], Value::Null, "{zones}");
        assert_eq!(zones["children"], json!([stored]));

        // The recording and the live view hide them too, in percent.
        let video = |doc: &Value| {
            let all = doc["plugins"][0]["children"].as_array().unwrap().clone();
            find(all.last().unwrap(), "privacy_mask").unwrap()["cfg"]["regions"].clone()
        };
        let before = video(&doc);
        assert!(hide_what_the_graph_hides(&mut doc, 1920, 1080));
        let after = video(&doc);
        assert_eq!(after[0], before[0]);
        assert_eq!(after[1], json!([[0, 0], [50, 0], [50, 25]]));
        assert_eq!(below(&doc)[0], zones, "only the video");

        let mut unknown = composed(&graph, &[privacy_zone()]);
        assert!(!hide_what_the_graph_hides(&mut unknown, 0, 0));
        assert_eq!(video(&unknown), before);

        let mut scaled = composed(&graph, &[privacy_zone()]);
        scaled["plugins"][0]["children"][0]["cfg"] = json!({"scale": "960x540"});
        assert!(hide_what_the_graph_hides(&mut scaled, 0, 0));
        assert_eq!(video(&scaled)[1], json!([[0, 0], [100, 0], [100, 50]]));

        let mut percent = composed(&graph, &[privacy_zone()]);
        let own = "/plugins/0/children/0/children/0/children/0/cfg";
        *percent.pointer_mut(own).unwrap() =
            json!({"units": "percent", "regions": [[[1, 2], [3, 4], [5.5, 6]]]});
        assert!(hide_what_the_graph_hides(&mut percent, 0, 0));
        assert_eq!(video(&percent)[1], json!([[1, 2], [3, 4], [5.5, 6]]));

        let mut no_zones = composed(&graph, &[]);
        let as_it_was = no_zones.clone();
        assert!(hide_what_the_graph_hides(&mut no_zones, 1920, 1080));
        assert_eq!(no_zones, as_it_was);
    }

    /// An encoder of a stored graph is not zm-api's own, whatever it is called there.
    #[test]
    fn a_stored_encoder_keeps_its_settings() {
        for id in ["encode_video", "my_encoder"] {
            let encoder = json!({"id": id, "kind": "encode_ffmpeg",
                "cfg": {"frame_width": 320, "frame_height": 180}});
            let graph = json!({"plugins": [{"kind": "decode_ffmpeg", "cfg": {"scale": "320x180"},
                "children": [encoder]}]});
            assert_eq!(
                crate::service::zmnext::graph::validate_graph(&graph),
                Ok(())
            );
            let mut doc = composed(&graph, &[]);
            fill_monitor_frame(&mut doc, &frame(1280, 720, true));
            let decoder = &doc["plugins"][0]["children"][0];
            assert_eq!(decoder["cfg"]["scale"], "320x180");
            assert_eq!(decoder["children"][0], encoder);
        }
        let own = json!({"plugins": [{"id": ENCODER, "kind": "encode_ffmpeg"}]});
        assert!(crate::service::zmnext::graph::validate_graph(&own).is_err());
    }

    fn doc_is_stored(doc: &Value) -> bool {
        find(doc, "decode_detect").is_some_and(|n| n["id"] == "d")
    }

    /// What the check before a `configure` finds wrong, apart from the plugins, which
    /// only a worker can name.
    fn control_errors(doc: &Value) -> Vec<crate::service::zmnext::control::PathError> {
        use crate::service::zmnext::control::{validate_graph_with_schemas, SecretRule};
        let mut errors =
            validate_graph_with_schemas(doc, &Default::default(), SecretRule::ReferenceOnly);
        errors.retain(|e| !e.path.ends_with(".kind"));
        errors
    }

    /// zm-next's detector tells a parked car from a moving one with `still_after`.
    /// Without that, a look now and then would report the car each time.
    #[test]
    fn a_still_picture_is_looked_at_only_by_a_detector_that_knows_still_objects() {
        let looks = |settings: Value| {
            let mut doc = made(&on_processor(), &[], Analysis::Detect);
            set_detection(&mut doc, settings.as_object().unwrap());
            find(&doc, "motion_gate").unwrap()["cfg"]["probe_interval"].clone()
        };
        assert_eq!(looks(json!({"still_after": 30})), 5);
        assert_eq!(looks(json!({"still_after": 0})), Value::Null);
        assert_eq!(looks(json!({})), Value::Null);
    }

    /// The encoder makes nothing until it is told the size of its pictures, and
    /// announces its video beside the camera's.
    #[test]
    fn the_masked_recording_has_a_size_and_a_stream_of_its_own() {
        let recorded = |width, height| {
            let mut doc = made(&test_cfg(), &[privacy_zone()], Analysis::Detect);
            fill_monitor_frame(&mut doc, &frame(width, height, false));
            let decode = doc["plugins"][0]["children"][1].clone();
            let encode = find(&decode, "encode_ffmpeg").unwrap()["cfg"].clone();
            let store = find(&decode, "store").unwrap()["cfg"].clone();
            assert_eq!(store["stream_filter"], json!([encode["output_stream_id"]]));
            assert!(![0, 1].contains(&encode["output_stream_id"].as_u64().unwrap()));
            assert_eq!(decode["cfg"]["output_format"], "yuv420p");
            let size = format!("{}x{}", encode["frame_width"], encode["frame_height"]);
            assert_eq!(decode["cfg"]["scale"], size);
            size
        };
        assert_eq!(recorded(2688, 1520), "2688x1520");
        assert_eq!(recorded(1279, 719), "1278x718", "yuv420p needs even sides");
        assert_eq!(recorded(0, 0), "1920x1080", "not known");
        let plain = made(&test_cfg(), &[], Analysis::Detect);
        assert_eq!(
            find(&plain, "store").unwrap()["cfg"]["stream_filter"],
            json!([0])
        );
    }

    #[test]
    fn the_software_detector_looks_at_the_sub_stream() {
        let cfg = on_processor();
        let wants =
            |zones: &[ZoneSpec], analysis| wants_sub_stream(&made(&cfg, zones, analysis), false);
        assert!(wants(&[], Analysis::Detect));
        assert!(!wants(&[], Analysis::Synopsis));
        assert!(!wants(&[privacy_zone()], Analysis::Detect));
    }

    #[test]
    fn looking_at_every_picture_opens_the_gate() {
        let mut doc = made(&on_processor(), &[], Analysis::Detect);
        let all =
            super::super::detection::Settings::from_iter([("roi_motion".into(), json!(false))]);
        set_detection(&mut doc, &all);
        assert_eq!(find(&doc, "motion_gate").unwrap()["cfg"]["gate"], false);
        assert!(find(&doc, "detect_onnx").unwrap()["cfg"]
            .get("roi_motion")
            .is_none());
    }

    /// A sound model that names everything would have the recorder run all day.
    #[test]
    fn a_model_of_every_sound_records_on_the_rules_and_not_on_each_sound() {
        use super::super::onnx_info::fake;
        let dir = tempfile::tempdir().unwrap();
        for (name, bytes) in [("ced", fake::ced()), ("own", fake::yolox(640))] {
            std::fs::write(dir.path().join(name), bytes).unwrap();
        }
        let triggers = |cfg: &PipelineConfig, model: &str, rule: &str, mode| {
            let sound = json!({"kind": "audio_detect",
                "cfg": {"model_path": dir.path().join(model)}});
            let rules = json!({"kind": "analytics_rules", "cfg": {"rules": [{"type": rule}]}});
            let graph = json!({"plugins": [{"kind": "tracker", "children": [sound, rules]}]});
            let doc = compose_pipeline(1, "", "", "", &graph, &[], cfg, mode, Path::new("/e"));
            let mut doc = doc.unwrap();
            let_rules_pick_sounds(&mut doc, cfg);
            find(&doc, "store").unwrap()["cfg"]["trigger_types"].clone()
        };
        let mut cfg = test_cfg();
        let usual = json!(cfg.trigger_types);
        let rules = json!(["detection", "motion", "analytics", "tracked_detection"]);
        assert_eq!(triggers(&cfg, "ced", "sound", StoreMode::Event), rules);
        assert_eq!(
            triggers(&cfg, "ced", "sound", StoreMode::Continuous),
            Value::Null
        );
        // No rule says which sounds count, so all of them do, as before.
        assert_eq!(triggers(&cfg, "ced", "loitering", StoreMode::Event), usual);
        // A model that was made for a few sounds.
        assert_eq!(triggers(&cfg, "own", "sound", StoreMode::Event), usual);
        cfg.trigger_types = vec!["audio_event".into()];
        assert_eq!(
            triggers(&cfg, "ced", "sound", StoreMode::Event),
            json!(["audio_event"])
        );
    }

    #[test]
    fn parse_coords_handles_polygon_and_garbage() {
        assert_eq!(
            parse_coords("0,0 640,0 640,480 0,480"),
            vec![[0.0, 0.0], [640.0, 0.0], [640.0, 480.0], [0.0, 480.0]]
        );
        // Skips malformed pairs, keeps valid ones.
        assert_eq!(
            parse_coords("10,20 bad 30,40"),
            vec![[10.0, 20.0], [30.0, 40.0]]
        );
        assert!(parse_coords("").is_empty());
        // #307: percent coordinates have decimals and lost every such point.
        assert_eq!(
            parse_coords("12.50,30.00 87.5,30 50,90.25"),
            vec![[12.5, 30.0], [87.5, 30.0], [50.0, 90.25]]
        );
    }

    pub(crate) fn zone_model(units: Units, r#type: ZoneType, coords: &str) -> zones::Model {
        zones::Model {
            id: 1,
            monitor_id: 1,
            name: "Z".to_string(),
            r#type,
            units,
            num_coords: 0,
            coords: coords.to_string(),
            area: 0,
            alarm_rgb: None,
            check_method: CheckMethod::Blobs,
            min_pixel_threshold: None,
            max_pixel_threshold: None,
            min_alarm_pixels: None,
            max_alarm_pixels: None,
            filter_x: None,
            filter_y: None,
            min_filter_pixels: None,
            max_filter_pixels: None,
            min_blob_pixels: None,
            max_blob_pixels: None,
            min_blobs: None,
            max_blobs: None,
            overload_frames: 0,
            extend_alarm_frames: 0,
            object_coords: None,
        }
    }

    fn generated(zones: &[ZoneSpec], mode: StoreMode, analysis: Analysis) -> Value {
        generate_pipeline(
            7,
            "rtsp://cam/main",
            "",
            "",
            zones,
            &test_cfg(),
            mode,
            Path::new("/tmp/events"),
            analysis,
        )
    }

    #[test]
    fn only_plain_detection_uses_the_sub_stream() {
        let wants = |zones: &[ZoneSpec], analysis| {
            wants_sub_stream(&generated(zones, StoreMode::Both, analysis), false)
        };
        assert!(wants(&[], Analysis::Detect));
        assert!(!wants(&[], Analysis::Off), "nothing would look at it");
        assert!(!wants(&[], Analysis::Synopsis));
        let privacy = zone_specs_from_models(
            &[zone_model(
                Units::Percent,
                ZoneType::Privacy,
                "0,0 50,0 50,50",
            )],
            1920,
            1080,
        );
        assert!(
            !wants(&privacy, Analysis::Detect),
            "the masked sub stream would be recorded in place of the main one"
        );
    }

    #[test]
    fn a_stored_graph_gets_the_sub_stream_only_by_naming_it() {
        let composed = |node: Value| {
            compose_pipeline(
                7,
                "rtsp://cam/main",
                "",
                "",
                &json!({ "plugins": [node] }),
                &[],
                &test_cfg(),
                StoreMode::Both,
                Path::new("/tmp/events"),
            )
            .unwrap()
        };
        let wants = |node| wants_sub_stream(&composed(node), true);
        assert!(!wants(json!({ "kind": "decode_detect" })));
        assert!(!wants(
            json!({ "kind": "decode_detect", "cfg": { "stream_filter": [0] } })
        ));
        assert!(wants(
            json!({ "kind": "decode_detect", "cfg": { "stream_filter": [1] } })
        ));
        assert!(wants(json!({ "kind": "hello", "children": [
            { "kind": "decode_ffmpeg", "config": { "stream_filter": [1] } }] })));
    }

    #[test]
    fn the_sub_stream_is_captured_beside_the_main_one() {
        let mut doc = generated(&[], StoreMode::Both, Analysis::Detect);
        let before = doc["plugins"][0]["children"].clone();
        add_sub_stream(&mut doc, "rtsp://cam/sub", "u", "p", "tcp");
        let capture = &doc["plugins"][0];
        assert_eq!(capture["cfg"]["streams"][0]["url"], "rtsp://cam/main");
        assert_eq!(
            capture["cfg"]["streams"][1],
            json!({ "stream_id": 1, "url": "rtsp://cam/sub", "transport": "tcp",
                    "max_retry_attempts": -1, "username": "u", "password": "p" })
        );
        assert_eq!(capture["worker_stream"], 0);
        assert_eq!(capture["children"], before);
        // Which stream to detect on is the worker's choice, the recorder's isn't.
        assert!(before[0]["cfg"].get("stream_filter").is_none());
        assert_eq!(before[1]["cfg"]["stream_filter"], json!([0]));
    }

    /// #307: a percent zone reaches the worker as pixels of the monitor's
    /// frame, for detection zones and privacy regions alike.
    #[test]
    fn percent_zones_become_pixels_of_the_frame() {
        let models = [
            zone_model(Units::Percent, ZoneType::Active, "12.50,25.00 50,25 50,75"),
            zone_model(Units::Percent, ZoneType::Privacy, "0,0 50,0 50,50 0,50"),
            zone_model(Units::Pixels, ZoneType::Active, "0,0 640,0 640,480"),
        ];
        let specs = zone_specs_from_models(&models, 1920, 1080);
        assert!(specs.iter().all(|z| !z.percent));

        let zones = translate_zones(&specs);
        assert_eq!(
            zones[0]["points"],
            json!([[240, 270], [960, 270], [960, 810]])
        );
        assert!(zones[0].get("units").is_none());
        assert_eq!(zones[1]["points"], json!([[0, 0], [640, 0], [640, 480]]));
        // privacy_mask gets the stored percent, not the converted pixels.
        assert_eq!(
            privacy_regions(&specs).unwrap(),
            vec![json!([[0, 0], [50, 0], [50, 50], [0, 50]])]
        );
    }

    /// #321: a pixel privacy zone goes out in percent of the monitor's size,
    /// so it lands in the same place on a frame of another size.
    #[test]
    fn privacy_regions_go_out_in_percent() {
        let models = [
            zone_model(Units::Pixels, ZoneType::Privacy, "0,0 960,0 960,540 0,540"),
            zone_model(Units::Percent, ZoneType::Privacy, "50,50 100,50 100,100"),
        ];
        assert_eq!(
            privacy_regions(&zone_specs_from_models(&models, 1920, 1080)).unwrap(),
            vec![
                json!([[0, 0], [50, 0], [50, 50], [0, 50]]),
                json!([[50, 50], [100, 50], [100, 100]]),
            ]
        );
    }

    #[test]
    fn a_privacy_zone_that_cannot_be_placed_is_not_left_out() {
        let pixels = zone_model(Units::Pixels, ZoneType::Privacy, "0,0 960,0 960,540 0,540");
        let percent = zone_model(Units::Percent, ZoneType::Privacy, "50,50 100,50 100,100");
        let broken = zone_model(Units::Percent, ZoneType::Privacy, "");
        let active = zone_model(Units::Pixels, ZoneType::Active, "0,0 9,0 9,9");
        let all = [pixels, percent.clone(), active.clone()];
        assert_eq!(privacy_percent(&all, 1920, 1080).unwrap().len(), 2);
        assert_eq!(
            privacy_percent(&all, 0, 0),
            None,
            "no size to place it with"
        );
        assert_eq!(privacy_percent(&[percent, broken], 1920, 1080), None);
        assert_eq!(privacy_percent(&[active], 0, 0), Some(vec![]));
    }

    /// #321: `decode_detect` gets percent, which it scales to the frame it
    /// decodes. A pixel zone is converted with the monitor's size, and stays
    /// pixels only when that size is unknown.
    #[test]
    fn decode_detect_zones_go_out_in_percent() {
        let models = [
            zone_model(Units::Percent, ZoneType::Active, "12.50,25.00 50,25 50,75"),
            zone_model(Units::Pixels, ZoneType::Active, "0,0 640,0 640,480"),
        ];
        let zones = detect_zones(&zone_specs_from_models(&models, 1920, 1080));
        assert_eq!(zones[0]["points"], json!([[12.5, 25], [50, 25], [50, 75]]));
        assert_eq!(zones[0]["units"], "percent");
        assert_eq!(
            zones[1]["points"],
            json!([[0, 0], [33.33, 0], [33.33, 44.44]])
        );
        assert_eq!(zones[1]["units"], "percent");
        // The worker's schema takes a number or nothing, and refuses the
        // whole pipeline over a null.
        assert!(!json!(zones).to_string().contains("null"), "{zones:?}");

        let unsized_zones = detect_zones(&zone_specs_from_models(&models, 0, 0));
        assert_eq!(unsized_zones[0]["units"], "percent");
        assert_eq!(
            unsized_zones[1]["points"],
            json!([[0, 0], [640, 0], [640, 480]])
        );
        assert!(unsized_zones[1].get("units").is_none());
    }

    /// With no frame size the points stay percent and say so, for the
    /// privacy zone too.
    #[test]
    fn percent_zones_without_a_frame_size_keep_their_units() {
        let models = [
            zone_model(Units::Percent, ZoneType::Active, "12.50,25.00 50,25 50,75"),
            zone_model(Units::Percent, ZoneType::Privacy, "0,0 50,0 50,50 0,50"),
        ];
        let specs = zone_specs_from_models(&models, 0, 0);
        let zones = translate_zones(&specs);
        assert_eq!(zones[0]["units"], "percent");
        assert_eq!(zones[0]["points"], json!([[12.5, 25], [50, 25], [50, 75]]));
        assert_eq!(
            privacy_regions(&specs).unwrap(),
            vec![json!([[0, 0], [50, 0], [50, 50], [0, 50]])]
        );
    }

    #[test]
    fn mqtt_host_port_parses_forms() {
        assert_eq!(
            mqtt_host_port(Some("mqtt://broker:1884")),
            Some(("broker".to_string(), 1884))
        );
        assert_eq!(
            mqtt_host_port(Some("localhost")),
            Some(("localhost".to_string(), 1883))
        );
        assert_eq!(mqtt_host_port(None), None);
    }

    #[test]
    fn pipeline_has_capture_detect_store_chain() {
        let cfg = test_cfg();
        let zones = vec![ZoneSpec {
            name: "Front".to_string(),
            coords: "0,0 640,0 640,480 0,480".to_string(),
            zm_type: "Active".to_string(),
            min_pixel_threshold: Some(25),
            max_pixel_threshold: None,
            percent: false,
            percent_coords: None,
            ..Default::default()
        }];
        let p = generate_pipeline(
            7,
            "rtsp://cam:554/Streaming/Channels/101",
            "admin",
            "p@ss:w/d",
            &zones,
            &cfg,
            StoreMode::Event,
            Path::new("/var/lib/zm/events"),
            Analysis::Detect,
        );

        assert_eq!(p["name"], "monitor_7");
        assert_eq!(p["root"], true);
        let capture = &p["plugins"][0];
        assert_eq!(capture["kind"], "capture_rtsp_multi");
        // URL is credential-free; creds ride as separate fields.
        assert_eq!(
            capture["cfg"]["streams"][0]["url"],
            "rtsp://cam:554/Streaming/Channels/101"
        );
        assert_eq!(capture["cfg"]["streams"][0]["username"], "admin");
        assert_eq!(capture["cfg"]["streams"][0]["password"], "p@ss:w/d");

        // detect, store, (mqtt) are siblings under capture. detect is first and
        // has no children of its own.
        let detect = &capture["children"][0];
        assert_eq!(detect["kind"], "decode_detect");
        assert!(detect.get("children").is_none());
        // The active zone is translated onto the detect stage.
        assert_eq!(detect["cfg"]["zones"][0]["name"], "Front");
        assert_eq!(detect["cfg"]["zones"][0]["points"][1], json!([640, 0]));
        assert_eq!(detect["cfg"]["zones"][0]["min_pixel_threshold"], 25);

        // One merged `store` plugin in event mode: roll/trigger keys, no max_secs.
        let record = &capture["children"][1];
        assert_eq!(record["kind"], "store");
        assert_eq!(record["cfg"]["mode"], "event");
        assert_eq!(record["cfg"]["root"], "/var/lib/zm/events");
        assert_eq!(record["cfg"]["monitor_id"], 7);
        assert_eq!(record["cfg"]["stream_filter"], json!([0]));
        assert_eq!(record["cfg"]["pre_roll_sec"], 5);
        assert_eq!(record["cfg"]["post_roll_sec"], 10);
        assert_eq!(record["cfg"]["max_buffer_sec"], 15);
        assert_eq!(record["cfg"]["trigger_types"][0], "detection");
        assert!(record["cfg"].get("max_secs").is_none());
        // No MQTT broker configured → just detect + store under capture.
        assert_eq!(capture["children"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn store_mode_follows_recording_and_emits_right_keys() {
        use {Analysing as A, Recording as R};
        for (recording, analysing, want) in [
            (R::None, A::None, StoreMode::None),
            (R::None, A::Always, StoreMode::None),
            (R::OnMotion, A::Always, StoreMode::Event),
            // Alarms from outside still record.
            (R::OnMotion, A::None, StoreMode::Event),
            (R::Always, A::None, StoreMode::Continuous),
            (R::Always, A::Always, StoreMode::Both),
        ] {
            assert_eq!(StoreMode::from_monitor(&recording, &analysing), want);
        }

        let cfg = test_cfg();
        // store is a sibling of detect under capture: plugins[0].children[1].
        // Continuous: segment key present, event keys absent.
        let cont = generate_pipeline(
            1,
            "rtsp://c",
            "",
            "",
            &[],
            &cfg,
            StoreMode::Continuous,
            Path::new("/e"),
            Analysis::Detect,
        );
        let store = &cont["plugins"][0]["children"][1]["cfg"];
        assert_eq!(cont["plugins"][0]["children"][1]["kind"], "store");
        assert_eq!(store["mode"], "continuous");
        assert_eq!(store["max_secs"], 300);
        assert!(store.get("pre_roll_sec").is_none());
        assert!(store.get("trigger_types").is_none());

        // Both: segment AND event keys present.
        let both = generate_pipeline(
            1,
            "rtsp://c",
            "",
            "",
            &[],
            &cfg,
            StoreMode::Both,
            Path::new("/e"),
            Analysis::Detect,
        );
        let store = &both["plugins"][0]["children"][1]["cfg"];
        assert_eq!(store["mode"], "both");
        assert_eq!(store["max_secs"], 300);
        assert_eq!(store["post_roll_sec"], 10);
    }

    /// `Analysing` = `None` decodes nothing: a camera that only records needs
    /// neither the GPU nor the model.
    #[test]
    fn a_monitor_that_analyses_nothing_gets_no_detector() {
        assert_eq!(
            Analysis::from_monitor(&Analysing::None, true),
            Analysis::Off
        );
        let kinds = |zones: &[ZoneSpec]| {
            let p = generate_pipeline(
                1,
                "rtsp://c",
                "",
                "",
                zones,
                &test_cfg(),
                StoreMode::Continuous,
                Path::new("/e"),
                Analysis::Off,
            );
            p.to_string()
        };
        let plain = kinds(&[]);
        assert!(plain.contains("\"store\""));
        assert!(!plain.contains("detect"), "{plain}");
        let masked = kinds(&[ZoneSpec {
            percent_coords: Some("0,0 9,0 9,9".into()),
            zm_type: "Privacy".into(),
            ..Default::default()
        }]);
        assert!(masked.contains("privacy_mask") && masked.contains("\"store\""));
        assert!(!masked.contains("detect_onnx"), "{masked}");
    }

    #[test]
    fn store_mode_none_omits_recorder() {
        let cfg = test_cfg();
        let p = generate_pipeline(
            1,
            "rtsp://c",
            "",
            "",
            &[],
            &cfg,
            StoreMode::None,
            Path::new("/e"),
            Analysis::Detect,
        );
        let children = p["plugins"][0]["children"].as_array().unwrap();
        let kinds: Vec<&str> = children
            .iter()
            .map(|n| n["kind"].as_str().unwrap())
            .collect();
        // Detector still runs (live view / detection), but nothing records.
        assert!(kinds.contains(&"decode_detect"), "kinds: {kinds:?}");
        assert!(!kinds.contains(&"store"), "kinds: {kinds:?}");
    }

    /// Every plugin kind the generator can emit must exist in zm-next, or
    /// zm-core refuses the whole pipeline. Covers each topology: plain,
    /// synopsis, MQTT output, and the privacy transcode path.
    #[test]
    fn generated_kinds_exist_in_zm_next() {
        fn collect<'a>(node: &'a Value, out: &mut Vec<&'a str>) {
            if let Some(k) = node.get("kind").and_then(Value::as_str) {
                out.push(k);
            }
            for key in ["plugins", "children"] {
                if let Some(arr) = node.get(key).and_then(Value::as_array) {
                    arr.iter().for_each(|c| collect(c, out));
                }
            }
        }
        let mqtt = PipelineConfig {
            mqtt_url: Some("mqtt://localhost:1883".to_string()),
            ..PipelineConfig::default()
        };
        let privacy = [ZoneSpec {
            name: "Neighbour".to_string(),
            coords: "10,10 50,10 50,50 10,50".to_string(),
            zm_type: "Privacy".to_string(),
            min_pixel_threshold: None,
            max_pixel_threshold: None,
            percent: false,
            percent_coords: None,
            ..Default::default()
        }];
        let known = super::super::graph::zmnext_plugin_kinds();
        for (zones, cfg, analysis) in [
            (&[][..], &mqtt, Analysis::Synopsis),
            (&privacy[..], &mqtt, Analysis::Detect),
        ] {
            for mode in [StoreMode::Continuous, StoreMode::Event, StoreMode::None] {
                let doc = generate_pipeline(
                    1,
                    "rtsp://c",
                    "u",
                    "p",
                    zones,
                    cfg,
                    mode,
                    Path::new("/e"),
                    analysis,
                );
                let mut kinds = Vec::new();
                collect(&doc, &mut kinds);
                for k in kinds {
                    assert!(
                        known.contains(k),
                        "generator emits `{k}`, which zm-next doesn't build"
                    );
                }
            }
        }
    }

    #[test]
    fn mqtt_broker_adds_output_stage() {
        let cfg = PipelineConfig {
            mqtt_url: Some("mqtt://localhost:1883".to_string()),
            ..PipelineConfig::default()
        };
        let p = generate_pipeline(
            1,
            "rtsp://cam/stream",
            "",
            "",
            &[],
            &cfg,
            StoreMode::Continuous,
            Path::new("/events"),
            Analysis::Detect,
        );
        let capture = &p["plugins"][0];
        let children = capture["children"].as_array().unwrap();
        // capture's children: detect, store, output_mqtt (all siblings).
        assert_eq!(children.len(), 3);
        assert_eq!(children[0]["kind"], "decode_detect");
        assert_eq!(children[1]["kind"], "store");
        assert_eq!(children[2]["kind"], "output_mqtt");
        assert_eq!(children[2]["cfg"]["port"], 1883);
        let detect = &children[0];
        // No zones supplied → the detect cfg omits the zones key entirely.
        assert!(detect["cfg"].get("zones").is_none());
    }

    #[test]
    fn synopsis_flag_adds_review_export() {
        let cfg = test_cfg();
        // synopsis disabled → plain detect+store.
        let plain = generate_pipeline(
            3,
            "rtsp://c",
            "",
            "",
            &[],
            &cfg,
            StoreMode::Event,
            Path::new("/e"),
            Analysis::Detect,
        );
        let plain_children = plain["plugins"][0]["children"].as_array().unwrap();
        assert_eq!(plain_children.len(), 2);

        // synopsis enabled → the same detect, plus the two
        // decode branches feeding review_export and motion_pixel_diff.
        let syn = generate_pipeline(
            3,
            "rtsp://c",
            "",
            "",
            &[],
            &cfg,
            StoreMode::Event,
            Path::new("/e"),
            Analysis::Synopsis,
        );
        let detect = &syn["plugins"][0]["children"][0];
        // zm-next's decode_detect has no other settings for it.
        assert_eq!(detect["cfg"], plain_children[0]["cfg"]);

        let kinds: Vec<&str> = syn["plugins"][0]["children"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["kind"].as_str().unwrap())
            .collect();
        assert!(
            !kinds.contains(&"review_export"),
            "not under capture: {kinds:?}"
        );
        assert!(!kinds.contains(&"plate_export"), "kinds: {kinds:?}");
        let under = |format: &str| {
            syn["plugins"][0]["children"]
                .as_array()
                .unwrap()
                .iter()
                .find(|c| c["kind"] == "decode_ffmpeg" && c["cfg"]["output_format"] == format)
                .unwrap_or_else(|| panic!("a decode_ffmpeg({format}) branch"))["children"][0]
                .clone()
        };
        assert_eq!(under("rgb24")["kind"], "review_export");
        let plates = under("gray");
        assert_eq!(plates["kind"], "motion_pixel_diff");
        assert_eq!(plates["cfg"]["plate_export"], true);
    }

    fn outliner(class_names: Option<Vec<String>>, same_classes: bool) -> Outliner {
        Outliner {
            name: "yolo-seg".into(),
            file: "/models/seg.onnx".into(),
            info: ModelInfo {
                input_size: Some(320),
                class_names,
                outlines: true,
                ..Default::default()
            },
            same_classes,
            conf_threshold: json!(0.35),
        }
    }

    fn vision_plan(describe: bool, review: bool) -> vision::Plan {
        let cfg = |on: bool| on.then(|| json!({"model": "eye"}));
        vision::Plan {
            describe: cfg(describe),
            review: cfg(review),
            problems: Vec::new(),
        }
    }

    /// The kinds of the stages right below `node`.
    fn below(node: &Value) -> Vec<&str> {
        let children = node["children"].as_array().into_iter().flatten();
        children.map(|n| n["kind"].as_str().unwrap()).collect()
    }

    const ADDED: [&str; 4] = [
        "describe_vlm",
        "tracker",
        "alert_policy",
        "llm_event_review",
    ];

    #[test]
    fn descriptions_are_made_from_the_stream_the_detector_uses() {
        let mut doc = made(&test_cfg(), &[], Analysis::Detect);
        assert!(add_vision(&mut doc, &vision_plan(true, false)));
        assert!(wants_sub_stream(&doc, false), "{doc}");
        add_sub_stream(&mut doc, "rtsp://cam/sub", "", "", "tcp");
        fill_monitor_frame(&mut doc, &frame(3840, 2160, false));
        let children = doc["plugins"][0]["children"].as_array().unwrap();
        let decoder = children.iter().find(|n| n["id"] == VISION_DECODER).unwrap();
        assert_eq!(
            decoder["cfg"],
            json!({"output_format": "rgb24", "scale": "960x540"})
        );
        assert_eq!(below(decoder), ["describe_vlm"]);
        assert_eq!(
            decoder["children"][0]["cfg"],
            json!({"model": "eye", "frame_width": 960, "frame_height": 540})
        );
    }

    /// The review finds an object by the detector's box, in pixels.
    #[test]
    fn a_review_sees_what_the_detector_sees() {
        for (width, height, scale) in [(2560, 1440, "2560x1440"), (0, 0, "1920x1080")] {
            let mut doc = made(&test_cfg(), &[], Analysis::Detect);
            let second = json!({"stream_filter": [1]});
            set_detection(&mut doc, second.as_object().unwrap());
            assert!(add_vision(&mut doc, &vision_plan(true, true)));
            assert!(!wants_sub_stream(&doc, false), "{doc}");
            fill_monitor_frame(&mut doc, &frame(width, height, false));
            let detector = find(&doc, "decode_detect").unwrap();
            assert_eq!(detector["cfg"]["stream_filter"], json!([0]));
            let decoder = find(&doc, "decode_ffmpeg").unwrap();
            assert_eq!(decoder["cfg"]["stream_filter"], json!([0]));
            assert_eq!(decoder["cfg"]["scale"], scale);
            assert_eq!(below(decoder), ADDED);
            let review = find(&doc, "llm_event_review").unwrap();
            let size = format!(
                "{}x{}",
                review["cfg"]["frame_width"], review["cfg"]["frame_height"]
            );
            assert_eq!(size, scale);
        }
    }

    #[test]
    fn on_the_processor_a_picture_is_decoded_once() {
        let mut doc = made(&on_processor(), &[], Analysis::Detect);
        assert!(add_vision(&mut doc, &vision_plan(true, true)));
        assert!(wants_sub_stream(&doc, false));
        fill_monitor_frame(&mut doc, &frame(1920, 1080, false));
        let decoder = find(&doc, "decode_ffmpeg").unwrap();
        assert_eq!(below(decoder)[0], "motion_gate");
        assert_eq!(below(decoder)[1..], ADDED);
        assert_eq!(decoder["cfg"]["scale"], "960x540");
        // Half as large again as the 640 the detector needs, so the gate takes
        // every sixth point and not every fourth.
        assert_eq!(decoder["children"][0]["cfg"]["downscale"], 6);
        for kind in ["detect_onnx", "describe_vlm", "llm_event_review"] {
            assert_eq!(find(&doc, kind).unwrap()["cfg"]["frame_width"], 960);
        }

        let mut small = made(&on_processor(), &[], Analysis::Detect);
        assert!(add_vision(&mut small, &vision_plan(true, false)));
        fill_monitor_frame(&mut small, &frame(640, 360, false));
        let gate = find(&small, "motion_gate").unwrap();
        assert_eq!(gate["cfg"].get("downscale"), None);
    }

    #[test]
    fn nobody_is_shown_what_a_privacy_zone_hides() {
        for cfg in [test_cfg(), on_processor()] {
            let mut doc = made(&cfg, &[privacy_zone()], Analysis::Detect);
            assert!(add_vision(&mut doc, &vision_plan(true, true)));
            fn unmasked(node: &Value) -> bool {
                node["kind"] != "privacy_mask"
                    && (looks(node)
                        || node["children"]
                            .as_array()
                            .is_some_and(|c| c.iter().any(unmasked)))
            }
            assert!(find(&doc, "describe_vlm").is_some());
            assert!(!unmasked(&doc["plugins"][0]), "{doc}");

            // Without a masked place it does without.
            let mut other = made(&test_cfg(), &[], Analysis::Detect);
            let mask = build_privacy_mask_node(Vec::new(), Vec::new());
            let children = other["plugins"][0]["children"].as_array_mut();
            children.unwrap().push(mask);
            let as_it_was = other.clone();
            assert!(!add_vision(&mut other, &vision_plan(true, true)));
            assert_eq!(other, as_it_was);
        }
    }

    #[test]
    fn the_synopsis_shares_its_pictures_and_its_tracker() {
        let mut doc = made(&test_cfg(), &[], Analysis::Synopsis);
        let seg = json!("/models/seg.onnx");
        assert!(outline_objects(
            &mut doc,
            &outliner(None, true),
            seg,
            &test_cfg()
        ));
        assert!(add_vision(&mut doc, &vision_plan(true, true)));
        let decoder = find(&doc, "decode_ffmpeg").unwrap();
        assert_eq!(
            below(decoder),
            [
                "motion_gate",
                "review_export",
                "describe_vlm",
                "alert_policy",
                "llm_event_review"
            ]
        );
        fill_monitor_frame(&mut doc, &frame(1920, 1080, false));
        let review = &find(&doc, "llm_event_review").unwrap()["cfg"];
        assert_eq!(review["frame_height"], 1080);
    }

    #[test]
    fn with_no_detector_nothing_is_described() {
        let mut doc = made(&test_cfg(), &[], Analysis::Off);
        let as_it_was = doc.clone();
        assert!(!add_vision(&mut doc, &vision_plan(true, true)));
        assert_eq!(doc, as_it_was);
    }

    /// Synopsis had no outlines and, with no tracker, no objects at all. On a
    /// server without a GPU the detector is another one, in stages of its own.
    #[test]
    fn the_outlines_stage_takes_the_detectors_place() {
        for cfg in [test_cfg(), on_processor()] {
            let half = zone_model(Units::Percent, ZoneType::Active, "0,0 50,0 50,100 0,100");
            let zones = zone_specs_from_models(&[half], 1920, 1080);
            let mut doc = made(&cfg, &zones, Analysis::Synopsis);
            // 0.5 is what suits D-FINE.
            let settings =
                json!({"class_filter": [0, 2], "conf_threshold": 0.5, "roi_motion": false});
            set_detection(&mut doc, settings.as_object().unwrap());
            let before = doc.clone();
            let seg = json!("/models/seg.onnx");
            assert!(outline_objects(
                &mut doc,
                &outliner(None, true),
                seg,
                &test_cfg()
            ));
            fill_monitor_frame(&mut doc, &frame(1920, 1080, false));

            let capture = &doc["plugins"][0];
            assert!(find(capture, "decode_detect").is_none(), "{doc}");
            assert!(find(capture, "detect_onnx").is_none(), "{doc}");
            let children = capture["children"].as_array().unwrap();
            let decoders: Vec<&Value> = children
                .iter()
                .filter(|c| c["kind"] == "decode_ffmpeg")
                .map(|c| &c["cfg"])
                .collect();
            let formats = json!([{"output_format": "rgb24"}, {"output_format": "gray"}]);
            assert_eq!(json!(decoders), formats, "one for objects, one for plates");
            let decode = children
                .iter()
                .find(|c| c["cfg"]["output_format"] == "rgb24")
                .unwrap();
            let gate = &decode["children"][0];
            assert!(is_detector_gate(gate), "{doc}");
            assert_eq!(
                gate["cfg"],
                json!({"gate": false, "background_seconds": 2,
                       "motion_events": false, "frame_width": 1920, "frame_height": 1080}),
                "`gate` as was set for the detector"
            );
            assert_eq!(decode["children"][1]["kind"], "review_export");
            let seg = &gate["children"][0];
            assert_eq!(seg["kind"], "detect_seg");
            assert_eq!(seg["children"][0]["kind"], "tracker");
            assert_eq!(
                seg["cfg"],
                json!({
                    "model_path": "/models/seg.onnx", "input_size": 320, "ep": "cpu",
                    "event_type": "detection", "emit_soft_mask": true, "soft_mask_max_edge": 64,
                    "conf_threshold": 0.35, "class_filter": [0, 2],
                    "zones": detect_zones(&zones),
                    "frame_width": 1920, "frame_height": 1080,
                })
            );

            // Class 2 is something else in this one.
            let mut other = before;
            let names = Some(vec!["deer".to_string()]);
            let seg = json!("/models/seg.onnx");
            assert!(outline_objects(
                &mut other,
                &outliner(names, false),
                seg,
                &test_cfg()
            ));
            let cfg = &find(&other["plugins"][0], "detect_seg").unwrap()["cfg"];
            assert_eq!(cfg["class_names"], json!(["deer"]));
            assert_eq!(cfg.get("class_filter"), None);

            // Without the synopsis stages there is nothing to cut out, and the
            // caller learns that nothing was done.
            let mut plain = made(&test_cfg(), &[], Analysis::Detect);
            let as_it_was = plain.clone();
            let seg = json!("/models/seg.onnx");
            assert!(!outline_objects(
                &mut plain,
                &outliner(None, true),
                seg,
                &test_cfg()
            ));
            assert_eq!(plain, as_it_was);
        }
    }

    /// The background plates are made from a stage that also reports movement.
    /// That is no more reason to record with the synopsis on than with it off.
    #[test]
    fn a_synopsis_monitor_records_what_the_others_do() {
        for cfg in [test_cfg(), on_processor()] {
            let types = |analysis| {
                let doc = made(&cfg, &[], analysis);
                find(&doc["plugins"][0], "store").unwrap()["cfg"]["trigger_types"].clone()
            };
            let synopsis = types(Analysis::Synopsis);
            assert!(!synopsis.as_array().unwrap().contains(&json!("motion")));
            assert!(synopsis.as_array().unwrap().contains(&json!("detection")));
        }
        // Who asked for motion alone has nothing else to record on.
        let cfg = PipelineConfig {
            trigger_types: vec!["motion".into()],
            ..test_cfg()
        };
        let doc = made(&cfg, &[], Analysis::Synopsis);
        let types = &find(&doc["plugins"][0], "store").unwrap()["cfg"]["trigger_types"];
        assert_eq!(*types, json!(["motion"]));
        // Someone's own stage for movement still counts, and so does a plates
        // stage that isn't zm-api's.
        let theirs = json!({"plugins": [synopsis_nodes(3)[1].clone(),
            {"kind": "decode_ffmpeg", "children": [{"kind": "motion_pixel_diff"}]}]});
        let doc = compose_pipeline(
            3,
            "rtsp://c",
            "",
            "",
            &theirs,
            &[],
            &test_cfg(),
            StoreMode::Event,
            Path::new("/e"),
        )
        .unwrap();
        let types = &find(&doc["plugins"][0], "store").unwrap()["cfg"]["trigger_types"];
        assert!(types.as_array().unwrap().contains(&json!("motion")));
    }

    /// zm-next's synopsis stages, and `detect_seg` with them, do nothing until
    /// they know the size of their pictures.
    #[test]
    fn a_synopsis_monitor_of_unknown_size_still_finds_objects() {
        for cfg in [test_cfg(), on_processor()] {
            let mut doc = made(&cfg, &[], Analysis::Synopsis);
            let seg = json!("/models/seg.onnx");
            assert!(outline_objects(
                &mut doc,
                &outliner(None, true),
                seg,
                &test_cfg()
            ));
            fill_monitor_frame(&mut doc, &frame(0, 0, false));
            for kind in ["detect_seg", "review_export", "motion_pixel_diff"] {
                let cfg = &find(&doc["plugins"][0], kind).unwrap()["cfg"];
                assert_eq!(cfg["frame_width"], 1920, "{kind}");
                assert_eq!(cfg["frame_height"], 1080, "{kind}");
            }
            for node in doc["plugins"][0]["children"].as_array().unwrap() {
                if node["kind"] == "decode_ffmpeg" {
                    assert_eq!(node["cfg"]["scale"], "1920x1080");
                }
            }
        }
    }

    #[test]
    fn a_seeded_synopsis_graph_names_the_outlines_model() {
        let mut g = default_processing_graph(&test_cfg(), Analysis::Synopsis);
        outline_objects(
            &mut g,
            &outliner(None, true),
            json!({ "$model": "yolo-seg" }),
            &test_cfg(),
        );
        let seg = g.pointer("/plugins/0/children/0/children/0").unwrap();
        assert_eq!(seg["kind"], "detect_seg", "{g}");
        assert_eq!(seg["cfg"]["model_path"], json!({ "$model": "yolo-seg" }));
        let checked = crate::service::zmnext::graph::validate_graph(&g);
        assert!(checked.is_ok(), "{checked:?}");

        // Stored, it gets the monitor's zones when it runs.
        let half = zone_model(Units::Percent, ZoneType::Active, "0,0 50,0 50,100 0,100");
        let zones = zone_specs_from_models(&[half], 1920, 1080);
        let (cfg, mode) = (test_cfg(), StoreMode::Event);
        let doc = compose_pipeline(
            3,
            "rtsp://c",
            "",
            "",
            &g,
            &zones,
            &cfg,
            mode,
            Path::new("/e"),
        );
        let doc = doc.unwrap();
        let seg = find(&doc["plugins"][0], "detect_seg").unwrap();
        assert_eq!(seg["cfg"]["zones"], json!(detect_zones(&zones)));
    }

    #[test]
    fn only_zones_that_leave_something_out_restrict() {
        let zone = |r#type, coords| zone_model(Units::Percent, r#type, coords);
        const ALL: &str = "0.00,0.00 99.99,0.00 99.99,99.99 0.00,99.99";
        const HALF: &str = "0,0 50,0 50,100 0,100";
        assert!(!zones_restrict(&[]));
        assert!(!zones_restrict(&[zone(ZoneType::Active, ALL)]));
        assert!(!zones_restrict(&[
            zone(ZoneType::Active, HALF),
            zone(ZoneType::Active, ALL)
        ]));
        assert!(zones_restrict(&[zone(ZoneType::Active, HALF)]));
        assert!(zones_restrict(&[
            zone(ZoneType::Active, ALL),
            zone(ZoneType::Inactive, HALF)
        ]));
    }

    /// The keys each synopsis plugin's schema declares (zm-next
    /// `plugins/*/*.schema.json`, `additionalProperties: false`): a key outside
    /// these makes the worker refuse the pipeline.
    #[test]
    fn synopsis_stages_only_use_keys_their_schemas_declare() {
        const REVIEW: &[&str] = &[
            "cutout_max_edge",
            "feather",
            "frame_height",
            "frame_width",
            "max_samples",
            "monitor_id",
            "ring_size",
            "sample_fps",
            "stream_filter",
        ];
        const MOTION: &[&str] = &[
            "background_learning_rate",
            "downscale",
            "enable_background_update",
            "enable_filtering",
            "enable_motion_map",
            "frame_height",
            "frame_width",
            "min_pixels",
            "monitor_id",
            "out_height",
            "out_width",
            "plate_dir",
            "plate_export",
            "plate_on_illum_change",
            "plate_refresh_secs",
            "threshold",
            "zone_aware",
        ];
        const DECODE: &[&str] = &[
            "codec",
            "gpu_output",
            "hw_decode",
            "hwaccel",
            "output_format",
            "scale",
            "stream_filter",
            "threads",
        ];
        let mut doc = generate_pipeline(
            3,
            "rtsp://c",
            "",
            "",
            &[],
            &test_cfg(),
            StoreMode::Event,
            Path::new("/e"),
            Analysis::Synopsis,
        );
        fill_monitor_frame(&mut doc, &frame(1920, 1080, false));
        fn check(node: &Value, seen: &mut Vec<String>) {
            let kind = node["kind"].as_str().unwrap_or_default();
            let allowed: Option<&[&str]> = match kind {
                "review_export" => Some(REVIEW),
                "motion_pixel_diff" => Some(MOTION),
                "decode_ffmpeg" => Some(DECODE),
                _ => None,
            };
            if let (Some(allowed), Some(cfg)) = (allowed, node["cfg"].as_object()) {
                for k in cfg.keys() {
                    assert!(
                        allowed.contains(&k.as_str()),
                        "{kind} does not declare `{k}`"
                    );
                }
                seen.push(kind.to_string());
            }
            for c in node["children"].as_array().into_iter().flatten() {
                check(c, seen);
            }
        }
        let mut seen = Vec::new();
        check(&doc["plugins"][0], &mut seen);
        assert!(seen.contains(&"review_export".to_string()));
        assert!(seen.contains(&"motion_pixel_diff".to_string()));
    }

    #[test]
    fn a_seeded_synopsis_graph_passes_graph_validation() {
        let g = default_processing_graph(&test_cfg(), Analysis::Synopsis);
        assert!(
            crate::service::zmnext::graph::validate_graph(&g).is_ok(),
            "{:?}",
            crate::service::zmnext::graph::validate_graph(&g)
        );
    }

    fn frame(width: u32, height: u32, stored: bool) -> MonitorFrame {
        MonitorFrame {
            monitor_id: 3,
            width,
            height,
            plate_dir: "/e/plates/3".into(),
            plate_log_dir: "/e/plate-log/3".into(),
            snapshot_dir: "/e/snapshots/3".into(),
            stored,
            record_audio: false,
            store_can_leave_sound_out: false,
        }
    }

    /// zm-next's picture stages do nothing until they are told the size of the
    /// pictures they get, which is the decoder's, not always the camera's.
    #[test]
    fn a_stored_graphs_stages_are_told_the_size_of_their_pictures() {
        let size = |decode: Value, streams: usize, stored: bool| {
            let mut doc = json!({"plugins": [{ "kind": "capture_rtsp_multi",
                "cfg": {"streams": vec![json!({}); streams]},
                "children": [{ "kind": "decode_ffmpeg", "cfg": decode, "children": [
                    { "kind": "detect_pose", "children": [{ "kind": "store_snapshot" }] },
                    { "kind": "lpr" }, { "kind": "tracker" }] }] }]});
            fill_monitor_frame(&mut doc, &frame(1920, 1080, stored));
            let stages = &doc["plugins"][0]["children"][0]["children"];
            assert!(stages[1].pointer("/cfg/frame_width").is_none(), "{doc}");
            assert!(stages[2].get("cfg").is_none(), "{doc}");
            let of = |node: &Value| {
                (node["cfg"]["frame_width"].as_u64()).zip(node["cfg"]["frame_height"].as_u64())
            };
            assert_eq!(of(&stages[0]), of(&stages[0]["children"][0]), "{doc}");
            of(&stages[0])
        };
        assert_eq!(size(json!({}), 1, true), Some((1920, 1080)));
        assert_eq!(size(json!({"scale": "720p"}), 1, true), Some((1280, 720)));
        assert_eq!(size(json!({"scale": "640x360"}), 2, true), Some((640, 360)));
        assert_eq!(size(json!({"scale": "0x0"}), 1, true), Some((1920, 1080)));
        // Two streams: only the main one's size is known.
        assert_eq!(size(json!({}), 2, true), None);
        assert_eq!(size(json!({"stream_filter": [1]}), 2, true), None);
        assert_eq!(
            size(json!({"stream_filter": [0]}), 2, true),
            Some((1920, 1080))
        );
        // The generated pipeline stays as it was.
        assert_eq!(size(json!({}), 1, false), None);
    }

    /// A broker drops a client when another connects by the same name.
    #[test]
    fn each_monitor_has_its_own_name_at_the_broker() {
        let mut doc = json!({"plugins": [{ "kind": "output_mqtt" },
            { "kind": "output_mqtt", "cfg": { "client_id": "mine" } }]});
        fill_monitor_frame(&mut doc, &frame(0, 0, true));
        assert_eq!(doc["plugins"][0]["cfg"]["client_id"], "zm-next-3");
        assert_eq!(doc["plugins"][1]["cfg"]["client_id"], "mine");
    }

    #[test]
    fn fill_sets_the_frame_size_and_plate_dir_but_keeps_explicit_values() {
        let mut doc = json!({ "plugins": [ { "kind": "capture_rtsp_multi", "children": [
            { "kind": "decode_ffmpeg", "children": [
                { "kind": "review_export", "cfg": { "monitor_id": 3 } } ] },
            { "kind": "decode_ffmpeg", "children": [
                { "kind": "motion_pixel_diff", "cfg": { "plate_export": true, "frame_width": 640 } } ] }
        ] } ] });
        fill_monitor_frame(&mut doc, &frame(1920, 1080, false));
        let kids = &doc["plugins"][0]["children"];
        let review = &kids[0]["children"][0]["cfg"];
        assert_eq!(
            (
                review["frame_width"].clone(),
                review["frame_height"].clone()
            ),
            (json!(1920), json!(1080))
        );
        assert!(review.get("plate_dir").is_none());
        let motion = &kids[1]["children"][0]["cfg"];
        assert_eq!(motion["frame_width"], 640, "an explicit size is kept");
        assert_eq!(motion["frame_height"], 1080);
        assert_eq!(motion["plate_dir"], "/e/plates/3");

        // Unknown size: nothing set, except where zm-next requires a number.
        let mut doc = json!({ "plugins": [
            { "kind": "review_export", "cfg": {} }, { "kind": "motion_pixel_diff" } ] });
        fill_monitor_frame(&mut doc, &frame(0, 0, false));
        assert_eq!(doc["plugins"][0]["cfg"]["frame_width"], 0);
        assert_eq!(doc["plugins"][0]["cfg"]["frame_height"], 0);
        assert!(doc["plugins"][1].pointer("/cfg/frame_width").is_none());
    }

    /// Where a worker writes images is the server's choice, not the graph's.
    #[test]
    fn fill_sets_the_image_directories_whatever_the_graph_says() {
        let mut doc = json!({ "plugins": [
            { "kind": "store_snapshot", "cfg": { "root": "/etc" }, "children": [
                { "kind": "motion_pixel_diff",
                  "cfg": { "plate_export": true, "plate_dir": "/etc" } } ] },
            { "kind": "store_snapshot" },
            { "kind": "lpr", "cfg": { "log_dir": true } },
            { "kind": "lpr", "cfg": { "log_dir": false } },
            { "kind": "lpr", "cfg": { "log_dir": "/etc" } }
        ] });
        fill_monitor_frame(&mut doc, &frame(640, 480, false));
        assert_eq!(doc["plugins"][0]["cfg"]["root"], "/e/snapshots/3");
        assert_eq!(doc["plugins"][1]["cfg"]["root"], "/e/snapshots/3");
        assert_eq!(doc["plugins"][2]["cfg"]["log_dir"], "/e/plate-log/3");
        assert_eq!(doc["plugins"][3]["cfg"], json!({}));
        assert_eq!(doc["plugins"][4]["cfg"], json!({}));
        assert_eq!(
            doc["plugins"][0]["children"][0]["cfg"]["plate_dir"],
            "/e/plates/3"
        );
    }

    #[test]
    fn split_url_credentials_strips_userinfo_and_decodes() {
        // Percent-encoded userinfo is split out and decoded; the rest is verbatim.
        let (clean, creds) = split_url_credentials(
            "rtsp://admin:plmokn09%29@192.168.0.225:554/Streaming/Channels/101?transportmode=mcast",
        );
        assert_eq!(
            clean,
            "rtsp://192.168.0.225:554/Streaming/Channels/101?transportmode=mcast"
        );
        assert_eq!(creds, Some(("admin".to_string(), "plmokn09)".to_string())));

        // No userinfo → unchanged, no creds.
        let (clean, creds) = split_url_credentials("rtsp://cam:554/s?x=1");
        assert_eq!(clean, "rtsp://cam:554/s?x=1");
        assert_eq!(creds, None);

        // Username only (no ':').
        let (clean, creds) = split_url_credentials("rtsp://user@host/s");
        assert_eq!(clean, "rtsp://host/s");
        assert_eq!(creds, Some(("user".to_string(), String::new())));

        // An '@' in the path must not be mistaken for userinfo.
        let (clean, creds) = split_url_credentials("rtsp://host/path@weird");
        assert_eq!(clean, "rtsp://host/path@weird");
        assert_eq!(creds, None);
    }

    #[test]
    fn compose_wraps_stored_graph_with_capture_and_store() {
        let cfg = test_cfg();
        // A stored processing graph: decode_detect -> tracker (no capture/store).
        let graph = json!({
            "plugins": [
                { "id": "detect", "kind": "decode_detect", "cfg": { "conf_threshold": 0.5 },
                  "children": [ { "id": "track", "kind": "tracker", "cfg": {} } ] }
            ]
        });
        let p = compose_pipeline(
            9,
            "rtsp://cam:554/main",
            "admin",
            "p@ss",
            &graph,
            &[],
            &cfg,
            StoreMode::Continuous,
            Path::new("/var/lib/zm/events"),
        )
        .expect("compose");

        // Top-level wraps a single capture node with the credentials split out.
        assert_eq!(p["name"], "monitor_9");
        let capture = &p["plugins"][0];
        assert_eq!(capture["kind"], "capture_rtsp_multi");
        assert_eq!(capture["cfg"]["streams"][0]["url"], "rtsp://cam:554/main");
        assert_eq!(capture["cfg"]["streams"][0]["username"], "admin");

        // capture children = [stored detect node ..., composed store node].
        let children = capture["children"].as_array().unwrap();
        assert_eq!(children[0]["kind"], "decode_detect");
        assert_eq!(children[0]["children"][0]["kind"], "tracker");
        let last = children.last().unwrap();
        assert_eq!(last["kind"], "store");
        assert_eq!(last["cfg"]["mode"], "continuous");
        assert_eq!(last["cfg"]["monitor_id"], 9);
    }

    #[test]
    fn compose_injects_zm_zones_into_zones_node() {
        let cfg = test_cfg();
        let graph = json!({
            "plugins": [
                { "id": "z", "kind": "zones",
                  "children": [ { "id": "m", "kind": "motion_pixel_diff", "cfg": {} } ] }
            ]
        });
        let zones = vec![
            ZoneSpec {
                name: "Yard".to_string(),
                coords: "0,0 100,0 100,100 0,100".to_string(),
                zm_type: "Active".to_string(),
                min_pixel_threshold: Some(25),
                max_pixel_threshold: None,
                percent: false,
                percent_coords: None,
                ..Default::default()
            },
            ZoneSpec {
                name: "Road".to_string(),
                coords: "0,0 10,0 10,10 0,10".to_string(),
                zm_type: "Preclusive".to_string(),
                min_pixel_threshold: None,
                max_pixel_threshold: None,
                percent: false,
                percent_coords: None,
                ..Default::default()
            },
        ];
        let p = compose_pipeline(
            1,
            "rtsp://c",
            "",
            "",
            &graph,
            &zones,
            &cfg,
            StoreMode::Event,
            Path::new("/e"),
        )
        .expect("compose");

        let zones_node = &p["plugins"][0]["children"][0];
        assert_eq!(zones_node["kind"], "zones");
        // The plugin looks for a `zones` array inside the value, and reads
        // ZoneMinder's column names; a bare array of points loads nothing.
        let injected = zones_node["cfg"]["zones"]["zones"].as_array().unwrap();
        assert_eq!(injected.len(), 2);
        assert_eq!(injected[0]["Name"], "Yard");
        assert_eq!(injected[0]["Type"], "Active");
        assert_eq!(injected[0]["Coords"], "0,0 100,0 100,100 0,100");
        assert_eq!(injected[0]["MinPixelThreshold"], 25);
        assert_eq!(injected[1]["Type"], "Preclusive");
    }

    /// The `zones` plugin works in pixels. ZoneMinder keeps a percent zone's
    /// limits as a share of the zone's area (`Zone::Build`), so they are
    /// converted with it.
    #[test]
    fn zones_node_gets_limits_in_pixels() {
        let mut percent = zone_model(Units::Percent, ZoneType::Active, "0,0 50,0 50,50 0,50");
        percent.id = 7;
        percent.min_alarm_pixels = Some(rust_decimal::Decimal::new(25, 1)); // 2.5 %
        percent.max_blob_pixels = Some(rust_decimal::Decimal::from(50));
        percent.filter_x = Some(5);
        let mut pixels = zone_model(Units::Pixels, ZoneType::Inactive, "0,0 10,0 10,10");
        pixels.min_alarm_pixels = Some(rust_decimal::Decimal::from(300));
        let rows = zones_plugin_rows(&zone_specs_from_models(&[percent, pixels], 200, 100));
        // Half of 200 x half of 100 is 5000 pixels.
        assert_eq!(rows[0]["Id"], 7);
        assert_eq!(rows[0]["Coords"], "0,0 100,0 100,50 0,50");
        assert_eq!(rows[0]["CheckMethod"], "Blobs");
        assert_eq!(rows[0]["MinAlarmPixels"], 125);
        assert_eq!(rows[0]["MaxBlobPixels"], 2500);
        assert_eq!(rows[0]["FilterX"], 5);
        assert!(rows[0].get("FilterY").is_none(), "unset: plugin default");
        assert_eq!(rows[1]["Type"], "Inactive");
        assert_eq!(rows[1]["MinAlarmPixels"], 300);

        // No frame size: percent can't become pixels, so that zone is left out.
        let one = zone_model(Units::Percent, ZoneType::Active, "0,0 50,0 50,50");
        assert!(zones_plugin_rows(&zone_specs_from_models(&[one], 0, 0)).is_empty());
    }

    /// Enabling zm-next used to store a graph with no zones, which then hid
    /// the monitor's zones for good.
    #[test]
    fn compose_gives_decode_detect_the_monitors_zones() {
        let graph = json!({ "plugins": [
            { "id": "a", "kind": "decode_detect", "cfg": { "conf_threshold": 0.5 } },
            { "id": "b", "kind": "decode_detect",
              "cfg": { "zones": [ { "name": "mine", "points": [[0, 0], [1, 0], [1, 1]] } ] } }
        ] });
        let zones = zone_specs_from_models(
            &[
                zone_model(Units::Percent, ZoneType::Active, "0,0 50,0 50,50"),
                zone_model(Units::Percent, ZoneType::Inactive, "0,0 9,0 9,9"),
            ],
            1920,
            1080,
        );
        let p = compose_pipeline(
            1,
            "rtsp://c",
            "",
            "",
            &graph,
            &zones,
            &test_cfg(),
            StoreMode::Event,
            Path::new("/e"),
        )
        .expect("compose");
        let nodes = p["plugins"][0]["children"].as_array().unwrap();
        let given = nodes[0]["cfg"]["zones"].as_array().unwrap();
        assert_eq!(given.len(), 2);
        assert_eq!(given[0]["units"], "percent");
        assert_eq!(given[0]["points"], json!([[0, 0], [50, 0], [50, 50]]));
        // ZoneMinder's Inactive zones silence what is inside them.
        assert_eq!(given[1]["type"], "Inactive");
        // Zones written into the graph by hand stay as written.
        assert_eq!(nodes[1]["cfg"]["zones"][0]["name"], "mine");
    }

    #[test]
    fn default_processing_graph_is_a_valid_capture_free_seed() {
        let cfg = test_cfg();
        let g = default_processing_graph(&cfg, Analysis::Detect);
        let kinds: Vec<&str> = g["plugins"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["kind"].as_str().unwrap())
            .collect();
        // Seeds the detector but never the composed capture/store nodes.
        assert!(kinds.contains(&"decode_detect"), "kinds: {kinds:?}");
        assert!(!kinds.contains(&"store"), "kinds: {kinds:?}");
        assert!(!kinds.contains(&"capture_rtsp_multi"), "kinds: {kinds:?}");
        // And it passes the stored-graph validator (so PUT/enable accept it).
        assert!(crate::service::zmnext::graph::validate_graph(&g).is_ok());
    }

    #[test]
    fn privacy_zone_switches_default_to_transcode_topology() {
        let cfg = test_cfg();
        let zones = vec![
            ZoneSpec {
                name: "Front".to_string(),
                coords: "0,0 640,0 640,480 0,480".to_string(),
                zm_type: "Active".to_string(),
                min_pixel_threshold: Some(25),
                max_pixel_threshold: None,
                percent: false,
                percent_coords: None,
                ..Default::default()
            },
            ZoneSpec {
                name: "Neighbour".to_string(),
                coords: "10,10 50,10 50,50 10,50".to_string(),
                zm_type: "Privacy".to_string(),
                min_pixel_threshold: None,
                max_pixel_threshold: None,
                percent: true,
                percent_coords: Some("10,10 50,10 50,50 10,50".to_string()),
                ..Default::default()
            },
        ];
        let p = generate_pipeline(
            5,
            "rtsp://cam/main",
            "",
            "",
            &zones,
            &cfg,
            StoreMode::Continuous,
            Path::new("/e"),
            Analysis::Detect,
        );
        // capture -> { decode -> privacy_mask -> gate -> detect_onnx,
        //              decode -> privacy_mask -> encode -> store }
        let capture = &p["plugins"][0];
        assert!(find(&capture["children"][0], "detect_onnx").is_some());
        let decode = &capture["children"][1];
        assert_eq!(decode["kind"], "decode_ffmpeg");
        let privacy = &decode["children"][0];
        assert_eq!(privacy["kind"], "privacy_mask");
        // The Privacy zone became one masked region (a polygon of points).
        let regions = privacy["cfg"]["regions"].as_array().unwrap();
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0][0], json!([10, 10]));
        let pchildren = privacy["children"].as_array().unwrap();
        let encode = pchildren
            .iter()
            .find(|c| c["kind"] == "encode_ffmpeg")
            .unwrap();
        // The recorder hangs off the encoder, so it stores the masked stream.
        assert_eq!(encode["children"][0]["kind"], "store");
    }

    /// Every kind of pipeline zm-api makes, given to a real zm-core: each setting is
    /// one it has, and every stage starts. Runs where a zm-next is installed, or
    /// with `ZMNEXT_WORKER` naming a `zm-core`.
    #[test]
    fn a_real_worker_takes_every_kind_of_pipeline() {
        use crate::service::zmnext::{control, fit, installed};
        use std::io::{BufRead, BufReader, Write};
        use std::process::{Command, Stdio};
        let worker = match std::env::var("ZMNEXT_WORKER") {
            Ok(file) => PathBuf::from(file),
            Err(_) => crate::daemon::config::DaemonConfig::default()
                .resolve_worker_binary(&crate::configure::zmnext::WorkerConfig::default().binary),
        };
        if !worker.is_file() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let schemas = installed::schemas(&worker);
        let detection = zone_model(Units::Percent, ZoneType::Active, "0,0 50,0 50,50");
        let privacy = zone_model(Units::Percent, ZoneType::Privacy, "0,0 9,0 9,9");
        let lost = zone_model(Units::Pixels, ZoneType::Privacy, "0,0 9,0 9,9");
        let mut runs = Vec::new();
        for (cfg, on) in [(test_cfg(), "GPU"), (on_processor(), "processor")] {
            for (zones, size, which) in [
                (vec![detection.clone()], 1080, "plain"),
                (vec![detection.clone(), privacy.clone()], 1080, "masked"),
                (vec![lost.clone()], 0, "unplaced"),
            ] {
                for analysis in [Analysis::Off, Analysis::Detect, Analysis::Synopsis] {
                    for mode in [StoreMode::None, StoreMode::Event, StoreMode::Both] {
                        let what = format!("{on}, {which}, {analysis:?}, {mode:?}");
                        let zones = zone_specs_from_models(&zones, size * 16 / 9, size);
                        let source = "rtsp://127.0.0.1:9/none";
                        let mut doc = generate_pipeline(
                            1,
                            source,
                            "",
                            "",
                            &zones,
                            &cfg,
                            mode,
                            dir.path(),
                            analysis,
                        );
                        let mut frame = frame(size * 16 / 9, size, false);
                        frame.plate_dir = dir.path().join("plates");
                        fill_monitor_frame(&mut doc, &frame);
                        fit::leave_out_unknown(&mut doc, &schemas);
                        let rule = control::SecretRule::LiteralOrReference;
                        let errors = control::validate_graph_with_schemas(&doc, &schemas, rule);
                        assert!(errors.is_empty(), "{what}: {errors:?}");
                        if matches!(mode, StoreMode::Both) {
                            runs.push((what, doc));
                        }
                    }
                }
            }
        }
        // A stored one, with a mask of its own and stages that keep pictures.
        let snapshot = || json!({"kind": "store_snapshot"});
        let own = json!({"kind": "privacy_mask", "children": [snapshot()],
            "cfg": {"regions": [[[0, 0], [9, 0], [9, 9]]]}});
        let gate = json!({"kind": "motion_gate", "children": [snapshot()]});
        let graph = json!({"plugins": [{"kind": "decode_ffmpeg", "cfg": {"output_format": "rgb24"},
            "children": [gate, own]}]});
        let zones = zone_specs_from_models(&[privacy], 1920, 1080);
        let (cfg, mode, url) = (test_cfg(), StoreMode::Both, "rtsp://127.0.0.1:1/none");
        let doc = compose_pipeline(7, url, "", "", &graph, &zones, &cfg, mode, dir.path());
        let mut doc = doc.unwrap();
        let mut frame = frame(1920, 1080, true);
        frame.snapshot_dir = dir.path().join("snapshots");
        fill_monitor_frame(&mut doc, &frame);
        assert!(hide_what_the_graph_hides(&mut doc, 1920, 1080));
        fit::leave_out_unknown(&mut doc, &schemas);
        let rule = control::SecretRule::LiteralOrReference;
        let errors = control::validate_graph_with_schemas(&doc, &schemas, rule);
        assert!(errors.is_empty(), "stored: {errors:?}");
        runs.push(("stored".into(), doc));

        for (what, doc) in runs {
            let mut child = Command::new(&worker)
                .args(["--pipeline", "-"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(std::fs::File::create(dir.path().join("log")).unwrap())
                .spawn()
                .unwrap();
            let mut stdin = child.stdin.take().unwrap();
            stdin.write_all(doc.to_string().as_bytes()).unwrap();
            drop(stdin);
            let lines = BufReader::new(child.stdout.take().unwrap()).lines();
            let runs = lines
                .map_while(Result::ok)
                .any(|line| line.contains("Pipeline running"));
            let _ = child.kill();
            let _ = child.wait();
            let log = std::fs::read(dir.path().join("log")).unwrap();
            let log = String::from_utf8_lossy(&log);
            assert!(
                runs && !log.contains("did not start"),
                "{what}: {log}\n{doc}"
            );
        }
    }
}
