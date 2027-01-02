//! `VectorStore` abstraction + runtime backend selection.
//!
//! One trait, several engine-specific impls (each hides its non-portable vector
//! SQL). The backend is chosen at startup by a **functional capability probe**
//! (not a version string), so a fork/patched server is detected correctly.
//! MariaDB's native `VECTOR` is the only one built. On another database search
//! is off, with a reason to show.

use async_trait::async_trait;
use sea_orm::{ConnectionTrait, DatabaseConnection, Statement};

use super::{understand, SearchResult};
use crate::configure::search::BackendPref;

/// A dense embedding vector.
#[derive(Debug, Clone, PartialEq)]
pub struct Embedding(pub Vec<f32>);

/// Whether an embedding came from text metadata or an image crop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbedKind {
    Text,
    Image,
}

impl EmbedKind {
    pub fn as_str(self) -> &'static str {
        match self {
            EmbedKind::Text => "text",
            EmbedKind::Image => "image",
        }
    }
}

/// One row to persist: the embedding plus the metadata needed to pre-filter and
/// to do lexical (FTS) search.
#[derive(Debug, Clone)]
pub struct UpsertItem {
    pub event_id: u64,
    pub monitor_id: u32,
    /// Event time, epoch seconds (indexed for time pre-filtering).
    pub ts: i64,
    pub kind: EmbedKind,
    pub vec: Embedding,
    /// Object/class labels for class pre-filtering.
    pub classes: Vec<String>,
    /// Embedded text, kept for FTS/BM25 and as the result snippet.
    pub text: String,
}

/// Metadata pre-filter applied **before** the ANN — the decisive property for
/// selective surveillance queries.
#[derive(Debug, Clone, Default)]
pub struct Filter {
    pub monitor_ids: Vec<u32>,
    pub from: Option<i64>,
    pub to: Option<i64>,
    /// An event needs all of these.
    pub classes: Vec<String>,
    /// And at least one of each group here.
    pub any_of: Vec<Vec<String>>,
}

impl Filter {
    pub fn is_empty(&self) -> bool {
        self.monitor_ids.is_empty()
            && self.from.is_none()
            && self.to.is_none()
            && !self.has_classes()
    }

    pub fn has_classes(&self) -> bool {
        !self.classes.is_empty() || !self.any_of.is_empty()
    }
}

/// One retrieved event.
#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub event_id: u64,
    pub monitor_id: u32,
    pub score: f32,
    pub ts: i64,
    pub snippet: String,
}

/// What an event can be found by.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EventText {
    pub event_id: u64,
    pub monitor_id: u32,
    /// When it started, epoch seconds.
    pub ts: i64,
    pub text: String,
    /// The names of its tags.
    pub tags: Vec<String>,
    /// What was detected in it, as [`VectorStore::save_labels`] kept it.
    pub labels: Vec<String>,
    /// The text of its row, when it has one.
    pub indexed: Option<String>,
}

impl EventText {
    /// The text to index: its own, or else what was detected.
    pub fn words(&self) -> String {
        let text = self.text.trim();
        if text.is_empty() {
            self.labels.join(", ")
        } else {
            text.to_string()
        }
    }

    /// The classes to index: what was detected and its tags. An event nothing
    /// was detected in gets those its text mentions.
    pub fn classes(&self) -> Vec<String> {
        let mut classes = self.labels.clone();
        let mentioned = if classes.is_empty() {
            understand::classes_in(&self.text)
        } else {
            Vec::new()
        };
        for class in self.tags.iter().chain(&mentioned) {
            if !classes.contains(class) {
                classes.push(class.clone());
            }
        }
        classes
    }
}

/// One step of a walk over the events, newest first.
#[derive(Debug, Clone, Default)]
pub struct EventPage {
    pub events: Vec<EventText>,
    /// Where the next step starts, or `None` after the oldest event.
    pub next: Option<u64>,
}

