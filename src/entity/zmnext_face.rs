//! zm-api-owned `zmnext_face` table: one row each time an enrolled person was in view.
//! Hand-written, not generated from ZoneMinder's schema (see
//! `src/migration/m20261230_000001_create_zmnext_results.rs`).

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "zmnext_face")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: u64,
    /// Logical FK to `Events.Id`; `None` when no event covers it.
    pub event_id: Option<u64>,
    /// Logical FK to `Monitors.Id`.
    pub monitor_id: u32,
    /// Which of the camera's streams was analysed.
    pub stream_id: u32,
    /// The tracker's number for the object, unique within one worker's run.
    pub track_id: Option<i64>,
    /// UTC.
    pub occurred_at: DateTime,
    /// UTC. `occurred_at` is when they were last seen.
    pub first_seen_at: DateTime,
    pub name: String,
    /// The best match while they were in view.
    pub similarity: f64,
    pub frames: u32,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
