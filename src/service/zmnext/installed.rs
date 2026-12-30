//! What the zm-next installed on this server offers, read from the files beside
//! its worker (`plugins/manifest.json` and each plugin's schema). No worker has
//! to run, so a monitor can be set up before it is switched to zm-next.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::Value;

/// A plugin and the JSON Schema of its settings, as zm-next wrote it.
#[derive(Debug, Clone, PartialEq)]
pub struct Plugin {
    pub kind: String,
    /// `None`: the plugin comes without one, and takes any setting.
    pub schema: Option<Value>,
}

impl Plugin {
    fn text(&self, pointer: &str) -> Option<&str> {
        self.schema.as_ref()?.pointer(pointer)?.as_str()
    }

    pub fn version(&self) -> Option<&str> {
        self.text("/x-plugin-version")
    }

    /// Whether an operator may put it in a pipeline. zm-api adds the capture,
    /// the recorder and the monitor's zones itself, and zm-next gives no `x-ui`
    /// to a plugin that isn't for users.
    pub fn is_offered(&self) -> bool {
        self.kind != "zones"
            && self
                .text("/x-ui/group")
                .is_some_and(|group| !matches!(group, "source" | "record"))
    }
}

fn read(path: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn manifest(worker: &Path) -> Option<Value> {
    read(&worker.with_file_name("plugins").join("manifest.json"))
}

/// The settings schema of the plugin `kind` beside `worker`.
pub fn schema(worker: &Path, kind: &str) -> Option<Value> {
    let dir = worker.with_file_name("plugins").join(kind);
    read(&dir.join(format!("{kind}.schema.json")))
}

/// Whether the plugin `kind` beside `worker` has the setting `key`. A worker
/// refuses a pipeline with a key it doesn't know.
pub fn has_setting(worker: &Path, kind: &str, key: &str) -> bool {
    schema(worker, kind).is_some_and(|schema| schema["properties"].get(key).is_some())
}

/// Whether the encoder beside `worker` has the setting `key`. Without
/// `output_stream_id`, in early builds that call themselves 0.1.0, nothing can be told
/// to take the encoded video. A worker with no plugins beside it is taken for a
/// current one.
pub fn encoder_has(worker: &Path, key: &str) -> bool {
    let dir = worker.with_file_name("plugins").join("encode_ffmpeg");
    has_setting(worker, "encode_ffmpeg", key) || !dir.exists()
}

/// Every plugin beside `worker`, in the manifest's order. Empty for a zm-next
/// that has no manifest.
pub fn plugins(worker: &Path) -> Vec<Plugin> {
    let manifest = manifest(worker).unwrap_or_default();
    manifest["plugins"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| p["kind"].as_str())
        .map(|kind| Plugin {
            kind: kind.to_string(),
            schema: schema(worker, kind),
        })
        .collect()
}

/// Kind to schema for every plugin beside `worker`, as
/// [`super::control::validate_graph_with_schemas`] takes them.
pub fn schemas(worker: &Path) -> BTreeMap<String, Value> {
    plugins(worker)
        .into_iter()
        .map(|p| (p.kind, p.schema.unwrap_or_default()))
        .collect()
}

/// The hardware `worker` was built to detect with, as it says itself. `None` for
/// one that can't be asked: before 0.2.0 it had to run for that.
pub async fn backends(worker: &Path) -> Option<Vec<String>> {
    let ask = tokio::process::Command::new(worker)
        .arg("--catalog")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let said = tokio::time::timeout(std::time::Duration::from_secs(10), ask);
    let output = said.await.ok()?.ok().filter(|o| o.status.success())?;
    let catalog: Value = serde_json::from_slice(&output.stdout).ok()?;
    serde_json::from_value(catalog.pointer("/hw/backends")?.clone()).ok()
}

/// Leave out of the `decode_detect` schema's hardware choices the ones this
/// server can't use: zm-next's schema lists every one it knows, and a detector
/// given another runs without detecting anything. `built_for` is what a worker
/// here says it was built for, `None` when none has said. `shared_inference`:
/// detectors here use `zm-infer`, which `cpu` needs.
pub fn limit_hardware(schema: &mut Value, built_for: Option<&[String]>, shared_inference: bool) {
    let Some(choices) = schema
        .pointer_mut("/properties/hw/enum")
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    choices.retain(|choice| match (choice.as_str(), built_for) {
        (Some("auto"), _) => true,
        (Some("cpu"), _) => shared_inference,
        (Some(hw), Some(built_for)) => built_for.iter().any(|b| b == hw),
        (Some(hw), None) => (hw == "metal") == cfg!(target_os = "macos"),
        (None, _) => true,
    });
}

/// Make the `lpr` schema's log folder a switch, as a graph gives it.
pub fn switch_plate_log(schema: &mut Value) {
    if let Some(setting) = schema.pointer_mut("/properties/log_dir") {
        *setting = serde_json::json!({
            "type": "boolean",
            "title": "Keep a log",
            "default": false,
            "description": "Keeps a daily list of vehicles on the server, with pictures of the \
                plate. Check your local rules before you store other people's plates.",
            "x-advanced": true,
        });
    }
}

/// zm-next's version, if its manifest gives one.
pub fn version(worker: &Path) -> Option<String> {
    Some(manifest(worker)?["version"].as_str()?.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[cfg(unix)]
    #[tokio::test]
    async fn a_worker_says_what_it_was_built_for() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let worker = dir.path().join("zm-core");
        assert_eq!(backends(&worker).await, None, "not there");
        for (script, said) in [
            (
                r#"[ "$1" = --catalog ] && echo '{"hw": {"backends": ["cuda"]}}'"#,
                Some(vec!["cuda".to_string()]),
            ),
            (r#"echo '{"hw": {"backends": []}}'"#, Some(vec![])),
            ("echo 'unknown argument' >&2; exit 64", None),
        ] {
            let other = dir.path().join("next");
            std::fs::write(&other, format!("#!/bin/sh\n{script}\n")).unwrap();
            std::fs::set_permissions(&other, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::rename(&other, &worker).unwrap();
            assert_eq!(backends(&worker).await, said, "{script}");
        }
    }

    #[test]
    fn hardware_choices_are_the_ones_this_server_can_use() {
        let left = |built_for: Option<&[&str]>, shared| {
            let mut schema = json!({"properties": {
                "hw": {"enum": ["auto", "cpu", "cuda", "metal", "vaapi"]}}});
            let built_for: Option<Vec<String>> =
                built_for.map(|b| b.iter().map(|s| s.to_string()).collect());
            limit_hardware(&mut schema, built_for.as_deref(), shared);
            schema["properties"]["hw"]["enum"].clone()
        };
        assert_eq!(left(Some(&["vaapi"]), false), json!(["auto", "vaapi"]));
        assert_eq!(left(Some(&["cuda"]), true), json!(["auto", "cpu", "cuda"]));
        assert_eq!(left(Some(&[]), false), json!(["auto"]));
        let unasked = if cfg!(target_os = "macos") {
            json!(["auto", "metal"])
        } else {
            json!(["auto", "cuda", "vaapi"])
        };
        assert_eq!(left(None, false), unasked);

        let mut other = json!({"properties": {"hw": {"type": "string"}}});
        limit_hardware(&mut other, None, false);
        assert_eq!(other, json!({"properties": {"hw": {"type": "string"}}}));
    }

    #[test]
    fn reads_the_plugins_beside_the_worker() {
        let dir = tempfile::tempdir().unwrap();
        let worker = dir.path().join("zm-core");
        assert!(plugins(&worker).is_empty() && version(&worker).is_none());

        let put = |kind: &str, schema: &Value| {
            let at = dir.path().join("plugins").join(kind);
            std::fs::create_dir_all(&at).unwrap();
            std::fs::write(at.join(format!("{kind}.schema.json")), schema.to_string()).unwrap();
        };
        // What zm-api doesn't know about goes through as it is.
        let tracker = json!({"x-plugin-version": "1.2.0", "x-ui": {"group": "track"}, "x-new": [1],
            "properties": {"gate": {"type": "number", "$comment": "c", "x-unit": "px"}}});
        put("tracker", &tracker);
        for (kind, group) in [
            ("capture", "source"),
            ("store", "record"),
            ("zones", "motion"),
        ] {
            put(kind, &json!({"x-ui": {"group": group}}));
        }
        put("quiet", &json!({"properties": {}}));
        let kinds = ["zones", "tracker", "hello", "capture", "store", "quiet"];
        let list: Vec<Value> = kinds.iter().map(|k| json!({ "kind": k })).collect();
        std::fs::write(
            dir.path().join("plugins/manifest.json"),
            json!({"version": "0.2.0", "plugins": list}).to_string(),
        )
        .unwrap();

        let all = plugins(&worker);
        assert_eq!(all.iter().map(|p| &p.kind).collect::<Vec<_>>(), kinds);
        let offered: Vec<&Plugin> = all.iter().filter(|p| p.is_offered()).collect();
        assert_eq!(offered.len(), 1, "{offered:?}");
        assert_eq!(offered[0].schema, Some(tracker));
        assert_eq!(offered[0].version(), Some("1.2.0"));
        assert_eq!(version(&worker).as_deref(), Some("0.2.0"));
        assert_eq!(schemas(&worker)["hello"], Value::Null);
        assert!(has_setting(&worker, "tracker", "gate"));
        assert!(!has_setting(&worker, "tracker", "max_fps"));
        assert!(!has_setting(&worker, "missing", "gate"));
    }
}
