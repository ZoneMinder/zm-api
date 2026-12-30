//! Write the address into stored pipelines that review events on a server of
//! this machine without naming it.
//!
//! An older zm-next sent the pictures and the key to its own default address,
//! whatever `llm_event_review`'s `provider` was. A newer one takes `openai` for the
//! company, so the same pipeline would send them there after an upgrade. This runs
//! once: a pipeline saved later says what it means.

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{ActiveModelTrait, EntityTrait, Set};

use crate::entity::monitor_pipeline;
use crate::service::zmnext::secrets::keep_review_address;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        for row in monitor_pipeline::Entity::find().all(db).await? {
            let Ok(mut graph) = serde_json::from_str(&row.graph_json) else {
                continue;
            };
            if !keep_review_address(&mut graph) {
                continue;
            }
            tracing::info!(
                "monitor {}: its event review stage keeps sending pictures to a server on this \
                 machine. Its address is now in the monitor's pipeline",
                row.monitor_id
            );
            let mut row: monitor_pipeline::ActiveModel = row.into();
            row.graph_json = Set(graph.to_string());
            row.update(db).await?;
        }
        Ok(())
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Ok(())
    }
}
