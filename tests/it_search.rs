//! Event search against a real database.
//!
//! The index needs MariaDB 11.8. On another server (CI has MySQL 8.0) search
//! must be off and say why, and the tests of the index skip themselves.
//!
//! Requires the test database — run with:
//!   APP_PROFILE=test-db cargo test --test integration it_search:: -- --include-ignored

use crate::common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use common::fixtures::{insert_monitor, RowGuard};
use common::test_db::{get_test_db, migrate_test_db};
use sea_orm::{ConnectionTrait, Statement, TransactionTrait};
use zm_api::configure::search::{BackendPref, SearchConfig, SearchEnabled};
use zm_api::service::search::backfill::{Backfill, BackfillProgress, BackfillState, Pace};
use zm_api::service::search::index::IndexQueue;
use zm_api::service::search::mariadb::MariaDbVectorStore;
use zm_api::service::search::provider::{ChatProvider, EmbeddingProvider, RerankProvider};
use zm_api::service::search::store::{
    detect_backend, probe_mariadb_vector, Backend, EmbedKind, Embedding, Filter, Hit, UpsertItem,
    VectorStore,
};
use zm_api::service::search::{SearchResult, SearchService};
use zm_api::service::zmnext::EventIngestor;
use zm_api::streaming::source::protocol::{
    EVENT_DESCRIPTION, EVENT_DETECTION, EVENT_RECORDING_OPENING, EVENT_RECORDING_SAVED,
};
use zm_api::streaming::source::router::ControlReply;
use zm_api::streaming::source::{MonitorEvent, MonitorEventEnvelope};

#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn capability_probe_resolves_backend() {
    let db = get_test_db().await.expect("test db");

    // The functional probe (CREATE TEMPORARY TABLE … VECTOR(3)) — true only on a
    // native-vector server (MariaDB 11.8+ / MySQL 9+). The CI/dev box is MySQL
    // 8.0, so this is false.
    let native = probe_mariadb_vector(&db).await;

    for pref in [BackendPref::Auto, BackendPref::Mariadb] {
        let found = detect_backend(&db, pref).await;
        if native {
            assert_eq!(found, Ok(Backend::Mariadb));
        } else {
            let why = found.unwrap_err();
            assert!(why.contains("MariaDB 11.8"), "{why}");
        }
    }
    // These never probe, and there is nothing behind them.
    for pref in [
        BackendPref::Sqlite,
        BackendPref::Postgres,
        BackendPref::None,
    ] {
        assert!(detect_backend(&db, pref).await.is_err());
    }
}

/// `auto` on a server without vectors had search on, and every search empty.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn search_is_off_with_a_reason_without_vectors() {
    let db = Arc::new(get_test_db().await.expect("test db"));
    let config = SearchConfig {
        enabled: SearchEnabled::Auto,
        backfill: false,
        ..Default::default()
    };
    if probe_mariadb_vector(&db).await {
        eprintln!("skipping: this server has vectors");
        return;
    }
    let svc = SearchService::new(reqwest::Client::new(), db, config).await;
    assert!(!svc.enabled());
    let why = svc.off().expect("a reason");
    assert!(why.contains("MariaDB 11.8"), "{why}");
}

/// Serializes the tests that mutate the shared `zmnext_event_vectors` table.
/// They run in one binary (so concurrently by default) and both write/replace
/// rows + maintain the vector index; concurrent writers can InnoDB-deadlock, so
/// we take this lock for the duration of each.
static TABLE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Test event ids well outside any real range; cleaned up before + after.
const TEST_EVENT_IDS: [u64; 5] = [991_001, 991_002, 991_003, 991_004, 991_005];

async fn cleanup_test_vectors(db: &sea_orm::DatabaseConnection) {
    let ids = TEST_EVENT_IDS.map(|i| i.to_string()).join(",");
    let _ = db
        .execute_raw(Statement::from_string(
            db.get_database_backend(),
            format!("DELETE FROM zmnext_event_vectors WHERE event_id IN ({ids})"),
        ))
        .await;
}

/// Search only returns events that still exist.
async fn insert_events(db: &sea_orm::DatabaseConnection, ids: &[u64], monitor: u32) {
    for id in ids {
        db.execute_unprepared(&format!(
            "REPLACE INTO Events (Id, MonitorId, Name, Cause, StateId) \
             VALUES ({id}, {monitor}, 'search', 'test', 1)"
        ))
        .await
        .expect("insert event");
    }
}

async fn delete_events(db: &sea_orm::DatabaseConnection, ids: &[u64]) {
    let ids = ids.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
    db.execute_unprepared(&format!("DELETE FROM Events WHERE Id IN ({ids})"))
        .await
        .expect("delete events");
}

fn item(event_id: u64, vec: Vec<f32>, classes: &[&str], text: &str) -> UpsertItem {
    UpsertItem {
        event_id,
        monitor_id: 990_005,
        ts: 1_700_000_000 + event_id as i64,
        kind: EmbedKind::Text,
        vec: Embedding(vec),
        classes: classes.iter().map(|s| s.to_string()).collect(),
        text: text.to_string(),
    }
}

