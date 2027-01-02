//! MariaDB 11.8+ native vector backend.
//!
//! Rides zm-api's existing sea-orm/sqlx MySQL connection — no new dependency.
//! The index lives in the same engine as ZoneMinder's data (one engine,
//! transactional). Uses native `VECTOR(dim)` columns + an HNSW `VECTOR INDEX`
//! (`VEC_DISTANCE_COSINE`) for ANN and a `FULLTEXT` index for lexical search.
//! Selected at startup by the functional capability probe; on a non-vector
//! server (MySQL 8.0 / MariaDB ≤ 11.7) the probe falls back, so this impl only
//! runs where `VECTOR` exists.

use std::sync::Arc;

use async_trait::async_trait;
use sea_orm::{
    ConnectionTrait, DatabaseConnection, DbBackend, QueryResult, Statement, TransactionTrait, Value,
};
use tracing::info;

use super::store::{
    EmbedKind, Embedding, EventPage, EventText, Filter, Hit, UpsertItem, VectorStore,
};
use super::{SearchError, SearchResult};

/// The zm-api-owned vector index table (additive — never touches ZM's tables).
pub(crate) const TABLE: &str = "zmnext_event_vectors";

/// What zm-next detected in each event. The index gets it from here, so an event
/// can be indexed later than it happened, or again. Also zm-api's own.
const LABELS: &str = "zmnext_event_labels";

/// How many nearest rows to read for each one wanted. The vector index can't
/// apply a filter, so rows the filter or a deleted event rules out are dropped
/// afterwards.
const OVERSAMPLE: usize = 8;

/// Up to this many rows are compared one by one. The vector index can't apply a
/// filter: asked for the cars of yesterday, it finds the nearest rows of all
/// time, and few or none of those are from yesterday. For more rows the index is
/// asked first, and they are compared one by one when it finds too few.
const EXACT_ROWS: u64 = 20_000;

/// Events [`VectorStore::unindexed`] looks at in one step.
const EVENT_PAGE: u64 = 500;

/// Deleted events whose rows [`VectorStore::prune`] drops in one statement.
const PRUNE_BATCH: usize = 1000;

/// The text event `e` is indexed by: what zm-next's descriptions and reviews say,
/// newest first, or else the event's notes. ZoneMinder's tables can have another
/// character set or collation than zm-api's, and MariaDB 12.3 refuses to search a
/// mix of two, so both are brought to one.
const TEXT: &str = "COALESCE((SELECT CONVERT(LEFT(GROUP_CONCAT(r.summary ORDER BY r.id DESC \
     SEPARATOR '\n'), 2000) USING utf8mb4) COLLATE utf8mb4_bin \
     FROM zmnext_review r WHERE r.event_id = e.Id), \
     CONVERT(e.Notes USING utf8mb4) COLLATE utf8mb4_bin)";

/// The condition that event `e` is over.
const ENDED: &str = "e.EndDateTime IS NOT NULL AND e.StartDateTime IS NOT NULL";

/// The condition that event `e` is over and has text or labels.
fn has_words() -> String {
    format!(
        "{ENDED} AND ({TEXT} RLIKE '[^[:space:]]' \
         OR EXISTS (SELECT 1 FROM {LABELS} l WHERE l.event_id = e.Id))"
    )
}

/// The condition that event `e` has a row.
fn has_row() -> String {
    format!("EXISTS (SELECT 1 FROM {TABLE} v WHERE v.event_id = e.Id)")
}

/// The columns [`event_text`] reads of event `e`.
fn event_columns() -> String {
    format!(
        "e.Id AS event_id, e.MonitorId AS monitor_id, e.StartDateTime AS start, \
         {TEXT} AS words, \
         (SELECT GROUP_CONCAT(g.Name SEPARATOR '\n') FROM Events_Tags et \
          JOIN Tags g ON g.Id = et.TagId WHERE et.EventId = e.Id) AS tags, \
         (SELECT l.labels FROM {LABELS} l WHERE l.event_id = e.Id) AS labels, \
         (SELECT v.`text` FROM {TABLE} v WHERE v.event_id = e.Id LIMIT 1) AS indexed"
    )
}

