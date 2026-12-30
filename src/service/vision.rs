//! Service for who describes and reviews events ([`crate::service::zmnext::vision`])
//! and for the switches of a monitor.

use std::net::SocketAddr;

use axum::extract::ConnectInfo;
use axum::http::request::Parts;
use axum::http::Method;
use serde_json::json;

use super::monitor_acl::MonitorScope;
use super::monitor_detection::{in_use, visible, worker};
use super::monitor_pipeline::{
    apply_to_worker, available, invalid_pipeline, refresh_soon, reload_or_later, WorkerApply,
};
use crate::cluster::system::fan_out;
use crate::cluster::{owner, Owner};
use crate::dto::request::vision::{MonitorVisionRequest, VisionSettingsRequest};
use crate::dto::response::daemon::ServerResult;
use crate::dto::response::vision::*;
use crate::entity::sea_orm_active_enums::Analysing;
use crate::entity::{monitors, zmnext_vision_monitor, zmnext_vision_provider};
use crate::error::{AppError, AppResult};
use crate::repo::zmnext_vision as repo;
use crate::server::state::AppState;
use crate::service::zmnext::control::PathError;
use crate::service::zmnext::vision::{self, Choice, Setting, Wanted};
use crate::service::zmnext::{installed, secrets, vision_test};
use crate::util::authz::Level;

/// The saved provider, `None` when there is none.
pub type Row = Option<zmnext_vision_provider::Model>;

/// Where a server takes a setting that another one saved.
const RELOAD: &str = "/api/v3/zmnext/vision/reload";

fn key_file(state: &AppState) -> &std::path::Path {
    &state.config.zmnext.secrets.key_file
}

fn unusable(errors: Vec<PathError>) -> AppError {
    invalid_pipeline("these settings can't be used", errors)
}

/// What keeps `wanted` from being done on this server.
fn problems(
    state: &AppState,
    wanted: Wanted,
    setting: Option<&Setting>,
    detects: bool,
) -> Vec<String> {
    if !wanted.any() {
        return Vec::new();
    }
    if let Err(why) = available(state) {
        return vec![wanted.problem(&why)];
    }
    let worker = worker(state).unwrap_or_default();
    let has_key = setting.is_some_and(|s| matches!(s.key, Ok(Some(_))));
    let key = has_key.then(|| json!({ "$secret": vision::KEY_NAME }));
    let schema = |kind: &str| installed::schema(&worker, kind);
    vision::plan(wanted, setting, key, detects, &schema).problems
}

fn providers() -> Vec<VisionProvider> {
    let own = secrets::own_address;
    vision::PROVIDERS
        .iter()
        .map(|p| VisionProvider {
            name: p.name,
            label: p.label,
            needs_key: p.company,
            needs_address: own(p.name).is_none(),
            default_address: own(p.name),
            pictures_leave_network: p.company.then_some(true),
        })
        .collect()
}

/// How many monitors take the setting from here: those `scope` may see, and the
/// others.
async fn cameras_on(state: &AppState, scope: &MonitorScope) -> AppResult<(u32, u32)> {
    let switched = repo::monitors_using_it(state.db()).await?;
    let (mut seen, mut hidden) = (0, 0);
    for (monitor_id, _) in crate::repo::monitors::servers_of(state.db(), &switched).await? {
        if in_use(state, monitor_id).await? {
            let count = if scope.allows(monitor_id, Level::View) {
                &mut seen
            } else {
                &mut hidden
            };
            *count += 1;
        }
    }
    Ok((seen, hidden))
}

/// Who looks at the pictures.
pub async fn get(state: &AppState, scope: &MonitorScope) -> AppResult<VisionSettingsResponse> {
    let (cameras_on, cameras_on_hidden) = cameras_on(state, scope).await?;
    let setting = Setting::load(state.db(), key_file(state)).await?;
    let Some(setting) = setting else {
        return Ok(VisionSettingsResponse {
            configured: false,
            provider: None,
            model: None,
            server_url: None,
            allow_data_collection: false,
            has_key: false,
            pictures_leave_network: None,
            cameras_on,
            cameras_on_hidden,
            problems: Vec::new(),
            providers: providers(),
            servers: Vec::new(),
        });
    };
    let both = Wanted {
        describe: true,
        review: true,
    };
    let problems = problems(state, both, Some(&setting), true);
    let has_key = !matches!(setting.key, Ok(None));
    let choice = setting.choice;
    Ok(VisionSettingsResponse {
        configured: true,
        pictures_leave_network: Some(vision::leaves_network(&choice).await),
        provider: Some(choice.provider),
        model: Some(choice.model),
        server_url: choice.server_url,
        allow_data_collection: choice.allow_data_collection,
        has_key,
        cameras_on,
        cameras_on_hidden,
        problems,
        providers: providers(),
        servers: Vec::new(),
    })
}

