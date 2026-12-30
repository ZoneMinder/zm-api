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
use zm_api::cluster::Cluster;
use zm_api::configure::cluster::ClusterConfig;
use zm_api::entity::sea_orm_active_enums::{Orientation, Scheme, Units, ZoneType};
use zm_api::entity::{events, media_jobs, monitors, zones};
use zm_api::server::state::AppState;
use zm_api::service::media_job_store::{FileJobs, JobStore};
use zm_api::service::media_jobs::run_pending;
use zm_api::util::authz::{Level, UserPermissions};

const FAKE: &str = r##"#!/bin/sh
here=$(dirname "$0")
echo $$ > "$here/pid"
cat > "$here/job.json"
out=$(sed 's/.*"output_dir":"\([^"]*\)".*/\1/' "$here/job.json")
echo '{"event":"progress","stage":"scan","progress":0.25}'
echo 'a line that is not JSON'
if [ -e "$here/hang" ]; then exec sleep 300; fi
if [ -e "$here/write" ]; then
    i=0
    while :; do i=$((i + 1)); echo uncovered > "$out/frame-$i"; done
fi
if [ -e "$here/crash" ]; then exit 3; fi
if [ -e "$here/lock" ]; then rm "$out/input.mp4"; mkdir "$out/input.mp4"; fi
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
if [ -e "$here/late" ]; then exit 1; fi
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
        Self::with(table, |_| {}).await
    }

    async fn with(table: bool, adjust: impl FnOnce(&mut AppState)) -> Self {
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
        adjust(&mut state);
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
        self.tmp.path().join(format!("redacted/redact-{job}"))
    }

    /// Tell the script how to behave, or to stop that.
    fn flag(&self, name: &str, on: bool) {
        let flag = self.tmp.path().join(name);
        if on {
            std::fs::write(flag, "").unwrap();
        } else {
            std::fs::remove_file(flag).unwrap();
        }
    }

    /// Whether the last `zm-redact` is still there.
    fn alive(&self) -> bool {
        let pid = std::fs::read_to_string(self.tmp.path().join("pid")).unwrap();
        let pid = nix::unistd::Pid::from_raw(pid.trim().parse().unwrap());
        nix::sys::signal::kill(pid, None).is_ok()
    }

    async fn change_event(&self, change: impl FnOnce(&mut events::ActiveModel)) {
        let mut event = events::ActiveModel {
            id: Set(self.event),
            ..Default::default()
        };
        change(&mut event);
        event.update(&self.db).await.unwrap();
    }

    async fn change_monitor(&self, change: impl FnOnce(&mut monitors::ActiveModel)) {
        let mut monitor = monitors::ActiveModel {
            id: Set(self.monitor),
            ..Default::default()
        };
        change(&mut monitor);
        monitor.update(&self.db).await.unwrap();
    }

    async fn privacy_zone(&self, units: Units, coords: &str) {
        zones::ActiveModel {
            monitor_id: Set(self.monitor),
            name: Set("Neighbour".into()),
            r#type: Set(ZoneType::Privacy),
            units: Set(units),
            num_coords: Set(4),
            coords: Set(coords.into()),
            ..Default::default()
        }
        .insert(&self.db)
        .await
        .unwrap();
    }

    /// Ask for a job and let the queue start it.
    async fn running(&self, rest: &str, token: &str) -> (u64, tokio::task::JoinHandle<usize>) {
        let (status, job) = self.post(rest, token, &json!({"cover": ["people"]})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{job}");
        let queue = tokio::spawn({
            let state = self.state.clone();
            async move { run_pending(&state).await }
        });
        let id = job["id"].as_u64().unwrap();
        self.until(id, token, |job| job["progress"]["stage"] == "scan")
            .await;
        (id, queue)
    }

    async fn until(&self, id: u64, token: &str, ready: impl Fn(&Value) -> bool) -> Value {
        for _ in 0..400 {
            let r = self.app.get(&format!("/api/v3/jobs/{id}"), token).await;
            let job: Value = r.json();
            if ready(&job) {
                return job;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("job {id} never got there");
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
    s.privacy_zone(Units::Percent, "0,0 50,0 50,50 0,50").await;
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
        // It says it is done, and then its own last step goes wrong.
        ("late", "zm-redact ended without a result"),
    ] {
        s.flag(flag, true);
        let job = s.done("", &token, &ask).await;
        s.flag(flag, false);
        assert_eq!(job["status"], "failed", "{job}");
        assert!(job["error"].as_str().unwrap().contains(error), "{job}");
        assert!(job["result"].is_null() && job["expires_at"].is_null());
        let id = job["id"].as_u64().unwrap();
        assert!(!s.files(id).exists());
        let (status, _) = s.get(&format!("/{id}/video"), &token).await;
        assert_eq!(status, StatusCode::CONFLICT);
    }

    // A privacy zone that can't be placed would show what it hides.
    let (_, waiting) = s.post("", &token, &ask).await;
    s.privacy_zone(Units::Percent, "").await;
    let (status, body) = s.post("", &token, &ask).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(run_pending(&s.state).await, 1);
    let (_, job) = s.get(&format!("/{}", waiting["id"]), &token).await;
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
    // One that waits, and one that is busy writing pictures.
    for (flag, rest) in [("hang", "/preview"), ("write", "")] {
        s.flag(flag, true);
        let (id, queue) = s.running(rest, &token).await;
        let (_, now) = s.get(&format!("/{id}"), &token).await;
        assert_eq!(now["status"], "running", "{now}");
        assert_eq!(now["progress"], json!({"stage": "scan", "done": 0.25}));
        assert!(s.files(id).exists() && s.alive());

        let r = s.app.delete(&s.url(&format!("/{id}")), &token).await;
        assert_eq!(r.status(), StatusCode::NO_CONTENT, "{}", r.text());
        tokio::time::timeout(Duration::from_secs(20), queue)
            .await
            .expect("it stops")
            .unwrap();
        assert!(!s.alive(), "zm-redact goes on after its job");
        let (_, after) = s.get(&format!("/{id}"), &token).await;
        assert_eq!(after["status"], "cancelled", "{after}");
        assert!(after["progress"].is_null());
        assert!(!s.files(id).exists());
        s.flag(flag, false);
    }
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
    // Two days on, the preview has gone and the copy has not.
    finished(preview, 48).await.unwrap();
    finished(copy, 48).await.unwrap();
    let (status, _) = s.get(&format!("/{preview}/preview"), &token).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "expired, deleted yet or not");
    zm_api::service::redact::delete_expired(&s.state).await;
    assert!(!s.files(preview).exists());
    assert!(s.files(copy).exists());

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
    let ids = [
        s.done("", &boss, &ask).await["id"].clone(),
        s.done("/preview", &boss, &ask).await["id"].clone(),
    ];
    // What there is to see, for someone who may.
    let seen = [
        format!("/{}", ids[0]),
        format!("/{}/video", ids[0]),
        format!("/{}", ids[1]),
        format!("/{}/preview", ids[1]),
        format!("/{}/frames/frame-1.jpg", ids[1]),
    ];
    let allowed = viewer(4005);
    for rest in &seen {
        let r = s.app.get(&s.url(rest), &allowed).await;
        assert_eq!(r.status(), StatusCode::OK, "{rest}: {}", r.text());
    }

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
        for rest in &seen {
            let (got, body) = s.get(rest, token).await;
            assert_eq!(got, status, "{rest}: {body}");
        }
        for id in &ids {
            let r = s.app.delete(&s.url(&format!("/{id}")), token).await;
            assert_eq!(r.status(), status);
        }
    }

    // What one event has isn't found under another, which is there.
    let other = events::ActiveModel {
        monitor_id: Set(s.monitor),
        state_id: Set(1),
        name: Set("Other".into()),
        length: Set(Decimal::new(100, 2)),
        width: Set(640),
        height: Set(360),
        default_video: Set(String::new()),
        ..Default::default()
    }
    .insert(&s.db)
    .await
    .unwrap()
    .id;
    for rest in &seen {
        let url = format!("/api/v3/events/{other}/redactions{rest}");
        let r = s.app.get(&url, &boss).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND, "{rest}");
    }

    // An event that is still being recorded has no end to look for people in.
    s.change_event(|e| e.end_date_time = Set(None)).await;
    assert_eq!(s.post("", &boss, &ask).await.0, StatusCode::CONFLICT);

    // Without zm-next there is nothing to do it with.
    std::fs::remove_file(s.tmp.path().join("zm-redact")).unwrap();
    let now = zm_api::util::time::db_utc_now();
    s.change_event(|e| e.end_date_time = Set(Some(now))).await;
    assert_eq!(
        s.post("", &boss, &ask).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert!(Path::new(&s.recording()).exists());
}

