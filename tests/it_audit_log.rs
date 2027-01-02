//! The audit log against a real database: what an entry says, what it leaves
//! out, and that losing the table loses no request.
//!
//! Requires the test database:
//!   APP_PROFILE=test-db cargo test --test integration it_audit_log:: -- --ignored

use crate::common;

use std::sync::Arc;
use std::time::Duration;

use axum::http::{Method, StatusCode};
use common::fixtures::insert_monitor;
use common::harness::{superuser_token, token_for, TestApp};
use common::isolated::IsolatedDb;
use sea_orm::{ConnectionTrait, DatabaseConnection};
use serde_json::{json, Value};
use zm_api::client::database::migrate_database;
use zm_api::configure::audit_log::AuditLogConfig;
use zm_api::server::state::AppState;
use zm_api::service::audit_log::{Actor, AuditLog, Entry};
use zm_api::util::authz::{Level, UserPermissions};
use zm_api::util::rate_limit::IpKeyExtractor;

struct Fixture {
    app: TestApp,
    db: DatabaseConnection,
    log: Arc<AuditLog>,
    _own: IsolatedDb,
    _keys: tempfile::TempDir,
}

impl Fixture {
    async fn new() -> Self {
        Self::with(AuditLogConfig::default(), &[]).await
    }

    async fn with(config: AuditLogConfig, proxies: &[&str]) -> Self {
        let own = IsolatedDb::create().await;
        let db = own.connect().await;
        migrate_database(&db).await.expect("zm-api's own tables");
        let mut state = AppState::for_test_with_db(own.connect().await);
        let mut settings = (*state.config).clone();
        settings.server.middleware.auth_rate_limit_period_secs = 0;
        let keys = tempfile::tempdir().unwrap();
        settings.zmnext.secrets.key_file = keys.path().join("key");
        state.config = Arc::new(settings);
        let proxies: Vec<String> = proxies.iter().map(|p| p.to_string()).collect();
        let clients = IpKeyExtractor::new(!proxies.is_empty(), &proxies);
        let log = AuditLog::start(state.db.clone(), &config, clients, Some(7)).unwrap();
        state.audit_log = Some(log.clone());
        Self {
            app: TestApp::from_state(state),
            db,
            log,
            _own: own,
            _keys: keys,
        }
    }

    /// The entries that match, newest first, once all are stored.
    async fn audit(&self, query: &str) -> Vec<Value> {
        self.log.flush(Duration::from_secs(10)).await;
        let path = format!("/api/v3/audit?page_size=1000&{query}");
        let r = self.app.get(&path, &superuser_token()).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text());
        r.json::<Value>()["items"].as_array().unwrap().clone()
    }

    async fn one(&self, query: &str) -> Value {
        let mut found = self.audit(query).await;
        assert_eq!(found.len(), 1, "{query}: {found:#?}");
        found.remove(0)
    }

    /// Everything in the table, as text.
    async fn stored(&self) -> String {
        serde_json::to_string(&self.audit("").await).unwrap()
    }

    async fn post(&self, path: &str, body: Value) -> Value {
        let r = self.app.post_json(path, &superuser_token(), &body).await;
        assert!(r.status.is_success(), "{path}: {} {}", r.status, r.text());
        r.json()
    }

    async fn patch(&self, path: &str, body: Value) {
        let r = self.app.patch_json(path, &superuser_token(), &body).await;
        assert!(r.status.is_success(), "{path}: {} {}", r.status, r.text());
    }

    async fn put(&self, path: &str, body: Value) {
        let r = self.app.put_json(path, &superuser_token(), &body).await;
        assert!(r.status.is_success(), "{path}: {} {}", r.status, r.text());
    }

    async fn delete(&self, path: &str) {
        let r = self.app.delete(path, &superuser_token()).await;
        assert!(r.status.is_success(), "{path}: {} {}", r.status, r.text());
    }

    async fn login(&self, name: &str, password: &str) -> StatusCode {
        self.app
            .request(Method::POST, "/api/v3/auth/login")
            .json(&json!({"username": name, "password": password}))
            .send()
            .await
            .status
    }
}

/// The changes of an entry by field.
fn change<'a>(entry: &'a Value, field: &str) -> &'a Value {
    entry["changes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["field"] == field)
        .unwrap_or_else(|| panic!("{field} not in {entry:#}"))
}

fn user_body(name: &str, password: &str) -> Value {
    json!({
        "username": name, "password": password, "email": "sam@example.com",
        "stream": "View", "events": "View", "control": "None", "monitors": "View",
        "groups": "None", "devices": "None", "snapshots": "None", "system": "None",
    })
}

