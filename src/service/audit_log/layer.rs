//! The middleware that writes an entry for each request that needs one.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::body::{Body, HttpBody};
use axum::extract::{ConnectInfo, MatchedPath, RawPathParams, Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::Response;
use serde_json::Value;

use super::kinds::{self, Kind};
use super::mask::{self, Row};
use super::rules::{self, Op, Rule, Verdict};
use super::snapshot::{self, Key};
use super::{Actor, AuditLog, Entry, Notes, Outcome, NOTES};
use crate::server::state::AppState;
use crate::service::media_grant::MediaGrant;

/// The largest answer to a create that is read for the new object's id.
const MAX_ANSWER: u64 = 256 * 1024;

/// On the response to a request another server answered. That server wrote
/// the entry.
#[derive(Debug, Clone, Copy)]
pub struct Relayed;

/// Apply with `route_layer`, outside the routes' own guards so a refusal is
/// recorded too, and inside `media_grant_layer`, which says whose link it is.
pub async fn audit_layer(
    State(state): State<AppState>,
    route: MatchedPath,
    params: RawPathParams,
    request: Request,
    next: Next,
) -> Response {
    let Some(log) = state.audit_log.clone() else {
        return next.run(request).await;
    };
    let rule = match rules::verdict(request.method(), route.as_str()) {
        Verdict::Ignore => return next.run(request).await,
        Verdict::Record(rule) if rule.op == Op::View && !log.records_viewing() => {
            return next.run(request).await
        }
        Verdict::Record(rule) => Some(rule),
        Verdict::Unlisted => None,
    };

    let actor = actor(&state, &request, rule);
    let mut entry = match rule {
        Some(rule) => Entry::new(actor, &rule.action, rule.kind),
        None => Entry::new(actor, "other", "route").detail(
            "request",
            format!("{} {}", request.method(), route.as_str()),
        ),
    };
    entry.client_ip = client_ip(&log, &request);
    let key = rule
        .map(|rule| key(rule, &params, &entry.actor))
        .unwrap_or_default();
    describe(&mut entry, rule, &params, &key);

    // From here on the entry is written even if this future is dropped, as it
    // is when the client hangs up while the handler works.
    let mut pending = Pending {
        log,
        once: rule.is_some_and(|rule| matches!(rule.op, Op::View | Op::Download)),
        entry: Some(entry),
    };

    let kind = rule.and_then(|rule| kinds::find(rule.kind));
    let known = !matches!(
        pending.entry().actor,
        Actor::Unknown | Actor::SigningIn { .. }
    );
    let op = rule.map(|rule| rule.op);
    let mut before = None;
    if let (Some(kind), true, Some(Op::Update | Op::Delete)) = (kind, known, op) {
        before = pending.read(&state, kind, &key).await;
        if let Some(row) = &before {
            pending.entry().row = Some(row.clone());
        }
    }

    let notes = Arc::new(Mutex::new(Notes::default()));
    let response = NOTES.scope(notes.clone(), next.run(request)).await;

    let status = response.status();
    let signing_in = op == Some(Op::SignIn);
    pending.take_notes(&notes, signing_in);
    // Turned away before anyone knew who was asking: whoever can reach the
    // port could fill the table with these.
    let nobody = matches!(pending.entry().actor, Actor::Unknown);
    if nobody || status == StatusCode::TOO_MANY_REQUESTS {
        pending.discard();
        return response;
    }
    if response.extensions().get::<Relayed>().is_some() {
        pending.discard();
        return response;
    }
    pending.entry().status = Some(status.as_u16());
    pending.entry().outcome = outcome(status);
    if !(status.is_success() || status == StatusCode::SWITCHING_PROTOCOLS) {
        return response;
    }
    if status == StatusCode::MULTI_STATUS {
        let (answer, response) = read_answer(response).await;
        if let Some(outcome) = answer.as_ref().and_then(of_all_servers) {
            pending.entry().outcome = outcome;
        }
        return response;
    }

    let (Some(rule), Some(kind)) = (rule, kind) else {
        return response;
    };
    let mut response = response;
    match rule.op {
        Op::Create => {
            let (answer, again) = read_answer(response).await;
            response = again;
            let created = answer
                .map(|answer| answer_key(rule, &answer))
                .unwrap_or_default();
            if !created.is_empty() {
                pending.entry().object_id = Some(object_id(&created));
                let after = pending.read(&state, kind, &created).await;
                pending.entry().changes = mask::changes(kind, None, after.as_ref());
                pending.entry().row = after.or_else(|| Some(key_row(&created)));
            }
        }
        Op::Update => {
            let after = pending.read(&state, kind, &key).await;
            // A row that can't be read again says nothing about what changed.
            if after.is_some() {
                let changes = mask::changes(kind, before.as_ref(), after.as_ref());
                let entry = pending.entry();
                entry.changes = changes;
                entry.row = after;
                name_archiving(entry);
            }
        }
        Op::Delete => {
            pending.entry().changes = mask::changes(kind, before.as_ref(), None);
        }
        Op::Act if rule.action.ends_with(".create_link") => {
            let (answer, again) = read_answer(response).await;
            response = again;
            let expires = answer.and_then(|a| a.get("expires_at").and_then(Value::as_i64));
            if let Some(at) = expires.and_then(|at| jiff::Timestamp::from_second(at).ok()) {
                pending.entry().details.insert(
                    "link_expires".into(),
                    crate::util::time::rfc3339_z(at).into(),
                );
            }
        }
        _ => {}
    }
    response
}

/// An entry that is recorded when this goes out of scope, however it does.
struct Pending {
    log: Arc<AuditLog>,
    once: bool,
    entry: Option<Entry>,
}

impl Pending {
    fn entry(&mut self) -> &mut Entry {
        self.entry
            .as_mut()
            .expect("held until dropped or discarded")
    }

    fn discard(&mut self) {
        self.entry = None;
    }

    /// The object's row. A failure is noted on the entry, never returned.
    async fn read(&mut self, state: &AppState, kind: &Kind, key: &Key) -> Option<Row> {
        if key.is_empty() {
            return None;
        }
        match snapshot::read(state.db(), kind, key).await {
            Ok(row) => row,
            Err(e) => {
                tracing::warn!("audit log: can't read the {} it is about: {e}", kind.name);
                self.entry()
                    .details
                    .insert("changes_unknown".into(), true.into());
                None
            }
        }
    }

    fn take_notes(&mut self, notes: &Mutex<Notes>, signing_in: bool) {
        let Ok(mut notes) = notes.lock() else { return };
        let notes = std::mem::take(&mut *notes);
        let entry = self.entry();
        entry.details.extend(notes.details);
        if notes.object_name.is_some() {
            entry.object_name = notes.object_name;
        }
        if let (true, Some(name)) = (signing_in, notes.signing_in) {
            entry.actor = Actor::SigningIn { name };
        }
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        let Some(mut entry) = self.entry.take() else {
            return;
        };
        if entry.status.is_none() {
            if matches!(entry.actor, Actor::Unknown) {
                return;
            }
            entry.outcome = Outcome::Unknown;
        }
        if self.once {
            self.log.record_once(entry);
        } else {
            self.log.record(entry);
        }
    }
}

/// Who is asking, by the same checks the routes make. Read from the token
/// the routes will use, never from one they would not.
fn actor(state: &AppState, request: &Request, rule: Option<&Rule>) -> Actor {
    if rule.is_some_and(|rule| rule.op == Op::SignIn) {
        return Actor::Unknown;
    }
    if let Some(grant) = request.extensions().get::<MediaGrant>() {
        return Actor::User {
            id: grant.uid,
            name: None,
            credential: if grant.is_link() {
                "link"
            } else {
                "media_token"
            },
        };
    }
    match crate::util::authz::authenticate(state, request) {
        Ok(claims) => Actor::User {
            id: claims.uid,
            name: Some(claims.user),
            credential: "session",
        },
        Err(_) => Actor::Unknown,
    }
}

fn client_ip(log: &AuditLog, request: &Request) -> Option<std::net::IpAddr> {
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()?
        .0
        .ip();
    Some(log.clients.client_ip(peer, request.headers()))
}

fn outcome(status: StatusCode) -> Outcome {
    match status {
        StatusCode::FORBIDDEN => Outcome::Denied,
        StatusCode::MULTI_STATUS => Outcome::Partial,
        s if s.is_success() || s == StatusCode::SWITCHING_PROTOCOLS => Outcome::Success,
        _ => Outcome::Failed,
    }
}

/// How a request sent to every server went. The answer is a 207 whether all
/// of them did it or none, so its body decides.
fn of_all_servers(answer: &Value) -> Option<Outcome> {
    let servers = answer.get("servers")?.as_array()?;
    let ok = |server: &&Value| server.get("ok") == Some(&Value::Bool(true));
    Some(match servers.iter().filter(ok).count() {
        0 => Outcome::Failed,
        n if n == servers.len() => Outcome::Success,
        _ => Outcome::Partial,
    })
}

/// Which object the path names. Empty for one that doesn't exist yet.
fn key(rule: &Rule, params: &RawPathParams, actor: &Actor) -> Key {
    if rule.key == rules::CALLER {
        return match actor {
            Actor::User { id, .. } => vec![("id", id.to_string())],
            _ => Vec::new(),
        };
    }
    if rule.op == Op::Create {
        return Vec::new();
    }
    rule.key
        .iter()
        .filter_map(|(field, param)| {
            let (_, value) = params.iter().find(|(name, _)| name == param)?;
            Some((*field, value.to_string()))
        })
        .collect()
}

fn object_id(key: &Key) -> String {
    let parts: Vec<&str> = key.iter().map(|(_, value)| value.as_str()).collect();
    parts.join("/")
}

/// A stand-in for a row that wasn't read: the fields that identify it.
fn key_row(key: &Key) -> Row {
    key.iter()
        .map(|(field, value)| (field.to_string(), Value::from(value.as_str())))
        .collect()
}

/// What the path itself says: the object, and any other part of it.
fn describe(entry: &mut Entry, rule: Option<&Rule>, params: &RawPathParams, key: &Key) {
    if !key.is_empty() {
        entry.object_id = Some(object_id(key));
        // `id` alone is looked up in full later, name and all.
        if key.iter().any(|(field, _)| *field != "id") {
            entry.row = Some(key_row(key));
        }
    }
    let Some(rule) = rule.filter(|rule| rule.op != Op::Create) else {
        return;
    };
    for (name, value) in params {
        if !rule.key.iter().any(|(_, param)| *param == name) {
            // The only other `id` in a path is the monitor an action is on.
            let name = if name == "id" { "monitor_id" } else { name };
            entry
                .details
                .insert(name.to_string(), mask::short(value).into());
        }
    }
    if let Some((_, command)) = rule.path.split_once("/ptz/monitors/{id}/") {
        let words: Vec<&str> = command.split('/').filter(|w| !w.starts_with('{')).collect();
        entry
            .details
            .insert("command".to_string(), words.join("/").into());
    }
}

/// Archiving is an update of one field, but it is what keeps an event from
/// being deleted, so it goes under its own name.
fn name_archiving(entry: &mut Entry) {
    if entry.action != "event.update" {
        return;
    }
    let archived = entry.changes.iter().find(|c| c.field == "archived");
    if let Some(change) = archived {
        let on = change.new.as_i64().is_some_and(|v| v != 0) || change.new == Value::Bool(true);
        entry.action = if on {
            "event.archive"
        } else {
            "event.unarchive"
        }
        .to_string();
    }
}

/// The JSON a handler answered with, and the response as it was. Only a small
/// answer of known size is read, so a stream is never held up.
async fn read_answer(response: Response) -> (Option<Value>, Response) {
    let small = response
        .body()
        .size_hint()
        .exact()
        .is_some_and(|size| size <= MAX_ANSWER);
    if !small {
        return (None, response);
    }
    let (parts, body) = response.into_parts();
    match axum::body::to_bytes(body, MAX_ANSWER as usize).await {
        Ok(bytes) => {
            let answer = serde_json::from_slice(&bytes).ok();
            (answer, Response::from_parts(parts, Body::from(bytes)))
        }
        // The body was whole in memory, so this doesn't happen.
        Err(_) => (None, Response::from_parts(parts, Body::empty())),
    }
}

/// The new object's key, from the answer to the request that created it.
fn answer_key(rule: &Rule, answer: &Value) -> Key {
    // `POST /cron-jobs` answers with the job and the state of the crontab.
    let object = answer.get("job").unwrap_or(answer);
    let key: Key = rule
        .key
        .iter()
        .filter_map(|(field, from)| match object.get(from)? {
            Value::String(text) => Some((*field, text.clone())),
            Value::Number(number) => Some((*field, number.to_string())),
            _ => None,
        })
        .collect();
    if key.len() == rule.key.len() {
        key
    } else {
        Vec::new()
    }
}
