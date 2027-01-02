//! The pipeline a supervised zm-next worker is started with, against the test
//! database and a stand-in `zm-core` that keeps each pipeline it is given.
//!
//!   APP_PROFILE=test-db cargo test --test integration it_zmnext_worker:: -- --include-ignored

use crate::common;

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::http::{Method, StatusCode};
use common::fixtures::{insert_monitor, RowGuard};
use common::harness::{superuser_token, TestApp};
use common::test_db::{get_test_db, migrate_test_db};
use sea_orm::{ActiveModelTrait, ConnectionTrait, DatabaseConnection, EntityTrait, Set};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use zm_api::configure::zmnext::ZmNextConfig;
use zm_api::daemon::{DaemonManager, ProcessState};
use zm_api::entity::{monitors, zmnext_monitor};
use zm_api::server::state::AppState;
use zm_api::streaming::source::protocol::build_control_message;
use zm_api::streaming::source::worker_status::WorkerStatus;
use zm_api::streaming::source::SourceRouter;

use zm_api::service::event_stream::StreamMessage;
use zm_api::service::zmnext::status_row::StatusRows;

static STATUS_ROWS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct Rig {
    db: DatabaseConnection,
    dir: tempfile::TempDir,
    app: TestApp,
    state: AppState,
    manager: Arc<DaemonManager>,
    monitor: u32,
    _guard: RowGuard,
}

impl Rig {
    async fn new(label: &str, tune: impl FnOnce(&mut ZmNextConfig)) -> Self {
        let db = get_test_db().await.expect("test database");
        Self::on(db, label, tune).await
    }

    /// In a database of the test's own, where it can take a table away.
    async fn on(db: DatabaseConnection, label: &str, tune: impl FnOnce(&mut ZmNextConfig)) -> Self {
        migrate_test_db(&db).await;
        let monitor = insert_monitor(&db, label).await.unwrap().id;
        let guard = RowGuard::monitor(monitor);
        monitors::ActiveModel {
            id: Set(monitor),
            path: Set(Some("rtsp://camera.invalid/main".into())),
            width: Set(1000),
            height: Set(500),
            ..Default::default()
        }
        .update(&db)
        .await
        .unwrap();

        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("zm-core");
        std::fs::write(
            &bin,
            format!(
                "#!/bin/sh\n[ \"$1\" = --help ] && exit 0\ncd '{}'\necho $$ > pid\ncat > new\n\
                 mv new run$(ls | grep -c '^run').json\nexec sleep 60\n",
                dir.path().display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut state = AppState::for_test_with_db(db.clone());
        let mut config = (*state.config).clone();
        config.zmnext.enabled = true;
        config.zmnext.worker.binary = bin.to_string_lossy().into_owned();
        config.zmnext.secrets.key_file = dir.path().join("key");
        config.streaming.zoneminder.socks_path = dir.path().to_string_lossy().into_owned();
        tune(&mut config.zmnext);
        let mut manager =
            DaemonManager::with_database(config.daemon.clone(), None, Arc::new(db.clone()));
        manager.set_zmnext(
            config.zmnext.clone(),
            config.streaming.zoneminder.socks_path.clone(),
            Default::default(),
        );
        let manager = Arc::new(manager);
        state.source_router = Some(Arc::new(SourceRouter::from_zoneminder_config(
            config.streaming.zoneminder.clone(),
        )));
        state.daemon_manager = Some(manager.clone());
        state.config = Arc::new(config);
        Rig {
            db,
            dir,
            app: TestApp::from_state(state.clone()),
            state,
            manager,
            monitor,
            _guard: guard,
        }
    }

    async fn send(&self, method: Method, path: &str, body: Value) -> Value {
        let resp = self
            .app
            .request(method, &format!("/api/v3{path}"))
            .bearer(&superuser_token())
            .json(&body)
            .send()
            .await;
        assert!(resp.status().is_success(), "{path}: {}", resp.text());
        resp.json()
    }

    async fn enable(&self) -> Value {
        let resp = self
            .app
            .post_json(
                &format!("/api/v3/monitors/{}/zmnext", self.monitor),
                &superuser_token(),
                &json!({}),
            )
            .await;
        assert_eq!(resp.status(), StatusCode::OK, "{}", resp.text());
        resp.json()
    }

    async fn add_zone(&self, kind: &str, coords: &str) -> u64 {
        let zone = self
            .send(
                Method::POST,
                &format!("/monitors/{}/zones", self.monitor),
                json!({"name": kind, "type": kind, "units": "Percent", "num_coords": 4,
                       "coords": coords}),
            )
            .await;
        zone["id"].as_u64().unwrap_or_else(|| panic!("{zone}"))
    }

    /// The pipeline the worker was given on its `n`th start, counting from 0.
    async fn pipeline(&self, n: usize) -> Value {
        for _ in 0..100 {
            if let Some(p) = given(self.dir.path(), n) {
                return p;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("the worker was not started {} times", n + 1);
    }

    fn router(&self) -> &Arc<SourceRouter> {
        self.state.source_router.as_ref().unwrap()
    }

    /// `GET /monitor-status/{id}`, once `settled` is happy with it.
    async fn status_when(&self, settled: impl Fn(&Value) -> bool) -> Value {
        let path = format!("/monitor-status/{}", self.monitor);
        let mut body = Value::Null;
        for _ in 0..50 {
            body = self.send(Method::GET, &path, json!({})).await;
            if settled(&body) {
                return body;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("last status: {body}");
    }

    /// Wait until what the worker has said about itself is `settled`.
    async fn worker_says(&self, settled: impl Fn(&WorkerStatus) -> bool) {
        for _ in 0..50 {
            let status = self.router().worker_status(self.monitor);
            if status.is_some_and(|s| settled(&s)) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("the worker never said so");
    }

    async fn alarm(&self, body: Value) -> (StatusCode, String) {
        let resp = self
            .app
            .request(
                Method::PATCH,
                &format!("/api/v3/monitors/{}/alarm", self.monitor),
            )
            .bearer(&superuser_token())
            .json(&body)
            .send()
            .await;
        (resp.status(), resp.text())
    }

    /// Writes the row of every zm-next monitor in the database, and calls the
    /// ones other tests' managers run `NotRunning`. So a test that uses this
    /// holds [`STATUS_ROWS`].
    async fn write_status(&self) {
        StatusRows::new(
            Arc::new(self.db.clone()),
            self.manager.clone(),
            Some(self.router().clone()),
        )
        .write()
        .await
        .unwrap();
    }

    async fn finish(self) {
        let _ = self.manager.stop_monitor(self.monitor).await;
        let _ = zm_api::repo::monitor_pipeline::delete_by_monitor(&self.db, self.monitor).await;
        let _ = zm_api::entity::monitor_status::Entity::delete_by_id(self.monitor)
            .exec(&self.db)
            .await;
        let _ = zmnext_monitor::Entity::delete_by_id(self.monitor)
            .exec(&self.db)
            .await;
    }
}

fn given(dir: &Path, n: usize) -> Option<Value> {
    let text = std::fs::read_to_string(dir.join(format!("run{n}.json"))).ok()?;
    Some(serde_json::from_str(&text).unwrap())
}

fn detector(pipeline: &Value) -> &Value {
    let detect = &pipeline["plugins"][0]["children"][0];
    assert_eq!(detect["kind"], "decode_detect", "{pipeline}");
    detect
}

/// Each monitor says which engine runs it, and whether zm-next could: not once
/// the worker's program is gone, as `POST .../zmnext` would refuse.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn monitors_say_whether_zm_next_can_run_them() {
    let rig = Rig::new("zmnext_available", |_| {}).await;
    let path = format!("/monitors/{}", rig.monitor);
    let zmnext = format!("{path}/zmnext");
    let body = rig.send(Method::GET, &path, json!({})).await;
    assert_eq!(body["capture_engine"], "zmc");
    assert_eq!(body["zmnext_available"], true);
    let status = rig.send(Method::GET, &zmnext, json!({})).await;
    assert_eq!(status["available"], true);

    rig.enable().await;
    let body = rig.send(Method::GET, &path, json!({})).await;
    assert_eq!(body["capture_engine"], "zm-next");
    let edited = rig
        .send(Method::PATCH, &path, json!({"notes": "engine"}))
        .await;
    assert_eq!(edited["capture_engine"], "zm-next");
    assert_eq!(edited["zmnext_available"], true);

    std::fs::remove_file(rig.dir.path().join("zm-core")).unwrap();
    let body = rig.send(Method::GET, &path, json!({})).await;
    assert_eq!(body["zmnext_available"], false);
    let status = rig.send(Method::GET, &zmnext, json!({})).await;
    assert_eq!(status["available"], false);
    let refused = rig
        .app
        .post_json(&format!("/api/v3{zmnext}"), &superuser_token(), &json!({}))
        .await;
    assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
    rig.finish().await;
}

/// Enabling stores no graph: the monitor runs the pipeline made from its row
/// and zones, so later changes to those keep applying.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn enabling_a_monitor_keeps_its_zones() {
    let rig = Rig::new("worker_enable", |_| {}).await;
    rig.add_zone("Active", "0,0 50,0 50,50 0,50").await;
    let resp = rig.enable().await;
    assert_eq!(resp["stored"], false, "{resp}");
    assert_eq!(resp["graph"]["plugins"][0]["kind"], "decode_detect");
    let row = zm_api::repo::monitor_pipeline::find_by_monitor(&rig.db, rig.monitor)
        .await
        .unwrap();
    assert!(row.is_none(), "nothing was stored");

    let pipeline = rig.pipeline(0).await;
    let zones = &detector(&pipeline)["cfg"]["zones"];
    assert_eq!(
        zones[0]["points"],
        json!([[0, 0], [50, 0], [50, 50], [0, 50]])
    );
    rig.finish().await;
}

/// A monitor that is switched off stays off whichever engine it is given.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn changing_the_engine_leaves_a_switched_off_monitor_off() {
    let rig = Rig::new("worker_off", |_| {}).await;
    let monitor = format!("/monitors/{}", rig.monitor);
    rig.send(Method::PATCH, &monitor, json!({"capturing": "None"}))
        .await;
    let nothing_started = || async {
        let ids = rig.manager.list_daemon_ids().await;
        assert!(ids.is_empty(), "started {ids:?}");
        assert!(given(rig.dir.path(), 0).is_none(), "a worker was started");
    };
    rig.enable().await;
    nothing_started().await;
    let graph = json!({"plugins": [{"kind": "decode_detect", "cfg": {}}]});
    rig.send(Method::PUT, &format!("{monitor}/pipeline"), graph)
        .await;
    nothing_started().await;
    rig.send(Method::DELETE, &format!("{monitor}/zmnext"), json!({}))
        .await;
    nothing_started().await;
    rig.finish().await;
}

/// Switching back to zmc stops the worker; two processes would otherwise hold
/// the camera and both record it.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn switching_back_stops_the_worker() {
    let rig = Rig::new("worker_back", |_| {}).await;
    rig.enable().await;
    rig.pipeline(0).await;
    let status = rig
        .app
        .get(
            &format!("/api/v3/monitors/{}/zmnext", rig.monitor),
            &superuser_token(),
        )
        .await;
    let body: Value = status.json();
    assert_eq!(body["worker"]["state"], "running", "{body}");

    let pid = std::fs::read_to_string(rig.dir.path().join("pid")).unwrap();
    let alive = || {
        std::process::Command::new("kill")
            .args(["-0", pid.trim()])
            .output()
            .unwrap()
            .status
            .success()
    };
    assert!(alive());
    rig.send(
        Method::DELETE,
        &format!("/monitors/{}/zmnext", rig.monitor),
        json!({}),
    )
    .await;
    assert!(!alive(), "the worker still runs");
    rig.finish().await;
}

/// A zone added, moved or deleted reaches the running worker, several edits
/// at once with one restart. A stopped monitor stays stopped.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn zone_edits_reach_the_running_worker() {
    let rig = Rig::new("worker_zones", |_| {}).await;
    rig.enable().await;
    let first = rig.pipeline(0).await;
    assert!(detector(&first)["cfg"].get("zones").is_none());

    let zone = rig.add_zone("Active", "0,0 50,0 50,50 0,50").await;
    rig.add_zone("Inactive", "0,0 10,0 10,10 0,10").await;
    let second = rig.pipeline(1).await;
    let zones = detector(&second)["cfg"]["zones"].as_array().unwrap();
    assert_eq!(zones.len(), 2, "both edits in one restart: {zones:?}");
    assert_eq!(zones[1]["type"], "Inactive");

    rig.send(
        Method::PUT,
        &format!("/zones/{zone}"),
        json!({"coords": "0,0 90,0 90,90 0,90"}),
    )
    .await;
    let third = rig.pipeline(2).await;
    assert_eq!(
        detector(&third)["cfg"]["zones"][0]["points"][2],
        json!([90, 90])
    );

    rig.manager.stop_monitor(rig.monitor).await.unwrap();
    rig.add_zone("Active", "0,0 5,0 5,5 0,5").await;
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(given(rig.dir.path(), 3).is_none(), "a stopped monitor ran");
    rig.finish().await;
}

/// A pipeline changed in place is the one a restart brings back.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_restart_keeps_a_pipeline_changed_in_place() {
    let rig = Rig::new("worker_configure", |_| {}).await;
    rig.enable().await;
    rig.pipeline(0).await;
    let sock = rig.dir.path().join(format!("stream_{}.sock", rig.monitor));
    let listener = tokio::net::UnixListener::bind(sock).unwrap();
    let configured = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let count = configured.clone();
    let socket = tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let hello = json!({
                "protocol": {"canonical": 1, "control": 1}, "zm_next": {"version": "0.1.0"},
                "state": "running", "plugins": [{"kind": "motion_pixel_diff"}], "control_peer": true,
            });
            let hello = build_control_message(0x14, 0, hello.to_string().as_bytes());
            stream.write_all(&hello).await.unwrap();
            let mut head = [0u8; 24];
            while stream.read_exact(&mut head).await.is_ok() {
                let len = u32::from_le_bytes(head[0..4].try_into().unwrap()) as usize - 20;
                let mut body = vec![0u8; len];
                stream.read_exact(&mut body).await.unwrap();
                let cmd: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                if cmd["cmd"].is_null() {
                    continue; // the subscription
                }
                if cmd["cmd"] == "configure" {
                    count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                let resp = json!({"request_id": cmd["request_id"], "ok": true, "message": "",
                                  "data": "{}"});
                let resp = build_control_message(0x12, 1, resp.to_string().as_bytes());
                stream.write_all(&resp).await.unwrap();
            }
        }
    });
    rig.send(
        Method::PUT,
        &format!("/monitors/{}/pipeline", rig.monitor),
        json!({"plugins": [{"id": "mine", "kind": "motion_pixel_diff"}]}),
    )
    .await;
    assert_eq!(
        configured.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "applied in place"
    );
    assert!(given(rig.dir.path(), 1).is_none(), "without a restart");

    // What the supervisor does after a crash: start it again as it was.
    rig.manager
        .restart_daemon(&format!("zm-core --monitor-id {}", rig.monitor), &[])
        .await
        .unwrap();
    let again = rig.pipeline(1).await;
    assert_eq!(again["plugins"][0]["children"][0]["id"], "mine", "{again}");
    socket.abort();
    rig.finish().await;
}

