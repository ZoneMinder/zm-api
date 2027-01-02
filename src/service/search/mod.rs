//! Natural-language / semantic event search (zm-api side).
//!
//! zm-next emits the analysis (descriptions, detections); zm-api **owns
//! persistence + retrieval + the HTTP API**. Per-event embeddings are indexed
//! into a [`store::VectorStore`], which is MariaDB's native `VECTOR` today.
//! Without it search is off, and [`SearchService::off`] says why. All model
//! inference is **external local HTTP** — embeddings, rerank, and the LLM that
//! words the answer are chosen by URL, never in-process ONNX.
//!
//! What a query says about time and objects is read by rules
//! ([`understand`]). Events are indexed as they happen by [`index`], and those of
//! before by [`backfill`].

pub mod backfill;
pub mod cite;
pub mod fusion;
pub mod index;
pub mod mariadb;
pub mod provider;
pub mod store;
pub mod understand;

use std::sync::{Arc, Mutex, OnceLock};

use jiff::Zoned;
use sea_orm::DatabaseConnection;
use tracing::{info, warn};

use crate::configure::search::SearchConfig;
use backfill::{Backfill, BackfillProgress, Pace};
use index::IndexQueue;
use mariadb::MariaDbVectorStore;
use provider::{ChatProvider, EmbeddingProvider, HttpInference, RerankProvider};
use store::{Backend, Embedding, Filter, Hit, NullVectorStore, VectorStore};
use understand::{Reading, Understood};

/// Errors surfaced by the search subsystem. The HTTP layer maps these to
/// `AppError`.
#[derive(Debug, thiserror::Error)]
pub enum SearchError {
    /// Search is disabled or no backend is available.
    #[error("event search is disabled")]
    Disabled,
    /// A configured inference endpoint (embed/rerank/router) failed.
    #[error("inference provider error: {0}")]
    Provider(String),
    /// The vector backend failed.
    #[error("vector store error: {0}")]
    Store(String),
    /// The index was made for vectors of another width.
    #[error("the index holds vectors of {found} numbers, and embed_dim is {wanted}")]
    Width { found: u64, wanted: u32 },
    #[error(transparent)]
    Db(#[from] sea_orm::error::DbErr),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Join(#[from] tokio::task::JoinError),
}

/// How often the index drops the rows of deleted events.
const PRUNE_EVERY: std::time::Duration = std::time::Duration::from_secs(3600);

pub type SearchResult<T> = std::result::Result<T, SearchError>;

/// A count that doesn't answer the question as asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApproximateCount {
    pub count: u64,
    /// The words it leaves out of account.
    pub ignored: Vec<String>,
    /// Some events that it would cover are not in the index.
    pub indexing: bool,
}

impl ApproximateCount {
    /// The answer to the question, which a model would give as if it were exact.
    fn answer(&self, understood: Option<&str>) -> String {
        let mut why = Vec::new();
        if !self.ignored.is_empty() {
            let words = self.ignored.join("\", \"");
            why.push(format!(
                "it leaves out what was not understood: \"{words}\""
            ));
        }
        if self.indexing {
            why.push("some events are not in the search index".to_string());
        }
        let what = understood.map_or(String::new(), |u| format!(" for \"{u}\""));
        format!(
            "The count{what} is {}. This is not exact, because {}.",
            self.count,
            why.join(", and ")
        )
    }
}

/// The grounded result of a `/search` query.
#[derive(Debug, Clone, Default)]
pub struct SearchOutcome {
    /// A grounded NL answer when the router LLM is reachable; else `None` and the
    /// caller shows the citations directly.
    pub answer: Option<String>,
    /// The retrieved events (always present) — the verifiable ground truth.
    pub citations: Vec<Hit>,
    /// Exact count from the SQL count tool, for "how many …" queries.
    pub count: Option<u64>,
    /// The count when it can't be exact, in place of `count`.
    pub approximate: Option<ApproximateCount>,
    /// The time and objects read from the query's words, if any.
    pub understood: Option<Understood>,
}

