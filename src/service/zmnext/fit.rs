//! Fits a pipeline to an older zm-next, which lacks settings zm-api knows. A
//! worker refuses a `configure` with a setting it doesn't have, and one that
//! starts with it doesn't act on it.
//!
//! Only for the plugins that gained settings ([`KINDS`]). Anywhere else, such as
//! in a privacy mask, a setting that goes missing without a word could show what
//! was meant to stay hidden, so there the worker's refusal stands.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{Map, Value};

use super::control::PathError;
use super::onnx_info;

const KINDS: &[&str] = &[
    "decode_detect",
    "detect_onnx",
    "detect_seg",
    "motion_gate",
    "describe_vlm",
    "llm_event_review",
    "audio_detect",
    "analytics_rules",
    "encode_ffmpeg",
];

/// Settings zm-api adds to its own detector where they help. A zm-next without
/// them worked before, and there is nothing for the operator to do about it.
const EXTRAS: &[(&str, &str)] = &[
    ("detect_onnx", "low_priority"),
    ("motion_gate", "background_seconds"),
    ("motion_gate", "probe_interval"),
    ("motion_gate", "motion_events"),
];

/// Kind to settings schema, as a worker or its files give them.
type Schemas = BTreeMap<String, Value>;

/// Leave out of `pipeline` what a worker with these `schemas` doesn't have, and
/// say what that was.
pub fn leave_out_unknown(pipeline: &mut Value, schemas: &Schemas) -> Vec<String> {
    let mut left_out = Vec::new();
    if let Some(nodes) = pipeline.get_mut("plugins").and_then(Value::as_array_mut) {
        walk(nodes, schemas, &mut left_out);
    }
    left_out
}

fn walk(nodes: &mut Vec<Value>, schemas: &Schemas, left_out: &mut Vec<String>) {
    let mut kept = Vec::new();
    for mut node in std::mem::take(nodes) {
        if let Some(children) = node.get_mut("children").and_then(Value::as_array_mut) {
            walk(children, schemas, left_out);
        }
        let kind = node["kind"].as_str().unwrap_or_default().to_string();
        let schema = schemas.get(&kind).filter(|schema| {
            KINDS.contains(&kind.as_str()) && schema["additionalProperties"] == false
        });
        let cfg = node.get_mut("cfg").and_then(Value::as_object_mut);
        if let (Some(schema), Some(cfg)) = (schema, cfg) {
            if let Some(provider) = unknown_provider(&kind, cfg, schema) {
                // Without it the pictures and the key go to another server.
                left_out.push(format!("the `{kind}` stage, which needs `{provider}`"));
                if let Some(Value::Array(children)) = node.get_mut("children").map(Value::take) {
                    kept.extend(children);
                }
                continue;
            }
            cfg.retain(|key, _| {
                let known = schema["properties"].get(key).is_some();
                if !known && !EXTRAS.contains(&(kind.as_str(), key)) {
                    left_out.push(format!("`{kind}` setting `{key}`"));
                }
                known
            });
            let types = schema.pointer("/properties/rules/items/properties/type/enum");
            if let (Some(types), Some(rules)) = (
                types.and_then(Value::as_array),
                cfg.get_mut("rules").and_then(Value::as_array_mut),
            ) {
                rules.retain(|rule| {
                    let known = types.contains(&rule["type"]);
                    if !known {
                        left_out.push(format!("a `{kind}` rule of type {}", rule["type"]));
                    }
                    known
                });
            }
        }
        kept.push(node);
    }
    *nodes = kept;
}

/// The company a vision stage is meant for, when its plugin can't reach it.
/// Before zm-next had providers, `llm_event_review` took any name and used its
/// `server_url` whatever it was, or a server on this machine without one. `openai`
/// meant a server that speaks like OpenAI's.
fn unknown_provider(kind: &str, cfg: &Map<String, Value>, schema: &Value) -> Option<String> {
    let provider = cfg.get("provider")?.as_str().filter(|p| *p != "local")?;
    let address = cfg.get("server_url").and_then(Value::as_str);
    let known = match schema["properties"].get("provider") {
        None => false,
        Some(rules) => match rules["enum"].as_array() {
            Some(names) => names.iter().any(|name| name == provider),
            None => {
                provider == "openai"
                    || kind == "llm_event_review" && address.is_some_and(|url| !url.is_empty())
            }
        },
    };
    (!known).then(|| provider.to_string())
}