#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_user_from_first_to_last() {
    let f = Fixture::new().await;
    let user = f
        .post("/api/v3/users", user_body("sam", "Hunter2-first"))
        .await;
    let id = user["id"].as_u64().unwrap();

    let made = f.one("action=user.create").await;
    assert_eq!(made["object_id"], id.to_string());
    assert_eq!(made["object_name"], "sam");
    assert_eq!(made["result"], "success");
    assert_eq!(made["status"], 201);
    assert_eq!(made["actor"], "user");
    assert_eq!(made["user_name"], "harness-tester");
    assert_eq!(made["credential"], "session");
    assert_eq!(made["client_ip"], "127.0.0.1");
    assert_eq!(made["server_id"], 7);
    assert_eq!(change(&made, "monitors")["new"], "View");
    assert_eq!(change(&made, "password")["masked"], true);
    assert_eq!(change(&made, "password")["new"], Value::Null);

    // Signing in, right and wrong.
    assert_eq!(f.login("sam", "Hunter2-first").await, 200);
    assert_eq!(f.login("sam", "Hunter2-wrong").await, 401);
    // A password typed where the name goes.
    assert_eq!(f.login("Hunter2-first", "Hunter2-first").await, 401);
    let ok = f.one("action=auth.login&result=success").await;
    assert_eq!(
        (&ok["user_name"], &ok["user_id"]),
        (&json!("sam"), &json!(id))
    );
    assert_eq!(ok["credential"], "password");
    let failed = f.audit("action=auth.login&result=failed").await;
    assert_eq!(failed.len(), 2);
    assert_eq!(failed[1]["user_name"], "sam");
    assert_eq!(failed[1]["status"], 401);
    assert_eq!(failed[0]["user_name"], Value::Null);
    assert_eq!(failed[0]["actor"], "unknown");
    assert_eq!(failed[0]["details"]["no_such_user"], true);

    // Names the column's character set doesn't have, and the one after it.
    f.login("監視カメラ", "x").await;
    f.login("sam", "Hunter2-wrong").await;
    let odd = f.audit("action=auth.login").await;
    assert_eq!(odd[0]["user_name"], "sam");
    assert_eq!(odd[1]["user_name"], Value::Null);

    // An administrator changes the user, and the user their own password.
    f.put(
        &format!("/api/v3/users/{id}"),
        json!({"events": "Edit", "password": "Hunter2-second"}),
    )
    .await;
    let changed = f.one("action=user.update").await;
    let fields: Vec<_> = changed["changes"].as_array().unwrap().iter().collect();
    assert_eq!(fields.len(), 2, "{changed:#}");
    let events = change(&changed, "events");
    assert_eq!(
        (&events["old"], &events["new"]),
        (&json!("View"), &json!("Edit"))
    );
    assert_eq!(change(&changed, "password")["masked"], true);

    tokio::time::sleep(Duration::from_millis(1100)).await;
    let own = token_for(id as u32, UserPermissions::default());
    let r = f
        .app
        .put_json(
            "/api/v3/me/password",
            &own,
            &json!({"current_password": "Hunter2-second", "new_password": "Hunter2-third"}),
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.text());
    let mine = f.one("action=user.change_password").await;
    assert_eq!(mine["object_id"], id.to_string());
    assert_eq!(mine["user_id"], id);
    assert_eq!(mine["changes"].as_array().unwrap().len(), 1);

    tokio::time::sleep(Duration::from_millis(1100)).await;
    let own = token_for(id as u32, UserPermissions::default());
    assert_eq!(f.app.get("/api/v3/auth/logout", &own).await.status, 200);
    let left = f.one("action=auth.logout").await;
    assert_eq!(
        (&left["object_id"], &left["object_name"]),
        (&json!(id.to_string()), &json!("sam"))
    );

    // Gone, and still named.
    f.delete(&format!("/api/v3/users/{id}")).await;
    let gone = f.one("action=user.delete").await;
    assert_eq!(gone["object_name"], "sam");
    assert_eq!(change(&gone, "events")["old"], "Edit");
    assert_eq!(change(&gone, "events")["new"], Value::Null);

    let all = f.stored().await;
    assert!(!all.contains("Hunter2"), "{all}");
    assert!(!all.contains("$2"), "a password hash: {all}");
    assert!(!all.contains("sam@example.com"), "{all}");
}

