//! zm-api-owned `zmnext_vision_provider` table: who describes and reviews events,
//! for the whole installation. Hand-written, not generated from ZoneMinder's
//! schema (see `src/migration/m20261231_000001_create_zmnext_vision.rs`).

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "zmnext_vision_provider")]
pub struct Model {
    /// Always 1.
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: u32,
    pub provider: String,
    pub model: String,
    /// `None`: the provider's own address.
    pub server_url: Option<String>,
    pub allow_data_collection: bool,
    /// Encrypted (see `service::zmnext::secrets`).
    #[sea_orm(column_type = "Text", nullable)]
    pub api_key: Option<String>,
    pub updated_at: DateTime,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