/// ZoneMinder draws the zones on the turned picture, and a recording may be
/// stored turned or not. The copy must not cover the wrong place.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn privacy_zones_are_placed_on_this_recording_or_there_is_no_copy() {
    let s = Setup::new(true).await;
    let token = viewer(4001);
    let ask = json!({"cover": ["people"]});
    s.change_monitor(|m| {
        m.width = Set(640);
        m.height = Set(360);
        m.orientation = Set(Orientation::Rotate90);
    })
    .await;
    // Nothing has to be placed on this one.
    let job = s.done("", &token, &ask).await;
    assert_eq!(job["status"], "done", "{job}");

    s.privacy_zone(Units::Pixels, "0,0 319,0 319,359 0,359")
        .await;
    let refused = |why: &'static str| {
        let (s, token, ask) = (&s, &token, &ask);
        async move {
            for rest in ["", "/preview"] {
                let (status, body) = s.post(rest, token, ask).await;
                assert_eq!(status, StatusCode::CONFLICT, "{rest}: {body}");
                assert!(body.to_string().contains(why), "{rest}: {body}");
            }
        }
    };
    refused("turns or flips").await;
    s.change_monitor(|m| m.orientation = Set(Orientation::FlipVert))
        .await;
    refused("turns or flips").await;
    // The monitor was put right after it recorded this.
    s.change_monitor(|m| m.orientation = Set(Orientation::Rotate0))
        .await;
    s.change_event(|e| e.orientation = Set(Orientation::Rotate270))
        .await;
    refused("turns or flips").await;
    s.change_event(|e| e.orientation = Set(Orientation::Rotate0))
        .await;

    let job = s.done("", &token, &ask).await;
    assert_eq!(job["status"], "done", "{job}");
    let right = s.asked()["regions"][0][1][0].as_f64().unwrap();
    assert!((right - 50.0).abs() < 0.3, "{right}");

    // It changes while the job waits.
    let (_, job) = s.post("", &token, &ask).await;
    s.change_monitor(|m| m.orientation = Set(Orientation::FlipHori))
        .await;
    assert_eq!(run_pending(&s.state).await, 1);
    let (_, job) = s.get(&format!("/{}", job["id"]), &token).await;
    assert_eq!(job["status"], "failed", "{job}");
    assert!(job["error"].as_str().unwrap().contains("turns or flips"));
    s.change_monitor(|m| m.orientation = Set(Orientation::Rotate0))
        .await;

    // Pixels of a picture that has another size now.
    s.change_event(|e| {
        e.width = Set(1280);
        e.height = Set(720);
    })
    .await;
    refused("another size").await;
}