/// Camera addresses that hold the password, sent the way a client sends them.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_monitor_with_a_password_in_its_address() {
    let f = Fixture::new().await;
    let addresses = [
        "rtsp://admin:hunter2@192.0.2.20:554/Streaming/Channels/101",
        "rtsp://admin:hunter2/x@192.0.2.21/live",
        "rtsp://admin:hunter2#x@192.0.2.22/live",
        "rtsp://192.0.2.23/user=admin_password=hunter2_channel=1.sdp",
        "http://192.0.2.24/video.cgi?user=admin&pwd=hunter2",
    ];
    let mut ids = Vec::new();
    for (i, path) in addresses.iter().enumerate() {
        let made = f
            .post(
                "/api/v3/monitors",
                json!({
                    "name": format!("Camera {i}"), "type": "Ffmpeg", "path": path,
                    "second_path": path, "user": "admin", "pass": "hunter2",
                    "onvif_url": "http://admin:hunter2@192.0.2.20/onvif",
                    "onvif_username": "admin", "onvif_password": "hunter2",
                    "options": "password=hunter2", "width": 1920, "height": 1080,
                }),
            )
            .await;
        ids.push(made["id"].as_u64().unwrap());
    }
    let first = f
        .one("action=monitor.create&object_kind=monitor&object_id=1")
        .await;
    assert_eq!(ids[0], 1);
    assert_eq!(first["object_name"], "Camera 0");
    let path = change(&first, "path");
    assert_eq!(path["new"], "rtsp://***@192.0.2.20:554/***");
    assert_eq!(path["masked"], true);

    let monitor = format!("/api/v3/monitors/{}", ids[0]);
    f.patch(
        &monitor,
        json!({"path": "rtsp://root:hunter22@192.0.2.30/live", "pass": "hunter22", "max_fps": 5.0}),
    )
    .await;
    let changed = f.one("action=monitor.update").await;
    let path = change(&changed, "path");
    assert_eq!(path["old"], "rtsp://***@192.0.2.20:554/***");
    assert_eq!(path["new"], "rtsp://***@192.0.2.30/***");
    assert_eq!(change(&changed, "pass")["masked"], true);
    assert!(change(&changed, "max_fps")["new"].to_string().contains('5'));

    for id in ids {
        f.delete(&format!("/api/v3/monitors/{id}")).await;
    }
    assert_eq!(
        f.audit("action=monitor.delete").await.len(),
        addresses.len()
    );
    let all = f.stored().await;
    assert!(!all.contains("hunter2"), "{all}");
    let csv = f.app.get("/api/v3/audit/export", &superuser_token()).await;
    assert!(!csv.text().contains("hunter2"));
}

