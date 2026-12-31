//! Which model files a stored zm-next graph may load.
//!
//! A graph names a model from the registry (`AI_Models`, which only System
//! editors change) and never a path:
//!
//! ```json
//! {"kind": "detect_pose", "cfg": {"model_path": {"$model": "yolo-pose"}}}
//! ```
//!
//! The detectors zm-next's download script writes can be named too, by their file
//! names, once they are in the models directory.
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
//! server's own settings, so it is used as it is. With none configured,
//! [`choose_default`] settles on one of those installed when zm-api starts.

use std::path::{Path, PathBuf};

use sea_orm::{EntityTrait, QueryOrder};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use utoipa::ToSchema;

use super::{graph, installed, onnx_info};
use crate::configure::zmnext::{PipelineConfig, MODELS_DIR};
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

/// The detectors zm-api picks its default from, best first: the file's name
/// without `.onnx`, and what it has to be. YOLO26 is AGPL-3.0, so it is only the
/// default where none of the others is installed.
type Known = [(&'static str, &'static str); 4];
const D_FINE_S: (&str, &str) = ("d_fine_s", "d_fine");
const D_FINE_N: (&str, &str) = ("d_fine_n", "d_fine");
const YOLOX_S: (&str, &str) = ("yolox_s", "yolox");
const YOLO26N: (&str, &str) = ("yolo26n", "nms_free");
const ON_GPU: Known = [D_FINE_S, YOLOX_S, D_FINE_N, YOLO26N];
const ON_CPU: Known = [YOLOX_S, D_FINE_N, D_FINE_S, YOLO26N];

/// The detectors a monitor can be given once they are in the models directory,
/// registered or not: the files zm-next's `fetch_detectors.sh` writes, and
/// YOLO26's.
const FETCHED: &[&str] = &[
    "d_fine_s",
    "d_fine_n",
    "yolox_s",
    "yolox_tiny",
    "rf_detr_small",
    "rf_detr_nano",
    "yolo26n",
];

/// Where the choice is kept, in `[zmnext.pipeline].dir`.
const CHOICE_FILE: &str = "default-detector";

/// Where it is kept that an NVIDIA GPU has worked, in the same folder.
const GPU_FILE: &str = "nvidia-gpu";

/// A note this server keeps for its next start. Servers may share the folder, and
/// each has its own hardware.
fn note(cfg: &PipelineConfig, name: &str, server: Option<u32>) -> PathBuf {
    cfg.dir.join(match server {
        Some(id) => format!("{name}-{id}"),
        None => name.to_string(),
    })
}

fn write_note(file: &Path, text: &str) -> std::io::Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(file, text)
}

/// Whether there is an NVIDIA GPU to detect with. One that has worked before
/// counts while its driver is there and its device isn't yet: where it can't be
/// used after all, the cameras go to the processor ([`super::gpu_fallback`]).
pub fn nvidia_works(cfg: &PipelineConfig, server: Option<u32>) -> bool {
    use crate::configure::zmnext::{nvidia_gpu_may_appear, nvidia_gpu_works};
    let before = note(cfg, GPU_FILE, server);
    if nvidia_gpu_works() {
        if !before.is_file() {
            if let Err(e) = write_note(&before, "works\n") {
                tracing::debug!("couldn't write {}: {e}", before.display());
            }
        }
        return true;
    }
    before.is_file() && nvidia_gpu_may_appear()
}

/// Whether the zm-next at `worker` can read detectors other than YOLO26.
fn reads_other_detectors(worker: &Path) -> bool {
    installed::has_setting(worker, "decode_detect", "model_format")
}