/// Holds the resolved vector backend, config, and the inference providers.
/// Constructed once at startup; cheap to share via `Arc`.
pub struct SearchService {
    config: SearchConfig,
    backend: Backend,
    store: Arc<dyn VectorStore>,
    embed: Arc<dyn EmbeddingProvider>,
    rerank: Arc<dyn RerankProvider>,
    chat: Arc<dyn ChatProvider>,
    /// Why there is no backend.
    off: &'static str,
    backfill: Arc<Mutex<BackfillProgress>>,
    /// Started with the first event.
    queue: OnceLock<IndexQueue>,
}

impl SearchService {
    /// Assemble from explicit components (lets tests inject canned providers /
    /// stores). Most callers use [`Self::new`].
    pub fn with_components(
        config: SearchConfig,
        backend: Backend,
        store: Arc<dyn VectorStore>,
        embed: Arc<dyn EmbeddingProvider>,
        rerank: Arc<dyn RerankProvider>,
        chat: Arc<dyn ChatProvider>,
    ) -> Self {
        Self {
            config,
            backend,
            store,
            embed,
            rerank,
            chat,
            off: store::OFF_BY_SETTING,
            backfill: Default::default(),
            queue: OnceLock::new(),
        }
    }

    /// The same search over the connections of `db`, for reading only: what is
    /// indexed goes through the service this came from.
    pub fn reading_from(&self, db: Arc<DatabaseConnection>) -> Self {
        let store: Arc<dyn VectorStore> = match self.backend {
            Backend::Mariadb => Arc::new(MariaDbVectorStore::new(db, self.config.embed_dim)),
            _ => self.store.clone(),
        };
        Self::with_components(
            self.config.clone(),
            self.backend,
            store,
            self.embed.clone(),
            self.rerank.clone(),
            self.chat.clone(),
        )
    }

    /// Resolve the backend (probing the DB when `auto`/`mariadb`), build the
    /// matching store + HTTP inference providers, and create the schema.
    /// Off-by-default: when disabled, no probe runs and the store is the no-op
    /// [`NullVectorStore`]. Schema-creation failure degrades to disabled rather
    /// than failing startup.
    pub async fn new(
        client: reqwest::Client,
        db: Arc<DatabaseConnection>,
        config: SearchConfig,
    ) -> Self {
        let http = Arc::new(HttpInference::new(client, &config));
        let mut off = store::OFF_BY_SETTING;
        let mut backend = Backend::None;
        let mut store: Arc<dyn VectorStore> = Arc::new(NullVectorStore);
        if config.is_enabled() {
            match store::detect_backend(&db, config.backend).await {
                Ok(found) => {
                    let index = MariaDbVectorStore::new(db.clone(), config.embed_dim);
                    match index.ensure_schema().await {
                        Ok(()) => {
                            backend = found;
                            store = Arc::new(index);
                        }
                        Err(e) => {
                            warn!("event search is off: {e}");
                            off = match e {
                                SearchError::Width { .. } => store::OFF_OTHER_WIDTH,
                                _ => store::OFF_NO_INDEX,
                            };
                        }
                    }
                }
                Err(why) => {
                    warn!("event search is off: {why}");
                    off = why;
                }
            }
        }
        info!(
            "event search: enabled={:?} → backend={}",
            config.enabled,
            backend.as_str()
        );

        let service = Self {
            off,
            ..Self::with_components(config, backend, store, http.clone(), http.clone(), http)
        };
        if service.enabled() {
            tokio::spawn(prune_forever(service.store.clone()));
            if service.config.backfill {
                let work = Backfill::new(
                    service.store.clone(),
                    service.embed.clone(),
                    Pace::default(),
                    service.backfill.clone(),
                )
                .with_queue(service.queue().clone());
                tokio::spawn(work.run_forever());
            }
        }
        service
    }

    fn queue(&self) -> &IndexQueue {
        self.queue
            .get_or_init(|| IndexQueue::start(self.store.clone(), self.embed.clone()))
    }

    /// Build a disabled service synchronously (no DB probe) — for tests and the
    /// off path where no async resolution is needed.
    pub fn disabled(config: SearchConfig) -> Self {
        // A disabled service never sends a request, so skip system proxy
        // discovery: on macOS it scans the executable's directory, which takes
        // ~a minute per test when target/debug/deps is large.
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("http client");
        let http = Arc::new(HttpInference::new(client, &config));
        Self::with_components(
            config,
            Backend::None,
            Arc::new(NullVectorStore),
            http.clone(),
            http.clone(),
            http,
        )
    }

