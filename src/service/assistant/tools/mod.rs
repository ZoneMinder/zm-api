//! The tools, and what more than one of them needs.

mod events;
mod monitors;
mod results;

use std::time::Duration;

use jiff::{SignedDuration, Timestamp};
use sea_orm::Condition;
use serde_json::{json, Map, Value};

use super::args::{self, told, Window};
use super::{Output, Tool, ToolCtx, ToolError, ToolResult};
use crate::dto::PaginationParams;
use crate::entity::monitor_status;
use crate::entity::sea_orm_active_enums::Status;
use crate::error::AppError;
use crate::handlers::results::visible_monitors;
use crate::repo::zmnext_results::{find_page, ResultFilter, ResultTable};
use crate::server::state::AppState;
use crate::util::authz::{Feature, Level};
use crate::util::timestamp_to_utc;

/// Every tool there is. The assistant sees them in this order.
pub const TOOLS: &[Tool] = &[
    monitors::LIST_MONITORS,
    monitors::GET_MONITOR,
    monitors::DESCRIBE_LIVE_VIEW,
    events::RECAP,
    events::COUNT_EVENTS,
    events::SEARCH_EVENTS,
    events::GET_EVENT,
    events::GET_EVENT_PICTURE,
    events::FIND_SIMILAR,
    results::FIND_PLATES,
    results::LIST_SPEEDS,
    results::LIST_FACES,
    results::LIST_REVIEWS,
    monitors::DISK_SPACE,
];

fn always(_: &AppState) -> bool {
    true
}

fn no_extra_time(_: &AppState) -> Duration {
    Duration::ZERO
}

/// What a picture needs besides the caller's permission.
fn pictures_on(state: &AppState) -> bool {
    state.config.mcp.send_pictures
}

