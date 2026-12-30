//! Redacted copies of recordings, through the media job queue.
//!
//! A shell script stands in for zm-next's `zm-redact`. It keeps the job it was
//! given and answers as the real one does.
//!
//! Requires the test database:
//!   APP_PROFILE=test-db cargo nextest run --test integration it_redactions:: --run-ignored all
#![cfg(unix)]

use crate::common;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::http::{header, Method, StatusCode};
use common::fixtures::{insert_monitor, insert_storage, unique_name};
use common::harness::{superuser_token, token_for, TestApp};
use common::isolated::IsolatedDb;
use rust_decimal::Decimal;
use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait, Set};
use serde_json::{json, Value};
use zm_api::entity::sea_orm_active_enums::{Scheme, Units, ZoneType};
use zm_api::entity::{events, media_jobs, zones};
use zm_api::server::state::AppState;
use zm_api::service::media_job_store::{FileJobs, JobStore};
use zm_api::service::media_jobs::run_pending;
use zm_api::util::authz::{Level, UserPermissions};

const FAKE: &str = r##"#!/bin/sh
here=$(dirname "$0")
cat > "$here/job.json"
out=$(sed 's/.*"output_dir":"\([^"]*\)".*/\1/' "$here/job.json")
echo '{"event":"progress","stage":"scan","progress":0.25}'
echo 'a line that is not JSON'
if [ -e "$here/hang" ]; then exec sleep 300; fi
if [ -e "$here/crash" ]; then exit 3; fi
if [ -e "$here/fail" ]; then
    echo half > "$out/redacted.mp4"
    echo '{"event":"error","message":"detect_onnx looked at none of the pictures"}'
    exit 1
fi
if grep -q '"task":"preview"' "$here/job.json"; then
    echo scan > "$out/scan.json"
    printf 'picture' > "$out/frame-1.jpg"
    echo '{"event":"done","result":{"frames":[{"file":"frame-1.jpg","seconds":1.5,"width":640,"height":360,"tracks":[{"number":1,"box":[10,20,5.5,30]}]}],"tracks":[{"number":1,"kind":"person","from_seconds":0.5,"to_seconds":4,"frames":["frame-1.jpg"]}],"seconds":10,"unchecked_frames":0,"models":{"objects":{"file":"m.onnx","sha256":"ab"}}}}'
else
    printf 'the redacted copy' > "$out/redacted.mp4"
    echo '{"event":"done","result":{"file":"redacted.mp4","bytes":17,"frames":250,"seconds":10,"frames_covered_in_part":100,"frames_covered_whole":2,"unchecked_frames":2,"kept":[{"number":1,"shown":0.93}],"plates_covered_by":null,"occupants_covered":true,"sound":false,"models":{"objects":{"file":"m.onnx","sha256":"ab"}}}}'
fi
"##;

struct Setup {
    state: AppState,
    app: TestApp,
    db: DatabaseConnection,
    tmp: tempfile::TempDir,
    monitor: u32,
    event: u64,
    _iso: IsolatedDb,
}

