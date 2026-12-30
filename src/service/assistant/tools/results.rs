//! Tools about what zm-next's analysis stages found: plates, speeds, people
//! and what a vision model wrote.

use std::collections::HashMap;

use futures::future::BoxFuture;
use futures::FutureExt;
use sea_orm::{ColumnTrait, Condition};
use serde::Deserialize;
use serde_json::{json, Value};

use super::super::args::{clean, local, parse, rows, told, window, Window};
use super::super::{Output, Tool, ToolCtx, ToolResult};
use super::*;
use crate::dto::request::results::{PlateMatch, PlateResult, ReviewKind};
use crate::entity::{zmnext_face, zmnext_plate, zmnext_review, zmnext_speed};
use crate::handlers::results::plate_condition;
use crate::repo::assistant as repo;
use crate::repo::zmnext_results::ResultFilter;
use crate::service::zmnext::results::{normalise_plate, RATINGS};
use crate::util::time::utc_instant;

const MONTH: i64 = 24 * args::MAX_DAYS;

pub const FIND_PLATES: Tool = Tool {
    name: "find_plates",
    title: "Find number plates",
    description: "Number plates the cameras read, newest first: which vehicle passed, where and \
when. Use it for \"when did 1AB2CD last come by\" and \"which plates were here today\". Without \
plate it lists them all.",
    needs: Some(Feature::Events),
    offered: always,
    input: || {
        with_common(
            json!({
                "plate": {"type": "string", "description":
                    "The plate to look for, or a part of it. Case, spaces and dashes don't \
                     matter."},
                "match": {"type": "string", "enum": ["partial", "exact", "similar"], "description":
                    "How to compare it: partial (what you get without this) finds plates that \
                     contain it, similar allows one misread character."},
                "watchlisted": {"type": "boolean", "description":
                    "true for only the plates on the watch list."},
            }),
            "the last 31 days",
            true,
        )
    },
    extra_time: no_extra_time,
    run: find_plates,
};

pub const LIST_SPEEDS: Tool = Tool {
    name: "list_speeds",
    title: "List vehicle speeds",
    description: "Measured speeds of vehicles in km/h, each with its margin of error. Use it for \
\"who was speeding\" and \"how fast was the fastest car\", with order fastest.",
    needs: Some(Feature::Events),
    offered: always,
    input: || {
        with_common(
            json!({
                "min_kmh": {"type": "number", "description": "Only this speed or faster."},
                "over_limit": {"type": "boolean", "description":
                    "true for only the vehicles over the monitor's limit by more than the \
                     margin."},
                "order": {"type": "string", "enum": ["newest", "fastest"], "description":
                    "Which to list first, newest without this."},
            }),
            "the last 31 days",
            true,
        )
    },
    extra_time: no_extra_time,
    run: list_speeds,
};

pub const LIST_FACES: Tool = Tool {
    name: "list_faces",
    title: "List recognised people",
    description: "When people enrolled for face recognition were seen, newest first, and how \
often each was. Use it for \"when did Ada get home\" and \"who was here today\". A person who is \
not enrolled is never in it: for people in general use count_events or search_events with object \
person.",
    needs: Some(Feature::Events),
    offered: always,
    input: || {
        with_common(
            json!({
                "name": {"type": "string", "description":
                    "Only this person, by the whole name they are enrolled under."},
            }),
            "the last 31 days",
            true,
        )
    },
    extra_time: no_extra_time,
    run: list_faces,
};

pub const LIST_REVIEWS: Tool = Tool {
    name: "list_reviews",
    title: "List descriptions and reviews",
    description: "What vision models wrote about events, newest first: what a picture shows, or \
what a person or vehicle did, rated normal, unusual or urgent. Use it with rating for \"was there \
anything suspicious\".",
    needs: Some(Feature::Events),
    offered: always,
    input: || {
        with_common(
            json!({
                "rating": {"type": "array", "items": {"type": "string", "enum": RATINGS},
                    "description": "Only these ratings, such as [\"unusual\", \"urgent\"]."},
                "kind": {"type": "string", "enum": ["description", "review"], "description":
                    "Only descriptions of a picture, or only reviews of what someone did."},
            }),
            "the last 31 days",
            true,
        )
    },
    extra_time: no_extra_time,
    run: list_reviews,
};

/// The results of a time window on these monitors.
pub fn filter(monitor_ids: Option<Vec<u32>>, window: &Window) -> ResultFilter {
    ResultFilter {
        monitor_ids,
        event_id: None,
        from: Some(window.from),
        // The table counts microseconds, and its filter takes the end with it.
        to: Some(window.to - jiff::SignedDuration::from_micros(1)),
    }
}

