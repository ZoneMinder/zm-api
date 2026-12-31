//! Tools about the monitors themselves and the disks they record to.

use std::sync::Arc;

use futures::future::BoxFuture;
use futures::FutureExt;
use jiff::Timestamp;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::Mutex;

use super::super::args::{clean, local, parse, rows, told};
use super::super::{Output, Tool, ToolCtx, ToolError, ToolResult};
use super::*;
use crate::dto::response::StorageResponse;
use crate::entity::sea_orm_active_enums::Capturing;
use crate::entity::{monitor_status, monitors};
use crate::repo::assistant as repo;
use crate::service::zmnext::ondemand;

pub const LIST_MONITORS: Tool = Tool {
    name: "list_monitors",
    title: "List cameras",
    description: "List the monitors (cameras): id, name, whether each is connected, and whether \
it is recording right now. Use it first when the user names a camera, to find its id, and for \
\"which cameras are offline\" or \"what is recording\".",
    needs: Some(Feature::Monitors),
    offered: always,
    input: || {
        object(
            json!({
                "name": {"type": "string",
                    "description": "Only monitors with this in their name."},
                "limit": limit_property(),
            }),
            &[],
        )
    },
    extra_time: no_extra_time,
    run: list_monitors,
};

pub const GET_MONITOR: Tool = Tool {
    name: "get_monitor",
    title: "Look at one camera",
    description: "What one monitor (camera) is doing now: whether it is connected, recording or \
in alarm, and its latest event. Use it for \"is the front door camera working\" and \"what was \
last seen in the garage\". With picture it also returns the live picture, where the administrator \
allows pictures.",
    needs: None,
    offered: always,
    input: || {
        object(
            json!({
                "monitor_id": {"type": "integer",
                    "description": "The monitor's id, from list_monitors."},
                "picture": {"type": "boolean",
                    "description": "Return the live picture too. Off without it."},
            }),
            &["monitor_id"],
        )
    },
    extra_time: no_extra_time,
    run: get_monitor,
};

pub const DESCRIBE_LIVE_VIEW: Tool = Tool {
    name: "describe_live_view",
    title: "Describe what a camera sees now",
    description: "Have the monitor's own vision model describe in words what the camera sees \
right now. It takes several seconds, so use it only when the user asks about this moment, such as \
\"is there a car in the drive\". For anything earlier use search_events.",
    needs: Some(Feature::Stream),
    offered: |state| state.config.zmnext.enabled && state.source_router.is_some(),
    input: || {
        object(
            json!({
                "monitor_id": {"type": "integer",
                    "description": "The monitor's id, from list_monitors."},
                "question": {"type": "string", "maxLength": 500,
                    "description": "What to look for in the picture. Without it the model \
                                    describes the scene."},
            }),
            &["monitor_id"],
        )
    },
    extra_time: |state| Duration::from_secs(state.config.zmnext.commands.describe_timeout_secs),
    run: describe_live_view,
};

pub const DISK_SPACE: Tool = Tool {
    name: "disk_space",
    title: "Disk space",
    description: "How full each storage area for recordings is, in gigabytes. Use it for \"is the \
disk filling up\" and \"how much room is left for recordings\".",
    needs: Some(Feature::System),
    offered: always,
    input: || object(json!({}), &[]),
    extra_time: no_extra_time,
    run: disk_space,
};

/// `recording` is `None` for a caller who may not see events, and so not
/// whether there is one.
fn monitor_row(
    m: &monitors::Model,
    status: Option<&monitor_status::Model>,
    recording: Option<&[(u32, u64)]>,
    now: Timestamp,
) -> Value {
    let mut row = json!({
        "monitor_id": m.id,
        "name": clean(&m.name, 64),
        "connected": connected(status, now),
        "settings": {
            "capturing": m.capturing,
            "analysing": m.analysing,
            "recording": m.recording,
        },
    });
    if let Some(recording) = recording {
        row["recording_now"] = json!(recording.iter().any(|(id, _)| *id == m.id));
    }
    row
}

/// [`recording`], for a caller who may see events.
async fn recording_to_see(
    ctx: &ToolCtx,
    monitor_ids: Option<&[u32]>,
) -> ToolResult<Option<Vec<(u32, u64)>>> {
    if !ctx.may(Feature::Events) {
        return Ok(None);
    }
    Ok(Some(recording(ctx, monitor_ids).await?))
}

