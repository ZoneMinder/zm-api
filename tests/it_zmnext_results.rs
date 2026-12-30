//! What zm-next's analysis stages find, from the worker's socket to the API:
//! plates, speeds, faces, descriptions and reviews.
//!
//! `fixtures/zmnext-results.bin` is what zm-next's own `WorkerLink` (commit
//! ffca19e) wrote for one of each event, so these tests read the real bytes.
//!
//!   APP_PROFILE=test-db cargo test --test integration it_zmnext_results:: -- --include-ignored

use crate::common;

use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use common::fixtures::{
    cleanup_monitor_permissions, grant_monitor_permission, insert_monitor, insert_user_with_id,
    unique_name, RowGuard,
};
use common::harness::{superuser_token, token_for, TestApp};
use common::isolated::IsolatedDb;
use common::test_db::{get_test_db, migrate_test_db};
use jiff::{SignedDuration, Timestamp};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, PaginatorTrait, QueryFilter,
    QueryOrder, Set,
};
use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;
use zm_api::configure::zmnext::ResultsConfig;
use zm_api::entity::sea_orm_active_enums::{Permission, Recording};
use zm_api::entity::{
    events, frames, monitors, zmnext_face, zmnext_monitor, zmnext_plate, zmnext_review,
    zmnext_speed,
};
use zm_api::repo::zmnext_results::utc_column;
use zm_api::server::state::{live_services, AppState, LiveServices};
use zm_api::service::zmnext::results;
use zm_api::streaming::source::protocol::{
    build_control_message, EVENT_RECORDING_OPENING, MSG_TYPE_WORKER_HELLO,
};
use zm_api::util::authz::{Level, UserPermissions};
use zm_api::util::{datetime_to_utc, utc_to_datetime};

const FIXTURE: &[u8] = include_bytes!("fixtures/zmnext-results.bin");
const MSG_TYPE_EVENT: u8 = 0x06;
const HEADER: usize = 24;
const TLV_WALL_CLOCK: u8 = 0x01;
const TLV_MESSAGE: u8 = 0x02;
const TLV_JSON_DETAIL: u8 = 0x10;

/// When the worker sent each event of the fixture, in seconds of its stream's
/// clock, which starts at 1000 there. zm-next sends a plate three seconds after
/// the vehicle has gone, and a review when its model is done.
const SENT: [f64; 19] = [
    0.0, 0.0, 0.2, 0.4, 0.5, 1.0, 1.1, 2.0, 5.0, 5.1, 5.2, 6.0, 7.0, 9.5, 9.6, 9.7, 9.8, 9.9, 10.0,
];
const LAST_SENT: f64 = 10.1;
const STREAM_START: i64 = 1000;

fn after(base: Timestamp, seconds: f64) -> Timestamp {
    base + SignedDuration::from_micros((seconds * 1e6) as i64)
}

/// The fixture's messages, as if its stream had started at `base`.
fn recorded(base: Timestamp) -> Vec<Vec<u8>> {
    let mut sent = SENT.into_iter().chain([LAST_SENT]);
    let mut rest = FIXTURE;
    let mut out = Vec::new();
    while !rest.is_empty() {
        let length = u32::from_le_bytes(rest[..4].try_into().unwrap()) as usize + 4;
        let (message, tail) = rest.split_at(length);
        let mut message = message.to_vec();
        if message[5] == MSG_TYPE_EVENT {
            assert_eq!(message[HEADER + 2], TLV_WALL_CLOCK);
            let at = after(base, sent.next().expect("a time for each event"));
            message[HEADER + 5..HEADER + 13]
                .copy_from_slice(&(at.as_microsecond() as u64).to_le_bytes());
        }
        out.push(message);
        rest = tail;
    }
    assert_eq!(sent.next(), None);
    out
}

/// A worker on a monitor's stream socket, and zm-api's side of it as
/// `AppState::new` builds it: the source router and the ingest task.
struct Worker {
    db: DatabaseConnection,
    monitor: u32,
    socket: tokio::net::UnixStream,
    _services: LiveServices,
    _dir: tempfile::TempDir,
    _rows: RowGuard,
}

impl Worker {
    /// `quiet` closes an event with no recording after that many seconds.
    async fn start(label: &str, recording: Recording, quiet: u64) -> Self {
        let db = get_test_db().await.expect("test database");
        migrate_test_db(&db).await;
        let monitor = insert_monitor(&db, label).await.unwrap().id;
        let rows = monitor_guard(monitor);
        monitors::ActiveModel {
            id: Set(monitor),
            recording: Set(recording),
            ..Default::default()
        }
        .update(&db)
        .await
        .unwrap();

        let dir = tempfile::tempdir().unwrap();
        let mut config = (*AppState::for_test_with_db(db.clone()).config).clone();
        config.zmnext.enabled = true;
        config.zmnext.ingest.idle_finalize_seconds = quiet;
        config.streaming.enabled = true;
        config.streaming.zoneminder.socks_path = dir.path().to_string_lossy().into_owned();
        let listener =
            tokio::net::UnixListener::bind(dir.path().join(format!("stream_{monitor}.sock")))
                .unwrap();
        let now = zm_api::util::time::utc_now();
        zm_api::repo::zmnext_monitor::set_enabled(&db, monitor, true, now)
            .await
            .unwrap();
        let services = live_services(&config, &Arc::new(db.clone()), &None, &Default::default());
        let (socket, _) = tokio::time::timeout(Duration::from_secs(20), listener.accept())
            .await
            .expect("zm-api connects")
            .unwrap();
        let mut worker = Worker {
            db,
            monitor,
            socket,
            _services: services,
            _dir: dir,
            _rows: rows,
        };
        let hello = json!({
            "protocol": {"canonical": 1, "control": 1},
            "zm_next": {"version": "0.1.0", "commit": "ffca19e"},
            "monitor_id": monitor, "state": "running", "plugins": [], "control_peer": true,
        });
        worker
            .write(&build_control_message(
                MSG_TYPE_WORKER_HELLO,
                0,
                hello.to_string().as_bytes(),
            ))
            .await;
        worker
    }

