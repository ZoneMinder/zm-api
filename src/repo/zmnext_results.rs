//! DB query layer for what zm-next's analysis stages found: the zm-api-owned
//! `zmnext_plate`, `zmnext_speed`, `zmnext_face` and `zmnext_review` tables.
//!
//! Only zm-api knows these tables, and ZoneMinder deletes events too, so a read
//! leaves out the rows of an event that is gone and [`prune`] deletes them.

use jiff::{SignedDuration, Timestamp};
use sea_orm::sea_query::{Expr, Func, Query, SimpleExpr};
use sea_orm::*;

use crate::dto::PaginationParams;
use crate::entity::{events, monitors, zmnext_face, zmnext_plate, zmnext_review, zmnext_speed};
use crate::util::time::{db_datetime, utc_civil};

/// Rows deleted in one statement, so that a sweep doesn't hold up ingest.
const DELETE_BATCH: u64 = 1000;

/// The columns the four tables share.
pub trait ResultTable: EntityTrait {
    const ID: Self::Column;
    const EVENT_ID: Self::Column;
    const MONITOR_ID: Self::Column;
    const OCCURRED_AT: Self::Column;
}

macro_rules! result_table {
    ($($table:ident),*) => {$(
        impl ResultTable for $table::Entity {
            const ID: Self::Column = $table::Column::Id;
            const EVENT_ID: Self::Column = $table::Column::EventId;
            const MONITOR_ID: Self::Column = $table::Column::MonitorId;
            const OCCURRED_AT: Self::Column = $table::Column::OccurredAt;
        }
    )*};
}
result_table!(zmnext_plate, zmnext_speed, zmnext_face, zmnext_review);

/// What every list can be filtered by.
#[derive(Debug, Clone, Default)]
pub struct ResultFilter {
    /// `None` is every monitor.
    pub monitor_ids: Option<Vec<u32>>,
    pub event_id: Option<u64>,
    pub from: Option<Timestamp>,
    pub to: Option<Timestamp>,
}

/// A UTC `DATETIME` for `t`, to the second as the column keeps it.
pub fn utc_column(t: Timestamp) -> prelude::DateTime {
    let whole = Timestamp::from_second(t.as_second()).unwrap_or(t);
    db_datetime(utc_civil(whole))
}

/// The condition that the row's event still exists.
fn event_exists<E: ResultTable>() -> SimpleExpr {
    Expr::exists(
        Query::select()
            .expr(Expr::val(1))
            .from(events::Entity)
            .and_where(
                Expr::col((events::Entity, events::Column::Id)).equals((E::default(), E::EVENT_ID)),
            )
            .to_owned(),
    )
}

fn select<E: ResultTable>(filter: &ResultFilter, matching: Condition) -> Select<E> {
    let mut query = E::find().filter(matching).filter(
        Condition::any()
            .add(E::EVENT_ID.is_null())
            .add(event_exists::<E>()),
    );
    if let Some(ids) = &filter.monitor_ids {
        query = query.filter(E::MONITOR_ID.is_in(ids.iter().copied()));
    }
    if let Some(id) = filter.event_id {
        query = query.filter(E::EVENT_ID.eq(id));
    }
    if let Some(from) = filter.from {
        query = query.filter(E::OCCURRED_AT.gte(utc_column(from)));
    }
    if let Some(to) = filter.to {
        query = query.filter(E::OCCURRED_AT.lte(utc_column(to)));
    }
    query
}

/// One page, newest first, and how many rows there are in all.
pub async fn find_page<E>(
    db: &DatabaseConnection,
    filter: &ResultFilter,
    matching: Condition,
    page: &PaginationParams,
) -> Result<(Vec<E::Model>, u64), DbErr>
where
    E: ResultTable,
    E::Model: Sync,
{
    let rows = select::<E>(filter, matching)
        .order_by_desc(E::OCCURRED_AT)
        .order_by_desc(E::ID)
        .paginate(db, page.page_size());
    let total = rows.num_items().await?;
    Ok((rows.fetch_page(page.page() - 1).await?, total))
}

