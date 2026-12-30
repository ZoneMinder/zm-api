//! What the zm-next event ingestor writes to `Events`, against the test
//! database.
//!
//!   APP_PROFILE=test-db cargo test --test integration it_zmnext_ingest:: -- --include-ignored

use crate::common;

use std::sync::Arc;
use std::time::Duration;

use common::fixtures::{insert_monitor, insert_storage, RowGuard};
use common::test_db::{get_test_db, migrate_test_db};
use jiff::{SignedDuration, Timestamp};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, QueryOrder, Set,
};
use tokio::sync::mpsc;
use zm_api::configure::zmnext::IngestConfig;
use zm_api::entity::sea_orm_active_enums::{Recording, Scheme};
use zm_api::entity::{events, frames, monitors};
use zm_api::service::zmnext::EventIngestor;
use zm_api::streaming::source::protocol::{
    EVENT_DETECTION, EVENT_RECORDING_OPENING, EVENT_RECORDING_SAVED,
};
use zm_api::streaming::source::router::ControlReply;
use zm_api::streaming::source::{MonitorEvent, MonitorEventEnvelope};
use zm_api::util::datetime_to_utc;

const PERSON: &str = r#"{"objects":[{"label":"person","confidence":0.9,"x":1,"y":1,"w":9,"h":9}]}"#;

const PARKED_CAR: &str = r#"{"type":"detection","detections":[
    {"label":"car","confidence":0.9,"bbox":[1,1,9,9],"still":true}]}"#;
const PERSON_BY_PARKED_CAR: &str = r#"{"type":"detection","detections":[
    {"label":"car","confidence":0.9,"bbox":[1,1,9,9],"still":true},
    {"label":"person","confidence":0.6,"bbox":[20,1,9,9]}]}"#;

struct Rig {
    db: DatabaseConnection,
    monitor: u32,
    tx: mpsc::Sender<MonitorEventEnvelope>,
    task: tokio::task::JoinHandle<()>,
    _guard: RowGuard,
}

impl Rig {
    async fn new(label: &str, recording: Recording, idle_finalize_seconds: u64) -> Self {
        let db = get_test_db().await.expect("test database");
        migrate_test_db(&db).await;
        let monitor = insert_monitor(&db, label).await.unwrap();
        let guard = RowGuard::monitor(monitor.id);
        monitors::ActiveModel {
            id: Set(monitor.id),
            recording: Set(recording),
            ..Default::default()
        }
        .update(&db)
        .await
        .unwrap();
        let ingestor = EventIngestor::new(
            Arc::new(db.clone()),
            IngestConfig {
                idle_finalize_seconds,
                ..Default::default()
            },
            Default::default(),
            None,
        );
        let (tx, rx) = mpsc::channel(16);
        Rig {
            db,
            monitor: monitor.id,
            tx,
            task: tokio::spawn(ingestor.run(rx)),
            _guard: guard,
        }
    }

    async fn send(&self, code: u16, at: Timestamp, detail: &str) {
        self.tx
            .send(MonitorEventEnvelope {
                monitor_id: self.monitor,
                event: MonitorEvent {
                    code,
                    wall_clock_us: Some(at.as_microsecond() as u64),
                    json_detail: Some(detail.to_string()),
                    ..Default::default()
                },
                reply: ControlReply::detached(),
            })
            .await
            .unwrap();
    }

    async fn rows(&self) -> Vec<events::Model> {
        events::Entity::find()
            .filter(events::Column::MonitorId.eq(self.monitor))
            .order_by_asc(events::Column::Id)
            .all(&self.db)
            .await
            .unwrap()
    }

    /// Let everything sent so far be written, then return the rows and clean up.
    async fn finish(self) -> Vec<events::Model> {
        let Rig {
            db,
            monitor,
            tx,
            task,
            _guard,
        } = self;
        drop(tx);
        task.await.unwrap();
        let found = events::Entity::find()
            .filter(events::Column::MonitorId.eq(monitor))
            .order_by_asc(events::Column::Id)
            .all(&db)
            .await
            .unwrap();
        for event in &found {
            let _ = zm_api::repo::events::delete_with_children(
                &db,
                event.id,
                zm_api::repo::events::IfArchived::Delete,
            )
            .await;
        }
        let _ = zm_api::entity::event_summaries::Entity::delete_by_id(monitor)
            .exec(&db)
            .await;
        found
    }
}