/// What a request does with the key.
#[derive(Debug, PartialEq)]
enum Key {
    Keep,
    New(String),
    None,
}

/// What `request` asks for, or everything that is wrong with it. `stored`: the
/// choice there is, and whether it has a key.
fn read(
    request: &VisionSettingsRequest,
    stored: Option<(&Choice, bool)>,
) -> Result<(Choice, Key), Vec<PathError>> {
    let choice = Choice::new(
        &request.provider,
        &request.model,
        request.server_url.as_deref(),
        request.allow_data_collection,
    );
    let mut errors = vision::check(&choice);
    let mut wrong = |why: String| {
        errors.push(PathError::new("api_key", why));
        Key::None
    };
    let given = request.api_key.as_ref().map(|key| {
        let key = key.as_deref().unwrap_or_default().trim();
        (!key.is_empty()).then_some(key)
    });
    let key = match (given, stored) {
        (Some(None), _) => Key::None,
        (Some(Some(key)), _) => match vision::clean_key(key) {
            Ok(key) => Key::New(key),
            Err(e) => wrong(e.message),
        },
        (None, Some((old, true))) if old.same_destination(&choice) => Key::Keep,
        (None, Some((_, true))) => {
            wrong("give the key again: the stored one was for another provider or address".into())
        }
        (None, _) if choice.needs_key() => wrong("this provider needs a key".into()),
        (None, _) => Key::None,
    };
    if errors.is_empty() {
        Ok((choice, key))
    } else {
        Err(errors)
    }
}

/// Replace who looks at the pictures.
pub async fn replace(
    state: &AppState,
    request: VisionSettingsRequest,
    scope: &MonitorScope,
    caller: &Parts,
) -> AppResult<VisionSettingsResponse> {
    let stored = repo::provider(state.db()).await?;
    let old = stored
        .as_ref()
        .map(|row| (Choice::from(row), row.api_key.is_some()));
    let old = old.as_ref().map(|(choice, has_key)| (choice, *has_key));
    let (choice, key) = read(&request, old).map_err(unusable)?;
    let api_key = match key {
        Key::Keep => stored.and_then(|row| row.api_key),
        Key::New(key) => Some(vision::seal(key_file(state), &key)?),
        Key::None => None,
    };
    let row = zmnext_vision_provider::Model {
        id: repo::ONLY,
        provider: choice.provider,
        model: choice.model,
        server_url: choice.server_url,
        allow_data_collection: choice.allow_data_collection,
        api_key,
        updated_at: crate::util::time::db_datetime(crate::util::time::utc_now()),
    };
    repo::save_provider(state.db(), row).await?;
    changed(state, scope, caller).await
}

/// Remove who looks at the pictures, and the key.
pub async fn delete(
    state: &AppState,
    scope: &MonitorScope,
    caller: &Parts,
) -> AppResult<VisionSettingsResponse> {
    repo::delete_provider(state.db()).await?;
    changed(state, scope, caller).await
}

/// Give every worker the new setting: this server's, and through the other servers
/// theirs. The answer says which of those couldn't be told.
async fn changed(
    state: &AppState,
    scope: &MonitorScope,
    caller: &Parts,
) -> AppResult<VisionSettingsResponse> {
    let (here, others) = tokio::join!(tell_workers(state), tell_servers(state, caller));
    here?;
    let (servers, missed) = others?;
    let mut answer = get(state, scope).await?;
    answer.servers = servers;
    answer.problems.extend(missed);
    Ok(answer)
}

/// Give the workers of this server the setting, in the background, and say how many
/// that are.
pub async fn tell_workers(state: &AppState) -> AppResult<u32> {
    let now = repo::provider(state.db()).await?;
    let mut workers = 0;
    for (monitor_id, server) in cameras(state).await? {
        if server.is_none() {
            refresh_soon(state, monitor_id, "event descriptions");
            workers += 1;
        }
    }
    *state.vision_seen.lock().await = Some(now);
    Ok(workers)
}

