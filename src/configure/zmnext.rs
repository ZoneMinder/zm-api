//! Configuration for the zm-next worker integration.
//!
//! Covers the three zm-api-side concerns of driving a zm-next worker:
//!   * spawning the worker binary (`[zmnext.worker]`),
//!   * generating its pipeline JSON from the Monitors/Zones rows
//!     (`[zmnext.pipeline]`),
//!   * ingesting the analysis EVENTs it emits back into Events/Frames
//!     (`[zmnext.ingest]`).
//!
//! The whole section defaults to a disabled, zero-impact configuration: with no
//! `[zmnext]` block, `enabled` is false and the daemon keeps spawning legacy
//! `zmc`/`zma` exactly as before.

use serde::Deserialize;
use std::path::PathBuf;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ZmNextConfig {
    /// `[zmnext].enabled`: `true`, `false`, or `"auto"` (the default). Auto
    /// turns zm-next on when the worker binary (`[zmnext.worker].binary`) is
    /// installed; zm-api never assumes zm-next is installed otherwise.
    /// Resolved into [`Self::enabled`] at startup.
    #[serde(rename = "enabled")]
    pub setting: EnabledSetting,
    /// Whether zm-next is on, after resolving `setting`. When false, no
    /// monitor is routed to a zm-next worker regardless of its per-monitor
    /// flag, and the ingest task is not spawned.
    #[serde(skip)]
    pub enabled: bool,
    pub worker: WorkerConfig,
    pub pipeline: PipelineConfig,
    pub ingest: IngestConfig,
    pub results: ResultsConfig,
    pub share_inference: ShareInferenceConfig,
    pub commands: CommandsConfig,
    pub secrets: SecretsConfig,
}

/// Where secrets taken out of stored pipeline graphs are encrypted. The key
/// file is created (mode 0600) on first use; losing it makes the stored
/// secrets unrecoverable, so back it up with the database.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct SecretsConfig {
    pub key_file: PathBuf,
}

impl Default for SecretsConfig {
    fn default() -> Self {
        Self {
            key_file: PathBuf::from("/var/lib/zm-api/zmnext-secrets.key"),
        }
    }
}

/// `[zmnext].enabled` or `[zmnext.share_inference].enabled` as written: a
/// boolean, or `"auto"`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum EnabledSetting {
    #[default]
    Auto,
    On,
    Off,
}

impl<'de> Deserialize<'de> for EnabledSetting {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Bool(bool),
            Text(String),
        }
        match Raw::deserialize(d)? {
            Raw::Bool(true) => Ok(Self::On),
            Raw::Bool(false) => Ok(Self::Off),
            Raw::Text(t) => match t.to_ascii_lowercase().as_str() {
                "auto" => Ok(Self::Auto),
                "true" | "on" | "yes" => Ok(Self::On),
                "false" | "off" | "no" => Ok(Self::Off),
                other => Err(serde::de::Error::custom(format!(
                    "`enabled` must be true, false or \"auto\", not {other:?}"
                ))),
            },
        }
    }
}

impl ZmNextConfig {
    /// Settle `enabled` from the setting and whether the worker binary is
    /// installed.
    pub fn resolve(&mut self, worker_installed: bool) {
        self.enabled = match self.setting {
            EnabledSetting::On => true,
            EnabledSetting::Off => false,
            EnabledSetting::Auto => worker_installed,
        };
    }
}

impl ShareInferenceConfig {
    /// Settle `enabled` from the setting. Auto needs `zm-infer`, a detector that
    /// may use CUDA (`detect_hw`), and an NVIDIA GPU this account can open.
    /// `gpu_works` is only asked when the rest holds.
    pub fn resolve(&mut self, detect_hw: &str, installed: bool, gpu_works: impl FnOnce() -> bool) {
        self.enabled = match self.setting {
            EnabledSetting::On => true,
            EnabledSetting::Off => false,
            EnabledSetting::Auto => {
                installed && matches!(detect_hw, "auto" | "cuda") && gpu_works()
            }
        };
    }

    /// Whether a worker `zm-infer` keeps failing gets its own model back. Not
    /// when the operator asked for shared inference outright.
    pub fn falls_back(&self) -> bool {
        self.enabled && self.setting == EnabledSetting::Auto
    }
}