    /// True only when search is configured on *and* a usable backend resolved.
    pub fn enabled(&self) -> bool {
        self.config.is_enabled() && self.backend != Backend::None
    }

    /// Why search is off, for whoever wants to use it. `None` when it is on.
    pub fn off(&self) -> Option<&'static str> {
        (!self.enabled()).then_some(self.off)
    }

    /// How far the indexing of older events is.
    pub fn backfill(&self) -> BackfillProgress {
        self.backfill.lock().unwrap().clone()
    }

    pub fn backend(&self) -> Backend {
        self.backend
    }

    pub fn config(&self) -> &SearchConfig {
        &self.config
    }

    pub fn store(&self) -> &Arc<dyn VectorStore> {
        &self.store
    }

    /// Say that an event has something new to be found by: a text, or labels
    /// kept with [`Self::save_labels`]. Takes no time and never waits. What it is
    /// indexed by is read from the database when its turn comes, so save that
    /// first. An event there is no room for is logged, and left to the backfill.
    pub fn queue_event(&self, event_id: u64) {
        if self.enabled() {
            self.queue().send(event_id);
        }
    }

    /// Whether events `filter` would cover are not in the index yet, so that a
    /// count of objects may be too low.
    pub async fn incomplete(&self, filter: &Filter) -> SearchResult<bool> {
        self.store.incomplete(filter).await
    }

    /// Add to what was detected in an event, so that it is found and counted by its
    /// objects once it is indexed.
    pub async fn save_labels(&self, event_id: u64, labels: &[String]) -> SearchResult<()> {
        if !self.enabled() || labels.is_empty() {
            return Ok(());
        }
        self.store.save_labels(event_id, labels).await
    }

    /// Read the time and object words of a query, and add them to `filter`.
    pub fn read(&self, query: &str, filter: &Filter) -> (Reading, Filter) {
        let reading = understand::read(query, filter, &Zoned::now());
        let mut filter = filter.clone();
        if let Some(u) = &reading.understood {
            filter.from = filter.from.or(u.from);
            filter.to = filter.to.or(u.to);
            filter.any_of.extend(u.objects.iter().cloned());
        }
        (reading, filter)
    }

    /// Hybrid retrieval: embed the query, run vector ANN + lexical FTS over the
    /// pre-filtered set, fuse with RRF, and cross-encoder rerank the top-M.
    pub async fn search(&self, query: &str, filter: &Filter, k: usize) -> SearchResult<Vec<Hit>> {
        if !self.enabled() {
            return Err(SearchError::Disabled);
        }
        let qvec = self.embed_query(query).await?;
        let pool = (k * 4).max(20);
        let ann = self.store.search(&qvec, filter, pool).await?;
        let fts = self.store.fts(query, filter, pool).await?;

        let mut fused = fusion::reciprocal_rank_fusion(&[ann, fts], fusion::RRF_K);
        fused.truncate((k * 4).max(k)); // rerank window

        // Cross-encoder rerank (best-effort: keep RRF order if the endpoint fails).
        if self.config.rerank && fused.len() > 1 {
            let docs: Vec<String> = fused.iter().map(|h| h.snippet.clone()).collect();
            match self.rerank.rerank(query, &docs).await {
                Ok(scores) => {
                    for (h, s) in fused.iter_mut().zip(scores) {
                        h.score = s;
                    }
                    fused.sort_by(|a, b| {
                        b.score
                            .partial_cmp(&a.score)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    });
                }
                Err(e) => warn!("event search: the results are not reranked: {e}"),
            }
        }
        fused.truncate(k);
        Ok(fused)
    }

    /// "More like this" — events nearest the given event's stored embedding.
    pub async fn similar(
        &self,
        event_id: u64,
        filter: &Filter,
        k: usize,
    ) -> SearchResult<Vec<Hit>> {
        if !self.enabled() {
            return Err(SearchError::Disabled);
        }
        self.store.similar(event_id, filter, k).await
    }

    /// Answer a query: its time and object words narrow the events, hybrid
    /// retrieval ranks them for citations, the SQL count tool answers "how
    /// many …" intents, and (when the router LLM is reachable) a grounded NL
    /// answer is worded over the citations. Degrades gracefully without the LLM.
    pub async fn answer(
        &self,
        query: &str,
        filter: &Filter,
        k: usize,
    ) -> SearchResult<SearchOutcome> {
        if !self.enabled() {
            return Err(SearchError::Disabled);
        }
        let (reading, filter) = self.read(query, filter);
        let citations = match &reading.text {
            Some(text) => self.search(text, &filter, k).await?,
            // "cars yesterday" says all there is to say: list them.
            None => self.store.recent(&filter, k).await?,
        };
        let mut count = None;
        let mut approximate = None;
        if understand::is_count(query) {
            let found = self.store.count(&filter).await?;
            let indexing = filter.has_classes() && self.store.incomplete(&filter).await?;
            if reading.ignored.is_empty() && !indexing {
                count = Some(found);
            } else {
                approximate = Some(ApproximateCount {
                    count: found,
                    ignored: reading.ignored,
                    indexing,
                });
            }
        }
        let told = reading.understood.as_ref().map(|u| u.summary.as_str());
        let answer = if let Some(approximate) = &approximate {
            Some(approximate.answer(told))
        } else if self.chat.available() && !citations.is_empty() {
            match self.grounded_answer(query, &citations, count, told).await {
                Ok(answer) => {
                    let known: Vec<u64> = citations.iter().map(|h| h.event_id).collect();
                    let checked = cite::check(&answer, &known);
                    if checked.as_deref() != Some(answer.trim()) {
                        warn!("event search: the answer cited events that were not in the results; dropped");
                    }
                    checked
                }
                Err(e) => {
                    warn!("event search: no worded answer: {e}");
                    None
                }
            }
        } else {
            None
        };
        Ok(SearchOutcome {
            answer,
            citations,
            count,
            approximate,
            understood: reading.understood,
        })
    }

    async fn embed_query(&self, query: &str) -> SearchResult<Embedding> {
        self.embed
            .embed(&[query.to_string()])
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| SearchError::Provider("embed returned no vector".into()))
    }

    /// Closed-book, strict-citation prompt over the retrieved events.
    async fn grounded_answer(
        &self,
        query: &str,
        citations: &[Hit],
        count: Option<u64>,
        understood: Option<&str>,
    ) -> SearchResult<String> {
        let system = "You answer surveillance-event questions ONLY from the EVENTS provided, in \
             one to three plain sentences that say what was seen and when. \
             Cite the event id (e.g. [event 512]) for every claim. If the events don't answer \
             the question, say so. For 'how many' questions use the COUNT provided verbatim — \
             never tally the events yourself.";
        let now = Zoned::now();
        let show = "%A %d %B %Y %H:%M";
        let mut ctx = format!("NOW: {}\n", now.strftime(show));
        if let Some(c) = count {
            let of = understood.map_or(String::new(), |u| format!(" ({u})"));
            ctx.push_str(&format!("COUNT: {c} events{of}\n"));
        }
        ctx.push_str("EVENTS:\n");
        for h in citations {
            let when = jiff::Timestamp::from_second(h.ts)
                .map(|t| {
                    t.to_zoned(now.time_zone().clone())
                        .strftime(show)
                        .to_string()
                })
                .unwrap_or_default();
            ctx.push_str(&format!("[event {}] {when}: {}\n", h.event_id, h.snippet));
        }
        let user = format!("{ctx}\nQUESTION: {query}");
        self.chat.complete(system, &user).await
    }
}