#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn the_rest_of_the_system() {
    let f = Fixture::new().await;
    let camera = f
        .post(
            "/api/v3/monitors",
            json!({"name": "Door", "type": "Ffmpeg", "path": "/x", "width": 640, "height": 480}),
        )
        .await;
    let m = camera["id"].as_u64().unwrap();

    // Zones.
    let zone = f
        .post(
            &format!("/api/v3/monitors/{m}/zones"),
            json!({"name": "Path", "type": "Active", "units": "Percent", "num_coords": 4,
                   "coords": "0,0 100,0 100,100 0,100", "check_method": "Blobs"}),
        )
        .await;
    let zone = zone["id"].as_u64().unwrap();
    f.put(&format!("/api/v3/zones/{zone}"), json!({"name": "Drive"}))
        .await;
    let changed = f.one("action=zone.update").await;
    assert_eq!(changed["object_name"], "Drive");
    assert_eq!(change(&changed, "name")["old"], "Path");
    f.delete(&format!("/api/v3/zones/{zone}")).await;
    assert_eq!(f.one("action=zone.delete").await["object_name"], "Drive");

    // Groups, and who may see one.
    let group = f.post("/api/v3/groups", json!({"name": "Outside"})).await;
    let group = group["id"].as_u64().unwrap();
    f.post(
        "/api/v3/groups-monitors",
        json!({"group_id": group, "monitor_id": m}),
    )
    .await;
    assert_eq!(
        f.one("action=group_monitor.create").await["object_name"],
        "Outside / Door"
    );
    let user = f
        .post("/api/v3/users", user_body("kim", "Hunter2-kim"))
        .await;
    let grant = f
        .post(
            "/api/v3/monitors-permissions",
            json!({"user_id": user["id"], "monitor_id": m, "permission": "View"}),
        )
        .await;
    f.delete(&format!("/api/v3/monitors-permissions/{}", grant["id"]))
        .await;
    let taken = f.one("action=monitor_permission.delete").await;
    assert_eq!(taken["object_name"], "kim / Door");
    assert_eq!(change(&taken, "permission")["old"], "View");
    let role = f
        .post("/api/v3/roles", json!({"name": "Guard", "events": "View"}))
        .await;
    let on = format!("/api/v3/roles/{}/monitors-permissions/{m}", role["id"]);
    f.put(&on, json!({"permission": "View"})).await;
    let entry = f.one("action=role_monitor_permission.update").await;
    assert_eq!(entry["object_id"], format!("{}/{m}", role["id"]));
    assert_eq!(entry["object_name"], "Guard / Door");
    assert_eq!(change(&entry, "permission")["new"], "View");

    // Storage and servers.
    let storage = f
        .post(
            "/api/v3/storage",
            json!({"name": "Bucket", "path": "/mnt/s3", "type": "s3fs", "scheme": "Shallow",
                   "url": "s3fs://AKIDEXAMPLE:hunter2@s3.example.com/bucket", "enabled": 1}),
        )
        .await;
    let made = f.one("action=storage.create").await;
    assert_eq!(made["object_id"], storage["id"].to_string());
    assert_eq!(change(&made, "url")["new"], "s3fs://***@s3.example.com/***");
    f.post(
        "/api/v3/servers",
        json!({"name": "Second", "hostname": "zm2.lan"}),
    )
    .await;
    assert_eq!(f.one("action=server.create").await["object_name"], "Second");

    // Settings: one that may be shown, one that may not.
    f.put("/api/v3/configs/ZM_LANG_DEFAULT", json!({"value": "de_de"}))
        .await;
    let shown = f
        .one("action=setting.update&object_id=ZM_LANG_DEFAULT")
        .await;
    let value = change(&shown, "value");
    assert_eq!(
        (&value["old"], &value["new"]),
        (&json!("en_gb"), &json!("de_de"))
    );
    f.put(
        "/api/v3/configs/ZM_AUTH_HASH_SECRET",
        json!({"value": "hunter2"}),
    )
    .await;
    let hidden = f
        .one("action=setting.update&object_id=ZM_AUTH_HASH_SECRET")
        .await;
    assert_eq!(change(&hidden, "value")["masked"], true);
    assert_eq!(change(&hidden, "value")["new"], Value::Null);

    // An event: archive, change, delete.
    f.db.execute_unprepared(&format!(
        "INSERT INTO Events (Id, MonitorId, Name, Cause, StartDateTime, EndDateTime, Length, \
         StateId, Scheme) VALUES (42, {m}, 'Event 42', 'Motion', '2026-12-30 10:00:00', \
         '2026-12-30 10:01:00', 60, 1, 'Shallow')"
    ))
    .await
    .unwrap();
    f.patch("/api/v3/events/42", json!({"archived": true}))
        .await;
    assert_eq!(
        f.one("action=event.archive").await["object_name"],
        "Event 42"
    );
    f.patch("/api/v3/events/42", json!({"archived": false}))
        .await;
    assert_eq!(f.audit("action=event.unarchive").await.len(), 1);
    f.patch("/api/v3/events/42", json!({"cause": "Dog"})).await;
    assert_eq!(
        change(&f.one("action=event.update").await, "cause")["old"],
        "Motion"
    );
    // Downloads and exports, which here fail for want of files.
    f.app
        .get("/api/v3/events/42/video", &superuser_token())
        .await;
    f.app
        .get("/api/v3/events/42/video", &superuser_token())
        .await;
    assert_eq!(f.one("action=event.download").await["object_id"], "42");
    f.app
        .post_json(
            "/api/v3/events/export",
            &superuser_token(),
            &json!({"ids": [42]}),
        )
        .await;
    assert_eq!(
        f.one("action=event.export").await["details"]["event_ids"],
        json!([42])
    );
    f.delete("/api/v3/events/42").await;
    let gone = f.one("action=event.delete").await;
    assert_eq!(gone["object_name"], "Event 42");
    assert_eq!(change(&gone, "monitor_id")["old"], json!(m));

    // Things that are not a change to a row. Neither is there to answer here.
    let token = superuser_token();
    f.app
        .post_json(
            &format!("/api/v3/ptz/monitors/{m}/move/left"),
            &token,
            &json!({}),
        )
        .await;
    let moved = f.one("action=ptz").await;
    assert_eq!(
        (&moved["action"], &moved["object_name"]),
        (&json!("ptz.move"), &json!("Door"))
    );
    assert_eq!(moved["details"]["command"], "move/left");
    f.app
        .post_json("/api/v3/daemons/zmc%20-m%201/restart", &token, &json!({}))
        .await;
    let daemon = f.one("action=daemon.restart").await;
    assert_eq!(
        (&daemon["object_id"], &daemon["result"]),
        (&json!("zmc -m 1"), &json!("failed"))
    );
    f.post(
        "/api/v3/states",
        json!({"name": "Night", "definition": format!("{m}:Always:Always:Always"), "is_active": 0}),
    )
    .await;
    f.app
        .post_json(
            "/api/v3/system/state",
            &token,
            &json!({"state_name": "Night"}),
        )
        .await;
    assert_eq!(f.one("action=state.apply").await["object_name"], "Night");
    let link = f
        .post(
            &format!("/api/v3/live/{m}/hls/link"),
            json!({"ttl_seconds": 600}),
        )
        .await;
    let entry = f.one("action=monitor.create_link").await;
    assert!(entry["details"]["link_expires"]
        .as_str()
        .unwrap()
        .ends_with('Z'));

    let all = f.stored().await;
    assert!(
        !all.contains("hunter2") && !all.contains("AKIDEXAMPLE"),
        "{all}"
    );
    assert!(!all.contains(link["token"].as_str().unwrap()), "{all}");
}

