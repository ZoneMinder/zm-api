//! Give a synopsis manifest room. MySQL and MariaDB keep 64 KB in a `TEXT`, and a
//! clip of a minute with a few cars in it needs twice that.

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // PostgreSQL's `text` has no such limit.
        if manager.get_database_backend() != DatabaseBackend::MySql {
            return Ok(());
        }
        let sql = "ALTER TABLE event_synopsis MODIFY manifest_json MEDIUMTEXT NOT NULL";
        let db = manager.get_connection();
        db.execute_unprepared(sql).await.map(|_| ())
    }

    /// Going back would cut the manifests off.
    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Ok(())
    }
}
