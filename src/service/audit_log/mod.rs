//! The audit log: who did what, when, from where, and what it changed.
//!
//! [`layer`] wraps the whole API and writes one entry for each request that
//! changes something, going by the table in [`rules`]. A test fails when a
//! route that changes something is in neither that table nor its list of
//! exceptions. Handlers add what the request alone doesn't tell with
//! [`note`]. Work that no request asked for (retention, the zmdc socket, RTSP)
//! calls [`AuditLog::record`] itself.
//!
//! Recording only puts the entry in a queue; [`writer`] stores it. An entry
//! that can't be stored is written to the log file instead.

pub mod kinds;
pub mod layer;
pub mod mask;
pub mod query;
pub mod rules;
mod snapshot;
mod writer;

use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::ConnectInfo;
use axum::http::{Extensions, HeaderMap};
use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use utoipa::ToSchema;

use crate::configure::audit_log::AuditLogConfig;
use crate::util::rate_limit::IpKeyExtractor;
use mask::Row;

/// Entries that may wait to be stored. Past this they are lost, and logged.
const QUEUE: usize = 10_000;

/// Watching the same thing again within this long is still the same viewing,
/// and so are the byte ranges of one download.
const SAME_VIEWING: Duration = Duration::from_secs(10 * 60);

/// One field a change touched.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[schema(as = AuditChange)]
pub struct Change {
    /// The field, as the API spells it.
    #[schema(example = "name")]
    pub field: String,
    /// The value before. Null when there was none, or it is not shown.
    #[schema(example = "Front door")]
    pub old: Value,
    /// The value after. Null when there is none, or it is not shown.
    #[schema(example = "Side door")]
    pub new: Value,
    /// Part or all of the values was left out, because the field can hold a
    /// password, a token or a key.
    pub masked: bool,
}

/// How an attempt ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Success,
    /// Some of the servers it was sent to did it.
    Partial,
    /// The user may not do this.
    Denied,
    Failed,
    /// The client went away before the answer; it may have happened.
    Unknown,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Success => "success",
            Outcome::Partial => "partial",
            Outcome::Denied => "denied",
            Outcome::Failed => "failed",
            Outcome::Unknown => "unknown",
        }
    }
}

/// Who did it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Actor {
    User {
        id: u32,
        /// From the token, or looked up when it carries none.
        name: Option<String>,
        credential: &'static str,
    },
    /// Someone giving a name and password. Whose they are is looked up later:
    /// the name is kept only if there is such an account, because people type
    /// their password into the wrong box.
    SigningIn {
        name: String,
    },
    /// A part of zm-api, or a program on this machine.
    Service(&'static str),
    Unknown,
}

/// An entry on its way to the table.
#[derive(Debug, Clone)]
pub struct Entry {
    pub at: jiff::Timestamp,
    pub actor: Actor,
    pub client_ip: Option<IpAddr>,
    pub action: String,
    pub object_kind: &'static str,
    pub object_id: Option<String>,
    pub object_name: Option<String>,
    pub outcome: Outcome,
    pub status: Option<u16>,
    pub changes: Vec<Change>,
    pub details: serde_json::Map<String, Value>,
    /// The object's row, or the fields that identify it, to name it by. Not
    /// stored.
    pub row: Option<Row>,
}

impl Entry {
    pub fn new(actor: Actor, action: &str, object_kind: &'static str) -> Self {
        Self {
            at: jiff::Timestamp::now(),
            actor,
            client_ip: None,
            action: action.to_string(),
            object_kind,
            object_id: None,
            object_name: None,
            outcome: Outcome::Success,
            status: None,
            changes: Vec::new(),
            details: serde_json::Map::new(),
            row: None,
        }
    }

    pub fn object(mut self, id: impl ToString) -> Self {
        self.object_id = Some(id.to_string());
        self
    }

    pub fn detail(mut self, name: &str, value: impl Into<Value>) -> Self {
        self.details.insert(name.to_string(), value.into());
        self
    }

    pub fn outcome(mut self, outcome: Outcome) -> Self {
        self.outcome = outcome;
        self
    }
}

enum Message {
    Entry(Box<Entry>),
    Flush(oneshot::Sender<()>),
}