type Names = HashMap<u32, String>;

/// What every kind of result has.
fn row(
    event_id: Option<u64>,
    monitor_id: u32,
    at: sea_orm::prelude::DateTime,
    names: &Names,
    own: Value,
) -> Value {
    let mut row = json!({
        "at": local(utc_instant(at)),
        "monitor_id": monitor_id,
        "monitor": names.get(&monitor_id),
        "event_id": event_id,
    });
    if let (Value::Object(row), Value::Object(own)) = (&mut row, own) {
        row.extend(own);
    }
    row
}

fn hundredths(n: f64) -> f64 {
    (n * 100.0).round() / 100.0
}

pub fn plate_row(m: &zmnext_plate::Model, names: &Names) -> Value {
    let own = json!({
        "plate": m.plate.as_deref().map(|p| clean(p, 16)),
        "reading": clean(&m.result, 16),
        "confidence": hundredths(m.confidence),
        "vehicle": clean(&m.label, 32),
        "direction": clean(&m.direction, 32),
        "watchlisted": m.watchlisted,
    });
    row(m.event_id, m.monitor_id, m.occurred_at, names, own)
}

pub fn speed_row(m: &zmnext_speed::Model, names: &Names) -> Value {
    let own = json!({
        "kmh": hundredths(m.kmh),
        "margin_kmh": hundredths(m.margin_kmh),
        "limit_kmh": m.limit_kmh,
        "over_limit": m.over_limit,
        "vehicle": clean(&m.label, 32),
        "direction": clean(&m.direction, 32),
    });
    row(m.event_id, m.monitor_id, m.occurred_at, names, own)
}

pub fn face_row(m: &zmnext_face::Model, names: &Names) -> Value {
    let own = json!({
        "name": clean(&m.name, 128),
        "similarity": hundredths(m.similarity),
        "first_seen": local(utc_instant(m.first_seen_at)),
    });
    row(m.event_id, m.monitor_id, m.occurred_at, names, own)
}

pub fn review_row(m: &zmnext_review::Model, names: &Names) -> Value {
    let own = json!({
        "kind": clean(&m.kind, 16),
        "rating": m.rating.as_deref().map(|r| clean(r, 16)),
        "about": clean(&m.label, 32),
        "summary": clean(&m.summary, 600),
    });
    row(m.event_id, m.monitor_id, m.occurred_at, names, own)
}

/// How often each person was seen, the one seen most first. It says so when
/// there are more than `most` of them.
pub async fn people(
    ctx: &ToolCtx,
    filter: &ResultFilter,
    most: usize,
    notes: &mut Vec<String>,
) -> ToolResult<Value> {
    let mut people = repo::sightings_by_name(ctx.state.db(), filter, most as u64 + 1).await?;
    if people.len() > most {
        people.truncate(most);
        notes.push(format!(
            "There are more people than the {most} people counted here, who were seen most."
        ));
    }
    let person = |(name, n): (String, i64)| json!({"name": clean(&name, 128), "sightings": n});
    Ok(people.into_iter().map(person).collect())
}

fn find_plates(ctx: &ToolCtx, args: Value) -> BoxFuture<'_, ToolResult<Output>> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Args {
        plate: Option<String>,
        r#match: Option<PlateMatch>,
        #[serde(default)]
        watchlisted: bool,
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
        use zmnext_plate::Column;
        let mut matching = Condition::all();
        match &args.plate {
            Some(plate) => {
                let plate = normalise_plate(plate);
                if !(1..=16).contains(&plate.len()) {
                    return Err(told("plate must have 1 to 16 letters or digits."));
                }
                let how = args.r#match.unwrap_or(PlateMatch::Partial);
                matching = matching.add(plate_condition(&plate, how));
            }
            // A vehicle whose plate could not be read is no answer here.
            None => matching = matching.add(Column::Plate.is_not_null()),
        }
        // Models send false for "I don't mind", so that doesn't filter.
        if args.watchlisted {
            matching = matching.add(Column::Watchlisted.eq(true));
        }
        let filter = filter(monitors_in_question(ctx, args.monitor_id).await?, &window);
        let (found, total) = page::<zmnext_plate::Entity>(ctx, &filter, matching, limit).await?;
        let names = ctx.names(found.iter().map(|m| m.monitor_id)).await?;
        let rows = found.iter().map(|m| plate_row(m, &names)).collect();
        let mut notes = Vec::new();
        if found
            .iter()
            .any(|m| m.result == PlateResult::Doubtful.as_str())
        {
            notes.push("A doubtful reading may have wrong characters.".into());
        }
        Ok(output(listed(Some(&window), "plates", rows, total, notes)))
    }
    .boxed()
}