    async fn write(&mut self, message: &[u8]) {
        self.socket.write_all(message).await.unwrap();
    }

    async fn replay(&mut self, base: Timestamp) {
        for message in recorded(base) {
            self.write(&message).await;
        }
    }

    /// Any event that has no code of its own, as `WorkerLink` sends it.
    async fn send(&mut self, sent: Timestamp, event: Value) {
        self.send_as(0, TLV_MESSAGE, sent, event).await;
    }

    /// Start a recording, whose event stays open.
    async fn record(&mut self, at: Timestamp) {
        let event = json!({"clip_token": "t", "trigger": "continuous"});
        self.send_as(EVENT_RECORDING_OPENING, TLV_JSON_DETAIL, at, event)
            .await;
    }

    async fn send_as(&mut self, code: u16, tag: u8, sent: Timestamp, event: Value) {
        let text = event.to_string();
        let mut payload = code.to_le_bytes().to_vec();
        payload.push(TLV_WALL_CLOCK);
        payload.extend(8u16.to_le_bytes());
        payload.extend((sent.as_microsecond() as u64).to_le_bytes());
        payload.push(tag);
        payload.extend((text.len() as u16).to_le_bytes());
        payload.extend(text.as_bytes());
        self.write(&build_control_message(MSG_TYPE_EVENT, 1, &payload))
            .await;
    }

    /// Tell zm-api what the stream's clock says: `pts` seconds at `at`.
    async fn tick(&mut self, at: Timestamp, pts: i64) {
        let event = json!({"type": "tracked_detection", "stream_id": 0,
            "pts_usec": pts * 1_000_000, "detections": []});
        self.send(at, event).await;
    }

    async fn events(&self) -> Vec<events::Model> {
        events::Entity::find()
            .filter(events::Column::MonitorId.eq(self.monitor))
            .order_by_asc(events::Column::Id)
            .all(&self.db)
            .await
            .unwrap()
    }

