//! zm-api-owned `zmnext_plate` table: one row per vehicle that passed a number plate reader.
//! Hand-written, not generated from ZoneMinder's schema (see
//! `src/migration/m20261230_000001_create_zmnext_results.rs`).

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "zmnext_plate")]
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
    /// UTC. `occurred_at` is when it was last seen.
    pub first_seen_at: DateTime,
    /// The worker's number for the vehicle, which starts again with it.
    pub visit: u64,
    /// `None` when unreadable.
    pub plate: Option<String>,
    /// `confident`, `doubtful` or `unreadable`.
    pub result: String,
    pub confidence: f64,
    /// Frames the plate was read in.
    pub views: u32,
    /// Width of the plate in the picture.
    pub plate_px: u32,
    pub direction: String,
    pub label: String,
    pub watchlisted: bool,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