/// The keys of a vision provider and of the other plugins go in with a pipeline.
/// The log says that the pipeline changed and nothing of what is in it.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_pipeline_with_a_provider_key() {
    let f = Fixture::new().await;
    let m = insert_monitor(&f.db, "Door").await.unwrap().id;
    let path = format!("/api/v3/monitors/{m}/pipeline");
    let graph = |provider: &str, key: Value| {
        json!({"plugins": [
            {"id": "see", "kind": "describe_vlm", "cfg": {"provider": provider, "api_key": key}},
            {"id": "review", "kind": "llm_event_review",
             "cfg": {"provider": provider, "api_key": "sk-hunter2-review"}},
            {"id": "mqtt", "kind": "output_mqtt",
             "cfg": {"username": "cam", "password": "hunter2-mqtt"}},
        ]})
    };
    f.put(&path, graph("anthropic", json!("sk-hunter2-one")))
        .await;
    f.put(&path, graph("openai", json!("sk-hunter2-two"))).await;
    // Refused: a kept key may not go to another provider.
    let kept = f.app.get(&path, &superuser_token()).await.json::<Value>();
    let mut graph = kept["graph"].clone();
    graph["plugins"][0]["cfg"]["provider"] = json!("anthropic");
    let r = f.app.put_json(&path, &superuser_token(), &graph).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text());
    f.delete(&path).await;

    let entries = f.audit("action=monitor_pipeline.update").await;
    assert_eq!(entries.len(), 3, "{entries:#?}");
    let changed = change(&entries[1], "graph_json");
    assert_eq!(
        (&changed["old"], &changed["new"], &changed["masked"]),
        (&Value::Null, &Value::Null, &json!(true))
    );
    let all = f.stored().await;
    for part in ["hunter2", "$secret", "anthropic", "openai"] {
        assert!(!all.contains(part), "{part}: {all}");
    }
}

#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_refusal_is_recorded_as_one() {
    let f = Fixture::new().await;
    let viewer = token_for(
        990_777,
        UserPermissions {
            system: Level::View,
            ..Default::default()
        },
    );
    let r = f.app.delete("/api/v3/users/1", &viewer).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let entry = f.one("action=user.delete").await;
    assert_eq!(
        (&entry["result"], &entry["status"]),
        (&json!("denied"), &json!(403))
    );
    assert_eq!(entry["object_name"], "admin");
    assert_eq!(entry["user_id"], 990_777);
    assert_eq!(entry["changes"], json!([]));
}