fn list_monitors(ctx: &ToolCtx, args: Value) -> BoxFuture<'_, ToolResult<Output>> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Args {
        name: Option<String>,
        limit: Option<u64>,
    }
    async move {
        let args: Args = parse(args)?;
        let limit = rows(args.limit)?;
        let ids = ctx.scope.visible_ids(Level::View);
        let db = ctx.state.db();
        let name = args.name.as_deref().map(str::trim);
        let (found, total) = repo::monitors(db, ids.as_deref(), name, limit).await?;
        let now = ctx.now.timestamp();
        let recording = recording_to_see(ctx, ids.as_deref()).await?;
        let rows: Vec<Value> = found
            .iter()
            .map(|(m, s)| monitor_row(m, s.as_ref(), recording.as_deref(), now))
            .collect();
        let mut notes = Vec::new();
        if found
            .iter()
            .any(|(m, s)| m.capturing != Capturing::None && !connected(s.as_ref(), now))
        {
            notes.push(
                "A monitor that is set to capture and is not connected has a problem, or its \
                 capture process is not running."
                    .to_string(),
            );
        }
        Ok(output(listed(None, "monitors", rows, total, notes)))
    }
    .boxed()
}

fn get_monitor(ctx: &ToolCtx, args: Value) -> BoxFuture<'_, ToolResult<Output>> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Args {
        monitor_id: u32,
        #[serde(default)]
        picture: bool,
    }
    async move {
        let Args {
            monitor_id: id,
            picture,
        } = parse(args)?;
        monitors_in_question(ctx, Some(id)).await?;
        let db = ctx.state.db();
        let (found, _) = repo::monitors(db, Some(&[id]), None, 1).await?;
        // Deleted, and still in the table for its events.
        let Some((monitor, status)) = found.into_iter().next() else {
            return Err(no_such_monitor(id));
        };
        let now = ctx.now.timestamp();
        let recording = recording_to_see(ctx, Some(&[id])).await?;
        let mut data = monitor_row(&monitor, status.as_ref(), recording.as_deref(), now);
        if let Some(status) = &status {
            data["capture_frames_per_second"] = json!(status.capture_fps.to_string());
            data["status_at"] = json!(local(timestamp_to_utc(status.updated_on)));
        }
        if let Ok(live) =
            crate::service::monitor_status::get_by_monitor_id(&ctx.state, id, &ctx.scope).await
        {
            data["alarm_state"] = json!(live.alarm_state);
        }
        if ctx.may(Feature::Events) {
            let latest = repo::latest_event(db, id).await?;
            let latest = events::event_rows(ctx, latest.as_slice()).await?.pop();
            data["latest_event"] = latest.unwrap_or(Value::Null);
        }
        let mut out = Output::from(data);
        if picture {
            match live_picture(ctx, id).await {
                Ok(jpeg) => out.picture = Some(jpeg),
                Err(ToolError::Told(why)) => out.data["caveats"] = json!([why]),
                Err(e) => return Err(e),
            }
        }
        Ok(out)
    }
    .boxed()
}

/// The monitor's current picture, or in words why there is none.
async fn live_picture(ctx: &ToolCtx, id: u32) -> ToolResult<Vec<u8>> {
    if !pictures_on(&ctx.state) {
        return Err(told(
            "There is no picture: the administrator has not allowed pictures to be sent to \
             assistants (send_pictures).",
        ));
    }
    if !ctx.may(Feature::Stream) {
        return Err(told(
            "There is no picture: your ZoneMinder user needs the Stream view permission for it.",
        ));
    }
    let not_now = || told("There is no picture: the camera has none to show right now.");
    let snapshots = ctx.state.snapshot_service.as_ref().ok_or_else(not_now)?;
    let jpeg = snapshots.get_snapshot(id).await.map_err(|e| {
        tracing::debug!("no live picture of monitor {id} for an assistant: {e}");
        not_now()
    })?;
    let orientation = crate::handlers::events_playback::monitor_orientation(&ctx.state, id).await;
    picture_to_send(crate::service::image_orientation::orient_jpeg(jpeg, orientation).await).await
}

