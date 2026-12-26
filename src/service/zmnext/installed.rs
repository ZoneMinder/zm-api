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

/// zm-next's version, if its manifest gives one.
pub fn version(worker: &Path) -> Option<String> {
    Some(manifest(worker)?["version"].as_str()?.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
