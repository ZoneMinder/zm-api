//! Tools about events: counting them, finding them and looking at one.

use futures::future::BoxFuture;
use futures::FutureExt;
use sea_orm::{ColumnTrait, Condition};
use serde::Deserialize;
use serde_json::{json, Value};

use super::super::args::{bounded, clean, local, parse, rows, told, window, Window};
use super::super::{Output, Tool, ToolCtx, ToolResult};
use super::*;
use crate::dto::PaginationParams;
use crate::entity::{events, zmnext_face, zmnext_plate, zmnext_review, zmnext_speed};
use crate::repo::assistant::{self as repo, EventFilter, EventOrder, GroupBy, ObjectFilter};
use crate::repo::zmnext_results::{find_page, ResultFilter, ResultTable};
use crate::service::search::store::{Filter, Hit};
use crate::service::search::understand;
use crate::util::datetime_to_utc;

const DAY: i64 = 24;
const MONTH: i64 = 24 * args::MAX_DAYS;

/// The objects a recap counts.
const RECAP_OBJECTS: &[&str] = &[
    "person",
    "car",
    "truck",
    "bus",
    "motorcycle",
    "bicycle",
    "dog",
    "cat",
];

pub const RECAP: Tool = Tool {
    name: "recap",
    title: "Sum up a period",
    description: "Sum up a period in one call: the number of events in all, per monitor and per \
object, plates read, people recognised, events a vision model rated unusual or urgent, and the \
events with the most motion. Use it for \"what happened last night\" and \"did anything happen \
while I was away\".",
    needs: Some(Feature::Events),
    offered: always,
    input: || with_common(json!({}), "the last 24 hours", false),
    extra_time: no_extra_time,
    run: recap,
};

pub const COUNT_EVENTS: Tool = Tool {
    name: "count_events",
    title: "Count events",
    description: "Count events exactly, in all and by monitor, day or hour. Use it for every \
\"how many\", \"how often\", \"which camera has the most\" and \"at what time\", never a list. An \
event is one recording: it counts once, however many people or cars are in it.",
    needs: Some(Feature::Events),
    offered: always,
    input: || {
        with_common(
            json!({
                "object": {"type": "string", "description": OBJECT},
                "group_by": {"type": "string", "enum": ["monitor", "day", "hour"],
                    "description": "How to divide the count, by monitor without this. hour is \
                                    for up to 2 days."},
            }),
            "the last 24 hours",
            false,
        )
    },
    extra_time: no_extra_time,
    run: count_events,
};

pub const SEARCH_EVENTS: Tool = Tool {
    name: "search_events",
    title: "Find events",
    description: "Find events, newest first, or best match first when query describes what to \
look for. Use it for \"when was the last delivery\", \"show me the red van\" and \"what did the \
garage camera record today\". To count events use count_events.",
    needs: Some(Feature::Events),
    offered: always,
    input: || {
        with_common(
            json!({
                "query": {"type": "string", "maxLength": 500, "description":
                    "What to look for, in words: \"a person carrying a parcel\". Leave it out to \
                     list all events of the period."},
                "object": {"type": "string", "description": OBJECT},
            }),
            "the last 31 days",
            true,
        )
    },
    extra_time: no_extra_time,
    run: search_events,
};

pub const GET_EVENT: Tool = Tool {
    name: "get_event",
    title: "Look at one event",
    description: "Everything known about one event: when and how long, why it was recorded, its \
tags, and the plates, speeds, recognised people and descriptions found in it. Use it after another \
tool gave the event's id.",
    needs: Some(Feature::Events),
    offered: always,
    input: || {
        object(
            json!({"event_id": {"type": "integer", "description": "The event's id."}}),
            &["event_id"],
        )
    },
    extra_time: no_extra_time,
    run: get_event,
};