#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn mariadb_vector_round_trip() {
    let _guard = TABLE_LOCK.lock().await;
    let db = get_test_db().await.expect("test db");

    // Self-skip where there is no native VECTOR (the dev box is MySQL 8.0); this
    // exercises end-to-end only on MariaDB 11.8+ (CI).
    if !probe_mariadb_vector(&db).await {
        eprintln!(
            "skipping mariadb_vector_round_trip: DB lacks native VECTOR (need MariaDB 11.8+)"
        );
        return;
    }

    let store = MariaDbVectorStore::new(Arc::new(get_test_db().await.unwrap()), 4);
    store.ensure_schema().await.expect("ensure_schema");
    cleanup_test_vectors(&db).await;
    insert_events(&db, &TEST_EVENT_IDS, 990_005).await;

    // 5 distinct events so FTS natural-language (50%-frequency rule) behaves.
    store
        .upsert(&[
            item(
                991_001,
                vec![1.0, 0.0, 0.0, 0.0],
                &["person"],
                "a person leaves a package at the door",
            ),
            item(
                991_002,
                vec![0.0, 1.0, 0.0, 0.0],
                &["car"],
                "a red car drives past the driveway",
            ),
            item(
                991_003,
                vec![0.9, 0.1, 0.0, 0.0],
                &["person"],
                "two people talking near the gate",
            ),
            item(
                991_004,
                vec![0.0, 0.9, 0.1, 0.0],
                &["vehicle"],
                "a delivery van stops outside",
            ),
            item(
                991_005,
                vec![0.0, 0.0, 1.0, 0.0],
                &["animal"],
                "a cat walks across the lawn",
            ),
        ])
        .await
        .expect("upsert");

    // ANN: query nearest the "person at door" vector → 991_001 ranks first.
    let hits = store
        .search(
            &Embedding(vec![0.97, 0.03, 0.0, 0.0]),
            &Filter::default(),
            5,
        )
        .await
        .expect("search");
    assert!(!hits.is_empty(), "ANN returns hits");
    assert_eq!(
        hits[0].event_id, 991_001,
        "nearest is the person-at-door event"
    );

    // Pre-filter: a monitor we didn't insert yields nothing.
    let other = Filter {
        monitor_ids: vec![999],
        ..Default::default()
    };
    let none = store
        .search(&Embedding(vec![1.0, 0.0, 0.0, 0.0]), &other, 5)
        .await
        .expect("filtered search");
    assert!(none.is_empty(), "monitor pre-filter excludes all test rows");

    // FTS: lexical "car" finds the car event.
    let fts = store.fts("car", &Filter::default(), 5).await.expect("fts");
    assert!(
        fts.iter().any(|h| h.event_id == 991_002),
        "FTS finds the car event; got {:?}",
        fts.iter().map(|h| h.event_id).collect::<Vec<_>>()
    );

    // Upsert replace: re-ingesting an event keeps a single row.
    store
        .upsert(&[item(
            991_001,
            vec![1.0, 0.0, 0.0, 0.0],
            &["person"],
            "updated text",
        )])
        .await
        .expect("re-upsert");
    let row = db
        .query_one_raw(Statement::from_string(
            db.get_database_backend(),
            "SELECT COUNT(*) AS c FROM zmnext_event_vectors WHERE event_id = 991001".to_owned(),
        ))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        row.try_get::<i64>("", "c").unwrap(),
        1,
        "upsert replaced, not duplicated"
    );

    delete_events(&db, &TEST_EVENT_IDS).await;
    cleanup_test_vectors(&db).await;
}

// ---------------------------------------------------------------------------
// Full-stack SearchService round trip (embed → upsert → ANN+FTS → RRF → rerank,
// plus the count tool and `similar`). Uses a deterministic in-test embedder so
// retrieval order is predictable without a live inference endpoint. Distinct
// event ids / monitor from the store test above (and the same VECTOR(4) schema)
// so the two can run concurrently against the shared table.
// ---------------------------------------------------------------------------

const SVC_EVENT_IDS: [u64; 4] = [992_001, 992_002, 992_003, 992_004];
const SVC_MONITOR: u32 = 990_006;

async fn cleanup_svc_vectors(db: &sea_orm::DatabaseConnection) {
    let ids = SVC_EVENT_IDS.map(|i| i.to_string()).join(",");
    let _ = db
        .execute_raw(Statement::from_string(
            db.get_database_backend(),
            format!("DELETE FROM zmnext_event_vectors WHERE event_id IN ({ids})"),
        ))
        .await;
}

/// Deterministic bag-of-words embedder: identical text → identical vector, so an
/// exact-text query is guaranteed nearest. Width matches the VECTOR(dim) schema.
struct TestEmbed {
    dim: usize,
}

#[async_trait]
impl EmbeddingProvider for TestEmbed {
    async fn embed(&self, texts: &[String]) -> SearchResult<Vec<Embedding>> {
        Ok(texts
            .iter()
            .map(|t| {
                let mut v = vec![0.0f32; self.dim];
                for w in t.to_lowercase().split_whitespace() {
                    let h = w
                        .bytes()
                        .fold(0u64, |a, b| a.wrapping_mul(131).wrapping_add(b as u64));
                    v[(h as usize) % self.dim] += 1.0;
                }
                Embedding(v)
            })
            .collect())
    }
}

/// Reranks by query word-overlap (no network).
struct TestRerank;

#[async_trait]
impl RerankProvider for TestRerank {
    async fn rerank(&self, query: &str, docs: &[String]) -> SearchResult<Vec<f32>> {
        let q: std::collections::HashSet<&str> = query.split_whitespace().collect();
        Ok(docs
            .iter()
            .map(|d| d.split_whitespace().filter(|w| q.contains(w)).count() as f32)
            .collect())
    }
}

/// No router LLM in tests → answers degrade to citations only.
struct TestChat;

#[async_trait]
impl ChatProvider for TestChat {
    async fn complete(&self, _system: &str, _user: &str) -> SearchResult<String> {
        Ok(String::new())
    }
    fn available(&self) -> bool {
        false
    }
}