/// The first `limit` rows of an event, in the order they happened.
pub async fn find_by_event<E: ResultTable>(
    db: &DatabaseConnection,
    event_id: u64,
    limit: u64,
) -> Result<Vec<E::Model>, DbErr> {
    E::find()
        .filter(E::EVENT_ID.eq(event_id))
        .order_by_asc(E::OCCURRED_AT)
        .order_by_asc(E::ID)
        .limit(limit)
        .all(db)
        .await
}

/// The finished event `at` falls in on this monitor, or that ended no more than
/// `slack` before it. `running` is the one the caller knows is still open, which
/// began after `at`. Any other with no end was left so by a crash, and nobody
/// can tell when it stopped.
pub async fn event_at(
    db: &DatabaseConnection,
    monitor_id: u32,
    at: Timestamp,
    slack: SignedDuration,
    running: Option<u64>,
) -> Result<Option<u64>, DbErr> {
    let column = |t: Timestamp| crate::util::utc_to_datetime(t);
    // The columns keep whole seconds. No event is a day long, and the bound
    // lets the index on the start time answer.
    let mut query = events::Entity::find();
    if let Some(id) = running {
        query = query.filter(events::Column::Id.ne(id));
    }
    let newest: Option<(u64, Option<prelude::DateTime>)> = query
        .select_only()
        .column(events::Column::Id)
        .column(events::Column::EndDateTime)
        .filter(events::Column::MonitorId.eq(monitor_id))
        .filter(events::Column::StartDateTime.lte(column(at + SignedDuration::from_secs(1))))
        .filter(events::Column::StartDateTime.gte(column(at - SignedDuration::from_hours(24))))
        .order_by_desc(events::Column::StartDateTime)
        .order_by_desc(events::Column::Id)
        .into_tuple()
        .one(db)
        .await?;
    Ok(newest
        .filter(|(_, end)| end.is_some_and(|end| crate::util::datetime_to_utc(end) + slack >= at))
        .map(|(id, _)| id))
}

/// Remove the doubtful pass that a certain one replaces: the same vehicle,
/// which the worker first gave the number `visit`.
pub async fn delete_doubtful_visit(
    db: &DatabaseConnection,
    monitor_id: u32,
    stream_id: u32,
    visit: u64,
    since: Timestamp,
) -> Result<(), DbErr> {
    use zmnext_plate::Column;
    zmnext_plate::Entity::delete_many()
        .filter(Column::MonitorId.eq(monitor_id))
        .filter(Column::OccurredAt.gte(utc_column(since)))
        .filter(Column::StreamId.eq(stream_id))
        .filter(Column::Visit.eq(visit))
        .filter(Column::Result.eq("doubtful"))
        .exec(db)
        .await?;
    Ok(())
}

/// Add a frame with this person to the sighting they are in, if there is one:
/// seen no longer ago than `gap`, and in the same event or from just before it
/// began. `false` if there isn't.
pub async fn extend_sighting(
    db: &DatabaseConnection,
    monitor_id: u32,
    event_id: Option<u64>,
    name: &str,
    similarity: f64,
    at: Timestamp,
    gap: SignedDuration,
) -> Result<bool, DbErr> {
    use zmnext_face::Column;
    let greatest = |column: Column, new: SimpleExpr| Func::greatest([Expr::col(column), new]);
    let mut same_event = Condition::any().add(Column::EventId.is_null());
    if let Some(id) = event_id {
        same_event = same_event.add(Column::EventId.eq(id));
    }
    let updated = zmnext_face::Entity::update_many()
        .col_expr(Column::EventId, Expr::val(event_id))
        .col_expr(
            Column::OccurredAt,
            greatest(Column::OccurredAt, Expr::val(utc_column(at))).into(),
        )
        .col_expr(
            Column::Similarity,
            greatest(Column::Similarity, Expr::val(similarity)).into(),
        )
        .col_expr(Column::Frames, Expr::col(Column::Frames).add(1))
        .filter(Column::MonitorId.eq(monitor_id))
        .filter(Column::Name.eq(name))
        .filter(same_event)
        .filter(Column::OccurredAt.gte(utc_column(at - gap)))
        .exec(db)
        .await?;
    Ok(updated.rows_affected > 0)
}

