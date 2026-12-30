//! Indexing the events that were there before search was.
//!
//! [`super::index`] does an event as it happens. This walks the older ones, newest
//! first, and indexes those that have text or labels and no row. What is left to
//! do is read from the database each time, so a restart goes on where it stopped.
//! It also finds what the other had to leave out: once an hour it looks at the
//! last day again.
//!
//! It gives way to everything else: small batches, one at a time, with a rest
//! after each at least as long as the batch took. The model server is then free
//! for searches half of the time.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tracing::{info, warn};
use utoipa::ToSchema;

use super::index::IndexQueue;
use super::provider::EmbeddingProvider;
use super::store::{EmbedKind, EventText, UpsertItem, VectorStore};
use super::{SearchError, SearchResult};
use crate::util::time::unix_now;

/// Events embedded in one request.
const BATCH: usize = 16;

/// How the work is spaced out.
#[derive(Debug, Clone, Copy)]
pub struct Pace {
    /// The least rest after a batch.
    pub rest: Duration,
    /// How long to leave a server that doesn't answer.
    pub retry: Duration,
    /// How often to look for events that got their text later: a hook writes it
    /// after the event is over, and ZoneMinder's own daemons index nothing.
    pub again: Duration,
}

impl Default for Pace {
    fn default() -> Self {
        Self {
            rest: Duration::from_millis(250),
            retry: Duration::from_secs(60),
            again: Duration::from_secs(3600),
        }
    }
}

/// Later walks go this far back.
const LATE_TEXT_SECS: i64 = 86_400;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum BackfillState {
    /// Search is off, or `backfill` is.
    #[default]
    Off,
    /// Counting or indexing.
    Running,
    /// Something it needs is not answering. It tries again by itself.
    Waiting,
    /// Every event that has text is in the index, but for the skipped ones.
    Done,
}

/// How far the indexing of older events is.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct BackfillProgress {
    pub state: BackfillState,
    /// Finished events that have text or something detected in them.
    pub total: u64,
    /// How many of those are in the index.
    pub indexed: u64,
    /// How many could not be indexed since zm-api started. The log names them.
    pub skipped: u64,
    /// Whether every event has been looked at since zm-api started. Only new
    /// ones are looked for after that.
    pub complete: bool,
    /// Until then, how far back it has come: the start of an event, epoch
    /// seconds.
    pub back_to: Option<i64>,
    /// When indexing started, epoch seconds.
    pub started_at: Option<i64>,
    /// When this last changed, epoch seconds.
    pub updated_at: Option<i64>,
    /// What it waits for, in the `waiting` state.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
}

pub struct Backfill {
    store: Arc<dyn VectorStore>,
    embed: Arc<dyn EmbeddingProvider>,
    pace: Pace,
    progress: Arc<Mutex<BackfillProgress>>,
    queue: Option<IndexQueue>,
}

impl Backfill {
    pub fn new(
        store: Arc<dyn VectorStore>,
        embed: Arc<dyn EmbeddingProvider>,
        pace: Pace,
        progress: Arc<Mutex<BackfillProgress>>,
    ) -> Self {
        Self {
            store,
            embed,
            pace,
            progress,
            queue: None,
        }
    }

    /// Send the events whose text has changed to `queue`. This only adds rows: it
    /// could otherwise replace a newer one.
    pub fn with_queue(self, queue: IndexQueue) -> Self {
        Self {
            queue: Some(queue),
            ..self
        }
    }

    pub async fn run_forever(self) {
        let mut since = None;
        loop {
            // From before this walk began: it can take days, waiting for a server
            // or for a long list, and events it is past already get left out then.
            let next = unix_now() - LATE_TEXT_SECS;
            self.run(since).await;
            tokio::time::sleep(self.pace.again).await;
            since = Some(next);
        }
    }