#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn search_service_round_trip() {
    let _guard = TABLE_LOCK.lock().await;
    let db = get_test_db().await.expect("test db");
    if !probe_mariadb_vector(&db).await {
        eprintln!(
            "skipping search_service_round_trip: DB lacks native VECTOR (need MariaDB 11.8+)"
        );
        return;
    }

    let dim = 4u32;
    let store = Arc::new(MariaDbVectorStore::new(
        Arc::new(get_test_db().await.unwrap()),
        dim,
    ));
    store.ensure_schema().await.expect("ensure_schema");
    cleanup_svc_vectors(&db).await;
    insert_events(&db, &SVC_EVENT_IDS, SVC_MONITOR).await;

    let cfg = SearchConfig {
        enabled: SearchEnabled::On,
        embed_dim: dim,
        rerank: true,
        ..Default::default()
    };
    let svc = SearchService::with_components(
        cfg,
        Backend::Mariadb,
        store.clone(),
        Arc::new(TestEmbed { dim: dim as usize }),
        Arc::new(TestRerank),
        Arc::new(TestChat),
    );
    assert!(svc.enabled(), "On + Mariadb backend → enabled");

    // Index four events on one monitor.
    let docs: [(u64, &str, &[&str]); 4] = [
        (992_001, "person at the door", &["person"]),
        (992_002, "red car in the driveway", &["car"]),
        (992_003, "a cat on the lawn", &["animal"]),
        (992_004, "delivery van outside", &["vehicle"]),
    ];
    for (id, text, classes) in docs {
        let vec = TestEmbed { dim: 4 }.embed(&[text.into()]).await.unwrap();
        let mut row = item(id, vec[0].0.clone(), classes, text);
        row.monitor_id = SVC_MONITOR;
        store.upsert(&[row]).await.expect("upsert");
    }

    let mine = Filter {
        monitor_ids: vec![SVC_MONITOR],
        ..Default::default()
    };

    // Hybrid retrieval: an exact-text query surfaces its event first.
    let hits = svc
        .search("person at the door", &mine, 5)
        .await
        .expect("search");
    assert_eq!(
        hits[0].event_id,
        992_001,
        "exact-text match ranks first; got {:?}",
        hits.iter().map(|h| h.event_id).collect::<Vec<_>>()
    );

    // Class pre-filter narrows to the matching events.
    let cars = svc
        .search(
            "vehicle",
            &Filter {
                monitor_ids: vec![SVC_MONITOR],
                classes: vec!["car".to_string()],
                ..Default::default()
            },
            5,
        )
        .await
        .expect("class-filtered search");
    assert!(
        cars.iter().all(|h| h.event_id == 992_002),
        "class=car returns only the car event; got {:?}",
        cars.iter().map(|h| h.event_id).collect::<Vec<_>>()
    );

    // Monitor pre-filter: a monitor with no rows yields nothing.
    let none = svc
        .search(
            "person at the door",
            &Filter {
                monitor_ids: vec![9999],
                ..Default::default()
            },
            5,
        )
        .await
        .expect("filtered search");
    assert!(none.is_empty(), "monitor pre-filter excludes all rows");

    // Count tool fires on "how many"; no LLM → no grounded answer.
    let out = svc
        .answer("how many events on this camera", &mine, 5)
        .await
        .expect("answer");
    assert_eq!(out.count, Some(4), "four distinct events indexed");
    assert!(out.answer.is_none(), "no router LLM → citations only");

    // "More like this": nearest neighbours of an event exclude itself.
    let similar = svc.similar(992_001, &mine, 5).await.expect("similar");
    assert!(
        similar.iter().all(|h| h.event_id != 992_001),
        "similar excludes the source event"
    );

    // Something deletes two of the events: zm-api, or ZoneMinder itself.
    delete_events(&db, &[992_001, 992_002]).await;
    let ids = |hits: Vec<zm_api::service::search::store::Hit>| {
        let mut ids: Vec<u64> = hits.iter().map(|h| h.event_id).collect();
        ids.sort_unstable();
        ids
    };
    let left = [992_003, 992_004];
    let hits = svc.search("person at the door", &mine, 5).await.unwrap();
    assert_eq!(ids(hits), left, "search returns no deleted event");
    let words = store.fts("person", &mine, 5).await.unwrap();
    assert!(words.is_empty(), "nor does the word search: {words:?}");
    let near = svc.similar(992_003, &mine, 5).await.unwrap();
    assert_eq!(ids(near), [992_004], "nor does similar");
    assert_eq!(store.count(&mine).await.unwrap(), 2, "nor are they counted");

    // Their descriptions go too.
    assert!(store.prune().await.unwrap() >= 2);
    let kept = db
        .query_all_raw(Statement::from_string(
            db.get_database_backend(),
            "SELECT event_id FROM zmnext_event_vectors \
             WHERE event_id BETWEEN 992001 AND 992004 ORDER BY event_id",
        ))
        .await
        .unwrap();
    let kept: Vec<u64> = kept
        .iter()
        .map(|r| r.try_get("", "event_id").unwrap())
        .collect();
    assert_eq!(kept, left);

    delete_events(&db, &SVC_EVENT_IDS).await;
    cleanup_svc_vectors(&db).await;
}

/// A store of its own tests' width, or `None` where there are no vectors.
async fn vector_store(db: &sea_orm::DatabaseConnection) -> Option<Arc<MariaDbVectorStore>> {
    migrate_test_db(db).await; // the text of an event is in a table of zm-api's
    if !probe_mariadb_vector(db).await {
        eprintln!("skipping: the database lacks native VECTOR (need MariaDB 11.8+)");
        return None;
    }
    let store = MariaDbVectorStore::new(Arc::new(get_test_db().await.unwrap()), 4);
    store.ensure_schema().await.expect("ensure_schema");
    Some(Arc::new(store))
}

/// Another `embed_dim`, or another model. Writes to the table would all fail.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn an_index_of_another_width_turns_search_off_with_a_reason() {
    let _guard = TABLE_LOCK.lock().await;
    let db = get_test_db().await.expect("test db");
    if vector_store(&db).await.is_none() {
        return;
    }
    let config = SearchConfig {
        enabled: SearchEnabled::On,
        embed_dim: 8,
        backfill: false,
        ..Default::default()
    };
    let svc = SearchService::new(reqwest::Client::new(), Arc::new(db), config).await;
    let why = svc.off().expect("a reason");
    assert!(why.contains("zmnext_event_vectors"), "{why}");
}

async fn drop_rows(db: &sea_orm::DatabaseConnection, first: u64, last: u64) {
    for sql in [
        format!("DELETE FROM zmnext_event_vectors WHERE event_id BETWEEN {first} AND {last}"),
        format!("DELETE FROM zmnext_event_labels WHERE event_id BETWEEN {first} AND {last}"),
        format!("DELETE FROM Events_Tags WHERE EventId BETWEEN {first} AND {last}"),
        format!("DELETE FROM Events WHERE Id BETWEEN {first} AND {last}"),
    ] {
        db.execute_unprepared(&sql).await.expect("clean up");
    }
}

fn event_ids(hits: &[Hit]) -> Vec<u64> {
    hits.iter().map(|h| h.event_id).collect()
}

