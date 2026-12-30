//! A ZoneMinder older than the one this build mirrors: zm-api serves it
//! without the columns and the table it lacks, and leaves its tables alone.
//!
//! Requires the test database and TEST_DATABASE_ADMIN_URL:
//!   APP_PROFILE=test-db cargo test --test it_older_zoneminder -- --include-ignored

mod common;

use axum::http::{Method, StatusCode};
use common::fixtures::insert_monitor;
use common::harness::{superuser_token, TestApp, TestResponse};
use common::isolated::IsolatedDb;
use sea_orm::{ActiveModelTrait, ConnectionTrait, DatabaseConnection, Set, Statement};
use serde_json::{json, Value};
use zm_api::client::database::migrate_database;
use zm_api::migration::schema_check::{check, SchemaState};
use zm_api::util::zm_schema;

/// The oldest schema served, as `1.39.<patch>`.
const OLDEST: u32 = 41;
const NEWEST: u32 = 63;

/// What the process lacks is one global, so the tests take turns.
static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn strings(db: &DatabaseConnection, sql: &str) -> Vec<String> {
    db.query_all_raw(Statement::from_string(
        sea_orm::DatabaseBackend::MySql,
        sql.to_string(),
    ))
    .await
    .unwrap()
    .iter()
    .map(|r| r.try_get_by_index(0).unwrap())
    .collect()
}

/// Every column, key and trigger of `tables`.
async fn structure(db: &DatabaseConnection, tables: &[String]) -> Vec<String> {
    let tables = format!("('{}')", tables.join("','"));
    let mut all = strings(
        db,
        &format!(
            "SELECT CONCAT_WS(' ', TABLE_NAME, COLUMN_NAME, COLUMN_TYPE, IS_NULLABLE, \
             COLUMN_DEFAULT, EXTRA) FROM information_schema.COLUMNS \
             WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME IN {tables} ORDER BY 1"
        ),
    )
    .await;
    all.extend(
        strings(
            db,
            &format!(
                "SELECT CONCAT_WS(' ', TABLE_NAME, INDEX_NAME, COLUMN_NAME) \
                 FROM information_schema.STATISTICS \
                 WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME IN {tables} ORDER BY 1"
            ),
        )
        .await,
    );
    all.extend(
        strings(
            db,
            "SELECT CONCAT_WS(' ', TRIGGER_NAME, CAST(ACTION_STATEMENT AS CHAR)) \
             FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = DATABASE() ORDER BY 1",
        )
        .await,
    );
    all
}

async fn tables(db: &DatabaseConnection) -> Vec<String> {
    strings(
        db,
        "SELECT TABLE_NAME FROM information_schema.TABLES \
         WHERE TABLE_SCHEMA = DATABASE() ORDER BY 1",
    )
    .await
}

fn ok(r: TestResponse) -> Value {
    assert!(r.status().is_success(), "{} {}", r.status(), r.text());
    r.json()
}

/// Refused as the caller's mistake, naming the version it needs.
fn needs(r: TestResponse, version: &str) {
    assert_eq!(r.status(), StatusCode::BAD_REQUEST, "{}", r.text());
    assert!(r.text().contains(version), "{}", r.text());
}

