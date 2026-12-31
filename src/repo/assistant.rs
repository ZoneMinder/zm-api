//! Reads for the assistant's tools. Every number a tool gives is counted here,
//! in SQL, over all the rows it is about.

use jiff::civil::DateTime as Civil;
use jiff::tz::{AmbiguousOffset, TimeZone};
use jiff::{SignedDuration, Timestamp};
use sea_orm::sea_query::Expr;
use sea_orm::{
    ColumnTrait, Condition, ConnectionTrait, DatabaseConnection, DbErr, EntityTrait,
    PaginatorTrait, QueryFilter, QueryOrder, QueryResult, QuerySelect, Statement, Value,
};
use serde::Deserialize;

use crate::entity::{events, monitor_status, monitors, zmnext_face, zmnext_review, zmnext_speed};
use crate::repo::zmnext_results::{select, ResultFilter};
use crate::service::search::mariadb::{has_class, TABLE as SEARCH_INDEX};
use crate::util::time::db_datetime;
use crate::util::utc_to_datetime;

/// How far back an event is looked for that was still running when a time
/// began. Without a bound that reads every event there ever was.
const LONGEST_EVENT: SignedDuration = SignedDuration::from_hours(48);

/// Which events go with a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Take {
    /// Those that began in it. Each event is in one time only, so this is for
    /// counting.
    Began,
    /// Those with any part in it, as the REST API lists them.
    Overlap,
    /// Those that began before it and went on into it.
    RunningAtStart,
}

/// The events a question is about.
#[derive(Debug, Clone)]
pub struct EventFilter {
    /// The monitors to look at. `None` is all of them, none at all finds nothing.
    pub monitor_ids: Option<Vec<u32>>,
    pub from: Timestamp,
    /// Not in the window itself.
    pub to: Timestamp,
    pub take: Take,
    /// The events that are being recorded now. Any other without an end was
    /// left so by a crash, and nobody can tell how long it went on.
    pub recording: Vec<u64>,
    /// An event needs each of these.
    pub objects: Vec<ObjectFilter>,
    /// Words that must all be in the event's name, cause, notes or tags.
    pub words: Vec<String>,
}

/// Events with one of these objects in them.
#[derive(Debug, Clone)]
pub enum ObjectFilter {
    /// By what was detected, from the search index.
    Detected(Vec<String>),
    /// By the event's tags and notes, where there is no index. The labels hold
    /// letters, digits, spaces, `-` and `_` only.
    Written(Vec<String>),
}

impl ObjectFilter {
    /// The condition on `Events e`, and its values.
    fn sql(&self) -> (String, Vec<Value>) {
        match self {
            Self::Detected(classes) => {
                let any = vec![has_class("x.classes"); classes.len()].join(" OR ");
                let values = classes.iter().flat_map(|c| [c.clone(), c.clone()]);
                (
                    format!(
                        "EXISTS (SELECT 1 FROM {SEARCH_INDEX} x \
                         WHERE x.event_id = e.Id AND ({any}))"
                    ),
                    values.map(Value::from).collect(),
                )
            }
            Self::Written(labels) => {
                let places = vec!["?"; labels.len()].join(",");
                let word = format!(
                    "(^|[^[:alnum:]])({})([^[:alnum:]]|$)",
                    labels.join("|").to_lowercase()
                );
                let mut values = vec![Value::from(word)];
                values.extend(labels.iter().map(|l| Value::from(l.clone())));
                (
                    format!(
                        "(LOWER(COALESCE(e.Notes, '')) REGEXP ? OR EXISTS (\
                         SELECT 1 FROM Events_Tags et JOIN Tags t ON t.Id = et.TagId \
                         WHERE et.EventId = e.Id AND t.Name IN ({places})))"
                    ),
                    values,
                )
            }
        }
    }
}