pub const GET_EVENT_PICTURE: Tool = Tool {
    name: "get_event_picture",
    title: "See the picture of an event",
    description: "The picture of one event, to look at. Use it when the words of the other tools \
don't answer the question, such as what colour a car was, and for a few events only.",
    needs: Some(Feature::Events),
    offered: pictures_on,
    input: || {
        object(
            json!({"event_id": {"type": "integer", "description": "The event's id."}}),
            &["event_id"],
        )
    },
    extra_time: no_extra_time,
    run: get_event_picture,
};

pub const FIND_SIMILAR: Tool = Tool {
    name: "find_similar",
    title: "Find similar events",
    description: "Events that are like a given one, most alike first. Use it for \"has this \
happened before\" and \"any more like this\", with the id of an event another tool gave.",
    needs: Some(Feature::Events),
    offered: |state| state.search_service.as_ref().is_some_and(|s| s.enabled()),
    input: || {
        let mut schema = with_common(
            json!({"event_id": {"type": "integer",
                "description": "The event to find others like."}}),
            "the last 31 days",
            true,
        );
        schema["required"] = json!(["event_id"]);
        schema
    },
    extra_time: no_extra_time,
    run: find_similar,
};

const OBJECT: &str = "Only events with this in them, one thing: person, car, truck, vehicle, dog, \
cat, animal, or another label the detector gives.";

/// One event in a list.
pub fn event_row(event: &events::Model, monitor: Option<&str>) -> Value {
    let time = |t: Option<_>| t.map(|t| local(datetime_to_utc(t)));
    let mut row = json!({
        "event_id": event.id,
        "monitor_id": event.monitor_id,
        "began": time(event.start_date_time),
        "ended": time(event.end_date_time),
        "seconds": event.length.to_string().parse::<f64>().unwrap_or(0.0),
        "name": clean(&event.name, 64),
        "cause": event.cause.as_deref().map(|t| clean(t, 100)),
        "notes": event.notes.as_deref().map(|t| clean(t, 300)),
    });
    if let Some(monitor) = monitor {
        row["monitor"] = json!(monitor);
    }
    if event.end_date_time.is_none() {
        row["still_recording"] = json!(true);
        row["seconds"] = Value::Null;
    }
    row
}

async fn event_rows(ctx: &ToolCtx, found: &[events::Model]) -> ToolResult<Vec<Value>> {
    let names = ctx.names(found.iter().map(|e| e.monitor_id)).await?;
    Ok(found
        .iter()
        .map(|e| event_row(e, names.get(&e.monitor_id).map(String::as_str)))
        .collect())
}

/// The detector labels of `word`, by the same words event search knows:
/// "vehicle" is a car, truck, bus or motorcycle too.
fn labels(word: &str) -> ToolResult<Vec<String>> {
    let word = word.trim().to_lowercase();
    let simple = |c: char| c.is_ascii_alphanumeric() || matches!(c, ' ' | '-' | '_');
    if word.is_empty() || word.len() > 40 || !word.chars().all(simple) {
        return Err(told(
            "object must be one plain word such as person, car or dog.",
        ));
    }
    let read = understand::read(&word, &Filter::default(), &jiff::Zoned::now());
    Ok(match read.understood {
        Some(mut u) if u.objects.len() == 1 && read.text.is_none() => u.objects.remove(0),
        _ => vec![word],
    })
}

/// Events with one of `labels`, as this server can tell.
fn with_labels(ctx: &ToolCtx, labels: Vec<String>) -> ObjectFilter {
    match ctx.search() {
        Some(_) => ObjectFilter::Detected(labels),
        None => ObjectFilter::Written(labels),
    }
}