#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn startup_leaves_zoneminders_tables_alone() {
    let _turn = TURN.lock().await;
    let iso = IsolatedDb::create_at(OLDEST).await;
    let db = iso.connect().await;
    let theirs = tables(&db).await;
    let before = structure(&db, &theirs).await;

    let older = SchemaState::Older {
        at: format!("1.39.{OLDEST}"),
    };
    assert_eq!(check(&db).await.unwrap(), older, "before the first start");
    let missing = zm_schema::load(&db).await.unwrap();
    assert_eq!(
        missing.columns.len(),
        zm_schema::COLUMNS.len(),
        "a column listed as newer than 1.39.{OLDEST} is already there: {missing}"
    );
    assert!(missing.cron_jobs);

    // The first start, and the next one.
    for _ in 0..2 {
        migrate_database(&db).await.unwrap();
        assert_eq!(check(&db).await.unwrap(), older);
        assert_eq!(structure(&db, &theirs).await, before);
    }
    let own: Vec<String> = tables(&db)
        .await
        .into_iter()
        .filter(|t| !theirs.contains(t))
        .collect();
    assert_eq!(
        own,
        [
            "audit_log",
            "event_synopsis",
            "media_jobs",
            "monitor_pipeline",
            "seaql_migrations",
            "zmnext_detection",
            "zmnext_face",
            "zmnext_monitor",
            "zmnext_plate",
            "zmnext_review",
            "zmnext_secret",
            "zmnext_speed",
            "zmnext_vision_monitor",
            "zmnext_vision_provider"
        ]
    );

    // ZoneMinder is upgraded: nothing is missing and nothing of ZoneMinder's
    // is run a second time.
    iso.upgrade(OLDEST, NEWEST).await;
    let theirs = tables(&db).await;
    let upgraded = structure(&db, &theirs).await;
    assert_eq!(check(&db).await.unwrap(), SchemaState::Current);
    migrate_database(&db).await.unwrap();
    assert_eq!(structure(&db, &theirs).await, upgraded);
    assert!(zm_schema::load(&db).await.unwrap().is_empty());
}

/// A column mirrored from a new ZoneMinder version and not listed would fail
/// every query on its table under an older one.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn everything_added_since_the_oldest_schema_is_listed() {
    const COLUMNS: &str = "SELECT CONCAT(TABLE_NAME, '.', COLUMN_NAME) \
         FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = DATABASE() ORDER BY 1";
    let (old, new) = (
        IsolatedDb::create_at(OLDEST).await,
        IsolatedDb::create().await,
    );
    let old = strings(&old.connect().await, COLUMNS).await;
    let new = strings(&new.connect().await, COLUMNS).await;
    let added: Vec<_> = new
        .into_iter()
        .filter(|c| !old.contains(c) && !c.starts_with("CronJobs."))
        .collect();
    let mut listed: Vec<_> = zm_schema::COLUMNS
        .iter()
        .map(|c| format!("{}.{}", c.table, c.column))
        .collect();
    listed.sort_by_key(|c| c.to_lowercase());
    assert_eq!(added, listed);
}

/// Mirroring a newer ZoneMinder must not refuse takeover to one that had it.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn takeover_works_a_little_behind_the_newest() {
    let _turn = TURN.lock().await;
    for (patch, allowed) in [(61, false), (62, true)] {
        let iso = IsolatedDb::create_at(patch).await;
        let state = check(&iso.connect().await).await.unwrap();
        assert!(state.is_older(), "{state:?}");
        assert_eq!(state.allows_takeover(), allowed, "1.39.{patch}");
    }
}

#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_schema_too_old_to_serve_is_behind() {
    let _turn = TURN.lock().await;
    let iso = IsolatedDb::create_at(OLDEST - 1).await;
    let db = iso.connect().await;
    let state = check(&db).await.unwrap();
    assert!(matches!(state, SchemaState::Behind { .. }), "{state:?}");
}