fn event_text(r: QueryResult) -> Result<EventText, sea_orm::DbErr> {
    let start: sea_orm::prelude::DateTime = r.try_get("", "start")?;
    let words: Option<String> = r.try_get("", "words")?;
    let tags: Option<String> = r.try_get("", "tags")?;
    let labels: Option<String> = r.try_get("", "labels")?;
    let list = |all: Option<String>| -> Vec<String> {
        all.unwrap_or_default()
            .split(['\n', ','])
            .map(|t| t.trim().to_lowercase())
            .filter(|t| !t.is_empty())
            .collect()
    };
    Ok(EventText {
        event_id: r.try_get("", "event_id")?,
        monitor_id: r.try_get("", "monitor_id")?,
        ts: crate::util::datetime_to_utc(start).as_second(),
        text: words.unwrap_or_default(),
        tags: list(tags),
        labels: list(labels),
        indexed: r.try_get("", "indexed")?,
    })
}

/// The monitor and time of a filter, as a condition on event `e`.
fn event_clause(f: &Filter) -> (String, Vec<Value>) {
    let mut clause = String::new();
    let mut params = Vec::new();
    if !f.monitor_ids.is_empty() {
        let places = vec!["?"; f.monitor_ids.len()].join(",");
        clause.push_str(&format!(" AND e.MonitorId IN ({places})"));
        params.extend(f.monitor_ids.iter().map(|id| Value::from(*id)));
    }
    for (bound, op) in [(f.from, ">="), (f.to, "<=")] {
        if let Some(at) = bound.and_then(|s| jiff::Timestamp::from_second(s).ok()) {
            clause.push_str(&format!(" AND e.StartDateTime {op} ?"));
            params.push(Value::from(crate::util::utc_to_datetime(at)));
        }
    }
    (clause, params)
}

/// The labels as the `classes` column holds them: "person,hot dog,". The comma
/// at the end tells a row written this way from the older "person dog".
fn class_list(classes: &[String]) -> String {
    classes.iter().map(|c| format!("{c},")).collect()
}

/// The condition that the `classes` column holds a label, whole: "dog" is not
/// in "hot dog". Takes the label twice.
pub(crate) fn has_class(col: &str) -> String {
    format!(
        "(FIND_IN_SET(?, {col}) > 0 OR ({col} NOT LIKE '%,%' \
         AND LOCATE(CONCAT(' ', ?, ' '), CONCAT(' ', {col}, ' ')) > 0))"
    )
}

fn store_err(e: sea_orm::DbErr) -> SearchError {
    SearchError::Store(e.to_string())
}

/// The condition that the event of row `alias` still exists. ZoneMinder's
/// filters, its web page and zm-api all delete events, and only
/// zm-api knows this table.
fn event_exists(alias: &str) -> String {
    format!("EXISTS (SELECT 1 FROM Events e WHERE e.Id = {alias}.event_id)")
}

pub struct MariaDbVectorStore {
    db: Arc<DatabaseConnection>,
    /// Fixed embedding width; the `VECTOR(dim)` column is created with this.
    dim: u32,
    exact_rows: u64,
}

impl MariaDbVectorStore {
    pub fn new(db: Arc<DatabaseConnection>, dim: u32) -> Self {
        Self {
            db,
            dim,
            exact_rows: EXACT_ROWS,
        }
    }

    /// Compare up to `rows` rows one by one before asking the vector index.
    pub fn with_exact_rows(self, rows: u64) -> Self {
        Self {
            exact_rows: rows,
            ..self
        }
    }

    fn st(&self, sql: impl Into<String>, values: Vec<Value>) -> Statement {
        Statement::from_sql_and_values(DbBackend::MySql, sql.into(), values)
    }