    /// Wait until zm-api has kept `want` descriptions and reviews: it handles
    /// events in order, so what came before them is done too.
    async fn reviews(&self, want: usize) -> Vec<zmnext_review::Model> {
        let mut found = Vec::new();
        for _ in 0..100 {
            found = zmnext_review::Entity::find()
                .filter(zmnext_review::Column::MonitorId.eq(self.monitor))
                .order_by_asc(zmnext_review::Column::Id)
                .all(&self.db)
                .await
                .unwrap();
            if found.len() >= want {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(found.len(), want, "{found:?}");
        found
    }

    /// Send a review nobody looks at and wait for it, so that everything sent
    /// before it is written.
    async fn settle(&mut self, sent: Timestamp, already: usize) {
        self.send(
            sent,
            json!({"type": "reasoning", "mode": "single", "stream_id": 0,
                   "track_id": 0, "text": "marker"}),
        )
        .await;
        self.reviews(already + 1).await;
    }
}

/// Removes a monitor and everything these tests make for it.
fn monitor_guard(id: u32) -> RowGuard {
    RowGuard::new(
        format!("Monitors#{id} and its rows"),
        move |db| async move {
            let _ = zmnext_plate::Entity::delete_many()
                .filter(zmnext_plate::Column::MonitorId.eq(id))
                .exec(&db)
                .await;
            let _ = zmnext_speed::Entity::delete_many()
                .filter(zmnext_speed::Column::MonitorId.eq(id))
                .exec(&db)
                .await;
            let _ = zmnext_face::Entity::delete_many()
                .filter(zmnext_face::Column::MonitorId.eq(id))
                .exec(&db)
                .await;
            let _ = zmnext_review::Entity::delete_many()
                .filter(zmnext_review::Column::MonitorId.eq(id))
                .exec(&db)
                .await;
            let _ = zmnext_monitor::Entity::delete_by_id(id).exec(&db).await;
            let ids: Vec<u64> = events::Entity::find()
                .filter(events::Column::MonitorId.eq(id))
                .all(&db)
                .await
                .map(|rows| rows.into_iter().map(|e| e.id).collect())
                .unwrap_or_default();
            let _ = frames::Entity::delete_many()
                .filter(frames::Column::EventId.is_in(ids))
                .exec(&db)
                .await;
            let _ = events::Entity::delete_many()
                .filter(events::Column::MonitorId.eq(id))
                .exec(&db)
                .await;
            let _ = monitors::Entity::delete_by_id(id).exec(&db).await;
        },
    )
}

/// Whole seconds, as the columns keep.
fn ago(seconds: i64) -> Timestamp {
    Timestamp::from_second(Timestamp::now().as_second() - seconds).unwrap()
}

async fn insert_event(
    db: &DatabaseConnection,
    monitor: u32,
    start: Timestamp,
    end: Option<Timestamp>,
) -> u64 {
    events::ActiveModel {
        monitor_id: Set(monitor),
        state_id: Set(1),
        name: Set(unique_name("results")),
        start_date_time: Set(Some(utc_to_datetime(start))),
        end_date_time: Set(end.map(utc_to_datetime)),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap()
    .id
}

fn plate(monitor: u32, event: Option<u64>, at: Timestamp, text: &str) -> zmnext_plate::ActiveModel {
    zmnext_plate::ActiveModel {
        event_id: Set(event),
        monitor_id: Set(monitor),
        stream_id: Set(0),
        occurred_at: Set(utc_column(at)),
        first_seen_at: Set(utc_column(at)),
        plate: Set((!text.is_empty()).then(|| text.to_string())),
        result: Set(if text.is_empty() {
            "unreadable".into()
        } else {
            "confident".into()
        }),
        visit: Set(1),
        confidence: Set(0.9),
        views: Set(9),
        plate_px: Set(90),
        direction: Set("left".into()),
        label: Set("car".into()),
        watchlisted: Set(false),
        ..Default::default()
    }
}

fn speed(monitor: u32, event: Option<u64>, at: Timestamp, kmh: f64) -> zmnext_speed::ActiveModel {
    zmnext_speed::ActiveModel {
        event_id: Set(event),
        monitor_id: Set(monitor),
        stream_id: Set(0),
        occurred_at: Set(utc_column(at)),
        kmh: Set(kmh),
        margin_kmh: Set(2.0),
        direction: Set("forward".into()),
        label: Set("car".into()),
        length_m: Set(4.5),
        distance_m: Set(18.0),
        frames: Set(30),
        ..Default::default()
    }
}

fn face(monitor: u32, event: Option<u64>, at: Timestamp, name: &str) -> zmnext_face::ActiveModel {
    zmnext_face::ActiveModel {
        event_id: Set(event),
        monitor_id: Set(monitor),
        stream_id: Set(0),
        occurred_at: Set(utc_column(at)),
        first_seen_at: Set(utc_column(at)),
        name: Set(name.to_string()),
        similarity: Set(0.8),
        frames: Set(1),
        ..Default::default()
    }
}

fn review(
    monitor: u32,
    event: Option<u64>,
    at: Timestamp,
    rating: Option<&str>,
    summary: &str,
) -> zmnext_review::ActiveModel {
    zmnext_review::ActiveModel {
        event_id: Set(event),
        monitor_id: Set(monitor),
        stream_id: Set(0),
        occurred_at: Set(utc_column(at)),
        kind: Set("review".into()),
        rating: Set(rating.map(str::to_string)),
        summary: Set(summary.to_string()),
        label: Set("person".into()),
        mode: Set("single".into()),
        model: Set("m".into()),
        provider: Set("local".into()),
        ..Default::default()
    }
}

/// One of each on a monitor.
async fn insert_one_of_each(
    db: &DatabaseConnection,
    monitor: u32,
    event: Option<u64>,
    at: Timestamp,
) {
    plate(monitor, event, at, "KX51ABC")
        .insert(db)
        .await
        .unwrap();
    speed(monitor, event, at, 50.0).insert(db).await.unwrap();
    face(monitor, event, at, "Ada").insert(db).await.unwrap();
    review(monitor, event, at, None, "A fox.")
        .insert(db)
        .await
        .unwrap();
}

/// How many rows a monitor has in each of the four tables.
async fn counts(db: &DatabaseConnection, monitor: u32) -> [u64; 4] {
    [
        zmnext_plate::Entity::find()
            .filter(zmnext_plate::Column::MonitorId.eq(monitor))
            .count(db)
            .await
            .unwrap(),
        zmnext_speed::Entity::find()
            .filter(zmnext_speed::Column::MonitorId.eq(monitor))
            .count(db)
            .await
            .unwrap(),
        zmnext_face::Entity::find()
            .filter(zmnext_face::Column::MonitorId.eq(monitor))
            .count(db)
            .await
            .unwrap(),
        zmnext_review::Entity::find()
            .filter(zmnext_review::Column::MonitorId.eq(monitor))
            .count(db)
            .await
            .unwrap(),
    ]
}

async fn get(app: &TestApp, path: &str, token: &str) -> Value {
    let response = app.get(path, token).await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "{path}: {}",
        response.text()
    );
    response.json()
}

/// One field of each item of a list.
async fn listed(app: &TestApp, path: &str, field: &str) -> Vec<Value> {
    let page = get(app, path, &superuser_token()).await;
    let items = page["items"].as_array().unwrap();
    items.iter().map(|i| i[field].clone()).collect()
}

/// `value` as a time, a second either way: the columns keep whole seconds.
fn assert_time(value: &Value, want: Timestamp) {
    let text = value.as_str().unwrap();
    assert!(text.ends_with('Z'), "{text} isn't in UTC");
    let got: Timestamp = text.parse().unwrap();
    let off = got.duration_since(want).abs();
    assert!(
        off <= SignedDuration::from_secs(1),
        "{got} should be {want}"
    );
}

#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn what_a_worker_finds_can_be_read_from_the_api() {
    let mut worker = Worker::start("results_all", Recording::OnMotion, 0).await;
    let base = ago(60);
    worker.replay(base).await;
    worker.reviews(5).await;

    // ZoneMinder's own screen shows the last description. Notes are written
    // after the review is.
    let last = Some("A silver car turns into the driveway.");
    let mut events = worker.events().await;
    for _ in 0..100 {
        if events[0].notes.as_deref() == last {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        events = worker.events().await;
    }
    assert_eq!(events.len(), 1, "results open no event of their own");
    let event = &events[0];
    assert_eq!(event.notes.as_deref(), last);

    let app = TestApp::spawn().await;
    let path = format!("/api/v3/events/{}/results", event.id);
    let found = get(&app, &path, &superuser_token()).await;
    assert_eq!(found["event_id"], event.id);
    assert_eq!(found["monitor_id"], worker.monitor);

    let plates = found["plates"].as_array().unwrap();
    assert_eq!(
        plates.len(),
        2,
        "the doubtful read was replaced: {plates:?}"
    );
    let sure = &plates[0];
    assert_eq!(sure["plate"], "1AB2CD");
    assert_eq!(sure["result"], "confident");
    assert_eq!(sure["watchlisted"], true);
    assert_eq!(sure["direction"], "towards");
    assert_eq!(sure["track_id"], 11);
    assert_eq!(
        (sure["views"].as_u64(), sure["plate_px"].as_u64()),
        (Some(21), Some(118))
    );
    assert_time(&sure["occurred_at"], after(base, 6.5));
    assert_time(&sure["first_seen_at"], after(base, 6.0));
    assert_eq!(plates[1]["plate"], Value::Null);
    assert_eq!(plates[1]["result"], "unreadable");

    let speeds = found["speeds"].as_array().unwrap();
    assert_eq!(speeds.len(), 2);
    assert_eq!(speeds[0]["kmh"], 47.3);
    assert_eq!(speeds[0]["margin_kmh"], 1.6);
    assert_eq!(speeds[0]["limit_kmh"], 40.0);
    assert_eq!(speeds[0]["over_limit"], true);
    assert_time(&speeds[0]["occurred_at"], after(base, 1.8));
    assert_eq!(speeds[1]["label"], "truck");
    assert_eq!(speeds[1]["direction"], "reverse");
    assert_eq!(speeds[1]["over_limit"], Value::Null, "no limit was set");

    let faces = found["faces"].as_array().unwrap();
    assert_eq!(faces.len(), 1, "one sighting, and nobody unknown");
    assert_eq!(faces[0]["name"], "Ada");
    assert_eq!(faces[0]["similarity"], 0.81);
    assert_eq!(faces[0]["frames"], 2);

    let mut reviews = found["reviews"].as_array().unwrap().clone();
    reviews.sort_by_key(|r| r["id"].as_u64());
    let of = |field: &str| -> Vec<Value> { reviews.iter().map(|r| r[field].clone()).collect() };
    assert_eq!(
        of("kind"),
        ["review", "review", "review", "description", "description"]
    );
    assert_eq!(of("mode"), ["single", "montage", "narrative", "", ""]);
    assert_eq!(
        of("rating"),
        [
            Value::Null,
            json!("urgent"),
            Value::Null,
            Value::Null,
            Value::Null
        ]
    );
    assert_eq!(reviews[0]["track_id"], 7);
    assert_eq!(reviews[3]["summary"], "A quiet street with one parked car.");
    assert_time(&reviews[1]["occurred_at"], after(base, 0.9));

    // Nobody unknown got in by another way.
    let names = zmnext_face::Entity::find()
        .filter(zmnext_face::Column::MonitorId.eq(worker.monitor))
        .all(&worker.db)
        .await
        .unwrap();
    assert!(names.iter().all(|f| f.name == "Ada"), "{names:?}");
}

/// A plate comes three seconds after the car has gone, when its event may have
/// ended and another begun.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_late_result_goes_to_the_event_its_frame_is_in() {
    let mut worker = Worker::start("results_late", Recording::Always, 0).await;
    let (db, monitor) = (worker.db.clone(), worker.monitor);
    // One clock for the whole test, however long it takes.
    let now = ago(0);
    let ago = |seconds: i64| now - SignedDuration::from_secs(seconds);
    let first = insert_event(&db, monitor, ago(100), Some(ago(80))).await;
    worker.tick(ago(100), STREAM_START).await;
    worker
        .record(ago(79) + SignedDuration::from_millis(600))
        .await;

    let pass = |pts: f64, text: &str| {
        json!({"type": "plate_pass", "stream_id": 0, "pts_usec": ((STREAM_START as f64 + pts) * 1e6) as i64,
               "first_pts_usec": ((STREAM_START as f64 + pts - 2.0) * 1e6) as i64, "visit": 1,
               "track_id": 1, "label": "car", "direction": "left", "result": "confident",
               "confidence": 0.9, "views": 9, "plate_px": 90, "watchlisted": false, "plate": text})
    };
    // Seen in the first event, sent in the second.
    worker.send(ago(77), pass(19.0, "FIRST1")).await;
    // Seen as the first ended, in the second that the other began.
    worker.send(ago(76), pass(20.5, "FIRST3")).await;
    // Seen and sent in the second.
    worker.send(ago(60), pass(37.0, "SECND2")).await;
    // From before either.
    worker.tick(ago(59), STREAM_START + 41).await;
    worker.send(ago(59), pass(-20.0, "NOEVNT")).await;
    // A narrative says no frame, but the track's earlier review does.
    let review = |mode: &str, pts: Option<f64>, text: &str| {
        let mut event = json!({"type": "reasoning", "mode": mode, "stream_id": 0, "track_id": 5,
                               "label": "person", "text": text});
        if let Some(pts) = pts {
            event["pts_usec"] = json!(((STREAM_START as f64 + pts) * 1e6) as i64);
        }
        event
    };
    worker
        .send(ago(58), review("single", Some(10.0), "Arrives."))
        .await;
    worker
        .send(ago(57), review("narrative", None, "Arrived and left."))
        .await;
    let reviews = worker.reviews(2).await;
    assert_eq!(
        reviews.iter().map(|r| r.event_id).collect::<Vec<_>>(),
        [Some(first), Some(first)]
    );

    let second = worker.events().await[1].id;
    let plates = zmnext_plate::Entity::find()
        .filter(zmnext_plate::Column::MonitorId.eq(monitor))
        .order_by_asc(zmnext_plate::Column::Id)
        .all(&db)
        .await
        .unwrap();
    let got: Vec<_> = plates
        .iter()
        .map(|p| (p.plate.as_deref().unwrap(), p.event_id))
        .collect();
    assert_eq!(
        got,
        [
            ("FIRST1", Some(first)),
            ("FIRST3", Some(first)),
            ("SECND2", Some(second)),
            ("NOEVNT", None)
        ]
    );
}

/// A crash leaves an event with no end. Nothing that comes later is part of it,
/// but a recording that is still running can be as long.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn an_event_a_crash_left_open_takes_no_results() {
    const HOUR: i64 = 3600;
    let mut worker = Worker::start("results_crashed", Recording::Always, 0).await;
    let review = |text: &str| json!({"type": "reasoning", "mode": "single", "stream_id": 0, "track_id": 1, "text": text});
    insert_event(&worker.db, worker.monitor, ago(21 * HOUR), None).await;
    worker
        .send(ago(20 * HOUR), review("After the crash."))
        .await;
    worker.record(ago(19 * HOUR)).await;
    worker.send(ago(5), review("Hours into a recording.")).await;
    let reviews = worker.reviews(2).await;
    let running = worker.events().await[1].id;
    assert_eq!(
        reviews.iter().map(|r| r.event_id).collect::<Vec<_>>(),
        [None, Some(running)]
    );
}