/// What a caller must know about a filter or a count by object.
async fn note_objects(
    ctx: &ToolCtx,
    monitor_ids: Option<&[u32]>,
    window: &Window,
    notes: &mut Vec<String>,
) -> ToolResult<()> {
    let Some(search) = ctx.search() else {
        notes.push(
            "Event search is off, so objects are found by the words in each event's notes and \
             tags. Events that nothing was written about are missed."
                .into(),
        );
        return Ok(());
    };
    // An empty list is a user who may see no monitor, not one who sees all.
    if monitor_ids.is_some_and(<[u32]>::is_empty) {
        return Ok(());
    }
    let (from, to) = window.epoch();
    let covered = Filter {
        monitor_ids: monitor_ids.unwrap_or_default().to_vec(),
        from: Some(from),
        to: Some(to),
        ..Default::default()
    };
    if search.incomplete(&covered).await.map_err(search_failed)? {
        notes.push(
            "Some events in this time are not in the search index yet, so numbers by object may \
             be too low."
                .into(),
        );
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecapArgs {
    when: Option<String>,
    after: Option<String>,
    before: Option<String>,
    monitor_id: Option<u32>,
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

fn recap(ctx: &ToolCtx, args: Value) -> BoxFuture<'_, ToolResult<Output>> {
    async move {
        let args: RecapArgs = parse(args)?;
        let window = window(
            args.after.as_deref(),
            args.before.as_deref(),
            args.when.as_deref(),
            DAY,
            &ctx.now,
        )?;
        let monitor_ids = monitors_in_question(ctx, args.monitor_id).await?;
        let db = ctx.state.db();
        let filter = EventFilter {
            monitor_ids: monitor_ids.clone(),
            from: window.from,
            to: window.to,
            objects: Vec::new(),
            words: Vec::new(),
        };
        let totals = repo::event_totals(db, &filter).await?;
        let mut notes = Vec::new();

        let mut groups = groups(ctx, &filter, GroupBy::Monitor).await?;
        note_groups(&mut notes, &mut groups, "monitors");

        let objects: Vec<ObjectFilter> = RECAP_OBJECTS
            .iter()
            .map(|o| with_labels(ctx, vec![o.to_string()]))
            .collect();
        let counts = repo::event_objects(db, &filter, &objects).await?;
        let with_object: serde_json::Map<String, Value> = RECAP_OBJECTS
            .iter()
            .zip(counts)
            .filter(|(_, n)| *n > 0)
            .map(|(o, n)| (o.to_string(), json!(n)))
            .collect();
        note_objects(ctx, monitor_ids.as_deref(), &window, &mut notes).await?;

        let top = repo::events(db, &filter, EventOrder::HighestScore, 5).await?;

        let found = results::filter(monitor_ids, &window);
        let (_, plates) = page::<zmnext_plate::Entity>(
            ctx,
            &found,
            Condition::all().add(zmnext_plate::Column::Plate.is_not_null()),
            1,
        )
        .await?;
        let (_, speeds) = page::<zmnext_speed::Entity>(ctx, &found, Condition::all(), 1).await?;
        let (_, speeding) = page::<zmnext_speed::Entity>(
            ctx,
            &found,
            Condition::all().add(zmnext_speed::Column::OverLimit.eq(true)),
            1,
        )
        .await?;
        let people = repo::sightings_by_name(db, &found, 20).await?;
        let rated =
            Condition::all().add(zmnext_review::Column::Rating.is_in(["unusual", "urgent"]));
        let (reviews, noteworthy) = page::<zmnext_review::Entity>(ctx, &found, rated, 10).await?;
        let names = ctx.names(reviews.iter().map(|r| r.monitor_id)).await?;

        Ok(Output::from(json!({
            "time": window.shown(),
            "total_events": totals.events,
            "still_recording": totals.still_recording,
            "recorded_minutes": minutes(totals.recorded_seconds),
            "by_monitor": groups,
            "events_with_object": with_object,
            "plates_read": plates,
            "vehicles_measured": speeds,
            "vehicles_over_the_limit": speeding,
            "people_recognised": people
                .into_iter()
                .map(|(name, n)| json!({"name": clean(&name, 128), "sightings": n}))
                .collect::<Vec<_>>(),
            "rated_unusual_or_urgent": {
                "total": noteworthy,
                "newest": reviews
                    .iter()
                    .map(|r| results::review_row(r, &names))
                    .collect::<Vec<_>>(),
            },
            "most_motion": event_rows(ctx, &top).await?,
            "caveats": notes,
        })))
    }
    .boxed()
}

fn minutes(seconds: f64) -> f64 {
    (seconds / 6.0).round() / 10.0
}

/// The filter's events per group, each with its key.
async fn groups(ctx: &ToolCtx, filter: &EventFilter, by: GroupBy) -> ToolResult<Vec<Value>> {
    let found = repo::event_totals_by(ctx.state.db(), filter, by).await?;
    let names = match by {
        GroupBy::Monitor => {
            ctx.names(found.iter().filter_map(|(k, _)| k.parse().ok()))
                .await?
        }
        _ => Default::default(),
    };
    Ok(found
        .into_iter()
        .map(|(key, totals)| {
            let mut row = json!({
                "events": totals.events,
                "recorded_minutes": minutes(totals.recorded_seconds),
            });
            match (by, key.parse::<u32>()) {
                (GroupBy::Monitor, Ok(id)) => {
                    row["monitor_id"] = json!(id);
                    row["monitor"] = json!(names.get(&id));
                }
                (GroupBy::Hour, _) => row["hour"] = json!(key),
                _ => row["day"] = json!(key),
            }
            row
        })
        .collect())
}

/// Keep to the most rows a tool returns, and say what was left out.
fn note_groups(notes: &mut Vec<String>, groups: &mut Vec<Value>, what: &str) {
    let (all, most) = (groups.len(), args::MAX_ROWS as usize);
    if all > most {
        groups.truncate(most);
        notes.push(format!(
            "Only the first {most} of {all} {what} are listed. The totals cover them all."
        ));
    }
}

fn count_events(ctx: &ToolCtx, args: Value) -> BoxFuture<'_, ToolResult<Output>> {
    #[derive(Deserialize, Clone, Copy)]
    #[serde(rename_all = "snake_case")]
    enum By {
        Monitor,
        Day,
        Hour,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Args {
        when: Option<String>,
        after: Option<String>,
        before: Option<String>,
        monitor_id: Option<u32>,
        object: Option<String>,
        group_by: Option<By>,
    }
    async move {
        let args: Args = parse(args)?;
        let window = window(
            args.after.as_deref(),
            args.before.as_deref(),
            args.when.as_deref(),
            DAY,
            &ctx.now,
        )?;
        let (from, to) = window.epoch();
        if matches!(args.group_by, Some(By::Hour)) && to - from > 50 * 3600 {
            return Err(told(
                "group_by hour covers at most 2 days. Use day, or ask for a shorter time.",
            ));
        }
        let labels = args.object.as_deref().map(labels).transpose()?;
        let monitor_ids = monitors_in_question(ctx, args.monitor_id).await?;
        let mut notes = Vec::new();
        if labels.is_some() {
            note_objects(ctx, monitor_ids.as_deref(), &window, &mut notes).await?;
        }
        let filter = EventFilter {
            monitor_ids,
            from: window.from,
            to: window.to,
            objects: labels.iter().map(|l| with_labels(ctx, l.clone())).collect(),
            words: Vec::new(),
        };
        let totals = repo::event_totals(ctx.state.db(), &filter).await?;
        let mut data = json!({
            "time": window.shown(),
            "total_events": totals.events,
            "still_recording": totals.still_recording,
            "recorded_minutes": minutes(totals.recorded_seconds),
        });
        if let Some(labels) = labels {
            data["with_any_of"] = json!(labels);
        }
        // Per monitor unasked, or a model that forgot it may make up which
        // monitor a total belongs to.
        let by_monitor = args.monitor_id.is_none().then_some(By::Monitor);
        if let Some(by) = args.group_by.or(by_monitor) {
            let (by, key, what) = match by {
                By::Monitor => (GroupBy::Monitor, "by_monitor", "monitors"),
                By::Day => (GroupBy::Day, "by_day", "days"),
                By::Hour => (GroupBy::Hour, "by_hour", "hours"),
            };
            let mut groups = groups(ctx, &filter, by).await?;
            note_groups(&mut notes, &mut groups, what);
            data[key] = Value::Array(groups);
            notes.push(format!("{what} without events are left out."));
        }
        if !notes.is_empty() {
            data["caveats"] = json!(notes);
        }
        Ok(Output::from(data))
    }
    .boxed()
}

fn search_events(ctx: &ToolCtx, args: Value) -> BoxFuture<'_, ToolResult<Output>> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Args {
        query: Option<String>,
        when: Option<String>,
        after: Option<String>,
        before: Option<String>,
        monitor_id: Option<u32>,
        object: Option<String>,
        limit: Option<u64>,
    }
    async move {
        let args: Args = parse(args)?;
        let limit = rows(args.limit)?;
        if args.query.as_ref().is_some_and(|q| q.len() > 500) {
            return Err(told("query may be at most 500 characters."));
        }
        let asked = window(
            args.after.as_deref(),
            args.before.as_deref(),
            args.when.as_deref(),
            MONTH,
            &ctx.now,
        )?;
        // "cars yesterday" as a query says a time and an object. What the
        // other arguments say goes first.
        let timed = args.when.is_some() || args.after.is_some() || args.before.is_some();
        let known = Filter {
            from: timed.then_some(asked.epoch().0),
            classes: match args.object.as_deref() {
                Some(object) => labels(object)?,
                None => Vec::new(),
            },
            ..Default::default()
        };
        let reading = args
            .query
            .as_deref()
            .map(|q| understand::read(q, &known, &ctx.now));
        let understood = reading.as_ref().and_then(|r| r.understood.as_ref());
        let window = match understood {
            Some(u) if u.from.is_some() || u.to.is_some() => {
                let at = |s: i64| jiff::Timestamp::from_second(s).ok();
                bounded(
                    u.from.and_then(at),
                    u.to.and_then(|s| at(s + 1)),
                    MONTH,
                    &ctx.now,
                )?
            }
            _ => asked,
        };
        let objects = match understood {
            Some(u) if known.classes.is_empty() => u.objects.clone(),
            _ if known.classes.is_empty() => Vec::new(),
            _ => vec![known.classes],
        };
        let text = reading.as_ref().and_then(|r| r.text.clone());
        let monitor_ids = monitors_in_question(ctx, args.monitor_id).await?;

        let mut notes = Vec::new();
        if !objects.is_empty() {
            note_objects(ctx, monitor_ids.as_deref(), &window, &mut notes).await?;
        }
        let mut data = match (text, ctx.search()) {
            // Best match first, from the search index.
            (Some(text), Some(search)) => {
                let (from, to) = window.epoch();
                let hits = match &monitor_ids {
                    Some(ids) if ids.is_empty() => Vec::new(),
                    ids => {
                        let filter = Filter {
                            monitor_ids: ids.clone().unwrap_or_default(),
                            from: Some(from),
                            to: Some(to),
                            classes: Vec::new(),
                            any_of: objects.clone(),
                        };
                        search
                            .search(&text, &filter, limit as usize)
                            .await
                            .map_err(search_failed)?
                    }
                };
                matches(ctx, &window, hits, notes).await?
            }
            // Newest first, straight from the events.
            (text, search) => {
                let words = match &text {
                    Some(text) => {
                        notes.push(
                            "Event search is off, so only events with all the words of the query \
                             in their name, cause, notes or tags are found."
                                .into(),
                        );
                        words(text)
                    }
                    None => Vec::new(),
                };
                debug_assert!(text.is_none() || search.is_none());
                let filter = EventFilter {
                    monitor_ids,
                    from: window.from,
                    to: window.to,
                    objects: objects
                        .iter()
                        .map(|l| with_labels(ctx, l.clone()))
                        .collect(),
                    words,
                };
                let db = ctx.state.db();
                let total = repo::event_totals(db, &filter).await?.events;
                let found = repo::events(db, &filter, EventOrder::Newest, limit).await?;
                let rows = event_rows(ctx, &found).await?;
                listed(Some(&window), "events", rows, total, notes)
            }
        };
        if let Some(u) = understood {
            data.insert("read_from_the_query".into(), json!(clean(&u.summary, 200)));
        }
        if !objects.is_empty() {
            data.insert("with_any_of".into(), json!(objects.concat()));
        }
        Ok(output(data))
    }
    .boxed()
}

