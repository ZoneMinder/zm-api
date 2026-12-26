//! Which model files a stored zm-next graph may load.
//!
//! A graph names a model from the registry (`AI_Models`, which only System
//! editors change) and never a path:
//!
//! ```json
//! {"kind": "detect_pose", "cfg": {"model_path": {"$model": "yolo-pose"}}}
//! ```
//!
//! The path is put in when the pipeline is composed for the worker, so whoever
//! may edit a monitor can't make the worker open a file of their choosing. The
//! registry isn't taken at its word either, since ZoneMinder's own pages write
//! it too: the file has to be an `.onnx` file inside the models directory, with
//! links followed. That is checked when a graph is saved and again each time a
//! worker's pipeline is made.
//!
//! A detector whose graph names no model gets the configured one
//! (`[zmnext.pipeline].model_path`). The administrator chose that in the
//! server's own settings, so it is used as it is.

use std::path::{Path, PathBuf};

use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};
use serde_json::{json, Value};

use crate::configure::zmnext::PipelineConfig;
use crate::entity::ai_models;
use crate::error::AppResult;

/// `(plugin kind, cfg key)` pairs that name a model file.
pub const MODEL_KEYS: &[(&str, &str)] = &[
    ("decode_detect", "model_path"),
    ("detect_onnx", "model_path"),
    ("detect_onnx", "reid_model_path"),
    ("detect_openvocab", "model_path"),
    ("detect_pose", "model_path"),
    ("detect_seg", "model_path"),
    ("audio_detect", "model_path"),
    ("recognize_face", "detector_model_path"),
    ("recognize_face", "embedder_model_path"),
    ("lpr", "detector_model_path"),
    ("lpr", "ocr_model_path"),
];

/// The plugins the configured model is for.
const DEFAULTED: &[&str] = &["decode_detect", "detect_onnx"];

/// Whether `key` in a `kind` node's cfg names a model file.
pub fn is_model_key(kind: &str, key: &str) -> bool {
    MODEL_KEYS.contains(&(kind, key))
}

/// The registry name a `{"$model": name}` value refers to, if `v` is one.
pub fn model_name(v: &Value) -> Option<&str> {
    let obj = v.as_object()?;
    if obj.len() != 1 {
        return None;
    }
    obj.get("$model")?.as_str().filter(|n| !n.is_empty())
}

/// The models a graph may use on this server.
#[derive(Debug, Clone)]
pub struct Models {
    /// The configured model, for a detector that names none.
    default: PathBuf,
    dir: PathBuf,
    /// Enabled registry rows with a path: name, path.
    registered: Vec<(String, String)>,
}

impl Models {
    pub async fn load(db: &sea_orm::DatabaseConnection, cfg: &PipelineConfig) -> AppResult<Self> {
        let rows = ai_models::Entity::find()
            .filter(ai_models::Column::Enabled.eq(1))
            .order_by_asc(ai_models::Column::Name)
            .all(db)
            .await?;
        Ok(Self::new(
            cfg,
            rows.into_iter()
                .filter_map(|m| Some((m.name, m.model_path.filter(|p| !p.is_empty())?)))
                .collect(),
        ))
    }

    pub(super) fn new(cfg: &PipelineConfig, registered: Vec<(String, String)>) -> Self {
        Self {
            default: cfg.model_path.clone(),
            dir: cfg.models_dir(),
            registered,
        }
    }

    /// Turn the paths in a graph saved before they were refused into names: a
    /// registered model's path becomes its name, and the configured model's is
    /// left out, which means the same. Any other path stays, for
    /// [`super::graph::validate_graph`] to refuse.
    pub fn name_paths(&self, graph: &mut Value) {
        for_each_cfg(graph, &mut |kind, cfg| {
            cfg.retain(|key, value| {
                let Some(path) = value.as_str().filter(|_| is_model_key(kind, key)) else {
                    return true;
                };
                if DEFAULTED.contains(&kind)
                    && key == "model_path"
                    && Path::new(path) == self.default
                {
                    return false;
                }
                if let Some((name, _)) = self.registered.iter().find(|(_, p)| p == path) {
                    *value = json!({ "$model": name });
                }
                true
            });
            Ok(())
        })
        .unwrap_or_default();
    }

    /// Put the file's path in place of each model name, and the configured
    /// model in a detector that names none. The error is for whoever edits the
    /// graph, so it doesn't mention the path.
    pub fn resolve(&self, graph: &mut Value) -> Result<(), String> {
        for_each_cfg(graph, &mut |kind, cfg| {
            for (key, value) in cfg.iter_mut() {
                if !is_model_key(kind, key) {
                    continue;
                }
                let name = model_name(value).ok_or_else(|| not_a_reference(kind, key))?;
                *value = json!(self.file(name)?);
            }
            if DEFAULTED.contains(&kind) && !cfg.contains_key("model_path") {
                cfg.insert("model_path".into(), json!(self.default.to_string_lossy()));
            }
            Ok(())
        })
    }