/// What makes two requests one viewing or one download.
#[derive(PartialEq, Eq, Hash)]
struct Seen {
    action: String,
    actor: Actor,
    object_id: Option<String>,
    /// Which of an event's videos.
    file: Option<String>,
    client_ip: Option<IpAddr>,
    outcome: Outcome,
}

/// Where entries are handed in.
pub struct AuditLog {
    queue: mpsc::Sender<Message>,
    record_viewing: bool,
    /// Which proxies may say who the client is, as for the rate limiter.
    clients: IpKeyExtractor,
    seen: DashMap<Seen, Instant>,
    /// Set at shutdown: a write that fails is not tried again.
    closing: AtomicBool,
}

impl AuditLog {
    fn new(
        config: &AuditLogConfig,
        clients: IpKeyExtractor,
    ) -> (Arc<Self>, mpsc::Receiver<Message>) {
        let (queue, entries) = mpsc::channel(QUEUE);
        let log = Arc::new(Self {
            queue,
            record_viewing: config.record_viewing,
            clients,
            seen: DashMap::new(),
            closing: AtomicBool::new(false),
        });
        (log, entries)
    }

    /// Start storing entries, and removing those past `retention_days`.
    /// `None` when the audit log is off.
    pub fn start(
        db: Arc<crate::client::database::DatabaseClient>,
        config: &AuditLogConfig,
        clients: IpKeyExtractor,
        server_id: Option<u32>,
    ) -> Option<Arc<Self>> {
        if !config.enabled {
            tracing::info!("audit log disabled in configuration");
            return None;
        }
        let (log, entries) = Self::new(config, clients);
        tokio::spawn(writer::run(
            Arc::downgrade(&log),
            entries,
            db.clone(),
            server_id,
        ));
        if config.retention_days > 0 {
            tokio::spawn(writer::expire_daily(
                Arc::downgrade(&log),
                db,
                config.retention_days,
            ));
        }
        tracing::info!(
            "audit log on (kept {} days, viewing {})",
            config.retention_days,
            if config.record_viewing {
                "recorded"
            } else {
                "not recorded"
            }
        );
        Some(log)
    }

    /// An audit log that hands its entries to a test instead of storing them.
    pub fn for_test(config: &AuditLogConfig, clients: IpKeyExtractor) -> (Arc<Self>, TestEntries) {
        let (log, entries) = Self::new(config, clients);
        (log, TestEntries(entries))
    }

    /// Who a request comes from, past the proxies we trust. Its headers are
    /// not believed from anyone else.
    pub fn client_ip(&self, extensions: &Extensions, headers: &HeaderMap) -> Option<IpAddr> {
        let peer = extensions.get::<ConnectInfo<SocketAddr>>()?.0.ip();
        Some(self.clients.client_ip(peer, headers))
    }

    /// Whether watching live and recorded video is recorded.
    pub fn records_viewing(&self) -> bool {
        self.record_viewing
    }

    /// Queue an entry. Never waits; one that doesn't fit is logged as lost.
    pub fn record(&self, entry: Entry) {
        use mpsc::error::TrySendError::{Closed, Full};
        match self.queue.try_send(Message::Entry(Box::new(entry))) {
            Ok(()) => {}
            Err(Full(Message::Entry(entry))) => lost(&entry, "the queue is full"),
            Err(Closed(Message::Entry(entry))) => lost(&entry, "the writer has stopped"),
            Err(_) => {}
        }
    }

    /// Queue an entry for watching or downloading, unless the same one was
    /// recorded a moment ago. A player asks many times for one viewing.
    pub fn record_once(&self, entry: Entry) {
        let key = Seen {
            action: entry.action.clone(),
            actor: entry.actor.clone(),
            object_id: entry.object_id.clone(),
            file: entry.details.get("name").map(Value::to_string),
            client_ip: entry.client_ip,
            outcome: entry.outcome,
        };
        let now = Instant::now();
        let again = self
            .seen
            .insert(key, now)
            .is_some_and(|last| now.duration_since(last) < SAME_VIEWING);
        if self.seen.len() > QUEUE {
            self.seen
                .retain(|_, last| now.duration_since(*last) < SAME_VIEWING);
        }
        if !again {
            self.record(entry);
        }
    }