/// ZoneMinder's tables can be latin1, which has no room for most of the
/// world's writing. zm-api's own does.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_description_that_notes_cannot_hold_is_kept() {
    use sea_orm::ConnectionTrait;
    use zm_api::streaming::source::protocol::EVENT_DESCRIPTION;
    use zm_api::streaming::source::{router::ControlReply, MonitorEvent, MonitorEventEnvelope};

    let iso = IsolatedDb::create().await;
    let db = Arc::new(iso.connect().await);
    migrate_test_db(&db).await;
    db.execute_unprepared("ALTER TABLE Events MODIFY Notes TEXT CHARACTER SET latin1")
        .await
        .unwrap();
    let monitor = insert_monitor(&db, "results_latin1").await.unwrap().id;
    let _rows = monitor_guard(monitor);
    let event = insert_event(&db, monitor, ago(60), Some(ago(5))).await;
    let ingestor = zm_api::service::zmnext::EventIngestor::new(
        db.clone(),
        Default::default(),
        Default::default(),
        None,
    );
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    let task = tokio::spawn(ingestor.run(rx));
    let texts = [
        "A fox by the bins.",
        "\u{95e8}\u{53e3}\u{6709}\u{4eba}\u{3002}",
    ];
    for text in texts {
        let detail = json!({"type": "description", "stream_id": 0, "text": text});
        tx.send(MonitorEventEnvelope {
            monitor_id: monitor,
            event: MonitorEvent {
                code: EVENT_DESCRIPTION,
                wall_clock_us: Some(ago(30).as_microsecond() as u64),
                json_detail: Some(detail.to_string()),
                ..Default::default()
            },
            reply: ControlReply::detached(),
        })
        .await
        .unwrap();
    }
    drop(tx);
    task.await.unwrap();

    let kept = zmnext_review::Entity::find()
        .filter(zmnext_review::Column::EventId.eq(event))
        .order_by_asc(zmnext_review::Column::Id)
        .all(&*db)
        .await
        .unwrap();
    let kept: Vec<_> = kept.iter().map(|r| r.summary.as_str()).collect();
    assert_eq!(kept, texts);
    let row = events::Entity::find_by_id(event).one(&*db).await.unwrap();
    assert_eq!(row.unwrap().notes.as_deref(), Some(texts[0]));
}

