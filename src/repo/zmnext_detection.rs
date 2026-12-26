//! DB query layer for the zm-api-owned `zmnext_detection` table: the detector
//! settings a monitor has of its own.

use sea_orm::*;

use crate::entity::zmnext_detection;

/// The monitor's own settings as stored, if it has any.
pub async fn find<C: ConnectionTrait>(db: &C, monitor_id: u32) -> Result<Option<String>, DbErr> {
    Ok(zmnext_detection::Entity::find_by_id(monitor_id)
        .one(db)
        .await?
        .map(|row| row.settings_json))
}

/// Replace the monitor's settings; `None` removes them.
pub async fn save<C: ConnectionTrait>(
    db: &C,
    monitor_id: u32,
    settings_json: Option<String>,
    now: jiff::civil::DateTime,
) -> Result<(), DbErr> {
    use sea_orm::sea_query::OnConflict;
    use zmnext_detection::Column;
    let Some(settings_json) = settings_json else {
        zmnext_detection::Entity::delete_by_id(monitor_id)
            .exec(db)
            .await?;
        return Ok(());
    };
    let row = zmnext_detection::ActiveModel {
        monitor_id: Set(monitor_id),
        settings_json: Set(settings_json),
        updated_at: Set(crate::util::time::db_datetime(now)),
    };
    zmnext_detection::Entity::insert(row)
        .on_conflict(
            OnConflict::column(Column::MonitorId)
                .update_columns([Column::SettingsJson, Column::UpdatedAt])
                .to_owned(),
        )
        .exec_without_returning(db)
        .await?;
    Ok(())
}