impl EventFilter {
    fn sql(&self) -> (String, Vec<Value>) {
        let zone = TimeZone::system();
        let (from, to) = local_bounds(self.from, self.to, &zone);
        let before = |t: Civil| t.saturating_sub(LONGEST_EVENT);
        let (first, last) = match self.take {
            Take::Began => (from, to),
            Take::Overlap => (before(from), to),
            Take::RunningAtStart => (before(from), from),
        };
        let mut sql = "e.StartDateTime >= ? AND e.StartDateTime < ?".to_string();
        let mut values = vec![
            Value::from(db_datetime(first)),
            Value::from(db_datetime(last)),
        ];
        if self.take != Take::Began {
            sql.push_str(&format!(
                " AND (e.StartDateTime >= ? OR e.EndDateTime >= ? OR {})",
                self.is_recording()
            ));
            values.extend([db_datetime(from), db_datetime(from)].map(Value::from));
        }
        match self.monitor_ids.as_deref() {
            None => {}
            Some([]) => sql.push_str(" AND FALSE"),
            Some(ids) => {
                let places = vec!["?"; ids.len()].join(",");
                sql.push_str(&format!(" AND e.MonitorId IN ({places})"));
                values.extend(ids.iter().map(|id| Value::from(*id)));
            }
        }
        for object in &self.objects {
            let (clause, more) = object.sql();
            sql.push_str(&format!(" AND {clause}"));
            values.extend(more);
        }
        for word in &self.words {
            sql.push_str(
                " AND (e.Name LIKE ? OR e.Cause LIKE ? OR e.Notes LIKE ? OR EXISTS (\
                 SELECT 1 FROM Events_Tags et JOIN Tags t ON t.Id = et.TagId \
                 WHERE et.EventId = e.Id AND t.Name LIKE ?))",
            );
            let pattern = Value::from(format!("%{}%", like_literal(word)));
            values.extend(vec![pattern; 4]);
        }
        (sql, values)
    }
}

/// The local times of a window, as ZoneMinder writes them: without an offset.
/// When the clocks go back an hour of them comes twice, so a window with that
/// moment in it is widened to have both.
fn local_bounds(from: Timestamp, to: Timestamp, zone: &TimeZone) -> (Civil, Civil) {
    let civil = |t: Timestamp| zone.to_datetime(t);
    let (mut first, mut last) = (civil(from), civil(to));
    for change in zone.following(from).take_while(|c| c.timestamp() < to) {
        let at = change.timestamp();
        let just_before = at - SignedDuration::from_secs(1);
        let old = zone.to_offset(just_before).to_datetime(at);
        first = first.min(civil(at));
        last = last.max(old);
    }
    (first, last)
}

/// Whether the clocks went back in this window, or just before or after it.
pub fn clocks_went_back(from: Timestamp, to: Timestamp, zone: &TimeZone) -> bool {
    let twice = |t: Timestamp| {
        let civil = zone.to_datetime(t);
        let offset = zone.to_ambiguous_timestamp(civil).offset();
        matches!(offset, AmbiguousOffset::Fold { .. })
    };
    let back = |c: &jiff::tz::TimeZoneTransition| {
        let just_before = c.timestamp() - SignedDuration::from_secs(1);
        c.offset() < zone.to_offset(just_before)
    };
    let mut changes = zone.following(from).take_while(|c| c.timestamp() < to);
    twice(from) || twice(to) || changes.any(|c| back(&c))
}

/// `text` for a LIKE pattern, where it stands for itself.
fn like_literal(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

async fn rows(
    db: &DatabaseConnection,
    sql: String,
    values: Vec<Value>,
) -> Result<Vec<QueryResult>, DbErr> {
    let statement = Statement::from_sql_and_values(db.get_database_backend(), sql, values);
    db.query_all_raw(statement).await
}

/// What the events of a filter come to.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct EventTotals {
    pub events: u64,
    /// The length of the recordings together. One that is still running has
    /// none yet.
    pub recorded_seconds: f64,
    pub still_recording: u64,
    /// A crash left them open.
    pub end_unknown: u64,
}

impl std::iter::Sum for EventTotals {
    fn sum<I: Iterator<Item = Self>>(all: I) -> Self {
        all.fold(Self::default(), |a, b| Self {
            events: a.events + b.events,
            recorded_seconds: a.recorded_seconds + b.recorded_seconds,
            still_recording: a.still_recording + b.still_recording,
            end_unknown: a.end_unknown + b.end_unknown,
        })
    }
}

impl EventFilter {
    /// Whether `Events e` is being recorded.
    fn is_recording(&self) -> String {
        if self.recording.is_empty() {
            return "FALSE".into();
        }
        let ids: Vec<String> = self.recording.iter().map(u64::to_string).collect();
        format!("(e.EndDateTime IS NULL AND e.Id IN ({}))", ids.join(","))
    }

    /// The columns [`totals_at`] reads.
    fn totals(&self) -> String {
        format!(
            "COUNT(*), CAST(COALESCE(SUM(e.Length), 0) AS DOUBLE), \
             CAST(COALESCE(SUM(e.EndDateTime IS NULL), 0) AS SIGNED), \
             CAST(COALESCE(SUM({}), 0) AS SIGNED)",
            self.is_recording()
        )
    }
}