/// A pluggable vector index. Impls keep all engine-specific SQL internal.
#[async_trait]
pub trait VectorStore: Send + Sync {
    /// Create the index schema if absent (idempotent).
    async fn ensure_schema(&self) -> SearchResult<()>;
    /// Insert/replace embedding rows.
    async fn upsert(&self, items: &[UpsertItem]) -> SearchResult<()>;
    /// Insert the rows of events that have none. Others keep theirs: it can be
    /// newer than what this writer read.
    async fn insert_new(&self, items: &[UpsertItem]) -> SearchResult<()>;
    /// Whether the database takes rows at all. Leaves nothing behind.
    async fn check_writes(&self) -> SearchResult<()> {
        Ok(())
    }
    /// Vector ANN over the pre-filtered set, best-first, up to `k`.
    async fn search(&self, q: &Embedding, f: &Filter, k: usize) -> SearchResult<Vec<Hit>>;
    /// Lexical (FTS/BM25) search over the same pre-filtered set.
    async fn fts(&self, query: &str, f: &Filter, k: usize) -> SearchResult<Vec<Hit>>;
    /// "More like this": ANN using the stored vector of `event_id` (excluding
    /// itself), so the vector never round-trips through the app.
    async fn similar(&self, event_id: u64, f: &Filter, k: usize) -> SearchResult<Vec<Hit>>;
    /// Count of distinct events matching the metadata filter (the count tool —
    /// never let the LLM tally). When it names no class, that is every event,
    /// indexed or not.
    async fn count(&self, f: &Filter) -> SearchResult<u64>;
    /// The newest events matching the filter, for a query that says nothing else.
    async fn recent(&self, _f: &Filter, _k: usize) -> SearchResult<Vec<Hit>> {
        Ok(Vec::new())
    }
    /// Replace the classes of an event's row. `false` when it has none.
    async fn set_classes(&self, _event_id: u64, _classes: &[String]) -> SearchResult<bool> {
        Ok(false)
    }
    /// Add to what was detected in an event, for whoever indexes it.
    async fn save_labels(&self, _event_id: u64, _labels: &[String]) -> SearchResult<()> {
        Ok(())
    }
    /// What an event can be found by, as it is now. `None` when it is gone.
    async fn event(&self, _event_id: u64) -> SearchResult<Option<EventText>> {
        Ok(None)
    }
    /// The finished events started at `since` or later that got another text
    /// than the one in their row.
    async fn outdated(&self, _since: i64) -> SearchResult<Vec<u64>> {
        Ok(Vec::new())
    }
    /// Whether any event that a count with this filter would cover, by its
    /// monitor and time, has something to find it by and no row.
    async fn incomplete(&self, _f: &Filter) -> SearchResult<bool> {
        Ok(false)
    }
    /// The finished events that have text or labels and no row, among the next
    /// few older than `before` and started at `since` or later.
    async fn unindexed(&self, _before: u64, _since: Option<i64>) -> SearchResult<EventPage> {
        Ok(EventPage::default())
    }
    /// How many finished events have text or labels, and how many of those have
    /// a row.
    async fn coverage(&self) -> SearchResult<(u64, u64)> {
        Ok((0, 0))
    }
    /// Drop the rows of events that are gone, and say how many. Searches skip
    /// them already.
    async fn prune(&self) -> SearchResult<u64> {
        Ok(0)
    }
    /// Backend name for logs / `/search` diagnostics.
    fn backend(&self) -> &'static str;
}

/// The resolved backend after capability detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Mariadb,
    Sqlite,
    Postgres,
    /// No usable backend — search disabled.
    None,
}

impl Backend {
    pub fn as_str(self) -> &'static str {
        match self {
            Backend::Mariadb => "mariadb",
            Backend::Sqlite => "sqlite",
            Backend::Postgres => "postgres",
            Backend::None => "none",
        }
    }
}

/// Why search is off, in words for whoever looks at the search page.
pub const OFF_BY_SETTING: &str = "Event search is switched off. An administrator can turn it on \
     with enabled = \"auto\" in the [search] section of zm-api's settings.";
const OFF_NO_VECTORS: &str = "Event search needs MariaDB 11.8 or newer. This server's database \
     can't store the vectors it searches by.";
const OFF_NOT_BUILT: &str = "Event search is set to a backend zm-api doesn't have. Set backend = \
     \"auto\" in the [search] section of its settings, with MariaDB 11.8 or newer.";
pub const OFF_NO_INDEX: &str = "Event search is off because its index could not be created in the \
     database. zm-api's log says why.";
pub const OFF_OTHER_WIDTH: &str = "Event search is off because its index was made for another \
     embed_dim than the one in the [search] section of zm-api's settings. Set that back, or drop \
     the table zmnext_event_vectors and restart zm-api to index the events again.";

/// Pure backend decision given the configured preference and probe results, or
/// why there is none. Separated from the async probe so it is unit-testable
/// without a DB.
pub fn choose_backend(pref: BackendPref, mariadb_native: bool) -> Result<Backend, &'static str> {
    match pref {
        BackendPref::None => Err(OFF_BY_SETTING),
        BackendPref::Auto | BackendPref::Mariadb if mariadb_native => Ok(Backend::Mariadb),
        BackendPref::Auto | BackendPref::Mariadb => Err(OFF_NO_VECTORS),
        // Future backends. Taking one for usable had search on and always empty.
        BackendPref::Sqlite | BackendPref::Postgres => Err(OFF_NOT_BUILT),
    }
}

