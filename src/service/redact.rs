//! Redacted copies of recordings: a new video of an event with people, faces,
//! plates or vehicles covered, for handing to someone who may not see the rest.
//!
//! Two kinds of job run through the media job queue. A preview looks at the
//! whole recording and gives a few pictures with everyone numbered, to choose
//! who stays visible. A copy is the video. zm-next's `zm-redact` does both, as a
//! child process that says how far it is; its `docs/Redacted_Export.md` has the
//! rules for what gets covered.
//!
//! The results live in `[redact].dir`, one folder for each job, and never beside
//! the recording. They are deleted after `[redact].keep_days`. The job stays and
//! says who asked, when, what was covered and with which model.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use dashmap::DashMap;
use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::dto::request::media_jobs::GenerateVideoRequest;
use crate::dto::request::redactions::RedactionRequest;
use crate::dto::response::media_jobs::{MediaJobProgress, MediaJobResponse};
use crate::dto::response::redactions::{RedactionPreviewResponse, RedactionResult};
use crate::entity::media_jobs;
use crate::error::{AppError, AppResult, Resource, ResourceType};
use crate::server::state::AppState;
use crate::service::media_job_store::NewJob;
use crate::service::media_jobs::{self as queue, Stopped};
use crate::service::monitor_acl::MonitorScope;
use crate::service::video_encode;
use crate::service::zmnext::{onnx_info, pipeline};
use crate::util::authz::{Feature, Level};
use crate::util::claim::UserClaims;

/// Finds the people and vehicles in a recording and numbers them.
pub const KIND_PREVIEW: &str = "redact_preview";
/// Makes a redacted copy.
pub const KIND_COPY: &str = "redact";

/// Every copy's result says this.
pub const NOTICE: &str = "Watch this copy from start to end before it leaves the building. \
                          The detector can miss someone, and nothing here can know that it did.";

/// `zm-redact` reports at least every second while it works. One that is silent
/// for this long hangs.
const SILENCE: Duration = Duration::from_secs(10 * 60);
/// A preview's pictures show everyone, so they don't stay long.
const PREVIEW_DAYS: u32 = 1;
const PREVIEW_FILE: &str = "preview.json";
const SCAN_FILE: &str = "scan.json";

pub fn is_redaction(kind: &str) -> bool {
    matches!(kind, KIND_PREVIEW | KIND_COPY)
}

/// The redaction jobs this server is running.
#[derive(Default)]
pub struct Running(DashMap<u32, (MediaJobProgress, CancellationToken)>);

impl Running {
    pub fn progress(&self, id: u32) -> Option<MediaJobProgress> {
        self.0.get(&id).map(|run| run.0.clone())
    }

    /// Stop a job. `false` when it isn't running here.
    pub fn cancel(&self, id: u32) -> bool {
        self.0.get(&id).map(|run| run.1.cancel()).is_some()
    }

    fn start(&self, id: u32) -> (Run<'_>, CancellationToken) {
        let cancel = CancellationToken::new();
        let progress = MediaJobProgress {
            stage: "prepare".into(),
            done: 0.0,
        };
        self.0.insert(id, (progress, cancel.clone()));
        (Run { all: self, id }, cancel)
    }
}

/// A job's place in [`Running`], given up when the job ends.
struct Run<'a> {
    all: &'a Running,
    id: u32,
}

impl Run<'_> {
    fn progress(&self, stage: &str, done: f64) {
        if let Some(mut run) = self.all.0.get_mut(&self.id) {
            run.0 = MediaJobProgress {
                stage: stage.into(),
                done,
            };
        }
    }
}

impl Drop for Run<'_> {
    fn drop(&mut self) {
        self.all.0.remove(&self.id);
    }
}

// ---- Asking -------------------------------------------------------------------

