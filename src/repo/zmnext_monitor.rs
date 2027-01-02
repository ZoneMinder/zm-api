//! DB query layer for the zm-api-owned `zmnext_monitor` table: the per-monitor
//! switch between a zm-next worker and legacy `zmc`.

use sea_orm::*;

use crate::entity::zmnext_monitor;

/// Whether the monitor is switched to zm-next. Not when the table is missing: then
/// zm-api's own migrations haven't run, so nobody can have switched it.
pub async fn is_enabled<C: ConnectionTrait>(db: &C, monitor_id: u32) -> Result<bool, DbErr> {
    match zmnext_monitor::Entity::find_by_id(monitor_id).one(db).await {
        Ok(row) => Ok(row.is_some_and(|r| r.enabled)),
        Err(e) if is_missing_table(&e) => {
            tracing::debug!("monitor {monitor_id}: no zmnext_monitor table: {e}");
            Ok(false)
        }
        Err(e) => Err(e),
    }
}

/// MySQL's and PostgreSQL's codes for a table that isn't there.
fn is_missing_table(e: &DbErr) -> bool {
    let (DbErr::Query(RuntimeErr::SqlxError(e)) | DbErr::Exec(RuntimeErr::SqlxError(e))) = e else {
        return false;
    };
    let code = e.as_database_error().and_then(|e| e.code());
    code.is_some_and(|code| code == "42S02" || code == "42P01")
}

/// Whether any monitor is, or was, switched to zm-next.
pub async fn ever_used<C: ConnectionTrait>(db: &C) -> Result<bool, DbErr> {
    Ok(zmnext_monitor::Entity::find().one(db).await?.is_some())
}

/// Every monitor switched to zm-next.
pub async fn enabled_ids<C: ConnectionTrait>(db: &C) -> Result<Vec<u32>, DbErr> {
    zmnext_monitor::Entity::find()
        .select_only()
        .column(zmnext_monitor::Column::MonitorId)
        .filter(zmnext_monitor::Column::Enabled.eq(true))
        .into_tuple()
        .all(db)
        .await
}

/// Switch the monitor to zm-next (`true`) or back to `zmc` (`false`).
pub async fn set_enabled<C: ConnectionTrait>(
    db: &C,
    monitor_id: u32,
    enabled: bool,
    now: jiff::civil::DateTime,
) -> Result<(), DbErr> {
    let now = crate::util::time::db_datetime(now);
    match zmnext_monitor::Entity::find_by_id(monitor_id)
        .one(db)
        .await?
    {
        Some(row) => {
            let mut active: zmnext_monitor::ActiveModel = row.into();
            active.enabled = Set(enabled);
            active.updated_at = Set(now);
            active.update(db).await?;
        }
        None => {
            zmnext_monitor::ActiveModel {
                monitor_id: Set(monitor_id),
                enabled: Set(enabled),
                updated_at: Set(now),
            }
            .insert(db)
            .await?;
        }
    }
    Ok(())
}

/// Delete what zm-api's own tables have about a monitor that goes for good. Its
/// results go with its events, or with the hourly sweep.
pub async fn forget(db: &DatabaseConnection, monitor_id: u32) -> Result<(), DbErr> {
    use super::{monitor_pipeline, zmnext_detection, zmnext_secret, zmnext_vision};
    let now = crate::util::time::utc_now();
    zmnext_secret::delete_unreferenced(db, monitor_id, &[]).await?;
    monitor_pipeline::delete_by_monitor(db, monitor_id).await?;
    zmnext_detection::save(db, monitor_id, None, now).await?;
    zmnext_vision::delete_monitor(db, monitor_id).await?;
    zmnext_monitor::Entity::delete_by_id(monitor_id)
        .exec(db)
        .await?;
    Ok(())
}