/// zm-api can be stopped between two indexes. The next start finishes the
/// migration, or none after it would ever run.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn the_migration_finishes_after_it_was_cut_short() {
    use sea_orm::{ConnectionTrait, Statement};

    let iso = IsolatedDb::create().await;
    let db = iso.connect().await;
    migrate_test_db(&db).await;
    let indexes = || async {
        let sql = "SELECT CAST(COUNT(DISTINCT INDEX_NAME) AS SIGNED) AS n \
                   FROM information_schema.STATISTICS \
                   WHERE TABLE_SCHEMA = DATABASE() AND INDEX_NAME LIKE 'idx_zmnext_%'";
        let row = db
            .query_one_raw(Statement::from_string(db.get_database_backend(), sql))
            .await
            .unwrap()
            .unwrap();
        row.try_get::<i64>("", "n").unwrap()
    };
    let all = indexes().await;
    db.execute_unprepared("DROP INDEX idx_zmnext_face_name_time ON zmnext_face")
        .await
        .unwrap();
    db.execute_unprepared(
        "DELETE FROM seaql_migrations WHERE version = 'm20261230_000001_create_zmnext_results'",
    )
    .await
    .unwrap();
    assert_eq!(indexes().await, all - 1);
    migrate_test_db(&db).await;
    assert_eq!(indexes().await, all);
}

/// A monitor that records nothing has no events, but its plates are worth
/// keeping all the same.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_result_with_no_event_is_kept_without_one() {
    let mut worker = Worker::start("results_view_only", Recording::None, 0).await;
    worker.replay(ago(60)).await;
    worker.reviews(5).await;
    assert_eq!(worker.events().await.len(), 0);
    assert_eq!(counts(&worker.db, worker.monitor).await, [2, 2, 1, 5]);
    let app = TestApp::spawn().await;
    let path = format!("/api/v3/plates?monitor_id={}", worker.monitor);
    assert_eq!(
        listed(&app, &path, "event_id").await,
        [Value::Null, Value::Null]
    );
}

#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_review_is_kept_whatever_its_rating() {
    let mut worker = Worker::start("results_ratings", Recording::None, 0).await;
    let ratings = [
        json!("normal"),
        json!("unusual"),
        json!("urgent"),
        json!("catastrophic"),
        json!(3),
        Value::Null,
    ];
    let many = ratings.len();
    for rating in ratings {
        let mut event = json!({"type": "reasoning", "mode": "single", "stream_id": 0,
                               "track_id": 1, "text": "Someone."});
        event["rating"] = rating;
        worker.send(ago(5), event).await;
    }
    // One with nothing to say, or that can't be read, doesn't stop the next.
    worker
        .send(ago(5), json!({"type": "reasoning", "text": " "}))
        .await;
    worker
        .send(ago(5), json!({"type": "vehicle_speed", "kmh": "fast"}))
        .await;
    worker.settle(ago(5), many).await;
    let kept: Vec<_> = worker
        .reviews(many + 1)
        .await
        .into_iter()
        .map(|r| r.rating)
        .collect();
    let want = [Some("normal"), Some("unusual"), Some("urgent")];
    assert_eq!(
        kept.iter().map(Option::as_deref).collect::<Vec<_>>(),
        want.into_iter().chain([None; 4]).collect::<Vec<_>>()
    );
}