/// Seconds resolution, as the `DATETIME` columns keep.
fn at(seconds_ago: i64) -> Timestamp {
    Timestamp::from_second(Timestamp::now().as_second() - seconds_ago).unwrap()
}

/// ZoneMinder's `DATETIME` columns hold the server's local time. Run this
/// somewhere other than UTC to see it fail.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn event_times_are_stored_as_zoneminder_stores_them() {
    let rig = Rig::new("ingest_times", Recording::Always, 0).await;
    let (start, end) = (at(60), at(30));
    rig.send(
        EVENT_RECORDING_OPENING,
        start,
        r#"{"clip_token":"a","trigger":"continuous"}"#,
    )
    .await;
    rig.send(
        EVENT_RECORDING_SAVED,
        end,
        r#"{"path":"/x/a.mp4","duration":30.0}"#,
    )
    .await;
    let rows = rig.finish().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(datetime_to_utc(rows[0].start_date_time.unwrap()), start);
    assert_eq!(datetime_to_utc(rows[0].end_date_time.unwrap()), end);
}

/// A clip has the seconds before its trigger in it. The event starts where the
/// clip does, so that a time in one is the same time in the other.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn an_event_starts_where_its_clip_starts() {
    let opening = r#"{"clip_token":"a","trigger":"detection","pre_roll_sec":7.6}"#;
    let saved = r#"{"path":"/x/a.mp4","duration":40.0}"#;
    // The detection is mostly first with its news, and opens the event.
    for detected_first in [true, false] {
        let rig = Rig::new("ingest_pre_roll", Recording::OnMotion, 0).await;
        let trigger = at(60);
        if detected_first {
            rig.send(EVENT_DETECTION, trigger, PERSON).await;
        }
        rig.send(EVENT_RECORDING_OPENING, trigger, opening).await;
        let second = trigger + SignedDuration::from_secs(2);
        rig.send(EVENT_DETECTION, second, PERSON).await;
        let (db, monitor) = (rig.db.clone(), rig.monitor);
        let mut deltas = Vec::new();
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let Some(event) = rig.rows().await.pop() else {
                continue;
            };
            deltas = frames::Entity::find()
                .filter(frames::Column::EventId.eq(event.id))
                .order_by_asc(frames::Column::FrameId)
                .all(&db)
                .await
                .unwrap()
                .iter()
                .map(|f| f.delta.to_string())
                .collect();
            if deltas.len() == 1 + usize::from(detected_first) {
                break;
            }
        }
        let expected: &[&str] = if detected_first {
            &["7.60", "9.60"]
        } else {
            &["9.60"]
        };
        assert_eq!(deltas, expected, "monitor {monitor}");
        let end = trigger + SignedDuration::from_millis(32_400);
        rig.send(EVENT_RECORDING_SAVED, end, saved).await;
        let rows = rig.finish().await;
        assert_eq!(rows.len(), 1);
        let start = datetime_to_utc(rows[0].start_date_time.unwrap());
        // DATETIME keeps whole seconds.
        let early = trigger.duration_since(start).as_secs_f64();
        assert!((7.0..=8.0).contains(&early), "{early} s before the trigger");
    }
}

/// Nonsense from a worker doesn't move an event to another day.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_pre_roll_that_cannot_be_is_not_believed() {
    for wrong in ["-5", "1e9", "null"] {
        let rig = Rig::new("ingest_pre_roll_wrong", Recording::OnMotion, 0).await;
        let opening =
            format!(r#"{{"clip_token":"a","trigger":"detection","pre_roll_sec":{wrong}}}"#);
        let trigger = at(60);
        rig.send(EVENT_RECORDING_OPENING, trigger, &opening).await;
        let rows = rig.finish().await;
        assert_eq!(rows.len(), 1, "{wrong}");
        let start = datetime_to_utc(rows[0].start_date_time.unwrap());
        assert_eq!(start, trigger, "{wrong}");
    }
}

/// Recording = None: ZoneMinder makes no events, whatever is detected.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_monitor_that_records_nothing_gets_no_events() {
    let rig = Rig::new("ingest_view_only", Recording::None, 0).await;
    rig.send(EVENT_DETECTION, at(1), PERSON).await;
    assert_eq!(rig.finish().await.len(), 0);
}