/// The vector index knows nothing of a filter: it gave the nearest rows of all
/// time, and the filter then left none of them.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_filter_finds_events_that_are_not_the_nearest_of_all() {
    let _guard = TABLE_LOCK.lock().await;
    let db = get_test_db().await.expect("test db");
    let Some(store) = vector_store(&db).await else {
        return;
    };
    let (first, last) = (993_001, 993_400);
    drop_rows(&db, first, last).await;
    let ids: Vec<u64> = (first..=last).collect();
    insert_events(&db, &ids, 990_007).await;
    // Nearly all are just what is asked for. The three of the day asked about
    // are not as near.
    let wanted = [993_010, 993_020, 993_030];
    let items: Vec<UpsertItem> = ids
        .iter()
        .map(|id| {
            let mut it = item(*id, vec![1.0, 0.001 * (id % 97) as f32, 0.0, 0.0], &[], "x");
            it.monitor_id = 990_007;
            it.ts = 1_000;
            if wanted.contains(id) {
                it.vec = Embedding(vec![0.2, 1.0, 0.0, 0.0]);
                it.ts = 5_000;
            }
            it
        })
        .collect();
    store.upsert(&items).await.unwrap();

    let day = Filter {
        from: Some(4_000),
        to: Some(6_000),
        ..Default::default()
    };
    // As it is, and as when more rows match than are compared outright.
    let db2 = Arc::new(get_test_db().await.unwrap());
    let index_first = MariaDbVectorStore::new(db2, 4).with_exact_rows(1);
    for store in [&*store, &index_first] {
        let hits = store
            .search(&Embedding(vec![1.0, 0.0, 0.0, 0.0]), &day, 10)
            .await
            .unwrap();
        let mut found = event_ids(&hits);
        found.sort_unstable();
        assert_eq!(found, wanted);
        assert!(hits.iter().all(|h| h.monitor_id == 990_007));
        let near = store.similar(993_010, &day, 10).await.unwrap();
        assert_eq!(near.len(), 2, "{near:?}");
    }
    drop_rows(&db, first, last).await;
}

#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_class_is_matched_whole() {
    let _guard = TABLE_LOCK.lock().await;
    let db = get_test_db().await.expect("test db");
    let Some(store) = vector_store(&db).await else {
        return;
    };
    let (first, last) = (994_001, 994_003);
    drop_rows(&db, first, last).await;
    insert_events(&db, &[994_001, 994_002, 994_003], 990_008).await;
    let v = || vec![1.0, 0.0, 0.0, 0.0];
    let mut items = [
        item(994_001, v(), &["dog", "person"], "a"),
        item(994_002, v(), &["hot dog"], "b"),
        item(994_003, v(), &["dog"], "c"),
    ];
    items.iter_mut().for_each(|i| i.monitor_id = 990_008);
    store.upsert(&items).await.unwrap();
    // As zm-api wrote it before.
    db.execute_unprepared(
        "UPDATE zmnext_event_vectors SET classes = 'car dog' WHERE event_id = 994003",
    )
    .await
    .unwrap();

    let with = |any_of: Vec<Vec<&str>>| Filter {
        monitor_ids: vec![990_008],
        any_of: any_of
            .into_iter()
            .map(|g| g.into_iter().map(String::from).collect())
            .collect(),
        ..Default::default()
    };
    for (any_of, expected) in [
        (vec![vec!["dog"]], vec![994_003, 994_001]),
        (vec![vec!["hot dog"]], vec![994_002]),
        (vec![vec!["car", "person"]], vec![994_003, 994_001]),
        (vec![vec!["dog"], vec!["person"]], vec![994_001]),
        (vec![vec!["cat"]], vec![]),
    ] {
        let f = with(any_of);
        let found = store.recent(&f, 10).await.unwrap();
        assert_eq!(event_ids(&found), expected, "newest first, {f:?}");
        assert_eq!(store.count(&f).await.unwrap(), expected.len() as u64);
    }

    assert!(store.set_classes(994_002, &["cat".into()]).await.unwrap());
    assert!(!store.set_classes(994_999, &["cat".into()]).await.unwrap());
    let cats = store.recent(&with(vec![vec!["cat"]]), 10).await.unwrap();
    assert_eq!(event_ids(&cats), [994_002]);
    drop_rows(&db, first, last).await;
}

fn quick_backfill(store: Arc<MariaDbVectorStore>) -> (Backfill, Arc<Mutex<BackfillProgress>>) {
    let progress: Arc<Mutex<BackfillProgress>> = Default::default();
    let pace = Pace {
        rest: Duration::ZERO,
        retry: Duration::from_millis(10),
        again: Duration::from_secs(3600),
    };
    let embed = Arc::new(TestEmbed { dim: 4 });
    (
        Backfill::new(store, embed, pace, progress.clone()),
        progress,
    )
}