/// The detector's model where the configuration names none: the best one
/// installed for the hardware. Once a monitor has used zm-next (`in_use`) it
/// stays what it was, whatever is installed later. A zm-api from before this
/// choice used YOLO26. With none installed it is the one to fetch.
pub fn choose_default(
    cfg: &PipelineConfig,
    worker: &Path,
    server: Option<u32>,
    gpu: bool,
    in_use: bool,
) -> PathBuf {
    let dir = cfg.models_dir();
    let file = |(stem, _): &(&str, &str)| dir.join(format!("{stem}.onnx"));
    if !reads_other_detectors(worker) {
        return file(&YOLO26N);
    }
    let known = if gpu { ON_GPU } else { ON_CPU };
    let choice = note(cfg, CHOICE_FILE, server);
    let before = std::fs::read_to_string(&choice).ok();
    let before = before.as_deref().map(str::trim);
    let kept = known
        .iter()
        .find(|(stem, _)| in_use && *stem == before.unwrap_or(YOLO26N.0))
        .filter(|known| file(known).is_file());
    let best = known
        .iter()
        .find(|known| onnx_info::read(&file(known)).format == Some(known.1));
    let chosen = kept.or(best).unwrap_or(&known[0]);
    if before.is_none() || !in_use {
        if let Err(e) = write_note(&choice, chosen.0) {
            tracing::warn!(
                "couldn't note the default detector in {}: {e}. A model installed later may \
                 become the default; set [zmnext.pipeline].model_path to keep one",
                choice.display()
            );
        }
    }
    file(chosen)
}

/// Why detectors that name no model find nothing, and what to do about it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct NoModel {
    pub message: String,
    /// The command that fetches a model, to run on the server. `null` where the
    /// installed zm-next can't use one it fetches.
    pub command: Option<String>,
}

/// What is wrong if the server's own model isn't installed.
pub fn no_model(cfg: &PipelineConfig, worker: &Path) -> Option<NoModel> {
    if cfg.model_path.is_file() {
        return None;
    }
    let name = cfg.model_path.file_name().unwrap_or_default();
    let name = name.to_string_lossy();
    if !reads_other_detectors(worker) {
        return Some(NoModel {
            message: format!(
                "No detection model is installed ({name}), so cameras on zm-next record but \
                 don't detect objects. This version of zm-next only reads YOLO26 models. A newer \
                 one comes with a script that fetches others."
            ),
            command: None,
        });
    }
    const PACKAGED: &str = "/usr/share/zm-next/fetch_detectors.sh";
    let (script, from) = if Path::new(PACKAGED).is_file() {
        (PACKAGED, "on the server")
    } else {
        ("tools/fetch_detectors.sh", "in a copy of zm-next's source")
    };
    // The API gives no paths but this one, which is in the manual.
    let dir = cfg.models_dir();
    let dir = if dir == Path::new(MODELS_DIR) {
        MODELS_DIR
    } else {
        "<models folder>"
    };
    let fetched = |stem: &&str| [D_FINE_S.0, D_FINE_N.0, YOLOX_S.0].contains(stem);
    let model = cfg.model_path.file_stem().and_then(|stem| stem.to_str());
    let model = model.filter(fetched).unwrap_or(YOLOX_S.0);
    Some(NoModel {
        message: format!(
            "No detection model is installed ({name}), so cameras on zm-next record but don't \
             detect objects. To fetch one, run the command {from}, then restart zm-api."
        ),
        command: Some(format!("{script} {dir} {model}")),
    })
}

/// Whether a detector in `graph` uses the server's own model: it names none.
pub fn uses_default(graph: &Value) -> bool {
    let mut found = false;
    for_each_cfg(&mut graph.clone(), &mut |kind, cfg| {
        found |= DEFAULTED.contains(&kind) && !cfg.contains_key("model_path");
        Ok(())
    })
    .unwrap_or_default();
    found
}

/// Give each stage of a resolved graph the settings its model brings, where the
/// graph doesn't say.
pub fn fill_settings(graph: &mut Value) {
    for_each_cfg(graph, &mut |kind, cfg| {
        let file = cfg.get("model_path").and_then(Value::as_str);
        let settings = file.map(|file| onnx_info::read(Path::new(file)).settings());
        for (key, value) in settings.into_iter().flatten() {
            if graph::may_set(kind, &key) {
                cfg.entry(key).or_insert(value);
            }
        }
        Ok(())
    })
    .unwrap_or_default();
}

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
    /// The [`FETCHED`] ones that are there and that no registry row is about.
    fetched: Vec<(String, String)>,
}

