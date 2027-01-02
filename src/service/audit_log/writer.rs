//! Stores queued entries, and removes old ones.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};
use std::time::Duration;

use sea_orm::{DatabaseConnection, DbErr};
use tokio::sync::mpsc;

use super::kinds::{self, Label};
use super::mask::{short, Row};
use super::{lost, snapshot, Actor, AuditLog, Entry, Message};
use crate::client::database::DatabaseClient;
use crate::entity::audit_log::Model;
use crate::repo;

/// Entries stored in one statement.
const BATCH: usize = 100;

/// Waits between tries while the database is away. Entries queue meanwhile.
const RETRY: [Duration; 4] = [
    Duration::from_secs(1),
    Duration::from_secs(4),
    Duration::from_secs(15),
    Duration::from_secs(40),
];

/// How long one try may take.
const WRITE_LIMIT: Duration = Duration::from_secs(5);

/// The longest `changes` and `details` stored, under a TEXT column's 64 KiB.
const MAX_JSON: usize = 60_000;

pub(super) async fn run(
    log: Weak<AuditLog>,
    mut queue: mpsc::Receiver<Message>,
    db: Arc<DatabaseClient>,
    server_id: Option<u32>,
) {
    while let Some(first) = queue.recv().await {
        let mut batch = Vec::new();
        let mut flushed = None;
        let mut next = Some(first);
        while let Some(message) = next.take() {
            match message {
                Message::Entry(entry) => batch.push(*entry),
                Message::Flush(done) => {
                    flushed = Some(done);
                    break;
                }
            }
            if batch.len() < BATCH {
                next = queue.try_recv().ok();
            }
        }
        store(&log, db.as_ref(), batch, server_id).await;
        if let Some(done) = flushed {
            let _ = done.send(());
        }
    }
}

async fn store(
    log: &Weak<AuditLog>,
    db: &DatabaseConnection,
    mut batch: Vec<Entry>,
    server_id: Option<u32>,
) {
    if batch.is_empty() {
        return;
    }
    let closing = || {
        log.upgrade()
            .is_none_or(|log| log.closing.load(Ordering::Relaxed))
    };
    let mut waits = RETRY.iter();
    let mut named = false;
    let error = loop {
        if !named {
            named = tokio::time::timeout(WRITE_LIMIT, name_all(db, &mut batch))
                .await
                .unwrap_or(false);
        }
        let rows = batch.iter().map(|entry| row(entry, server_id)).collect();
        let error = match write(db, rows).await {
            Ok(()) => return,
            Err(e) => e,
        };
        match waits.next() {
            Some(wait) if !closing() => {
                tracing::warn!("audit log: can't store entries, trying again: {error}");
                tokio::time::sleep(*wait).await;
            }
            _ => break error,
        }
    };
    // One entry the database refuses must not take the others with it.
    for entry in &batch {
        let alone = if batch.len() > 1 && !closing() {
            write(db, vec![row(entry, server_id)]).await
        } else {
            Err(DbErr::Custom(error.to_string()))
        };
        if let Err(e) = alone {
            lost(entry, &e.to_string());
        }
    }
}

async fn write(db: &DatabaseConnection, rows: Vec<Model>) -> Result<(), DbErr> {
    tokio::time::timeout(WRITE_LIMIT, repo::audit_log::insert(db, rows))
        .await
        .unwrap_or_else(|_| Err(DbErr::Custom("the database took too long".to_string())))
}

/// Look up the names entries came without; false if any lookup failed. One
/// that fails leaves that entry without a name, not the others.
async fn name_all(db: &DatabaseConnection, batch: &mut [Entry]) -> bool {
    let mut all = true;
    for entry in batch {
        if let Err(e) = name_one(db, entry).await {
            tracing::debug!("audit log: a name was not found: {e}");
            all = false;
        }
    }
    all
}