/// Every frame with a known face is an event from the worker. A person in view
/// is one row, and coming back later is another.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn frames_of_one_person_are_one_sighting() {
    let mut worker = Worker::start("results_faces", Recording::None, 0).await;
    let now = ago(0);
    let ago = |seconds: i64| now - SignedDuration::from_secs(seconds);
    for (seconds, name, similarity) in [
        (300, "Ada", 0.7),
        (299, "unknown", 0.3),
        (298, "Ada", 0.9),
        (250, "Ada", 0.6),
        (249, "Grace", 0.8),
        (100, "Ada", 0.65),
    ] {
        let faces = json!([{"name": name, "similarity": similarity, "bbox": [1, 2, 3, 4]}]);
        worker
            .send(
                ago(seconds),
                json!({"type": "face", "stream_id": 0,
                       "pts_usec": (5000 - seconds) * 1_000_000, "faces": faces}),
            )
            .await;
    }
    worker.settle(ago(1), 0).await;
    let rows = zmnext_face::Entity::find()
        .filter(zmnext_face::Column::MonitorId.eq(worker.monitor))
        .order_by_asc(zmnext_face::Column::Id)
        .all(&worker.db)
        .await
        .unwrap();
    let got: Vec<_> = rows
        .iter()
        .map(|f| (f.name.as_str(), f.similarity, f.frames))
        .collect();
    assert_eq!(got, [("Ada", 0.9, 3), ("Grace", 0.8, 1), ("Ada", 0.65, 1)]);
    let stay = rows[0].occurred_at - rows[0].first_seen_at;
    assert!((49..=51).contains(&stay.num_seconds()), "{stay}");
}

#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn plates_can_be_searched() {
    let app = TestApp::spawn().await;
    migrate_test_db(&app.db).await;
    let monitor = insert_monitor(&app.db, "results_plates").await.unwrap().id;
    let _rows = monitor_guard(monitor);
    let event = insert_event(&app.db, monitor, ago(200), None).await;
    for (seconds, text) in [
        (60, "1AB2CD"),
        (50, "1AB2C0"),
        (40, "1A82C0"),
        (30, "1AB2CDE"),
        (20, "XYZ999"),
        (10, ""),
    ] {
        plate(monitor, Some(event), ago(seconds), text)
            .insert(&app.db)
            .await
            .unwrap();
    }
    zmnext_plate::ActiveModel {
        result: Set("doubtful".into()),
        watchlisted: Set(true),
        ..plate(monitor, None, ago(5), "ZZZ111")
    }
    .insert(&app.db)
    .await
    .unwrap();

    let (event, since, until) = (event.to_string(), ago(45).to_string(), ago(25).to_string());
    let cases: Vec<(String, Vec<Value>)> = vec![
        (
            "".into(),
            vec![
                json!("ZZZ111"),
                Value::Null,
                json!("XYZ999"),
                json!("1AB2CDE"),
                json!("1A82C0"),
                json!("1AB2C0"),
                json!("1AB2CD"),
            ],
        ),
        ("&plate=1AB2CD".into(), vec![json!("1AB2CD")]),
        // As a person types it.
        ("&plate=1ab-2cd&match=exact".into(), vec![json!("1AB2CD")]),
        (
            "&plate=ab2c&match=partial".into(),
            vec![json!("1AB2CDE"), json!("1AB2C0"), json!("1AB2CD")],
        ),
        // One wrong character, but not two, and not one more.
        (
            "&plate=1AB2CD&match=similar".into(),
            vec![json!("1AB2C0"), json!("1AB2CD")],
        ),
        ("&result=unreadable".into(), vec![Value::Null]),
        ("&result=doubtful".into(), vec![json!("ZZZ111")]),
        ("&watchlisted=true".into(), vec![json!("ZZZ111")]),
        (
            format!("&event_id={event}&plate=9&match=partial"),
            vec![json!("XYZ999")],
        ),
        (
            format!("&start_time={since}&end_time={until}"),
            vec![json!("1AB2CDE"), json!("1A82C0")],
        ),
    ];
    for (query, want) in cases {
        let path = format!("/api/v3/plates?monitor_id={monitor}{query}");
        assert_eq!(listed(&app, &path, "plate").await, want, "{query}");
    }

    let path = format!("/api/v3/plates?monitor_id={monitor}&page_size=3&page=3");
    let page = get(&app, &path, &superuser_token()).await;
    assert_eq!((&page["total"], &page["last_page"]), (&json!(7), &json!(3)));
    assert_eq!(page["items"].as_array().unwrap().len(), 1);

    // Nothing to look for is a mistake, not every plate.
    for bad in ["plate=", "plate=%25", "plate=--", "match=fuzzy", "page=0"] {
        let response = app
            .get(&format!("/api/v3/plates?{bad}"), &superuser_token())
            .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{bad}");
    }
}

#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn speeds_faces_and_reviews_can_be_filtered() {
    let app = TestApp::spawn().await;
    migrate_test_db(&app.db).await;
    let db = &app.db;
    let monitor = insert_monitor(db, "results_filters").await.unwrap().id;
    let _rows = monitor_guard(monitor);
    for (seconds, kmh, over) in [
        (30, 30.0, None),
        (20, 50.0, Some(false)),
        (10, 70.0, Some(true)),
    ] {
        zmnext_speed::ActiveModel {
            limit_kmh: Set(over.map(|_| 50.0)),
            over_limit: Set(over),
            ..speed(monitor, None, ago(seconds), kmh)
        }
        .insert(db)
        .await
        .unwrap();
    }
    for (seconds, name) in [(20, "Ada"), (10, "Grace")] {
        face(monitor, None, ago(seconds), name)
            .insert(db)
            .await
            .unwrap();
    }
    for (seconds, rating, text) in [
        (40, None, "none"),
        (30, Some("normal"), "a"),
        (20, Some("unusual"), "b"),
        (10, Some("urgent"), "c"),
    ] {
        review(monitor, None, ago(seconds), rating, text)
            .insert(db)
            .await
            .unwrap();
    }
    zmnext_review::ActiveModel {
        kind: Set("description".into()),
        ..review(monitor, None, ago(5), None, "d")
    }
    .insert(db)
    .await
    .unwrap();

    for (list, query, field, want) in [
        ("speeds", "", "kmh", json!([70.0, 50.0, 30.0])),
        ("speeds", "&min_kmh=50", "kmh", json!([70.0, 50.0])),
        ("speeds", "&over_limit=true", "kmh", json!([70.0])),
        ("speeds", "&over_limit=false", "kmh", json!([50.0])),
        ("faces", "", "name", json!(["Grace", "Ada"])),
        ("faces", "&name=Ada", "name", json!(["Ada"])),
        ("faces", "&name=Ad", "name", json!([])),
        (
            "reviews",
            "",
            "summary",
            json!(["d", "c", "b", "a", "none"]),
        ),
        ("reviews", "&rating=urgent", "summary", json!(["c"])),
        (
            "reviews",
            "&rating=unusual,urgent",
            "summary",
            json!(["c", "b"]),
        ),
        ("reviews", "&kind=description", "summary", json!(["d"])),
        (
            "reviews",
            "&kind=review&rating=normal",
            "summary",
            json!(["a"]),
        ),
    ] {
        let path = format!("/api/v3/{list}?monitor_id={monitor}{query}");
        assert_eq!(json!(listed(&app, &path, field).await), want, "{path}");
    }
    for bad in [
        "reviews?rating=bad",
        "reviews?rating=",
        "reviews?kind=x",
        "faces?name=",
        "speeds?min_kmh=fast",
    ] {
        let response = app.get(&format!("/api/v3/{bad}"), &superuser_token()).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{bad}");
    }
}

