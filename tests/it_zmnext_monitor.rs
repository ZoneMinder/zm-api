//! The per-monitor zm-next switch in the zm-api-owned `zmnext_monitor` table.
//!
//!   APP_PROFILE=test-db cargo test --test integration it_zmnext_monitor:: -- --include-ignored

use crate::common;

use std::sync::Arc;

use axum::http::StatusCode;
use common::fixtures::{insert_monitor, RowGuard};
use common::harness::{superuser_token, token_with, TestApp};
use common::test_db::{get_test_db, migrate_test_db};
use sea_orm::{DatabaseConnection, EntityTrait};
use serde_json::{json, Value};
use zm_api::entity::zmnext_monitor;
use zm_api::repo;
use zm_api::server::state::AppState;
use zm_api::util::authz::{Level, UserPermissions};

/// A monitor with no row runs on zmc; the switch can be set and cleared, and
/// the status endpoint reports it when `[zmnext].enabled` is on.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn switch_is_off_by_default_and_round_trips() {
    let db = get_test_db().await.expect("test database");
    migrate_test_db(&db).await;
    let mut state = AppState::for_test_with_db(db.clone());
    let mut config = (*state.config).clone();
    config.zmnext.enabled = true;
    state.config = Arc::new(config);
    let app = TestApp::from_state(state);

    let monitor = insert_monitor(&db, "zmnext_switch").await.unwrap();
    let _mon = RowGuard::monitor(monitor.id);
    let now = zm_api::util::time::utc_now();

    assert!(!repo::zmnext_monitor::is_enabled(&db, monitor.id)
        .await
        .unwrap());

    repo::zmnext_monitor::set_enabled(&db, monitor.id, true, now)
        .await
        .unwrap();
    assert!(repo::zmnext_monitor::is_enabled(&db, monitor.id)
        .await
        .unwrap());
    let status = app
        .get(
            &format!("/api/v3/monitors/{}/zmnext", monitor.id),
            &superuser_token(),
        )
        .await;
    assert_eq!(status.status(), StatusCode::OK, "{}", status.text());
    let body: serde_json::Value = status.json();
    assert_eq!(body["use_zmnext"], true);

    repo::zmnext_monitor::set_enabled(&db, monitor.id, false, now)
        .await
        .unwrap();
    assert!(!repo::zmnext_monitor::is_enabled(&db, monitor.id)
        .await
        .unwrap());

    let _ = zmnext_monitor::Entity::delete_by_id(monitor.id)
        .exec(&db)
        .await;
}

async fn switch(db: &DatabaseConnection, monitor: u32, on: bool) {
    repo::zmnext_monitor::set_enabled(db, monitor, on, zm_api::util::time::utc_now())
        .await
        .unwrap();
}

/// The monitor as `GET /monitors` lists it and as `GET /monitors/{id}` shows
/// it, which must agree on the engine.
async fn engine(app: &TestApp, monitor: u32) -> (Value, Value) {
    let one: Value = app
        .get(&format!("/api/v3/monitors/{monitor}"), &superuser_token())
        .await
        .json();
    let list: Value = app
        .get("/api/v3/monitors?page_size=1000", &superuser_token())
        .await
        .json();
    let listed = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == monitor)
        .unwrap_or_else(|| panic!("monitor {monitor} not listed"));
    let fields = |m: &Value| (m["capture_engine"].clone(), m["zmnext_available"].clone());
    assert_eq!(fields(listed), fields(&one));
    fields(&one)
}

/// Where ZoneMinder runs the daemons it runs zmc, whatever the monitor's
/// switch says: the switch stays on after a hand-back.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_switched_monitor_is_zmcs_while_zoneminder_runs_the_daemons() {
    let db = get_test_db().await.expect("test database");
    migrate_test_db(&db).await;
    let app = TestApp::spawn_with(|state| {
        assert!(state.daemon_manager.is_none());
        let mut config = (*state.config).clone();
        config.zmnext.enabled = true;
        state.config = Arc::new(config);
    })
    .await;
    let monitor = insert_monitor(&db, "zmnext_engine").await.unwrap();
    let _mon = RowGuard::monitor(monitor.id);
    switch(&db, monitor.id, true).await;

    assert_eq!(engine(&app, monitor.id).await, (json!("zmc"), json!(false)));

    let _ = zmnext_monitor::Entity::delete_by_id(monitor.id)
        .exec(&db)
        .await;
}

/// This server can't tell what another server has installed, so it doesn't
/// say. The monitor's own switch is in the shared database.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn another_servers_monitor_leaves_out_whether_zm_next_is_available() {
    let db = get_test_db().await.expect("test database");
    migrate_test_db(&db).await;
    let app = common::cluster::server_one(None).await;
    let monitor = common::cluster::monitor_on(&db, "zmnext_peer", common::cluster::THERE).await;
    let _mon = RowGuard::monitor(monitor.id);
    switch(&db, monitor.id, true).await;

    assert_eq!(
        engine(&app, monitor.id).await,
        (json!("zm-next"), Value::Null)
    );

    let _ = zmnext_monitor::Entity::delete_by_id(monitor.id)
        .exec(&db)
        .await;
}

/// With no stored graph, `GET .../pipeline` shows the one zm-next would run.
/// It leaves out the configured model, whose path nobody may save or see.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn the_pipeline_of_a_monitor_with_none_stored_is_the_generated_one() {
    let db = get_test_db().await.expect("test database");
    migrate_test_db(&db).await;
    let app = TestApp::spawn_with(|state| {
        let mut config = (*state.config).clone();
        config.zmnext.pipeline.model_path = "/srv/models/yolo.onnx".into();
        state.config = Arc::new(config);
    })
    .await;
    let monitor = insert_monitor(&db, "zmnext_default").await.unwrap();
    let _mon = RowGuard::monitor(monitor.id);
    let path = format!("/api/v3/monitors/{}/pipeline", monitor.id);

    let resp = app.get(&path, &superuser_token()).await;
    assert_eq!(resp.status(), StatusCode::OK, "{}", resp.text());
    let body: Value = resp.json();
    assert_eq!(body["stored"], false);
    assert!(
        !body["graph"]["plugins"].as_array().unwrap().is_empty(),
        "{body}"
    );
    assert!(!resp.text().contains("/srv/models"), "{body}");

    let viewer = token_with(UserPermissions {
        monitors: Level::View,
        ..Default::default()
    });
    let resp = app.get(&path, &viewer).await;
    assert_eq!(resp.status(), StatusCode::OK, "{}", resp.text());
    assert!(!resp.text().contains("/srv/models"), "{}", resp.text());

    let missing = app
        .get("/api/v3/monitors/4294967295/pipeline", &superuser_token())
        .await;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
}