/// `[redact].dir` can point at a folder with other things in it.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn the_clean_up_leaves_what_zm_api_did_not_make() {
    let s = Setup::new(true).await;
    let token = superuser_token();
    let ask = json!({"cover": ["people"]});
    let make = |name: &str| {
        let dir = s.tmp.path().join("redacted").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("recording.mp4"), "theirs").unwrap();
        dir.join("recording.mp4")
    };
    let theirs = [make("999999"), make("redact-999999"), make("notes")];
    let first = s.done("", &token, &ask).await["id"].as_u64().unwrap();
    // Another zm-api, with jobs of its own, may use the same folder.
    let foreign = s.tmp.path().join("redacted/redact-888888");
    std::fs::create_dir_all(&foreign).unwrap();
    for file in std::fs::read_dir(s.files(first)).unwrap() {
        let file = file.unwrap();
        std::fs::write(foreign.join(file.file_name()), "somebody else").unwrap();
    }
    media_jobs::Entity::delete_by_id(first as u32)
        .exec(&s.db)
        .await
        .unwrap();
    zm_api::service::redact::delete_expired(&s.state).await;
    assert!(!s.files(first).exists(), "nobody has a record of it");
    assert!(foreign.join("redacted.mp4").exists());
    assert!(theirs.iter().all(|f| f.exists()), "{theirs:?}");
    // Long after that must have expired, nobody else is going to delete it.
    let long_ago = std::time::SystemTime::now() - Duration::from_secs(9 * 24 * 3600);
    std::fs::File::options()
        .write(true)
        .open(foreign.join(".zm-api-job"))
        .unwrap()
        .set_modified(long_ago)
        .unwrap();
    zm_api::service::redact::delete_expired(&s.state).await;
    assert!(!foreign.exists());
    assert!(theirs.iter().all(|f| f.exists()), "{theirs:?}");

    // Nor does a job make room for itself.
    let taken = make(&format!("redact-{}", first + 1));
    let job = s.done("", &token, &ask).await;
    assert_eq!(job["id"], first + 1);
    assert_eq!(job["status"], "failed", "{job}");
    assert!(taken.exists());
}