    /// What the configured model goes by: its name in the registry, or else its
    /// file's name.
    pub fn default_name(&self) -> String {
        let real = self.default.canonicalize().ok();
        self.registered
            .iter()
            .find(|(_, path)| {
                Path::new(path) == self.default
                    || real.is_some() && installed(&self.dir, path).ok().map(PathBuf::from) == real
            })
            .map(|(name, _)| name.clone())
            .unwrap_or_else(|| {
                let file = self.default.file_name().unwrap_or_default();
                file.to_string_lossy().into_owned()
            })
    }

    /// The configured model's file.
    pub fn default_file(&self) -> &Path {
        &self.default
    }

    /// The models that can be used, by name, with their files: the registered
    /// ones whose file is good, and the configured one.
    pub fn usable(&self) -> Vec<(String, PathBuf)> {
        let mut out: Vec<(String, PathBuf)> = self
            .registered
            .iter()
            .filter_map(|(name, path)| {
                Some((name.clone(), installed(&self.dir, path).ok()?.into()))
            })
            .collect();
        let default = self.default_name();
        if self.default.is_file() && !out.iter().any(|(name, _)| *name == default) {
            out.push((default, self.default.clone()));
        }
        out
    }

    /// The file of the model called `name`, or why it can't be used. The reason
    /// is for whoever chose it, so it doesn't mention the path.
    pub fn file(&self, name: &str) -> Result<String, String> {
        let Some((_, path)) = self.registered.iter().find(|(n, _)| n == name) else {
            if name == self.default_name() {
                return Ok(self.default.to_string_lossy().into_owned());
            }
            let names: Vec<&str> = self.registered.iter().map(|(n, _)| n.as_str()).collect();
            return Err(if names.is_empty() {
                format!("there is no model `{name}`: no enabled model is registered")
            } else {
                format!(
                    "there is no enabled model `{name}`; registered: {}",
                    names.join(", ")
                )
            });
        };
        installed(&self.dir, path).map_err(|why| {
            tracing::warn!(
                "model `{name}` can't be used: {path:?} {why} (models directory {})",
                self.dir.display()
            );
            format!(
                "model `{name}` is registered, but its file isn't usable; the server log says why"
            )
        })
    }
}

/// What to say of a model setting that isn't a name.
pub fn not_a_reference(kind: &str, key: &str) -> String {
    format!("`{kind}` `{key}` must name a registered model: {{\"$model\": \"<name>\"}}")
}

/// `path` with links followed, if it is an `.onnx` file inside `dir`. A
/// relative path is relative to `dir`.
fn installed(dir: &Path, path: &str) -> Result<String, String> {
    let dir = dir
        .canonicalize()
        .map_err(|e| format!("can't be checked, the models directory: {e}"))?;
    let file = dir
        .join(path)
        .canonicalize()
        .map_err(|e| format!("can't be opened: {e}"))?;
    if !file.starts_with(&dir) {
        return Err("is outside the models directory".into());
    }
    if !file.is_file() {
        return Err("is not a regular file".into());
    }
    if !file
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("onnx"))
    {
        return Err("is not an .onnx file".into());
    }
    file.to_str()
        .map(str::to_string)
        .ok_or_else(|| "is not a UTF-8 path".into())
}

type CfgVisitor<'a> =
    dyn FnMut(&str, &mut serde_json::Map<String, Value>) -> Result<(), String> + 'a;

