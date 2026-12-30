//! The integration tests, built as one binary.
//!
//! Each file under `tests/` used to be its own test target, and each target
//! links the whole crate: ~80 binaries of ~270 MB. They are modules of this
//! one binary instead. `jemalloc`, `it_sounds` and `it_config_private` stay
//! separate targets (see Cargo.toml) because they depend on process-wide state.
//!
//! Run one file's tests with `cargo test --test integration <file>::`.

mod common;

mod audit_log_coverage;
mod auth_failure;
mod auth_rate_limit;
mod dto_length_caps;
mod handlers_auth_integration;
mod handlers_devices;
mod handlers_devices_integration;
mod handlers_filters;
mod handlers_filters_zones_snapshots_streaming_integration;
mod handlers_meta_integration;
mod handlers_monitors_events_frames_integration;
mod handlers_server;
mod handlers_server_stats_integration;
mod handlers_users_groups_permissions_integration;
mod harness_smoke;
mod it_ai_registry;
mod it_apply_state;
mod it_audit_log;
mod it_auth_hardening;
mod it_cluster;
mod it_cluster_streams;
mod it_cluster_system;
mod it_configs;
mod it_control_presets;
mod it_controls;
mod it_cron_jobs;
mod it_crud_round_trips;
// Runs shell scripts as stand-in daemons.
#[cfg(unix)]
mod it_daemon_control;
mod it_devices;
mod it_discovery_onboard;
mod it_event_data;
mod it_event_delete;
mod it_event_export;
mod it_event_filters;
mod it_event_media;
mod it_event_stream;
mod it_event_summaries;
mod it_events_list_filters;
mod it_events_playback;
mod it_events_tags;
mod it_fallback;
mod it_filters_ast;
mod it_frame_images;
mod it_group_acl;
mod it_group_scope;
mod it_groups_monitors;
mod it_identity;
mod it_live;
mod it_live_streaming;
mod it_live_ws;
mod it_locale;
mod it_logs;
mod it_maintenance;
mod it_manufacturers;
mod it_mcp;
mod it_media_jobs;
mod it_media_links;
mod it_menu_reset;
mod it_models;
mod it_monitor_acl;
mod it_monitor_actions;
mod it_monitor_create_defaults;
mod it_monitor_credentials;
mod it_monitor_linked;
mod it_monitor_presets;
mod it_monitor_status;
mod it_monitor_zones;
mod it_monitors_deleted;
mod it_monitors_permissions;
mod it_montage_layouts;
mod it_network;
mod it_notifications;
mod it_object_types;
mod it_ondemand;
mod it_onvif_event_tags;
mod it_onvif_media;
mod it_passive_daemon_control;
mod it_ptz;
mod it_ptz_bridge;
mod it_ptz_light_audio;
mod it_real_users;
mod it_redactions;
mod it_reports;
mod it_retention;
mod it_roles;
mod it_row_level_writes;
mod it_search;
mod it_servers;
mod it_settings_tables;
mod it_snapshots_events;
mod it_states;
mod it_stats;
mod it_storage;
mod it_synopsis;
mod it_tags;
mod it_triggers_x10;
mod it_user_preferences;
mod it_value_too_long;
mod it_zm_1_39_57_fields;
mod it_zmnext_control;
#[cfg(unix)]
mod it_zmnext_events;
mod it_zmnext_ingest;
mod it_zmnext_monitor;
#[cfg(unix)]
mod it_zmnext_results;
mod it_zmnext_secrets;
#[cfg(unix)]
mod it_zmnext_worker;
mod it_zone_area;
mod it_zone_presets;
mod it_zone_settings;
mod middleware_stack;
mod openapi_hygiene;
mod rate_limit_page_load;
mod rbac;
mod rbac_completeness;
mod response_schema_check;
mod schema_gate;
mod security_auth_regression;
mod token_revocation;
mod web_ui;