/// No detections is better than no recording.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_camera_is_captured_without_the_shared_inference_daemon() {
    // for_test_with_db's bin_path holds no zm-infer.
    let rig = Rig::new("worker_infer", |c| c.share_inference.enabled = true).await;
    rig.enable().await;
    let pipeline = rig.pipeline(0).await;
    let endpoint = detector(&pipeline)["cfg"]["infer_endpoint"].as_str();
    assert!(endpoint.is_some_and(|e| e.ends_with("zm_infer_gpu0.sock")));
    rig.finish().await;
}

/// Register a model; gone again when the guard drops.
async fn register_model(rig: &Rig, name: &str, path: &str) -> RowGuard {
    let model = rig
        .send(
            Method::POST,
            "/ai/models",
            json!({ "name": name, "model_path": path, "framework": "ONNX", "enabled": 1 }),
        )
        .await;
    let id = model["id"].as_u64().unwrap() as u32;
    RowGuard::new(format!("AI_Models#{id}"), move |db| async move {
        let _ = zm_api::entity::ai_models::Entity::delete_by_id(id)
            .exec(&db)
            .await;
    })
}

/// A detector beside a pose model on decoded pictures, which it needs.
fn pose_graph(model: Value) -> Value {
    json!({ "plugins": [
        { "id": "d", "kind": "decode_detect", "cfg": {} },
        { "id": "v", "kind": "decode_ffmpeg", "cfg": { "output_format": "rgb24" }, "children": [
            { "id": "p", "kind": "detect_pose", "cfg": { "model_path": model } } ] }
    ] })
}

/// The model [`pose_graph`]'s pose plugin has among `nodes`.
fn pose_model(nodes: &Value) -> &Value {
    let decode = nodes.as_array().unwrap().iter().find(|n| n["id"] == "v");
    &decode.unwrap_or_else(|| panic!("{nodes}"))["children"][0]["cfg"]["model_path"]
}

/// A graph names a registered model. The worker gets its file, the API never
/// says where that is, and a path is refused.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_graph_loads_registered_models_only() {
    let dir = tempfile::tempdir().unwrap();
    let models = dir.path().canonicalize().unwrap();
    std::fs::write(models.join("pose.onnx"), "").unwrap();
    let models_dir = models.clone();
    let rig = Rig::new("worker_models", move |c| {
        c.pipeline.models_dir = Some(models_dir);
    })
    .await;
    let good = common::fixtures::unique_name("pose");
    let outside = common::fixtures::unique_name("outside");
    let _good = register_model(&rig, &good, "pose.onnx").await;
    let _outside = register_model(&rig, &outside, "/etc/hosts").await;
    let path = format!("/monitors/{}/pipeline", rig.monitor);

    let file = models.join("pose.onnx");
    for bad in [
        json!("/etc/hosts"),
        json!(file),
        json!({ "$model": "nobody" }),
        json!({ "$model": outside }),
    ] {
        let resp = rig
            .app
            .request(Method::PUT, &format!("/api/v3{path}"))
            .bearer(&superuser_token())
            .json(&pose_graph(bad.clone()))
            .send()
            .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{bad}");
        assert!(!resp.text().contains("/etc/hosts"), "{}", resp.text());
        let check = rig
            .send(
                Method::POST,
                &format!("{path}/validate"),
                pose_graph(bad.clone()),
            )
            .await;
        assert_eq!(check["valid"], false, "{bad}: {check}");
    }

    let named = pose_graph(json!({ "$model": good }));
    let check = rig
        .send(Method::POST, &format!("{path}/validate"), named.clone())
        .await;
    assert_eq!(check["valid"], true, "{check}");
    let saved = rig.send(Method::PUT, &path, named.clone()).await;
    assert_eq!(saved["graph"], named, "names, not paths");

    rig.enable().await;
    let pipeline = rig.pipeline(0).await;
    assert_eq!(
        *pose_model(&pipeline["plugins"][0]["children"]),
        json!(file)
    );
    // It named no model, so it has the configured one.
    assert_eq!(
        detector(&pipeline)["cfg"]["model_path"],
        "/var/lib/zm-api/models/yolo26n.onnx"
    );
    rig.finish().await;
}

/// Graphs saved while a model was a path: one the server knows still runs, and
/// is returned by name; any other gives way to the default pipeline.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn old_graphs_with_model_paths_run_only_known_models() {
    let dir = tempfile::tempdir().unwrap();
    let models = dir.path().canonicalize().unwrap();
    std::fs::write(models.join("pose.onnx"), "").unwrap();
    let file = models.join("pose.onnx");
    let models_dir = models.clone();
    let rig = Rig::new("worker_old_models", move |c| {
        c.pipeline.models_dir = Some(models_dir);
    })
    .await;
    let name = common::fixtures::unique_name("old_pose");
    let _model = register_model(&rig, &name, file.to_str().unwrap()).await;
    let store = |model: &str| {
        zm_api::repo::monitor_pipeline::upsert(
            &rig.db,
            rig.monitor,
            pose_graph(json!(model)).to_string(),
            1,
            jiff::civil::date(2026, 1, 1).at(0, 0, 0, 0),
        )
    };

    store(file.to_str().unwrap()).await.unwrap();
    let got = rig.enable().await;
    assert_eq!(
        *pose_model(&got["graph"]["plugins"]),
        json!({ "$model": name })
    );
    let pipeline = rig.pipeline(0).await;
    assert_eq!(
        *pose_model(&pipeline["plugins"][0]["children"]),
        json!(file)
    );

    store("/etc/hosts").await.unwrap();
    rig.enable().await;
    let pipeline = rig.pipeline(1).await;
    assert!(!pipeline.to_string().contains("/etc/hosts"), "{pipeline}");
    detector(&pipeline);
    rig.finish().await;
}

/// Shared inference that turned itself on takes nothing away: a worker that
/// `zm-infer` keeps failing gets its own model, and `zm-infer`, which nobody
/// uses then, stops.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_worker_zm_infer_keeps_failing_gets_its_own_model() {
    use zm_api::service::zmnext::shared_inference::Watch;
    let rig = Rig::new("worker_fallback", |c| c.share_inference.enabled = true).await;
    // Found next to zm-core.
    let infer = rig.dir.path().join("zm-infer");
    std::fs::write(&infer, "#!/bin/sh\nexec sleep 60\n").unwrap();
    std::fs::set_permissions(&infer, std::fs::Permissions::from_mode(0o755)).unwrap();
    rig.enable().await;
    let shared = rig.pipeline(0).await;
    assert!(detector(&shared)["cfg"].get("infer_endpoint").is_some());
    assert!(rig.manager.infer_daemon_running().await);

    let socket = FakeSocket::open(&rig);
    rig.router().keep_events_for(&[rig.monitor]).await;
    rig.worker_says(|_| true).await;
    let mut watch = Watch::new(rig.manager.clone(), Some(rig.router().clone()));
    let start = std::time::Instant::now();
    let at = |s| start + Duration::from_secs(s);
    watch.check(at(0)).await;
    watch.check(at(300)).await;
    assert!(given(rig.dir.path(), 1).is_none(), "nothing is wrong yet");

    socket.events.send(no_detections()).unwrap();
    rig.worker_says(|w| w.degraded.contains_key("zm-infer"))
        .await;
    watch.check(at(310)).await;
    watch.check(at(420)).await;
    assert!(given(rig.dir.path(), 1).is_none(), "it may still recover");
    watch.check(at(430)).await;
    let own = rig.pipeline(1).await;
    assert!(detector(&own)["cfg"].get("infer_endpoint").is_none());

    watch.check(at(440)).await;
    assert!(rig.manager.infer_daemon_running().await);
    watch.check(at(500)).await;
    assert!(!rig.manager.infer_daemon_running().await);

    // A later start keeps its own model, and doesn't bring zm-infer back.
    rig.manager.restart_monitor(rig.monitor).await.unwrap();
    let again = rig.pipeline(2).await;
    assert!(detector(&again)["cfg"].get("infer_endpoint").is_none());
    assert!(!rig.manager.infer_daemon_running().await);
    rig.finish().await;
}

/// A GPU that opens and then can't be used would leave the camera with no
/// detection. The processor takes over, and the monitor's status says why.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_camera_the_gpu_fails_is_watched_on_the_processor() {
    use zm_api::service::zmnext::gpu_fallback::Watch;
    let rig = Rig::new("worker_no_gpu", |c| c.pipeline.detect_hw = "cuda".into()).await;
    rig.enable().await;
    detector(&rig.pipeline(0).await);
    let socket = FakeSocket::open(&rig);
    rig.router().keep_events_for(&[rig.monitor]).await;
    rig.worker_says(|_| true).await;
    let watch = Watch::new(rig.manager.clone(), rig.router().clone());
    watch.check().await;
    assert!(given(rig.dir.path(), 1).is_none(), "nothing is wrong yet");

    let failed = degraded("decode_detect", "the decoder did not start");
    socket.events.send(failed).unwrap();
    rig.worker_says(|w| w.degraded.contains_key("decode_detect"))
        .await;
    watch.check().await;
    let software = rig.pipeline(1).await;
    let gate = &software["plugins"][0]["children"][0]["children"][0];
    assert_eq!(gate["children"][0]["kind"], "detect_onnx", "{software}");
    assert_eq!(gate["children"][0]["cfg"]["ep"], "cpu");
    let monitor = format!("/monitors/{}", rig.monitor);
    let status = rig
        .send(Method::GET, &format!("{monitor}/zmnext"), json!({}))
        .await;
    let said = status["problems"][0].as_str().unwrap();
    assert!(
        said.contains("detect_hw") && said.contains("did not start"),
        "{said}"
    );
    let settings = rig
        .send(Method::GET, &format!("{monitor}/detection"), json!({}))
        .await;
    assert!(settings["effective"].get("hw").is_none(), "{settings}");

    // The status it left behind is no reason to restart it again.
    watch.check().await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(given(rig.dir.path(), 2).is_none());
    rig.finish().await;
}

/// An editor starts from the graph the API gives and saves it back. The worker
/// then runs what it ran before.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn storing_the_generated_graph_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let models = dir.path().canonicalize().unwrap();
    for file in ["default.onnx", "own.onnx"] {
        std::fs::write(models.join(file), "12345").unwrap();
    }
    let default = models.join("default.onnx");
    let rig = Rig::new("worker_same", move |c| c.pipeline.model_path = default).await;
    install_plugins(&rig);
    let name = common::fixtures::unique_name("own");
    let _model = register_model(&rig, &name, "own.onnx").await;
    let monitor = format!("/monitors/{}", rig.monitor);
    let sub = json!({"second_path": "rtsp://camera.invalid/sub", "analysis_fps_limit": 5.0});
    rig.send(Method::PATCH, &monitor, sub).await;
    let own = json!({"model_path": name, "conf_threshold": 0.6, "motion": {"min_cells": 4}});
    let (status, body) = put_detection(&rig, own).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    rig.add_zone("Active", "0,0 50,0 50,50 0,50").await;

    rig.enable().await;
    let mut before = rig.pipeline(0).await;
    let path = format!("{monitor}/pipeline");
    let given = rig.send(Method::GET, &path, json!({})).await;
    assert_eq!(given["stored"], false);
    let cfg = &given["graph"]["plugins"][0]["cfg"];
    assert_eq!(cfg["model_path"], json!({ "$model": name }));
    assert_eq!(cfg["conf_threshold"], 0.6);
    rig.send(Method::PUT, &path, given["graph"].clone()).await;
    let after = rig.pipeline(1).await;
    // It used to take the smallest by itself.
    assert_eq!(detector(&after)["cfg"]["stream_filter"], json!([1]));
    before["plugins"][0]["children"][0]["cfg"]["stream_filter"] = json!([1]);
    assert_eq!(after, before);
    forget_detection(&rig).await;
    rig.finish().await;
}

/// A camera with a sub stream is opened twice: recorded from one, watched from
/// the other. Edits to the monitor's `SecondPath` reach the worker.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_second_path_is_captured_for_detection() {
    let rig = Rig::new("worker_substream", |_| {}).await;
    rig.enable().await;
    let one = rig.pipeline(0).await;
    let capture = &one["plugins"][0];
    assert_eq!(capture["cfg"]["streams"].as_array().unwrap().len(), 1);
    assert!(capture.get("worker_stream").is_none(), "{one}");

    let path = format!("/monitors/{}", rig.monitor);
    let second = "rtsp://viewer:p%40ss@camera.invalid/sub";
    rig.send(Method::PATCH, &path, json!({ "second_path": second }))
        .await;
    let two = rig.pipeline(1).await;
    let capture = &two["plugins"][0];
    let sub = &capture["cfg"]["streams"][1];
    assert_eq!(sub["stream_id"], 1);
    assert_eq!(sub["url"], "rtsp://camera.invalid/sub");
    assert_eq!(sub["username"], "viewer");
    assert_eq!(sub["password"], "p@ss");
    assert_eq!(capture["worker_stream"], 0);
    assert!(detector(&two)["cfg"].get("stream_filter").is_none());

    // The capture plugin only opens RTSP.
    rig.send(
        Method::PATCH,
        &path,
        json!({ "second_path": "http://camera.invalid/sub.mjpg" }),
    )
    .await;
    let http = rig.pipeline(2).await;
    let streams = http["plugins"][0]["cfg"]["streams"].as_array().unwrap();
    assert_eq!(streams.len(), 1, "{http}");
    rig.finish().await;
}