/// The words of a query, for a search without an index.
fn words(text: &str) -> Vec<String> {
    let trimmed = |w: &str| w.trim_matches(|c: char| !c.is_alphanumeric()).to_string();
    let mut words: Vec<String> = text.split_whitespace().map(trimmed).collect();
    words.retain(|w| w.chars().count() > 1);
    words.dedup();
    words.truncate(8);
    words
}

fn search_failed(e: crate::service::search::SearchError) -> ToolError {
    ToolError::Failed(AppError::InternalServerError(e.to_string()))
}

/// Events the search index ranked.
async fn matches(
    ctx: &ToolCtx,
    window: &Window,
    hits: Vec<Hit>,
    mut notes: Vec<String>,
) -> ToolResult<serde_json::Map<String, Value>> {
    let ids: Vec<u64> = hits.iter().map(|h| h.event_id).collect();
    let mut found = repo::events_by_id(ctx.state.db(), &ids).await?;
    // The index has its own copy of the monitor's id.
    found.retain(|e| ctx.scope.allows(e.monitor_id, Level::View));
    let mut rows = event_rows(ctx, &found).await?;
    for (row, event) in rows.iter_mut().zip(&found) {
        if let Some(hit) = hits.iter().find(|h| h.event_id == event.id) {
            row["description"] = json!(clean(&hit.snippet, 300));
        }
    }
    notes.push(
        "These are the best matches, best first. Some may not fit, and there may be more, so \
         this is no count."
            .into(),
    );
    let mut out = serde_json::Map::new();
    out.insert("time".into(), window.shown());
    out.insert("returned".into(), json!(rows.len()));
    out.insert("events".into(), Value::Array(rows));
    out.insert("caveats".into(), json!(notes));
    Ok(out)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EventArgs {
    event_id: u64,
}

fn get_event(ctx: &ToolCtx, args: Value) -> BoxFuture<'_, ToolResult<Output>> {
    async move {
        let EventArgs { event_id: id } = parse(args)?;
        let event = visible_event(ctx, id).await?;
        let names = ctx.names([event.monitor_id]).await?;
        let mut data = event_row(&event, names.get(&event.monitor_id).map(String::as_str));
        let tags = crate::repo::events::find_tags_for_events(&ctx.state, &[id]).await?;
        data["tags"] = tags
            .get(&id)
            .map(|tags| tags.iter().map(|t| clean(&t.name, 64)).collect())
            .unwrap_or_else(|| json!([]));
        data["notes"] = json!(event.notes.as_deref().map(|t| clean(t, 2000)));
        data["archived"] = json!(event.archived != 0);
        data["frames"] = json!(event.frames);
        data["alarm_frames"] = json!(event.alarm_frames);
        data["highest_motion_score"] = json!(event.max_score);

        let filter = ResultFilter {
            monitor_ids: None,
            event_id: Some(id),
            from: None,
            to: None,
        };
        let most = args::MAX_ROWS;
        let mut notes = Vec::new();
        let (plates, n) =
            page::<zmnext_plate::Entity>(ctx, &filter, Condition::all(), most).await?;
        note_first(&mut notes, "plates", plates.len(), n);
        data["plates"] = plates
            .iter()
            .map(|m| results::plate_row(m, &names))
            .collect();
        let (speeds, n) =
            page::<zmnext_speed::Entity>(ctx, &filter, Condition::all(), most).await?;
        note_first(&mut notes, "speeds", speeds.len(), n);
        data["speeds"] = speeds
            .iter()
            .map(|m| results::speed_row(m, &names))
            .collect();
        let (faces, n) = page::<zmnext_face::Entity>(ctx, &filter, Condition::all(), most).await?;
        note_first(&mut notes, "people", faces.len(), n);
        data["people"] = faces.iter().map(|m| results::face_row(m, &names)).collect();
        let (reviews, n) =
            page::<zmnext_review::Entity>(ctx, &filter, Condition::all(), most).await?;
        note_first(&mut notes, "reviews", reviews.len(), n);
        data["reviews"] = reviews
            .iter()
            .map(|m| results::review_row(m, &names))
            .collect();
        if !notes.is_empty() {
            data["caveats"] = json!(notes);
        }
        Ok(Output::from(data))
    }
    .boxed()
}