    /// Render an embedding as the `VEC_FromText('[…]')` argument string.
    fn vec_text(v: &Embedding) -> String {
        let mut s = String::with_capacity(v.0.len() * 8 + 2);
        s.push('[');
        for (i, x) in v.0.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            // Plain decimal; MariaDB's VEC_FromText parses JSON-style floats.
            s.push_str(&format!("{x}"));
        }
        s.push(']');
        s
    }

    /// Build the metadata pre-filter `AND …` clause + ordered params for a
    /// row alias `t` (or the table itself when `alias` is empty).
    fn filter_clause(alias: &str, f: &Filter) -> (String, Vec<Value>) {
        let col = |c: &str| {
            if alias.is_empty() {
                c.to_string()
            } else {
                format!("{alias}.{c}")
            }
        };
        let mut clause = String::new();
        let mut params: Vec<Value> = Vec::new();

        if !f.monitor_ids.is_empty() {
            let marks = vec!["?"; f.monitor_ids.len()].join(",");
            clause.push_str(&format!(" AND {} IN ({marks})", col("monitor_id")));
            params.extend(f.monitor_ids.iter().map(|m| Value::from(*m)));
        }
        if let Some(from) = f.from {
            clause.push_str(&format!(" AND {} >= ?", col("ts")));
            params.push(Value::from(from));
        }
        if let Some(to) = f.to {
            clause.push_str(&format!(" AND {} <= ?", col("ts")));
            params.push(Value::from(to));
        }
        let mut any = |classes: &[String]| {
            let one = has_class(&col("classes"));
            let either = vec![one; classes.len()].join(" OR ");
            clause.push_str(&format!(" AND ({either})"));
            for class in classes {
                params.extend([Value::from(class.as_str()), Value::from(class.as_str())]);
            }
        };
        for class in &f.classes {
            any(std::slice::from_ref(class));
        }
        for group in f.any_of.iter().filter(|g| !g.is_empty()) {
            any(group);
        }
        (clause, params)
    }

    async fn rows(&self, sql: String, params: Vec<Value>) -> SearchResult<Vec<QueryResult>> {
        self.db
            .query_all_raw(self.st(sql, params))
            .await
            .map_err(store_err)
    }

    async fn execute(&self, sql: String, params: Vec<Value>) -> SearchResult<u64> {
        let done = self.db.execute_raw(self.st(sql, params)).await;
        Ok(done.map_err(store_err)?.rows_affected())
    }

    /// The statement that writes a row: `verb` is INSERT or REPLACE.
    fn write(&self, verb: &str, on_duplicate: &str, item: &UpsertItem) -> Statement {
        let event_id = (item.event_id != 0).then_some(item.event_id);
        self.st(
            format!(
                "{verb} INTO {TABLE} \
                 (event_id, monitor_id, ts, kind, classes, vec, `text`, created_at) \
                 VALUES (?, ?, ?, ?, ?, VEC_FromText(?), ?, UTC_TIMESTAMP()) {on_duplicate}"
            ),
            vec![
                Value::from(event_id),
                Value::from(item.monitor_id),
                Value::from(item.ts),
                Value::from(item.kind.as_str()),
                Value::from(class_list(&item.classes)),
                Value::from(Self::vec_text(&item.vec)),
                Value::from(item.text.clone()),
            ],
        )
    }

    /// Drop the rows of `table` whose event is gone. The ids are read first,
    /// because a DELETE that looks at Events locks every row it looks at until it
    /// ends, and ZoneMinder's updates of those events wait for it.
    async fn prune_table(&self, table: &str) -> SearchResult<u64> {
        let gone = format!(
            "SELECT DISTINCT t.event_id FROM {table} t WHERE t.event_id > ? AND NOT {} \
             ORDER BY t.event_id LIMIT {PRUNE_BATCH}",
            event_exists("t")
        );
        let mut last = 0u64;
        let mut total = 0;
        loop {
            let ids = self
                .rows(gone.clone(), vec![Value::from(last)])
                .await?
                .iter()
                .map(|r| r.try_get("", "event_id"))
                .collect::<Result<Vec<u64>, _>>()
                .map_err(store_err)?;
            let Some(&end) = ids.last() else {
                return Ok(total);
            };
            let marks = vec!["?"; ids.len()].join(",");
            let batch = ids.len();
            total += self
                .execute(
                    format!("DELETE FROM {table} WHERE event_id IN ({marks})"),
                    ids.into_iter().map(Value::from).collect(),
                )
                .await?;
            if batch < PRUNE_BATCH {
                return Ok(total);
            }
            last = end;
        }
    }

    /// One row's number `n`.
    async fn number(&self, sql: String, params: Vec<Value>) -> SearchResult<u64> {
        let rows = self.rows(sql, params).await?;
        let n: Option<i64> = rows.first().and_then(|r| r.try_get("", "n").ok());
        Ok(n.unwrap_or(0).max(0) as u64)
    }

    /// The rows nearest to `target`, an SQL vector taking `params`, leaving out
    /// the event it came from.
    async fn nearest(
        &self,
        target: &str,
        mut params: Vec<Value>,
        not: Option<u64>,
        f: &Filter,
        k: usize,
    ) -> SearchResult<Vec<Hit>> {
        let exists = event_exists("t");
        let (mut clause, mut fparams) = Self::filter_clause("t", f);
        if let Some(event_id) = not {
            clause.push_str(" AND t.event_id <> ?");
            fparams.push(Value::from(event_id));
        }
        let few = !f.is_empty() && {
            let sql = format!(
                "SELECT COUNT(*) AS n FROM (SELECT 1 FROM {TABLE} t WHERE TRUE{clause} \
                 LIMIT {}) few",
                self.exact_rows + 1
            );
            self.number(sql, fparams.clone()).await? <= self.exact_rows
        };
        params.append(&mut fparams);
        let distance = format!("VEC_DISTANCE_COSINE(vec, {target})");
        if !few {
            // The HNSW index is used only for `ORDER BY VEC_DISTANCE_COSINE … LIMIT`,
            // so over-fetch the nearest set, then apply the metadata filter +
            // final LIMIT in the outer query.
            let inner_k = k * OVERSAMPLE + usize::from(not.is_some());
            let sql = format!(
                "SELECT event_id, monitor_id, ts, snippet, 1 - dist AS score FROM (
                   SELECT event_id, monitor_id, ts, classes, `text` AS snippet, {distance} AS dist
                   FROM {TABLE} ORDER BY dist LIMIT {inner_k}
                 ) t WHERE {exists}{clause} ORDER BY t.dist LIMIT {k}"
            );
            let found = hits(self.rows(sql, params.clone()).await?);
            // `k` that match among the nearest are the nearest that match. Fewer
            // means more can lie farther out.
            if found.len() == k || f.is_empty() {
                return Ok(found);
            }
        }
        let sql = format!(
            "SELECT event_id, monitor_id, ts, `text` AS snippet, 1 - {distance} AS score
                 FROM {TABLE} t IGNORE INDEX (vec)
                 WHERE {exists}{clause} ORDER BY score DESC LIMIT {k}"
        );
        Ok(hits(self.rows(sql, params).await?))
    }
}

