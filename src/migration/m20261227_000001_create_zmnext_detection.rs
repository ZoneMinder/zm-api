//! Create the zm-api-owned `zmnext_detection` table.
//!
//! One row per monitor whose detector was given settings of its own, as a JSON
//! object of zm-next's setting names. They go on top of the server's
//! configuration and the monitor's columns, so a monitor keeps following those
//! for everything it doesn't set, which a stored pipeline would not.
//!
//! `monitor_id` is a logical FK to `Monitors.Id` with no hard constraint, like
//! `monitor_pipeline`.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

fn zmnext_detection_table() -> TableCreateStatement {
    Table::create()
        .table(ZmnextDetection::Table)
        .if_not_exists()
        .col(
            ColumnDef::new(ZmnextDetection::MonitorId)
                .unsigned()
                .not_null()
                .primary_key(),
        )
        .col(
            ColumnDef::new(ZmnextDetection::SettingsJson)
                .text()
                .not_null(),
        )
        .col(
            ColumnDef::new(ZmnextDetection::UpdatedAt)
                .date_time()
                .not_null(),
        )
        .to_owned()
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.create_table(zmnext_detection_table()).await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(ZmnextDetection::Table).to_owned())
            .await
    }
}

#[derive(DeriveIden)]
enum ZmnextDetection {
    #[sea_orm(iden = "zmnext_detection")]
    Table,
    #[sea_orm(iden = "monitor_id")]
    MonitorId,
    #[sea_orm(iden = "settings_json")]
    SettingsJson,
    #[sea_orm(iden = "updated_at")]
    UpdatedAt,
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::sea_query::{MysqlQueryBuilder, PostgresQueryBuilder};

    #[test]
    fn table_ddl_has_expected_columns() {
        for sql in [
            zmnext_detection_table().to_string(MysqlQueryBuilder),
            zmnext_detection_table().to_string(PostgresQueryBuilder),
        ] {
            let sql = sql.to_lowercase();
            assert!(sql.contains("zmnext_detection"), "{sql}");
            assert!(
                sql.contains("monitor_id") && sql.contains("primary key"),
                "{sql}"
            );
            assert!(sql.contains("settings_json"), "{sql}");
        }
    }
}
