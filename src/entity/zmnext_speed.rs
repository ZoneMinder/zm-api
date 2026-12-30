//! zm-api-owned `zmnext_speed` table: one row per vehicle whose speed was measured.
//! Hand-written, not generated from ZoneMinder's schema (see
//! `src/migration/m20261230_000001_create_zmnext_results.rs`).

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
#[sea_orm(table_name = "zmnext_speed")]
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
    pub kmh: f64,
    /// The speed is right to within this much either way.
    pub margin_kmh: f64,
    pub direction: String,
    pub label: String,
    pub length_m: f64,
    pub distance_m: f64,
    pub frames: u32,
    pub limit_kmh: Option<f64>,
    pub over_limit: Option<bool>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