/// Rows of `event_id`, `monitor_id`, `ts`, `snippet` and `score`. A row without a score has
/// nothing to do with the query.
fn hits(rows: Vec<QueryResult>) -> Vec<Hit> {
    rows.into_iter()
        .filter_map(|r| {
            let score: f64 = r.try_get("", "score").ok()?;
            Some(Hit {
                event_id: r.try_get("", "event_id").ok()?,
                monitor_id: r.try_get("", "monitor_id").ok()?,
                score: score as f32,
                ts: r.try_get("", "ts").ok()?,
                snippet: r.try_get("", "snippet").unwrap_or_default(),
            })
        })
        .collect()
}

#[async_trait]
impl VectorStore for MariaDbVectorStore {
    async fn ensure_schema(&self) -> SearchResult<()> {
        // VECTOR(dim) NOT NULL is required for the index; FULLTEXT on `text` for
        // lexical search; a UNIQUE (event_id, kind) lets re-ingest upsert (NULLs
        // are distinct, so unreconciled rows never collide).
        let sql = format!(
            "CREATE TABLE IF NOT EXISTS {TABLE} (\
               id BIGINT UNSIGNED NOT NULL AUTO_INCREMENT PRIMARY KEY,\
               event_id BIGINT UNSIGNED NULL,\
               monitor_id INT UNSIGNED NOT NULL,\
               ts BIGINT NOT NULL,\
               kind VARCHAR(8) NOT NULL,\
               classes TEXT NOT NULL,\
               vec VECTOR({dim}) NOT NULL,\
               `text` TEXT NOT NULL,\
               created_at DATETIME NOT NULL,\
               UNIQUE KEY uq_event_kind (event_id, kind),\
               VECTOR INDEX (vec) M=8 DISTANCE=cosine,\
               FULLTEXT INDEX ft_text (`text`),\
               INDEX idx_monitor_ts (monitor_id, ts),\
               INDEX idx_event (event_id)\
             ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4",
            dim = self.dim
        );
        self.execute(sql, vec![]).await?;
        // It used to have the character set of the database, often latin1, which
        // can't hold every tag or description.
        let sql = "SELECT COUNT(*) AS n FROM information_schema.COLUMNS \
                   WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ? \
                   AND COLUMN_NAME = 'text' AND CHARACTER_SET_NAME <> 'utf8mb4'";
        if self.number(sql.into(), vec![Value::from(TABLE)]).await? > 0 {
            info!("event search: converting {TABLE} to utf8mb4");
            self.execute(
                format!("ALTER TABLE {TABLE} CONVERT TO CHARACTER SET utf8mb4"),
                vec![],
            )
            .await?;
        }
        self.execute(
            format!(
                "CREATE TABLE IF NOT EXISTS {LABELS} (\
                   event_id BIGINT UNSIGNED NOT NULL PRIMARY KEY,\
                   labels TEXT NOT NULL\
                 ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4"
            ),
            vec![],
        )
        .await?;
        // One that was there keeps the width it has, "vector(384)".
        let sql = "SELECT CAST(REGEXP_SUBSTR(COLUMN_TYPE, '[0-9]+') AS SIGNED) AS n \
                   FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = DATABASE() \
                   AND TABLE_NAME = ? AND COLUMN_NAME = 'vec'";
        let found = self
            .number(sql.to_string(), vec![Value::from(TABLE)])
            .await?;
        if found != u64::from(self.dim) {
            return Err(SearchError::Width {
                found,
                wanted: self.dim,
            });
        }
        Ok(())
    }

