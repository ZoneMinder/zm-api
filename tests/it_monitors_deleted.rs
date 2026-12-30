//! Integration tests for soft-deleted monitors on `GET /monitors` (GH #137).
//!
//! ZoneMinder's web UI deletes a monitor by setting `Deleted = 1` and leaving
//! the row until its events are gone. The list hides those rows unless asked.
//!
//! Requires the test database — run with:
//!   APP_PROFILE=test-db cargo test --test it_monitors_deleted -- --include-ignored

use crate::common;

use axum::http::StatusCode;
use common::assertions::assert_status;
use common::fixtures::{insert_monitor, RowGuard};
use common::harness::{superuser_token, TestApp};
use common::test_db::migrate_test_db;
use sea_orm::{ActiveModelTrait, IntoActiveModel, Set};
use zm_api::dto::response::{MonitorResponse, PaginatedMonitorsResponse};

#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn list_hides_soft_deleted_monitors_unless_asked() {
    let app = TestApp::spawn().await;
    let token = superuser_token();

    let live = insert_monitor(&app.db, "DelLive").await.expect("monitor");
    let _live = RowGuard::monitor(live.id);
    let gone = insert_monitor(&app.db, "DelGone").await.expect("monitor");
    let _gone = RowGuard::monitor(gone.id);
    let mut am = gone.clone().into_active_model();
    am.deleted = Set(1);
    am.update(&app.db).await.expect("soft-delete monitor");

    let list = |qs: &'static str| {
        let app = &app;
        let token = &token;
        async move {
            let resp = app
                .get(&format!("/api/v3/monitors?page_size=1000{qs}"), token)
                .await;
            assert_status(&resp, StatusCode::OK);
            resp.json::<PaginatedMonitorsResponse>().items
        }
    };

    let default = list("").await;
    assert!(default.iter().any(|m| m.id == live.id));
    assert!(
        default.iter().all(|m| m.id != gone.id),
        "a soft-deleted monitor must not appear by default"
    );

    let explicit_off = list("&include_deleted=false").await;
    assert!(explicit_off.iter().all(|m| m.id != gone.id));

    let all = list("&include_deleted=true").await;
    assert!(all.iter().any(|m| m.id == live.id));
    let found = all
        .iter()
        .find(|m| m.id == gone.id)
        .expect("include_deleted=true lists the soft-deleted monitor");
    assert!(found.deleted);
}

/// A deleted monitor's page must still load while its events exist.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn get_by_id_still_returns_a_soft_deleted_monitor() {
    let app = TestApp::spawn().await;
    let token = superuser_token();

    let gone = insert_monitor(&app.db, "DelGet").await.expect("monitor");
    let _gone = RowGuard::monitor(gone.id);
    let mut am = gone.clone().into_active_model();
    am.deleted = Set(1);
    am.update(&app.db).await.expect("soft-delete monitor");

    let resp = app
        .get(&format!("/api/v3/monitors/{}", gone.id), &token)
        .await;
    assert_status(&resp, StatusCode::OK);
    let body: MonitorResponse = resp.json();
    assert!(body.deleted);
}

/// #318: `DELETE` marks the monitor deleted, as ZoneMinder's
/// `Monitor::delete()` does. The row stays and `PATCH` restores it.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn delete_marks_the_monitor_deleted_and_patch_restores_it() {
    let app = TestApp::spawn().await;
    let token = superuser_token();

    let m = insert_monitor(&app.db, "DelSoft").await.expect("monitor");
    let _m = RowGuard::monitor(m.id);
    let path = format!("/api/v3/monitors/{}", m.id);

    let resp = app.delete(&path, &token).await;
    assert_status(&resp, StatusCode::OK);

    let resp = app.get(&path, &token).await;
    assert_status(&resp, StatusCode::OK);
    assert!(resp.json::<MonitorResponse>().deleted);

    // Deleting it again changes nothing.
    let resp = app.delete(&path, &token).await;
    assert_status(&resp, StatusCode::OK);

    let resp = app
        .patch_json(&path, &token, &serde_json::json!({ "deleted": false }))
        .await;
    assert_status(&resp, StatusCode::OK);
    assert!(!resp.json::<MonitorResponse>().deleted);
}