/// Call `f` with the kind and cfg of every node, giving a node its `cfg` if it
/// has none. Stops at the first error.
fn for_each_cfg(graph: &mut Value, f: &mut CfgVisitor<'_>) -> Result<(), String> {
    fn walk(nodes: Option<&mut Value>, f: &mut CfgVisitor<'_>) -> Result<(), String> {
        for node in nodes.and_then(Value::as_array_mut).into_iter().flatten() {
            let Some(obj) = node.as_object_mut() else {
                continue;
            };
            let kind = obj
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let key = if obj.contains_key("config") {
                "config"
            } else {
                "cfg"
            };
            let cfg = obj.entry(key).or_insert_with(|| json!({}));
            if let Some(cfg) = cfg.as_object_mut() {
                f(&kind, cfg)?;
            }
            walk(obj.get_mut("children"), f)?;
        }
        Ok(())
    }
    walk(graph.get_mut("plugins"), f)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn models(dir: &Path, registered: &[(&str, &str)]) -> Models {
        Models::new(
            &PipelineConfig {
                model_path: dir.join("default.onnx"),
                ..Default::default()
            },
            registered
                .iter()
                .map(|(n, p)| (n.to_string(), p.to_string()))
                .collect(),
        )
    }

    fn graph(kind: &str, cfg: Value) -> Value {
        json!({ "plugins": [ { "kind": "decode_ffmpeg", "children": [
            { "kind": kind, "cfg": cfg } ] } ] })
    }

    fn cfg(graph: &Value) -> &Value {
        &graph["plugins"][0]["children"][0]["cfg"]
    }

    #[test]
    fn a_name_becomes_the_registered_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("pose.onnx"), "").unwrap();
        let real = dir.path().canonicalize().unwrap().join("pose.onnx");
        let absolute = dir.path().join("pose.onnx");
        for path in ["pose.onnx", absolute.to_str().unwrap()] {
            let m = models(dir.path(), &[("pose", path)]);
            let mut g = graph("detect_pose", json!({ "model_path": { "$model": "pose" } }));
            m.resolve(&mut g).unwrap();
            assert_eq!(cfg(&g)["model_path"], json!(real.to_str().unwrap()));
        }
    }

    #[test]
    fn an_unknown_model_is_refused_with_the_ones_there_are() {
        let dir = tempfile::tempdir().unwrap();
        let mut g = graph("detect_seg", json!({ "model_path": { "$model": "x" } }));
        let err = models(dir.path(), &[("pose", "p.onnx"), ("seg", "s.onnx")])
            .resolve(&mut g)
            .unwrap_err();
        assert!(err.contains("`x`") && err.contains("pose, seg"), "{err}");
    }

    /// The registry can be written by something that didn't check.
    #[test]
    fn a_registered_file_must_be_an_onnx_file_in_the_models_directory() {
        let top = tempfile::tempdir().unwrap();
        let dir = top.path().join("models");
        std::fs::create_dir_all(dir.join("folder.onnx")).unwrap();
        std::fs::write(top.path().join("outside.onnx"), "").unwrap();
        std::fs::write(dir.join("notes.txt"), "").unwrap();
        std::fs::write(dir.join("noext"), "").unwrap();
        // A neighbour whose name only begins the same way.
        std::fs::create_dir(top.path().join("models-evil")).unwrap();
        std::fs::write(top.path().join("models-evil/m.onnx"), "").unwrap();
        let outside = top.path().join("outside.onnx");
        for path in [
            "../outside.onnx",
            outside.to_str().unwrap(),
            "../models-evil/m.onnx",
            "notes.txt",
            "noext",
            "folder.onnx",
            "missing.onnx",
            "",
        ] {
            assert!(installed(&dir, path).is_err(), "{path}");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, dir.join("link.onnx")).unwrap();
            assert!(installed(&dir, "link.onnx").is_err());
        }
        // What the editor is told leaves the path out.
        let mut g = graph("lpr", json!({ "ocr_model_path": { "$model": "ocr" } }));
        let err = models(&dir, &[("ocr", "../outside.onnx")])
            .resolve(&mut g)
            .unwrap_err();
        assert!(err.contains("`ocr`") && !err.contains("outside"), "{err}");
    }

    #[test]
    fn a_detector_that_names_no_model_gets_the_configured_one() {
        let dir = tempfile::tempdir().unwrap();
        let m = models(dir.path(), &[]);
        let mut g =
            json!({ "plugins": [ { "kind": "decode_detect" }, { "kind": "detect_pose" } ] });
        m.resolve(&mut g).unwrap();
        let default = dir.path().join("default.onnx");
        assert_eq!(
            g["plugins"][0]["cfg"]["model_path"],
            json!(default.to_str().unwrap())
        );
        // It is an object detector, no use to the others.
        assert!(g["plugins"][1]["cfg"].get("model_path").is_none());
    }

    #[test]
    fn the_configured_model_has_a_name_too() {
        let dir = tempfile::tempdir().unwrap();
        for file in ["default.onnx", "pose.onnx"] {
            std::fs::write(dir.path().join(file), "").unwrap();
        }
        let names = |m: &Models| -> Vec<String> { m.usable().into_iter().map(|u| u.0).collect() };

        let m = models(dir.path(), &[("pose", "pose.onnx"), ("gone", "gone.onnx")]);
        assert_eq!(m.default_name(), "default.onnx");
        assert_eq!(names(&m), ["pose", "default.onnx"]);
        assert_eq!(
            m.file("default.onnx").unwrap(),
            dir.path().join("default.onnx").to_str().unwrap()
        );
        let m = models(dir.path(), &[("yolo", "default.onnx")]);
        assert_eq!(m.default_name(), "yolo");
        assert_eq!(names(&m), ["yolo"]);
        assert!(
            m.file("default.onnx").is_err(),
            "it goes by its registered name"
        );
    }

    #[test]
    fn paths_in_an_old_graph_become_names_when_the_server_knows_them() {
        let dir = tempfile::tempdir().unwrap();
        let m = models(dir.path(), &[("pose", "/m/pose.onnx")]);
        let mut g = graph("detect_pose", json!({ "model_path": "/m/pose.onnx" }));
        m.name_paths(&mut g);
        assert_eq!(cfg(&g)["model_path"], json!({ "$model": "pose" }));

        let default = dir.path().join("default.onnx");
        let mut g = graph("decode_detect", json!({ "model_path": default.to_str() }));
        m.name_paths(&mut g);
        assert_eq!(*cfg(&g), json!({}));

        let mut g = graph("detect_pose", json!({ "model_path": "/etc/passwd" }));
        m.name_paths(&mut g);
        assert!(super::super::graph::validate_graph(&g).is_err());
        assert!(m.resolve(&mut g).is_err());
    }
}