    // Both are one statement a row, so that two writers of the same event (its
    // ingest and the backfill, or two servers) can't collide on the unique key.
    async fn upsert(&self, items: &[UpsertItem]) -> SearchResult<()> {
        for item in items {
            self.db
                .execute_raw(self.write("REPLACE", "", item))
                .await
                .map_err(store_err)?;
        }
        Ok(())
    }

    async fn insert_new(&self, items: &[UpsertItem]) -> SearchResult<()> {
        // Not INSERT IGNORE, which would also store a text the column can't hold
        // with question marks in it.
        let keep = "ON DUPLICATE KEY UPDATE event_id = event_id";
        for item in items {
            self.db
                .execute_raw(self.write("INSERT", keep, item))
                .await
                .map_err(store_err)?;
        }
        Ok(())
    }

    async fn check_writes(&self) -> SearchResult<()> {
        let mut vec = vec![0.0; self.dim as usize];
        vec[0] = 1.0;
        let item = UpsertItem {
            event_id: 0,
            monitor_id: 0,
            ts: 0,
            kind: EmbedKind::Text,
            vec: Embedding(vec),
            classes: vec![],
            text: "a car".into(),
        };
        let tx = self.db.begin().await.map_err(store_err)?;
        tx.execute_raw(self.write("INSERT", "", &item))
            .await
            .map_err(store_err)?;
        tx.rollback().await.map_err(store_err)
    }

    async fn search(&self, q: &Embedding, f: &Filter, k: usize) -> SearchResult<Vec<Hit>> {
        let target = vec![Value::from(Self::vec_text(q))];
        self.nearest("VEC_FromText(?)", target, None, f, k).await
    }