/// The event of the newest review of the track, from no earlier than `since`.
pub async fn event_of_track(
    db: &DatabaseConnection,
    monitor_id: u32,
    stream_id: u32,
    track_id: i64,
    since: Timestamp,
) -> Result<Option<u64>, DbErr> {
    use zmnext_review::Column;
    Ok(zmnext_review::Entity::find()
        .filter(Column::MonitorId.eq(monitor_id))
        .filter(Column::OccurredAt.gte(utc_column(since)))
        .filter(Column::StreamId.eq(stream_id))
        .filter(Column::TrackId.eq(track_id))
        .order_by_desc(Column::OccurredAt)
        .order_by_desc(Column::Id)
        .one(db)
        .await?
        .and_then(|row| row.event_id))
}

/// The newest descriptions and reviews of an event.
pub async fn summaries_newest_first(
    db: &DatabaseConnection,
    event_id: u64,
    limit: u64,
) -> Result<Vec<String>, DbErr> {
    use zmnext_review::Column;
    zmnext_review::Entity::find()
        .select_only()
        .column(Column::Summary)
        .filter(Column::EventId.eq(event_id))
        .order_by_desc(Column::Id)
        .limit(limit)
        .into_tuple()
        .all(db)
        .await
}

/// Remove everything found in an event.
pub async fn delete_by_event<C: ConnectionTrait>(db: &C, event_id: u64) -> Result<(), DbErr> {
    async fn delete<E: ResultTable, C: ConnectionTrait>(db: &C, id: u64) -> Result<(), DbErr> {
        E::delete_many().filter(E::EVENT_ID.eq(id)).exec(db).await?;
        Ok(())
    }
    delete::<zmnext_plate::Entity, C>(db, event_id).await?;
    delete::<zmnext_speed::Entity, C>(db, event_id).await?;
    delete::<zmnext_face::Entity, C>(db, event_id).await?;
    delete::<zmnext_review::Entity, C>(db, event_id).await
}

/// Delete the rows whose event is gone, those with no event whose monitor is
/// gone, those from before `any`, and those with no event from before
/// `eventless`. Returns how many.
pub async fn prune<E>(
    db: &DatabaseConnection,
    any: Option<Timestamp>,
    eventless: Option<Timestamp>,
) -> Result<u64, DbErr>
where
    E: ResultTable,
    E::PrimaryKey: PrimaryKeyTrait<ValueType = u64>,
{
    let monitor_exists = Expr::exists(
        Query::select()
            .expr(Expr::val(1))
            .from(monitors::Entity)
            .and_where(
                Expr::col((monitors::Entity, monitors::Column::Id))
                    .equals((E::default(), E::MONITOR_ID)),
            )
            .and_where(Expr::col((monitors::Entity, monitors::Column::Deleted)).eq(0))
            .to_owned(),
    );
    let mut without_event = Condition::any().add(monitor_exists.not());
    if let Some(before) = eventless {
        without_event = without_event.add(E::OCCURRED_AT.lt(utc_column(before)));
    }
    let mut stale = Condition::any()
        .add(
            Condition::all()
                .add(E::EVENT_ID.is_not_null())
                .add(event_exists::<E>().not()),
        )
        .add(
            Condition::all()
                .add(E::EVENT_ID.is_null())
                .add(without_event),
        );
    if let Some(before) = any {
        stale = stale.add(E::OCCURRED_AT.lt(utc_column(before)));
    }
    let mut total = 0;
    loop {
        let ids: Vec<u64> = E::find()
            .select_only()
            .column(E::ID)
            .filter(stale.clone())
            .limit(DELETE_BATCH)
            .into_tuple()
            .all(db)
            .await?;
        if ids.is_empty() {
            return Ok(total);
        }
        total += E::delete_many()
            .filter(E::ID.is_in(ids))
            .exec(db)
            .await?
            .rows_affected;
    }
}