/// Plates and names are personal data. A user sees those of the monitors they
/// may view and nothing else, on every endpoint.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn results_of_hidden_monitors_stay_hidden() {
    const USER: u32 = 990_091;
    let app = TestApp::spawn().await;
    migrate_test_db(&app.db).await;
    let db = &app.db;
    let visible = insert_monitor(db, "results_visible").await.unwrap().id;
    let _visible = monitor_guard(visible);
    let hidden = insert_monitor(db, "results_hidden").await.unwrap().id;
    let _hidden = monitor_guard(hidden);
    let shown_event = insert_event(db, visible, ago(60), None).await;
    let hidden_event = insert_event(db, hidden, ago(60), None).await;
    insert_one_of_each(db, visible, Some(shown_event), ago(30)).await;
    insert_one_of_each(db, hidden, Some(hidden_event), ago(30)).await;
    // Those with no event have only their monitor to go by.
    insert_one_of_each(db, hidden, None, ago(20)).await;

    insert_user_with_id(db, USER, "ResultsUser").await.unwrap();
    let _user = RowGuard::user(USER);
    grant_monitor_permission(db, visible, USER, Permission::View)
        .await
        .unwrap();
    grant_monitor_permission(db, hidden, USER, Permission::None)
        .await
        .unwrap();
    let _permissions = RowGuard::new("permissions", |db| async move {
        let _ = cleanup_monitor_permissions(&db, USER).await;
    });
    let user = token_for(USER, UserPermissions::superuser());

    for list in ["plates", "speeds", "faces", "reviews"] {
        let all = get(
            &app,
            &format!("/api/v3/{list}?page_size=1000&start_time={}", ago(90)),
            &user,
        )
        .await;
        let monitors: Vec<_> = all["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["monitor_id"].as_u64().unwrap() as u32)
            .collect();
        assert!(monitors.contains(&visible), "{list}");
        assert!(!monitors.contains(&hidden), "{list}");
        // Nor by asking for it, and the count doesn't tell either.
        for query in [
            format!("monitor_id={hidden}"),
            format!("event_id={hidden_event}"),
        ] {
            let page = get(&app, &format!("/api/v3/{list}?{query}"), &user).await;
            assert_eq!(page["total"], 0, "{list}?{query}");
            assert_eq!(page["items"], json!([]), "{list}?{query}");
        }
        // They are there for someone who may.
        let page = get(
            &app,
            &format!("/api/v3/{list}?monitor_id={hidden}"),
            &superuser_token(),
        )
        .await;
        assert_eq!(page["total"], 2, "{list}");
        let anonymous = app
            .request(axum::http::Method::GET, &format!("/api/v3/{list}"))
            .send()
            .await;
        assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED, "{list}");
    }

    let of = |id: u64| format!("/api/v3/events/{id}/results");
    let shown = get(&app, &of(shown_event), &user).await;
    for list in ["plates", "speeds", "faces", "reviews"] {
        assert_eq!(shown[list].as_array().unwrap().len(), 1, "{list}");
    }
    let response = app.get(&of(hidden_event), &user).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let response = app.get(&of(u64::from(u32::MAX)), &superuser_token()).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    // The Events permission is needed too.
    let mut none = UserPermissions::superuser();
    none.events = Level::None;
    let outsider = token_for(0, none);
    for path in ["/api/v3/plates", &of(shown_event)] {
        let response = app.get(path, &outsider).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{path}");
    }
}

#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn results_go_with_their_event() {
    let app = TestApp::spawn().await;
    migrate_test_db(&app.db).await;
    let db = &app.db;
    let monitor = insert_monitor(db, "results_deleted").await.unwrap().id;
    let _rows = monitor_guard(monitor);
    let event = insert_event(db, monitor, ago(60), Some(ago(50))).await;
    insert_one_of_each(db, monitor, Some(event), ago(55)).await;
    let other = insert_event(db, monitor, ago(40), Some(ago(30))).await;
    insert_one_of_each(db, monitor, Some(other), ago(35)).await;

    let response = app
        .delete(&format!("/api/v3/events/{event}"), &superuser_token())
        .await;
    assert!(response.status().is_success(), "{}", response.text());
    assert_eq!(counts(db, monitor).await, [1, 1, 1, 1], "only its own");

    // ZoneMinder deletes events without telling zm-api. They are out of the
    // lists at once.
    events::Entity::delete_by_id(other).exec(db).await.unwrap();
    for list in ["plates", "speeds", "faces", "reviews"] {
        let path = format!("/api/v3/{list}?monitor_id={monitor}");
        assert_eq!(listed(&app, &path, "id").await, [] as [Value; 0], "{list}");
    }
}