/// Whether this account can open a device in `dir` with a name that `wanted` takes.
fn opens(dir: &str, wanted: impl Fn(&str) -> bool) -> bool {
    let devices = std::fs::read_dir(dir).into_iter().flatten().flatten();
    devices
        .filter(|device| wanted(&device.file_name().to_string_lossy()))
        .any(|device| {
            let mut open = std::fs::OpenOptions::new();
            open.read(true).write(true).open(device.path()).is_ok()
        })
}

/// `/dev/nvidia0`, or another number in a container that is given one GPU of
/// several. Under Windows (WSL) it is `/dev/dxg`.
fn is_nvidia_gpu(device: &str) -> bool {
    let number = device.strip_prefix("nvidia");
    device == "dxg"
        || number.is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Whether the NVIDIA driver lets this account open a GPU. Opening the device
/// makes the driver bring the GPU up, so a broken one fails here.
pub fn nvidia_gpu_works() -> bool {
    opens("/dev", is_nvidia_gpu)
}

/// Whether an NVIDIA GPU may be there all the same. On a server without a screen
/// its device appears once something uses CUDA, so after a restart there is only
/// the driver to see.
pub fn nvidia_gpu_may_appear() -> bool {
    let devices = std::fs::read_dir("/dev").into_iter().flatten().flatten();
    let any = |mut names: std::fs::ReadDir| names.next().is_some();
    !devices
        .into_iter()
        .any(|device| is_nvidia_gpu(&device.file_name().to_string_lossy()))
        && std::fs::read_dir("/proc/driver/nvidia/gpus").is_ok_and(any)
}

/// Whether this account can open a GPU's render node, which video decoding and
/// computing on an Intel or AMD GPU need.
pub fn render_node_works() -> bool {
    opens("/dev/dri", |device| device.starts_with("renderD"))
}

/// On-demand worker commands (`snapshot_now`, `describe_now`) sent over the
/// stream socket. A command whose owning plugin is missing from the pipeline
/// never gets a result, so each one waits at most this long.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct CommandsConfig {
    pub snapshot_timeout_secs: u64,
    /// Longer by default: a VLM on modest hardware takes several seconds a frame.
    pub describe_timeout_secs: u64,
}

impl Default for CommandsConfig {
    fn default() -> Self {
        Self {
            snapshot_timeout_secs: 10,
            describe_timeout_secs: 60,
        }
    }
}

/// Shared GPU inference: route detection to a per-GPU `zm-infer` daemon instead
/// of each worker owning its own CUDA context + ORT session. On by default where
/// it can work. When enabled, zm-api injects `infer_endpoint`/`gpu_id` into each detect node's
/// cfg at compose time and supervises the daemon.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ShareInferenceConfig {
    /// `true`, `false`, or `"auto"` (the default). Auto turns it on when
    /// `zm-infer` is installed and the GPU works, and gives a worker its own
    /// model again if `zm-infer` keeps failing it. Resolved into
    /// [`Self::enabled`] at startup.
    #[serde(rename = "enabled")]
    pub setting: EnabledSetting,
    /// Whether it is on, after resolving `setting`. Off → every worker runs its
    /// own local inference.
    #[serde(skip)]
    pub enabled: bool,
    /// GPU the daemon runs on (single-GPU for now; multi-GPU mapping later).
    pub gpu_id: u32,
    /// Daemon socket filename under the stream-socket dir; `{gpu}` is replaced
    /// with `gpu_id` (e.g. `zm_infer_gpu0.sock`).
    pub socket_name: String,
    /// The most frames `zm-infer` runs through the model at once. 1 by default:
    /// with several cameras the batch size keeps changing between runs, and that
    /// makes each run many times slower than taking frames one by one.
    pub max_batch: u32,
    /// How long `zm-infer` waits for a batch to fill, in microseconds.
    pub max_wait_us: u32,
}

/// How to spawn and supervise the per-monitor zm-next worker process.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct WorkerConfig {
    /// Worker executable: an absolute path, or a name looked up in
    /// `[daemon].bin_path` and the usual install directories. Its directory
    /// must hold the `plugins/` it loads.
    pub binary: String,
}