impl Setup {
    /// `table`: the queue is in zm-api's table, else in a file.
    async fn new(table: bool) -> Self {
        // `run_pending` runs every queued job, so the database is its own.
        let iso = IsolatedDb::create().await;
        let db = iso.connect().await;
        let tmp = tempfile::tempdir().unwrap();
        let mut state = AppState::for_test_with_db(iso.connect().await);
        if table {
            common::test_db::migrate_test_db(&db).await;
        } else {
            let file = FileJobs::load(tmp.path().join("media-jobs.json")).await;
            state.media_job_store =
                Arc::new(tokio::sync::OnceCell::new_with(Some(JobStore::File(file))));
        }
        let mut config = (*state.config).clone();
        config.zmnext.worker.binary = tmp.path().join("zm-core").to_string_lossy().into();
        config.zmnext.pipeline.model_path = "/models/worker.onnx".into();
        config.redact.dir = tmp.path().join("redacted");
        state.config = Arc::new(config);
        let fake = tmp.path().join("zm-redact");
        std::fs::write(&fake, FAKE).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();

        let monitor = insert_monitor(&db, "Redact").await.unwrap().id;
        let events_dir = tmp.path().join("events");
        let storage = insert_storage(&db, "Redact", events_dir.to_str().unwrap(), Scheme::Shallow)
            .await
            .unwrap();
        let now = zm_api::util::time::db_utc_now();
        let event = events::ActiveModel {
            monitor_id: Set(monitor),
            storage_id: Set(Some(storage.id)),
            scheme: Set(Scheme::Shallow),
            state_id: Set(1),
            name: Set(unique_name("Redact")),
            frames: Set(Some(250)),
            length: Set(Decimal::new(1000, 2)),
            width: Set(640),
            height: Set(360),
            default_video: Set("recording.mp4".into()),
            start_date_time: Set(Some(now)),
            end_date_time: Set(Some(now)),
            ..Default::default()
        }
        .insert(&db)
        .await
        .unwrap()
        .id;
        let dir = events_dir.join(monitor.to_string()).join(event.to_string());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("recording.mp4"), b"the recording").unwrap();
        Self {
            app: TestApp::from_state(state.clone()),
            state,
            db,
            tmp,
            monitor,
            event,
            _iso: iso,
        }
    }

    fn recording(&self) -> PathBuf {
        self.tmp.path().join(format!(
            "events/{}/{}/recording.mp4",
            self.monitor, self.event
        ))
    }

    /// What `zm-redact` was asked.
    fn asked(&self) -> Value {
        serde_json::from_slice(&std::fs::read(self.tmp.path().join("job.json")).unwrap()).unwrap()
    }

    fn files(&self, job: u64) -> PathBuf {
        self.tmp.path().join(format!("redacted/{job}"))
    }

    fn url(&self, rest: &str) -> String {
        format!("/api/v3/events/{}/redactions{rest}", self.event)
    }

    async fn post(&self, rest: &str, token: &str, body: &Value) -> (StatusCode, Value) {
        let r = self.app.post_json(&self.url(rest), token, body).await;
        (r.status(), serde_json::from_str(&r.text()).unwrap())
    }

    async fn get(&self, rest: &str, token: &str) -> (StatusCode, Value) {
        let r = self.app.get(&self.url(rest), token).await;
        (r.status(), serde_json::from_str(&r.text()).unwrap())
    }

    /// Ask, let the queue run, and give the finished job.
    async fn done(&self, rest: &str, token: &str, body: &Value) -> Value {
        let (status, job) = self.post(rest, token, body).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{job}");
        assert_eq!(job["status"], "queued");
        assert_eq!(run_pending(&self.state).await, 1);
        self.get(&format!("/{}", job["id"]), token).await.1
    }
}

fn viewer(uid: u32) -> String {
    token_for(
        uid,
        UserPermissions {
            events: Level::View,
            monitors: Level::View,
            ..Default::default()
        },
    )
}

/// `zm-redact` runs the model the workers have where they run it. It takes the
/// settings of zm-next's `detect_onnx`, which has no "auto".
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_copy_uses_the_hardware_the_workers_use() {
    let mut s = Setup::new(true).await;
    for (hw, software, objects) in [
        ("auto", true, json!({"ep": "cpu"})),
        ("cuda", true, json!({"ep": "cpu"})),
        ("cuda", false, json!({"ep": "cuda"})),
        ("vaapi", false, json!({"ep": "cpu"})),
        (
            "openvino",
            true,
            json!({"ep": "openvino", "openvino_device": "CPU"}),
        ),
    ] {
        let mut config = (*s.state.config).clone();
        config.zmnext.pipeline.detect_hw = hw.into();
        config.zmnext.pipeline.software_detect = software;
        s.state.config = Arc::new(config);
        s.app = TestApp::from_state(s.state.clone());
        let job = s.done("/preview", &viewer(4001), &json!({})).await;
        assert_eq!(job["status"], "done", "{job}");
        let mut asked = s.asked()["objects"].clone();
        let model = asked.as_object_mut().unwrap().remove("model_path");
        assert_eq!(model, Some(json!("/models/worker.onnx")));
        assert_eq!(asked, objects, "{hw}");
    }
}