#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn the_address_comes_from_a_trusted_proxy_only() {
    let create = |f: &Fixture, name: &str| {
        f.app
            .request(Method::POST, "/api/v3/groups")
            .bearer(&superuser_token())
            // The client wrote the first one itself.
            .header("x-forwarded-for", "10.9.9.9, 203.0.113.5")
            .json(&json!({ "name": name }))
            .send()
    };
    // The harness connects from 127.0.0.1.
    let trusting = Fixture::with(AuditLogConfig::default(), &["127.0.0.1"]).await;
    create(&trusting, "a").await;
    assert_eq!(
        trusting.one("action=group.create").await["client_ip"],
        "203.0.113.5"
    );
    assert_eq!(trusting.audit("client_ip=203.0.113.5").await.len(), 1);
    let elsewhere = Fixture::with(AuditLogConfig::default(), &["198.51.100.1"]).await;
    create(&elsewhere, "a").await;
    assert_eq!(
        elsewhere.one("action=group.create").await["client_ip"],
        "127.0.0.1"
    );
    let trusting_nobody = Fixture::new().await;
    create(&trusting_nobody, "a").await;
    assert_eq!(
        trusting_nobody.one("action=group.create").await["client_ip"],
        "127.0.0.1"
    );
}

#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn filters_pages_and_csv() {
    let f = Fixture::new().await;
    for i in 0..5 {
        f.post("/api/v3/groups", json!({"name": format!("=G{i},\"x\"")}))
            .await;
    }
    f.post("/api/v3/tags", json!({"name": "dog"})).await;
    f.log
        .record(Entry::new(Actor::Service("retention"), "event.expire", "storage").object(1));
    f.log.flush(Duration::from_secs(10)).await;

    assert_eq!(f.audit("action=group").await.len(), 5);
    assert_eq!(f.audit("action=grou").await.len(), 0);
    assert_eq!(f.audit("action=group_").await.len(), 0);
    assert_eq!(f.audit("object_kind=group&object_id=2").await.len(), 1);
    assert_eq!(f.audit("user=harness-tester").await.len(), 6);
    assert_eq!(f.audit("user=retention").await[0]["actor"], "service");
    assert_eq!(f.audit("result=failed").await.len(), 0);
    assert_eq!(f.audit("start_time=2099-01-01T00:00:00Z").await.len(), 0);
    assert_eq!(
        f.audit("end_time=2099-01-01T00:00:00Z&start_time=2020-01-01T00:00:00Z")
            .await
            .len(),
        7
    );
    assert_eq!(f.audit("server_id=8").await.len(), 0);

    let token = superuser_token();
    let page: Value = f
        .app
        .get(
            "/api/v3/audit?action=group&page=2&page_size=2&sort=asc",
            &token,
        )
        .await
        .json();
    assert_eq!((&page["total"], &page["last_page"]), (&json!(5), &json!(3)));
    assert_eq!(page["items"][0]["object_name"], "=G2,\"x\"");
    for bad in [
        "page=0",
        "page_size=5000",
        "result=maybe",
        "start_time=yesterday",
    ] {
        let r = f.app.get(&format!("/api/v3/audit?{bad}"), &token).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{bad}");
    }

    let csv = f.app.get("/api/v3/audit/export?action=group", &token).await;
    assert_eq!(csv.headers["content-type"], "text/csv; charset=utf-8");
    assert!(csv.headers["content-disposition"]
        .to_str()
        .unwrap()
        .starts_with("attachment; filename=\"audit-"));
    let text = csv.text();
    assert_eq!(text.lines().count(), 6, "{text}");
    assert!(text.starts_with("id,time,actor,"), "{text}");
    assert!(text.contains(",\"'=G4,\"\"x\"\"\","), "{text}");
    // Taking it away is an action too.
    assert_eq!(f.audit("action=audit_log.export").await.len(), 1);
}

#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn an_export_reads_past_one_batch() {
    let f = Fixture::new().await;
    for _ in 0..2_345 {
        f.log
            .record(Entry::new(Actor::Service("test"), "test.many", "system"));
    }
    f.log.flush(Duration::from_secs(30)).await;
    let csv = f
        .app
        .get("/api/v3/audit/export?action=test", &superuser_token())
        .await;
    let text = csv.text();
    let mut ids: Vec<u64> = text
        .lines()
        .skip(1)
        .map(|line| line.split(',').next().unwrap().parse().unwrap())
        .collect();
    assert_eq!(ids.len(), 2_345);
    ids.dedup();
    assert_eq!(ids.len(), 2_345);
    assert!(ids.is_sorted_by(|a, b| a > b));
}

#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn old_entries_go_and_new_ones_stay() {
    let f = Fixture::new().await;
    let mut old = Entry::new(Actor::Service("test"), "test.old", "system");
    old.at = jiff::Timestamp::now() - jiff::SignedDuration::from_hours(24 * 31);
    f.log.record(old);
    f.log
        .record(Entry::new(Actor::Service("test"), "test.new", "system"));
    f.log.flush(Duration::from_secs(10)).await;
    let removed = zm_api::repo::audit_log::delete_older_than(&f.db, 30)
        .await
        .unwrap();
    assert_eq!(removed, 1);
    assert_eq!(f.audit("action=test").await.len(), 1);
    assert_eq!(f.audit("action=test.new").await.len(), 1);
}

