//! zm-api-owned `zmnext_review` table: every description and review a vision model gave.
//! Hand-written, not generated from ZoneMinder's schema (see
//! `src/migration/m20261230_000001_create_zmnext_results.rs`).

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "zmnext_review")]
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
    /// `description` or `review`.
    pub kind: String,
    /// `normal`, `unusual` or `urgent`, if the model gave one.
    pub rating: Option<String>,
    #[sea_orm(column_type = "Text")]
    pub summary: String,
    pub label: String,
    pub mode: String,
    pub model: String,
    pub provider: String,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