/// Arguments of an object with these properties.
fn object(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

/// `own` with the properties of a time window, a monitor and a limit.
fn with_common(own: Value, default_time: &str, limit: bool) -> Value {
    let mut all = Map::new();
    if let Value::Object(own) = own {
        all.extend(own);
    }
    all.insert(
        "when".into(),
        json!({"type": "string", "description": format!(
            "The time in words, such as \"yesterday\", \"last night\", \"since monday\", \"last 3 \
             hours\" or \"on 24 december\". Prefer this to working out dates. Without any time it \
             is {default_time}."
        )}),
    );
    all.insert(
        "after".into(),
        json!({"type": "string", "description":
            "Instead of when: from this time on. A date (2026-12-30) or a time \
             (2026-12-30T18:00:00) in the server's time zone."}),
    );
    all.insert(
        "before".into(),
        json!({"type": "string", "description":
            "Instead of when: up to this time. A date means the end of that day. One call covers \
             at most 31 days."}),
    );
    all.insert(
        "monitor_id".into(),
        json!({"type": "integer", "description":
            "Only this monitor (camera). list_monitors gives the ids."}),
    );
    if limit {
        all.insert("limit".into(), limit_property());
    }
    object(Value::Object(all), &[])
}

fn limit_property() -> Value {
    json!({"type": "integer", "minimum": 1, "maximum": args::MAX_ROWS,
           "description": "How many rows to return, 20 without it."})
}

fn no_such_monitor(id: u32) -> ToolError {
    told(format!(
        "There is no monitor {id}. list_monitors gives the ids."
    ))
}

fn no_such_event(id: u64) -> ToolError {
    told(format!("There is no event {id}."))
}

/// The monitors a question is about: `asked`, or all the caller may view. A
/// hidden monitor is refused in the same words as a missing one, after the
/// same query, so that neither the answer nor its timing tells them apart.
async fn monitors_in_question(ctx: &ToolCtx, asked: Option<u32>) -> ToolResult<Option<Vec<u32>>> {
    if let Some(id) = asked {
        let row = crate::repo::monitors::find_by_id(ctx.state.db(), id).await?;
        if row.is_none() || !ctx.scope.allows(id, Level::View) {
            return Err(no_such_monitor(id));
        }
    }
    Ok(visible_monitors(&ctx.scope, asked))
}

/// The event `id`, if the caller may see its monitor.
async fn visible_event(ctx: &ToolCtx, id: u64) -> ToolResult<crate::entity::events::Model> {
    match crate::handlers::events_playback::get_event_entity(&ctx.state, id, &ctx.scope).await {
        Err(AppError::NotFoundError(_)) => Err(no_such_event(id)),
        other => Ok(other?),
    }
}

/// A capture process writes its status every few seconds. One this old is of a
/// process that is gone.
const STATUS_IS_CURRENT: SignedDuration = SignedDuration::from_secs(60);

/// Whether the monitor's capture process is there and has a picture.
fn connected(status: Option<&monitor_status::Model>, now: Timestamp) -> bool {
    status.is_some_and(|s| {
        s.status == Status::Connected
            && now.duration_since(timestamp_to_utc(s.updated_on)).abs() < STATUS_IS_CURRENT
    })
}

/// No event goes on for this long.
const STILL_RECORDING: SignedDuration = SignedDuration::from_hours(24);

/// The events these monitors are recording now, each with its monitor's id.
///
/// The one rule for all tools: the newest event of a monitor, if it has no end,
/// is not old, and the monitor's capture process is there. A crash leaves
/// events without an end too, and those stay like that.
async fn recording(ctx: &ToolCtx, monitor_ids: Option<&[u32]>) -> ToolResult<Vec<(u32, u64)>> {
    let (db, now) = (ctx.state.db(), ctx.now.timestamp());
    let mut open =
        crate::repo::assistant::open_events(db, monitor_ids, now - STILL_RECORDING).await?;
    let there: Vec<u32> = crate::repo::assistant::statuses(db, open.iter().map(|(m, _)| *m))
        .await?
        .iter()
        .filter(|s| connected(Some(s), now))
        .map(|s| s.monitor_id)
        .collect();
    open.retain(|(monitor, _)| there.contains(monitor));
    Ok(open)
}

/// The number of `E` rows of `filter`, and the newest `limit` of them.
async fn page<E>(
    ctx: &ToolCtx,
    filter: &ResultFilter,
    matching: Condition,
    limit: u64,
) -> ToolResult<(Vec<E::Model>, u64)>
where
    E: ResultTable,
    E::Model: Sync,
{
    let first = PaginationParams {
        page: Some(1),
        page_size: Some(limit),
    };
    Ok(find_page::<E>(ctx.state.db(), filter, matching, &first).await?)
}

/// What to say when `total` rows were found and only `shown` are in the result.
fn cut_off(what: &str, shown: usize, total: u64) -> Option<String> {
    (total > shown as u64).then(|| format!("Only {shown} of {total} {what} are listed."))
}

/// A list as every tool gives it.
fn listed(
    window: Option<&Window>,
    what: &'static str,
    rows: Vec<Value>,
    total: u64,
    mut notes: Vec<String>,
) -> Map<String, Value> {
    if let Some(cut_off) = cut_off(what, rows.len(), total) {
        notes.push(format!(
            "{cut_off} total counts them all. For the others raise limit (at most {}), or ask \
             for a shorter time or one monitor.",
            args::MAX_ROWS
        ));
    }
    let mut out = Map::new();
    if let Some(window) = window {
        out.insert("time".into(), window.shown());
    }
    out.insert("total".into(), json!(total));
    out.insert("returned".into(), json!(rows.len()));
    out.insert(what.into(), Value::Array(rows));
    if !notes.is_empty() {
        out.insert("caveats".into(), json!(notes));
    }
    out
}

fn output(data: Map<String, Value>) -> Output {
    Output::from(Value::Object(data))
}

/// The most pixels a picture is wide or high. Models scale down larger ones,
/// and a camera's 4K frame would be megabytes in the conversation.
const PICTURE_SIDE: u32 = 1024;

/// `jpeg` no larger than an assistant can use, and without the metadata a
/// camera put in it.
async fn picture_to_send(jpeg: Vec<u8>) -> ToolResult<Vec<u8>> {
    let shrunk = tokio::task::spawn_blocking(move || {
        let picture = image::load_from_memory(&jpeg)?;
        let picture = if picture.width().max(picture.height()) > PICTURE_SIDE {
            picture.resize(
                PICTURE_SIDE,
                PICTURE_SIDE,
                image::imageops::FilterType::Triangle,
            )
        } else {
            picture
        };
        let mut out = std::io::Cursor::new(Vec::new());
        picture
            .into_rgb8()
            .write_to(&mut out, image::ImageFormat::Jpeg)?;
        Ok::<_, image::ImageError>(out.into_inner())
    })
    .await;
    match shrunk {
        Ok(Ok(jpeg)) => Ok(jpeg),
        Ok(Err(e)) => Err(ToolError::Failed(AppError::InternalServerError(
            e.to_string(),
        ))),
        Err(e) => Err(ToolError::Failed(e.into())),
    }
}