/// The monitors whose pipelines have the setting in them, with the server that runs
/// each if that is another one.
async fn cameras(state: &AppState) -> AppResult<Vec<(u32, Option<u32>)>> {
    let switched = repo::monitors_using_it(state.db()).await?;
    let mut cameras = Vec::new();
    for (monitor_id, server) in crate::repo::monitors::servers_of(state.db(), &switched).await? {
        if in_use(state, monitor_id).await? {
            let elsewhere = match owner(state.cluster.this_server(), server) {
                Owner::Here => None,
                Owner::Peer(id) => Some(id),
            };
            cameras.push((monitor_id, elsewhere));
        }
    }
    Ok(cameras)
}

/// Tell the other servers to do the same. What each said, and a problem for each that
/// has cameras with the old setting now.
async fn tell_servers(
    state: &AppState,
    caller: &Parts,
) -> AppResult<(Vec<ServerResult>, Vec<String>)> {
    let connect = caller.extensions.get::<ConnectInfo<SocketAddr>>();
    let told = fan_out(
        state,
        &Method::POST,
        RELOAD,
        &caller.headers,
        connect.copied(),
        &Default::default(),
    )
    .await?;
    let with_cameras: std::collections::BTreeSet<u32> = cameras(state)
        .await?
        .into_iter()
        .filter_map(|(_, server)| server)
        .collect();
    let members = state.cluster.other_servers(state.db()).await?;
    let missed = with_cameras.into_iter().filter_map(|id| {
        let answer = told.iter().find(|r| r.server_id == Some(id));
        if answer.is_some_and(|r| r.ok) {
            return None;
        }
        let why = answer.and_then(|r| r.error.as_deref());
        let why = why.unwrap_or("the servers don't pass requests on ([cluster].enabled)");
        let name = members.iter().find(|m| m.id == id).map(|m| m.name.as_str());
        Some(format!(
            "The cameras of server {id} ({}) go on with the old setting for now: {why}. That \
             server looks for a new one every minute while its zm-api runs.",
            name.unwrap_or("not in Servers")
        ))
    });
    let missed = missed.collect();
    Ok((told, missed))
}

/// Look at the setting every minute: another server may have changed it and not have
/// reached this one.
pub async fn watch(state: AppState) {
    let mut every = tokio::time::interval(std::time::Duration::from_secs(60));
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        every.tick().await;
        if let Err(e) = look_again(&state).await {
            tracing::warn!("couldn't look at who describes events: {e}");
        }
    }
}

/// Give this server's workers the setting if it isn't the one they were given last.
pub async fn look_again(state: &AppState) -> AppResult<()> {
    let now = repo::provider(state.db()).await?;
    let same = {
        let mut seen = state.vision_seen.lock().await;
        *seen.get_or_insert_with(|| now.clone()) == now
    };
    if !same {
        tell_workers(state).await?;
    }
    Ok(())
}

/// Ask about a picture zm-api draws. `request`: settings that aren't saved, or
/// `None` for the saved ones.
pub async fn test(
    state: &AppState,
    request: Option<VisionSettingsRequest>,
) -> AppResult<VisionTestResponse> {
    /// One at a time: a request may take half a minute and cost money.
    static BUSY: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    let stored = Setting::load(state.db(), key_file(state)).await?;
    let (choice, key) = match (&request, &stored) {
        (Some(request), _) => {
            let old = stored
                .as_ref()
                .map(|s| (&s.choice, !matches!(s.key, Ok(None))));
            read(request, old).map_err(unusable)?
        }
        (None, Some(setting)) => (setting.choice.clone(), Key::Keep),
        (None, None) => {
            return Err(unusable(vec![PathError::new(
                "provider",
                "no provider is set",
            )]))
        }
    };
    let key = match key {
        Key::New(key) => Some(key),
        Key::None => None,
        Key::Keep => match stored.map(|s| s.key) {
            Some(Ok(key)) => key,
            Some(Err(_)) => {
                return Err(unusable(vec![PathError::new(
                    "api_key",
                    "the stored key can't be read on this server. Give it again",
                )]))
            }
            None => None,
        },
    };
    let Ok(_busy) = BUSY.try_lock() else {
        return Err(AppError::ConflictError(
            "a test is already running. Wait for it to finish".into(),
        ));
    };
    let started = std::time::Instant::now();
    let answer = vision_test::ask(&choice, key.as_deref()).await;
    Ok(VisionTestResponse {
        ok: answer.is_ok(),
        picture: vision_test::PICTURE,
        took_ms: started.elapsed().as_millis() as u64,
        error: answer.as_ref().err().map(|cause| VisionTestError {
            code: cause.code(),
            message: cause.message(),
        }),
        answer: answer.ok(),
    })
}