async fn preview_then_copy(table: bool) {
    let s = Setup::new(table).await;
    zones::ActiveModel {
        monitor_id: Set(s.monitor),
        name: Set("Neighbour".into()),
        r#type: Set(ZoneType::Privacy),
        units: Set(Units::Percent),
        num_coords: Set(4),
        coords: Set("0,0 50,0 50,50 0,50".into()),
        ..Default::default()
    }
    .insert(&s.db)
    .await
    .unwrap();
    // Someone who may only watch.
    let token = viewer(4001);

    let job = s.done("/preview", &token, &json!({})).await;
    assert_eq!(job["status"], "done", "{job}");
    assert_eq!(job["kind"], "redact_preview");
    let preview = job["id"].as_u64().unwrap();
    let asked = s.asked();
    assert_eq!(asked["task"], "preview");
    assert_eq!(asked["input"], s.recording().to_str().unwrap());
    assert_eq!(asked["objects"]["model_path"], "/models/worker.onnx");
    assert_eq!(
        asked["regions"],
        json!([[[0, 0], [50, 0], [50, 50], [0, 50]]])
    );
    let (status, found) = s.get(&format!("/{preview}/preview"), &token).await;
    assert_eq!(status, StatusCode::OK, "{found}");
    assert_eq!(found["tracks"][0]["number"], 1);
    assert_eq!(found["tracks"][0]["frames"], json!(["frame-1.jpg"]));
    assert_eq!(found["frames"][0]["name"], "frame-1.jpg");
    assert_eq!(
        found["frames"][0]["tracks"][0]["box"],
        json!([10.0, 20.0, 5.5, 30.0])
    );
    let r = s
        .app
        .get(&s.url(&format!("/{preview}/frames/frame-1.jpg")), &token)
        .await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(&r.body[..], b"picture");
    for name in ["scan.json", "..%2F..%2Fjob.json"] {
        let url = s.url(&format!("/{preview}/frames/{name}"));
        let r = s.app.get(&url, &token).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND, "{name}");
    }

    for (bad, why) in [
        (json!({}), "nothing to cover"),
        (json!({"cover": []}), "nothing to cover"),
        (json!({"cover": ["dogs"]}), "no such thing"),
        (json!({"cover": ["people"], "keep": [1]}), "whose numbers?"),
        (
            json!({"cover": ["people"], "keep": [9], "preview_job_id": preview}),
            "no number 9",
        ),
        (json!({"cover": ["people"], "blur": true}), "unknown option"),
    ] {
        let r = s.app.post_json(&s.url(""), &token, &bad).await;
        assert!(r.status().is_client_error(), "{why}: {}", r.text());
    }

    let ask = json!({"cover": ["people", "plates"], "keep": [1], "preview_job_id": preview});
    let job = s.done("", &token, &ask).await;
    assert_eq!(job["status"], "done", "{job}");
    let id = job["id"].as_u64().unwrap();
    let asked = s.asked();
    assert_eq!(asked["task"], "export");
    assert_eq!(asked["cover"], json!(["people", "plates"]));
    assert_eq!(asked["keep"], json!([1]));
    assert_eq!(asked["style"], "solid");
    assert_eq!(asked["sound"], false);
    assert_eq!(
        asked["scan_file"],
        s.files(preview).join("scan.json").to_str().unwrap()
    );
    assert_eq!(asked["regions"].as_array().unwrap().len(), 1);

    // The job says who asked, when, what was covered and with which model.
    assert_eq!(job["created_by"], 4001);
    assert_eq!(job["params"]["requested_by"], "harness-tester");
    assert_eq!(job["params"]["cover"], json!(["people", "plates"]));
    assert!(job["params"]["result"].is_null(), "it is in `result`");
    for time in ["created_at", "started_at", "finished_at", "expires_at"] {
        assert!(job[time].is_string(), "{time}: {job}");
    }
    assert_eq!(job["result"]["models"]["objects"]["sha256"], "ab");
    assert_eq!(job["result"]["frames_covered_whole"], 2);
    assert_eq!(job["result"]["kept"], json!([{"number": 1, "shown": 0.93}]));
    assert_eq!(job["result"]["privacy_zones"], 1);
    let notice = job["result"]["notice"].as_str().unwrap();
    assert!(
        notice.contains("Watch this copy") && notice.contains("building"),
        "{notice}"
    );
    let listed: Value = s
        .app
        .get(&format!("/api/v3/jobs/{id}"), &token)
        .await
        .json();
    assert_eq!(listed, job, "the queue says the same");

    let video = s.url(&format!("/{id}/video"));
    let r = s.app.get(&video, &token).await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(&r.body[..], b"the redacted copy");
    assert_eq!(
        r.headers[header::CONTENT_DISPOSITION],
        format!("attachment; filename=\"event-{}-redacted.mp4\"", s.event)
    );
    let r = s
        .app
        .request(Method::GET, &video)
        .bearer(&token)
        .header("Range", "bytes=4-11")
        .send()
        .await;
    assert_eq!(r.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(&r.body[..], b"redacted");

    assert_eq!(
        std::fs::read(s.recording()).unwrap(),
        b"the recording",
        "the recording is as it was"
    );
    let beside: Vec<_> = std::fs::read_dir(s.recording().parent().unwrap())
        .unwrap()
        .collect();
    assert_eq!(beside.len(), 1, "nothing was put beside it");

    // Another viewer may watch the copy, as they may the event, but not delete it.
    let other = viewer(4002);
    assert_eq!(s.app.get(&video, &other).await.status(), StatusCode::OK);
    let one = s.url(&format!("/{id}"));
    assert_eq!(
        s.app.delete(&one, &other).await.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        s.app.delete(&one, &token).await.status(),
        StatusCode::NO_CONTENT
    );
    assert!(!s.files(id).exists());
    assert_eq!(
        s.app.get(&one, &token).await.status(),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_preview_then_a_copy_with_the_queue_in_a_table() {
    preview_then_copy(true).await;
}

#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_preview_then_a_copy_with_the_queue_in_a_file() {
    preview_then_copy(false).await;
}

#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_failed_job_leaves_no_copy() {
    let s = Setup::new(false).await;
    let token = superuser_token();
    let ask = json!({"cover": ["people"]});
    for (flag, error) in [
        ("fail", "detect_onnx looked at none of the pictures"),
        ("crash", "zm-redact ended without a result"),
    ] {
        let flag = s.tmp.path().join(flag);
        std::fs::write(&flag, "").unwrap();
        let job = s.done("", &token, &ask).await;
        std::fs::remove_file(&flag).unwrap();
        assert_eq!(job["status"], "failed", "{job}");
        assert!(job["error"].as_str().unwrap().contains(error), "{job}");
        assert!(job["result"].is_null() && job["expires_at"].is_null());
        let id = job["id"].as_u64().unwrap();
        assert!(!s.files(id).exists());
        let (status, _) = s.get(&format!("/{id}/video"), &token).await;
        assert_eq!(status, StatusCode::CONFLICT);
    }

    // A privacy zone that can't be placed would show what it hides.
    zones::ActiveModel {
        monitor_id: Set(s.monitor),
        name: Set("Broken".into()),
        r#type: Set(ZoneType::Privacy),
        units: Set(Units::Percent),
        coords: Set(String::new()),
        ..Default::default()
    }
    .insert(&s.db)
    .await
    .unwrap();
    let job = s.done("", &token, &ask).await;
    assert_eq!(job["status"], "failed", "{job}");
    assert!(
        job["error"].as_str().unwrap().contains("privacy zone"),
        "{job}"
    );
}