/// Say so when an event has more results than are listed.
fn note_first(notes: &mut Vec<String>, what: &str, shown: usize, total: u64) {
    if total > shown as u64 {
        notes.push(format!(
            "Only the newest {shown} of {total} {what} are listed."
        ));
    }
}

fn get_event_picture(ctx: &ToolCtx, args: Value) -> BoxFuture<'_, ToolResult<Output>> {
    async move {
        let EventArgs { event_id: id } = parse(args)?;
        let event = visible_event(ctx, id).await?;
        let picture =
            crate::handlers::events_playback::event_picture(&ctx.state, id, &ctx.scope).await;
        let jpeg = match picture {
            Err(AppError::NotFoundError(_)) => {
                return Err(told(format!("Event {id} has no picture.")))
            }
            other => other?,
        };
        let names = ctx.names([event.monitor_id]).await?;
        Ok(Output {
            data: event_row(&event, names.get(&event.monitor_id).map(String::as_str)),
            picture: Some(picture_to_send(jpeg).await?),
        })
    }
    .boxed()
}

fn find_similar(ctx: &ToolCtx, args: Value) -> BoxFuture<'_, ToolResult<Output>> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Args {
        event_id: u64,
        when: Option<String>,
        after: Option<String>,
        before: Option<String>,
        monitor_id: Option<u32>,
        limit: Option<u64>,
    }
    async move {
        let args: Args = parse(args)?;
        let limit = rows(args.limit)?;
        let window = window(
            args.after.as_deref(),
            args.before.as_deref(),
            args.when.as_deref(),
            MONTH,
            &ctx.now,
        )?;
        let search = ctx
            .search()
            .ok_or_else(|| told("Event search is switched off on this server."))?;
        visible_event(ctx, args.event_id).await?;
        let (from, to) = window.epoch();
        let filter = Filter {
            monitor_ids: monitors_in_question(ctx, args.monitor_id)
                .await?
                .unwrap_or_default(),
            from: Some(from),
            to: Some(to),
            ..Default::default()
        };
        let hits = search
            .similar(args.event_id, &filter, limit as usize)
            .await
            .map_err(search_failed)?;
        Ok(output(matches(ctx, &window, hits, Vec::new()).await?))
    }
    .boxed()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_object_word_stands_for_what_detectors_report() {
        assert_eq!(labels("People").unwrap(), ["person"]);
        assert_eq!(labels("vehicles").unwrap()[..2], ["vehicle", "car"]);
        // A label only this detector knows.
        assert_eq!(labels("Forklift").unwrap(), ["forklift"]);
        assert_eq!(labels("hot dog").unwrap(), ["hot dog"]);
        assert!(labels("car|.*").is_err());
        assert!(labels("a').(select").is_err());
    }

    #[test]
    fn a_query_without_an_index_is_its_words() {
        assert_eq!(words("red van, (parked)"), ["red", "van", "parked"]);
        assert_eq!(words("a % _"), Vec::<String>::new());
    }
}