/// Decode [`EventFilter::totals`] from column `at` on. By index: MariaDB does not give the
/// aliases of a select the way MySQL does.
fn totals_at(row: &QueryResult, at: usize) -> Result<EventTotals, DbErr> {
    let number = |at: usize| row.try_get_by_index::<i64>(at).map(|n| n as u64);
    let still_recording = number(at + 3)?;
    Ok(EventTotals {
        events: number(at)?,
        recorded_seconds: row.try_get_by_index(at + 1)?,
        still_recording,
        end_unknown: number(at + 2)?.saturating_sub(still_recording),
    })
}

pub async fn event_totals(
    db: &DatabaseConnection,
    filter: &EventFilter,
) -> Result<EventTotals, DbErr> {
    let (clause, values) = filter.sql();
    let sql = format!("SELECT {} FROM Events e WHERE {clause}", filter.totals());
    let rows = rows(db, sql, values).await?;
    rows.first()
        .map_or(Ok(EventTotals::default()), |r| totals_at(r, 0))
}

/// What to count events by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GroupBy {
    Monitor,
    Day,
    Hour,
}

/// The totals of each group that has events: per monitor the busiest first,
/// per day or hour in order of time. The key is the monitor's id, or the day
/// or hour in the server's time.
pub async fn event_totals_by(
    db: &DatabaseConnection,
    filter: &EventFilter,
    by: GroupBy,
) -> Result<Vec<(String, EventTotals)>, DbErr> {
    let (key, order) = match by {
        GroupBy::Monitor => ("CAST(e.MonitorId AS CHAR)", "2 DESC, 1"),
        GroupBy::Day => ("DATE_FORMAT(e.StartDateTime, '%Y-%m-%d')", "1"),
        GroupBy::Hour => ("DATE_FORMAT(e.StartDateTime, '%Y-%m-%dT%H:00')", "1"),
    };
    let (clause, values) = filter.sql();
    let sql = format!(
        "SELECT {key}, {} FROM Events e WHERE {clause} GROUP BY 1 ORDER BY {order}",
        filter.totals()
    );
    rows(db, sql, values)
        .await?
        .iter()
        .map(|r| Ok((r.try_get_by_index(0)?, totals_at(r, 1)?)))
        .collect()
}

/// How many of the filter's events have each object, in one read.
pub async fn event_objects(
    db: &DatabaseConnection,
    filter: &EventFilter,
    objects: &[ObjectFilter],
) -> Result<Vec<u64>, DbErr> {
    let mut sums = Vec::new();
    let mut values = Vec::new();
    for object in objects {
        let (clause, more) = object.sql();
        sums.push(format!("CAST(COALESCE(SUM({clause}), 0) AS SIGNED)"));
        values.extend(more);
    }
    let (clause, more) = filter.sql();
    values.extend(more);
    let sql = format!("SELECT {} FROM Events e WHERE {clause}", sums.join(", "));
    let rows = rows(db, sql, values).await?;
    let Some(row) = rows.first() else {
        return Ok(vec![0; objects.len()]);
    };
    (0..objects.len())
        .map(|i| Ok(row.try_get_by_index::<i64>(i)? as u64))
        .collect()
}

/// Which events of a filter to read first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventOrder {
    Newest,
    /// By the highest motion score of a frame.
    HighestScore,
}

/// The numbers of the filter's events, the first `limit` of them.
pub async fn event_ids(
    db: &DatabaseConnection,
    filter: &EventFilter,
    order: EventOrder,
    limit: u64,
) -> Result<Vec<u64>, DbErr> {
    let (clause, values) = filter.sql();
    let order = match order {
        EventOrder::Newest => "e.StartDateTime DESC, e.Id DESC",
        EventOrder::HighestScore => "e.MaxScore DESC, e.StartDateTime DESC, e.Id DESC",
    };
    let sql = format!("SELECT e.Id FROM Events e WHERE {clause} ORDER BY {order} LIMIT {limit}");
    rows(db, sql, values)
        .await?
        .iter()
        .map(|r| r.try_get_by_index::<u64>(0))
        .collect()
}

/// These events, in the order of `ids`. One that is gone is left out.
pub async fn events_by_id(
    db: &DatabaseConnection,
    ids: &[u64],
) -> Result<Vec<events::Model>, DbErr> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut found = events::Entity::find()
        .filter(events::Column::Id.is_in(ids.iter().copied()))
        .all(db)
        .await?;
    found.sort_by_key(|e| ids.iter().position(|id| *id == e.id));
    Ok(found)
}