/// The request is answered as ever when the entry can't be stored.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_request_does_not_need_the_table() {
    let f = Fixture::new().await;
    f.db.execute_unprepared("DROP TABLE audit_log")
        .await
        .unwrap();
    let began = std::time::Instant::now();
    f.post("/api/v3/groups", json!({"name": "still here"}))
        .await;
    assert!(
        began.elapsed() < Duration::from_secs(1),
        "{:?}",
        began.elapsed()
    );
}

/// A client that hangs up while the handler works leaves an entry.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_client_that_hangs_up_is_still_recorded() {
    let f = Fixture::new().await;
    // Holds the row, so the handler can't finish.
    use sea_orm::TransactionTrait;
    let lock = f.db.begin().await.unwrap();
    lock.execute_unprepared("UPDATE Users SET Phone = 'x' WHERE Id = 1")
        .await
        .unwrap();
    let request = f
        .app
        .request(Method::PUT, "/api/v3/users/1")
        .bearer(&superuser_token())
        .json(&json!({"home_view": "console"}))
        .send();
    let gone = tokio::time::timeout(Duration::from_millis(400), request).await;
    assert!(gone.is_err(), "the handler was to wait for the lock");
    lock.rollback().await.unwrap();
    let entry = f.one("action=user.update").await;
    assert_eq!(
        (&entry["result"], &entry["status"]),
        (&json!("unknown"), &Value::Null)
    );
    assert_eq!(entry["object_name"], "admin");
}

/// A shared link acts for the user who made it, and only where links work.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_shared_link_is_named_as_one() {
    let config = AuditLogConfig {
        record_viewing: true,
        ..Default::default()
    };
    let f = Fixture::with(config, &[]).await;
    let camera = f
        .post(
            "/api/v3/monitors",
            json!({"name": "Door", "type": "Ffmpeg", "path": "/x", "width": 640, "height": 480}),
        )
        .await;
    let m = camera["id"].as_u64().unwrap();
    let sam = f
        .post("/api/v3/users", user_body("sam", "Hunter2-first"))
        .await;
    let sam = token_for(
        sam["id"].as_u64().unwrap() as u32,
        UserPermissions {
            stream: Level::View,
            monitors: Level::View,
            ..Default::default()
        },
    );
    let r = f
        .app
        .post_json(&format!("/api/v3/live/{m}/hls/link"), &sam, &json!({}))
        .await;
    assert_eq!(r.status, 200, "{}", r.text());
    let link: Value = r.json();
    let link = link["token"].as_str().unwrap();

    // Live view is off here, so the answer is an error, but the link is good.
    for _ in 0..3 {
        f.app
            .request(
                Method::GET,
                &format!("/api/v3/live/{m}/hls/master.m3u8?st={link}"),
            )
            .send()
            .await;
    }
    let seen = f.one("action=monitor.view").await;
    assert_eq!(
        (&seen["user_name"], &seen["credential"]),
        (&json!("sam"), &json!("link"))
    );
    assert_eq!(seen["object_name"], "Door");

    // Someone else's link on a request that doesn't take links.
    f.app
        .request(Method::POST, &format!("/api/v3/groups?st={link}"))
        .bearer(&superuser_token())
        .json(&json!({"name": "mine"}))
        .send()
        .await;
    assert_eq!(
        f.one("action=group.create").await["user_name"],
        "harness-tester"
    );
    assert!(!f.stored().await.contains(link));
}