/// The hourly sweep removes what ZoneMinder left behind and what is too old.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn the_sweep_removes_orphans_and_old_results() {
    const DAY: i64 = 86_400;
    let iso = IsolatedDb::create().await;
    let db = iso.connect().await;
    migrate_test_db(&db).await;
    let monitor = insert_monitor(&db, "results_sweep").await.unwrap().id;
    let _rows = monitor_guard(monitor);
    let old = insert_event(&db, monitor, ago(40 * DAY), Some(ago(40 * DAY - 60))).await;
    let new = insert_event(&db, monitor, ago(DAY), Some(ago(DAY - 60))).await;
    let gone = insert_event(&db, monitor, ago(60), Some(ago(50))).await;
    insert_one_of_each(&db, monitor, Some(old), ago(40 * DAY)).await;
    insert_one_of_each(&db, monitor, Some(new), ago(DAY)).await;
    insert_one_of_each(&db, monitor, Some(gone), ago(55)).await;
    insert_one_of_each(&db, monitor, None, ago(40 * DAY)).await;
    insert_one_of_each(&db, monitor, None, ago(DAY)).await;
    insert_one_of_each(&db, u32::MAX, None, ago(DAY)).await;
    events::Entity::delete_by_id(gone).exec(&db).await.unwrap();

    // No limits: only what has lost its event or its monitor.
    let forever = ResultsConfig {
        retention_days: 0,
        review_retention_days: 0,
    };
    let now = Timestamp::now();
    assert_eq!(results::sweep(&db, &forever, now).await.unwrap(), 8);
    assert_eq!(counts(&db, monitor).await, [4, 4, 4, 4]);
    assert_eq!(counts(&db, u32::MAX).await, [0; 4]);

    // As it is set up by default: a review stays as long as its event.
    let default = ResultsConfig::default();
    assert_eq!(
        (default.retention_days, default.review_retention_days),
        (30, 0)
    );
    results::sweep(&db, &default, now).await.unwrap();
    assert_eq!(counts(&db, monitor).await, [2, 2, 2, 3]);

    let week = ResultsConfig {
        review_retention_days: 7,
        ..default
    };
    results::sweep(&db, &week, now).await.unwrap();
    assert_eq!(counts(&db, monitor).await, [2, 2, 2, 2]);
    // Nothing is left to do.
    assert_eq!(results::sweep(&db, &week, now).await.unwrap(), 0);
    let kept = events::Entity::find_by_id(old).one(&db).await.unwrap();
    assert!(kept.is_some(), "the event itself isn't touched");
    let start = datetime_to_utc(kept.unwrap().start_date_time.unwrap());
    assert!(start < ago(39 * DAY));
}

/// An event has one entry in the search index. It has to hold all its texts,
/// not only the last.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn every_review_of_an_event_is_searchable() {
    use axum::{routing::post, Json, Router};
    use zm_api::configure::search::{BackendPref, SearchConfig, SearchEnabled};
    use zm_api::service::search::SearchService;
    use zm_api::streaming::source::{router::ControlReply, MonitorEvent, MonitorEventEnvelope};

    let iso = IsolatedDb::create().await;
    let db = Arc::new(iso.connect().await);
    migrate_test_db(&db).await;
    // A model server that finds every text alike.
    let embed = Router::new().route(
        "/embed",
        post(|Json(request): Json<Value>| async move {
            let texts = request["inputs"].as_array().map_or(1, Vec::len);
            Json(vec![[1.0, 0.0, 0.0, 0.0]; texts])
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = SearchConfig {
        enabled: SearchEnabled::On,
        backend: BackendPref::Mariadb,
        embed_dim: 4,
        embed_url: format!("http://{}/embed", listener.local_addr().unwrap()),
        ..Default::default()
    };
    tokio::spawn(async move { axum::serve(listener, embed).await });
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let search = Arc::new(SearchService::new(client, db.clone(), config).await);
    if !search.enabled() {
        eprintln!("skipping: this server has no native VECTOR (needs MariaDB 11.8+)");
        return;
    }

    let monitor = insert_monitor(&db, "results_search").await.unwrap().id;
    let _rows = monitor_guard(monitor);
    let event = insert_event(&db, monitor, ago(60), Some(ago(5))).await;
    let ingestor = zm_api::service::zmnext::EventIngestor::new(
        db.clone(),
        Default::default(),
        Default::default(),
        Some(search),
    );
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    let task = tokio::spawn(ingestor.run(rx));
    for text in ["A fox by the bins.", "It knocks one over."] {
        let review = json!({"type": "reasoning", "mode": "single", "stream_id": 0,
                            "track_id": 1, "label": "animal", "text": text});
        tx.send(MonitorEventEnvelope {
            monitor_id: monitor,
            event: MonitorEvent {
                wall_clock_us: Some(ago(30).as_microsecond() as u64),
                message: Some(review.to_string()),
                ..Default::default()
            },
            reply: ControlReply::detached(),
        })
        .await
        .unwrap();
    }
    drop(tx);
    task.await.unwrap();

    use sea_orm::{ConnectionTrait, Statement};
    let both = "It knocks one over.\nA fox by the bins.";
    let mut rows = Vec::new();
    // Search indexes an event when its turn comes.
    for _ in 0..200 {
        rows = db
            .query_all_raw(Statement::from_string(
                db.get_database_backend(),
                format!(
                    "SELECT `text`, classes FROM zmnext_event_vectors WHERE event_id = {event}"
                ),
            ))
            .await
            .unwrap();
        let text = rows
            .first()
            .map(|r| r.try_get::<String>("", "text").unwrap());
        if text.as_deref() == Some(both) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].try_get::<String>("", "text").unwrap(), both);
    let classes: String = rows[0].try_get("", "classes").unwrap();
    assert!(classes.contains("animal"), "{classes}");
}
