//! zm-api-owned `zmnext_detection` table: the detector settings a monitor has of
//! its own. Hand-written, not generated from ZoneMinder's schema (see
//! `src/migration/m20261227_000001_create_zmnext_detection.rs`).

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "zmnext_detection")]
pub struct Model {
    /// Logical FK to `Monitors.Id`.
    #[sea_orm(primary_key, auto_increment = false)]
    pub monitor_id: u32,
    /// A JSON object of settings (see `service::zmnext::detection`).
    #[sea_orm(column_type = "Text")]
    pub settings_json: String,
    pub updated_at: DateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