#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_retention_pass_is_one_entry() {
    use zm_api::configure::retention::RetentionConfig;
    let f = Fixture::new().await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_str().unwrap();
    f.db.execute_unprepared(&format!(
        "DELETE FROM Storage; INSERT INTO Storage (Id, Path, Name, Scheme) VALUES (3, '{path}', 'Disk', 'Shallow')"
    ))
    .await
    .unwrap();
    f.db.execute_unprepared("INSERT INTO Monitors (Id, Name, Device) VALUES (1, 'Door', '')")
        .await
        .unwrap();
    for id in 1..=4 {
        std::fs::create_dir_all(dir.path().join(format!("1/{id}"))).unwrap();
        f.db.execute_unprepared(&format!(
            "INSERT INTO Events (Id, MonitorId, StorageId, Name, StartDateTime, EndDateTime, \
             StateId, Scheme, DiskSpace) VALUES ({id}, 1, 3, 'e', '2020-01-0{id} 10:00:00', \
             '2020-01-0{id} 10:01:00', 1, 'Shallow', 1000)"
        ))
        .await
        .unwrap();
    }
    let config = RetentionConfig {
        enabled: true,
        max_age_days: 1,
        min_free_pct: 0.0,
        ..Default::default()
    };
    let service =
        zm_api::service::retention::RetentionService::new(Arc::new(f._own.connect().await), config)
            .with_audit_log(Some(f.log.clone()));
    service.reap_once().await.unwrap();
    service.reap_once().await.unwrap();
    let entry = f.one("action=event.expire").await;
    assert_eq!(
        (&entry["actor"], &entry["user_name"]),
        (&json!("service"), &json!("retention"))
    );
    assert_eq!(
        (&entry["object_id"], &entry["object_name"]),
        (&json!("3"), &json!("Disk"))
    );
    // The newest event of a monitor stays.
    assert_eq!(entry["details"]["events"], 3);
}

/// Another server did it, so that server wrote it down.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_relayed_request_is_recorded_by_the_server_that_did_it() {
    use zm_api::cluster::Cluster;
    use zm_api::configure::cluster::ClusterConfig;
    let peer =
        common::cluster::peer_json(StatusCode::OK, json!({"success": true, "message": "ok"})).await;
    let down = common::cluster::down_url().await;
    for (url, wrote) in [(peer.url.clone(), 0), (down, 1)] {
        let own = IsolatedDb::create().await;
        let db = own.connect().await;
        db.execute_unprepared("INSERT INTO Servers (Id, Name) VALUES (1, 'one'), (2, 'two'); ")
            .await
            .unwrap();
        db.execute_unprepared(
            "INSERT INTO Monitors (Id, Name, Device, ServerId) VALUES (1, 'Far', '', 2)",
        )
        .await
        .unwrap();
        let mut state = AppState::for_test_with_db(own.connect().await);
        let mut config = ClusterConfig {
            connect_timeout_secs: 1,
            ..Default::default()
        };
        config.peers.insert("2".to_string(), url);
        state.server_id = Some(1);
        state.cluster = Arc::new(Cluster::new(Some(1), &config, 0, false));
        let clients = IpKeyExtractor::new(false, &[]);
        let (log, mut entries) = AuditLog::for_test(&AuditLogConfig::default(), clients);
        state.audit_log = Some(log);
        let app = TestApp::from_state(state);
        app.request(Method::POST, "/api/v3/ptz/monitors/1/home")
            .bearer(&superuser_token())
            .send()
            .await;
        let got = entries.take();
        assert_eq!(got.len(), wrote, "{got:?}");
        if let Some(entry) = got.first() {
            assert_eq!(entry.status, Some(502));
        }
    }
}

/// Who sees the pictures is in the log. The key never is, only that it changed.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_new_vision_provider_is_recorded_without_its_key() {
    let f = Fixture::new().await;
    let path = "/api/v3/zmnext/vision";
    let set = |url: &str, key: &str| json!({"provider": "custom", "model": "eye", "server_url": url, "api_key": key});
    f.put(path, set("http://192.168.1.20:8080/v1", "sk-first"))
        .await;
    f.put(path, set("http://192.168.1.21:8080/v1", "sk-second"))
        .await;
    let mut entries = f.audit("action=vision_provider.update").await;
    assert_eq!(entries.len(), 2);
    let changed = entries.remove(0);
    let address = change(&changed, "server_url");
    assert!(address.to_string().contains("192.168.1.21"), "{address}");
    change(&changed, "api_key");
    let test = format!("{path}/test");
    let incomplete = json!({"api_key": "sk-third"});
    let r = f
        .app
        .post_json(&test, &superuser_token(), &incomplete)
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    f.one("action=vision_provider.test").await;
    f.delete(path).await;
    let gone = f.one("action=vision_provider.delete").await;
    assert_eq!(change(&gone, "provider")["old"], "custom");
    let monitor = insert_monitor(&f.db, "audit_vision").await.unwrap().id;
    let on = json!({"describe_events": true, "review_events": false});
    f.put(&format!("/api/v3/monitors/{monitor}/vision"), on)
        .await;
    let on = f.one("action=monitor_vision.update").await;
    assert!(on.to_string().contains("describe_events"), "{on}");
    let stored = f.stored().await;
    assert!(!stored.contains("sk-"), "{stored}");
}