/// zm-next starts no clip for a parked car, so an event for one would have no
/// video.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_parked_car_makes_no_event() {
    let rig = Rig::new("ingest_parked", Recording::OnMotion, 0).await;
    rig.send(EVENT_DETECTION, at(1), PARKED_CAR).await;
    assert_eq!(rig.finish().await.len(), 0);
}

/// A parked car in an event that is already open doesn't add to it.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_parked_car_adds_nothing_to_an_open_event() {
    let rig = Rig::new("ingest_parked_open", Recording::OnMotion, 0).await;
    rig.send(EVENT_DETECTION, at(9), PERSON_BY_PARKED_CAR).await;
    rig.send(EVENT_DETECTION, at(5), PARKED_CAR).await;
    let rows = rig.finish().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].cause.as_deref(), Some("person"));
    assert_eq!(rows[0].alarm_frames, Some(1));
    assert_eq!(rows[0].max_score, Some(60), "the person's, not the car's");
}

/// zm-next starts no recording until it has seen something a few times. The event
/// then begins with the look at which it is sure.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn something_seen_once_makes_no_event() {
    let unsure = r#"{"type":"detection","look_again":true,"detections":[
        {"label":"person","confidence":0.9,"bbox":[1,1,9,9],"tentative":true}]}"#;
    let rig = Rig::new("ingest_tentative", Recording::OnMotion, 0).await;
    rig.send(EVENT_DETECTION, at(9), unsure).await;
    rig.send(EVENT_DETECTION, at(5), PERSON).await;
    rig.send(EVENT_DETECTION, at(4), unsure).await;
    let rows = rig.finish().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].alarm_frames, Some(1), "the sure one only");
    let rig = Rig::new("ingest_tentative_only", Recording::OnMotion, 0).await;
    rig.send(EVENT_DETECTION, at(9), unsure).await;
    assert_eq!(rig.finish().await.len(), 0);
}

/// `motion_gate` reports every picture it lets through to the detector. That
/// is no event until the detector finds something, and no frame of one either.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_picture_let_through_to_the_detector_makes_no_event() {
    let moved = r#"{"type":"motion","stream_id":0,"changed":812,"pts_usec":5}"#;
    let rig = Rig::new("ingest_gate", Recording::OnMotion, 0).await;
    rig.send(EVENT_DETECTION, at(9), moved).await;
    assert_eq!(rig.finish().await.len(), 0);

    let rig = Rig::new("ingest_gate_open", Recording::OnMotion, 0).await;
    rig.send(EVENT_DETECTION, at(9), PERSON).await;
    rig.send(EVENT_DETECTION, at(8), moved).await;
    let rows = rig.finish().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].alarm_frames, Some(1));
}

/// Movement alone makes an event only where it starts a recording, and that opens
/// the event.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn movement_makes_an_event_when_it_is_recorded() {
    let moved = r#"{"type":"motion","algorithm":"pixel_diff","monitor":3,"pixels":900}"#;
    let rig = Rig::new("ingest_moved", Recording::OnMotion, 0).await;
    rig.send(EVENT_DETECTION, at(9), moved).await;
    assert_eq!(rig.finish().await.len(), 0);

    let rig = Rig::new("ingest_moved_rec", Recording::OnMotion, 0).await;
    let opening = r#"{"clip_token":"a","trigger":"motion"}"#;
    rig.send(EVENT_RECORDING_OPENING, at(9), opening).await;
    rig.send(EVENT_DETECTION, at(8), moved).await;
    let rows = rig.finish().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].cause.as_deref(), Some("Motion"));
    assert_eq!(rows[0].alarm_frames, Some(1));
}