/// A restart leaves the files of the job it interrupts.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_job_that_ends_without_a_copy_leaves_no_files() {
    let s = Setup::new(true).await;
    let token = viewer(4001);
    s.flag("hang", true);
    let interrupted = || async {
        let (id, queue) = s.running("", &token).await;
        queue.abort();
        let _ = queue.await;
        std::fs::write(s.files(id).join("input.mp4"), "uncovered").unwrap();
        JobStore::Table.requeue_running(&s.db, None).await.unwrap();
        id
    };
    let id = interrupted().await;
    zm_api::service::redact::delete_expired(&s.state).await;
    assert!(s.files(id).exists(), "it is still wanted");
    let r = s.app.delete(&s.url(&format!("/{id}")), &token).await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    assert!(!s.files(id).exists());

    for status in ["cancelled", "failed"] {
        let id = interrupted().await;
        media_jobs::ActiveModel {
            id: Set(id as u32),
            status: Set(status.into()),
            ..Default::default()
        }
        .update(&s.db)
        .await
        .unwrap();
        zm_api::service::redact::delete_expired(&s.state).await;
        assert!(!s.files(id).exists(), "{status}");
    }
}

/// Whoever deletes an event wants it gone.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn nothing_outlives_its_event() {
    let s = Setup::new(true).await;
    let token = superuser_token();
    let preview = s.done("/preview", &token, &json!({})).await["id"].clone();
    let copy = s.done("", &token, &json!({"cover": ["people"]})).await["id"].clone();
    events::Entity::delete_by_id(s.event)
        .exec(&s.db)
        .await
        .unwrap();
    for rest in [
        format!("/{preview}/preview"),
        format!("/{preview}/frames/frame-1.jpg"),
        format!("/{copy}/video"),
        format!("/{copy}"),
    ] {
        let r = s.app.get(&s.url(&rest), &token).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND, "{rest}");
    }
    zm_api::service::redact::delete_expired(&s.state).await;
    for id in [preview, copy] {
        assert!(!s.files(id.as_u64().unwrap()).exists());
        // The record of who asked stays.
        let r = s.app.get(&format!("/api/v3/jobs/{id}"), &token).await;
        assert_eq!(r.status(), StatusCode::OK);
    }
}

/// Two servers with the events on shared storage: the one that was asked does the
/// work and keeps the files, and the other sends everyone there.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_copy_is_on_the_server_that_was_asked() {
    use common::cluster::{serve_router, server_row};
    let one = Setup::with(true, |state| {
        state.server_id = Some(1);
        state.cluster = Arc::new(Cluster::new(Some(1), &ClusterConfig::default(), 0, false));
    })
    .await;
    let _rows = (
        server_row(&one.db, 1, "one").await,
        server_row(&one.db, 2, "two").await,
    );
    let mut config = ClusterConfig::default();
    config
        .peers
        .insert("1".to_string(), serve_router(one.app.router()).await);
    let mut two = one.state.clone();
    two.server_id = Some(2);
    two.cluster = Arc::new(Cluster::new(Some(2), &config, 0, false));
    two.redactions = Default::default();
    let mut its_own = (*two.config).clone();
    its_own.redact.dir = one.tmp.path().join("redacted-two");
    two.config = Arc::new(its_own);
    let app_two = TestApp::from_state(two.clone());

    let token = viewer(4001);
    let (status, job) = one.post("/preview", &token, &json!({})).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert!(job["params"]["server_id"].is_null(), "{job}");
    assert_eq!(run_pending(&two).await, 0, "it is server 1's");
    assert_eq!(run_pending(&one.state).await, 1);
    let preview = &job["id"];
    for rest in ["", "/preview", "/frames/frame-1.jpg"] {
        let r = app_two
            .get(&one.url(&format!("/{preview}{rest}")), &token)
            .await;
        assert_eq!(r.status(), StatusCode::OK, "{rest}: {}", r.text());
    }
    // The copy needs the preview, so it is made where that is.
    let ask = json!({"cover": ["people"], "keep": [1], "preview_job_id": preview});
    let r = app_two.post_json(&one.url(""), &token, &ask).await;
    assert_eq!(r.status(), StatusCode::ACCEPTED, "{}", r.text());
    let copy = r.json::<Value>()["id"].clone();
    assert_eq!(run_pending(&two).await, 0);
    assert_eq!(run_pending(&one.state).await, 1);
    let video = one.url(&format!("/{copy}/video"));
    let r = app_two.get(&video, &token).await;
    assert_eq!(r.status(), StatusCode::OK, "{}", r.text());
    assert_eq!(&r.body[..], b"the redacted copy");

    // Its own jobs stay with server 2.
    let r = app_two
        .post_json(&one.url(""), &token, &json!({"cover": ["people"]}))
        .await;
    assert_eq!(r.status(), StatusCode::ACCEPTED);
    assert_eq!(run_pending(&one.state).await, 0);
    assert_eq!(run_pending(&two).await, 1);

    // How far it is, and stopping it, through either address of a job.
    one.flag("hang", true);
    let (running, queue) = one.running("", &token).await;
    let url = format!("/api/v3/jobs/{running}");
    let now: Value = app_two.get(&url, &token).await.json();
    assert_eq!(now["progress"]["stage"], "scan", "{now}");
    let r = app_two
        .delete(&one.url(&format!("/{running}")), &token)
        .await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT, "{}", r.text());
    tokio::time::timeout(Duration::from_secs(20), queue)
        .await
        .expect("it stops")
        .unwrap();
    assert_eq!(
        app_two.get(&url, &token).await.json::<Value>()["status"],
        "cancelled"
    );
}

