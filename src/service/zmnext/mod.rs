//! zm-api side of the zm-next worker integration.
//!
//! * [`alarm`] — a worker's alarm state, and forcing or cancelling alarms.
//! * [`detail`] — typed views over the EVENT `json_detail` JSON payloads.
//! * [`graph`] — validation for the stored processing plugin graph.
//! * [`ingest`] — maps decoded monitor EVENTs onto Events/Frames rows.
//! * [`models`] — the model files a stored graph may load.
//! * [`ondemand`] — snapshot / describe a monitor now via worker commands.
//! * [`status_row`] — the `Monitor_Status` rows zmc would have written.
//! * [`shared_inference`] — gives workers their own models when `zm-infer` fails.
//! * [`pipeline`] — generates/composes a worker pipeline JSON from a monitor,
//!   its zones, and (when present) its stored processing graph.

pub mod alarm;
pub mod control;
pub mod detail;
pub mod graph;
pub mod ingest;
pub mod models;
pub mod ondemand;
pub mod pipeline;
pub mod secrets;
pub mod shared_inference;
pub mod status_row;

pub use ingest::EventIngestor;
pub use pipeline::generate_pipeline;
