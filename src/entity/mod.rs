use sea_orm::{DatabaseTransaction, TransactionTrait};
use test_context::AsyncTestContext;
use tracing::info;

use crate::{
    client::database::{DatabaseClient, DatabaseClientExt},
    constant::CONFIG,
    error::ResourceType,
};
pub mod ai_datasets;
pub mod ai_models;
pub mod ai_object_classes;
pub mod app_entity_impl;
pub mod audit_log;
pub mod config;
pub mod control_presets;
pub mod controls;
pub mod cron_jobs;
pub mod devices;
pub mod encoder_templates;
pub mod event_data;
pub mod event_summaries;
pub mod event_synopsis;
pub mod events;
pub mod events_archived;
pub mod events_day;
pub mod events_hour;
pub mod events_month;
pub mod events_tags;
pub mod events_week;
pub mod filters;
pub mod frames;
pub mod groups;
pub mod groups_monitors;
pub mod groups_permissions;
pub mod logs;
pub mod manufacturers;
pub mod media_jobs;
pub mod menu_items;
pub mod models;
pub mod monitor_actions;
pub mod monitor_pipeline;
pub mod monitor_presets;
pub mod monitor_status;
pub mod monitors;
pub mod monitors_permissions;
pub mod montage_layouts;
pub mod notifications;
pub mod object_types;
pub mod prelude;
pub mod reports;
pub mod role_groups_permissions;
pub mod role_monitors_permissions;
pub mod sea_orm_active_enums;
pub mod server_stats;
pub mod servers;
pub mod sessions;
pub mod snapshots;
pub mod snapshots_events;
pub mod states;
pub mod stats;
pub mod storage;
pub mod tags;
pub mod triggers_x10;
pub mod user_preferences;
pub mod user_roles;
pub mod users;
pub mod zmnext_detection;
pub mod zmnext_face;
pub mod zmnext_monitor;
pub mod zmnext_plate;
pub mod zmnext_review;
pub mod zmnext_secret;
pub mod zmnext_speed;
pub mod zmnext_vision_monitor;
pub mod zmnext_vision_provider;
pub mod zone_presets;
pub mod zones;

pub trait AppEntity {
    const RESOURCE: ResourceType;
}

pub struct TransactionTestContext {
    pub tx: DatabaseTransaction,
}

impl AsyncTestContext for TransactionTestContext {
    async fn setup() -> Self {
        info!("Setup database for the test.");
        let db = DatabaseClient::build_from_config(&CONFIG).await.unwrap();
        Self {
            tx: db.begin().await.unwrap(),
        }
    }

    async fn teardown(self) {
        self.tx.rollback().await.unwrap();
    }
}

impl std::ops::Deref for TransactionTestContext {
    type Target = DatabaseTransaction;

    fn deref(&self) -> &Self::Target {
        &self.tx
    }
}
