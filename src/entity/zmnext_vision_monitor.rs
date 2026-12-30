//! zm-api-owned `zmnext_vision_monitor` table: which monitors have their events
//! described and reviewed. Hand-written, not generated from ZoneMinder's schema
//! (see `src/migration/m20261231_000001_create_zmnext_vision.rs`).

use sea_orm::entity::prelude::*;

/// No row: both off.
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "zmnext_vision_monitor")]
pub struct Model {
    /// Logical FK to `Monitors.Id`.
    #[sea_orm(primary_key, auto_increment = false)]
    pub monitor_id: u32,
    pub describe_events: bool,
    pub review_events: bool,
    pub updated_at: DateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