/// The question of the brief: events from before search was on, some with a car
/// and some from yesterday, and "how many cars yesterday".
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn older_events_are_indexed_and_the_cars_of_yesterday_counted() {
    let _guard = TABLE_LOCK.lock().await;
    let db = get_test_db().await.expect("test db");
    let Some(store) = vector_store(&db).await else {
        return;
    };
    let (first, last) = (995_001, 995_020);
    drop_rows(&db, first, last).await;

    let now = jiff::Zoned::now();
    let days_ago = |days: i64, hour: i8| {
        now.date()
            .checked_sub(jiff::Span::new().days(days))
            .unwrap()
            .at(hour, 30, 0, 0)
            .strftime("%F %T")
            .to_string()
    };
    let ended = |start: &str| format!("'{start}' + INTERVAL 10 SECOND");
    let events: Vec<(u64, String, String, Option<&str>)> = [
        (995_001, days_ago(1, 8), Some("A red car stops at the gate")),
        (995_002, days_ago(1, 23), Some("Two cars pass")),
        (995_003, days_ago(1, 9), Some("a man walks his dog")),
        (995_004, days_ago(2, 9), Some("a car")),
        (995_005, days_ago(1, 10), Some("  \n")),
        (995_006, days_ago(1, 11), None),
        (995_007, days_ago(1, 12), Some("Motion: Driveway")),
    ]
    .into_iter()
    .map(|(id, start, notes)| {
        let end = ended(&start);
        (id, start, end, notes)
    })
    // Not over yet.
    .chain([(
        995_008,
        days_ago(1, 13),
        "NULL".into(),
        Some("a car arrives"),
    )])
    .collect();
    for (id, start, end, notes) in &events {
        let notes = notes.map_or("NULL".into(), |n| format!("'{n}'"));
        db.execute_unprepared(&format!(
            "REPLACE INTO Events (Id, MonitorId, Name, Cause, StateId, StartDateTime, \
             EndDateTime, Notes) VALUES ({id}, 990009, 'search', 'test', 1, '{start}', {end}, {notes})"
        ))
        .await
        .expect("insert event");
    }
    // A detector tagged this one, and wrote no more than where.
    db.execute_unprepared("INSERT IGNORE INTO Tags (Name) VALUES ('Car')")
        .await
        .unwrap();
    db.execute_unprepared(
        "INSERT INTO Events_Tags (TagId, EventId) \
         SELECT MIN(Id), 995007 FROM Tags WHERE Name = 'Car'",
    )
    .await
    .unwrap();

    let todo = store.unindexed(last + 1, None).await.unwrap();
    let mine: Vec<u64> = todo
        .events
        .iter()
        .map(|e| e.event_id)
        .filter(|id| *id >= first)
        .collect();
    assert_eq!(mine, [995_007, 995_004, 995_003, 995_002, 995_001]);

    // One is done already, as after a restart in the middle.
    let before = store.coverage().await.unwrap();
    store
        .upsert(&[item(995_003, vec![1.0; 4], &["person"], "already here")])
        .await
        .unwrap();
    assert_eq!(store.coverage().await.unwrap(), (before.0, before.1 + 1));

    let (backfill, progress) = quick_backfill(store.clone());
    backfill.run(None).await;
    let p = progress.lock().unwrap().clone();
    assert_eq!(p.state, BackfillState::Done, "{p:?}");
    assert!(p.total >= 5 && p.indexed >= 5, "{p:?}");
    let left = store.unindexed(last + 1, None).await.unwrap();
    assert!(
        left.events.iter().all(|e| e.event_id < first),
        "{:?}",
        left.events
    );

    let mine = Filter {
        monitor_ids: vec![990_009],
        ..Default::default()
    };
    let cfg = SearchConfig {
        enabled: SearchEnabled::On,
        embed_dim: 4,
        ..Default::default()
    };
    let svc = SearchService::with_components(
        cfg,
        Backend::Mariadb,
        store.clone(),
        Arc::new(TestEmbed { dim: 4 }),
        Arc::new(TestRerank),
        Arc::new(TestChat),
    );
    let out = svc
        .answer("how many cars yesterday", &mine, 10)
        .await
        .unwrap();
    assert_eq!(event_ids(&out.citations), [995_002, 995_007, 995_001]);
    assert_eq!(out.count, Some(3));
    assert_eq!(out.understood.unwrap().summary, "cars, yesterday");
    // Also those with no words, which the index doesn't have.
    let out = svc
        .answer("how many events yesterday", &mine, 10)
        .await
        .unwrap();
    assert_eq!(out.count, Some(7));
    let kept = svc.answer("how many dogs", &mine, 10).await.unwrap();
    assert_eq!(kept.count, Some(0), "the row that was there was left alone");
    drop_rows(&db, first, last).await;
}

/// What ingest says about events, one after the other: `queue_event` with what
/// the database has by then.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_queued_event_is_indexed_by_what_the_database_has() {
    let _guard = TABLE_LOCK.lock().await;
    let db = get_test_db().await.expect("test db");
    let Some(store) = vector_store(&db).await else {
        return;
    };
    drop_rows(&db, 996_001, 996_003).await;
    let svc = service(store.clone(), Arc::new(TestEmbed { dim: 4 }));
    let labels = ["car".to_string(), "person".to_string()];

    // Nothing described this one, but the detector knew what was in it.
    insert_ended_event(&db, 996_001, 990_010, " ").await;
    svc.save_labels(996_001, &labels).await.unwrap();
    svc.queue_event(996_001);
    wait_for_row(&db, 996_001, ("car, person", "car,person,")).await;
    // It is described after all.
    let set_notes = |text: &str| format!("UPDATE Events SET Notes = '{text}' WHERE Id = 996001");
    db.execute_unprepared(&set_notes("a man")).await.unwrap();
    svc.queue_event(996_001);
    wait_for_row(&db, 996_001, ("a man", "car,person,")).await;

    // This one was described when only the person was seen.
    insert_ended_event(&db, 996_002, 990_010, "a man").await;
    svc.save_labels(996_002, &labels[1..]).await.unwrap();
    svc.queue_event(996_002);
    wait_for_row(&db, 996_002, ("a man", "person,")).await;
    svc.save_labels(996_002, &labels).await.unwrap();
    svc.queue_event(996_002);
    wait_for_row(&db, 996_002, ("a man", "car,person,")).await;

    // There is nothing to say about this one, and that one is gone.
    insert_ended_event(&db, 996_003, 990_010, " ").await;
    svc.queue_event(996_003);
    svc.queue_event(996_004);

    let mine = Filter {
        monitor_ids: vec![990_010],
        ..Default::default()
    };
    let out = svc.answer("how many cars", &mine, 10).await.unwrap();
    assert_eq!(out.count, Some(2));
    assert!(row(&db, 996_003).await.is_none());
    drop_rows(&db, 996_001, 996_003).await;
}