/// A purge removes the monitor and its events, and only after the monitor
/// has been marked deleted.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn purge_needs_a_deleted_monitor_and_removes_it_with_its_events() {
    use sea_orm::EntityTrait;
    use zm_api::entity::events;

    let app = TestApp::spawn().await;
    // The settings are in zm-api's own tables.
    migrate_test_db(&app.db).await;
    let token = superuser_token();

    let m = insert_monitor(&app.db, "DelPurge").await.expect("monitor");
    let _m = RowGuard::monitor(m.id);
    let event = events::ActiveModel {
        monitor_id: Set(m.id),
        state_id: Set(1),
        name: Set("DelPurgeEvent".into()),
        start_date_time: Set(Some(zm_api::util::time::db_utc_now())),
        ..Default::default()
    }
    .insert(&app.db)
    .await
    .expect("event");
    let event_id = event.id;
    let _e = RowGuard::new(format!("Events#{event_id}"), move |db| async move {
        let _ = events::Entity::delete_by_id(event_id).exec(&db).await;
    });
    set_everything(&app.db, m.id).await;
    let settings = settings_of(&app.db, m.id).await;
    assert!(settings.iter().all(|(_, there)| *there), "{settings:?}");
    let path = format!("/api/v3/monitors/{}", m.id);
    let purge = format!("{path}?purge=true");

    // A live monitor can't be purged, and nothing is touched.
    let resp = app.delete(&purge, &token).await;
    assert_status(&resp, StatusCode::CONFLICT);
    let resp = app.get(&path, &token).await;
    assert_status(&resp, StatusCode::OK);
    assert!(!resp.json::<MonitorResponse>().deleted);

    let resp = app.delete(&path, &token).await;
    assert_status(&resp, StatusCode::OK);
    let kept = settings_of(&app.db, m.id).await;
    assert!(kept.iter().all(|(_, there)| *there), "{kept:?}");
    let resp = app.delete(&purge, &token).await;
    assert_status(&resp, StatusCode::ACCEPTED);

    // The purge runs in the background.
    let mut gone = false;
    for _ in 0..100 {
        if app.get(&path, &token).await.status() == StatusCode::NOT_FOUND {
            gone = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(gone, "the purged monitor is still there after 10 s");
    let left = events::Entity::find_by_id(event_id)
        .one(&app.db)
        .await
        .expect("query");
    assert!(left.is_none(), "the purged monitor's event is still there");
    let left = settings_of(&app.db, m.id).await;
    assert!(left.iter().all(|(_, there)| !*there), "{left:?}");
}

/// Give a monitor a row in each of zm-api's own tables with settings.
async fn set_everything(db: &sea_orm::DatabaseConnection, monitor_id: u32) {
    use zm_api::repo::{
        monitor_pipeline, zmnext_detection, zmnext_monitor, zmnext_secret, zmnext_vision,
    };
    let now = zm_api::util::time::utc_now();
    let switched = zmnext_monitor::set_enabled(db, monitor_id, true, now).await;
    switched.unwrap();
    let graph = r#"{"plugins":[]}"#.to_string();
    let stored = monitor_pipeline::upsert(db, monitor_id, graph, 1, now).await;
    stored.unwrap();
    let secret = zmnext_secret::upsert(db, monitor_id, "key", "sealed".into(), now).await;
    secret.unwrap();
    let detection = zmnext_detection::save(db, monitor_id, Some("{}".into()), now).await;
    detection.unwrap();
    let vision = zm_api::entity::zmnext_vision_monitor::Model {
        monitor_id,
        describe_events: true,
        review_events: false,
        updated_at: zm_api::util::time::db_datetime(now),
    };
    zmnext_vision::save_monitor(db, vision).await.unwrap();
}

/// Whether each of zm-api's own tables has the monitor's settings.
async fn settings_of(
    db: &sea_orm::DatabaseConnection,
    monitor_id: u32,
) -> Vec<(&'static str, bool)> {
    use zm_api::repo::{
        monitor_pipeline, zmnext_detection, zmnext_monitor, zmnext_secret, zmnext_vision,
    };
    let switched = zmnext_monitor::enabled_ids(db).await.unwrap();
    let pipeline = monitor_pipeline::find_by_monitor(db, monitor_id).await;
    let secrets = zmnext_secret::find_by_monitor(db, monitor_id).await;
    let vision = zmnext_vision::of_monitor(db, monitor_id).await;
    let detection = zmnext_detection::find(db, monitor_id).await;
    vec![
        ("zmnext_monitor", switched.contains(&monitor_id)),
        ("monitor_pipeline", pipeline.unwrap().is_some()),
        ("zmnext_secret", !secrets.unwrap().is_empty()),
        ("zmnext_vision_monitor", vision.unwrap().is_some()),
        ("zmnext_detection", detection.unwrap().is_some()),
    ]
}