/// The monitor's `AnalysisFPSLimit` reaches the detector, but only one that has
/// the setting: a worker refuses a key its schema doesn't have.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn the_analysis_limit_reaches_a_detector_that_has_one() {
    let rig = Rig::new("worker_max_fps", |_| {}).await;
    let limit = |fps: f64| {
        let path = format!("/monitors/{}", rig.monitor);
        let rig = &rig;
        async move {
            rig.send(Method::PATCH, &path, json!({ "analysis_fps_limit": fps }))
                .await
        }
    };
    let max_fps = |p: &Value| detector(p)["cfg"].get("max_fps").cloned();
    limit(5.0).await;
    rig.enable().await;
    assert_eq!(max_fps(&rig.pipeline(0).await), None, "an older zm-next");

    let plugin = rig.dir.path().join("plugins/decode_detect");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(
        plugin.join("decode_detect.schema.json"),
        r#"{"properties":{"max_fps":{"type":"number"}}}"#,
    )
    .unwrap();
    limit(7.5).await;
    assert_eq!(max_fps(&rig.pipeline(1).await), Some(json!(7.5)));
    limit(0.0).await;
    assert_eq!(max_fps(&rig.pipeline(2).await), None, "no limit");
    rig.finish().await;
}

/// The socket of a worker that has the `trigger` command. It keeps what it is
/// told and answers as zm-next does: a state_changed event when the state moves,
/// and the latest one again to each new client.
struct FakeSocket {
    orders: Arc<std::sync::Mutex<Vec<Value>>>,
    /// The alarm state a new client is told.
    alarm: Arc<std::sync::Mutex<Option<Vec<u8>>>>,
    events: tokio::sync::broadcast::Sender<Vec<u8>>,
    /// What it refuses a `configure` with. `None`: it doesn't have the command.
    refusal: Arc<std::sync::Mutex<Option<Value>>>,
    task: tokio::task::JoinHandle<()>,
}

/// zm-next's state_changed (`WorkerLink::publishEventJson`).
fn state_changed(id: u32, score: u32) -> Vec<u8> {
    let detail = json!({"type": "state_changed", "state_id": id, "score": score}).to_string();
    let mut p = 0x0201u16.to_le_bytes().to_vec();
    for (tag, value) in [
        (0x03, id.to_le_bytes().as_slice()),
        (0x10, detail.as_bytes()),
    ] {
        p.push(tag);
        p.extend_from_slice(&(value.len() as u16).to_le_bytes());
        p.extend_from_slice(value);
    }
    build_control_message(0x06, 1, &p)
}

/// capture_failed on the main stream, whose detail goes in the message.
fn camera_lost() -> Vec<u8> {
    let detail = json!({"type": "capture_failed", "stream_id": 0}).to_string();
    let mut p = 0x0105u16.to_le_bytes().to_vec();
    p.push(0x02);
    p.extend_from_slice(&(detail.len() as u16).to_le_bytes());
    p.extend_from_slice(detail.as_bytes());
    build_control_message(0x06, 1, &p)
}

/// worker_degraded, as a worker says it when `zm-infer` doesn't answer.
fn no_detections() -> Vec<u8> {
    degraded("zm-infer", "connect failed")
}

fn degraded(component: &str, reason: &str) -> Vec<u8> {
    let detail = json!({"type": "worker_degraded", "component": component,
                        "effect": "detections_dropped", "degraded": true, "reason": reason})
    .to_string();
    let mut p = 0x0403u16.to_le_bytes().to_vec();
    p.push(0x10);
    p.extend_from_slice(&(detail.len() as u16).to_le_bytes());
    p.extend_from_slice(detail.as_bytes());
    build_control_message(0x06, 1, &p)
}

impl FakeSocket {
    fn open(rig: &Rig) -> Self {
        let sock = rig.dir.path().join(format!("stream_{}.sock", rig.monitor));
        let _ = std::fs::remove_file(&sock);
        let listener = tokio::net::UnixListener::bind(sock).unwrap();
        let orders = Arc::new(std::sync::Mutex::new(Vec::new()));
        let events = tokio::sync::broadcast::channel::<Vec<u8>>(16).0;
        let alarm = Arc::new(std::sync::Mutex::new(None::<Vec<u8>>));
        let (kept, latest, tx) = (orders.clone(), alarm.clone(), events.clone());
        let refusal = Arc::new(std::sync::Mutex::new(None::<Value>));
        let refuse = refusal.clone();
        let task = tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut published = tx.subscribe();
                let hello = json!({
                    "protocol": {"canonical": 1, "control": 1}, "zm_next": {"version": "0.1.0"},
                    "state": "running", "plugins": [], "control_peer": true,
                    "hw": {"backends": ["vaapi"]},
                });
                let hello = build_control_message(0x14, 0, hello.to_string().as_bytes());
                stream.write_all(&hello).await.unwrap();
                let state = latest.lock().unwrap().clone();
                stream.write_all(&state.unwrap_or_default()).await.unwrap();
                let (mut from, mut to) = stream.into_split();
                let (cmd_tx, mut cmds) = tokio::sync::mpsc::unbounded_channel::<Value>();
                tokio::spawn(async move {
                    let mut head = [0u8; 24];
                    while from.read_exact(&mut head).await.is_ok() {
                        let len = u32::from_le_bytes(head[0..4].try_into().unwrap()) as usize - 20;
                        let mut body = vec![0u8; len];
                        from.read_exact(&mut body).await.unwrap();
                        let _ = cmd_tx.send(serde_json::from_slice(&body).unwrap_or(Value::Null));
                    }
                });
                loop {
                    tokio::select! {
                        Ok(event) = published.recv() => to.write_all(&event).await.unwrap(),
                        cmd = cmds.recv() => {
                            let Some(cmd) = cmd else { break };
                            if cmd["cmd"] == "configure" {
                                let errors = refuse.lock().unwrap().clone();
                                let message = if errors.is_some() { "pipeline rejected" }
                                    else { "unknown_command" };
                                let resp = json!({"request_id": cmd["request_id"], "ok": false,
                                    "message": message,
                                    "data": json!({ "errors": errors }).to_string()});
                                let resp = build_control_message(0x12, 1, resp.to_string().as_bytes());
                                to.write_all(&resp).await.unwrap();
                                continue;
                            }
                            if cmd["cmd"] != "trigger" {
                                continue; // the subscription
                            }
                            let resp = json!({"request_id": cmd["request_id"], "ok": true,
                                              "message": "", "data": "{}"});
                            let resp = build_control_message(0x12, 1, resp.to_string().as_bytes());
                            to.write_all(&resp).await.unwrap();
                            let state = match cmd["action"].as_str() {
                                Some("on") => state_changed(3, cmd["score"].as_u64().unwrap() as u32),
                                _ => state_changed(1, 0),
                            };
                            to.write_all(&state).await.unwrap();
                            *latest.lock().unwrap() = Some(state);
                            kept.lock().unwrap().push(cmd);
                        }
                    }
                }
            }
        });
        Self {
            orders,
            alarm,
            events,
            refusal,
            task,
        }
    }

    fn say_alarm(&self, state: u32, score: u32) {
        let event = state_changed(state, score);
        *self.alarm.lock().unwrap() = Some(event.clone());
        self.events.send(event).unwrap();
    }

    fn last_order(&self) -> Value {
        let mut order = self.orders.lock().unwrap().last().cloned().unwrap();
        order.as_object_mut().unwrap().remove("request_id");
        order
    }
}

/// A worker has no database, so zm-api writes the row the console reads, in
/// zmc's words.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn the_status_row_follows_the_worker() {
    let _rows = STATUS_ROWS.lock().await;
    use sea_orm::{ConnectionTrait, Statement};
    let rig = Rig::new("worker_status", |_| {}).await;
    rig.write_status().await;
    let row = || zm_api::repo::monitor_status::find_by_monitor_id(&rig.db, rig.monitor);
    assert!(row().await.unwrap().is_none(), "zmc writes its own");

    rig.enable().await;
    rig.pipeline(0).await;
    rig.write_status().await;
    let body = rig.status_when(|_| true).await;
    assert_eq!(body["status"], "Running", "no word from the worker yet");
    assert!(body.get("alarm_state").is_none(), "{body}");

    let socket = FakeSocket::open(&rig);
    rig.router().keep_events_for(&[rig.monitor]).await;
    rig.status_when(|b| b["alarm_state"] == "idle").await;
    rig.write_status().await;
    let body = rig.status_when(|_| true).await;
    assert_eq!(body["status"], "Connected", "{body}");
    assert_eq!(body["capture_fps"], "0.00");

    // STATS: two u64 counts, then the rates in thousandths.
    let mut stats = vec![0u8; 16];
    for (tag, milli) in [(1u8, 25_970u32), (2, 5_004)] {
        stats.extend([tag, 4, 0]);
        stats.extend(milli.to_le_bytes());
    }
    let mut stats = build_control_message(0x04, 1, &stats);
    stats[6] = 0; // it comes on the video stream
    socket.events.send(stats).unwrap();
    let mut fps = Value::Null;
    for _ in 0..50 {
        rig.write_status().await;
        let body = rig.status_when(|_| true).await;
        fps = json!([body["capture_fps"], body["analysis_fps"]]);
        if fps[0] != "0.00" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(fps, json!(["25.97", "5.00"]));
    // The same status again still moves the time: clients take an old one for a
    // monitor that went away.
    rig.db
        .execute_unprepared(&format!(
            "UPDATE Monitor_Status SET UpdatedOn = DATE_SUB(NOW(), INTERVAL 1 HOUR) \
             WHERE MonitorId = {}",
            rig.monitor
        ))
        .await
        .unwrap();
    rig.write_status().await;
    // What the audit asks before it calls a recording abandoned, and zmstats
    // before it drops the row.
    let fresh = rig
        .db
        .query_all_raw(Statement::from_string(
            rig.db.get_database_backend(),
            format!(
                "SELECT 1 FROM Monitor_Status WHERE MonitorId = {} AND Status = 'Connected' \
                 AND UpdatedOn > DATE_SUB(NOW(), INTERVAL 1 MINUTE)",
                rig.monitor
            ),
        ))
        .await
        .unwrap();
    assert_eq!(fresh.len(), 1);

    socket.events.send(camera_lost()).unwrap();
    for _ in 0..50 {
        rig.write_status().await;
        if rig.status_when(|_| true).await["status"] == "Running" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let body = rig.status_when(|_| true).await;
    assert_eq!(body["status"], "Running");
    assert_eq!(body["capture_fps"], "0.00", "no camera, no frames");

    rig.manager.stop_monitor(rig.monitor).await.unwrap();
    rig.write_status().await;
    assert_eq!(rig.status_when(|_| true).await["status"], "NotRunning");
    socket.task.abort();
    rig.finish().await;
}

/// The alarm state comes from the worker: on the monitor's status, and pushed to
/// the event stream's subscribers.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn the_workers_alarm_state_reaches_clients() {
    let _rows = STATUS_ROWS.lock().await;
    let rig = Rig::new("worker_alarm", |_| {}).await;
    rig.enable().await;
    rig.pipeline(0).await;
    rig.write_status().await;
    let socket = FakeSocket::open(&rig);
    // Raised before zm-api connects: the worker repeats it.
    *socket.alarm.lock().unwrap() = Some(state_changed(3, 87));
    rig.router().keep_events_for(&[rig.monitor]).await;
    let body = rig.status_when(|b| b["alarm_state"] == "alarm").await;
    assert_eq!(body["alarms_disabled"], false);
    assert!(body["analysing"].is_boolean(), "{body}");

    let mut rx = rig.state.event_hub.subscribe(&rig.state);
    let mut next = async || {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Ok(StreamMessage::AlarmState(a)) = rx.recv().await {
                    if a.monitor_id == rig.monitor {
                        return (a.state, a.score);
                    }
                }
            }
        })
        .await
        .expect("an alarm state")
    };
    assert_eq!(next().await, ("alarm".into(), 87));
    socket.say_alarm(4, 0);
    assert_eq!(next().await, ("alert".into(), 0));
    socket.say_alarm(1, 0);
    assert_eq!(next().await.0, "idle");
    socket.task.abort();
    let _ = std::fs::remove_file(rig.dir.path().join(format!("stream_{}.sock", rig.monitor)));
    // The connection is dropped with the socket's task.
    assert_eq!(next().await.0, "unknown");
    let body = rig.status_when(|b| b.get("alarm_state").is_none()).await;
    assert!(body.get("alarms_disabled").is_none(), "{body}");
    rig.finish().await;
}

/// Force, cancel, disable and enable go to the worker in its words.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn alarm_orders_go_to_the_worker() {
    let _rows = STATUS_ROWS.lock().await;
    let rig = Rig::new("worker_trigger", |_| {}).await;
    rig.enable().await;
    rig.pipeline(0).await;
    rig.write_status().await;

    let (status, body) = rig.alarm(json!({"action": "on"})).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(body.contains("zm-next worker is not running"), "{body}");

    let socket = FakeSocket::open(&rig);
    rig.router().keep_events_for(&[rig.monitor]).await;
    rig.status_when(|b| b["alarm_state"] == "idle").await;

    let send = async |body: Value| {
        let (status, text) = rig.alarm(body).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        socket.last_order()
    };
    assert_eq!(
        send(json!({"action": "on", "score": 900, "cause": "Door<bell>", "text": "dropped"})).await,
        json!({"cmd": "trigger", "action": "on", "cause": "Doorbell", "score": 255})
    );
    rig.status_when(|b| b["alarm_state"] == "alarm").await;
    let cancel = json!({"cmd": "trigger", "action": "cancel"});
    assert_eq!(send(json!({"action": "off"})).await, cancel);
    rig.status_when(|b| b["alarm_state"] == "idle").await;
    assert_eq!(send(json!({"action": "cancel"})).await, cancel);

    assert_eq!(
        send(json!({"action": "disable_alarms"})).await,
        json!({"cmd": "trigger", "action": "off"})
    );
    assert_eq!(rig.status_when(|_| true).await["alarms_disabled"], true);
    assert_eq!(send(json!({"action": "enable_alarms"})).await, cancel);
    assert_eq!(rig.status_when(|_| true).await["alarms_disabled"], false);

    // A new worker process follows the camera, whatever the last one was told.
    send(json!({"action": "disable_alarms"})).await;
    rig.manager
        .restart_daemon(&format!("zm-core --monitor-id {}", rig.monitor), &[])
        .await
        .unwrap();
    rig.status_when(|b| b["alarms_disabled"] == false).await;
    socket.task.abort();
    rig.finish().await;
}