/// Inputs to the pipeline-JSON generator.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct PipelineConfig {
    /// Directory the generated `monitor_{id}.json` pipeline files are written
    /// to (and passed to the worker via `--pipeline`).
    pub dir: PathBuf,
    /// The detector's model where a monitor names none. Empty (the default): one
    /// of those installed, picked at startup
    /// ([`crate::service::zmnext::models::choose_default`]).
    pub model_path: PathBuf,
    /// Directory holding every model a stored graph may use. Unset: the one
    /// `model_path` is in.
    pub models_dir: Option<PathBuf>,
    /// Hardware selector for the detect stage ("auto"/"cpu"/"cuda"/"metal").
    pub detect_hw: String,
    /// Whether zm-next's `decode_detect` has nothing to run on here, so that the
    /// processor does the detecting in stages of its own. Settled at startup
    /// ([`Self::settle_detector`]).
    #[serde(skip)]
    pub software_detect: bool,
    /// What [`Self::settle_detector`] went by, to look again later.
    #[serde(skip)]
    pub settled: Option<Settled>,
    /// Square detector input size in pixels, for a model that takes any. Unset: 640.
    pub detect_input_size: Option<u32>,
    /// Detector confidence threshold (0.0–1.0) for the model above. Unset: what
    /// suits that model.
    pub detect_conf_threshold: Option<f32>,
    /// RTSP transport for the capture stage ("tcp"/"udp").
    pub rtsp_transport: String,
    /// Optional MQTT broker URL; when set, an `output_mqtt` stage is appended.
    pub mqtt_url: Option<String>,
    /// Continuous-segment rotation length, seconds (`store` `max_secs`).
    pub segment_max_secs: u64,
    /// Event-clip pre/post-roll, seconds (`store` `pre_roll_sec`/`post_roll_sec`).
    pub pre_roll_sec: u64,
    pub post_roll_sec: u64,
    /// Event-clip ring-buffer bound, seconds (`store` `max_buffer_sec`).
    pub max_buffer_sec: u64,
    /// Trigger types the event recorder records on (`store` `trigger_types`).
    pub trigger_types: Vec<String>,
}

/// What the choice of detector depends on besides the GPUs there are.
#[derive(Debug, Clone)]
pub struct Settled {
    pub detect_hw: String,
    pub built_for: Option<Vec<String>>,
    pub shared_inference: bool,
}

/// How decoded EVENTs are mapped onto Events/Frames rows.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct IngestConfig {
    /// Bounded queue between the socket readers and the ingest task. Events are
    /// dropped (with a warning) rather than stalling media when this fills.
    pub channel_capacity: usize,
    /// Name stamped on Events rows created from zm-next activity.
    pub event_name: String,
    /// Storage row id the indexed clips belong to. `None` → ZoneMinder's
    /// default (lowest-id) storage, resolved at ingest time.
    pub default_storage_id: Option<u16>,
    /// Seconds without a detection after which an event no recording belongs to
    /// is closed. An event with a recording ends when that is saved. 0 never
    /// closes them.
    pub idle_finalize_seconds: u64,
}

/// How long to keep what the analysis stages found. Results also go when their
/// event does.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ResultsConfig {
    /// Days to keep number plates, faces and vehicle speeds, and any
    /// description or review that belongs to no event. Plates and faces are
    /// personal data, so this is limited unless told otherwise. 0 keeps them
    /// as long as their event, and for good without one.
    pub retention_days: u32,
    /// Days to keep the descriptions and reviews of an event. 0 keeps them as
    /// long as the event.
    pub review_retention_days: u32,
}

impl Default for ResultsConfig {
    fn default() -> Self {
        Self {
            retention_days: 30,
            review_retention_days: 0,
        }
    }
}

impl Default for WorkerConfig {
    fn default() -> Self {
        Self {
            binary: "zm-core".to_string(),
        }
    }
}

/// Where models are looked for when the configuration doesn't say.
pub const MODELS_DIR: &str = "/var/lib/zm-api/models";

