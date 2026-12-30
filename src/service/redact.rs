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
//! the recording. They are deleted after `[redact].keep_days`, and with their
//! event. The job stays and says who asked, when, what was covered and with which
//! model.
//!
//! One server runs a job and keeps its files, and the job says which
//! ([`crate::service::media_job_store::SERVER`]). The others send every request
//! for it there.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use dashmap::DashMap;
use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Child;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::cluster::Owner;
use crate::dto::request::media_jobs::GenerateVideoRequest;
use crate::dto::request::redactions::RedactionRequest;
use crate::dto::response::media_jobs::{MediaJobProgress, MediaJobResponse};
use crate::dto::response::redactions::{RedactionPreviewResponse, RedactionResult};
use crate::entity::events::Model as EventModel;
use crate::entity::media_jobs;
use crate::entity::sea_orm_active_enums::{Orientation, Units, ZoneType};
use crate::error::{AppError, AppResult, Resource, ResourceType};
use crate::server::state::AppState;
use crate::service::media_job_store::{self as store, JobStore, NewJob};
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
/// How long a job may run, unless `[redact].max_minutes` says otherwise: this, and
/// so many times the recording's length. 4K on four processor threads took ten times
/// its length.
const TIME_LIMIT: Duration = Duration::from_secs(15 * 60);
const TIMES_LENGTH: f64 = 20.0;
const LONGEST: Duration = Duration::from_secs(12 * 3600);
/// What a job leaves free on the disk.
const SPARE_BYTES: u64 = 1 << 30;
/// A preview's pictures show everyone, so they don't stay long.
const PREVIEW_DAYS: u32 = 1;
const PREVIEW_FILE: &str = "preview.json";
const SCAN_FILE: &str = "scan.json";
/// In every folder that zm-api makes for a job. It says whose jobs those are, as
/// more than one zm-api can have the same `[redact].dir`.
const MARK_FILE: &str = ".zm-api-job";

pub fn is_redaction(kind: &str) -> bool {
    matches!(kind, KIND_PREVIEW | KIND_COPY)
}

/// The redaction jobs this server is running.
#[derive(Default)]
pub struct Running {
    jobs: DashMap<u32, (MediaJobProgress, CancellationToken)>,
    /// Says that one is waiting.
    pub(crate) wake: tokio::sync::Notify,
}

impl Running {
    pub fn progress(&self, id: u32) -> Option<MediaJobProgress> {
        self.jobs.get(&id).map(|run| run.0.clone())
    }

    /// Stop a job. `false` when it isn't running here.
    pub fn cancel(&self, id: u32) -> bool {
        self.jobs.get(&id).map(|run| run.1.cancel()).is_some()
    }

    fn start(&self, id: u32) -> (Run<'_>, CancellationToken) {
        let cancel = CancellationToken::new();
        let progress = MediaJobProgress {
            stage: "prepare".into(),
            done: 0.0,
        };
        self.jobs.insert(id, (progress, cancel.clone()));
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
        if let Some(mut run) = self.all.jobs.get_mut(&self.id) {
            run.0 = MediaJobProgress {
                stage: stage.into(),
                done,
            };
        }
    }
}