/// Put zm-next's `decode_detect` schema and a manifest beside the rig's worker,
/// cut down to what the tests set.
fn install_plugins(rig: &Rig) {
    let plugins = rig.dir.path().join("plugins");
    let put = |kind: &str, schema: Value| {
        std::fs::create_dir_all(plugins.join(kind)).unwrap();
        let file = plugins.join(kind).join(format!("{kind}.schema.json"));
        std::fs::write(file, schema.to_string()).unwrap();
    };
    put(
        "decode_detect",
        json!({"x-ui": {"group": "detect"}, "x-plugin-version": "1.0.0", "type": "object",
            "additionalProperties": false, "properties": {
            "model_path": {"type": "string", "x-choices": "models"},
            "input_size": {"type": "integer", "exclusiveMinimum": 0},
            "conf_threshold": {"type": "number", "minimum": 0, "maximum": 1, "$comment": "kept"},
            "class_filter": {"type": "array", "items": {"type": "integer", "minimum": 0}},
            "roi_motion": {"type": "boolean"}, "max_fps": {"type": "number", "minimum": 0},
            "motion": {"type": "object", "additionalProperties": false,
                       "properties": {"min_cells": {"type": "integer", "minimum": 0}}},
            "stream_filter": {"type": "array", "maxItems": 1, "items": {"type": "integer"}},
            "hw": {"type": "string", "enum": ["auto", "cpu", "cuda", "metal", "vaapi"]},
            "decode_path": {"type": "string"},
            "zones": {"type": "array", "x-server": true}}}),
    );
    put(
        "detect_onnx",
        json!({"type": "object", "additionalProperties": false, "properties": {
            "model_path": {"type": "string"}, "input_size": {"type": "integer"},
            "conf_threshold": {"type": "number"}, "class_filter": {"type": "array"},
            "ep": {"type": "string"}, "frame_width": {"type": "integer"},
            "frame_height": {"type": "integer"}}}),
    );
    put(
        "store",
        json!({"x-ui": {"group": "record"}, "properties": {}}),
    );
    put(
        "lpr",
        json!({"x-ui": {"group": "detect"}, "type": "object", "additionalProperties": false,
            "properties": {"log_dir": {"type": "string", "default": ""},
                           "keep_days": {"type": "integer", "minimum": 1}}}),
    );
    put("hello", json!({"properties": {}}));
    std::fs::write(
        plugins.join("manifest.json"),
        r#"{"version": "0.3.0", "plugins": [{"kind": "hello"}, {"kind": "decode_detect"}, {"kind": "detect_onnx"}, {"kind": "lpr"}, {"kind": "store"}]}"#,
    )
    .unwrap();
}

/// Give an installed plugin's schema another setting.
fn add_setting(rig: &Rig, kind: &str, key: &str, rules: Value) {
    let file = format!("plugins/{kind}/{kind}.schema.json");
    let file = rig.dir.path().join(file);
    let mut schema: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    schema["properties"][key] = rules;
    std::fs::write(file, schema.to_string()).unwrap();
}

/// The parts of a D-FINE file that tell what it is: its inputs and outputs.
fn d_fine() -> Vec<u8> {
    fn msg(number: u8, body: &[u8]) -> Vec<u8> {
        let mut out = vec![number << 3 | 2];
        // A length of one or two bytes.
        match body.len() {
            n @ 0..=127 => out.push(n as u8),
            n => out.extend([(n % 128) as u8 | 128, (n / 128) as u8]),
        }
        out.extend(body);
        out
    }
    let port = |field: u8, name: &str, kind: u8, dims: &[u16]| {
        let dims = dims
            .iter()
            .flat_map(|n| msg(1, &[8, (n % 128) as u8 | 128, (n / 128) as u8]));
        let shape = msg(2, &dims.collect::<Vec<u8>>());
        let tensor = msg(1, &[vec![8, kind], shape].concat());
        msg(field, &[msg(1, name.as_bytes()), msg(2, &tensor)].concat())
    };
    let graph = [
        port(11, "images", 1, &[1, 3, 640, 640]),
        port(11, "orig_target_sizes", 7, &[1, 2]),
        port(12, "labels", 7, &[1, 300]),
        port(12, "boxes", 1, &[1, 300, 4]),
        port(12, "scores", 1, &[1, 300]),
    ];
    msg(7, &graph.concat())
}

async fn put_detection(rig: &Rig, settings: Value) -> (StatusCode, Value) {
    let resp = rig
        .app
        .request(
            Method::PUT,
            &format!("/api/v3/monitors/{}/detection", rig.monitor),
        )
        .bearer(&superuser_token())
        .json(&settings)
        .send()
        .await;
    (resp.status(), resp.json())
}

async fn forget_detection(rig: &Rig) {
    let now = zm_api::util::time::utc_now();
    let _ = zm_api::repo::zmnext_detection::save(&rig.db, rig.monitor, None, now).await;
}

/// A monitor's own detector settings go over the server's and its columns, and
/// what isn't set keeps following those.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_monitor_can_have_detection_settings_of_its_own() {
    let rig = Rig::new("worker_detection", |_| {}).await;
    install_plugins(&rig);
    let monitor = format!("/monitors/{}", rig.monitor);
    let path = format!("{monitor}/detection");
    rig.send(
        Method::PATCH,
        &monitor,
        json!({ "analysis_fps_limit": 5.0 }),
    )
    .await;

    // On zmc: it answers, and can be set up before the switch.
    let before = rig.send(Method::GET, &path, json!({})).await;
    assert_eq!(before["in_use"], false);
    assert_eq!(before["settings"], json!({}));
    let defaults = json!({"model_path": "yolo26n.onnx", "input_size": 640, "hw": "auto",
        "conf_threshold": 0.35, "roi_motion": true, "max_fps": 5.0});
    assert_eq!(before["defaults"], defaults);
    assert_eq!(before["effective"], defaults);
    let set = json!({"conf_threshold": 0.6, "motion": {"min_cells": 4}, "max_fps": 0});
    let (status, body) = put_detection(&rig, set.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!((&body["settings"], &body["defaults"]), (&set, &defaults));
    assert_eq!(body["in_use"], false);
    assert!(given(rig.dir.path(), 0).is_none(), "nothing was started");

    rig.enable().await;
    let pipeline = rig.pipeline(0).await;
    let cfg = &detector(&pipeline)["cfg"];
    assert_eq!(cfg["conf_threshold"], 0.6);
    assert_eq!(cfg["motion"], json!({"min_cells": 4}));
    assert_eq!(cfg["max_fps"], 0, "over the monitor's column");
    assert_eq!(cfg["hw"], "auto");
    assert!(cfg["model_path"]
        .as_str()
        .unwrap()
        .ends_with("/yolo26n.onnx"));

    // Replaced as a whole, and given to the worker at once.
    let (_, body) = put_detection(&rig, json!({"class_filter": [0, 2]})).await;
    assert_eq!(body["in_use"], true);
    let pipeline = rig.pipeline(1).await;
    let cfg = &detector(&pipeline)["cfg"];
    assert_eq!(cfg["class_filter"], json!([0, 2]));
    assert_eq!(
        (&cfg["conf_threshold"], &cfg["max_fps"]),
        (&json!(0.35), &json!(5.0))
    );

    // A stored pipeline has its own.
    let graph = json!({"plugins": [{"kind": "decode_detect", "cfg": {"conf_threshold": 0.9}}]});
    rig.send(Method::PUT, &format!("{monitor}/pipeline"), graph)
        .await;
    let pipeline = rig.pipeline(2).await;
    let cfg = &detector(&pipeline)["cfg"];
    assert_eq!(cfg["conf_threshold"], 0.9);
    assert!(cfg.get("class_filter").is_none(), "{cfg}");
    let body = rig.send(Method::GET, &path, json!({})).await;
    assert_eq!(body["in_use"], false);
    rig.send(Method::DELETE, &format!("{monitor}/pipeline"), json!({}))
        .await;
    let pipeline = rig.pipeline(3).await;
    assert_eq!(detector(&pipeline)["cfg"]["class_filter"], json!([0, 2]));

    let body = rig.send(Method::DELETE, &path, json!({})).await;
    assert_eq!(
        (&body["settings"], &body["effective"]),
        (&json!({}), &defaults)
    );
    let pipeline = rig.pipeline(4).await;
    assert!(detector(&pipeline)["cfg"].get("class_filter").is_none());

    // Not detecting now, but it can still be prepared, without a restart.
    rig.send(Method::PATCH, &monitor, json!({"analysing": "None"}))
        .await;
    rig.pipeline(5).await;
    let (status, body) = put_detection(&rig, json!({"conf_threshold": 0.7})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["effective"]["conf_threshold"], 0.7);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(given(rig.dir.path(), 6).is_none(), "restarted for nothing");
    forget_detection(&rig).await;
    rig.finish().await;
}

/// Each bad setting is named by its path, and nothing changes.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn bad_detection_settings_are_refused_by_path() {
    let rig = Rig::new("worker_bad_detection", |_| {}).await;
    let path = format!("/monitors/{}/detection", rig.monitor);
    let (status, body) = put_detection(&rig, json!({"conf_threshold": 0.5})).await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "no schemas: {body}"
    );

    install_plugins(&rig);
    for (bad, at) in [
        (json!({"conf_threshold": 1.5}), "conf_threshold"),
        (json!({"motion": {"min_cells": -1}}), "motion.min_cells"),
        (json!({"class_filter": [1, "car"]}), "class_filter[1]"),
        (json!({"zones": []}), "zones"),
        (json!({"infer_endpoint": "/tmp/x"}), "infer_endpoint"),
        (json!({"decode_path": "/tmp/x.so"}), "decode_path"),
        (json!({"model_path": "/etc/hosts"}), "model_path"),
        (
            json!({"model_path": {"$model": "yolo26n.onnx"}}),
            "model_path",
        ),
        (json!({"stream_filter": [1]}), "stream_filter"),
        (json!({"still_after": 5}), "still_after"),
    ] {
        let (status, body) = put_detection(&rig, bad.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {body}");
        assert_eq!(body["kind"], "INVALID_PIPELINE_ERROR");
        assert_eq!(body["details"].as_array().unwrap().len(), 1, "{body}");
        assert_eq!(body["details"][0][0], at, "{body}");
    }
    let (status, _) = put_detection(&rig, json!([1])).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let body = rig.send(Method::GET, &path, json!({})).await;
    assert_eq!(body["settings"], json!({}));
    rig.finish().await;
}

/// A worker that refuses a setting keeps what it has, and so does the monitor. A
/// complaint about the rest of the pipeline isn't the setting's fault: the
/// worker takes that pipeline when it starts with it.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn settings_the_worker_refuses_are_put_back() {
    let rig = Rig::new("worker_refuses", |_| {}).await;
    install_plugins(&rig);
    put_detection(&rig, json!({"conf_threshold": 0.4})).await;
    rig.enable().await;
    rig.pipeline(0).await;
    let socket = FakeSocket::open(&rig);
    rig.router().keep_events_for(&[rig.monitor]).await;
    rig.worker_says(|w| w.control_peer).await;

    let refuse = |path: &str| {
        *socket.refusal.lock().unwrap() = Some(json!([{ "path": path, "message": "no" }]));
    };
    refuse("plugins[0].children[0].cfg.class_filter[0]");
    let (status, body) = put_detection(&rig, json!({"class_filter": [99]})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["details"], json!([["class_filter[0]", "no"]]));
    let path = format!("/monitors/{}/detection", rig.monitor);
    let body = rig.send(Method::GET, &path, json!({})).await;
    assert_eq!(body["settings"], json!({"conf_threshold": 0.4}));
    assert!(given(rig.dir.path(), 1).is_none(), "it was left running");

    refuse("plugins[0].children[1].cfg.output_stream_id");
    let (status, body) = put_detection(&rig, json!({"conf_threshold": 0.8})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let pipeline = rig.pipeline(1).await;
    assert_eq!(detector(&pipeline)["cfg"]["conf_threshold"], 0.8);
    socket.task.abort();
    forget_detection(&rig).await;
    rig.finish().await;
}

/// Hardware the installed zm-next wasn't built for would be saved, and then the
/// monitor would detect nothing. It isn't offered, and is refused.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn hardware_the_server_lacks_is_not_offered() {
    let rig = Rig::new("worker_hw", |_| {}).await;
    install_plugins(&rig);
    // No worker to ask yet: only what this system can never have is left out.
    let elsewhere = if cfg!(target_os = "macos") {
        "cuda"
    } else {
        "metal"
    };
    let (status, body) = put_detection(&rig, json!({ "hw": elsewhere })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let graph = json!({"plugins": [{"kind": "decode_detect", "cfg": { "hw": elsewhere }}]});
    let path = format!("/monitors/{}/pipeline/validate", rig.monitor);
    let check = rig.send(Method::POST, &path, graph).await;
    assert_eq!(check["errors"][0]["path"], "plugins[0].cfg.hw", "{check}");

    rig.enable().await;
    rig.pipeline(0).await;
    let socket = FakeSocket::open(&rig);
    rig.router().keep_events_for(&[rig.monitor]).await;
    rig.worker_says(|w| w.control_peer).await;

    let body = rig.send(Method::GET, "/zmnext/plugins", json!({})).await;
    let hw = &body["plugins"][0]["schema"]["properties"]["hw"];
    assert_eq!(hw["enum"], json!(["auto", "vaapi"]), "{body}");
    for lacking in ["cpu", "cuda", "metal"] {
        let (status, body) = put_detection(&rig, json!({ "hw": lacking })).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{lacking}: {body}");
        assert_eq!(body["details"][0][0], "hw", "{body}");
    }

    let (status, body) = put_detection(&rig, json!({"hw": "vaapi"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    socket.task.abort();
    forget_detection(&rig).await;
    rig.finish().await;
}

/// The operator says whether to log number plates, the server says where.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_plate_log_goes_in_the_monitors_own_folder() {
    let rig = Rig::new("worker_plate_log", |_| {}).await;
    install_plugins(&rig);
    let path = format!("/monitors/{}/pipeline", rig.monitor);
    let graph = json!({"plugins": [{"kind": "lpr", "cfg": {"log_dir": true, "keep_days": 7}}]});
    let saved = rig.send(Method::PUT, &path, graph.clone()).await;
    assert_eq!(saved["graph"], graph, "no path is stored or shown");
    assert_eq!(saved["warnings"], json!([]));

    rig.enable().await;
    let pipeline = rig.pipeline(0).await;
    let stages = pipeline["plugins"][0]["children"].as_array().unwrap();
    let lpr = stages.iter().find(|n| n["kind"] == "lpr").unwrap();
    let folder = lpr["cfg"]["log_dir"].as_str().unwrap();
    let theirs = format!("/plate-log/{}", rig.monitor);
    assert!(folder.ends_with(&theirs), "{lpr}");
    rig.finish().await;
}

/// After a change of zm-next, the pipeline page says what no longer fits. The
/// graph stays as the operator saved it.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_stored_graph_the_new_zm_next_wont_take_is_told() {
    let rig = Rig::new("worker_misfit", |_| {}).await;
    install_plugins(&rig);
    let path = format!("/monitors/{}/pipeline", rig.monitor);
    let graph = json!({"plugins": [
        {"kind": "decode_detect", "cfg": {"max_fps": 5}, "children": [
            {"kind": "lpr", "cfg": {"keep_days": 7}}]}]});
    let saved = rig.send(Method::PUT, &path, graph.clone()).await;
    assert_eq!(saved["warnings"], json!([]), "{saved}");

    let plugins = rig.dir.path().join("plugins");
    std::fs::write(
        plugins.join("decode_detect/decode_detect.schema.json"),
        r#"{"type": "object", "additionalProperties": false,
            "properties": {"model_path": {"type": "string"}}}"#,
    )
    .unwrap();
    std::fs::write(
        plugins.join("manifest.json"),
        r#"{"version": "0.4.0", "plugins": [{"kind": "decode_detect"}]}"#,
    )
    .unwrap();
    let now = rig.send(Method::GET, &path, json!({})).await;
    assert_eq!(now["graph"], graph);
    let warnings = now["warnings"].as_array().unwrap();
    let paths: Vec<_> = warnings
        .iter()
        .map(|w| w["path"].as_str().unwrap())
        .collect();
    assert_eq!(
        paths,
        ["plugins[0].cfg.max_fps", "plugins[0].children[0].kind"],
        "{now}"
    );

    // Without zm-next there is nothing for it to fit.
    std::fs::remove_file(rig.dir.path().join("zm-core")).unwrap();
    let gone = rig.send(Method::GET, &path, json!({})).await;
    assert_eq!(gone["warnings"], json!([]));
    rig.finish().await;
}

