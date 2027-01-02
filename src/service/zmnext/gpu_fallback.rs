//! Cameras whose GPU detector can't start.
//!
//! zm-api takes a GPU that opens for one that works. Its driver may still be
//! missing something, or not decode this camera's video. The detector then finds
//! nothing and the worker says so. The processor takes over for that monitor
//! until zm-api restarts, and the log and the monitor's status say why.

use std::sync::Arc;
use std::time::Duration;

use crate::daemon::DaemonManager;
use crate::streaming::source::worker_status::WorkerStatus;
use crate::streaming::source::SourceRouter;

const EVERY: Duration = Duration::from_secs(10);

/// Why the worker's `decode_detect` can't use its GPU. It has other troubles,
/// such as a damaged model, which the processor would have too. When CUDA fails,
/// the reason is ONNX Runtime's, a page of it, and that is in the log.
fn gpu_trouble(status: &WorkerStatus) -> Option<&str> {
    status.degraded.get("decode_detect")?;
    let why = status.reasons.get("decode_detect")?.as_str();
    if why.starts_with("no GPU backend") || why == "the decoder did not start" {
        return Some(why);
    }
    let cuda = why.starts_with("the model did not load") && why.to_lowercase().contains("cuda");
    cuda.then_some("CUDA could not load the model, see the worker's log")
}

pub struct Watch {
    manager: Arc<DaemonManager>,
    router: Arc<SourceRouter>,
}

impl Watch {
    pub fn new(manager: Arc<DaemonManager>, router: Arc<SourceRouter>) -> Self {
        Self { manager, router }
    }

    pub fn spawn(self) {
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(EVERY);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                self.check().await;
            }
        });
    }

    /// Look at every running worker once.
    pub async fn check(&self) {
        for id in self.manager.zmnext_monitors().await {
            let status = self.router.worker_status(id);
            let Some(why) = status.as_ref().and_then(gpu_trouble) else {
                continue;
            };
            if let Err(e) = self.manager.detect_on_processor(id, why).await {
                tracing::error!("Can't restart monitor {id}'s worker: {e}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_gpus_troubles_count() {
        let says = |component: &str, why: &str| {
            let mut status = WorkerStatus::default();
            let (component, why) = (component.to_string(), why.to_string());
            status
                .degraded
                .insert(component.clone(), "detections_dropped".into());
            status.reasons.insert(component, why);
            gpu_trouble(&status).is_some()
        };
        assert!(says("decode_detect", "no GPU backend for hw=vaapi"));
        assert!(says("decode_detect", "the decoder did not start"));
        assert!(!says(
            "decode_detect",
            "the model did not load: /m/x.onnx: Load model from /m/x.onnx failed: Protobuf parsing failed."
        ));
        // As ONNX Runtime 1.27 puts it with the driver there and the device not.
        assert!(says(
            "decode_detect",
            "the model did not load: /m/x.onnx: /onnxruntime_src/onnxruntime/core/providers/cuda/cuda_call.cc:122 \
             CUDA failure 100: no CUDA-capable device is detected"
        ));
        assert!(!says("zm-infer", "the decoder did not start"));
        assert!(gpu_trouble(&WorkerStatus::default()).is_none());
    }
}
