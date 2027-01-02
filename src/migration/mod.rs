//! Database migrations.
//!
//! As of migration system phase 1 (issue #11) zm-api owns the full ZoneMinder
//! schema: `m00000000_000001_zm_baseline` creates every ZM table for fresh
//! installs. Existing ZoneMinder databases must NOT run the baseline — the
//! upgrade bridge (phase 2) walks the legacy zm_update-*.sql chain to the
//! cutover release and then stamps the baseline as applied.
//!
//! SeaORM supports both MySQL/MariaDB and PostgreSQL - migrations here should
//! use portable SQL or conditional logic for database-specific syntax.

pub use sea_orm_migration::prelude::*;

pub mod legacy_bridge;
mod m00000000_000001_zm_baseline;
mod m20260625_000001_create_event_synopsis;
mod m20260627_000001_create_monitor_pipeline;
mod m20260914_000001_create_zmnext_secret;
mod m20261018_000001_create_media_jobs;
mod m20261205_000001_create_zmnext_monitor;
mod m20261227_000001_create_zmnext_detection;
mod m20261230_000001_create_audit_log;
mod m20261230_000001_create_zmnext_results;
mod m20261230_000002_keep_review_address;
mod m20261230_000003_widen_synopsis_manifest;
mod m20261231_000001_create_zmnext_vision;
mod mysql_compat;
pub mod schema_check;
pub mod stamp;
pub mod upstream;

pub struct Migrator;

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        let mut all: Vec<Box<dyn MigrationTrait>> =
            vec![Box::new(m00000000_000001_zm_baseline::Migration)];
        // Upstream's 1.39 chain, mirrored (see upstream/mod.rs), then
        // zm-api's own tables on top.
        all.extend(upstream::migrations());
        all.push(Box::new(m20260625_000001_create_event_synopsis::Migration));
        all.push(Box::new(
            m20260627_000001_create_monitor_pipeline::Migration,
        ));
        all.push(Box::new(m20260914_000001_create_zmnext_secret::Migration));
        all.push(Box::new(m20261018_000001_create_media_jobs::Migration));
        all.push(Box::new(m20261205_000001_create_zmnext_monitor::Migration));
        all.push(Box::new(
            m20261227_000001_create_zmnext_detection::Migration,
        ));
        all.push(Box::new(m20261230_000001_create_zmnext_results::Migration));
        all.push(Box::new(m20261230_000001_create_audit_log::Migration));
        all.push(Box::new(m20261230_000002_keep_review_address::Migration));
        all.push(Box::new(
            m20261230_000003_widen_synopsis_manifest::Migration,
        ));
        all.push(Box::new(m20261231_000001_create_zmnext_vision::Migration));
        all
    }
}

/// Whether a migration changes ZoneMinder's tables (a mirror of one of its own
/// updates) rather than creating one of zm-api's.
fn is_mirror(name: &str) -> bool {
    name.starts_with("zm_")
}

/// Create zm-api's own tables on a database whose ZoneMinder is older than
/// this build mirrors. `Migrator::up` would run ZoneMinder's later updates
/// too, under a ZoneMinder that doesn't expect them. They stay pending until
/// ZoneMinder has made them itself, when `stamp` records them. Expects the
/// baseline to be stamped.
pub async fn create_own_tables(conn: &sea_orm::DatabaseConnection) -> Result<(), DbErr> {
    let manager = SchemaManager::new(conn);
    for migration in Migrator::migrations() {
        let name = migration.name();
        if name == stamp::BASELINE_VERSION
            || is_mirror(name)
            || stamp::migration_recorded(conn, name).await?
        {
            continue;
        }
        migration.up(&manager).await?;
        stamp::record_applied(conn, &[name.to_string()]).await?;
    }
    Ok(())
}