/// The queue had no room, or the model server was away.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn the_backfill_finds_what_the_queue_dropped() {
    let _guard = TABLE_LOCK.lock().await;
    let db = get_test_db().await.expect("test db");
    let Some(store) = vector_store(&db).await else {
        return;
    };
    drop_rows(&db, 1_000_101, 1_000_104).await;
    let labels = ["car".to_string()];
    // One that only has labels, one with a text, one that got another text after
    // it was indexed, and one that is as it should be.
    insert_ended_event(&db, 1_000_101, 990_016, " ").await;
    store.save_labels(1_000_101, &labels).await.unwrap();
    insert_ended_event(&db, 1_000_102, 990_016, "a dog").await;
    insert_ended_event(&db, 1_000_103, 990_016, "\u{95e8} a parcel ").await;
    insert_ended_event(&db, 1_000_104, 990_016, " a man ").await;
    store.save_labels(1_000_103, &labels).await.unwrap();
    store
        .upsert(&[
            item(1_000_103, vec![1.0; 4], &["car"], "a man"),
            item(1_000_104, vec![1.0; 4], &["person"], "a man"),
        ])
        .await
        .unwrap();
    let since = jiff::Timestamp::now().as_second() - 3600;
    let mut outdated = store.outdated(since).await.unwrap();
    outdated.retain(|id| (1_000_101..=1_000_104).contains(id));
    assert_eq!(outdated, [1_000_103]);

    // As zm-api runs it, an hour after the first walk.
    let embed: Arc<dyn EmbeddingProvider> = Arc::new(TestEmbed { dim: 4 });
    let queue = IndexQueue::start(store.clone(), embed.clone());
    let (backfill, _) = quick_backfill(store.clone());
    backfill.with_queue(queue).run(Some(since)).await;
    wait_for_row(&db, 1_000_101, ("car", "car,")).await;
    wait_for_row(&db, 1_000_102, ("a dog", "dog,")).await;
    wait_for_row(&db, 1_000_103, ("\u{95e8} a parcel", "car,")).await;
    wait_for_row(&db, 1_000_104, ("a man", "person,")).await;
    assert!(store
        .outdated(since)
        .await
        .unwrap()
        .iter()
        .all(|id| !(1_000_101..=1_000_104).contains(id)));

    // Labels go with their event.
    delete_events(&db, &[1_000_101]).await;
    store.prune().await.unwrap();
    let left = store.event(1_000_101).await.unwrap();
    assert_eq!(left, None);
    let rows = db
        .query_all_raw(Statement::from_string(
            db.get_database_backend(),
            "SELECT event_id FROM zmnext_event_labels WHERE event_id = 1000101",
        ))
        .await
        .unwrap();
    assert!(rows.is_empty());
    drop_rows(&db, 1_000_101, 1_000_104).await;
}

/// How the backfill tells a bad event from a database that takes nothing.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_trial_write_leaves_nothing() {
    let _guard = TABLE_LOCK.lock().await;
    let db = get_test_db().await.expect("test db");
    let Some(store) = vector_store(&db).await else {
        return;
    };
    store.check_writes().await.unwrap();
    let left = db
        .query_all_raw(Statement::from_string(
            db.get_database_backend(),
            "SELECT id FROM zmnext_event_vectors WHERE event_id IS NULL",
        ))
        .await
        .unwrap();
    assert!(left.is_empty());
}

/// A service over `store`, without a model to rerank or answer.
fn service(store: Arc<MariaDbVectorStore>, embed: Arc<dyn EmbeddingProvider>) -> SearchService {
    let cfg = SearchConfig {
        enabled: SearchEnabled::On,
        embed_dim: 4,
        ..Default::default()
    };
    SearchService::with_components(
        cfg,
        Backend::Mariadb,
        store,
        embed,
        Arc::new(TestRerank),
        Arc::new(TestChat),
    )
}

/// The text and classes of an event's row.
async fn row(db: &sea_orm::DatabaseConnection, event_id: u64) -> Option<(String, String)> {
    db.query_one_raw(Statement::from_string(
        db.get_database_backend(),
        format!("SELECT `text`, classes FROM zmnext_event_vectors WHERE event_id = {event_id}"),
    ))
    .await
    .unwrap()
    .map(|r| {
        (
            r.try_get("", "text").unwrap(),
            r.try_get("", "classes").unwrap(),
        )
    })
}

/// Wait up to five seconds for the row of an event to be as `wanted`.
async fn wait_for_row(db: &sea_orm::DatabaseConnection, event_id: u64, wanted: (&str, &str)) {
    let mut found = None;
    for _ in 0..100 {
        found = row(db, event_id).await;
        if found
            .as_ref()
            .is_some_and(|(t, c)| (t.as_str(), c.as_str()) == wanted)
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("event {event_id} has {found:?}, not {wanted:?}");
}

/// An event of a minute ago that lasted ten seconds.
async fn insert_ended_event(db: &sea_orm::DatabaseConnection, id: u64, monitor: u32, notes: &str) {
    let start = jiff::Zoned::now() - jiff::Span::new().minutes(1);
    let start = start.strftime("%F %T");
    db.execute_unprepared(&format!(
        "REPLACE INTO Events (Id, MonitorId, Name, Cause, StateId, StartDateTime, EndDateTime, \
         Notes) VALUES ({id}, {monitor}, 'search', 'test', 1, '{start}', \
         '{start}' + INTERVAL 10 SECOND, '{notes}')"
    ))
    .await
    .expect("insert event");
}

/// ZoneMinder updates an event while the index is cleaned.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn cleaning_the_index_does_not_wait_for_events() {
    let _guard = TABLE_LOCK.lock().await;
    let db = get_test_db().await.expect("test db");
    let Some(store) = vector_store(&db).await else {
        return;
    };
    let (first, last) = (1_010_001, 1_010_003);
    drop_rows(&db, first, last).await;
    insert_events(&db, &[1_010_001, 1_010_003], 990_011).await;
    let items: Vec<UpsertItem> = (first..=last)
        .map(|id| item(id, vec![1.0, 0.0, 0.0, 0.0], &[], "x"))
        .collect();
    store.upsert(&items).await.unwrap();

    let update = db.begin().await.unwrap();
    update
        .execute_unprepared("UPDATE Events SET Notes = 'y' WHERE Id IN (1010001, 1010003)")
        .await
        .unwrap();
    let pruned = tokio::time::timeout(Duration::from_secs(5), store.prune()).await;
    update.rollback().await.unwrap();
    let pruned = pruned.expect("it waits for the event's update").unwrap();
    assert!(pruned >= 1);
    assert!(row(&db, 1_010_001).await.is_some());
    assert!(row(&db, 1_010_002).await.is_none(), "its event is gone");
    assert!(row(&db, 1_010_003).await.is_some());
    drop_rows(&db, first, last).await;
}

/// Embeds, but while it works on `during` another writer gets in first.
struct Meanwhile {
    during: &'static str,
    store: Arc<MariaDbVectorStore>,
    /// The other writer's row, for the newest event of its monitor.
    other: UpsertItem,
}

