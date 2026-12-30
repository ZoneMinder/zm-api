//! zm-api-owned `audit_log` table: who did what. Hand-written, not generated
//! from ZoneMinder's schema (see
//! `src/migration/m20261230_000001_create_audit_log.rs`).

use sea_orm::entity::prelude::*;

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "audit_log")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i64,
    /// UTC.
    pub created_at: DateTime,
    /// `user`, `service` or `unknown`.
    pub actor: String,
    pub user_id: Option<u32>,
    /// The user's name at the time, or the service's.
    pub user_name: Option<String>,
    pub credential: Option<String>,
    pub client_ip: Option<String>,
    pub action: String,
    pub object_kind: String,
    pub object_id: Option<String>,
    pub object_name: Option<String>,
    pub result: String,
    pub status: Option<u16>,
    /// A JSON array of `service::audit_log::Change`.
    #[sea_orm(column_type = "Text", nullable)]
    pub changes: Option<String>,
    /// A JSON object.
    #[sea_orm(column_type = "Text", nullable)]
    pub details: Option<String>,
    pub server_id: Option<u32>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