/// The newest event of a monitor.
pub async fn latest_event(
    db: &DatabaseConnection,
    monitor_id: u32,
) -> Result<Option<events::Model>, DbErr> {
    events::Entity::find()
        .filter(events::Column::MonitorId.eq(monitor_id))
        .filter(events::Column::StartDateTime.is_not_null())
        .order_by_desc(events::Column::StartDateTime)
        .order_by_desc(events::Column::Id)
        .one(db)
        .await
}

/// The newest event of each monitor, with the monitor's number, where it has no
/// end and began after `since`.
pub async fn open_events(
    db: &DatabaseConnection,
    monitor_ids: Option<&[u32]>,
    since: Timestamp,
) -> Result<Vec<(u32, u64)>, DbErr> {
    let newer = "NOT EXISTS (SELECT 1 FROM `Events` n WHERE n.MonitorId = `Events`.`MonitorId` \
                 AND n.StartDateTime > `Events`.`StartDateTime`)";
    let mut query = events::Entity::find()
        .select_only()
        .column(events::Column::MonitorId)
        .column(events::Column::Id)
        .filter(events::Column::EndDateTime.is_null())
        .filter(events::Column::StartDateTime.gte(utc_to_datetime(since)))
        .filter(Expr::cust(newer));
    if let Some(ids) = monitor_ids {
        query = query.filter(events::Column::MonitorId.is_in(ids.iter().copied()));
    }
    query.into_tuple().all(db).await
}

/// The status rows of these monitors.
pub async fn statuses(
    db: &DatabaseConnection,
    monitor_ids: impl IntoIterator<Item = u32>,
) -> Result<Vec<monitor_status::Model>, DbErr> {
    monitor_status::Entity::find()
        .filter(monitor_status::Column::MonitorId.is_in(monitor_ids))
        .all(db)
        .await
}

/// The monitors with `name` in their name, by name, each with its status row.
/// "the front door camera" finds "Front Door" too: people ask that way, and a
/// small model passes it on as it is.
pub async fn monitors(
    db: &DatabaseConnection,
    monitor_ids: Option<&[u32]>,
    name: Option<&str>,
    limit: u64,
) -> Result<(Vec<(monitors::Model, Option<monitor_status::Model>)>, u64), DbErr> {
    let mut query = monitors::Entity::find().filter(monitors::Column::Deleted.eq(0));
    if let Some(ids) = monitor_ids {
        query = query.filter(monitors::Column::Id.is_in(ids.iter().copied()));
    }
    if let Some(name) = name {
        query = query.filter(
            Condition::any()
                .add(monitors::Column::Name.contains(like_literal(name)))
                .add(Expr::cust_with_values(
                    "`Name` <> '' AND LOCATE(`Name`, ?) > 0",
                    [name],
                )),
        );
    }
    let total = query.clone().count(db).await?;
    let found = query
        .order_by_asc(monitors::Column::Name)
        .order_by_asc(monitors::Column::Id)
        .limit(limit)
        .all(db)
        .await?;
    let mut status = statuses(db, found.iter().map(|m| m.id)).await?;
    let with_status = found.into_iter().map(|m| {
        let at = status.iter().position(|s| s.monitor_id == m.id);
        (m, at.map(|at| status.swap_remove(at)))
    });
    Ok((with_status.collect(), total))
}

/// The names of these monitors, those of deleted ones too.
pub async fn monitor_names(
    db: &DatabaseConnection,
    ids: Vec<u32>,
) -> Result<std::collections::HashMap<u32, String>, DbErr> {
    let names = monitors::Entity::find()
        .select_only()
        .column(monitors::Column::Id)
        .column(monitors::Column::Name)
        .filter(monitors::Column::Id.is_in(ids))
        .into_tuple::<(u32, String)>()
        .all(db)
        .await?;
    Ok(names.into_iter().collect())
}

/// How many speeds there are, and the fastest `limit` of them.
pub async fn fastest(
    db: &DatabaseConnection,
    filter: &ResultFilter,
    matching: Condition,
    limit: u64,
) -> Result<(Vec<zmnext_speed::Model>, u64), DbErr> {
    let query = select::<zmnext_speed::Entity>(filter, matching);
    let total = query.clone().count(db).await?;
    let rows = query
        .order_by_desc(zmnext_speed::Column::Kmh)
        .order_by_desc(zmnext_speed::Column::Id)
        .limit(limit)
        .all(db)
        .await?;
    Ok((rows, total))
}

