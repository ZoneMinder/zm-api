//! zm-api side of the zm-next worker integration.
//!
//! * [`alarm`] — a worker's alarm state, and forcing or cancelling alarms.
//! * [`detail`] — typed views over the EVENT `json_detail` JSON payloads.
//! * [`detection`] — the detector settings a monitor has of its own.
//! * [`fit`] — leaves out of a pipeline what an older worker doesn't have.
//! * [`graph`] — validation for the stored processing plugin graph.
//! * [`ingest`] — maps decoded monitor EVENTs onto Events/Frames rows.
//! * [`installed`] — the plugins and setting schemas of the installed zm-next.
//! * [`models`] — the model files a stored graph may load, and the default detector.
//! * [`ondemand`] — snapshot / describe a monitor now via worker commands.
//! * [`onnx_info`] — what a model file says: its kind, input size, classes and licence.
//! * [`results`] — keeps the plates, speeds, faces and reviews workers report.
//! * [`status_row`] — the `Monitor_Status` rows zmc would have written.
//! * [`vision`] — the stages that describe and review events, from the settings.
//! * [`vision_test`] — asks the provider about a picture zm-api draws.
//! * [`shared_inference`] — gives workers their own models when `zm-infer` fails.
//! * [`pipeline`] — generates/composes a worker pipeline JSON from a monitor,
//!   its zones, and (when present) its stored processing graph.

pub mod alarm;
pub mod control;
pub mod detail;
pub mod detection;
pub mod fit;
pub mod gpu_fallback;
pub mod graph;
pub mod ingest;
pub mod installed;
pub mod models;
pub mod ondemand;
pub mod onnx_info;
pub mod pipeline;
pub mod results;
pub mod secrets;
pub mod shared_inference;
pub mod status_row;
pub mod vision;
pub mod vision_test;

pub use ingest::EventIngestor;
pub use pipeline::generate_pipeline;