#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_running_job_says_how_far_it_is_and_can_be_stopped() {
    let s = Setup::new(false).await;
    let token = viewer(4001);
    std::fs::write(s.tmp.path().join("hang"), "").unwrap();
    let (_, job) = s.post("/preview", &token, &json!({})).await;
    let one = format!("/{}", job["id"]);
    let queue = tokio::spawn({
        let state = s.state.clone();
        async move { run_pending(&state).await }
    });
    let mut now = Value::Null;
    for _ in 0..200 {
        now = s.get(&one, &token).await.1;
        if now["progress"]["stage"] == "scan" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(now["status"], "running", "{now}");
    assert_eq!(now["progress"], json!({"stage": "scan", "done": 0.25}));
    assert!(s.files(job["id"].as_u64().unwrap()).exists());

    let r = s.app.delete(&s.url(&one), &token).await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT, "{}", r.text());
    tokio::time::timeout(Duration::from_secs(20), queue)
        .await
        .expect("it stops")
        .unwrap();
    let (_, after) = s.get(&one, &token).await;
    assert_eq!(after["status"], "cancelled", "{after}");
    assert!(after["progress"].is_null());
    assert!(!s.files(job["id"].as_u64().unwrap()).exists());
}

#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn the_files_expire_and_the_record_stays() {
    let s = Setup::new(true).await;
    let token = superuser_token();
    let preview = s.done("/preview", &token, &json!({})).await;
    let copy = s.done("", &token, &json!({"cover": ["faces"]})).await;
    let (preview, copy) = (
        preview["id"].as_u64().unwrap(),
        copy["id"].as_u64().unwrap(),
    );
    let ago = |hours: i64| {
        let t = jiff::Timestamp::now() - jiff::SignedDuration::from_hours(hours);
        zm_api::util::time::db_datetime(zm_api::util::time::utc_civil(t))
    };
    let finished = |id: u64, hours: i64| {
        media_jobs::ActiveModel {
            id: Set(id as u32),
            finished_at: Set(Some(ago(hours))),
            ..Default::default()
        }
        .update(&s.db)
    };
    let stray = s.tmp.path().join("redacted/999999");
    std::fs::create_dir_all(&stray).unwrap();
    let other = s.tmp.path().join("redacted/notes");
    std::fs::create_dir_all(&other).unwrap();

    // Two days on, the preview has gone and the copy has not.
    finished(preview, 48).await.unwrap();
    finished(copy, 48).await.unwrap();
    let (status, _) = s.get(&format!("/{preview}/preview"), &token).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "expired, deleted yet or not");
    zm_api::service::redact::delete_expired(&s.state).await;
    assert!(!s.files(preview).exists() && !stray.exists());
    assert!(s.files(copy).exists() && other.exists());

    finished(copy, 24 * 7 + 1).await.unwrap();
    zm_api::service::redact::delete_expired(&s.state).await;
    assert!(!s.files(copy).exists());
    let (status, job) = s.get(&format!("/{copy}"), &token).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(job["params"]["requested_by"], "harness-tester");
    assert_eq!(job["result"]["models"]["objects"]["file"], "m.onnx");

    // A copy can't be made from a preview that has gone.
    let ask = json!({"cover": ["people"], "preview_job_id": preview});
    assert_eq!(s.post("", &token, &ask).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn only_for_events_the_caller_may_see() {
    let s = Setup::new(true).await;
    let ask = json!({"cover": ["people"]});
    let boss = superuser_token();
    let id = s.done("", &boss, &ask).await["id"].clone();

    common::fixtures::insert_user_with_id(&s.db, 4003, "Redact")
        .await
        .unwrap();
    common::fixtures::grant_monitor_permission(
        &s.db,
        s.monitor,
        4003,
        zm_api::entity::sea_orm_active_enums::Permission::None,
    )
    .await
    .unwrap();
    let barred = viewer(4003);
    let no_events = token_for(
        4004,
        UserPermissions {
            monitors: Level::View,
            ..Default::default()
        },
    );
    for (token, status) in [
        (&barred, StatusCode::NOT_FOUND),
        (&no_events, StatusCode::FORBIDDEN),
    ] {
        assert_eq!(s.post("", token, &ask).await.0, status);
        assert_eq!(s.post("/preview", token, &json!({})).await.0, status);
        for rest in ["", "/video", "/preview", "/frames/frame-1.jpg"] {
            let (got, body) = s.get(&format!("/{id}{rest}"), token).await;
            assert_eq!(got, status, "{rest}: {body}");
        }
        let r = s.app.delete(&s.url(&format!("/{id}")), token).await;
        assert_eq!(r.status(), status);
    }

    // The job of one event isn't found under another.
    let r = s
        .app
        .get(
            &format!("/api/v3/events/{}/redactions/{id}", s.event + 1),
            &boss,
        )
        .await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);

    // An event that is still being recorded has no end to look for people in.
    events::Entity::update(events::ActiveModel {
        id: Set(s.event),
        end_date_time: Set(None),
        ..Default::default()
    })
    .exec(&s.db)
    .await
    .unwrap();
    assert_eq!(s.post("", &boss, &ask).await.0, StatusCode::CONFLICT);

    // Without zm-next there is nothing to do it with.
    std::fs::remove_file(s.tmp.path().join("zm-redact")).unwrap();
    events::Entity::update(events::ActiveModel {
        id: Set(s.event),
        end_date_time: Set(Some(zm_api::util::time::db_utc_now())),
        ..Default::default()
    })
    .exec(&s.db)
    .await
    .unwrap();
    assert_eq!(
        s.post("", &boss, &ask).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert!(Path::new(&s.recording()).exists());
}
