//! Reads for the assistant's tools. Every number a tool gives is counted here,
//! in SQL, over all the rows it is about.

use jiff::Timestamp;
use sea_orm::sea_query::Expr;
use sea_orm::{
    ColumnTrait, Condition, ConnectionTrait, DatabaseConnection, DbErr, EntityTrait,
    PaginatorTrait, QueryFilter, QueryOrder, QueryResult, QuerySelect, Statement, Value,
};

use crate::entity::{events, monitor_status, monitors, zmnext_face, zmnext_review, zmnext_speed};
use crate::repo::zmnext_results::{select, ResultFilter};
use crate::service::search::mariadb::{has_class, TABLE as SEARCH_INDEX};
use crate::util::utc_to_datetime;

/// The events a question is about: those that began in a time window.
#[derive(Debug, Clone)]
pub struct EventFilter {
    /// The monitors to look at. `None` is all of them, none at all finds nothing.
    pub monitor_ids: Option<Vec<u32>>,
    pub from: Timestamp,
    /// Not in the window itself.
    pub to: Timestamp,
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
        let mut sql = "e.StartDateTime >= ? AND e.StartDateTime < ?".to_string();
        let mut values = vec![
            Value::from(utc_to_datetime(self.from)),
            Value::from(utc_to_datetime(self.to)),
        ];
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
}

const TOTALS: &str = "COUNT(*), CAST(COALESCE(SUM(e.Length), 0) AS DOUBLE), \
                      CAST(COALESCE(SUM(e.EndDateTime IS NULL), 0) AS SIGNED)";

/// Decode [`TOTALS`] from column `at` on. By index: MariaDB does not give the
/// aliases of a select the way MySQL does.
fn totals_at(row: &QueryResult, at: usize) -> Result<EventTotals, DbErr> {
    Ok(EventTotals {
        events: row.try_get_by_index::<i64>(at)? as u64,
        recorded_seconds: row.try_get_by_index(at + 1)?,
        still_recording: row.try_get_by_index::<i64>(at + 2)? as u64,
    })
}

pub async fn event_totals(
    db: &DatabaseConnection,
    filter: &EventFilter,
) -> Result<EventTotals, DbErr> {
    let (clause, values) = filter.sql();
    let sql = format!("SELECT {TOTALS} FROM Events e WHERE {clause}");
    let rows = rows(db, sql, values).await?;
    rows.first()
        .map_or(Ok(EventTotals::default()), |r| totals_at(r, 0))
}

/// What to count events by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
    let sql =
        format!("SELECT {key}, {TOTALS} FROM Events e WHERE {clause} GROUP BY 1 ORDER BY {order}");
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

pub async fn events(
    db: &DatabaseConnection,
    filter: &EventFilter,
    order: EventOrder,
    limit: u64,
) -> Result<Vec<events::Model>, DbErr> {
    let (clause, values) = filter.sql();
    let order = match order {
        EventOrder::Newest => "e.StartDateTime DESC, e.Id DESC",
        EventOrder::HighestScore => "e.MaxScore DESC, e.StartDateTime DESC, e.Id DESC",
    };
    let sql = format!("SELECT e.Id FROM Events e WHERE {clause} ORDER BY {order} LIMIT {limit}");
    let ids = rows(db, sql, values)
        .await?
        .iter()
        .map(|r| r.try_get_by_index::<u64>(0))
        .collect::<Result<Vec<_>, _>>()?;
    events_by_id(db, &ids).await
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

/// The monitors with an event that began after `since` and has not ended.
pub async fn recording_now(
    db: &DatabaseConnection,
    monitor_ids: Option<&[u32]>,
    since: Timestamp,
) -> Result<Vec<u32>, DbErr> {
    let mut query = events::Entity::find()
        .select_only()
        .column(events::Column::MonitorId)
        .distinct()
        .filter(events::Column::EndDateTime.is_null())
        .filter(events::Column::StartDateTime.gte(utc_to_datetime(since)));
    if let Some(ids) = monitor_ids {
        query = query.filter(events::Column::MonitorId.is_in(ids.iter().copied()));
    }
    query.into_tuple().all(db).await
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
    let ids = found.iter().map(|m| m.id).collect::<Vec<_>>();
    let mut status = monitor_status::Entity::find()
        .filter(monitor_status::Column::MonitorId.is_in(ids))
        .all(db)
        .await?;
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