#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn the_api_works_without_what_is_missing() {
    let _turn = TURN.lock().await;
    let iso = IsolatedDb::create_at(OLDEST).await;
    let app = TestApp::spawn_on(&iso).await;
    zm_schema::load(&app.db).await.unwrap();
    migrate_database(&app.db).await.unwrap();
    let token = superuser_token();

    // Monitors.
    let monitor = ok(app
        .post_json(
            "/api/v3/monitors",
            &token,
            &json!({ "name": "Older", "type": "Ffmpeg", "width": 1920, "height": 1080 }),
        )
        .await);
    let id = monitor["id"].as_u64().unwrap();
    let path = format!("/api/v3/monitors/{id}");
    let read = ok(app.get(&path, &token).await);
    assert_eq!(read["go2rtc_disable_back_channel"], 1, "{read}");
    assert_eq!(read["cpu_affinity"], 0);
    assert_eq!(read["onvif_event_tags"], 0);
    // A client that sends back what it read, with one change.
    let changed = ok(app
        .patch_json(
            &path,
            &token,
            &json!({ "name": "Older still", "cpu_affinity": 0,
                     "go2rtc_disable_back_channel": 1, "onvif_event_tags": 0 }),
        )
        .await);
    assert_eq!(changed["name"], "Older still");
    needs(
        app.patch_json(&path, &token, &json!({ "cpu_affinity": 1 }))
            .await,
        "1.39.62",
    );
    assert_eq!(
        (&read["last_width"], &read["last_height"]),
        (&json!(0), &json!(0))
    );
    needs(
        app.patch_json(&path, &token, &json!({ "width": 0, "height": 0 }))
            .await,
        "1.39.63",
    );
    let list = ok(app.get("/api/v3/monitors", &token).await);
    assert!(list.to_string().contains("Older still"), "{list}");

    // Zones.
    let zones = format!("{path}/zones");
    let zone = json!({ "name": "Door", "type": "Active", "units": "Percent",
                       "coords": "0.00,0.00 50.00,0.00 50.00,50.00 0.00,50.00" });
    let made = ok(app.post_json(&zones, &token, &zone).await);
    assert_eq!(made["object_coords"], Value::Null);
    ok(app.get(&zones, &token).await);

    // Filters.
    let filter = ok(app
        .post_json(
            "/api/v3/filters",
            &token,
            &json!({ "name": "Older", "query_json": "{\"terms\":[]}" }),
        )
        .await);
    assert_eq!(filter["auto_tag"], 0);
    let filter = format!("/api/v3/filters/{}", filter["id"]);
    ok(app.get(&filter, &token).await);
    let tag = ok(app
        .post_json("/api/v3/tags", &token, &json!({ "name": "Seen" }))
        .await);
    needs(
        app.request(Method::PUT, &filter)
            .bearer(&token)
            .json(&json!({ "auto_tag": 1, "auto_tag_id": tag["id"] }))
            .send()
            .await,
        "1.39.55",
    );

    // What a monitor does to another one.
    let control = ok(app
        .post_json(
            "/api/v3/controls",
            &token,
            &json!({ "name": "Older", "can_audio_play": 1, "min_audio_file": 1,
                     "max_audio_file": 4 }),
        )
        .await);
    let mut target: zm_api::entity::monitors::ActiveModel =
        insert_monitor(&app.db, "OlderTarget").await.unwrap().into();
    target.controllable = Set(1);
    target.control_id = Set(Some(control["id"].as_u64().unwrap() as u32));
    let target = target.update(&app.db).await.unwrap();
    let actions = format!("{path}/actions");
    let action = |trigger: &str| {
        json!({ "trigger_on": trigger, "schedule": "30 22 * * *",
                "action_type": "AudioPlay", "audio_file": 2, "target_monitor_id": target.id })
    };
    let r = app.post_json(&actions, &token, &action("Schedule")).await;
    needs(r, "1.39.42");
    let made = app.post_json(&actions, &token, &action("EventStart")).await;
    assert_eq!(ok(made)["trigger_on"], "EventStart");
    ok(app.get(&actions, &token).await);

    // The AI registry.
    let dataset = ok(app
        .post_json(
            "/api/v3/ai/datasets",
            &token,
            &json!({ "name": "Older", "num_classes": 1 }),
        )
        .await);
    let class = |aliases: Value| {
        json!({ "dataset_id": dataset["id"], "class_name": "person", "class_index": 0,
                "aliases": aliases })
    };
    let classes = "/api/v3/ai/object-classes";
    let r = app.post_json(classes, &token, &class(json!("Human"))).await;
    needs(r, "1.39.57");
    ok(app.post_json(classes, &token, &class(Value::Null)).await);
    ok(app.get(classes, &token).await);

    // Scheduled tasks have no table at all.
    let r = app.get("/api/v3/cron-jobs", &token).await;
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE, "{}", r.text());
    assert!(r.text().contains("1.39.43"), "{}", r.text());

    // Deleting a monitor looks for scheduled items that name it.
    let r = app.delete(&path, &token).await;
    assert!(r.status().is_success(), "{}", r.text());
}