async fn of_monitor(
    state: &AppState,
    monitor: &monitors::Model,
) -> AppResult<MonitorVisionResponse> {
    let wanted = Wanted::from(repo::of_monitor(state.db(), monitor.id).await?);
    let setting = Setting::load(state.db(), key_file(state)).await?;
    let in_use = in_use(state, monitor.id).await?;
    let detects = monitor.analysing != Analysing::None;
    let leaves = match &setting {
        Some(setting) => Some(vision::leaves_network(&setting.choice).await),
        None => None,
    };
    Ok(MonitorVisionResponse {
        monitor_id: monitor.id,
        describe_events: wanted.describe,
        review_events: wanted.review,
        in_use,
        pictures_leave_network: leaves,
        problems: problems(state, wanted, setting.as_ref(), detects),
        provider: setting.map(|s| s.choice.provider),
    })
}

/// What is done with the monitor's events. 404 if it is unknown or the caller may
/// not see it.
pub async fn get_monitor(
    state: &AppState,
    monitor_id: u32,
    scope: &MonitorScope,
) -> AppResult<MonitorVisionResponse> {
    of_monitor(state, &visible(state, monitor_id, scope).await?).await
}

/// Switch either on or off for the monitor, and give its worker the result.
pub async fn replace_monitor(
    state: &AppState,
    monitor_id: u32,
    request: MonitorVisionRequest,
    scope: &MonitorScope,
) -> AppResult<MonitorVisionResponse> {
    let monitor = visible(state, monitor_id, scope).await?;
    let row = zmnext_vision_monitor::Model {
        monitor_id,
        describe_events: request.describe_events,
        review_events: request.review_events,
        updated_at: crate::util::time::db_datetime(crate::util::time::utc_now()),
    };
    repo::save_monitor(state.db(), row).await?;
    if in_use(state, monitor_id).await? {
        if let WorkerApply::Refused(errors) = apply_to_worker(state, monitor_id).await {
            tracing::warn!(
                "monitor {monitor_id}: worker refused its default pipeline ({errors:?}); \
                 restarting it"
            );
            reload_or_later(state, monitor_id).await;
        }
    }
    of_monitor(state, &monitor).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(body: serde_json::Value) -> VisionSettingsRequest {
        serde_json::from_value(body).unwrap()
    }

    fn openai() -> Choice {
        Choice::new("openai", "eye", None, false)
    }

    fn faults(body: serde_json::Value, stored: Option<(&Choice, bool)>) -> Vec<String> {
        let errors = read(&request(body), stored).unwrap_err();
        errors.into_iter().map(|e| e.path).collect()
    }

    #[test]
    fn a_stored_key_stays_only_with_its_provider_and_address() {
        let old = openai();
        let old = Some((&old, true));
        let key = |body| read(&request(body), old).unwrap().1;
        let same = json!({"provider": "openai", "model": "newer"});
        assert_eq!(key(same.clone()), Key::Keep);
        for other in [
            json!({"provider": "anthropic", "model": "eye"}),
            json!({"provider": "openai", "model": "eye", "server_url": "https://x.example/v1"}),
            json!({"provider": "local", "model": "eye"}),
        ] {
            assert_eq!(faults(other.clone(), old), ["api_key"], "{other}");
            let mut given = other.clone();
            given["api_key"] = json!("sk-new");
            assert_eq!(key(given), Key::New("sk-new".into()));
            // Dropping the old key is a way out too.
            let mut dropped = other;
            dropped["api_key"] = json!(null);
            assert_eq!(key(dropped), Key::None);
        }
        for nothing in [json!(null), json!(""), json!(" ")] {
            let mut body = same.clone();
            body["api_key"] = nothing;
            assert_eq!(key(body), Key::None);
        }
    }

    #[test]
    fn a_company_needs_a_key_at_first() {
        let body = json!({"provider": "openai", "model": "eye"});
        assert_eq!(faults(body.clone(), None), ["api_key"]);
        let old = openai();
        assert_eq!(faults(body, Some((&old, false))), ["api_key"]);
        let local = json!({"provider": "local", "model": "eye"});
        assert_eq!(read(&request(local), None).unwrap().1, Key::None);
        let bad = json!({"provider": "openai", "model": "", "api_key": "a b"});
        assert_eq!(faults(bad, None), ["model", "api_key"]);
    }

    #[test]
    fn the_key_is_not_in_the_debug_text() {
        let request = request(json!({"provider": "openai", "model": "eye", "api_key": "sk-x"}));
        assert!(!format!("{request:?}").contains("sk-x"));
    }
}