/// The settings reach the masked pipeline's detector too, those it has, and
/// choose which of the camera's streams is looked at.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn detection_settings_follow_the_shape_of_the_pipeline() {
    let rig = Rig::new("worker_shapes", |_| {}).await;
    install_plugins(&rig);
    let monitor = format!("/monitors/{}", rig.monitor);
    rig.send(
        Method::PATCH,
        &monitor,
        json!({ "second_path": "rtsp://camera.invalid/sub" }),
    )
    .await;
    let streams = |p: &Value| p["plugins"][0]["cfg"]["streams"].as_array().unwrap().len();
    let (status, body) = put_detection(&rig, json!({"stream_filter": [0]})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    rig.enable().await;
    let main = rig.pipeline(0).await;
    assert_eq!(streams(&main), 1, "nothing uses the second one");
    let (status, body) =
        put_detection(&rig, json!({"stream_filter": [1], "conf_threshold": 0.6})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let sub = rig.pipeline(1).await;
    assert_eq!(streams(&sub), 2);
    assert_eq!(detector(&sub)["cfg"]["stream_filter"], json!([1]));

    // The second stream goes away: the detector is not left looking at it.
    rig.send(Method::PATCH, &monitor, json!({ "second_path": "" }))
        .await;
    let gone = rig.pipeline(2).await;
    assert_eq!(streams(&gone), 1);
    assert!(detector(&gone)["cfg"].get("stream_filter").is_none());

    rig.add_zone("Privacy", "0,0 50,0 50,50 0,50").await;
    let masked = rig.pipeline(3).await;
    let gate = &masked["plugins"][0]["children"][0]["children"][0]["children"][0];
    assert_eq!(gate["kind"], "motion_gate", "{masked}");
    assert_eq!(gate["cfg"]["gate"], true);
    let detect = &gate["children"][0];
    assert_eq!(detect["kind"], "detect_onnx", "{masked}");
    assert_eq!(detect["cfg"]["conf_threshold"], 0.6);
    for key in ["roi_motion", "hw", "stream_filter"] {
        assert!(detect["cfg"].get(key).is_none(), "{detect}");
    }
    let body = rig
        .send(Method::GET, &format!("{monitor}/detection"), json!({}))
        .await;
    assert_eq!(body["effective"]["roi_motion"], true, "the gate: {body}");
    assert_eq!(
        body["applies"],
        json!([
            "model_path",
            "input_size",
            "conf_threshold",
            "class_filter",
            "roi_motion"
        ])
    );
    let settings = json!({"roi_motion": false, "conf_threshold": 0.6});
    let (status, body) = put_detection(&rig, settings).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let open = rig.pipeline(4).await;
    let gate = &open["plugins"][0]["children"][0]["children"][0]["children"][0];
    assert_eq!(gate["cfg"]["gate"], false, "looks at every picture");
    for key in ["zones", "max_fps", "still_after", "low_priority"] {
        assert!(gate["children"][0]["cfg"].get(key).is_none(), "{gate}");
    }

    // A zm-next that has them gets them.
    for key in ["zones", "max_fps", "still_after", "low_priority"] {
        add_setting(&rig, "detect_onnx", key, json!({}));
    }
    let limit = json!({ "analysis_fps_limit": 3.0 });
    rig.send(Method::PATCH, &monitor, limit).await;
    rig.add_zone("Active", "0,0 50,0 50,50 0,50").await;
    let limited = rig.pipeline(6).await;
    let gate = &limited["plugins"][0]["children"][0]["children"][0]["children"][0];
    let cfg = &gate["children"][0]["cfg"];
    assert_eq!(cfg["max_fps"], 3.0);
    assert_eq!(cfg["still_after"], 30);
    assert_eq!(cfg["low_priority"], true);
    assert!(!cfg["zones"].as_array().unwrap().is_empty(), "{cfg}");
    forget_detection(&rig).await;
    rig.finish().await;
}

/// zm-next gets the camera's own picture, whatever way the monitor turns it, so
/// it needs the zones as they lie there. A privacy zone nobody can place keeps
/// the recorder and the detector away.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_turned_monitors_zones_lie_on_the_cameras_picture() {
    use zm_api::entity::{sea_orm_active_enums::Orientation, zones};
    let rig = Rig::new("worker_turned", |_| {}).await;
    let turned = monitors::ActiveModel {
        id: Set(rig.monitor),
        orientation: Set(Orientation::Rotate90),
        ..Default::default()
    };
    turned.update(&rig.db).await.unwrap();
    rig.add_zone("Active", "70.00,0.00 100.00,0.00 100.00,20.00 70.00,20.00")
        .await;
    rig.enable().await;
    // Its top right corner is the camera's top left.
    let plain = rig.pipeline(0).await;
    let zones = detector(&plain)["cfg"]["zones"].as_array().unwrap();
    let mine = zones.iter().find(|z| z["name"] == "Active").unwrap();
    let on_camera = json!([[0, 30], [0, 0], [20, 0], [20, 30]]);
    assert_eq!(mine["points"], on_camera);

    let id = rig
        .add_zone("Privacy", "70.00,0.00 100.00,0.00 100.00,20.00 70.00,20.00")
        .await;
    let masked = rig.pipeline(1).await;
    let branches = masked["plugins"][0]["children"].as_array().unwrap();
    assert_eq!(branches.len(), 2, "{masked}");
    for branch in branches {
        let mask = &branch["children"][0];
        assert_eq!(mask["kind"], "privacy_mask");
        assert_eq!(mask["cfg"]["regions"], json!([on_camera]));
    }
    let status = format!("/monitors/{}/zmnext", rig.monitor);
    let ask = || rig.send(Method::GET, &status, json!({}));
    assert_eq!(ask().await["problems"], json!([]));

    // Pixels, from a ZoneMinder before 1.37, of a picture of unknown size.
    let pixels = zones::ActiveModel {
        id: Set(id as u32),
        units: Set(zm_api::entity::sea_orm_active_enums::Units::Pixels),
        coords: Set("350,0 499,0 499,200 350,200".into()),
        ..Default::default()
    };
    pixels.update(&rig.db).await.unwrap();
    let unsized_ = monitors::ActiveModel {
        id: Set(rig.monitor),
        width: Set(0),
        height: Set(0),
        ..Default::default()
    };
    unsized_.update(&rig.db).await.unwrap();
    rig.manager.restart_monitor(rig.monitor).await.unwrap();
    let blind = rig.pipeline(2).await;
    assert_eq!(blind["plugins"][0]["children"], json!([]), "{blind}");
    let answer = ask().await;
    assert_eq!(answer["problem_details"][0]["stops_recording"], true);
    let problems = answer["problems"].clone();
    let said = problems[0].as_str().unwrap();
    assert!(said.contains("width and height"), "{said}");
    rig.finish().await;
}

/// What a form offers: the installed plugins with their schemas as they are, and
/// the models by name. Validation uses the same schemas with no worker running.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn the_installed_plugins_and_models_are_listed() {
    let dir = tempfile::tempdir().unwrap();
    let models = dir.path().canonicalize().unwrap();
    for file in ["default.onnx", "other.onnx", "notes.txt"] {
        std::fs::write(models.join(file), "12345").unwrap();
    }
    let default = models.join("default.onnx");
    let rig = Rig::new("worker_lists", move |c| c.pipeline.model_path = default).await;
    install_plugins(&rig);
    let name = common::fixtures::unique_name("other");
    let bad = common::fixtures::unique_name("notes");
    let _good = register_model(&rig, &name, "other.onnx").await;
    let _bad = register_model(&rig, &bad, "notes.txt").await;

    let body = rig.send(Method::GET, "/zmnext/plugins", json!({})).await;
    assert_eq!(body["zm_next_version"], "0.3.0");
    let plugins = body["plugins"].as_array().unwrap();
    assert_eq!(plugins.len(), 2, "{body}");
    assert_eq!(plugins[0]["kind"], "decode_detect");
    assert_eq!(plugins[0]["version"], "1.0.0");
    let settings = &plugins[0]["schema"]["properties"];
    assert_eq!(
        settings["conf_threshold"],
        json!({"type": "number", "minimum": 0, "maximum": 1, "$comment": "kept"})
    );
    assert_eq!(settings["decode_path"]["x-server"], true, "it is refused");
    let log = &plugins[1]["schema"]["properties"]["log_dir"];
    assert_eq!(log["type"], "boolean", "{log}");
    assert!(log.get("x-server").is_none(), "{log}");

    let body = rig.send(Method::GET, "/zmnext/models", json!({})).await;
    let list = body["models"].as_array().unwrap();
    let find = |n: &str| list.iter().find(|m| m["name"] == n);
    assert_eq!(
        find(&name).unwrap(),
        &json!({"name": name, "size": 5, "input_size": null, "class_names": null,
                "license": null, "settings": {}})
    );
    assert_eq!(body["default"], "default.onnx");
    assert_eq!(body["no_model"], Value::Null);
    assert!(
        find("default.onnx").is_some() && find(&bad).is_none(),
        "{body}"
    );

    let (status, body) = put_detection(&rig, json!({ "model_path": name })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["effective"]["model_path"], name);
    rig.enable().await;
    let pipeline = rig.pipeline(0).await;
    assert_eq!(
        detector(&pipeline)["cfg"]["model_path"],
        json!(models.join("other.onnx"))
    );

    let graph = json!({"plugins": [{"kind": "decode_detect", "cfg": {"conf_threshold": 7}}]});
    let path = format!("/monitors/{}/pipeline/validate", rig.monitor);
    let check = rig.send(Method::POST, &path, graph).await;
    assert_eq!(check["checked_against"], "zm-next 0.3.0 schemas");
    assert_eq!(check["errors"][0]["path"], "plugins[0].cfg.conf_threshold");

    // zm-next isn't there.
    std::fs::remove_file(rig.dir.path().join("zm-core")).unwrap();
    for path in ["/api/v3/zmnext/plugins", "/api/v3/zmnext/models"] {
        let resp = rig.app.get(path, &superuser_token()).await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE, "{path}");
    }
    forget_detection(&rig).await;
    rig.finish().await;
}

/// A model's threshold, size and format follow from its file. A stored graph
/// that names one gets them too, and keeps what a person chose.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_model_brings_its_settings_to_the_worker() {
    let dir = tempfile::tempdir().unwrap();
    let default = dir.path().canonicalize().unwrap().join("d_fine_s.onnx");
    std::fs::write(&default, d_fine()).unwrap();
    let rig = Rig::new("worker_presets", move |c| c.pipeline.model_path = default).await;
    install_plugins(&rig);
    add_setting(
        &rig,
        "decode_detect",
        "model_format",
        json!({"type": "string"}),
    );

    let body = rig.send(Method::GET, "/zmnext/models", json!({})).await;
    let model = &body["models"].as_array().unwrap().last().unwrap();
    assert_eq!(model["name"], "d_fine_s.onnx");
    assert_eq!(model["license"], "Apache-2.0");
    assert_eq!(model["class_names"][0], "person");
    let brings = json!({"input_size": 640, "conf_threshold": 0.5, "model_format": "d_fine"});
    assert_eq!(model["settings"], brings);

    let threshold_and_format = |p: &Value| {
        let cfg = &detector(p)["cfg"];
        json!([cfg["conf_threshold"], cfg["model_format"]])
    };
    rig.enable().await;
    let first = rig.pipeline(0).await;
    assert_eq!(threshold_and_format(&first), json!([0.5, "d_fine"]));

    let path = format!("/monitors/{}/pipeline", rig.monitor);
    let graph = |cfg: Value| json!({"plugins": [{"kind": "decode_detect", "cfg": cfg}]});
    // Read and saved again. The server's model may be another one later, so the
    // graph has nothing of today's in it.
    let given = rig.send(Method::GET, &path, json!({})).await["graph"].clone();
    for key in brings.as_object().unwrap().keys() {
        assert!(given["plugins"][0]["cfg"].get(key).is_none(), "{given}");
    }
    let saved = rig.send(Method::PUT, &path, given.clone()).await;
    assert_eq!(saved["graph"], given, "stored as it was given");
    let second = rig.pipeline(1).await;
    assert_eq!(threshold_and_format(&second), json!([0.5, "d_fine"]));
    rig.send(Method::PUT, &path, graph(json!({"conf_threshold": 0.25})))
        .await;
    let third = rig.pipeline(2).await;
    assert_eq!(threshold_and_format(&third), json!([0.25, "d_fine"]));
    rig.finish().await;
}