/// Drop the rows of deleted events now and every [`PRUNE_EVERY`], so their
/// descriptions don't outlive them or crowd out events that still exist.
async fn prune_forever(store: Arc<dyn VectorStore>) {
    let mut tick = tokio::time::interval(PRUNE_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        match store.prune().await {
            Ok(0) => {}
            Ok(n) => info!("event search: dropped {n} index rows of deleted events"),
            Err(e) => warn!("event search: could not drop the rows of deleted events: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::provider::mock::MockInference;
    use super::store::{Embedding, Filter, Hit, UpsertItem, VectorStore};
    use super::*;
    use async_trait::async_trait;
    use std::sync::Arc;

    /// A canned store: fixed ANN / FTS lists and a fixed count, so we can test
    /// the service's fuse → rerank → truncate orchestration in isolation.
    struct CannedStore {
        ann: Vec<Hit>,
        fts: Vec<Hit>,
        count: u64,
        /// The filters `recent` and `count` were asked with.
        listed: Mutex<Vec<Filter>>,
        /// Older events are not indexed.
        incomplete: bool,
    }

    fn hit(id: u64, snippet: &str) -> Hit {
        Hit {
            event_id: id,
            monitor_id: 1,
            score: 0.0,
            ts: id as i64,
            snippet: snippet.to_string(),
        }
    }

    #[async_trait]
    impl VectorStore for CannedStore {
        async fn ensure_schema(&self) -> SearchResult<()> {
            Ok(())
        }
        async fn upsert(&self, _items: &[UpsertItem]) -> SearchResult<()> {
            Ok(())
        }
        async fn insert_new(&self, _items: &[UpsertItem]) -> SearchResult<()> {
            Ok(())
        }
        async fn incomplete(&self, f: &Filter) -> SearchResult<bool> {
            Ok(self.incomplete && f.from.is_none())
        }
        async fn search(&self, _q: &Embedding, _f: &Filter, _k: usize) -> SearchResult<Vec<Hit>> {
            Ok(self.ann.clone())
        }
        async fn fts(&self, _q: &str, _f: &Filter, _k: usize) -> SearchResult<Vec<Hit>> {
            Ok(self.fts.clone())
        }
        async fn similar(&self, _id: u64, _f: &Filter, _k: usize) -> SearchResult<Vec<Hit>> {
            Ok(self.ann.clone())
        }
        async fn count(&self, f: &Filter) -> SearchResult<u64> {
            self.listed.lock().unwrap().push(f.clone());
            Ok(self.count)
        }
        async fn recent(&self, f: &Filter, _k: usize) -> SearchResult<Vec<Hit>> {
            self.listed.lock().unwrap().push(f.clone());
            Ok(self.ann.clone())
        }
        fn backend(&self) -> &'static str {
            "canned"
        }
    }

    fn service(store: CannedStore) -> SearchService {
        let cfg = SearchConfig {
            enabled: crate::configure::search::SearchEnabled::On,
            ..Default::default()
        };
        let mock = Arc::new(MockInference { dim: 8 });
        SearchService::with_components(
            cfg,
            Backend::Mariadb,
            Arc::new(store),
            mock.clone(),
            mock.clone(),
            mock,
        )
    }

    #[tokio::test]
    async fn search_fuses_then_reranks_by_query_overlap() {
        // event 1 is only in ANN, event 2 in both, event 3 only in FTS. The mock
        // reranker scores by query word-overlap, so the doc matching the query
        // text must surface first regardless of RRF order.
        let store = CannedStore {
            ann: vec![hit(1, "car on driveway"), hit(2, "person at door")],
            fts: vec![hit(2, "person at door"), hit(3, "empty scene")],
            count: 7,
            listed: Default::default(),
            incomplete: false,
        };
        let svc = service(store);
        let hits = svc
            .search("person at door", &Filter::default(), 5)
            .await
            .unwrap();
        assert_eq!(hits[0].event_id, 2, "best query overlap ranks first");
        assert_eq!(hits.len(), 3, "deduped union of ANN + FTS");
    }

    #[tokio::test]
    async fn answer_runs_count_tool_for_how_many_and_skips_llm() {
        let store = CannedStore {
            ann: vec![hit(1, "person at door")],
            fts: vec![hit(1, "person at door")],
            count: 42,
            listed: Default::default(),
            incomplete: false,
        };
        let svc = service(store);
        // "how many" → count tool fires; the mock chat reports unavailable so the
        // grounded answer is omitted (citations still returned).
        let out = svc
            .answer("how many people", &Filter::default(), 5)
            .await
            .unwrap();
        assert_eq!(out.count, Some(42));
        assert!(out.answer.is_none(), "no LLM → no grounded answer");
        assert_eq!(out.citations.len(), 1);

        // A non-count query does not invoke the count tool.
        let out2 = svc
            .answer("person at the door", &Filter::default(), 5)
            .await
            .unwrap();
        assert!(out2.count.is_none());
    }

    /// "how many red cars" gave the number of cars, or of all events.
    #[tokio::test]
    async fn a_count_that_ignores_words_is_not_given_as_exact() {
        let svc = |chat| SearchService {
            chat,
            ..service(CannedStore {
                ann: vec![hit(1, "a red car")],
                fts: vec![],
                count: 10,
                listed: Default::default(),
                incomplete: false,
            })
        };
        let out = svc(Arc::new(Chat("There were 10 red cars [event 1].")))
            .answer("how many red cars", &Filter::default(), 5)
            .await
            .unwrap();
        assert_eq!(out.count, None);
        let approximate = out.approximate.unwrap();
        assert_eq!((approximate.count, approximate.indexing), (10, false));
        assert_eq!(approximate.ignored, ["red"]);
        assert_eq!(
            out.answer.as_deref(),
            Some(
                "The count for \"cars\" is 10. This is not exact, because it leaves out what was \
                 not understood: \"red\"."
            )
        );
    }

    #[tokio::test]
    async fn a_count_is_not_exact_while_events_are_not_indexed() {
        let svc = service(CannedStore {
            ann: vec![hit(1, "a car")],
            fts: vec![],
            count: 10,
            listed: Default::default(),
            incomplete: true,
        });
        let all = svc.answer("how many cars", &Filter::default(), 5).await;
        let all = all.unwrap();
        assert_eq!(all.count, None);
        assert!(all.approximate.unwrap().indexing);
        assert_eq!(
            all.answer.as_deref(),
            Some(
                "The count for \"cars\" is 10. This is not exact, because some events are not in \
                 the search index."
            )
        );
        // Those of yesterday are all there.
        let day = svc
            .answer("how many cars yesterday", &Filter::default(), 5)
            .await
            .unwrap();
        assert_eq!((day.count, day.approximate), (Some(10), None));
        // Events are counted where they are, not in the index.
        let events = svc.answer("how many events", &Filter::default(), 5).await;
        assert_eq!(events.unwrap().count, Some(10));
    }

    /// Says what it was told to, whatever it is asked.
    struct Chat(&'static str);

    #[async_trait]
    impl ChatProvider for Chat {
        async fn complete(&self, _system: &str, _user: &str) -> SearchResult<String> {
            Ok(self.0.to_string())
        }
    }

    #[tokio::test]
    async fn how_many_cars_yesterday_counts_the_cars_of_yesterday() {
        let store = Arc::new(CannedStore {
            ann: vec![hit(1, "a car")],
            fts: vec![],
            count: 3,
            listed: Default::default(),
            incomplete: false,
        });
        let svc = SearchService {
            store: store.clone(),
            ..service(CannedStore {
                ann: vec![],
                fts: vec![],
                count: 0,
                listed: Default::default(),
                incomplete: false,
            })
        };
        let out = svc
            .answer("how many cars yesterday", &Filter::default(), 5)
            .await
            .unwrap();
        assert_eq!(out.count, Some(3));
        let understood = out.understood.unwrap();
        assert_eq!(understood.summary, "cars, yesterday");
        let asked = store.listed.lock().unwrap().clone();
        assert_eq!(asked.len(), 2, "the events were listed and counted");
        for f in asked {
            assert_eq!(f.any_of, [["car"]]);
            assert_eq!((f.from, f.to), (understood.from, understood.to));
            assert!(f.from.is_some() && f.to.is_some());
        }
    }

    #[tokio::test]
    async fn an_answer_only_cites_events_that_were_found() {
        let found = || CannedStore {
            ann: vec![hit(1, "a red van")],
            fts: vec![],
            count: 0,
            listed: Default::default(),
            incomplete: false,
        };
        for (said, expected) in [
            (
                "A van came [event 1]. A thief came [event 2].",
                Some("A van came [event 1]."),
            ),
            ("A thief came [event 2].", None),
        ] {
            let svc = SearchService {
                chat: Arc::new(Chat(said)),
                ..service(found())
            };
            let out = svc
                .answer("a red van", &Filter::default(), 5)
                .await
                .unwrap();
            assert_eq!(out.answer.as_deref(), expected);
        }
    }

    #[tokio::test]
    async fn disabled_service_rejects_search() {
        let svc = SearchService::disabled(SearchConfig::default());
        assert!(!svc.enabled());
        assert_eq!(svc.off(), Some(store::OFF_BY_SETTING));
        assert!(matches!(
            svc.search("x", &Filter::default(), 5).await,
            Err(SearchError::Disabled)
        ));
    }
}
