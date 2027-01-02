//! DB query layer for the zm-api-owned `zmnext_vision_provider` and
//! `zmnext_vision_monitor` tables: who describes and reviews events, and for
//! which monitors.

use sea_orm::sea_query::OnConflict;
use sea_orm::*;

use crate::entity::{zmnext_vision_monitor as monitor, zmnext_vision_provider as provider};

/// The `id` of the only provider row.
pub const ONLY: u32 = 1;

pub async fn provider<C: ConnectionTrait>(db: &C) -> Result<Option<provider::Model>, DbErr> {
    provider::Entity::find_by_id(ONLY).one(db).await
}

pub async fn save_provider<C: ConnectionTrait>(db: &C, row: provider::Model) -> Result<(), DbErr> {
    use provider::Column;
    provider::Entity::insert(row.into_active_model().reset_all())
        .on_conflict(
            OnConflict::column(Column::Id)
                .update_columns([
                    Column::Provider,
                    Column::Model,
                    Column::ServerUrl,
                    Column::AllowDataCollection,
                    Column::ApiKey,
                    Column::UpdatedAt,
                ])
                .to_owned(),
        )
        .exec_without_returning(db)
        .await?;
    Ok(())
}

pub async fn delete_provider<C: ConnectionTrait>(db: &C) -> Result<(), DbErr> {
    provider::Entity::delete_by_id(ONLY).exec(db).await?;
    Ok(())
}

/// What was switched for the monitor, if anything ever was.
pub async fn of_monitor<C: ConnectionTrait>(
    db: &C,
    monitor_id: u32,
) -> Result<Option<monitor::Model>, DbErr> {
    monitor::Entity::find_by_id(monitor_id).one(db).await
}

pub async fn save_monitor<C: ConnectionTrait>(db: &C, row: monitor::Model) -> Result<(), DbErr> {
    use monitor::Column;
    monitor::Entity::insert(row.into_active_model().reset_all())
        .on_conflict(
            OnConflict::column(Column::MonitorId)
                .update_columns([
                    Column::DescribeEvents,
                    Column::ReviewEvents,
                    Column::UpdatedAt,
                ])
                .to_owned(),
        )
        .exec_without_returning(db)
        .await?;
    Ok(())
}

/// Every monitor that has one of the two on.
pub async fn monitors_using_it<C: ConnectionTrait>(db: &C) -> Result<Vec<u32>, DbErr> {
    use monitor::Column;
    monitor::Entity::find()
        .select_only()
        .column(Column::MonitorId)
        .filter(
            Condition::any()
                .add(Column::DescribeEvents.eq(true))
                .add(Column::ReviewEvents.eq(true)),
        )
        .into_tuple()
        .all(db)
        .await
}

/// Forget what a monitor wants.
pub async fn delete_monitor<C: ConnectionTrait>(db: &C, monitor_id: u32) -> Result<(), DbErr> {
    monitor::Entity::delete_by_id(monitor_id).exec(db).await?;
    Ok(())
}