fn list_speeds(ctx: &ToolCtx, args: Value) -> BoxFuture<'_, ToolResult<Output>> {
    #[derive(Deserialize, Default, PartialEq)]
    #[serde(rename_all = "snake_case")]
    enum Order {
        #[default]
        Newest,
        Fastest,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Args {
        min_kmh: Option<f64>,
        #[serde(default)]
        over_limit: bool,
        #[serde(default)]
        order: Order,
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
        use zmnext_speed::Column;
        let mut matching = Condition::all();
        if let Some(kmh) = args.min_kmh {
            matching = matching.add(Column::Kmh.gte(kmh));
        }
        if args.over_limit {
            matching = matching.add(Column::OverLimit.eq(true));
        }
        let filter = filter(monitors_in_question(ctx, args.monitor_id).await?, &window);
        let db = ctx.state.db();
        // Goes with every list. A model that forgot order would otherwise take
        // the fastest of the rows it got.
        let (fastest, _) = repo::fastest(db, &filter, matching.clone(), 1).await?;
        let (found, total) = match args.order {
            Order::Newest => page::<zmnext_speed::Entity>(ctx, &filter, matching, limit).await?,
            Order::Fastest => repo::fastest(db, &filter, matching, limit).await?,
        };
        let shown = found.iter().chain(&fastest);
        let names = ctx.names(shown.map(|m| m.monitor_id)).await?;
        let rows = found.iter().map(|m| speed_row(m, &names)).collect();
        let mut out = listed(Some(&window), "speeds", rows, total, vec![]);
        if let Some(fastest) = fastest.first() {
            out.insert("fastest".into(), speed_row(fastest, &names));
        }
        Ok(output(out))
    }
    .boxed()
}

fn list_faces(ctx: &ToolCtx, args: Value) -> BoxFuture<'_, ToolResult<Output>> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Args {
        name: Option<String>,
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
        let mut matching = Condition::all();
        if let Some(name) = &args.name {
            matching = matching.add(zmnext_face::Column::Name.eq(name.trim()));
        }
        let filter = filter(monitors_in_question(ctx, args.monitor_id).await?, &window);
        let (found, total) = page::<zmnext_face::Entity>(ctx, &filter, matching, limit).await?;
        let names = ctx.names(found.iter().map(|m| m.monitor_id)).await?;
        let rows = found.iter().map(|m| face_row(m, &names)).collect();
        let mut notes = Vec::new();
        let by_person = match args.name {
            Some(_) => None,
            None => Some(people(ctx, &filter, args::MAX_ROWS as usize, &mut notes).await?),
        };
        let mut out = listed(Some(&window), "sightings", rows, total, notes);
        if let Some(by_person) = by_person {
            out.insert("by_person".into(), by_person);
        }
        Ok(output(out))
    }
    .boxed()
}

fn list_reviews(ctx: &ToolCtx, args: Value) -> BoxFuture<'_, ToolResult<Output>> {
    #[derive(Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum Rating {
        Normal,
        Unusual,
        Urgent,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Args {
        rating: Option<Vec<Rating>>,
        kind: Option<ReviewKind>,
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
        use zmnext_review::Column;
        let mut matching = Condition::all();
        if let Some(ratings) = args.rating.filter(|r| !r.is_empty()) {
            let ratings = ratings.iter().map(|r| match r {
                Rating::Normal => "normal",
                Rating::Unusual => "unusual",
                Rating::Urgent => "urgent",
            });
            matching = matching.add(Column::Rating.is_in(ratings));
        }
        if let Some(kind) = args.kind {
            matching = matching.add(Column::Kind.eq(kind.as_str()));
        }
        let filter = filter(monitors_in_question(ctx, args.monitor_id).await?, &window);
        let db = ctx.state.db();
        let (found, total) = page::<zmnext_review::Entity>(ctx, &filter, matching, limit).await?;
        let names = ctx.names(found.iter().map(|m| m.monitor_id)).await?;
        let rows = found.iter().map(|m| review_row(m, &names)).collect();
        let by_rating: serde_json::Map<String, Value> = repo::reviews_by_rating(db, &filter)
            .await?
            .into_iter()
            .map(|(rating, n)| (rating, json!(n)))
            .collect();
        let mut out = listed(Some(&window), "reviews", rows, total, vec![]);
        out.insert("by_rating".into(), Value::Object(by_rating));
        Ok(output(out))
    }
    .boxed()
}