impl Models {
    pub async fn load(db: &sea_orm::DatabaseConnection, cfg: &PipelineConfig) -> AppResult<Self> {
        let rows = ai_models::Entity::find()
            .order_by_asc(ai_models::Column::Name)
            .all(db)
            .await?;
        let (enabled, disabled): (Vec<_>, Vec<_>) = rows.into_iter().partition(|m| m.enabled == 1);
        let named = |rows: Vec<ai_models::Model>| {
            rows.into_iter()
                .filter_map(|m| Some((m.name, m.model_path.filter(|p| !p.is_empty())?)))
                .collect()
        };
        let mut models = Self::new(cfg, named(enabled));
        models.find_fetched(&named(disabled));
        Ok(models)
    }

    /// `disabled`: registry rows somebody switched off, and their files with them.
    fn find_fetched(&mut self, disabled: &[(String, String)]) {
        let taken: Vec<String> = (self.registered.iter().chain(disabled))
            .filter_map(|(_, path)| inside(&self.dir, path).ok())
            .collect();
        self.fetched = FETCHED
            .iter()
            .filter_map(|stem| {
                let name = format!("{stem}.onnx");
                let path = inside(&self.dir, &name).ok()?;
                (!taken.contains(&path)).then_some((name, path))
            })
            .collect();
    }

    pub(super) fn new(cfg: &PipelineConfig, registered: Vec<(String, String)>) -> Self {
        Self {
            default: cfg.model_path.clone(),
            dir: cfg.models_dir(),
            registered,
            fetched: Vec::new(),
        }
    }