impl PipelineConfig {
    /// The directory a registered model's file has to be in.
    pub fn models_dir(&self) -> PathBuf {
        let beside = || self.model_path.parent().map(PathBuf::from);
        self.models_dir
            .clone()
            .or_else(beside)
            .unwrap_or_else(|| MODELS_DIR.into())
    }

    /// Settle `software_detect` from what the installed worker was built for and
    /// what the server has. `built_for`: `None` for a worker too old to say. Its
    /// `auto` takes the first kind of GPU it was built for without looking whether
    /// there is one, so when only a later one is there, `detect_hw` names that. A
    /// name the operator gave counts when the worker can't say otherwise.
    /// `shared_inference`: `zm-infer` has the model, and `cpu` needs no other.
    pub fn settle_detector(
        &mut self,
        built_for: Option<&[String]>,
        shared_inference: bool,
        nvidia_works: impl FnOnce() -> bool,
        render_node_works: impl FnOnce() -> bool,
    ) {
        self.settled = Some(Settled {
            detect_hw: self.detect_hw.clone(),
            built_for: built_for.map(<[String]>::to_vec),
            shared_inference,
        });
        if self.detect_hw == "cpu" {
            self.software_detect = !shared_inference;
            return;
        }
        let (nvidia, render) = (nvidia_works(), render_node_works());
        let works = |hw: &str| match hw {
            "cuda" => nvidia,
            "metal" => cfg!(target_os = "macos"),
            _ => render,
        };
        let has = |hw: &str| match built_for {
            Some(built_for) => built_for.iter().any(|b| b == hw),
            None => hw == "cuda" || cfg!(target_os = "macos"),
        };
        if self.detect_hw != "auto" {
            let built = built_for.is_none() || has(&self.detect_hw);
            self.software_detect = !(built && works(&self.detect_hw));
            return;
        }
        // In zm-next's order.
        let mut built = ["metal", "cuda", "vaapi", "vulkan", "openvino"]
            .into_iter()
            .filter(|hw| has(hw))
            .enumerate();
        match built.find(|(_, hw)| works(hw)) {
            Some((0, _)) => {}
            Some((_, hw)) => self.detect_hw = hw.into(),
            None => self.software_detect = true,
        }
    }

    /// The configuration as it is now: with the GPU, if none worked when zm-api
    /// started and one does since.
    pub fn current(&self) -> Self {
        self.looked_at_again(nvidia_gpu_works, render_node_works)
    }

    fn looked_at_again(
        &self,
        nvidia_works: impl FnOnce() -> bool,
        render_node_works: impl FnOnce() -> bool,
    ) -> Self {
        let mut now = self.clone();
        let Some(asked) = self.settled.as_ref().filter(|_| self.software_detect) else {
            return now;
        };
        now.detect_hw = asked.detect_hw.clone();
        now.software_detect = false;
        now.settle_detector(
            asked.built_for.as_deref(),
            asked.shared_inference,
            nvidia_works,
            render_node_works,
        );
        now
    }

    /// Whether a GPU does the detecting. `gpu_works` is only asked when the
    /// hardware is left to zm-next. An Intel or AMD GPU it may find then counts as
    /// none, because the model has to be fast enough without one.
    pub fn detects_on_gpu(&self, gpu_works: impl FnOnce() -> bool) -> bool {
        match self.detect_hw.as_str() {
            "cpu" | "openvino" => false,
            "auto" => cfg!(target_os = "macos") || gpu_works(),
            _ => true,
        }
    }
}

impl Default for PipelineConfig {
    fn default() -> Self {
        Self {
            dir: PathBuf::from("/var/lib/zm-api/pipelines"),
            model_path: PathBuf::new(),
            models_dir: None,
            detect_hw: "auto".to_string(),
            software_detect: false,
            settled: None,
            detect_input_size: None,
            detect_conf_threshold: None,
            rtsp_transport: "tcp".to_string(),
            mqtt_url: None,
            segment_max_secs: 300,
            pre_roll_sec: 5,
            post_roll_sec: 10,
            max_buffer_sec: 15,
            trigger_types: vec![
                "detection".to_string(),
                "motion".to_string(),
                "audio_event".to_string(),
                "tracked_detection".to_string(),
            ],
        }
    }
}