impl Drop for Run<'_> {
    fn drop(&mut self) {
        self.all.jobs.remove(&self.id);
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
    privacy_zones(state, &event).await?;
    params.insert("requested_by".into(), json!(claims.user));
    let owner = state
        .cluster
        .event_storage_owner(state.db(), event.id)
        .await?;
    let server = match owner {
        Owner::Peer(server) => Some(server),
        Owner::Here => state.cluster.this_server(),
    };
    let job = queue::enqueue(
        state,
        NewJob {
            kind: kind.into(),
            event_id: event.id,
            monitor_id: event.monitor_id,
            params: store::on_server(&serde_json::to_string(&params)?, server),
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

/// The monitor's privacy zones, in percent of this recording's picture.
///
/// They are drawn on the picture as the monitor shows it. When it turns or flips
/// that, ZoneMinder stores the recording turned, or as it was with a mark for
/// players, and zm-next stores it as it was. The row doesn't say which, so there is
/// no telling where in the file a zone is.
async fn privacy_zones(state: &AppState, event: &EventModel) -> AppResult<Vec<Value>> {
    let refuse = |why: &str| Err(AppError::ConflictError(why.into()));
    let mut zones = crate::repo::zones::find_by_monitor(state.db(), event.monitor_id).await?;
    zones.retain(|z| z.r#type == ZoneType::Privacy);
    if zones.is_empty() {
        return Ok(Vec::new());
    }
    let Some(monitor) = crate::repo::monitors::find_by_id(state.db(), event.monitor_id).await?
    else {
        return refuse("the event's monitor is gone");
    };
    if [&event.orientation, &monitor.orientation]
        .iter()
        .any(|o| **o != Orientation::Rotate0)
    {
        return refuse(
            "the monitor turns or flips its picture and has a privacy zone, and zm-api can't \
             tell where that zone is in the recording",
        );
    }
    let now = crate::repo::monitors::capture_size(&monitor);
    let mut size = (event.width, event.height);
    if size.0 == 0 || size.1 == 0 {
        size = now;
    }
    if size != now && now.0 > 0 && zones.iter().any(|z| z.units == Units::Pixels) {
        return refuse(
            "the monitor's picture has another size now, and it has a privacy zone in pixels, so \
             zm-api can't tell where that zone is in the recording",
        );
    }
    match pipeline::privacy_percent(&zones, size.0.into(), size.1.into()) {
        Some(regions) => Ok(regions),
        None => refuse("a privacy zone of the monitor can't be placed on the picture"),
    }
}

// ---- Results ------------------------------------------------------------------

fn folder(state: &AppState, id: u32) -> PathBuf {
    state.config.redact.dir.join(format!("redact-{id}"))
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
    // Nothing outlives the event.
    queue::visible_event(state, scope, event_id, Level::View).await?;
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

/// Whose jobs this zm-api runs, for [`MARK_FILE`].
async fn mark(state: &AppState) -> String {
    match queue::jobs(state).await {
        JobStore::Table => {
            let db = &state.config.db;
            format!("the jobs of database {} on {}", db.database_name, db.host)
        }
        JobStore::File(file) => format!("the jobs in {}", file.path().display()),
    }
}

/// Whether zm-api made this folder, for a job of its own.
///
/// One of another zm-api counts too once that must be done with it. It may be this
/// one, from before its database or state directory moved, and then nobody else will
/// delete it.
async fn is_ours(state: &AppState, dir: &Path) -> bool {
    let file = dir.join(MARK_FILE);
    let Ok(said) = tokio::fs::read_to_string(&file).await else {
        return false;
    };
    let done_with =
        Duration::from_secs(24 * 3600 * u64::from(state.config.redact.keep_days.max(1) + 1));
    said == mark(state).await
        || tokio::fs::metadata(&file)
            .await
            .and_then(|m| m.modified())
            .is_ok_and(|t| t.elapsed().is_ok_and(|age| age > done_with))
}

/// Delete a job's files.
pub(crate) async fn delete_files(state: &AppState, id: u32) -> std::io::Result<()> {
    let dir = folder(state, id);
    if !is_ours(state, &dir).await {
        return Ok(());
    }
    // The mark goes last. Without it nobody would delete the rest.
    let mut files = tokio::fs::read_dir(&dir).await?;
    while let Some(file) = files.next_entry().await? {
        if file.file_name() == MARK_FILE {
            continue;
        }
        if file.file_type().await?.is_dir() {
            tokio::fs::remove_dir_all(file.path()).await?;
        } else {
            tokio::fs::remove_file(file.path()).await?;
        }
    }
    tokio::fs::remove_dir_all(dir).await
}

/// Delete the files that nobody may see any more: of jobs that have expired or
/// ended without a result, of events that are gone, and of jobs without a record.
pub async fn delete_expired(state: &AppState) {
    let Ok(mut folders) = tokio::fs::read_dir(&state.config.redact.dir).await else {
        return;
    };
    while let Ok(Some(entry)) = folders.next_entry().await {
        let name = entry.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|n| n.strip_prefix("redact-"))
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        if !is_ours(state, &entry.path()).await {
            continue;
        }
        match wanted(state, id).await {
            Ok(true) => {}
            Ok(false) => match delete_files(state, id).await {
                Ok(()) => info!("media job {id}: its files are deleted"),
                Err(e) => warn!("media job {id}: deleting its files: {e}"),
            },
            Err(e) => {
                warn!("redacted copies: {e}");
                return;
            }
        }
    }
}

/// Whether a job still needs its files.
async fn wanted(state: &AppState, id: u32) -> AppResult<bool> {
    let Some(job) = queue::jobs(state).await.get(state.db(), id).await? else {
        return Ok(false);
    };
    if matches!(job.status.as_str(), store::QUEUED | store::RUNNING) {
        return Ok(true);
    }
    Ok(
        expires_at(state, &job).is_some_and(|t| t > jiff::Timestamp::now())
            && crate::repo::events::find_by_id(state, job.event_id)
                .await?
                .is_some(),
    )
}

// ---- Running --------------------------------------------------------------------

/// Run a job. Gives its output's name and its parameters, with what was done
/// added to them.
pub(crate) async fn run(
    state: &AppState,
    job: &media_jobs::Model,
) -> Result<(String, String), Stopped> {
    let (run, cancel) = state.redactions.start(job.id);
    let result = in_time(state, job, &run, &cancel).await;
    let result = if cancel.is_cancelled() {
        Err(Stopped::Cancelled)
    } else {
        result.map_err(Stopped::Failed)
    };
    if result.is_err() {
        if let Err(e) = delete_files(state, job.id).await {
            warn!("media job {}: deleting its files: {e}", job.id);
        }
    }
    result
}

fn seconds(event: &EventModel) -> f64 {
    queue::VideoSource::from(event).length_secs
}

fn time_limit(max_minutes: Option<u32>, seconds: f64) -> Duration {
    match max_minutes {
        Some(minutes) => Duration::from_secs(60 * u64::from(minutes)),
        None => Duration::try_from_secs_f64(seconds * TIMES_LENGTH)
            .map_or(LONGEST, |d| (TIME_LIMIT + d).min(LONGEST)),
    }
}

/// [`make`] it, unless it is cancelled or takes too long. When this returns nothing
/// writes in the job's folder any more.
async fn in_time(
    state: &AppState,
    job: &media_jobs::Model,
    run: &Run<'_>,
    cancel: &CancellationToken,
) -> Result<(String, String), String> {
    let event = crate::repo::events::find_by_id(state, job.event_id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or("the event is gone")?;
    let limit = time_limit(state.config.redact.max_minutes, seconds(&event));
    let stop = CancellationToken::new();
    let mut made = std::pin::pin!(make(state, job, &event, run, &stop));
    let why = tokio::select! {
        made = &mut made => return made,
        () = cancel.cancelled() => "cancelled".to_string(),
        () = tokio::time::sleep(limit) => format!(
            "it took longer than {} minutes, the most that this recording may take",
            limit.as_secs() / 60
        ),
    };
    stop.cancel();
    let _ = made.await;
    Err(why)
}

/// The most a job can write. `zm-redact` uses at most 2.5 bits for each pixel each
/// second, or 4 Mbit/s for a small picture, and has two versions of a copy while it
/// finishes. An event without a recording is made into one first, about as large.
fn room_needed(copy: bool, from_pictures: bool, width: u16, height: u16, seconds: f64) -> u64 {
    let bits = (f64::from(width) * f64::from(height) * 2.5).max(4e6);
    let versions = if copy { 2.0 } else { 0.0 } + if from_pictures { 1.0 } else { 0.0 };
    (bits / 8.0 * seconds * versions) as u64
}

async fn make(
    state: &AppState,
    job: &media_jobs::Model,
    event: &EventModel,
    run: &Run<'_>,
    stop: &CancellationToken,
) -> Result<(String, String), String> {
    let dir = &folder(state, job.id);
    let copies = job.kind == KIND_COPY;
    let regions = privacy_zones(state, event)
        .await
        .map_err(|e| e.to_string())?;

    // What an interrupted run left behind.
    delete_files(state, job.id)
        .await
        .map_err(|e| format!("an earlier try's files can't be deleted: {e}"))?;
    make_folder(state, dir).await.map_err(|e| {
        warn!("media job {}: {}: {e}", job.id, dir.display());
        format!("its folder can't be made ({e}); zm-api's log says which")
    })?;
    let from_pictures = event.default_video.is_empty();
    let needed = room_needed(
        copies,
        from_pictures,
        event.width,
        event.height,
        seconds(event),
    );
    let free = crate::daemon::stats::filesystem_usage(dir)
        .map_err(|e| format!("the free disk space can't be read: {e}"))?
        .available_bytes;
    if free < needed.saturating_add(SPARE_BYTES) {
        let gb = |bytes: u64| bytes as f64 / 1e9;
        return Err(format!(
            "there is not enough disk space for it on the server: it may need {:.1} GB, {:.1} GB \
             must stay free, and {:.1} GB is free now",
            gb(needed),
            gb(SPARE_BYTES),
            gb(free)
        ));
    }

    let files = crate::service::event_storage::event_directory(state, event)
        .await
        .map_err(|e| e.to_string())?;
    let made = dir.join("input.mp4");
    let input = if from_pictures {
        let plain = GenerateVideoRequest::default();
        queue::render(state, event, &files, &plain, made.clone(), stop).await?;
        made.clone()
    } else {
        video_encode::file_in(&files, &event.default_video)?
    };

    let mut params: Map<String, Value> =
        serde_json::from_str(&job.params).map_err(|e| format!("bad parameters: {e}"))?;
    let mut task = task(state, &input, dir);
    task["regions"] = json!(regions);
    if !copies {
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
            let preview = u32::try_from(preview).map_err(|e| e.to_string())?;
            task["scan_file"] = json!(folder(state, preview).join(SCAN_FILE));
        }
    }
    let result = zm_redact(&binary(state), &task, run, stop).await?;
    if from_pictures {
        // It shows everybody.
        tokio::fs::remove_file(&made)
            .await
            .map_err(|e| format!("the video it was made from can't be deleted: {e}"))?;
    }

    if !copies {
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

/// Only zm-api's own account may look inside. Fails when something is there, as that
/// isn't this job's.
async fn make_folder(state: &AppState, dir: &Path) -> std::io::Result<()> {
    let mut builder = tokio::fs::DirBuilder::new();
    #[cfg(unix)]
    builder.mode(0o700);
    builder
        .recursive(true)
        .create(&state.config.redact.dir)
        .await?;
    // An empty one can be from a run that ended before it wrote the mark.
    let _ = tokio::fs::remove_dir(dir).await;
    builder.recursive(false).create(dir).await?;
    tokio::fs::write(dir.join(MARK_FILE), mark(state).await).await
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

/// Run `zm-redact` and give its result. When this returns the process has ended, also
/// after a `stop`.
async fn zm_redact(
    binary: &Path,
    task: &Value,
    run: &Run<'_>,
    stop: &CancellationToken,
) -> Result<Value, String> {
    let mut child = tokio::process::Command::new(binary)
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("zm-redact can't be started: {e}"))?;
    let result = tokio::select! {
        result = talk(&mut child, task, run) => result,
        () = stop.cancelled() => Err("zm-redact was stopped".into()),
    };
    if tokio::time::timeout(queue::ENDING, child.kill())
        .await
        .is_err()
    {
        warn!("zm-redact doesn't end when it is told to");
    }
    result
}

async fn talk(child: &mut Child, task: &Value, run: &Run<'_>) -> Result<Value, String> {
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
    let status = tokio::time::timeout(SILENCE, child.wait())
        .await
        .map_err(|_| "zm-redact doesn't end")?
        .map_err(|e| e.to_string())?;
    match last {
        Some(mut said) if said["event"] == "done" && status.success() => Ok(said["result"].take()),
        Some(said) if said["event"] == "error" => Err(said["message"]
            .as_str()
            .unwrap_or("zm-redact failed")
            .to_string()),
        _ => Err(format!("zm-redact ended without a result ({status})")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_time_limit_follows_the_length() {
        let minutes = |set, seconds| time_limit(set, seconds).as_secs() / 60;
        assert_eq!(minutes(None, 0.0), 15);
        assert_eq!(minutes(None, 600.0), 215);
        assert_eq!(minutes(None, 1e9), 720);
        assert_eq!(minutes(None, 1e300), 720);
        assert_eq!(minutes(Some(3), 600.0), 3);
    }

    #[test]
    fn a_copy_needs_room_for_two_versions() {
        let hour = |copy, pictures| room_needed(copy, pictures, 3840, 2160, 3600.0) / 1_000_000_000;
        assert_eq!(hour(true, false), 18);
        assert_eq!(hour(true, true), 27);
        assert_eq!(hour(false, true), 9);
        assert_eq!(hour(false, false), 0);
        // A small picture gets 4 Mbit/s.
        assert_eq!(room_needed(true, false, 640, 360, 10.0), 10_000_000);
    }
}