/// A detection that no recording follows must not leave an event open.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn an_event_with_no_recording_closes_when_it_goes_quiet() {
    let rig = Rig::new("ingest_idle", Recording::OnMotion, 1).await;
    let (first, last) = (at(10), at(4));
    rig.send(EVENT_DETECTION, first, PERSON).await;
    rig.send(EVENT_DETECTION, last, PERSON).await;
    let mut rows = Vec::new();
    for _ in 0..50 {
        rows = rig.rows().await;
        if rows.first().is_some_and(|r| r.end_date_time.is_some()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let _ = rig.finish().await;
    assert_eq!(rows.len(), 1);
    let end = rows[0].end_date_time.expect("closed");
    assert_eq!(datetime_to_utc(end), last, "ends with its last detection");
    assert_eq!(rows[0].length.to_string(), "6.00");
}

/// A recording is one event, however long it stays quiet.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_quiet_recording_stays_open() {
    let rig = Rig::new("ingest_quiet", Recording::Always, 1).await;
    rig.send(
        EVENT_RECORDING_OPENING,
        at(20),
        r#"{"clip_token":"q","trigger":"continuous"}"#,
    )
    .await;
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let rows = rig.finish().await;
    assert_eq!(rows.len(), 1);
    assert!(rows[0].end_date_time.is_none(), "still recording");
}

/// A worker that dies mid-recording never reports it saved. The recording it
/// makes after its restart is another event, not the same one again: both
/// clips would be given one path.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_recording_after_a_crash_is_its_own_event() {
    let rig = Rig::new("ingest_crash", Recording::Always, 0).await;
    let again = at(20);
    for (token, when) in [("one", at(60)), ("one", at(50)), ("two", again)] {
        let detail = format!(r#"{{"clip_token":"{token}","trigger":"continuous"}}"#);
        rig.send(EVENT_RECORDING_OPENING, when, &detail).await;
    }
    let rows = rig.finish().await;
    assert_eq!(rows.len(), 2, "the repeated announcement is the same event");
    assert_eq!(datetime_to_utc(rows[0].end_date_time.unwrap()), again);
    assert!(rows[1].end_date_time.is_none());
}