/// How often each person was seen, the one seen most first.
pub async fn sightings_by_name(
    db: &DatabaseConnection,
    filter: &ResultFilter,
    limit: u64,
) -> Result<Vec<(String, i64)>, DbErr> {
    let count = || zmnext_face::Column::Id.count();
    select::<zmnext_face::Entity>(filter, Condition::all())
        .select_only()
        .column(zmnext_face::Column::Name)
        .column_as(count(), "sightings")
        .group_by(zmnext_face::Column::Name)
        .order_by_desc(count())
        .order_by_asc(zmnext_face::Column::Name)
        .limit(limit)
        .into_tuple()
        .all(db)
        .await
}

/// How many reviews have each rating.
pub async fn reviews_by_rating(
    db: &DatabaseConnection,
    filter: &ResultFilter,
) -> Result<Vec<(String, i64)>, DbErr> {
    use zmnext_review::Column;
    select::<zmnext_review::Entity>(filter, Condition::all().add(Column::Rating.is_not_null()))
        .select_only()
        .column(Column::Rating)
        .column_as(Column::Id.count(), "reviews")
        .group_by(Column::Rating)
        .into_tuple()
        .all(db)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filter() -> EventFilter {
        EventFilter {
            monitor_ids: None,
            from: Timestamp::UNIX_EPOCH,
            to: Timestamp::UNIX_EPOCH,
            take: Take::Began,
            recording: Vec::new(),
            objects: Vec::new(),
            words: Vec::new(),
        }
    }

    #[test]
    fn every_value_has_a_place() {
        let labels = vec!["person".to_string(), "hot dog".to_string()];
        for object in [
            ObjectFilter::Detected(labels.clone()),
            ObjectFilter::Written(labels),
        ] {
            let (sql, values) = EventFilter {
                monitor_ids: Some(vec![1, 2, 3]),
                objects: vec![object],
                words: vec!["red".into(), "van".into()],
                ..filter()
            }
            .sql();
            assert_eq!(sql.matches('?').count(), values.len(), "{sql}");
        }
    }

    #[test]
    fn every_way_to_take_events_has_its_values() {
        for take in [Take::Began, Take::Overlap, Take::RunningAtStart] {
            for recording in [vec![], vec![7, 8]] {
                let (sql, values) = EventFilter {
                    take,
                    recording,
                    ..filter()
                }
                .sql();
                assert_eq!(sql.matches('?').count(), values.len(), "{sql}");
            }
        }
    }

    /// In New York the clocks went back at 06:00 UTC on 1 November 2026, from
    /// 02:00 to 01:00.
    #[test]
    fn a_repeated_hour_is_in_the_window_whichever_it_is() {
        let zone = TimeZone::get("America/New_York").unwrap();
        let window = |from: &str, to: &str| {
            let (from, to) = (from.parse().unwrap(), to.parse().unwrap());
            let (first, last) = local_bounds(from, to, &zone);
            let shown = |t: Civil| t.strftime("%d %H:%M").to_string();
            let back = clocks_went_back(from, to, &zone);
            (shown(first), shown(last), back)
        };
        let is = |a: &str, b: &str, back: bool| (a.to_string(), b.to_string(), back);
        // 01:30 to 01:30, an hour later.
        assert_eq!(
            window("2026-11-01T05:30:00Z", "2026-11-01T06:30:00Z"),
            is("01 01:00", "01 02:00", true)
        );
        // After the change, with nothing to tell it from the hour before.
        assert_eq!(
            window("2026-11-01T06:10:00Z", "2026-11-01T06:30:00Z"),
            is("01 01:10", "01 01:30", true)
        );
        // The whole day has both hours in it anyway.
        assert_eq!(
            window("2026-11-01T04:00:00Z", "2026-11-02T05:00:00Z"),
            is("01 00:00", "02 00:00", true)
        );
        assert_eq!(
            window("2026-11-02T05:00:00Z", "2026-11-03T05:00:00Z"),
            is("02 00:00", "03 00:00", false)
        );
        // Forward, on 14 March: no hour is there twice.
        assert_eq!(
            window("2027-03-14T06:30:00Z", "2027-03-14T07:30:00Z"),
            is("14 01:30", "14 03:30", false)
        );
    }

    #[test]
    fn no_monitors_finds_nothing_rather_than_everything() {
        let none = EventFilter {
            monitor_ids: Some(vec![]),
            ..filter()
        };
        assert!(none.sql().0.ends_with("AND FALSE"));
        assert!(!filter().sql().0.contains("MonitorId"));
    }

    #[test]
    fn wildcards_in_a_word_stand_for_themselves() {
        assert_eq!(like_literal(r"50%_a\b"), r"50\%\_a\\b");
    }
}