    async fn fts(&self, query: &str, f: &Filter, k: usize) -> SearchResult<Vec<Hit>> {
        let (clause, mut fparams) = Self::filter_clause("", f);
        let exists = event_exists(TABLE);
        let sql = format!(
            "SELECT event_id, monitor_id, ts, `text` AS snippet,
                    MATCH(`text`) AGAINST(? IN NATURAL LANGUAGE MODE) AS score
             FROM {TABLE}
             WHERE {exists}
               AND MATCH(`text`) AGAINST(? IN NATURAL LANGUAGE MODE){clause}
             ORDER BY score DESC LIMIT {k}"
        );
        let mut params = vec![Value::from(query), Value::from(query)];
        params.append(&mut fparams);
        Ok(hits(self.rows(sql, params).await?))
    }

    async fn similar(&self, event_id: u64, f: &Filter, k: usize) -> SearchResult<Vec<Hit>> {
        let target = format!("(SELECT vec FROM {TABLE} WHERE event_id = ? LIMIT 1)");
        let params = vec![Value::from(event_id)];
        self.nearest(&target, params, Some(event_id), f, k).await
    }

    async fn recent(&self, f: &Filter, k: usize) -> SearchResult<Vec<Hit>> {
        let (clause, params) = Self::filter_clause("", f);
        let exists = event_exists(TABLE);
        let sql = format!(
            "SELECT event_id, monitor_id, ts, `text` AS snippet, 1E0 AS score FROM {TABLE}
             WHERE {exists}{clause} ORDER BY ts DESC, event_id DESC LIMIT {k}"
        );
        Ok(hits(self.rows(sql, params).await?))
    }

    async fn count(&self, f: &Filter) -> SearchResult<u64> {
        if !f.has_classes() {
            // Only events with text or detections have a row, and all are asked for.
            let (clause, params) = event_clause(f);
            let sql = format!("SELECT COUNT(*) AS n FROM Events e WHERE TRUE{clause}");
            return self.number(sql, params).await;
        }
        let (clause, params) = Self::filter_clause("", f);
        let exists = event_exists(TABLE);
        let sql =
            format!("SELECT COUNT(DISTINCT event_id) AS n FROM {TABLE} WHERE {exists}{clause}");
        self.number(sql, params).await
    }

    async fn set_classes(&self, event_id: u64, classes: &[String]) -> SearchResult<bool> {
        let sql = format!("SELECT COUNT(*) AS n FROM {TABLE} WHERE event_id = ?");
        if self.number(sql, vec![Value::from(event_id)]).await? == 0 {
            return Ok(false);
        }
        self.execute(
            format!("UPDATE {TABLE} SET classes = ? WHERE event_id = ?"),
            vec![Value::from(class_list(classes)), Value::from(event_id)],
        )
        .await?;
        Ok(true)
    }

    async fn save_labels(&self, event_id: u64, labels: &[String]) -> SearchResult<()> {
        let event = self.event(event_id).await?;
        let mut all = event.map(|e| e.labels).unwrap_or_default();
        all.extend_from_slice(labels);
        all.sort();
        all.dedup();
        self.execute(
            format!(
                "INSERT INTO {LABELS} (event_id, labels) VALUES (?, ?) \
                 ON DUPLICATE KEY UPDATE labels = VALUES(labels)"
            ),
            vec![Value::from(event_id), Value::from(class_list(&all))],
        )
        .await?;
        Ok(())
    }

    async fn event(&self, event_id: u64) -> SearchResult<Option<EventText>> {
        let sql = format!(
            "SELECT {} FROM Events e WHERE e.Id = ? AND e.StartDateTime IS NOT NULL",
            event_columns()
        );
        let rows = self.rows(sql, vec![Value::from(event_id)]).await?;
        rows.into_iter()
            .next()
            .map(event_text)
            .transpose()
            .map_err(store_err)
    }

    async fn outdated(&self, since: i64) -> SearchResult<Vec<u64>> {
        let recent = Filter {
            from: Some(since),
            ..Default::default()
        };
        let (clause, params) = event_clause(&recent);
        let sql = format!(
            "SELECT {} FROM Events e WHERE {ENDED}{clause} AND {}",
            event_columns(),
            has_row()
        );
        // Compared here and not in SQL: the columns can have different character
        // sets, and the text was trimmed before it was stored.
        let mut outdated = Vec::new();
        for row in self.rows(sql, params).await? {
            let event = event_text(row).map_err(store_err)?;
            let described = !event.text.trim().is_empty();
            if described && event.indexed.as_deref() != Some(event.words().as_str()) {
                outdated.push(event.event_id);
            }
        }
        Ok(outdated)
    }