/// An older zm-next reads YOLO26 only, and has no `model_format` to be sent.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn an_older_zm_next_is_not_sent_what_it_lacks() {
    let dir = tempfile::tempdir().unwrap();
    let models = dir.path().canonicalize().unwrap();
    std::fs::write(models.join("d_fine_s.onnx"), d_fine()).unwrap();
    let default = models.join("yolo26n.onnx");
    let rig = Rig::new("worker_older", move |c| c.pipeline.model_path = default).await;
    install_plugins(&rig);
    let name = common::fixtures::unique_name("dfine");
    let _model = register_model(&rig, &name, "d_fine_s.onnx").await;

    let (status, body) = put_detection(&rig, json!({ "model_path": name })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.to_string().contains("YOLO26"), "{body}");

    let path = format!("/monitors/{}/pipeline", rig.monitor);
    let graph = json!({"plugins": [
        {"kind": "decode_detect", "cfg": {"model_path": {"$model": name}}}]});
    let check = format!("{path}/validate");
    let check = rig.send(Method::POST, &check, graph.clone()).await;
    assert_eq!(check["errors"][0]["path"], "plugins[0].cfg.model_path");

    // Saved while a newer one was installed.
    let plugins = rig.dir.path().join("plugins");
    let aside = rig.dir.path().join("aside");
    std::fs::rename(&plugins, &aside).unwrap();
    rig.send(Method::PUT, &path, graph).await;
    std::fs::rename(&aside, &plugins).unwrap();
    rig.enable().await;
    let cfg = detector(&rig.pipeline(0).await)["cfg"].clone();
    assert_eq!(cfg["conf_threshold"], 0.5);
    assert!(cfg.get("model_format").is_none(), "{cfg}");
    let now = rig.send(Method::GET, &path, json!({})).await;
    assert_eq!(now["warnings"][0]["path"], "plugins[0].cfg.model_path");
    rig.finish().await;
}

#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_server_without_a_model_says_how_to_get_one() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("d_fine_s.onnx");
    let rig = Rig::new("worker_no_model", move |c| c.pipeline.model_path = missing).await;
    install_plugins(&rig);
    add_setting(
        &rig,
        "decode_detect",
        "model_format",
        json!({"type": "string"}),
    );
    let list = rig.send(Method::GET, "/zmnext/models", json!({})).await;
    let command = list["no_model"]["command"].as_str().unwrap();
    assert!(command.ends_with(" d_fine_s"), "{command}");
    assert!(!list.to_string().contains(dir.path().to_str().unwrap()));
    // And to whoever switches a monitor over.
    let enabled = rig.enable().await;
    assert_eq!(enabled["no_model"], list["no_model"]);
    std::fs::write(dir.path().join("d_fine_s.onnx"), d_fine()).unwrap();
    let path = format!("/monitors/{}/pipeline", rig.monitor);
    let now = rig.send(Method::GET, &path, json!({})).await;
    assert!(now.get("no_model").is_none(), "{now}");
    rig.finish().await;
}

/// Who describes events is one row for the whole database.
static VISION: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Add the plugins that describe and review events to [`install_plugins`]'s.
fn install_vision(rig: &Rig) {
    let names: Vec<&str> = zm_api::service::zmnext::vision::PROVIDERS
        .iter()
        .map(|p| p.name)
        .collect();
    let vision = json!({"type": "object", "additionalProperties": false, "properties": {
        "provider": {"enum": names}, "server_url": {}, "model": {}, "api_key": {},
        "allow_data_collection": {}, "trigger_types": {}, "interval_sec": {},
        "frame_width": {}, "frame_height": {}}});
    let plain = json!({"type": "object", "properties": {}});
    let plugins = rig.dir.path().join("plugins");
    let file = plugins.join("manifest.json");
    let mut manifest: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    for (kind, schema) in [
        ("describe_vlm", &vision),
        ("llm_event_review", &vision),
        ("tracker", &plain),
        ("alert_policy", &plain),
    ] {
        std::fs::create_dir_all(plugins.join(kind)).unwrap();
        let schema_file = plugins.join(kind).join(format!("{kind}.schema.json"));
        std::fs::write(schema_file, schema.to_string()).unwrap();
        let known = manifest["plugins"].as_array_mut().unwrap();
        known.push(json!({ "kind": kind }));
    }
    std::fs::write(file, manifest.to_string()).unwrap();
}

/// The settings of the first `kind` stage in a pipeline.
fn stage<'a>(node: &'a Value, kind: &str) -> Option<&'a Value> {
    if node["kind"] == kind {
        return Some(&node["cfg"]);
    }
    let below = node["plugins"].as_array().or(node["children"].as_array());
    below.into_iter().flatten().find_map(|n| stage(n, kind))
}

async fn ask_as(
    rig: &Rig,
    token: &str,
    method: Method,
    path: &str,
    body: Value,
) -> (StatusCode, Value) {
    let path = format!("/api/v3{path}");
    let request = rig.app.request(method, &path).bearer(token);
    let resp = request.json(&body).send().await;
    let answer = serde_json::from_str(&resp.text()).unwrap_or_default();
    (resp.status(), answer)
}

const PROVIDER: &str = "/zmnext/vision";

/// From nothing set to a worker that describes, and back.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_monitors_events_are_described_by_who_the_server_says() {
    let _one = VISION.lock().await;
    let rig = Rig::new("worker_vision", |_| {}).await;
    install_plugins(&rig);
    install_vision(&rig);
    let switches = format!("/monitors/{}/vision", rig.monitor);
    let status = format!("/monitors/{}/zmnext", rig.monitor);
    rig.send(Method::DELETE, PROVIDER, json!({})).await;

    // Off until somebody switches it on, and set up before the monitor is on zm-next.
    let before = rig.send(Method::GET, &switches, json!({})).await;
    assert_eq!(
        before,
        json!({"monitor_id": rig.monitor, "describe_events": false, "review_events": false,
               "in_use": false, "provider": null, "pictures_leave_network": null,
               "problems": []})
    );
    rig.enable().await;
    let plain = rig.pipeline(0).await;
    assert!(stage(&plain, "describe_vlm").is_none());

    // Nobody to ask yet: the camera is recorded all the same, and says what it lacks.
    let on = json!({"describe_events": true, "review_events": true});
    let on = rig.send(Method::PUT, &switches, on).await;
    let why = "Events aren't described or reviewed: no provider is set.";
    assert_eq!(on["problems"], json!([why]));
    assert_eq!(on["in_use"], true);
    let without = rig.pipeline(1).await;
    assert!(stage(&without, "describe_vlm").is_none());
    assert!(stage(&without, "store").is_some());
    let said = rig.send(Method::GET, &status, json!({})).await;
    assert_eq!(said["problems"], json!([why]));
    assert_eq!(
        said["problem_details"],
        json!([{"text": why, "stops_recording": false}])
    );

    // Running workers get the provider with its key, and nobody else sees that.
    let set = json!({"provider": "openai", "model": "eye", "api_key": "sk-very-secret"});
    let set = rig.send(Method::PUT, PROVIDER, set).await;
    assert_eq!(
        (&set["has_key"], &set["problems"]),
        (&json!(true), &json!([]))
    );
    assert_eq!(set["pictures_leave_network"], true);
    let described = rig.pipeline(2).await;
    for kind in ["describe_vlm", "llm_event_review"] {
        let cfg = stage(&described, kind).unwrap_or_else(|| panic!("{kind}: {described}"));
        assert_eq!(
            (&cfg["provider"], &cfg["model"], &cfg["api_key"]),
            (&json!("openai"), &json!("eye"), &json!("sk-very-secret"))
        );
        assert_eq!(cfg["frame_width"], 1000);
    }
    let (sent, secrets) = rig
        .manager
        .zmnext_configure_pipeline(rig.monitor)
        .await
        .unwrap()
        .unwrap();
    let reference = json!({"$secret": "vision.api_key"});
    assert_eq!(stage(&sent, "describe_vlm").unwrap()["api_key"], reference);
    assert_eq!(secrets["vision.api_key"], "sk-very-secret");
    let row = zm_api::repo::zmnext_vision::provider(&rig.db).await;
    let row = format!("{row:?}");
    assert!(row.contains("openai") && !row.contains("sk-very"), "{row}");
    let shown = rig.send(Method::GET, PROVIDER, json!({})).await;
    let monitors = rig.send(Method::GET, &switches, json!({})).await;
    let graph = format!("/monitors/{}/pipeline", rig.monitor);
    let graph = rig.send(Method::GET, &graph, json!({})).await;
    for answer in [&set, &shown, &monitors, &graph] {
        assert!(!answer.to_string().contains("sk-very"), "{answer}");
    }
    assert_eq!(shown["providers"].as_array().unwrap().len(), 10);
    assert_eq!(monitors["provider"], "openai");

    // The key doesn't go to somebody else.
    let token = superuser_token();
    for other in [
        json!({"provider": "anthropic", "model": "eye"}),
        json!({"provider": "openai", "model": "eye", "server_url": "https://evil.invalid/v1"}),
    ] {
        for (method, path) in [
            (Method::PUT, PROVIDER.to_string()),
            (Method::POST, format!("{PROVIDER}/test")),
        ] {
            let (code, body) = ask_as(&rig, &token, method, &path, other.clone()).await;
            assert_eq!(code, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(body["details"][0][0], "api_key", "{body}");
        }
    }
    let kept = rig.send(Method::GET, PROVIDER, json!({})).await;
    assert_eq!(kept["provider"], "openai");
    // A model alone keeps it.
    let model = json!({"provider": "openai", "model": "eye-2"});
    let kept = rig.send(Method::PUT, PROVIDER, model).await;
    assert_eq!(kept["has_key"], true);
    let next = rig.pipeline(3).await;
    let cfg = stage(&next, "describe_vlm").unwrap();
    assert_eq!(cfg["api_key"], "sk-very-secret");

    let gone = rig.send(Method::DELETE, PROVIDER, json!({})).await;
    assert_eq!(
        (&gone["configured"], &gone["has_key"]),
        (&json!(false), &json!(false))
    );
    let after = rig.pipeline(4).await;
    assert!(stage(&after, "describe_vlm").is_none());
    let kept = rig.send(Method::GET, &switches, json!({})).await;
    assert_eq!(kept["describe_events"], true);
    rig.finish().await;
}

/// A pipeline somebody wrote has the stages they chose.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_stored_pipeline_is_left_as_it_is() {
    let _one = VISION.lock().await;
    let rig = Rig::new("worker_vision_own", |_| {}).await;
    install_plugins(&rig);
    install_vision(&rig);
    let monitor = format!("/monitors/{}", rig.monitor);
    let local = json!({"provider": "local", "model": "eye"});
    let local = rig.send(Method::PUT, PROVIDER, local).await;
    assert_eq!(local["pictures_leave_network"], false);
    rig.enable().await;
    rig.pipeline(0).await;
    let graph = json!({"plugins": [{"kind": "decode_detect", "cfg": {}}]});
    rig.send(Method::PUT, &format!("{monitor}/pipeline"), graph)
        .await;
    rig.pipeline(1).await;
    let on = json!({"describe_events": true, "review_events": false});
    let on = rig
        .send(Method::PUT, &format!("{monitor}/vision"), on)
        .await;
    assert_eq!(on["in_use"], false, "{on}");
    let other = json!({"provider": "local", "model": "other"});
    let set = rig.send(Method::PUT, PROVIDER, other).await;
    assert_eq!(set["cameras_on"], 0, "it doesn't use the setting");
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(given(rig.dir.path(), 2).is_none(), "restarted for nothing");
    rig.manager.restart_monitor(rig.monitor).await.unwrap();
    let own = rig.pipeline(2).await;
    assert!(stage(&own, "decode_detect").is_some());
    assert!(stage(&own, "describe_vlm").is_none(), "{own}");
    rig.send(Method::DELETE, PROVIDER, json!({})).await;
    rig.finish().await;
}

/// An older zm-next refuses a pipeline with stages it doesn't have.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_zm_next_that_cannot_describe_says_so() {
    let _one = VISION.lock().await;
    let rig = Rig::new("worker_vision_old", |_| {}).await;
    install_plugins(&rig);
    let local = json!({"provider": "local", "model": "eye"});
    let set = rig.send(Method::PUT, PROVIDER, local).await;
    let why = "no `describe_vlm`. Install a newer one";
    assert!(set["problems"][0].as_str().unwrap().contains(why), "{set}");
    let on = json!({"describe_events": true, "review_events": false});
    let switches = format!("/monitors/{}/vision", rig.monitor);
    let on = rig.send(Method::PUT, &switches, on).await;
    assert!(on["problems"][0].as_str().unwrap().contains(why), "{on}");
    rig.enable().await;
    let pipeline = rig.pipeline(0).await;
    assert!(stage(&pipeline, "store").is_some());
    assert!(stage(&pipeline, "describe_vlm").is_none());
    rig.send(Method::DELETE, PROVIDER, json!({})).await;
    rig.finish().await;
}

#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn only_who_runs_the_server_chooses_who_sees_the_pictures() {
    use zm_api::util::authz::{Level, UserPermissions};
    let _one = VISION.lock().await;
    let rig = Rig::new("worker_vision_who", |_| {}).await;
    let test = format!("{PROVIDER}/test");
    let set = json!({"provider": "local", "model": "eye"});
    let may = |system| {
        common::harness::token_with(UserPermissions {
            system,
            ..UserPermissions::superuser()
        })
    };
    let (nobody, reader) = (may(Level::None), may(Level::View));
    let ask = |token: String, method, path: String| {
        let (rig, set) = (&rig, set.clone());
        async move { ask_as(rig, &token, method, &path, set).await.0 }
    };
    let get = ask(nobody.clone(), Method::GET, PROVIDER.into()).await;
    assert_eq!(get, StatusCode::FORBIDDEN);
    let get = ask(reader.clone(), Method::GET, PROVIDER.into()).await;
    assert_eq!(get, StatusCode::OK);
    for (method, path) in [
        (Method::PUT, PROVIDER.to_string()),
        (Method::DELETE, PROVIDER.to_string()),
        (Method::POST, test),
    ] {
        for token in [&nobody, &reader] {
            let code = ask(token.clone(), method.clone(), path.clone()).await;
            assert_eq!(code, StatusCode::FORBIDDEN, "{method} {path}");
        }
    }

    // A monitor's switches: whoever may edit every monitor.
    let switches = format!("/monitors/{}/vision", rig.monitor);
    let on = json!({"describe_events": true, "review_events": true});
    let (code, _) = ask_as(&rig, &nobody, Method::PUT, &switches, on.clone()).await;
    assert_eq!(code, StatusCode::OK);
    let user = 990_731;
    common::fixtures::insert_user_with_id(&rig.db, user, "VisionUser")
        .await
        .unwrap();
    let _user = RowGuard::user(user);
    let edit = zm_api::entity::sea_orm_active_enums::Permission::Edit;
    common::fixtures::grant_monitor_permission(&rig.db, rig.monitor, user, edit)
        .await
        .unwrap();
    let some = common::harness::token_for(user, UserPermissions::superuser());
    let (code, _) = ask_as(&rig, &some, Method::GET, &switches, json!({})).await;
    assert_eq!(code, StatusCode::OK);
    let (code, _) = ask_as(&rig, &some, Method::PUT, &switches, on).await;
    assert_eq!(code, StatusCode::FORBIDDEN);
    let unknown = "/monitors/4000000/vision";
    let (code, _) = ask_as(&rig, &superuser_token(), Method::GET, unknown, json!({})).await;
    assert_eq!(code, StatusCode::NOT_FOUND);
    rig.finish().await;
}