/// The recording a crash cut short ends where its file does, not when the
/// worker came back.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_recording_cut_short_ends_with_its_file() {
    let rig = Rig::new("ingest_cut", Recording::Always, 0).await;
    let root = tempfile::tempdir().unwrap();
    let storage = insert_storage(
        &rig.db,
        "ingest_cut",
        &root.path().to_string_lossy(),
        Scheme::Medium,
    )
    .await
    .unwrap();
    let _storage = RowGuard::storage(storage.id);
    monitors::ActiveModel {
        id: Set(rig.monitor),
        storage_id: Set(Some(storage.id)),
        ..Default::default()
    }
    .update(&rig.db)
    .await
    .unwrap();
    let (start, died) = (at(60), at(45));
    let opening = |token: &str| format!(r#"{{"clip_token":"{token}","trigger":"continuous"}}"#);
    rig.send(EVENT_RECORDING_OPENING, start, &opening("one"))
        .await;
    let mut rows = Vec::new();
    for _ in 0..50 {
        rows = rig.rows().await;
        if rows.first().is_some_and(|r| !r.default_video.is_empty()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let row = &rows[0];
    let day = row.start_date_time.unwrap().date().to_string();
    let dir = root
        .path()
        .join(format!("{}/{day}/{}", rig.monitor, row.id));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::File::create(dir.join(&row.default_video))
        .unwrap()
        .set_modified(died.into())
        .unwrap();

    rig.send(EVENT_RECORDING_OPENING, at(20), &opening("two"))
        .await;
    let rows = rig.finish().await;
    assert_eq!(rows.len(), 2);
    assert_eq!(datetime_to_utc(rows[0].end_date_time.unwrap()), died);
    assert_eq!(rows[0].length.to_string(), "15.00");
}

/// The console's counts and the storage's total include what zm-next records.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_recording_is_counted_like_one_of_zmcs() {
    use zm_api::entity::{event_summaries, events_hour, storage};
    let rig = Rig::new("ingest_counts", Recording::Always, 0).await;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().to_string_lossy();
    let store = insert_storage(&rig.db, "ingest_counts", &path, Scheme::Medium)
        .await
        .unwrap();
    let _storage = RowGuard::storage(store.id);
    monitors::ActiveModel {
        id: Set(rig.monitor),
        storage_id: Set(Some(store.id)),
        ..Default::default()
    }
    .update(&rig.db)
    .await
    .unwrap();

    let (db, monitor) = (rig.db.clone(), rig.monitor);
    for (n, size) in [(1usize, 1000usize), (2, 500)] {
        let token = format!(r#"{{"clip_token":"{n}","trigger":"continuous"}}"#);
        rig.send(EVENT_RECORDING_OPENING, at(60), &token).await;
        let mut rows = Vec::new();
        for _ in 0..100 {
            rows = rig.rows().await;
            if rows.get(n - 1).is_some_and(|r| !r.default_video.is_empty()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let row = &rows[n - 1];
        assert_eq!(row.disk_space, None);
        let day = row.start_date_time.unwrap().date().to_string();
        let dir = root.path().join(format!("{monitor}/{day}/{}", row.id));
        std::fs::create_dir_all(&dir).unwrap();
        let clip = dir.join(&row.default_video);
        std::fs::write(&clip, vec![0u8; size]).unwrap();
        std::fs::write(dir.join("notes.json"), [0u8; 24]).unwrap();
        let saved = format!(r#"{{"path":"{}","event_id":{}}}"#, clip.display(), row.id);
        rig.send(EVENT_RECORDING_SAVED, at(30), &saved).await;
    }

    let mut total = None;
    for _ in 0..100 {
        let store = storage::Entity::find_by_id(store.id).one(&db).await;
        total = store.unwrap().unwrap().disk_space;
        if total == Some(1548) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // After the total, which is written last.
    let rows = rig.rows().await;
    let sizes: Vec<_> = rows.iter().map(|r| r.disk_space).collect();
    assert_eq!(sizes, [Some(1024), Some(524)]);
    assert_eq!(total, Some(1548));

    let summary = event_summaries::Entity::find_by_id(monitor).one(&db).await;
    let summary = summary.unwrap().unwrap();
    for count in [
        summary.hour_events,
        summary.day_events,
        summary.week_events,
        summary.month_events,
        summary.total_events,
    ] {
        assert_eq!(count, Some(2), "{summary:?}");
    }
    let hour = events_hour::Entity::find()
        .filter(events_hour::Column::MonitorId.eq(monitor))
        .order_by_asc(events_hour::Column::EventId)
        .all(&db)
        .await
        .unwrap();
    let counted: Vec<_> = hour
        .iter()
        .map(|h| (h.event_id, h.start_date_time))
        .collect();
    let events: Vec<_> = rows
        .iter()
        .map(|r| (r.id as u32, r.start_date_time))
        .collect();
    assert_eq!(counted, events);
    rig.finish().await;
}

/// After a zm-api restart the running recording's event is unknown, so a
/// detection opens another one. Saving the recording must close its own event
/// and leave the other to close by itself.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn saving_one_recording_does_not_forget_another_event() {
    let rig = Rig::new("ingest_restart", Recording::Always, 1).await;
    rig.send(
        EVENT_RECORDING_OPENING,
        at(60),
        r#"{"clip_token":"old","trigger":"continuous"}"#,
    )
    .await;
    let Rig {
        db, monitor, tx, ..
    } = &rig;
    let mut old = None;
    for _ in 0..50 {
        old = events::Entity::find()
            .filter(events::Column::MonitorId.eq(*monitor))
            .one(db)
            .await
            .unwrap();
        if old.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let old = old.expect("the first recording's event").id;
    let _ = tx;

    // The new zm-api process.
    let (tx2, rx2) = mpsc::channel(16);
    let second = EventIngestor::new(
        Arc::new(rig.db.clone()),
        IngestConfig {
            idle_finalize_seconds: 1,
            ..Default::default()
        },
        Default::default(),
        None,
    );
    let task = tokio::spawn(second.run(rx2));
    for (code, when, detail) in [
        (EVENT_DETECTION, at(30), PERSON.to_string()),
        (
            EVENT_RECORDING_SAVED,
            at(20),
            format!(r#"{{"path":"/x/{old}-video.mp4","event_id":{old},"duration":40.0}}"#),
        ),
    ] {
        tx2.send(MonitorEventEnvelope {
            monitor_id: rig.monitor,
            event: MonitorEvent {
                code,
                wall_clock_us: Some(when.as_microsecond() as u64),
                json_detail: Some(detail),
                ..Default::default()
            },
            reply: ControlReply::detached(),
        })
        .await
        .unwrap();
    }
    tokio::time::sleep(Duration::from_millis(3000)).await;
    drop(tx2);
    task.await.unwrap();
    let rows = rig.finish().await;
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter().all(|r| r.end_date_time.is_some()),
        "both events are closed: {rows:?}"
    );
}