async fn name_one(db: &DatabaseConnection, entry: &mut Entry) -> Result<(), DbErr> {
    match entry.actor.clone() {
        Actor::User {
            id,
            name: None,
            credential,
        } => {
            let user = repo::users::find_by_id(db, id).await.map_err(other)?;
            entry.actor = Actor::User {
                id,
                name: user.map(|user| user.username),
                credential,
            };
        }
        Actor::SigningIn { name } => {
            entry.actor = match repo::audit_log::account_named(db, &name).await? {
                Some((id, name)) => {
                    entry.object_id = Some(id.to_string());
                    entry.object_name = Some(name.clone());
                    Actor::User {
                        id,
                        name: Some(name),
                        credential: "password",
                    }
                }
                None => {
                    entry.details.insert("no_such_user".into(), true.into());
                    Actor::Unknown
                }
            };
        }
        _ => {}
    }
    if entry.object_name.is_none() {
        entry.object_name = object_name(db, entry).await?;
    }
    Ok(())
}

fn other(e: impl std::fmt::Display) -> DbErr {
    DbErr::Custom(e.to_string())
}

/// A readable name for what the entry is about, from its row or the table.
async fn object_name(db: &DatabaseConnection, entry: &Entry) -> Result<Option<String>, DbErr> {
    let Some(kind) = kinds::find(entry.object_kind) else {
        return Ok(None);
    };
    let text = |row: &Row, field: &str| match row.get(field)? {
        serde_json::Value::String(s) => Some(s.clone()).filter(|s| !s.is_empty()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    };
    let key_of = |row: &Row, field: &str| text(row, field).filter(|id| id != "0");
    let row = match (&entry.row, &entry.object_id) {
        (Some(row), _) => row.clone(),
        (None, Some(id)) if !id.contains('/') && kind.column("id").is_some() => {
            let key = vec![("id", id.clone())];
            snapshot::read(db, kind, &key).await?.unwrap_or_default()
        }
        _ => return Ok(None),
    };
    Ok(match kind.label {
        Label::None => None,
        Label::Own(field) => text(&row, field),
        Label::Joined(parts) => {
            let mut names = Vec::new();
            for (field, other) in parts {
                let (Some(id), Some(other)) = (key_of(&row, field), kinds::find(other)) else {
                    continue;
                };
                let found = snapshot::read(db, other, &vec![("id", id.clone())]).await?;
                let name = found.and_then(|row| match other.label {
                    Label::Own(field) => text(&row, field),
                    _ => None,
                });
                names.push(name.unwrap_or_else(|| format!("{} {id}", other.name)));
            }
            Some(names.join(" / ")).filter(|s| !s.is_empty())
        }
    })
}

/// An entry as its row. Text is cut to the columns' sizes.
fn row(entry: &Entry, server_id: Option<u32>) -> Model {
    let cut = |text: &str, len: usize| text.chars().take(len).collect::<String>();
    let (actor, user_id, user_name, credential) = match &entry.actor {
        Actor::User {
            id,
            name,
            credential,
        } => ("user", Some(*id), name.clone(), Some(*credential)),
        Actor::Service(name) => ("service", None, Some(name.to_string()), None),
        Actor::SigningIn { .. } | Actor::Unknown => ("unknown", None, None, None),
    };
    Model {
        id: 0,
        created_at: crate::util::time::db_datetime(crate::util::time::utc_civil(entry.at)),
        actor: actor.to_string(),
        user_id,
        user_name: user_name.map(|name| cut(&name, 64)),
        credential: credential.map(str::to_string),
        client_ip: entry.client_ip.map(|ip| ip.to_canonical().to_string()),
        action: cut(&entry.action, 64),
        object_kind: entry.object_kind.to_string(),
        object_id: entry.object_id.as_deref().map(|id| cut(id, 64)),
        object_name: entry
            .object_name
            .as_deref()
            .map(|name| cut(&short(name), 191)),
        result: entry.outcome.as_str().to_string(),
        status: entry.status,
        changes: changes_json(entry),
        details: Some(&entry.details)
            .filter(|details| !details.is_empty())
            .and_then(|details| serde_json::to_string(details).ok())
            .filter(|json| json.len() <= MAX_JSON),
        server_id,
    }
}

fn changes_json(entry: &Entry) -> Option<String> {
    if entry.changes.is_empty() {
        return None;
    }
    let json = serde_json::to_string(&entry.changes).ok()?;
    if json.len() <= MAX_JSON {
        return Some(json);
    }
    // Too much to keep: which fields, without what they held.
    let names: Vec<_> = entry
        .changes
        .iter()
        .map(|c| super::Change {
            field: c.field.clone(),
            old: serde_json::Value::Null,
            new: serde_json::Value::Null,
            masked: true,
        })
        .collect();
    serde_json::to_string(&names).ok()
}

/// Remove entries older than `days`, now and then once a day.
pub(super) async fn expire_daily(log: Weak<AuditLog>, db: Arc<DatabaseClient>, days: u32) {
    let mut tick = tokio::time::interval(Duration::from_secs(24 * 60 * 60));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let Some(log) = log.upgrade() else { return };
        match repo::audit_log::delete_older_than(db.as_ref(), days).await {
            Ok(0) => {}
            Ok(removed) => {
                tracing::info!("audit log: removed {removed} entries older than {days} days");
                log.record(
                    Entry::new(Actor::Service("audit_log"), "audit_log.expire", "audit_log")
                        .detail("removed", removed)
                        .detail("older_than_days", days),
                );
            }
            Err(e) => tracing::warn!("audit log: can't remove old entries: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::audit_log::Change;
    use serde_json::json;

    /// Collects what is logged on this thread.
    #[derive(Clone, Default)]
    struct Lines(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Lines {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn an_entry_that_can_not_be_stored_is_logged() {
        let lines = Lines::default();
        let to = lines.clone();
        let _guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_ansi(false)
                .with_writer(move || to.clone())
                .finish(),
        );
        // A database that answers every statement with an error.
        let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::MySql).into_connection();
        let log = AuditLog::start(
            Arc::new(db),
            &crate::configure::audit_log::AuditLogConfig {
                retention_days: 0,
                ..Default::default()
            },
            crate::util::rate_limit::IpKeyExtractor::new(false, &[]),
            None,
        )
        .unwrap();
        let mut entry = Entry::new(
            Actor::User {
                id: 3,
                name: Some("sam".into()),
                credential: "session",
            },
            "monitor.delete",
            "monitor",
        )
        .object(4);
        entry.changes.push(Change {
            field: "path".into(),
            old: json!("rtsp://***@cam/***"),
            new: serde_json::Value::Null,
            masked: true,
        });
        log.record(entry);
        log.flush(Duration::from_secs(5)).await;
        let text = String::from_utf8(lines.0.lock().unwrap().clone()).unwrap();
        for part in [
            "ERROR",
            "audit entry lost",
            "monitor.delete",
            "sam",
            "object_id=\"4\"",
            "path",
        ] {
            assert!(text.contains(part), "{part} not in {text}");
        }
    }

    #[test]
    fn a_row_fits_its_columns() {
        let mut entry = Entry::new(Actor::Unknown, &"a".repeat(100), "monitor");
        entry.object_id = Some("9".repeat(100));
        entry.object_name = Some("é".repeat(300));
        let row = row(&entry, None);
        assert_eq!(row.action.len(), 64);
        assert_eq!(row.object_id.unwrap().len(), 64);
        assert_eq!(row.object_name.unwrap().chars().count(), 191);
    }

    #[test]
    fn a_huge_change_keeps_the_names_of_its_fields() {
        let mut entry = Entry::new(Actor::Unknown, "monitor.update", "monitor");
        entry.changes = (0..400)
            .map(|i| Change {
                field: format!("field_{i}"),
                old: json!("x".repeat(200)),
                new: json!("y".repeat(200)),
                masked: false,
            })
            .collect();
        let json = changes_json(&entry).unwrap();
        assert!(json.len() <= MAX_JSON);
        let back: Vec<Change> = serde_json::from_str(&json).unwrap();
        assert_eq!(back.len(), 400);
        assert!(back[7].masked && back[7].old.is_null());
    }
}