    /// Store what is queued, waiting at most `limit`. For shutdown.
    pub async fn flush(&self, limit: Duration) {
        self.closing.store(true, Ordering::Relaxed);
        let (done, stored) = oneshot::channel();
        let flushed = tokio::time::timeout(limit, async {
            if self.queue.send(Message::Flush(done)).await.is_ok() {
                let _ = stored.await;
            }
        })
        .await;
        if flushed.is_err() {
            tracing::error!(
                "audit log: about {} entries were not stored before shutdown",
                self.queue.max_capacity() - self.queue.capacity()
            );
        }
    }
}

/// Say in the log file what the table will not hold. The entry's values were
/// masked when it was made; only the names of the changed fields are printed.
fn lost(entry: &Entry, why: &str) {
    let fields: Vec<&str> = entry.changes.iter().map(|c| c.field.as_str()).collect();
    let (user_id, user) = match &entry.actor {
        Actor::User { id, name, .. } => (Some(*id), name.as_deref()),
        Actor::Service(name) => (None, Some(*name)),
        Actor::SigningIn { .. } | Actor::Unknown => (None, None),
    };
    tracing::error!(
        at = %entry.at,
        user_id,
        user,
        client_ip = entry.client_ip.map(tracing::field::display),
        action = %entry.action,
        object_kind = entry.object_kind,
        object_id = entry.object_id.as_deref(),
        result = entry.outcome.as_str(),
        ?fields,
        "audit entry lost: {why}"
    );
}

/// The entries a test's requests produced.
pub struct TestEntries(mpsc::Receiver<Message>);

impl TestEntries {
    /// Those recorded since the last call.
    pub fn take(&mut self) -> Vec<Entry> {
        let mut out = Vec::new();
        while let Ok(message) = self.0.try_recv() {
            if let Message::Entry(entry) = message {
                out.push(*entry);
            }
        }
        out
    }
}

/// What handlers told the entry of the request being served.
#[derive(Default)]
struct Notes {
    signing_in: Option<String>,
    object_name: Option<String>,
    details: serde_json::Map<String, Value>,
}

tokio::task_local! {
    static NOTES: Arc<Mutex<Notes>>;
}

fn with_notes(f: impl FnOnce(&mut Notes)) {
    // Outside a recorded request there is nothing to add to.
    let _ = NOTES.try_with(|notes| {
        if let Ok(mut notes) = notes.lock() {
            f(&mut notes);
        }
    });
}

/// Add a detail to the entry of the request being served. It is stored as
/// given: never pass a password, a token or an address that may hold one.
pub fn note(name: &str, value: impl Into<Value>) {
    with_notes(|notes| {
        notes.details.insert(name.to_string(), value.into());
    });
}

/// Name what the request being served acts on, when its path doesn't.
pub fn note_name(name: &str) {
    with_notes(|notes| notes.object_name = Some(name.to_string()));
}

/// Say under which name someone is signing in.
pub fn note_sign_in(name: &str) {
    with_notes(|notes| notes.signing_in = Some(name.to_string()));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn log() -> (Arc<AuditLog>, TestEntries) {
        AuditLog::for_test(&AuditLogConfig::default(), IpKeyExtractor::new(false, &[]))
    }

    fn entry(action: &str) -> Entry {
        Entry::new(Actor::Service("test"), action, "system")
    }

    #[tokio::test]
    async fn one_viewing_is_one_entry() {
        let (log, mut entries) = log();
        for _ in 0..5 {
            log.record_once(entry("monitor.view").object(1));
        }
        log.record_once(entry("monitor.view").object(2));
        log.record_once(entry("monitor.view").object(1).outcome(Outcome::Denied));
        assert_eq!(entries.take().len(), 3);

        // An event can have several videos, and each is a download.
        for name in ["a.mp4", "b.mp4", "a.mp4"] {
            log.record_once(entry("event.download").object(1).detail("name", name));
        }
        assert_eq!(entries.take().len(), 2);
    }

    #[tokio::test]
    async fn a_full_queue_neither_waits_nor_fails() {
        let (log, mut entries) = log();
        for _ in 0..QUEUE + 5 {
            log.record(entry("system.restart"));
        }
        assert_eq!(entries.take().len(), QUEUE);
    }

    #[test]
    fn a_note_outside_a_request_does_nothing() {
        note("state", "on");
        note_sign_in("sam");
    }
}