#[async_trait]
impl EmbeddingProvider for Meanwhile {
    async fn embed(&self, texts: &[String]) -> SearchResult<Vec<Embedding>> {
        if texts.iter().any(|t| t == self.during) {
            let db = get_test_db().await.unwrap();
            let sql = format!(
                "SELECT MAX(Id) AS id FROM Events WHERE MonitorId = {}",
                self.other.monitor_id
            );
            let newest = db
                .query_one_raw(Statement::from_string(db.get_database_backend(), sql))
                .await
                .unwrap()
                .unwrap();
            let mut other = self.other.clone();
            other.event_id = newest.try_get("", "id").unwrap();
            self.store.upsert(&[other]).await?;
        }
        TestEmbed { dim: 4 }.embed(texts).await
    }
}

#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn the_backfill_leaves_a_row_that_came_in_the_meantime() {
    let _guard = TABLE_LOCK.lock().await;
    let db = get_test_db().await.expect("test db");
    let Some(store) = vector_store(&db).await else {
        return;
    };
    drop_rows(&db, 1_020_101, 1_020_101).await;
    insert_ended_event(&db, 1_020_101, 990_012, "Motion: Drive").await;
    let mut other = item(0, vec![1.0; 4], &["person"], "A man climbs the fence.");
    other.monitor_id = 990_012;
    let embed = Arc::new(Meanwhile {
        during: "Motion: Drive",
        store: store.clone(),
        other,
    });
    let pace = Pace {
        rest: Duration::ZERO,
        retry: Duration::from_millis(10),
        again: Duration::from_secs(3600),
    };
    Backfill::new(store, embed, pace, Default::default())
        .run(None)
        .await;
    let found = row(&db, 1_020_101).await.unwrap();
    assert_eq!(found.0, "A man climbs the fence.");
    assert_eq!(found.1, "person,");
    drop_rows(&db, 1_020_101, 1_020_101).await;
}

/// A database made with latin1 gave the table latin1 too.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn an_index_of_a_latin1_database_takes_any_text() {
    let _guard = TABLE_LOCK.lock().await;
    let db = get_test_db().await.expect("test db");
    let Some(store) = vector_store(&db).await else {
        return;
    };
    drop_rows(&db, 1_030_201, 1_030_202).await;
    insert_events(&db, &[1_030_201, 1_030_202], 990_013).await;
    let v = || vec![1.0, 0.0, 0.0, 0.0];
    let mut before = item(1_030_201, v(), &["person"], "caf\u{e9}");
    before.monitor_id = 990_013;
    store.upsert(&[before]).await.unwrap();
    db.execute_unprepared("ALTER TABLE zmnext_event_vectors CONVERT TO CHARACTER SET latin1")
        .await
        .unwrap();
    store.ensure_schema().await.unwrap();
    let mut after = item(1_030_202, v(), &["\u{95e8}"], "\u{95e8} \u{1f697}");
    after.monitor_id = 990_013;
    let written = store.upsert(&[after]).await;
    if written.is_err() {
        // Leave the table as the other tests expect it.
        db.execute_unprepared("ALTER TABLE zmnext_event_vectors CONVERT TO CHARACTER SET utf8mb4")
            .await
            .unwrap();
    }
    written.expect("a text latin1 does not have");
    assert_eq!(row(&db, 1_030_201).await.unwrap().0, "caf\u{e9}");
    assert_eq!(
        row(&db, 1_030_202).await.unwrap(),
        ("\u{95e8} \u{1f697}".into(), "\u{95e8},".into())
    );
    let mine = Filter {
        monitor_ids: vec![990_013],
        ..Default::default()
    };
    let near = store.search(&Embedding(v()), &mine, 5).await.unwrap();
    assert_eq!(near.len(), 2, "the vectors are still there");
    drop_rows(&db, 1_030_201, 1_030_202).await;
}

/// The backfill is off, and an event from before has a car in it.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_count_is_not_exact_when_events_are_not_indexed() {
    let _guard = TABLE_LOCK.lock().await;
    let db = get_test_db().await.expect("test db");
    let Some(store) = vector_store(&db).await else {
        return;
    };
    drop_rows(&db, 1_040_301, 1_040_303).await;
    insert_ended_event(&db, 1_040_301, 990_014, "a car").await;
    insert_ended_event(&db, 1_040_302, 990_014, " ").await;
    insert_ended_event(&db, 1_040_303, 990_015, "a car").await;
    let svc = service(store.clone(), Arc::new(TestEmbed { dim: 4 }));
    let on = |monitor| Filter {
        monitor_ids: vec![monitor],
        ..Default::default()
    };
    let out = svc.answer("how many cars", &on(990_014), 10).await.unwrap();
    assert_eq!(out.count, None);
    let approximate = out.approximate.unwrap();
    assert_eq!((approximate.count, approximate.indexing), (0, true));
    // Nothing is missing from the time asked about.
    let out = svc
        .answer("how many cars last week", &on(990_014), 10)
        .await
        .unwrap();
    assert_eq!((out.count, out.approximate), (Some(0), None));
    // With its row there, the count is exact. The event without text is known
    // to have nothing in it to count.
    store
        .upsert(&[item(1_040_301, vec![1.0; 4], &["car"], "a car")])
        .await
        .unwrap();
    db.execute_unprepared(
        "UPDATE zmnext_event_vectors SET monitor_id = 990014 WHERE event_id = 1040301",
    )
    .await
    .unwrap();
    let out = svc.answer("how many cars", &on(990_014), 10).await.unwrap();
    assert_eq!((out.count, out.approximate), (Some(1), None));
    drop_rows(&db, 1_040_301, 1_040_303).await;
}

/// An ingest task, and monitors to send events for.
struct Ingest {
    tx: tokio::sync::mpsc::Sender<MonitorEventEnvelope>,
    task: tokio::task::JoinHandle<()>,
    start: i64,
}

impl Ingest {
    fn new(db: &sea_orm::DatabaseConnection, search: SearchService) -> Self {
        let ingestor = EventIngestor::new(
            Arc::new(db.clone()),
            Default::default(),
            Default::default(),
            Some(Arc::new(search)),
        );
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        Self {
            tx,
            task: tokio::spawn(ingestor.run(rx)),
            start: jiff::Timestamp::now().as_second() - 60,
        }
    }