fn describe_live_view(ctx: &ToolCtx, args: Value) -> BoxFuture<'_, ToolResult<Output>> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Args {
        monitor_id: u32,
        question: Option<String>,
    }
    async move {
        let args: Args = parse(args)?;
        let id = args.monitor_id;
        if args.question.as_ref().is_some_and(|q| q.len() > 500) {
            return Err(told("question may be at most 500 characters."));
        }
        monitors_in_question(ctx, Some(id)).await?;
        let said = match ondemand::describe(&ctx.state, id, &ctx.scope, args.question, None).await {
            Err(AppError::NotFoundError(_)) => return Err(no_such_monitor(id)),
            Err(AppError::ConflictError(_)) => {
                return Err(told(format!(
                    "Monitor {id} has no vision model, so it can't describe its picture."
                )))
            }
            // It says what the worker or its model said, with the address of a
            // server in it, or with what the camera saw.
            Err(e @ AppError::ServiceUnavailableError(_)) => {
                tracing::warn!("no description of monitor {id} for an assistant: {e:?}");
                return Err(told(
                    "The vision model gave no answer. Try again later, or look at the picture.",
                ));
            }
            other => other?,
        };
        Ok(Output::from(json!({
            "monitor_id": id,
            "description": clean(&said.text, 2000),
            "model": said.model.as_deref().map(|m| clean(m, 64)),
        })))
    }
    .boxed()
}

/// What `read` finds out about the disks within `limit`, on a thread that may
/// wait. One disk that is gone can keep it for ever, so there is one such
/// thread at most.
async fn from_the_disks<T: Send + 'static>(
    disks: &Arc<Mutex<()>>,
    limit: Duration,
    read: impl FnOnce() -> T + Send + 'static,
) -> ToolResult<T> {
    let disks = disks.clone();
    let answer = async move {
        let held = disks.lock_owned().await;
        tokio::task::spawn_blocking(move || {
            let answer = read();
            drop(held);
            answer
        })
        .await
    };
    match tokio::time::timeout(limit, answer).await {
        Ok(answer) => answer.map_err(|e| ToolError::Failed(e.into())),
        Err(_) => Err(told(
            "A disk doesn't answer, so there are no sizes. It may be a network disk that is gone.",
        )),
    }
}

fn disk_space(ctx: &ToolCtx, args: Value) -> BoxFuture<'_, ToolResult<Output>> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Args {}
    async move {
        let Args {} = parse(args)?;
        let gb = |bytes: u64| (bytes as f64 / 1e8).round() / 10.0;
        let areas = crate::repo::storage::find_all(ctx.state.db()).await?;
        let disks = &ctx.state.assistant_calls.disks;
        let areas = from_the_disks(disks, Duration::from_secs(5), move || {
            let with_size = |a| StorageResponse::from(a).with_filesystem();
            areas.iter().map(with_size).collect::<Vec<_>>()
        })
        .await?;
        let mut notes = Vec::new();
        if areas.iter().any(|a| a.filesystem.is_none()) {
            notes.push(
                "An area without sizes can't be read from this server: its disk is missing, or \
                 it belongs to another server."
                    .to_string(),
            );
        }
        let rows: Vec<Value> = areas
            .iter()
            .take(args::MAX_ROWS as usize)
            .map(|a| {
                let disk = a.filesystem.as_ref();
                json!({
                    "storage_id": a.id,
                    "name": clean(&a.name, 64),
                    "enabled": a.enabled != 0,
                    "total_gb": disk.map(|d| gb(d.total_bytes)),
                    "used_gb": disk.map(|d| gb(d.used_bytes)),
                    "free_gb": disk.map(|d| gb(d.available_bytes)),
                    "used_percent": disk.map(|d| (d.usage_percent * 10.0).round() / 10.0),
                })
            })
            .collect();
        let total = areas.len() as u64;
        Ok(output(listed(None, "storage_areas", rows, total, notes)))
    }
    .boxed()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    /// A disk that never answers holds one thread, however often it is asked,
    /// and none of those that everything else runs on: this test has only one.
    #[tokio::test]
    async fn a_disk_that_is_gone_blocks_nobody() {
        let disks = Arc::default();
        let (hang_up, gone) = mpsc::channel::<()>();
        let (note, asked) = mpsc::channel();
        let ask = |gone: Option<mpsc::Receiver<()>>| {
            let note = note.clone();
            from_the_disks(&disks, Duration::from_millis(100), move || {
                note.send(()).unwrap();
                gone.map(|gone| gone.recv())
            })
        };
        for gone in [Some(gone), None, None] {
            let Err(ToolError::Told(why)) = ask(gone).await else {
                panic!("an answer from a disk that is gone");
            };
            assert!(why.contains("doesn't answer"), "{why}");
        }
        assert_eq!(asked.try_iter().count(), 1);
        drop(hang_up);
        assert!(ask(None).await.is_ok());
    }
}