/// Functionally probe the already-connected DB for native `VECTOR` support
/// (MariaDB 11.8+; MySQL 9 has the type but not the functions). Tests the
/// native vector **functions** with a self-contained `SELECT` rather than a version string (so forks/distro patches
/// are detected) — and rather than a temp table, which is unreliable here because
/// sea-orm's `DatabaseConnection` is a *pool*: `CREATE`/`DROP` can land on
/// different connections, leaving a lingering connection-scoped table that breaks
/// the next probe. A pure `SELECT` is idempotent and pool-safe.
pub async fn probe_mariadb_vector(db: &DatabaseConnection) -> bool {
    db.query_one_raw(Statement::from_string(
        db.get_database_backend(),
        "SELECT VEC_DISTANCE_COSINE(VEC_FromText('[1,2,3]'), VEC_FromText('[1,2,3]')) AS d",
    ))
    .await
    .is_ok()
}

/// Resolve the backend: probe the DB (when `auto`/`mariadb`) and apply
/// [`choose_backend`].
pub async fn detect_backend(
    db: &DatabaseConnection,
    pref: BackendPref,
) -> Result<Backend, &'static str> {
    let needs_probe = matches!(pref, BackendPref::Auto | BackendPref::Mariadb);
    let mariadb_native = needs_probe && probe_mariadb_vector(db).await;
    choose_backend(pref, mariadb_native)
}

/// The disabled store: every operation is a successful no-op. Used when search
/// is off, when no backend is available, or until a backend impl is wired.
pub struct NullVectorStore;

#[async_trait]
impl VectorStore for NullVectorStore {
    async fn ensure_schema(&self) -> SearchResult<()> {
        Ok(())
    }
    async fn upsert(&self, _items: &[UpsertItem]) -> SearchResult<()> {
        Ok(())
    }
    async fn insert_new(&self, _items: &[UpsertItem]) -> SearchResult<()> {
        Ok(())
    }
    async fn search(&self, _q: &Embedding, _f: &Filter, _k: usize) -> SearchResult<Vec<Hit>> {
        Ok(Vec::new())
    }
    async fn fts(&self, _query: &str, _f: &Filter, _k: usize) -> SearchResult<Vec<Hit>> {
        Ok(Vec::new())
    }
    async fn similar(&self, _event_id: u64, _f: &Filter, _k: usize) -> SearchResult<Vec<Hit>> {
        Ok(Vec::new())
    }
    async fn count(&self, _f: &Filter) -> SearchResult<u64> {
        Ok(0)
    }
    fn backend(&self) -> &'static str {
        "none"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choose_backend_honours_preference() {
        assert_eq!(
            choose_backend(BackendPref::Auto, true),
            Ok(Backend::Mariadb)
        );
        assert_eq!(
            choose_backend(BackendPref::Mariadb, true),
            Ok(Backend::Mariadb)
        );
        assert_eq!(choose_backend(BackendPref::None, true), Err(OFF_BY_SETTING));
    }

    /// `auto` used to fall back to sqlite, which isn't built: search was on and
    /// found nothing.
    #[test]
    fn without_a_backend_that_is_built_search_is_off_and_says_why() {
        for pref in [BackendPref::Auto, BackendPref::Mariadb] {
            assert_eq!(choose_backend(pref, false), Err(OFF_NO_VECTORS));
        }
        for pref in [BackendPref::Sqlite, BackendPref::Postgres] {
            for native in [true, false] {
                assert_eq!(choose_backend(pref, native), Err(OFF_NOT_BUILT));
            }
        }
    }

    #[test]
    fn what_an_event_is_found_by() {
        let event = |text: &str, tags: &[&str], labels: &[&str]| EventText {
            text: text.into(),
            tags: tags.iter().map(|t| t.to_string()).collect(),
            labels: labels.iter().map(|l| l.to_string()).collect(),
            ..Default::default()
        };
        let e = event(" A man walks past a car.\n", &["postman"], &["person"]);
        assert_eq!(e.words(), "A man walks past a car.");
        assert_eq!(e.classes(), ["person", "postman"], "not the car");
        let e = event("a man and a car", &["postman"], &[]);
        assert_eq!(e.classes(), ["postman", "person", "car"]);
        let e = event(" ", &["dog"], &["dog", "person"]);
        assert_eq!(e.words(), "dog, person");
        assert_eq!(e.classes(), ["dog", "person"]);
        assert_eq!(event("", &["dog"], &[]).words(), "");
    }

    #[tokio::test]
    async fn null_store_is_a_clean_noop() {
        let store = NullVectorStore;
        assert_eq!(store.backend(), "none");
        store.ensure_schema().await.unwrap();
        store
            .upsert(&[UpsertItem {
                event_id: 1,
                monitor_id: 2,
                ts: 0,
                kind: EmbedKind::Text,
                vec: Embedding(vec![0.0; 4]),
                classes: vec![],
                text: "x".into(),
            }])
            .await
            .unwrap();
        assert!(store
            .search(&Embedding(vec![0.0; 4]), &Filter::default(), 5)
            .await
            .unwrap()
            .is_empty());
        assert!(store
            .fts("car", &Filter::default(), 5)
            .await
            .unwrap()
            .is_empty());
    }
}