    async fn send(&self, monitor_id: u32, code: u16, after: i64, detail: &str) {
        self.tx
            .send(MonitorEventEnvelope {
                monitor_id,
                event: MonitorEvent {
                    code,
                    wall_clock_us: Some((self.start + after) as u64 * 1_000_000),
                    json_detail: Some(detail.into()),
                    ..Default::default()
                },
                reply: ControlReply::detached(),
            })
            .await
            .unwrap();
    }

    async fn finish(self) {
        drop(self.tx);
        self.task.await.unwrap();
    }
}

/// A monitor that records, and its events and rows gone at the end.
async fn recording_monitor(db: &sea_orm::DatabaseConnection, name: &str) -> (u32, RowGuard) {
    migrate_test_db(db).await;
    let monitor = insert_monitor(db, name).await.unwrap().id;
    db.execute_unprepared(&format!(
        "UPDATE Monitors SET Recording = 'Always' WHERE Id = {monitor}"
    ))
    .await
    .unwrap();
    (monitor, RowGuard::monitor(monitor))
}

async fn newest_event(db: &sea_orm::DatabaseConnection, monitor: u32) -> Option<u64> {
    let sql = format!("SELECT Id FROM Events WHERE MonitorId = {monitor} ORDER BY Id DESC LIMIT 1");
    db.query_one_raw(Statement::from_string(db.get_database_backend(), sql))
        .await
        .unwrap()
        .map(|r| r.try_get("", "Id").unwrap())
}

const CAR: &str = r#"{"objects":[{"label":"Car","confidence":0.9,"x":1,"y":1,"w":9,"h":9}]}"#;
const OPENING: &str = r#"{"clip_token":"s1"}"#;
const SAVED: &str = r#"{"clip_token":"s1","path":"/nowhere/s1.mp4","duration":20}"#;

/// A recording ends and no model ever described it.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_recording_that_ends_is_indexed_by_what_was_detected() {
    let _guard = TABLE_LOCK.lock().await;
    let db = get_test_db().await.expect("test db");
    let Some(store) = vector_store(&db).await else {
        return;
    };
    let (monitor, _monitor) = recording_monitor(&db, "search_labels").await;
    let ingest = Ingest::new(&db, service(store.clone(), Arc::new(TestEmbed { dim: 4 })));
    let start = ingest.start;
    ingest
        .send(monitor, EVENT_RECORDING_OPENING, 0, OPENING)
        .await;
    ingest.send(monitor, EVENT_DETECTION, 5, CAR).await;
    ingest.send(monitor, EVENT_RECORDING_SAVED, 20, SAVED).await;
    ingest.finish().await;
    let event = newest_event(&db, monitor).await.unwrap();
    wait_for_row(&db, event, ("car", "car,")).await;
    let mine = Filter {
        monitor_ids: vec![monitor],
        ..Default::default()
    };
    let found = store.recent(&mine, 10).await.unwrap();
    assert_eq!(found[0].ts, start);
    drop_rows(&db, event, event).await;
}

/// A description comes while the objects of its event are being embedded. It
/// was replaced by "car", and never found again.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn labels_do_not_replace_a_description() {
    let _guard = TABLE_LOCK.lock().await;
    let db = get_test_db().await.expect("test db");
    let Some(store) = vector_store(&db).await else {
        return;
    };
    let (monitor, _monitor) = recording_monitor(&db, "search_race").await;
    let mut other = item(0, vec![1.0; 4], &["person"], "A courier leaves a parcel.");
    other.monitor_id = monitor;
    let embed = Arc::new(Meanwhile {
        during: "car",
        store: store.clone(),
        other,
    });
    let ingest = Ingest::new(&db, service(store, embed));
    ingest
        .send(monitor, EVENT_RECORDING_OPENING, 0, OPENING)
        .await;
    ingest.send(monitor, EVENT_DETECTION, 5, CAR).await;
    ingest.send(monitor, EVENT_RECORDING_SAVED, 20, SAVED).await;
    ingest.finish().await;
    let event = newest_event(&db, monitor).await.unwrap();
    wait_for_row(&db, event, ("A courier leaves a parcel.", "car,")).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    wait_for_row(&db, event, ("A courier leaves a parcel.", "car,")).await;
    drop_rows(&db, event, event).await;
}

/// Takes its time.
struct SlowEmbed(Duration);

#[async_trait]
impl EmbeddingProvider for SlowEmbed {
    async fn embed(&self, texts: &[String]) -> SearchResult<Vec<Embedding>> {
        tokio::time::sleep(self.0).await;
        TestEmbed { dim: 4 }.embed(texts).await
    }
}

/// zm-next waits for the event of a recording before it writes the clip.
#[tokio::test]
#[ignore = "requires the test database (APP_PROFILE=test-db)"]
async fn a_slow_model_server_does_not_hold_up_a_recording() {
    let _guard = TABLE_LOCK.lock().await;
    let db = get_test_db().await.expect("test db");
    let Some(store) = vector_store(&db).await else {
        return;
    };
    let (described, _described) = recording_monitor(&db, "search_slow").await;
    let (recorded, _recorded) = recording_monitor(&db, "search_other").await;
    let slow = Arc::new(SlowEmbed(Duration::from_secs(2)));
    let ingest = Ingest::new(&db, service(store, slow));
    ingest.send(described, EVENT_DETECTION, 0, CAR).await;
    let text = r#"{"text":"A red car stops at the gate."}"#;
    ingest.send(described, EVENT_DESCRIPTION, 1, text).await;
    let asked = std::time::Instant::now();
    ingest
        .send(recorded, EVENT_RECORDING_OPENING, 2, OPENING)
        .await;
    while newest_event(&db, recorded).await.is_none() {
        assert!(asked.elapsed() < Duration::from_secs(20));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let waited = asked.elapsed();
    // And the description is indexed all the same, by the objects of its event.
    let event = newest_event(&db, described).await.unwrap();
    wait_for_row(&db, event, ("A red car stops at the gate.", "car,")).await;
    ingest.finish().await;
    drop_rows(&db, event, event).await;
    let other = newest_event(&db, recorded).await.unwrap();
    drop_rows(&db, other, other).await;
    assert!(waited < Duration::from_secs(1), "it waited {waited:?}");
}