/// `zm-redact`, from beside the zm-next worker, whose plugins it loads.
fn binary(state: &AppState) -> PathBuf {
    let config = &state.config;
    let worker = config
        .daemon
        .resolve_worker_binary(&config.zmnext.worker.binary);
    // A link on PATH points into the folder that has the rest.
    worker
        .canonicalize()
        .unwrap_or(worker)
        .with_file_name("zm-redact")
}

async fn enqueue(
    state: &AppState,
    scope: &MonitorScope,
    claims: &UserClaims,
    event_id: u64,
    kind: &str,
    mut params: Map<String, Value>,
) -> AppResult<MediaJobResponse> {
    let event = queue::visible_event(state, scope, event_id, Level::View).await?;
    if event.end_date_time.is_none() {
        return Err(AppError::ConflictError(
            "the event is still being recorded".into(),
        ));
    }
    if !binary(state).is_file() {
        return Err(AppError::ServiceUnavailableError(
            "a redacted copy needs zm-next with zm-redact installed on this server".into(),
        ));
    }
    params.insert("requested_by".into(), json!(claims.user));
    let job = queue::enqueue(
        state,
        NewJob {
            kind: kind.into(),
            event_id: event.id,
            monitor_id: event.monitor_id,
            params: serde_json::to_string(&params)?,
            created_by: Some(claims.uid),
            created_at: queue::now(),
        },
    )
    .await?;
    info!(
        "media job {}: {} asked for a {} of event {event_id}",
        job.id,
        claims.user,
        if kind == KIND_COPY {
            "redacted copy"
        } else {
            "redaction preview"
        }
    );
    Ok(job)
}

pub async fn enqueue_preview(
    state: &AppState,
    scope: &MonitorScope,
    claims: &UserClaims,
    event_id: u64,
) -> AppResult<MediaJobResponse> {
    enqueue(state, scope, claims, event_id, KIND_PREVIEW, Map::new()).await
}

pub async fn enqueue_copy(
    state: &AppState,
    scope: &MonitorScope,
    claims: &UserClaims,
    event_id: u64,
    req: RedactionRequest,
) -> AppResult<MediaJobResponse> {
    match req.preview_job_id {
        Some(preview) => {
            let (_, dir) = finished(state, scope, event_id, preview, KIND_PREVIEW).await?;
            let preview = read_preview(&dir).await?;
            for number in &req.keep {
                if !preview.tracks.iter().any(|t| t.number == *number) {
                    return Err(AppError::BadRequestError(format!(
                        "the preview has no number {number}"
                    )));
                }
            }
        }
        None if !req.keep.is_empty() => {
            return Err(AppError::BadRequestError(
                "keep needs the preview_job_id its numbers are from".into(),
            ))
        }
        None => {}
    }
    let Value::Object(params) = serde_json::to_value(&req)? else {
        return Err(AppError::InternalServerError("not an object".into()));
    };
    enqueue(state, scope, claims, event_id, KIND_COPY, params).await
}

// ---- Results ------------------------------------------------------------------

fn folder(state: &AppState, id: u32) -> PathBuf {
    state.config.redact.dir.join(id.to_string())
}

/// When a finished redaction's files are deleted.
pub fn expires_at(state: &AppState, job: &media_jobs::Model) -> Option<jiff::Timestamp> {
    let days = state.config.redact.keep_days.max(1);
    let days = match job.kind.as_str() {
        KIND_COPY => days,
        KIND_PREVIEW => days.min(PREVIEW_DAYS),
        _ => return None,
    };
    if job.status != queue::DONE {
        return None;
    }
    let from = crate::util::time::utc_instant(job.finished_at?);
    from.checked_add(jiff::SignedDuration::from_hours(24 * i64::from(days)))
        .ok()
}

fn gone() -> AppError {
    AppError::NotFoundError(Resource {
        details: vec![("reason".into(), "its files have expired".into())],
        resource_type: ResourceType::File,
    })
}