/// The test asks with the stored key, or with what is in the form.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_provider_can_be_tried() {
    let _one = VISION.lock().await;
    let rig = Rig::new("worker_vision_test", |_| {}).await;
    let test = format!("{PROVIDER}/test");
    rig.send(Method::DELETE, PROVIDER, json!({})).await;
    let (code, _) = ask_as(&rig, &superuser_token(), Method::POST, &test, json!({})).await;
    assert_eq!(code, StatusCode::BAD_REQUEST, "nothing is set");

    // Answers whoever has the key.
    let app = axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(|headers: axum::http::HeaderMap| async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            if headers["authorization"] == "Bearer sk-right-one" {
                let said = json!({"choices": [{"message": {"content": "A red circle."}}]});
                (StatusCode::OK, axum::Json(said))
            } else {
                (
                    StatusCode::UNAUTHORIZED,
                    axum::Json(json!({"error": {"message": "no"}})),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let set =
        |key| json!({"provider": "custom", "model": "eye", "server_url": address, "api_key": key});
    rig.send(Method::PUT, PROVIDER, set("sk-right-one")).await;

    let token = superuser_token();
    let (first, second) = tokio::join!(
        ask_as(&rig, &token, Method::POST, &test, json!({})),
        async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            ask_as(&rig, &token, Method::POST, &test, json!({})).await
        }
    );
    assert_eq!(first.1["ok"], true, "{}", first.1);
    assert_eq!(first.1["answer"], "A red circle.");
    assert_eq!(second.0, StatusCode::CONFLICT, "one at a time");
    let wrong = rig.send(Method::POST, &test, set("sk-wrong-one")).await;
    assert_eq!(wrong["ok"], false);
    assert_eq!(wrong["error"]["code"], "wrong_key");
    assert!(!wrong.to_string().contains("sk-"), "{wrong}");
    // Trying another key doesn't store it.
    let again = rig.send(Method::POST, &test, json!({})).await;
    assert_eq!(again["ok"], true);
    server.abort();
    rig.send(Method::DELETE, PROVIDER, json!({})).await;
    rig.finish().await;
}

/// A worker may refuse a pipeline while it runs that it takes when it starts. It
/// must not go on asking somebody the server no longer has a key for.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_removed_provider_is_gone_from_a_worker_that_refuses_the_change() {
    let _one = VISION.lock().await;
    let rig = Rig::new("worker_vision_refuses", |_| {}).await;
    install_plugins(&rig);
    install_vision(&rig);
    let set = json!({"provider": "openai", "model": "eye", "api_key": "sk-very-secret"});
    rig.send(Method::PUT, PROVIDER, set).await;
    let on = json!({"describe_events": true, "review_events": false});
    let switches = format!("/monitors/{}/vision", rig.monitor);
    rig.send(Method::PUT, &switches, on).await;
    rig.enable().await;
    assert!(stage(&rig.pipeline(0).await, "describe_vlm").is_some());

    let socket = FakeSocket::open(&rig);
    rig.router().keep_events_for(&[rig.monitor]).await;
    rig.worker_says(|w| w.control_peer).await;
    *socket.refusal.lock().unwrap() = Some(json!([{ "path": "plugins[0]", "message": "no" }]));
    rig.send(Method::DELETE, PROVIDER, json!({})).await;
    let after = rig.pipeline(1).await;
    assert!(stage(&after, "describe_vlm").is_none(), "{after}");
    socket.task.abort();
    rig.finish().await;
}

/// How many cameras would send their pictures to another provider at once. Ones
/// the caller may not see are a number of their own.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn the_setting_says_how_many_cameras_use_it() {
    use zm_api::util::authz::UserPermissions;
    let _one = VISION.lock().await;
    let rig = Rig::new("worker_vision_count", |_| {}).await;
    let mut others = Vec::new();
    for label in [
        "vision_unseen",
        "vision_zmc",
        "vision_deleted",
        "vision_off",
    ] {
        let id = insert_monitor(&rig.db, label).await.unwrap().id;
        others.push((id, RowGuard::monitor(id)));
    }
    let [unseen, zmc, deleted, off] = [0, 1, 2, 3].map(|n: usize| others[n].0);
    for id in [rig.monitor, unseen, zmc, deleted, off] {
        let switches =
            json!({"describe_events": id == unseen, "review_events": id != off && id != unseen});
        rig.send(Method::PUT, &format!("/monitors/{id}/vision"), switches)
            .await;
        if id != zmc {
            let now = zm_api::util::time::utc_now();
            zm_api::repo::zmnext_monitor::set_enabled(&rig.db, id, true, now)
                .await
                .unwrap();
        }
    }
    let gone = monitors::ActiveModel {
        id: Set(deleted),
        deleted: Set(1),
        ..Default::default()
    };
    gone.update(&rig.db).await.unwrap();

    let user = 990_732;
    common::fixtures::insert_user_with_id(&rig.db, user, "VisionCounter")
        .await
        .unwrap();
    let _user = RowGuard::user(user);
    let none = zm_api::entity::sea_orm_active_enums::Permission::None;
    common::fixtures::grant_monitor_permission(&rig.db, unseen, user, none)
        .await
        .unwrap();
    let some = common::harness::token_for(user, UserPermissions::superuser());
    let set = json!({"provider": "local", "model": "eye"});
    // Before there is a provider too: that is when somebody asks.
    for method in [Method::DELETE, Method::GET, Method::PUT, Method::GET] {
        for (token, seen, hidden) in [(superuser_token(), 2, 0), (some.clone(), 1, 1)] {
            let (code, body) = ask_as(&rig, &token, method.clone(), PROVIDER, set.clone()).await;
            assert_eq!(code, StatusCode::OK, "{body}");
            let counts = (&body["cameras_on"], &body["cameras_on_hidden"]);
            assert_eq!(counts, (&json!(seen), &json!(hidden)), "{method}: {body}");
        }
    }
    rig.send(Method::DELETE, PROVIDER, json!({})).await;
    for (id, _) in &others {
        let _ = zmnext_monitor::Entity::delete_by_id(*id)
            .exec(&rig.db)
            .await;
    }
    rig.finish().await;
}

/// ZoneMinder's own console saves a zone or a monitor and then tells zmdc.pl about
/// its `zmc`. For a monitor on zm-next that means the worker, which gets the
/// pipeline made anew. A `zmc` beside it would take its socket.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn the_consoles_commands_for_zmc_reach_the_worker() {
    use zm_api::entity::sea_orm_active_enums::Capturing;
    let rig = Rig::new("worker_console", |_| {}).await;
    rig.enable().await;
    let has_mask = |p: &Value| p.to_string().contains("privacy_mask");
    assert!(!has_mask(&rig.pipeline(0).await));

    let path = rig.dir.path().join("zmdc.sock");
    let server = zm_api::daemon::ipc::DaemonSocketServer::new(path.clone(), rig.manager.clone());
    let server = tokio::spawn(async move { server.run().await });
    let tell = async |command: &str| {
        let mut socket = loop {
            match tokio::net::UnixStream::connect(&path).await {
                Ok(socket) => break socket,
                Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        };
        let line = format!("{command};zmc;-m;{}\n", rig.monitor);
        socket.write_all(line.as_bytes()).await.unwrap();
        let mut answer = vec![0; 500];
        let n = socket.read(&mut answer).await.unwrap();
        String::from_utf8_lossy(&answer[..n]).into_owned()
    };

    let zone = serde_json::from_value(json!({"name": "door", "type": "Privacy",
        "units": "Percent", "coords": "0,0 50,0 50,50 0,50"}));
    let zone = zm_api::repo::zones::create_for_monitor(&rig.db, rig.monitor, &zone.unwrap())
        .await
        .unwrap();
    let answer = tell("reload").await;
    assert!(answer.starts_with("OK"), "{answer}");
    assert!(has_mask(&rig.pipeline(1).await));

    zm_api::repo::zones::delete_by_id(&rig.db, zone.id)
        .await
        .unwrap();
    let answer = tell("stop").await;
    assert!(answer.starts_with("OK"), "{answer}");
    let answer = tell("start").await;
    assert!(answer.starts_with("OK"), "{answer}");
    assert!(!has_mask(&rig.pipeline(2).await));

    // A camera that isn't to capture is stopped, whatever the console asks for.
    let capturing = async |to: Capturing| {
        let row = monitors::ActiveModel {
            id: Set(rig.monitor),
            capturing: Set(to),
            ..Default::default()
        };
        row.update(&rig.db).await.unwrap();
    };
    capturing(Capturing::None).await;
    for command in ["reload", "restart", "start"] {
        let answer = tell(command).await;
        assert!(answer.starts_with("OK"), "{command}: {answer}");
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(given(rig.dir.path(), 3).is_none(), "{command}");
        assert!(!rig.manager.zmnext_worker_running(rig.monitor).await);
    }
    capturing(Capturing::Always).await;
    assert!(tell("start").await.starts_with("OK"));
    rig.pipeline(3).await;

    let zmc = format!("zmc -m {}", rig.monitor);
    let answer = rig.manager.start_daemon(&zmc, &[]).await.unwrap();
    assert!(
        !answer.success && answer.message.contains("zm-next"),
        "{answer:?}"
    );
    let daemons = rig.manager.get_status().await.daemons;
    assert!(daemons.iter().all(|d| d.id != zmc), "{daemons:?}");
    server.abort();
    rig.finish().await;
}

/// A zm-next whose encoder has no stream of its own can't record what comes out of
/// it. A stored pipeline goes on recording as it did, one zm-api makes never did, and
/// either way `problem_details` says what is missing.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_zm_next_without_encoded_streams_says_what_is_missing() {
    let rig = Rig::new("worker_old_encoder", |_| {}).await;
    let plugin = rig.dir.path().join("plugins/encode_ffmpeg");
    std::fs::create_dir_all(&plugin).unwrap();
    let schema = json!({"type": "object", "additionalProperties": false,
        "properties": {"codec": {}, "hwaccel": {}, "gop": {}}});
    std::fs::write(plugin.join("encode_ffmpeg.schema.json"), schema.to_string()).unwrap();
    monitors::ActiveModel {
        id: Set(rig.monitor),
        recording: Set(zm_api::entity::sea_orm_active_enums::Recording::Always),
        record_audio: Set(1),
        ..Default::default()
    }
    .update(&rig.db)
    .await
    .unwrap();
    rig.add_zone("Privacy", "0,0 50,0 50,50 0,50").await;
    rig.enable().await;
    let kinds = |p: &Value| {
        let children = p["plugins"][0]["children"].as_array().unwrap().clone();
        let kinds = children
            .iter()
            .map(|c| c["kind"].as_str().unwrap().to_string());
        kinds.collect::<Vec<_>>()
    };
    let zmnext = format!("/monitors/{}/zmnext", rig.monitor);
    let details = async || {
        let said = rig.send(Method::GET, &zmnext, json!({})).await;
        said["problem_details"].clone()
    };

    let made = rig.pipeline(0).await;
    assert!(!kinds(&made).contains(&"store".to_string()), "{made}");
    assert!(!made.to_string().contains("encode_ffmpeg"), "{made}");
    let said = details().await;
    assert_eq!(said[0]["stops_recording"], true, "{said}");
    assert!(said.to_string().contains("0.2.0"), "{said}");

    let graph = json!({"plugins": [{"kind": "decode_detect", "cfg": {}}]});
    let path = format!("/monitors/{}/pipeline", rig.monitor);
    rig.send(Method::PUT, &path, graph).await;
    let stored = rig.pipeline(1).await;
    assert_eq!(kinds(&stored), ["decode_detect", "store"], "{stored}");
    let capture = &stored["plugins"][0];
    assert!(capture.get("worker_stream").is_none(), "{stored}");
    let filter = &capture["children"][1]["cfg"]["stream_filter"];
    assert_eq!(filter, &json!([0]), "{stored}");
    let said = details().await;
    assert_eq!(said[0]["stops_recording"], false, "{said}");
    assert!(
        said[0]["text"].as_str().unwrap().contains("0.2.0"),
        "{said}"
    );

    // One that has the stream, and can't put the sound in it.
    let schema = json!({"type": "object", "additionalProperties": false, "properties":
        {"codec": {}, "hwaccel": {}, "gop": {}, "output_stream_id": {}}});
    std::fs::write(plugin.join("encode_ffmpeg.schema.json"), schema.to_string()).unwrap();
    rig.manager.restart_monitor(rig.monitor).await.unwrap();
    let silent = rig.pipeline(2).await;
    assert_eq!(silent["plugins"][0]["worker_stream"], 100, "{silent}");
    let said = details().await;
    assert_eq!(said.as_array().unwrap().len(), 1, "{said}");
    assert!(said.to_string().contains("no sound"), "{said}");
    rig.finish().await;
}