/// A long redaction holds up neither the generated videos nor the clean-up.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn others_do_not_wait_for_a_redaction() {
    let s = Setup::new(true).await;
    let token = superuser_token();
    let old = s.done("", &token, &json!({"cover": ["people"]})).await["id"]
        .as_u64()
        .unwrap();
    media_jobs::Entity::delete_by_id(old as u32)
        .exec(&s.db)
        .await
        .unwrap();
    s.flag("hang", true);
    let (_, slow) = s.post("", &token, &json!({"cover": ["people"]})).await;
    let url = format!("/api/v3/events/{}/videos", s.event);
    let r = s.app.post_json(&url, &token, &json!({})).await;
    assert_eq!(r.status(), StatusCode::ACCEPTED);
    let video: Value = r.json();
    let worker = tokio::spawn(zm_api::service::media_jobs::worker(s.state.clone()));
    // The recording is no video, so it fails. That is all this needs to see.
    s.until(video["id"].as_u64().unwrap(), &token, |job| {
        job["status"] == "failed"
    })
    .await;
    s.until(slow["id"].as_u64().unwrap(), &token, |job| {
        job["progress"]["stage"] == "scan" && !s.files(old).exists()
    })
    .await;
    worker.abort();
}

#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_job_has_limits_of_time_and_space() {
    let s = Setup::with(false, |state| {
        let mut config = (*state.config).clone();
        config.redact.max_minutes = Some(0);
        state.config = Arc::new(config);
    })
    .await;
    let token = viewer(4001);
    s.flag("hang", true);
    let ask = json!({"cover": ["people"]});
    let job = tokio::time::timeout(Duration::from_secs(20), s.done("", &token, &ask))
        .await
        .expect("it stops");
    assert_eq!(job["status"], "failed", "{job}");
    assert!(
        job["error"].as_str().unwrap().contains("longer than"),
        "{job}"
    );
    assert!(!s.files(job["id"].as_u64().unwrap()).exists());

    // Three years of recording fit on no disk here.
    let s = Setup::new(false).await;
    s.change_event(|e| e.length = Set(Decimal::new(99_999_999, 0)))
        .await;
    let job = s.done("", &token, &ask).await;
    assert_eq!(job["status"], "failed", "{job}");
    assert!(
        job["error"].as_str().unwrap().contains("disk space"),
        "{job}"
    );
    assert!(!s.tmp.path().join("job.json").exists(), "it never started");
}

/// Events without a recording become one first, and that shows everybody.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn the_video_made_from_pictures_does_not_stay() {
    let s = Setup::new(false).await;
    let token = viewer(4001);
    s.change_event(|e| {
        e.default_video = Set(String::new());
        e.frames = Set(Some(5));
    })
    .await;
    for i in 1..=5u8 {
        image::RgbImage::from_pixel(64, 48, image::Rgb([i * 20, 100, 50]))
            .save(s.recording().with_file_name(format!("{i:05}-capture.jpg")))
            .unwrap();
    }
    let ask = json!({"cover": ["people"]});
    let job = s.done("", &token, &ask).await;
    assert_eq!(job["status"], "done", "{job}");
    let made = s.files(job["id"].as_u64().unwrap()).join("input.mp4");
    assert_eq!(s.asked()["input"], made.to_str().unwrap());
    assert!(!made.exists());

    // It can't be deleted.
    s.flag("lock", true);
    let job = s.done("", &token, &ask).await;
    assert_eq!(job["status"], "failed", "{job}");
    assert!(!s.files(job["id"].as_u64().unwrap()).exists());
}