async fn of_event(
    state: &AppState,
    scope: &MonitorScope,
    event_id: u64,
    id: u32,
) -> AppResult<media_jobs::Model> {
    let job = queue::visible_job(state, scope, id, Level::View).await?;
    if job.event_id == event_id && is_redaction(&job.kind) {
        Ok(job)
    } else {
        Err(queue::job_not_found(id))
    }
}

/// A finished job of `kind` and the folder its files are in.
async fn finished(
    state: &AppState,
    scope: &MonitorScope,
    event_id: u64,
    id: u32,
    kind: &str,
) -> AppResult<(media_jobs::Model, PathBuf)> {
    let job = of_event(state, scope, event_id, id).await?;
    if job.kind != kind {
        return Err(queue::job_not_found(id));
    }
    if job.status != queue::DONE {
        return Err(AppError::ConflictError(format!(
            "the job is {}",
            job.status
        )));
    }
    let dir = folder(state, id);
    if expires_at(state, &job).is_none_or(|t| t <= jiff::Timestamp::now()) || !dir.is_dir() {
        return Err(gone());
    }
    Ok((job, dir))
}

async fn read_preview(dir: &Path) -> AppResult<RedactionPreviewResponse> {
    let text = tokio::fs::read(dir.join(PREVIEW_FILE))
        .await
        .map_err(|_| gone())?;
    Ok(serde_json::from_slice(&text)?)
}

pub async fn job(
    state: &AppState,
    scope: &MonitorScope,
    event_id: u64,
    id: u32,
) -> AppResult<MediaJobResponse> {
    let job = of_event(state, scope, event_id, id).await?;
    Ok(queue::response(state, &job))
}

pub async fn preview(
    state: &AppState,
    scope: &MonitorScope,
    event_id: u64,
    id: u32,
) -> AppResult<RedactionPreviewResponse> {
    let (_, dir) = finished(state, scope, event_id, id, KIND_PREVIEW).await?;
    read_preview(&dir).await
}

/// One of a preview's pictures.
pub async fn frame(
    state: &AppState,
    scope: &MonitorScope,
    event_id: u64,
    id: u32,
    name: &str,
) -> AppResult<PathBuf> {
    let (_, dir) = finished(state, scope, event_id, id, KIND_PREVIEW).await?;
    if !read_preview(&dir)
        .await?
        .frames
        .iter()
        .any(|f| f.name == name)
    {
        return Err(gone());
    }
    video_encode::file_in(&dir, name).map_err(|_| gone())
}

/// The redacted copy's file, and the name to save it as. That says nothing
/// about the camera.
pub async fn copy(
    state: &AppState,
    scope: &MonitorScope,
    event_id: u64,
    id: u32,
) -> AppResult<(PathBuf, String)> {
    let (job, dir) = finished(state, scope, event_id, id, KIND_COPY).await?;
    let path = video_encode::file_in(&dir, job.output.as_deref().unwrap_or_default())
        .ok()
        .filter(|p| p.is_file())
        .ok_or_else(gone)?;
    let kind = path.extension().and_then(|e| e.to_str()).unwrap_or("mp4");
    let name = format!("event-{event_id}-redacted.{kind}");
    Ok((path, name))
}

/// Stop a job, or delete a finished one with its files. For whoever asked for
/// it, and for those who may edit the event.
pub async fn delete(
    state: &AppState,
    scope: &MonitorScope,
    claims: &UserClaims,
    event_id: u64,
    id: u32,
) -> AppResult<()> {
    let job = of_event(state, scope, event_id, id).await?;
    let edits = claims.perms.level(Feature::Events) >= Level::Edit
        && scope.allows(job.monitor_id, Level::Edit);
    if job.created_by != Some(claims.uid) && !edits {
        return Err(AppError::PermissionDeniedError(
            "someone else asked for this copy".into(),
        ));
    }
    queue::remove(state, &job).await
}