/// Why a detector with the settings `schema` can't use the model `file`: an
/// older one reads only YOLO26's results and finds nothing, or nonsense, in
/// another's.
pub fn unreadable(file: &Path, schema: &Value) -> Option<String> {
    if schema["properties"].is_null() || schema["properties"].get("model_format").is_some() {
        return None;
    }
    let format = onnx_info::read(file).format?;
    (format != "nms_free").then(|| {
        "the zm-next here is too old for this model: it reads YOLO26 models only".to_string()
    })
}

/// [`unreadable`] for every detector in a graph that has its models' paths.
pub fn unreadable_models(graph: &Value, schemas: &Schemas) -> Vec<PathError> {
    fn walk(nodes: &Value, at: &str, schemas: &Schemas, out: &mut Vec<PathError>) {
        for (i, node) in nodes.as_array().into_iter().flatten().enumerate() {
            let at = format!("{at}[{i}]");
            let kind = node["kind"].as_str().unwrap_or_default();
            let file = node["cfg"]["model_path"].as_str();
            if let (true, Some(schema), Some(file)) = (
                matches!(kind, "decode_detect" | "detect_onnx"),
                schemas.get(kind),
                file,
            ) {
                let why = unreadable(Path::new(file), schema);
                out.extend(why.map(|why| PathError::new(format!("{at}.cfg.model_path"), why)));
            }
            walk(&node["children"], &format!("{at}.children"), schemas, out);
        }
    }
    let mut out = Vec::new();
    walk(&graph["plugins"], "plugins", schemas, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn schemas(all: Value) -> Schemas {
        let all: BTreeMap<String, Value> = serde_json::from_value(all).unwrap();
        all.into_iter()
            .map(|(kind, properties)| {
                let schema = json!({"additionalProperties": false, "properties": properties});
                (kind, schema)
            })
            .collect()
    }

    fn older() -> Schemas {
        schemas(json!({
            "decode_detect": {"model_path": {}, "conf_threshold": {}},
            "describe_vlm": {"server_url": {}, "model": {}},
            "llm_event_review": {"provider": {"type": "string"}, "server_url": {}, "api_key": {}},
            "analytics_rules": {"rules": {"items": {"properties": {
                "type": {"enum": ["intrusion", "fall"]}}}}},
            "privacy_mask": {"regions": {}},
        }))
    }

    #[test]
    fn an_older_worker_gets_only_what_it_has() {
        let mut doc = json!({"plugins": [{"kind": "capture", "cfg": {"new": 1}, "children": [
            {"kind": "decode_detect",
             "cfg": {"model_path": "m", "conf_threshold": 0.5, "model_format": "d_fine"},
             "children": [{"kind": "analytics_rules", "cfg": {"rules": [
                 {"type": "intrusion"}, {"type": "sound", "sounds": ["Glass"]}]}}]},
            {"kind": "describe_vlm", "cfg": {"provider": "local", "model": "m"}},
        ]}]});
        let left_out = leave_out_unknown(&mut doc, &older());
        assert_eq!(left_out.len(), 3, "{left_out:?}");
        assert_eq!(
            doc,
            json!({"plugins": [{"kind": "capture", "cfg": {"new": 1}, "children": [
                {"kind": "decode_detect", "cfg": {"model_path": "m", "conf_threshold": 0.5},
                 "children": [{"kind": "analytics_rules",
                               "cfg": {"rules": [{"type": "intrusion"}]}}]},
                {"kind": "describe_vlm", "cfg": {"model": "m"}},
            ]}]})
        );
        let before = doc.clone();
        assert!(leave_out_unknown(&mut doc, &older()).is_empty());
        assert_eq!(doc, before);
    }

    /// What zm-api adds by itself goes without a word, what was asked for doesn't.
    #[test]
    fn the_extras_of_zm_apis_own_detector_are_left_out_quietly() {
        let old = schemas(json!({"motion_gate": {"gate": {}}, "detect_onnx": {"model_path": {}}}));
        let mut doc = json!({"plugins": [{"kind": "motion_gate",
            "cfg": {"gate": true, "probe_interval": 5, "background_seconds": 2,
                    "motion_events": false},
            "children": [{"kind": "detect_onnx",
                "cfg": {"model_path": "m", "low_priority": true, "max_fps": 5}}]}]});
        let left_out = leave_out_unknown(&mut doc, &old);
        assert_eq!(left_out, ["`detect_onnx` setting `max_fps`"]);
        assert_eq!(
            doc,
            json!({"plugins": [{"kind": "motion_gate", "cfg": {"gate": true}, "children": [
                {"kind": "detect_onnx", "cfg": {"model_path": "m"}}]}]})
        );
    }

    /// An older `describe_vlm` would send the pictures to its default server.
    #[test]
    fn a_vision_stage_never_goes_to_another_server() {
        let run = |kind: &str, provider: &str, schemas: &Schemas| {
            let mut doc = json!({"plugins": [{"kind": kind,
                "cfg": {"provider": provider, "server_url": ""},
                "children": [{"kind": "output_mqtt"}]}]});
            leave_out_unknown(&mut doc, schemas);
            doc["plugins"][0]["kind"].as_str().unwrap().to_string()
        };
        let old = older();
        assert_eq!(run("describe_vlm", "openai", &old), "output_mqtt");
        assert_eq!(run("describe_vlm", "custom", &old), "output_mqtt");
        assert_eq!(run("describe_vlm", "local", &old), "describe_vlm");
        assert_eq!(run("llm_event_review", "gemini", &old), "output_mqtt");
        assert_eq!(run("llm_event_review", "openai", &old), "llm_event_review");
        // It goes where it is sent, by whatever name.
        let named = json!({"plugins": [{"kind": "llm_event_review",
            "cfg": {"provider": "ollama", "server_url": "http://nas:11434/v1"}}]});
        let mut kept = named.clone();
        assert!(leave_out_unknown(&mut kept, &old).is_empty());
        assert_eq!(kept, named);
        let new = schemas(json!({"describe_vlm": {
            "provider": {"enum": ["local", "openai"]}, "server_url": {}}}));
        assert_eq!(run("describe_vlm", "openai", &new), "describe_vlm");
        assert_eq!(run("describe_vlm", "gemini", &new), "output_mqtt");
    }

    /// A mask that goes missing shows what it hid.
    #[test]
    fn other_plugins_are_left_to_the_worker() {
        let doc = json!({"plugins": [
            {"kind": "privacy_mask", "cfg": {"regions": [], "units": "percent"}},
            {"kind": "unknown", "cfg": {"a": 1}}]});
        let mut fitted = doc.clone();
        assert!(leave_out_unknown(&mut fitted, &older()).is_empty());
        assert_eq!(fitted, doc);
    }

    #[test]
    fn an_older_detector_reads_yolo26_only() {
        use onnx_info::fake;
        let dir = tempfile::tempdir().unwrap();
        let paths = |bytes: Vec<u8>, schemas: &Schemas| {
            let file = dir.path().join("m.onnx");
            std::fs::write(&file, bytes).unwrap();
            let graph = json!({"plugins": [{"kind": "tracker", "children": [
                {"kind": "decode_detect", "cfg": {"model_path": file}}]}]});
            let found = unreadable_models(&graph, schemas);
            found.into_iter().map(|e| e.path).collect::<Vec<_>>()
        };
        let at = "plugins[0].children[0].cfg.model_path";
        assert_eq!(paths(fake::d_fine(), &older()), [at]);
        assert!(paths(fake::yolo26(""), &older()).is_empty());
        assert!(paths(b"unknown".to_vec(), &older()).is_empty());
        let new = schemas(json!({"decode_detect": {"model_format": {}}}));
        assert!(paths(fake::d_fine(), &new).is_empty());
        let unsaid = BTreeMap::from([("decode_detect".to_string(), Value::Null)]);
        assert!(paths(fake::d_fine(), &unsaid).is_empty());
    }
}