impl Default for IngestConfig {
    fn default() -> Self {
        Self {
            channel_capacity: 256,
            event_name: "zm-next".to_string(),
            default_storage_id: None,
            idle_finalize_seconds: 60,
        }
    }
}

impl Default for ShareInferenceConfig {
    fn default() -> Self {
        Self {
            setting: EnabledSetting::Auto,
            enabled: false,
            gpu_id: 0,
            socket_name: "zm_infer_gpu{gpu}.sock".to_string(),
            max_batch: 1,
            max_wait_us: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_disabled_and_safe() {
        let cfg = ZmNextConfig::default();
        assert!(!cfg.enabled);
        assert_eq!(cfg.worker.binary, "zm-core");
        assert_eq!(cfg.ingest.channel_capacity, 256);
        assert_eq!(cfg.ingest.default_storage_id, None);
        assert_eq!(cfg.pipeline.models_dir(), PathBuf::from(MODELS_DIR));
        assert!(cfg.pipeline.mqtt_url.is_none());
        assert!(!cfg.share_inference.enabled);
        assert_eq!(cfg.share_inference.socket_name, "zm_infer_gpu{gpu}.sock");
        assert_eq!(cfg.setting, EnabledSetting::Auto);
    }

    #[test]
    fn a_gpu_does_the_detecting_where_it_may() {
        let on_gpu = |hw: &str, works| {
            let cfg = PipelineConfig {
                detect_hw: hw.into(),
                ..Default::default()
            };
            cfg.detects_on_gpu(|| works)
        };
        assert!(on_gpu("auto", true) && on_gpu("cuda", false) && on_gpu("vaapi", false));
        assert!(!on_gpu("cpu", true) && !on_gpu("openvino", true));
        assert_eq!(on_gpu("auto", false), cfg!(target_os = "macos"));
    }

    /// zm-next's `auto` takes the first kind of GPU it was built for, whether
    /// the server has one or not.
    #[test]
    fn the_detector_runs_where_it_can() {
        let settle = |hw: &str, built_for: Option<&[&str]>, shared, nvidia, render| {
            let mut cfg = PipelineConfig {
                detect_hw: hw.into(),
                ..Default::default()
            };
            let built_for: Option<Vec<String>> =
                built_for.map(|b| b.iter().map(|s| s.to_string()).collect());
            cfg.settle_detector(built_for.as_deref(), shared, || nvidia, || render);
            (cfg.detect_hw, cfg.software_detect)
        };
        let gpu = |hw: &str| (hw.to_string(), false);
        let software = |hw: &str| (hw.to_string(), true);
        let cuda = Some(&["cuda"][..]);
        let both = Some(&["cuda", "vaapi"][..]);
        if !cfg!(target_os = "macos") {
            assert_eq!(settle("auto", cuda, false, true, false), gpu("auto"));
            assert_eq!(settle("auto", cuda, false, false, true), software("auto"));
            assert_eq!(settle("auto", both, false, true, true), gpu("auto"));
            assert_eq!(settle("auto", both, false, false, true), gpu("vaapi"));
            // A worker too old to ask was built for NVIDIA or for nothing.
            assert_eq!(settle("auto", None, false, true, false), gpu("auto"));
            assert_eq!(settle("auto", None, false, false, true), software("auto"));
        }
        assert_eq!(
            settle("auto", Some(&[]), false, true, true),
            software("auto")
        );
        assert_eq!(settle("cuda", cuda, false, false, false), software("cuda"));
        assert_eq!(settle("vaapi", cuda, false, true, true), software("vaapi"));
        // Somebody who built an older zm-next for their GPU says which it is.
        assert_eq!(settle("vaapi", None, false, false, true), gpu("vaapi"));
        assert_eq!(settle("vaapi", None, false, true, false), software("vaapi"));
        // `decode_detect` can use the processor when zm-infer has the model.
        assert_eq!(settle("cpu", cuda, true, true, false), gpu("cpu"));
        assert_eq!(settle("cpu", cuda, false, true, false), software("cpu"));
    }

    #[test]
    fn a_gpu_that_turns_up_later_is_used() {
        let mut cfg = PipelineConfig::default();
        let built_for = ["cuda".to_string(), "vaapi".to_string()];
        cfg.settle_detector(Some(&built_for), false, || false, || false);
        assert!(cfg.software_detect);
        let now = cfg.looked_at_again(|| false, || false);
        assert!(now.software_detect);
        let now = cfg.looked_at_again(|| false, || true);
        assert_eq!(
            (now.detect_hw.as_str(), now.software_detect),
            ("vaapi", false)
        );
        // One that was there is not looked for again.
        let mut cfg = PipelineConfig::default();
        cfg.settle_detector(Some(&built_for), false, || true, || false);
        let now = cfg.looked_at_again(|| panic!("asked"), || panic!("asked"));
        assert!(!now.software_detect);
    }

    #[test]
    fn nvidia_gpus_go_by_these_names() {
        assert!(["nvidia0", "nvidia1", "nvidia12", "dxg"]
            .iter()
            .all(|d| is_nvidia_gpu(d)));
        for other in ["nvidiactl", "nvidia-uvm", "nvidia-modeset", "nvidia", "dri"] {
            assert!(!is_nvidia_gpu(other), "{other}");
        }
    }

    #[test]
    fn enabled_accepts_bools_and_auto_and_resolves_from_the_column() {
        #[derive(Deserialize)]
        struct Doc {
            zmnext: ZmNextConfig,
        }
        let parse = |t: &str| {
            config::Config::builder()
                .add_source(config::File::from_str(t, config::FileFormat::Toml))
                .build()
                .and_then(|c| c.try_deserialize::<Doc>())
                .map(|d| d.zmnext)
        };
        assert_eq!(
            parse("[zmnext]\nenabled = true").unwrap().setting,
            EnabledSetting::On
        );
        assert_eq!(
            parse("[zmnext]\nenabled = false").unwrap().setting,
            EnabledSetting::Off
        );
        assert_eq!(
            parse("[zmnext]\nenabled = \"auto\"").unwrap().setting,
            EnabledSetting::Auto
        );
        assert_eq!(parse("[zmnext]").unwrap().setting, EnabledSetting::Auto);
        assert!(parse("[zmnext]\nenabled = \"sometimes\"").is_err());

        let mut auto = parse("[zmnext]").unwrap();
        auto.resolve(false);
        assert!(!auto.enabled, "no worker binary: zm-next isn't installed");
        auto.resolve(true);
        assert!(auto.enabled);
        let mut off = parse("[zmnext]\nenabled = false").unwrap();
        off.resolve(true);
        assert!(!off.enabled, "explicitly off wins over an installed worker");
        let mut on = parse("[zmnext]\nenabled = true").unwrap();
        on.resolve(false);
        assert!(on.enabled);
    }

    #[test]
    fn shared_inference_turns_itself_on_only_where_it_can_work() {
        let resolved = |setting, hw: &str, installed, gpu| {
            let mut c = ShareInferenceConfig {
                setting,
                ..Default::default()
            };
            c.resolve(hw, installed, || gpu);
            c.enabled
        };
        use EnabledSetting::{Auto, Off, On};
        assert!(resolved(Auto, "auto", true, true));
        assert!(resolved(Auto, "cuda", true, true));
        assert!(!resolved(Auto, "auto", false, true), "no zm-infer");
        assert!(!resolved(Auto, "auto", true, false), "no GPU");
        assert!(!resolved(Auto, "cpu", true, true), "told to use the CPU");
        assert!(resolved(On, "auto", false, false));
        assert!(!resolved(Off, "auto", true, true));

        #[derive(Deserialize)]
        struct Doc {
            zmnext: ZmNextConfig,
        }
        // As the environment gives it: APP_ZMNEXT__SHARE_INFERENCE__ENABLED.
        for (text, want) in [
            ("", Auto),
            ("enabled = true", On),
            ("enabled = \"false\"", Off),
        ] {
            let doc: Doc = config::Config::builder()
                .add_source(config::File::from_str(
                    &format!("[zmnext.share_inference]\n{text}"),
                    config::FileFormat::Toml,
                ))
                .build()
                .and_then(|c| c.try_deserialize())
                .unwrap();
            assert_eq!(doc.zmnext.share_inference.setting, want, "{text}");
        }
    }
}
