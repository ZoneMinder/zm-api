//! Create the zm-api-owned tables behind event descriptions and event review.
//!
//! `zmnext_vision_provider` has one row, `id` 1: who looks at the pictures, for
//! the whole installation. Its `api_key` is encrypted like the secrets of a
//! stored pipeline (`service::zmnext::secrets`). `zmnext_vision_monitor` has a row
//! per monitor that was ever switched. No row means off, so an upgrade switches
//! nothing on.
//!
//! `monitor_id` is a logical FK to `Monitors.Id` with no hard constraint, like
//! `monitor_pipeline`.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

fn provider_table() -> TableCreateStatement {
    use ZmnextVisionProvider as C;
    Table::create()
        .table(C::Table)
        .if_not_exists()
        .col(ColumnDef::new(C::Id).unsigned().not_null().primary_key())
        .col(ColumnDef::new(C::Provider).string_len(32).not_null())
        .col(ColumnDef::new(C::Model).string_len(255).not_null())
        .col(ColumnDef::new(C::ServerUrl).string_len(1024).null())
        .col(ColumnDef::new(C::AllowDataCollection).boolean().not_null())
        .col(ColumnDef::new(C::ApiKey).text().null())
        .col(ColumnDef::new(C::UpdatedAt).date_time().not_null())
        .to_owned()
}

fn monitor_table() -> TableCreateStatement {
    use ZmnextVisionMonitor as C;
    Table::create()
        .table(C::Table)
        .if_not_exists()
        .col(
            ColumnDef::new(C::MonitorId)
                .unsigned()
                .not_null()
                .primary_key(),
        )
        .col(ColumnDef::new(C::DescribeEvents).boolean().not_null())
        .col(ColumnDef::new(C::ReviewEvents).boolean().not_null())
        .col(ColumnDef::new(C::UpdatedAt).date_time().not_null())
        .to_owned()
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.create_table(provider_table()).await?;
        manager.create_table(monitor_table()).await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let drop = |table| Table::drop().table(table).to_owned();
        manager
            .drop_table(drop(ZmnextVisionMonitor::Table.into_table_ref()))
            .await?;
        manager
            .drop_table(drop(ZmnextVisionProvider::Table.into_table_ref()))
            .await
    }
}

#[derive(DeriveIden)]
enum ZmnextVisionProvider {
    #[sea_orm(iden = "zmnext_vision_provider")]
    Table,
    #[sea_orm(iden = "id")]
    Id,
    #[sea_orm(iden = "provider")]
    Provider,
    #[sea_orm(iden = "model")]
    Model,
    #[sea_orm(iden = "server_url")]
    ServerUrl,
    #[sea_orm(iden = "allow_data_collection")]
    AllowDataCollection,
    #[sea_orm(iden = "api_key")]
    ApiKey,
    #[sea_orm(iden = "updated_at")]
    UpdatedAt,
}

#[derive(DeriveIden)]
enum ZmnextVisionMonitor {
    #[sea_orm(iden = "zmnext_vision_monitor")]
    Table,
    #[sea_orm(iden = "monitor_id")]
    MonitorId,
    #[sea_orm(iden = "describe_events")]
    DescribeEvents,
    #[sea_orm(iden = "review_events")]
    ReviewEvents,
    #[sea_orm(iden = "updated_at")]
    UpdatedAt,
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::sea_query::{MysqlQueryBuilder, PostgresQueryBuilder};

    #[test]
    fn table_ddl_has_expected_columns() {
        for (table, columns) in [
            (
                provider_table(),
                &["provider", "server_url", "api_key"] as &[&str],
            ),
            (monitor_table(), &["describe_events", "review_events"]),
        ] {
            for sql in [
                table.to_string(MysqlQueryBuilder),
                table.to_string(PostgresQueryBuilder),
            ] {
                let sql = sql.to_lowercase();
                assert!(sql.contains("primary key"), "{sql}");
                for column in columns {
                    assert!(sql.contains(column), "{sql}");
                }
            }
        }
    }
}