/// The other servers' workers use the same setting, so each is told at once. The
/// answer names a server that wasn't.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_changed_provider_reaches_every_server() {
    use common::cluster::{down_url, peer_json, server_row};
    use zm_api::cluster::Cluster;
    use zm_api::configure::cluster::ClusterConfig;
    let _one = VISION.lock().await;
    let mut rig = Rig::new("worker_vision_servers", |_| {}).await;
    install_plugins(&rig);
    install_vision(&rig);
    let (here, there) = (7390, 7391);
    let _here = server_row(&rig.db, here, "zm-a").await;
    let _there = server_row(&rig.db, there, "zm-b").await;
    let far = common::cluster::monitor_on(&rig.db, "vision_far", there).await;
    let _far = RowGuard::monitor(far.id);
    let now = zm_api::util::time::utc_now();
    zm_api::repo::zmnext_monitor::set_enabled(&rig.db, far.id, true, now)
        .await
        .unwrap();
    let switches = format!("/monitors/{}/vision", far.id);
    let on = json!({"describe_events": true, "review_events": true});
    rig.send(Method::PUT, &switches, on).await;

    let mut be = |url: Option<&str>, enabled: bool| {
        let mut config = ClusterConfig {
            connect_timeout_secs: 1,
            enabled,
            ..Default::default()
        };
        if let Some(url) = url {
            config.peers.insert(there.to_string(), url.into());
        }
        rig.state.server_id = Some(here);
        rig.state.cluster = Arc::new(Cluster::new(Some(here), &config, 0, false));
        TestApp::from_state(rig.state.clone())
    };
    let stub = peer_json(StatusCode::OK, json!({ "workers": 1 })).await;
    let apps = [
        be(Some(&stub.url), true),
        be(Some(&down_url().await), true),
        be(None, false),
    ];
    let provider = json!({"provider": "openai", "model": "eye", "api_key": "sk-far"});
    let change = async |app: &TestApp, method: Method| -> Value {
        let request = app.request(method, &format!("/api/v3{PROVIDER}"));
        let request = request.bearer(&superuser_token()).json(&provider);
        let resp = request.send().await;
        assert_eq!(resp.status(), StatusCode::OK, "{}", resp.text());
        resp.json()
    };

    for method in [Method::PUT, Method::DELETE] {
        let told = change(&apps[0], method).await;
        assert_eq!(told["servers"][0]["server_id"], there, "{told}");
        assert_eq!(told["servers"][0]["ok"], true, "{told}");
        assert!(!told["problems"].to_string().contains("zm-b"), "{told}");
    }
    let seen = stub.seen();
    assert_eq!(seen.len(), 2);
    for request in &seen {
        assert_eq!(request.method, Method::POST);
        let path = format!("/api/v3{PROVIDER}/reload?server_id={there}");
        assert_eq!(request.path_and_query, path);
        assert!(request.headers.contains_key("authorization"));
        assert!(!String::from_utf8_lossy(&request.body).contains("sk-far"));
    }

    for app in &apps[1..] {
        for method in [Method::PUT, Method::DELETE] {
            let told = change(app, method).await;
            let problems = told["problems"].to_string();
            assert!(problems.contains("server 7391 (zm-b)"), "{told}");
        }
    }
    rig.finish().await;
}

/// What another server asks for after a change, and what a server does by itself
/// when nobody could tell it.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn workers_take_a_provider_changed_elsewhere() {
    let _one = VISION.lock().await;
    let rig = Rig::new("worker_vision_reload", |_| {}).await;
    install_plugins(&rig);
    install_vision(&rig);
    let provider = json!({"provider": "openai", "model": "eye", "api_key": "sk-old"});
    rig.send(Method::PUT, PROVIDER, provider).await;
    let row = zm_api::repo::zmnext_vision::provider(&rig.db).await;
    let row = row.unwrap().unwrap();
    let on = json!({"describe_events": true, "review_events": false});
    let switches = format!("/monitors/{}/vision", rig.monitor);
    rig.send(Method::PUT, &switches, on).await;
    rig.enable().await;
    let describes = |p: &Value| stage(p, "describe_vlm").is_some();
    assert!(describes(&rig.pipeline(0).await));
    zm_api::service::vision::look_again(&rig.state)
        .await
        .unwrap();

    zm_api::repo::zmnext_vision::delete_provider(&rig.db)
        .await
        .unwrap();
    let path = format!("{PROVIDER}/reload");
    let told = rig.send(Method::POST, &path, json!({})).await;
    assert_eq!(told["workers"], 1, "{told}");
    assert!(!describes(&rig.pipeline(1).await));

    zm_api::repo::zmnext_vision::save_provider(&rig.db, row)
        .await
        .unwrap();
    zm_api::service::vision::look_again(&rig.state)
        .await
        .unwrap();
    assert!(describes(&rig.pipeline(2).await));
    // Nothing changed since.
    zm_api::service::vision::look_again(&rig.state)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(given(rig.dir.path(), 3).is_none());
    rig.send(Method::DELETE, PROVIDER, json!({})).await;
    rig.finish().await;
}

/// What the setting changes besides, and the real reason when a stage is left out.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn the_reasons_about_events_are_the_real_ones() {
    use zm_api::entity::{sea_orm_active_enums::Units, zones};
    let _one = VISION.lock().await;
    let rig = Rig::new("worker_vision_why", |_| {}).await;
    install_plugins(&rig);
    install_vision(&rig);
    let provider = json!({"provider": "local", "model": "eye"});
    rig.send(Method::PUT, PROVIDER, provider).await;
    let monitor = format!("/monitors/{}", rig.monitor);
    let second = json!({ "second_path": "rtsp://camera.invalid/sub" });
    rig.send(Method::PATCH, &monitor, second).await;
    let (status, body) = put_detection(&rig, json!({"stream_filter": [1]})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let switches = format!("{monitor}/vision");
    let on = |review: bool| json!({"describe_events": true, "review_events": review});
    rig.send(Method::PUT, &switches, on(false)).await;
    rig.enable().await;
    let problems = async || {
        let status = format!("{monitor}/zmnext");
        rig.send(Method::GET, &status, json!({})).await["problems"].clone()
    };
    let described = rig.pipeline(0).await;
    assert_eq!(detector(&described)["cfg"]["stream_filter"], json!([1]));
    assert_eq!(problems().await, json!([]));

    rig.send(Method::PUT, &switches, on(true)).await;
    let reviewed = rig.pipeline(1).await;
    assert_eq!(detector(&reviewed)["cfg"]["stream_filter"], json!([0]));
    let said = problems().await;
    assert_eq!(said.as_array().unwrap().len(), 1, "{said}");
    assert!(
        said[0].as_str().unwrap().contains("second stream"),
        "{said}"
    );

    let id = rig.add_zone("Privacy", "0,0 50,0 50,50 0,50").await;
    rig.pipeline(2).await;
    let unreadable = zones::ActiveModel {
        id: Set(id as u32),
        units: Set(Units::Percent),
        coords: Set("here".into()),
        ..Default::default()
    };
    unreadable.update(&rig.db).await.unwrap();
    rig.manager.restart_monitor(rig.monitor).await.unwrap();
    let blind = rig.pipeline(3).await;
    assert!(stage(&blind, "describe_vlm").is_none(), "{blind}");
    let said = problems().await;
    assert_eq!(said.as_array().unwrap().len(), 2, "{said}");
    let why = said[1].as_str().unwrap();
    assert!(why.contains("privacy zone"), "{said}");
    assert!(!why.contains("nothing is detected"), "{said}");
    forget_detection(&rig).await;
    rig.send(Method::DELETE, PROVIDER, json!({})).await;
    rig.finish().await;
}

async fn sql(db: &DatabaseConnection, text: &str) {
    db.execute_unprepared(text).await.unwrap();
}

fn hides(pipeline: &Value) -> bool {
    stage(pipeline, "privacy_mask").is_some()
}

/// What the worker was given last, once it is `right`.
async fn last_given(rig: &Rig, right: impl Fn(&Value) -> bool) -> Value {
    let mut last = Value::Null;
    for _ in 0..150 {
        let all = (0..).map_while(|n| given(rig.dir.path(), n));
        if let Some(now) = all.last() {
            last = now;
        }
        if right(&last) {
            return last;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the worker was last given {last}");
}

/// A database that can't say which engine a monitor runs on leaves it on the one it
/// has. A server that never knew starts none for a monitor with a privacy zone.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_monitor_keeps_its_engine_when_the_switch_cannot_be_read() {
    let own = common::isolated::IsolatedDb::create().await;
    let rig = Rig::on(own.connect().await, "worker_switch", |_| {}).await;
    rig.add_zone("Privacy", "0,0 50,0 50,50 0,50").await;
    rig.enable().await;
    rig.pipeline(0).await;
    let worker = format!("zm-core --monitor-id {}", rig.monitor);
    let zmc = format!("zmc -m {}", rig.monitor);
    let config = rig.state.config.daemon.clone();
    let fresh = || {
        let db = Arc::new(rig.db.clone());
        let mut manager = DaemonManager::with_database(config.clone(), None, db);
        let socks = rig.dir.path().to_string_lossy().into_owned();
        manager.set_zmnext(rig.state.config.zmnext.clone(), socks, Default::default());
        manager
    };

    for (away, back) in [
        (
            "RENAME TABLE zmnext_monitor TO away",
            "RENAME TABLE away TO zmnext_monitor",
        ),
        (
            "ALTER TABLE zmnext_monitor RENAME COLUMN enabled TO away",
            "ALTER TABLE zmnext_monitor RENAME COLUMN away TO enabled",
        ),
    ] {
        sql(&rig.db, away).await;
        let _ = rig.manager.restart_monitor(rig.monitor).await;
        let state = rig.manager.daemon_state(&worker).await;
        assert_eq!(state, Some(ProcessState::Running), "{away}");
        assert_eq!(rig.manager.daemon_state(&zmc).await, None, "{away}");
        let refused = rig.manager.start_daemon(&zmc, &[]).await.unwrap();
        assert!(refused.message.contains("zm-next"), "{}", refused.message);
        if away.starts_with("ALTER") {
            let unsure = fresh().start_monitor(rig.monitor).await;
            assert!(unsure.is_err(), "{unsure:?}");
        }
        sql(&rig.db, back).await;
    }
    zm_api::entity::zones::Entity::delete_many()
        .exec(&rig.db)
        .await
        .unwrap();
    sql(
        &rig.db,
        "ALTER TABLE zmnext_monitor RENAME COLUMN enabled TO away",
    )
    .await;
    // Nothing to hide, so zmc may record: it isn't installed here.
    let other = fresh().start_monitor(rig.monitor).await.unwrap();
    assert!(other.message.contains("zmc"), "{}", other.message);
    sql(
        &rig.db,
        "ALTER TABLE zmnext_monitor RENAME COLUMN away TO enabled",
    )
    .await;
    rig.finish().await;
}

/// A zone that can't be given to the worker yet is given later. The status says so
/// meanwhile, and the worker goes on.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_zone_is_applied_once_it_can_be() {
    let own = common::isolated::IsolatedDb::create().await;
    let rig = Rig::on(own.connect().await, "worker_later", |_| {}).await;
    rig.enable().await;
    rig.pipeline(0).await;
    let status = format!("/monitors/{}/zmnext", rig.monitor);
    let said = async || rig.send(Method::GET, &status, json!({})).await;

    rig.add_zone("Privacy", "0,0 50,0 50,50 0,50").await;
    sql(&rig.db, "RENAME TABLE Zones TO away").await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let waiting = said().await;
    assert_eq!(waiting["worker"]["state"], "running", "{waiting}");
    let problem = &waiting["problem_details"][0];
    let text = problem["text"].as_str().unwrap_or_default();
    assert!(text.contains("zones"), "{waiting}");
    assert_eq!(problem["stops_recording"], false);

    sql(&rig.db, "RENAME TABLE away TO Zones").await;
    last_given(&rig, hides).await;
    for _ in 0..30 {
        if said().await["problems"] == json!([]) {
            rig.finish().await;
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("{}", said().await);
}

/// Zones another program saved, or a server that can't reach this one, get to the
/// worker as well.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn zones_saved_elsewhere_reach_the_worker() {
    use zm_api::service::monitor_pipeline::look_at_zones;
    let own = common::isolated::IsolatedDb::create().await;
    let rig = Rig::on(own.connect().await, "worker_elsewhere", |_| {}).await;
    rig.enable().await;
    rig.pipeline(0).await;
    look_at_zones(&rig.state).await.unwrap();

    let door = json!({"name": "door", "type": "Privacy", "units": "Percent",
        "coords": "0,0 50,0 50,50 0,50"});
    let door = serde_json::from_value(door).unwrap();
    zm_api::repo::zones::create_for_monitor(&rig.db, rig.monitor, &door)
        .await
        .unwrap();
    look_at_zones(&rig.state).await.unwrap();
    last_given(&rig, hides).await;

    // Nothing new, also after a zone that went to the worker right away.
    let given_so_far = || (0..).map_while(|n| given(rig.dir.path(), n)).count();
    look_at_zones(&rig.state).await.unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    let before = given_so_far();
    rig.add_zone("Privacy", "60,60 90,60 90,90 60,90").await;
    let both = |p: &Value| p.to_string().contains("[60,60]");
    last_given(&rig, both).await;
    look_at_zones(&rig.state).await.unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(given_so_far(), before + 1);
    rig.finish().await;
}

/// A change of the provider that couldn't be given to the workers is given to them at
/// the next look.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_provider_is_told_until_it_worked() {
    use zm_api::service::vision::look_again;
    let own = common::isolated::IsolatedDb::create().await;
    let rig = Rig::on(own.connect().await, "worker_vision_later", |_| {}).await;
    install_plugins(&rig);
    install_vision(&rig);
    let provider = json!({"provider": "openai", "model": "eye", "api_key": "sk-old"});
    rig.send(Method::PUT, PROVIDER, provider).await;
    let on = json!({"describe_events": true, "review_events": false});
    let switches = format!("/monitors/{}/vision", rig.monitor);
    rig.send(Method::PUT, &switches, on).await;
    rig.enable().await;
    let describes = |p: &Value| stage(p, "describe_vlm").is_some();
    last_given(&rig, describes).await;
    look_again(&rig.state).await.unwrap();

    zm_api::repo::zmnext_vision::delete_provider(&rig.db)
        .await
        .unwrap();
    sql(&rig.db, "RENAME TABLE Monitors TO away").await;
    look_again(&rig.state).await.unwrap_err();
    sql(&rig.db, "RENAME TABLE away TO Monitors").await;
    look_again(&rig.state).await.unwrap();
    last_given(&rig, |p| !describes(p)).await;
    rig.finish().await;
}

/// A worker that takes long to start gets a zone that was saved meanwhile.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_zone_saved_while_a_worker_starts_is_not_lost() {
    let rig = Rig::new("worker_slow_start", |_| {}).await;
    let bin = rig.dir.path().join("zm-core");
    let script = std::fs::read_to_string(&bin).unwrap();
    let slow = script.replace("--help ] && exit 0", "--help ] && sleep 3 && exit 0");
    assert_ne!(slow, script);
    std::fs::write(&bin, slow).unwrap();
    let zone = async {
        tokio::time::sleep(Duration::from_millis(700)).await;
        rig.add_zone("Privacy", "0,0 50,0 50,50 0,50").await;
    };
    tokio::join!(rig.enable(), zone);
    last_given(&rig, hides).await;
    rig.finish().await;
}