    /// Walk the events started at `since` or later once, waiting out any
    /// failure.
    pub async fn run(&self, since: Option<i64>) {
        self.note(|p| {
            p.state = BackfillState::Running;
            p.started_at.get_or_insert_with(unix_now);
        });
        self.recount().await;
        if let Some(since) = since {
            self.queue_outdated(since).await;
        }
        let mut before = u64::MAX;
        loop {
            match self.step(before, since).await {
                Ok(Some(next)) => {
                    before = next;
                    self.note(|p| {
                        p.state = BackfillState::Running;
                        p.problem = None;
                    });
                }
                Ok(None) => break,
                Err(e) => {
                    // Once for an outage, not once a try.
                    if self.progress.lock().unwrap().state != BackfillState::Waiting {
                        warn!("event search: indexing older events waits: {e}");
                    }
                    self.note(|p| {
                        p.state = BackfillState::Waiting;
                        p.problem = Some(problem(&e).into());
                    });
                    tokio::time::sleep(self.pace.retry).await;
                }
            }
        }
        self.recount().await;
        self.note(|p| {
            p.state = BackfillState::Done;
            p.complete = true;
            p.problem = None;
        });
        let p = self.progress.lock().unwrap().clone();
        info!(
            "event search: {} of {} events with text are indexed, {} skipped",
            p.indexed, p.total, p.skipped
        );
    }

    async fn queue_outdated(&self, since: i64) {
        let Some(queue) = &self.queue else {
            return;
        };
        match self.store.outdated(since).await {
            // The rest have another turn in an hour.
            Ok(events) => {
                events.into_iter().take_while(|id| queue.send(*id)).count();
            }
            Err(e) => warn!("event search: could not look for events with a new text: {e}"),
        }
    }

    /// Index one page of events, and say where the next begins.
    async fn step(&self, before: u64, since: Option<i64>) -> SearchResult<Option<u64>> {
        let page = self.store.unindexed(before, since).await?;
        for batch in page.events.chunks(BATCH) {
            let started = Instant::now();
            let mut done = batch.len();
            // One bad text fails all of them, so find it.
            if self.index(batch).await.is_err() {
                done = 0;
                for event in batch {
                    done += usize::from(self.index_or_skip(event).await?);
                }
            }
            self.note(|p| {
                p.indexed += done as u64;
                p.total = p.total.max(p.indexed);
                p.back_to = batch.last().map(|e| e.ts);
            });
            tokio::time::sleep(self.pace.rest.max(started.elapsed())).await;
        }
        Ok(page.next)
    }

    /// Index one event, or skip it when the fault is its own: the model server
    /// and the database work without it, and still not with it.
    async fn index_or_skip(&self, event: &EventText) -> SearchResult<bool> {
        let event_alone = std::slice::from_ref(event);
        if self.index(event_alone).await.is_ok() {
            return Ok(true);
        }
        self.embed.embed(&["a car".to_string()]).await?;
        self.store.check_writes().await?;
        let Err(e) = self.index(event_alone).await else {
            return Ok(true);
        };
        warn!(
            "event search: event {} could not be indexed and is skipped: {e}",
            event.event_id
        );
        self.note(|p| p.skipped += 1);
        Ok(false)
    }

    async fn index(&self, events: &[EventText]) -> SearchResult<()> {
        // ZoneMinder writes the same few words on most events ("Motion: All").
        let mut texts: Vec<String> = Vec::new();
        let places: Vec<usize> = events
            .iter()
            .map(|e| {
                let text = e.words();
                texts.iter().position(|t| *t == text).unwrap_or_else(|| {
                    texts.push(text);
                    texts.len() - 1
                })
            })
            .collect();
        let vectors = self.embed.embed(&texts).await?;
        if vectors.len() != texts.len() {
            return Err(SearchError::Provider("embed: vectors are missing".into()));
        }
        let items: Vec<UpsertItem> = events
            .iter()
            .zip(places)
            .map(|(e, place)| UpsertItem {
                event_id: e.event_id,
                monitor_id: e.monitor_id,
                ts: e.ts,
                kind: EmbedKind::Text,
                vec: vectors[place].clone(),
                classes: e.classes(),
                text: texts[place].clone(),
            })
            .collect();
        self.store.insert_new(&items).await
    }

    async fn recount(&self) {
        match self.store.coverage().await {
            Ok((total, indexed)) => self.note(|p| {
                p.total = total;
                p.indexed = indexed;
            }),
            Err(e) => warn!("event search: could not count the events to index: {e}"),
        }
    }

    fn note(&self, change: impl FnOnce(&mut BackfillProgress)) {
        let mut progress = self.progress.lock().unwrap();
        change(&mut progress);
        progress.updated_at = Some(unix_now());
    }
}

/// What to tell an administrator. The error itself can hold an address, and is
/// in the log.
fn problem(e: &SearchError) -> &'static str {
    match e {
        SearchError::Provider(_) => {
            "The embeddings server isn't answering, or its answer can't be used. zm-api's log \
             says why."
        }
        _ => "The database didn't take the work. zm-api's log says why.",
    }
}