    /// Turn the paths in a graph saved before they were refused into names: a
    /// known model's path becomes its name, and the configured model's is left
    /// out, which means the same. Any other path stays, for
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
                let mut known = self.registered.iter().chain(&self.fetched);
                if let Some((name, _)) = known.find(|(_, p)| p == path) {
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
                    || real.is_some() && inside(&self.dir, path).ok().map(PathBuf::from) == real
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
    /// ones whose file is good, the fetched ones, and the configured one.
    pub fn usable(&self) -> Vec<(String, PathBuf)> {
        let mut out: Vec<(String, PathBuf)> = self
            .registered
            .iter()
            .chain(&self.fetched)
            .filter_map(|(name, path)| Some((name.clone(), inside(&self.dir, path).ok()?.into())))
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
        let mut known = self.registered.iter().chain(&self.fetched);
        let Some((_, path)) = known.find(|(n, _)| n == name) else {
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
        inside(&self.dir, path).map_err(|why| {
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
fn inside(dir: &Path, path: &str) -> Result<String, String> {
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
            assert!(inside(&dir, path).is_err(), "{path}");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, dir.join("link.onnx")).unwrap();
            assert!(inside(&dir, "link.onnx").is_err());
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

    /// A worker whose detector reads other models, or, without, one that doesn't.
    fn worker(top: &Path, new: bool) -> PathBuf {
        let dir = top.join("plugins/decode_detect");
        std::fs::create_dir_all(&dir).unwrap();
        let settings = if new {
            json!({"model_format": {}})
        } else {
            json!({})
        };
        let schema = json!({ "properties": settings }).to_string();
        std::fs::write(dir.join("decode_detect.schema.json"), schema).unwrap();
        top.join("zm-core")
    }

    fn put(cfg: &PipelineConfig, names: &[&str]) {
        use onnx_info::fake;
        std::fs::create_dir_all(cfg.models_dir()).unwrap();
        for name in names {
            let bytes = match *name {
                "d_fine_s" | "d_fine_n" => fake::d_fine(),
                "yolox_s" => fake::yolox(640),
                _ => fake::yolo26(""),
            };
            std::fs::write(cfg.models_dir().join(format!("{name}.onnx")), bytes).unwrap();
        }
    }

    fn unset(top: &Path) -> PipelineConfig {
        PipelineConfig {
            dir: top.join("pipelines"),
            models_dir: Some(top.join("models")),
            ..Default::default()
        }
    }

    fn stem(file: PathBuf) -> String {
        file.file_stem().unwrap().to_string_lossy().into_owned()
    }

    #[test]
    fn the_default_is_the_best_model_installed_for_the_hardware() {
        for (files, gpu, want) in [
            (&["d_fine_s", "yolox_s", "yolo26n"][..], true, "d_fine_s"),
            (&["d_fine_s", "yolox_s", "yolo26n"], false, "yolox_s"),
            (&["yolox_s", "yolo26n"], true, "yolox_s"),
            (&["d_fine_n", "yolo26n"], false, "d_fine_n"),
            (&["yolo26n"], true, "yolo26n"),
            // The one to fetch.
            (&[], true, "d_fine_s"),
            (&[], false, "yolox_s"),
        ] {
            let top = tempfile::tempdir().unwrap();
            let cfg = unset(top.path());
            put(&cfg, files);
            let new = worker(top.path(), true);
            assert_eq!(stem(choose_default(&cfg, &new, None, gpu, false)), want);
            let old = worker(top.path(), false);
            assert_eq!(
                stem(choose_default(&cfg, &old, None, gpu, false)),
                "yolo26n"
            );
        }
    }

    #[test]
    fn a_file_that_is_not_what_its_name_says_is_not_the_default() {
        let top = tempfile::tempdir().unwrap();
        let cfg = unset(top.path());
        put(&cfg, &["yolox_s"]);
        std::fs::write(cfg.models_dir().join("d_fine_s.onnx"), "<html>").unwrap();
        let worker = worker(top.path(), true);
        assert_eq!(
            stem(choose_default(&cfg, &worker, None, true, false)),
            "yolox_s"
        );
    }

    #[test]
    fn an_install_in_use_keeps_its_model() {
        let top = tempfile::tempdir().unwrap();
        let cfg = unset(top.path());
        let worker = worker(top.path(), true);
        let here = |server, in_use| stem(choose_default(&cfg, &worker, server, true, in_use));
        let choose = |in_use| here(None, in_use);
        // It was in use before zm-api chose.
        put(&cfg, &["yolo26n", "d_fine_s"]);
        assert_eq!(choose(true), "yolo26n");
        assert_eq!(choose(true), "yolo26n", "and it is noted");

        // A new one takes the best until a monitor uses it.
        assert_eq!(choose(false), "d_fine_s");
        assert_eq!(choose(true), "d_fine_s");

        // Fetched after the choice was made, and in use since.
        let gone = |name: &str| std::fs::remove_file(cfg.models_dir().join(name)).unwrap();
        gone("d_fine_s.onnx");
        assert_eq!(choose(true), "yolo26n", "it can't be kept");
        put(&cfg, &["d_fine_s"]);
        assert_eq!(choose(true), "d_fine_s");

        // Another server with the same folder has made no choice yet.
        assert_eq!(here(Some(2), true), "yolo26n");
        assert_eq!(choose(true), "d_fine_s");
    }

    #[test]
    fn a_missing_model_is_told_with_the_command_that_fetches_one() {
        let top = tempfile::tempdir().unwrap();
        let new = worker(top.path(), true);
        let mut cfg = PipelineConfig {
            model_path: Path::new(MODELS_DIR).join("d_fine_s.onnx"),
            ..Default::default()
        };
        let told = no_model(&cfg, &new).unwrap();
        assert!(told.message.contains("d_fine_s.onnx"), "{told:?}");
        let command = told.command.unwrap();
        assert!(
            command.ends_with("fetch_detectors.sh /var/lib/zm-api/models d_fine_s"),
            "{command}"
        );
        // One of the administrator's own, somewhere the API doesn't tell.
        cfg.model_path = top.path().join("mine.onnx");
        let told = no_model(&cfg, &new).unwrap();
        let folder = top.path().to_string_lossy();
        assert!(!format!("{told:?}").contains(&*folder), "{told:?}");
        assert!(told.command.unwrap().ends_with("yolox_s"));

        let old = worker(top.path(), false);
        assert_eq!(no_model(&cfg, &old).unwrap().command, None);
        std::fs::write(&cfg.model_path, "").unwrap();
        assert_eq!(no_model(&cfg, &old), None);
    }

    #[test]
    fn a_stage_gets_what_suits_its_model_and_keeps_what_it_was_given() {
        use onnx_info::fake;
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str, bytes: Vec<u8>| {
            let path = dir.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            json!(path)
        };
        let filled = |kind: &str, cfg_in: Value| {
            let mut g = graph(kind, cfg_in);
            fill_settings(&mut g);
            let mut out = cfg(&g).clone();
            out.as_object_mut().unwrap().remove("model_path");
            out
        };
        let nano = file("mine.onnx", fake::rf_detr(384, "rfdetr-nano"));
        assert_eq!(
            filled("decode_detect", json!({ "model_path": nano })),
            json!({"input_size": 384, "conf_threshold": 0.4, "model_format": "rf_detr"})
        );
        let given = json!({"model_path": nano, "conf_threshold": 0.25, "model_format": "auto"});
        assert_eq!(
            filled("detect_onnx", given),
            json!({"input_size": 384, "conf_threshold": 0.25, "model_format": "auto"})
        );
        let yolo = file("yolo.onnx", fake::yolo26(""));
        assert_eq!(
            filled("decode_detect", json!({ "model_path": yolo })),
            json!({"model_format": "nms_free"}),
            "it runs as it did"
        );
        let ced = file("ced.onnx", fake::ced());
        assert_eq!(
            filled("audio_detect", json!({"model_path": ced, "hop_sec": 0.5})),
            json!({"window_sec": 2, "hop_sec": 0.5})
        );
        assert_eq!(
            filled("decode_detect", json!({ "model_path": ced })),
            json!({})
        );
        assert_eq!(filled("tracker", json!({})), json!({}));
    }

    /// A model that is only a file in the folder can be picked, unless somebody
    /// switched it off.
    #[test]
    fn fetched_detectors_can_be_picked_without_registering_them() {
        let top = tempfile::tempdir().unwrap();
        let mut cfg = unset(top.path());
        put(&cfg, &["d_fine_s", "yolox_s", "yolo26n", "stranger"]);
        cfg.model_path = cfg.models_dir().join("d_fine_s.onnx");
        let rows = |rows: &[(&str, &str)]| -> Vec<(String, String)> {
            let rows = rows.iter();
            rows.map(|(n, p)| (n.to_string(), p.to_string())).collect()
        };
        let mut m = Models::new(&cfg, rows(&[("fast", "yolox_s.onnx")]));
        let names = |m: &Models| -> Vec<String> { m.usable().into_iter().map(|u| u.0).collect() };
        m.find_fetched(&[]);
        assert_eq!(names(&m), ["fast", "d_fine_s.onnx", "yolo26n.onnx"]);
        let found = m.file("yolo26n.onnx").unwrap();
        assert!(std::path::Path::new(&found).ends_with("yolo26n.onnx"));
        assert!(m.file("yolox_s.onnx").is_err() && m.file("stranger.onnx").is_err());
        m.find_fetched(&rows(&[("off", "yolo26n.onnx")]));
        assert_eq!(names(&m), ["fast", "d_fine_s.onnx"]);
        assert!(m.file("yolo26n.onnx").is_err());
    }

    #[test]
    fn a_detector_that_names_no_model_uses_the_servers() {
        let own = json!({"model_path": {"$model": "mine"}});
        assert!(uses_default(&graph("decode_detect", json!({}))));
        assert!(!uses_default(&graph("decode_detect", own)));
        assert!(!uses_default(&graph("detect_pose", json!({}))));
    }
}