    async fn incomplete(&self, f: &Filter) -> SearchResult<bool> {
        let (clause, params) = event_clause(f);
        let sql = format!(
            "SELECT COUNT(*) AS n FROM (SELECT 1 FROM Events e \
             WHERE {}{clause} AND NOT {} LIMIT 1) one",
            has_words(),
            has_row()
        );
        Ok(self.number(sql, params).await? > 0)
    }

    async fn unindexed(&self, before: u64, since: Option<i64>) -> SearchResult<EventPage> {
        let mut clause = String::new();
        let mut params = vec![Value::from(before)];
        if let Some(since) = since.and_then(|s| jiff::Timestamp::from_second(s).ok()) {
            clause.push_str(" AND StartDateTime >= ?");
            params.push(Value::from(crate::util::utc_to_datetime(since)));
        }
        let page = format!(
            "SELECT CAST(COALESCE(MIN(Id), 0) AS SIGNED) AS n FROM \
             (SELECT Id FROM Events WHERE Id < ?{clause} ORDER BY Id DESC LIMIT {EVENT_PAGE}) page"
        );
        let oldest = self.number(page, params).await?;
        if oldest == 0 {
            return Ok(EventPage::default());
        }
        let sql = format!(
            "SELECT {} FROM Events e WHERE e.Id >= ? AND e.Id < ? AND {} AND NOT {} \
             ORDER BY e.Id DESC",
            event_columns(),
            has_words(),
            has_row()
        );
        let rows = self
            .rows(sql, vec![Value::from(oldest), Value::from(before)])
            .await?;
        let events = rows
            .into_iter()
            .map(event_text)
            .collect::<Result<_, _>>()
            .map_err(store_err)?;
        Ok(EventPage {
            events,
            next: Some(oldest),
        })
    }

    async fn coverage(&self) -> SearchResult<(u64, u64)> {
        let sql = format!("SELECT COUNT(*) AS n FROM Events e WHERE {}", has_words());
        let indexed = format!("{sql} AND {}", has_row());
        Ok((
            self.number(sql, vec![]).await?,
            self.number(indexed, vec![]).await?,
        ))
    }

    async fn prune(&self) -> SearchResult<u64> {
        self.prune_table(LABELS).await?;
        self.prune_table(TABLE).await
    }

    fn backend(&self) -> &'static str {
        "mariadb"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vec_text_formats_json_array() {
        let s = MariaDbVectorStore::vec_text(&Embedding(vec![1.0, -0.5, 2.25]));
        assert_eq!(s, "[1,-0.5,2.25]");
    }

    #[test]
    fn filter_clause_builds_params_in_order() {
        let f = Filter {
            monitor_ids: vec![3, 7],
            from: Some(100),
            to: Some(200),
            classes: vec!["person".into()],
            any_of: vec![vec!["car".into(), "truck".into()]],
        };
        let (clause, params) = MariaDbVectorStore::filter_clause("t", &f);
        assert!(clause.contains("t.monitor_id IN (?,?)"));
        assert!(clause.contains("t.ts >= ?"));
        assert!(clause.contains("t.ts <= ?"));
        assert_eq!(clause.matches("FIND_IN_SET(?, t.classes)").count(), 3);
        // 2 monitors + from + to + 3 classes, each twice.
        assert_eq!(params.len(), 10);
        assert_eq!(clause.matches('?').count(), params.len());
    }

    #[test]
    fn empty_filter_is_empty_clause() {
        let (clause, params) = MariaDbVectorStore::filter_clause("t", &Filter::default());
        assert!(clause.is_empty());
        assert!(params.is_empty());
    }

    #[test]
    fn upsert_item_kind_maps_to_column_string() {
        assert_eq!(EmbedKind::Text.as_str(), "text");
        assert_eq!(EmbedKind::Image.as_str(), "image");
    }
}