pub(crate) async fn delete_files(state: &AppState, id: u32) -> std::io::Result<()> {
    match tokio::fs::remove_dir_all(folder(state, id)).await {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Delete the files of jobs that have expired or that nobody has a record of.
pub async fn delete_expired(state: &AppState) {
    let Ok(mut folders) = tokio::fs::read_dir(&state.config.redact.dir).await else {
        return;
    };
    let store = queue::jobs(state).await;
    while let Ok(Some(entry)) = folders.next_entry().await {
        let Some(id) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        let expired = match store.get(state.db(), id).await {
            Ok(None) => true,
            Ok(Some(job)) => expires_at(state, &job).is_some_and(|t| t <= jiff::Timestamp::now()),
            Err(e) => {
                warn!("redacted copies: {e}");
                return;
            }
        };
        if expired {
            match delete_files(state, id).await {
                Ok(()) => info!("media job {id}: its files have expired and are deleted"),
                Err(e) => warn!("media job {id}: deleting its files: {e}"),
            }
        }
    }
}

// ---- Running --------------------------------------------------------------------

/// Run a job. Gives its output's name and its parameters, with what was done
/// added to them.
pub(crate) async fn run(
    state: &AppState,
    job: &media_jobs::Model,
) -> Result<(String, String), Stopped> {
    let (run, cancel) = state.redactions.start(job.id);
    let dir = folder(state, job.id);
    let result = tokio::select! {
        result = make(state, job, &dir, &run) => result.map_err(Stopped::Failed),
        () = cancel.cancelled() => Err(Stopped::Cancelled),
    };
    if result.is_err() {
        if let Err(e) = delete_files(state, job.id).await {
            warn!("media job {}: deleting its files: {e}", job.id);
        }
    }
    result
}

async fn make(
    state: &AppState,
    job: &media_jobs::Model,
    dir: &Path,
    run: &Run<'_>,
) -> Result<(String, String), String> {
    let event = crate::repo::events::find_by_id(state, job.event_id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or("the event is gone")?;
    let monitor = crate::repo::monitors::find_by_id(state.db(), event.monitor_id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or("the event's monitor is gone")?;
    let zones = crate::repo::zones::find_by_monitor(state.db(), monitor.id)
        .await
        .map_err(|e| e.to_string())?;
    let (width, height) = crate::repo::monitors::capture_size(&monitor);
    let regions = pipeline::privacy_percent(&zones, width.into(), height.into())
        .ok_or("a privacy zone of the monitor can't be placed on the picture")?;

    // What an interrupted run left behind.
    let _ = tokio::fs::remove_dir_all(dir).await;
    make_folder(dir)
        .await
        .map_err(|e| format!("{}: {e}", dir.display()))?;

    let files = crate::service::event_storage::event_directory(state, &event)
        .await
        .map_err(|e| e.to_string())?;
    let made = dir.join("input.mp4");
    let input = if event.default_video.is_empty() {
        let plain = GenerateVideoRequest::default();
        queue::render(state, &event, &files, &plain, made.clone()).await?;
        made.clone()
    } else {
        video_encode::file_in(&files, &event.default_video)?
    };

    let mut params: Map<String, Value> =
        serde_json::from_str(&job.params).map_err(|e| format!("bad parameters: {e}"))?;
    let mut task = task(state, &input, dir);
    task["regions"] = json!(regions);
    if job.kind == KIND_PREVIEW {
        task["task"] = json!("preview");
        task["scan_file"] = json!(dir.join(SCAN_FILE));
    } else {
        task["task"] = json!("export");
        for key in ["cover", "keep", "style", "sound", "occupants"] {
            if let Some(value) = params.get(key) {
                task[key] = value.clone();
            }
        }
        if let Some(preview) = params.get("preview_job_id").and_then(Value::as_u64) {
            let scan = state.config.redact.dir.join(preview.to_string());
            task["scan_file"] = json!(scan.join(SCAN_FILE));
        }
    }
    let result = zm_redact(&binary(state), &task, run).await?;
    let _ = tokio::fs::remove_file(&made).await;

    if job.kind == KIND_PREVIEW {
        serde_json::from_value::<RedactionPreviewResponse>(result.clone())
            .map_err(|e| format!("zm-redact's preview can't be read: {e}"))?;
        tokio::fs::write(dir.join(PREVIEW_FILE), result.to_string())
            .await
            .map_err(|e| format!("the preview can't be saved: {e}"))?;
        return Ok((PREVIEW_FILE.into(), job.params.clone()));
    }
    let file = result["file"].as_str().unwrap_or_default().to_string();
    if !video_encode::file_in(dir, &file)?.is_file() {
        return Err("zm-redact made no file".into());
    }
    let mut done: RedactionResult = serde_json::from_value(result)
        .map_err(|e| format!("zm-redact's result can't be read: {e}"))?;
    done.notice = NOTICE.into();
    done.privacy_zones = regions.len() as u32;
    params.insert("result".into(), json!(done));
    Ok((file, Value::Object(params).to_string()))
}

/// Only zm-api's own account may look inside.
async fn make_folder(dir: &Path) -> std::io::Result<()> {
    let mut builder = tokio::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(dir).await
}

/// `zm-redact`'s job file, without what the job itself says.
fn task(state: &AppState, input: &Path, dir: &Path) -> Value {
    let cfg = &state.config.redact;
    let worker = &state.config.zmnext.pipeline;
    let model = cfg.model_path.as_ref().unwrap_or(&worker.model_path);
    // The configured size is for the worker's model.
    let size = onnx_info::read(model)
        .input_size
        .or(worker.detect_input_size);
    let mut objects = pipeline::detector_hardware(worker);
    objects["model_path"] = json!(model);
    if let Some(size) = size {
        objects["input_size"] = json!(size);
    }
    if let Some(tiles) = cfg.tiles {
        objects["tiles"] = json!(tiles);
    }
    let mut task = json!({
        "input": input,
        "output_dir": dir,
        "threads": cfg.threads,
        "objects": objects,
    });
    if let Some(face) = &cfg.face {
        task["face"] = face.clone();
    }
    if let Some(plate) = &cfg.plate {
        task["plate"] = plate.clone();
    }
    task
}

/// Run `zm-redact` and give its result. Dropping this stops it.
async fn zm_redact(binary: &Path, task: &Value, run: &Run<'_>) -> Result<Value, String> {
    let mut child = tokio::process::Command::new(binary)
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("zm-redact can't be started: {e}"))?;
    let stdout = child.stdout.take().ok_or("zm-redact has no output")?;
    if let Some(stderr) = child.stderr.take() {
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                debug!("zm-redact: {line}");
            }
        });
    }
    if let Some(mut stdin) = child.stdin.take() {
        // If it has stopped already, its last line says why.
        let _ = stdin.write_all(task.to_string().as_bytes()).await;
    }

    let mut lines = BufReader::new(stdout).lines();
    let mut last = None;
    loop {
        let line = tokio::time::timeout(SILENCE, lines.next_line())
            .await
            .map_err(|_| "zm-redact stopped answering")?
            .map_err(|e| format!("zm-redact can't be read: {e}"))?;
        let Some(line) = line else { break };
        let Ok(said) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if said["event"] == "progress" {
            run.progress(
                said["stage"].as_str().unwrap_or_default(),
                said["progress"].as_f64().unwrap_or_default(),
            );
        } else {
            last = Some(said);
        }
    }
    let status = child.wait().await.map_err(|e| e.to_string())?;
    match last {
        Some(mut said) if said["event"] == "done" && status.success() => Ok(said["result"].take()),
        Some(said) if said["event"] == "error" => Err(said["message"]
            .as_str()
            .unwrap_or("zm-redact failed")
            .to_string()),
        _ => Err(format!("zm-redact ended without a result ({status})")),
    }
}