#[cfg(test)]
mod tests {
    use super::super::store::{EventPage, Filter, Hit};
    use super::*;
    use crate::service::search::store::Embedding;
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Events in memory, given out a few at a time, and what was indexed.
    #[derive(Default)]
    struct Events {
        all: Vec<EventText>,
        rows: Mutex<Vec<UpsertItem>>,
        /// How many writes fail before one works.
        full: AtomicUsize,
    }

    #[async_trait]
    impl VectorStore for Events {
        async fn ensure_schema(&self) -> SearchResult<()> {
            Ok(())
        }
        async fn upsert(&self, _: &[UpsertItem]) -> SearchResult<()> {
            unreachable!("the backfill replaces no row")
        }
        async fn check_writes(&self) -> SearchResult<()> {
            let full = self
                .full
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
            match full {
                Ok(_) => Err(SearchError::Store("the disk is full".into())),
                Err(_) => Ok(()),
            }
        }
        async fn insert_new(&self, items: &[UpsertItem]) -> SearchResult<()> {
            self.check_writes().await?;
            for item in items {
                if item.text == "unwritable" {
                    return Err(SearchError::Store("Incorrect string value".into()));
                }
                let mut rows = self.rows.lock().unwrap();
                if !rows.iter().any(|r| r.event_id == item.event_id) {
                    rows.push(item.clone());
                }
            }
            Ok(())
        }
        async fn search(&self, _: &Embedding, _: &Filter, _: usize) -> SearchResult<Vec<Hit>> {
            Ok(vec![])
        }
        async fn fts(&self, _: &str, _: &Filter, _: usize) -> SearchResult<Vec<Hit>> {
            Ok(vec![])
        }
        async fn similar(&self, _: u64, _: &Filter, _: usize) -> SearchResult<Vec<Hit>> {
            Ok(vec![])
        }
        async fn count(&self, _: &Filter) -> SearchResult<u64> {
            Ok(0)
        }
        async fn unindexed(&self, before: u64, _: Option<i64>) -> SearchResult<EventPage> {
            let rows = self.rows.lock().unwrap();
            let page: Vec<&EventText> = self
                .all
                .iter()
                .rev()
                .filter(|e| e.event_id < before)
                .take(20)
                .collect();
            Ok(EventPage {
                next: page.last().map(|e| e.event_id),
                events: page
                    .into_iter()
                    .filter(|e| !rows.iter().any(|r| r.event_id == e.event_id))
                    .cloned()
                    .collect(),
            })
        }
        async fn coverage(&self) -> SearchResult<(u64, u64)> {
            Ok((
                self.all.len() as u64,
                self.rows.lock().unwrap().len() as u64,
            ))
        }
        fn backend(&self) -> &'static str {
            "memory"
        }
    }

    /// Refuses any text with "poison" in it, and everything for its first
    /// `down` requests.
    #[derive(Default)]
    struct Model {
        down: usize,
        asked: AtomicUsize,
        texts: AtomicUsize,
    }

    #[async_trait]
    impl EmbeddingProvider for Model {
        async fn embed(&self, texts: &[String]) -> SearchResult<Vec<Embedding>> {
            let n = self.asked.fetch_add(1, Ordering::SeqCst);
            if n < self.down || texts.iter().any(|t| t.contains("poison")) {
                return Err(SearchError::Provider("http://10.0.0.9 says no".into()));
            }
            self.texts.fetch_add(texts.len(), Ordering::SeqCst);
            Ok(vec![Embedding(vec![1.0]); texts.len()])
        }
    }

    fn event(id: u64, text: &str) -> EventText {
        EventText {
            event_id: id,
            monitor_id: 1,
            ts: 1_700_000_000 + id as i64,
            text: text.into(),
            ..Default::default()
        }
    }

    fn quick(store: &Arc<Events>, model: &Arc<Model>) -> Backfill {
        let pace = Pace {
            rest: Duration::ZERO,
            retry: Duration::ZERO,
            again: Duration::ZERO,
        };
        Backfill::new(store.clone(), model.clone(), pace, Default::default())
    }

    #[tokio::test]
    async fn every_event_with_text_is_indexed_once() {
        let mut all: Vec<EventText> = (1..=50).map(|i| event(i, "Motion: All")).collect();
        all[9] = event(10, " a man and his dog \n");
        all[9].tags = vec!["postman".into()];
        let store = Arc::new(Events {
            all,
            ..Default::default()
        });
        let model = Arc::new(Model::default());
        let b = quick(&store, &model);
        b.run(None).await;
        let p = b.progress.lock().unwrap().clone();
        assert_eq!(
            (p.state, p.total, p.indexed, p.skipped),
            (BackfillState::Done, 50, 50, 0)
        );
        let rows = store.rows.lock().unwrap().clone();
        assert_eq!(rows[0].event_id, 50, "newest first");
        let ten = rows.iter().find(|r| r.event_id == 10).unwrap();
        assert_eq!(ten.text, "a man and his dog");
        assert_eq!(ten.classes, ["postman", "person", "dog"]);
        assert_eq!(ten.ts, 1_700_000_010);
        assert!(model.texts.load(Ordering::SeqCst) < 10, "same text, one go");

        // A second run, as after a restart, has nothing to do.
        let asked = model.asked.load(Ordering::SeqCst);
        quick(&store, &model).run(None).await;
        assert_eq!(model.asked.load(Ordering::SeqCst), asked);
        assert_eq!(store.rows.lock().unwrap().len(), 50);
    }

    #[tokio::test]
    async fn a_text_the_model_refuses_is_skipped() {
        let all = (1..=20)
            .map(|i| event(i, if i == 7 { "poison" } else { "a car" }))
            .collect();
        let store = Arc::new(Events {
            all,
            ..Default::default()
        });
        let b = quick(&store, &Arc::new(Model::default()));
        b.run(None).await;
        let p = b.progress.lock().unwrap().clone();
        assert_eq!(
            (p.state, p.indexed, p.skipped),
            (BackfillState::Done, 19, 1)
        );
    }

    /// One event the database will not take, and nothing else left to do. It was
    /// tried for ever, and no event before it was indexed.
    #[tokio::test]
    async fn an_event_the_database_refuses_is_skipped() {
        for ids in [1..=20, 7..=7] {
            let all: Vec<EventText> = ids
                .map(|i| event(i, if i == 7 { "unwritable" } else { "a car" }))
                .collect();
            let good = all.len() as u64 - 1;
            let store = Arc::new(Events {
                all,
                ..Default::default()
            });
            let b = quick(&store, &Arc::new(Model::default()));
            tokio::time::timeout(Duration::from_secs(5), b.run(None))
                .await
                .expect("it goes on");
            let p = b.progress.lock().unwrap().clone();
            assert_eq!(
                (p.state, p.indexed, p.skipped),
                (BackfillState::Done, good, 1)
            );
        }
    }

    /// The database can be read and takes nothing: none of the events is to
    /// blame for that either.
    #[tokio::test]
    async fn a_database_that_takes_nothing_is_waited_for() {
        let store = Arc::new(Events {
            all: (1..=5).map(|i| event(i, "a car")).collect(),
            full: AtomicUsize::new(4),
            ..Default::default()
        });
        let b = quick(&store, &Arc::new(Model::default()));
        b.run(None).await;
        let p = b.progress.lock().unwrap().clone();
        assert_eq!((p.state, p.indexed, p.skipped), (BackfillState::Done, 5, 0));
    }

    /// A server that is down is not the events' fault: none is skipped.
    #[tokio::test]
    async fn a_server_that_is_down_is_waited_for() {
        let store = Arc::new(Events {
            all: (1..=5).map(|i| event(i, "a car")).collect(),
            ..Default::default()
        });
        let model = Arc::new(Model {
            down: 3,
            ..Default::default()
        });
        let mut b = quick(&store, &model);
        b.pace.retry = Duration::from_millis(200);
        let progress = b.progress.clone();
        let run = tokio::spawn(async move { b.run(None).await });
        tokio::time::sleep(Duration::from_millis(100)).await;
        let p = progress.lock().unwrap().clone();
        assert_eq!((p.state, p.indexed), (BackfillState::Waiting, 0));
        assert!(!p.problem.unwrap().contains("10.0.0.9"), "no addresses");
        run.await.unwrap();
        let p = progress.lock().unwrap().clone();
        assert_eq!(
            (p.state, p.indexed, p.skipped, p.problem),
            (BackfillState::Done, 5, 0, None)
        );
    }
}
