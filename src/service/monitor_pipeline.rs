//! Service for a monitor's stored zm-next processing graph (the "free graph").
//!
//! The graph is the part of the pipeline ZoneMinder has no schema for; it is
//! validated here ([`crate::service::zmnext::graph`]), persisted to the
//! `monitor_pipeline` table, and composed with the monitor-derived capture/store
//! nodes at worker spawn (`service::zmnext::pipeline::compose_pipeline`). A
//! successful write best-effort restarts the worker so the change takes effect.

use serde_json::Value;

use crate::dto::response::monitor_pipeline::MonitorPipelineResponse;
use crate::error::{AppError, AppResult, Resource, ResourceType};
use crate::repo;
use crate::server::state::AppState;
use crate::service::monitor_acl::MonitorScope;
use crate::service::zmnext::control::{validate_graph_with_schemas, PathError, SecretRule};
use crate::service::zmnext::models::{self, Models};
use crate::service::zmnext::{detection::Detection, fit, graph, installed, pipeline};

/// Kind to schema for each plugin, and where the schemas came from.
type Schemas = (std::collections::BTreeMap<String, Value>, String);

/// Fetch a monitor's processing graph: the stored one, or the one made from its
/// settings. 404 if the monitor is unknown or the caller may not see it.
pub async fn get(
    state: &AppState,
    monitor_id: u32,
    scope: &MonitorScope,
) -> AppResult<MonitorPipelineResponse> {
    // Enforce monitor row ACL + existence (404 for unknown/forbidden monitor).
    crate::service::monitor::get_by_id(state, monitor_id, scope).await?;
    match repo::monitor_pipeline::find_by_monitor(state.db(), monitor_id).await? {
        // A graph saved before secrets were split out: move them now, so the
        // response never carries a secret value.
        Some(row) => {
            let row = crate::service::zmnext::secrets::migrate_row(
                state.db(),
                &state.config.zmnext.secrets.key_file,
                row,
            )
            .await?;
            stored_response(state, row).await
        }
        None => generated(state, monitor_id).await,
    }
}

/// The graph a monitor with none stored runs, made from its settings.
async fn generated(state: &AppState, monitor_id: u32) -> AppResult<MonitorPipelineResponse> {
    let monitor = repo::monitors::find_by_id(state.db(), monitor_id)
        .await?
        .ok_or_else(|| {
            AppError::NotFoundError(Resource {
                details: vec![("id".into(), monitor_id.to_string())],
                resource_type: ResourceType::Monitor,
            })
        })?;
    let synopsis = state.config.synopsis.enabled
        && state.config.synopsis.enabled_monitors.contains(&monitor_id);
    let cfg = &super::monitor_detection::pipeline_config(state, monitor_id).await;
    let worker = super::monitor_detection::worker(state);
    let detection = Detection::load(state.db(), cfg, worker.as_deref(), &monitor, synopsis).await?;
    let mut response = MonitorPipelineResponse::generated(
        monitor_id,
        pipeline::monitor_processing_graph(
            cfg,
            pipeline::Analysis::from_monitor(&monitor.analysing, synopsis),
            &detection,
            pipeline::second_stream(&monitor).is_some(),
        ),
    );
    response.no_model = no_model(state, &response.graph);
    Ok(response)
}

/// What to say when a detector in `graph` needs the server's model and that
/// isn't installed.
fn no_model(state: &AppState, graph: &Value) -> Option<models::NoModel> {
    available(state).ok()?;
    let worker = super::monitor_detection::worker(state)?;
    models::uses_default(graph)
        .then(|| models::no_model(&state.config.zmnext.pipeline, &worker))
        .flatten()
}

/// A stored graph as the API returns it: one saved when a model was a path
/// names the model instead, so it can be sent back as it is.
async fn stored_response(
    state: &AppState,
    row: crate::entity::monitor_pipeline::Model,
) -> AppResult<MonitorPipelineResponse> {
    let mut response = MonitorPipelineResponse::from(row);
    models(state).await?.name_paths(&mut response.graph);
    if available(state).is_ok() {
        response.warnings = misfits(state, &response.graph).await?;
        response.no_model = no_model(state, &response.graph);
    }
    Ok(response)
}

/// What the installed zm-next won't take in a stored graph. zm-api leaves some
/// old settings out when it runs one, so the rest is checked without them, and
/// the first of them is reported too.
async fn misfits(state: &AppState, stored: &Value) -> AppResult<Vec<PathError>> {
    let mut runs = stored.clone();
    graph::prepare_stored(&mut runs);
    let schemas = installed_schemas(state).map(|s| offered(state, s));
    let mut found = problems(state, &runs, schemas.as_ref()).await?;
    if let Err(message) = graph::validate_graph(stored) {
        if !found.iter().any(|known| known.message == message) {
            found.insert(0, PathError::new("", message));
        }
    }
    Ok(found)
}

/// What is wrong with a graph, by zm-api's rules, its models, and `schemas`.
async fn problems(
    state: &AppState,
    graph_doc: &Value,
    schemas: Option<&Schemas>,
) -> AppResult<Vec<PathError>> {
    let checked = match graph::validate_graph(graph_doc) {
        Ok(()) => with_models(state, graph_doc).await?,
        Err(message) => Err(message),
    };
    Ok(match (checked, schemas) {
        (Err(message), _) => vec![PathError::new("", message)],
        (Ok(_), None) => vec![],
        (Ok(graph), Some((schemas, _))) => schema_problems(&graph, schemas),
    })
}

/// What a worker with these schemas won't take in a graph that has its models'
/// paths.
fn schema_problems(
    graph: &Value,
    schemas: &std::collections::BTreeMap<String, Value>,
) -> Vec<PathError> {
    let mut found = validate_graph_with_schemas(graph, schemas, SecretRule::LiteralOrReference);
    found.extend(fit::unreadable_models(graph, schemas));
    found
}

pub(super) async fn models(state: &AppState) -> AppResult<Models> {
    Models::load(state.db(), &state.config.zmnext.pipeline).await
}

/// Validate and replace a monitor's processing graph, then best-effort restart
/// its worker. The graph document is `{ "plugins": [...] }`. Verifies the monitor
/// exists/accessible (404) before writing, so we never persist an orphan row.
pub async fn replace(
    state: &AppState,
    monitor_id: u32,
    graph_doc: Value,
    scope: &MonitorScope,
) -> AppResult<MonitorPipelineResponse> {
    crate::service::monitor::get_by_id(state, monitor_id, scope).await?;
    let previous = repo::monitor_pipeline::find_by_monitor(state.db(), monitor_id).await?;
    let saved = previous
        .as_ref()
        .and_then(|row| serde_json::from_str::<Value>(&row.graph_json).ok());
    let mut graph_doc = graph_doc;
    if let Some(saved) = &saved {
        crate::service::zmnext::secrets::forget_old_address(saved, &mut graph_doc);
    }
    graph::validate_graph(&graph_doc).map_err(AppError::BadRequestError)?;
    let with_models = with_models(state, &graph_doc)
        .await?
        .map_err(AppError::BadRequestError)?;
    if let Some((schemas, _)) = worker_schemas(state, monitor_id).await {
        let errors = schema_problems(&with_models, &schemas);
        if !errors.is_empty() {
            return Err(invalid_pipeline(
                "the graph doesn't match the worker's plugin schemas",
                errors,
            ));
        }
    }

    // Secret values go to the encrypted store; the saved graph holds only
    // `{"$secret": ...}` references.
    if let Some(name) = crate::service::zmnext::secrets::redirected(saved.as_ref(), &graph_doc) {
        return Err(AppError::BadRequestError(format!(
            "`{{\"$secret\": \"{name}\"}}` keeps a stored secret only while it is used in the \
             same place and sent to the same destination; give the value again"
        )));
    }
    let key_file = &state.config.zmnext.secrets.key_file;
    crate::service::zmnext::secrets::stash_secrets(
        state.db(),
        key_file,
        monitor_id,
        &mut graph_doc,
    )
    .await?;
    let body = serde_json::to_string(&graph_doc)?;
    let now = crate::util::time::utc_now();
    let row = repo::monitor_pipeline::upsert(state.db(), monitor_id, body, 1, now).await?;

    if let WorkerApply::Refused(errors) = apply_to_worker(state, monitor_id).await {
        // The worker kept its pipeline; put the stored graph back in step.
        restore_graph(state, monitor_id, previous, now).await?;
        return Err(invalid_pipeline(
            "the worker refused the graph and kept its current pipeline",
            errors,
        ));
    }
    crate::service::zmnext::secrets::prune_secrets(state.db(), monitor_id, Some(&graph_doc))
        .await?;
    stored_response(state, row).await
}

/// Remove a monitor's stored graph (reverts it to the default generated
/// pipeline), then best-effort restart its worker.
pub async fn delete(state: &AppState, monitor_id: u32, scope: &MonitorScope) -> AppResult<()> {
    crate::service::monitor::get_by_id(state, monitor_id, scope).await?;
    repo::monitor_pipeline::delete_by_monitor(state.db(), monitor_id).await?;
    crate::service::zmnext::secrets::prune_secrets(state.db(), monitor_id, None).await?;
    apply_or_log(state, monitor_id).await;
    Ok(())
}

/// Whether zm-next captures this monitor here. The monitor's switch stays on
/// after a hand-back to ZoneMinder's own daemons, which start zmc whatever it
/// says, so the switch alone doesn't tell.
pub async fn runs_here(state: &AppState, monitor_id: u32) -> AppResult<bool> {
    match &state.daemon_manager {
        Some(mgr) if state.config.zmnext.enabled => mgr.use_zmnext(monitor_id).await,
        _ => Ok(false),
    }
}

/// The monitors [`runs_here`] is true of, some of which another server may run.
pub async fn all_run_here(state: &AppState) -> AppResult<Vec<u32>> {
    if !state.config.zmnext.enabled || state.daemon_manager.is_none() {
        return Ok(Vec::new());
    }
    Ok(repo::zmnext_monitor::enabled_ids(state.db()).await?)
}

/// Whether this server can run a monitor on zm-next, or why it can't.
pub fn available(state: &AppState) -> Result<(), String> {
    let Some(mgr) = state
        .daemon_manager
        .as_ref()
        .filter(|_| state.config.zmnext.enabled)
    else {
        return Err(
            "zm-next is not available on this server: [zmnext].enabled is off, \
             or daemon control is passive"
                .to_string(),
        );
    };
    match mgr.zmcore_installed() {
        Some((path, false)) => Err(format!(
            "zm-next isn't installed on this server: {} not found \
             (set [zmnext.worker].binary)",
            path.display()
        )),
        _ => Ok(()),
    }
}

/// "Make this monitor zm-next": switch it on in `zmnext_monitor` and restart it
/// on a worker. A monitor with no stored graph runs the pipeline made from its
/// row and zones. That one is returned but not stored: a stored copy would go
/// stale as the monitor's settings change. Reversible via [`disable_zmnext`].
pub async fn enable_zmnext(
    state: &AppState,
    monitor_id: u32,
    scope: &MonitorScope,
) -> AppResult<MonitorPipelineResponse> {
    // Setting the flag with no runtime to honour it returned 200 and
    // restarted the legacy zmc for nothing (#121).
    available(state).map_err(AppError::ServiceUnavailableError)?;
    crate::service::monitor::get_by_id(state, monitor_id, scope).await?;
    repo::zmnext_monitor::set_enabled(state.db(), monitor_id, true, crate::util::time::utc_now())
        .await?;

    let response = match repo::monitor_pipeline::find_by_monitor(state.db(), monitor_id).await? {
        Some(existing) => stored_response(state, existing).await?,
        None => generated(state, monitor_id).await?,
    };
    apply_or_log(state, monitor_id).await;
    Ok(response)
}

/// How long to wait for more zone edits before applying them: drawing a set of
/// zones is several saves, and each apply restarts the pipeline.
const ZONE_EDIT_SETTLE: std::time::Duration = std::time::Duration::from_secs(1);

/// The monitor's zones changed: give its running zm-next worker the new ones,
/// shortly and in the background. Does nothing for a monitor without one.
pub fn zones_changed(state: &AppState, monitor_id: u32) {
    refresh_soon(state, monitor_id, "zones");
}

/// Look at the zones of this server's zm-next workers every minute: another program,
/// or a server that can't reach this one, may have changed them.
pub async fn watch_zones(state: AppState) {
    let mut every = tokio::time::interval(std::time::Duration::from_secs(60));
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        every.tick().await;
        if let Err(e) = look_at_zones(&state).await {
            tracing::warn!("couldn't look at the zones of the cameras on zm-next: {e}");
        }
    }
}

/// Give a worker its monitor's zones if they aren't the ones it was given last.
pub async fn look_at_zones(state: &AppState) -> AppResult<()> {
    if let Some(mgr) = &state.daemon_manager {
        for monitor_id in mgr.with_other_zones().await? {
            zones_changed(state, monitor_id);
        }
    }
    Ok(())
}

/// Give the monitor's zm-next worker, if it has one, a pipeline made anew because
/// `what` changed. Shortly and in the background, and again until it works. The
/// worker's status says so while it doesn't.
pub(super) fn refresh_soon(state: &AppState, monitor_id: u32, what: &'static str) {
    const LONGEST_WAIT: std::time::Duration = std::time::Duration::from_secs(60);
    let Some(mgr) = state.daemon_manager.clone() else {
        return;
    };
    // One at a time does it for a monitor, until there is no newer change.
    if !state.config.zmnext.enabled || !mgr.changes.add(monitor_id) {
        return;
    }
    let state = state.clone();
    tokio::spawn(async move {
        let mut wait = ZONE_EDIT_SETTLE;
        loop {
            tokio::time::sleep(wait).await;
            // Before the zones are read, so an edit from here on gets its own apply.
            let count = mgr.changes.count(monitor_id);
            match refresh(&state, &mgr, monitor_id, what).await {
                Ok(()) if mgr.changes.applied(monitor_id, count) => return,
                Ok(()) => wait = ZONE_EDIT_SETTLE,
                Err(why) => {
                    tracing::warn!("monitor {monitor_id}: its new {what} aren't in use yet: {why}");
                    let text = format!(
                        "The monitor's new {what} aren't in use yet. zm-api keeps trying. The \
                         reason: {why}"
                    );
                    mgr.changes.failed(monitor_id, text);
                    wait = (wait * 2).min(LONGEST_WAIT);
                }
            }
        }
    });
}

/// One try of [`refresh_soon`], or why the worker still has the old pipeline.
async fn refresh(
    state: &AppState,
    mgr: &crate::daemon::DaemonManager,
    monitor_id: u32,
    what: &str,
) -> Result<(), String> {
    let on = mgr.use_zmnext(monitor_id).await;
    if !on.map_err(|e| e.to_string())? {
        return Ok(());
    }
    {
        // Not while it is being started with what was there before.
        let _turn = mgr.pipeline_turn(monitor_id).await;
        if !mgr.zmnext_worker_running(monitor_id).await {
            // Down, perhaps waiting to be restarted after a crash.
            let next = mgr.refresh_zmnext_payload(monitor_id).await;
            next.map_err(|e| e.to_string())?;
            if !mgr.zmnext_worker_running(monitor_id).await {
                return Ok(());
            }
        }
    }
    tracing::info!("monitor {monitor_id}: {what} changed; updating its zm-next worker");
    let noted = mgr.note_zones(monitor_id).await;
    noted.map_err(|e| e.to_string())?;
    match try_apply(state, monitor_id).await? {
        WorkerApply::Configured | WorkerApply::Restarted => Ok(()),
        WorkerApply::Refused(errors) => {
            // Left as it is, it would go on with what was just taken away.
            tracing::warn!(
                "monitor {monitor_id}: worker refused its default pipeline ({errors:?}); \
                 restarting it"
            );
            reload_worker(state, monitor_id).await
        }
    }
}

/// Revert a monitor from zm-next: switch it off so legacy zmc/zma resume. The
/// stored graph is kept (dormant) so re-enabling restores the configuration.
pub async fn disable_zmnext(
    state: &AppState,
    monitor_id: u32,
    scope: &MonitorScope,
) -> AppResult<()> {
    crate::service::monitor::get_by_id(state, monitor_id, scope).await?;
    repo::zmnext_monitor::set_enabled(state.db(), monitor_id, false, crate::util::time::utc_now())
        .await?;
    reload_or_later(state, monitor_id).await;
    Ok(())
}

/// The monitor's zm-next worker state, including why supervision gave up on it.
pub async fn worker_status(
    state: &AppState,
    monitor_id: u32,
    scope: &MonitorScope,
) -> AppResult<crate::dto::response::monitor_pipeline::ZmNextWorkerStatusResponse> {
    crate::service::monitor::get_by_id(state, monitor_id, scope).await?;
    let use_zmnext = match &state.daemon_manager {
        Some(_) => runs_here(state, monitor_id).await?,
        None => {
            state.config.zmnext.enabled
                && repo::zmnext_monitor::is_enabled(state.db(), monitor_id).await?
        }
    };
    let worker = match &state.daemon_manager {
        Some(mgr) => mgr.zmnext_worker_status(monitor_id).await.map(Into::into),
        None => None,
    };
    let problem_details = match &state.daemon_manager {
        Some(mgr) if use_zmnext => mgr.zmnext_problems(monitor_id).await,
        _ => Vec::new(),
    };
    Ok(
        crate::dto::response::monitor_pipeline::ZmNextWorkerStatusResponse {
            monitor_id,
            use_zmnext,
            available: available(state).is_ok(),
            supervised: state.daemon_manager.is_some(),
            worker,
            live: state
                .source_router
                .as_ref()
                .and_then(|r| r.worker_status(monitor_id)),
            problems: problem_details.iter().map(|p| p.text.clone()).collect(),
            problem_details,
        },
    )
}

/// Put back the graph a refused configure replaced (or remove the new one),
/// and drop secrets only the refused graph used.
async fn restore_graph(
    state: &AppState,
    monitor_id: u32,
    previous: Option<crate::entity::monitor_pipeline::Model>,
    now: jiff::civil::DateTime,
) -> AppResult<()> {
    match previous {
        Some(old) => {
            repo::monitor_pipeline::upsert(
                state.db(),
                monitor_id,
                old.graph_json.clone(),
                old.version,
                now,
            )
            .await?;
            let old_graph = serde_json::from_str::<Value>(&old.graph_json).ok();
            crate::service::zmnext::secrets::prune_secrets(
                state.db(),
                monitor_id,
                old_graph.as_ref(),
            )
            .await?;
        }
        None => {
            repo::monitor_pipeline::delete_by_monitor(state.db(), monitor_id).await?;
            crate::service::zmnext::secrets::prune_secrets(state.db(), monitor_id, None).await?;
        }
    }
    Ok(())
}

/// `graph_doc` as the worker would get it, with a path for each model it names,
/// or why one can't be used. Never stored or returned: the paths are the
/// server's business.
async fn with_models(state: &AppState, graph_doc: &Value) -> AppResult<Result<Value, String>> {
    let mut graph = graph_doc.clone();
    Ok(models(state).await?.resolve(&mut graph).map(|()| graph))
}

/// Check a graph without saving it, for the pipeline editor. Uses the
/// worker's plugin schemas when it offers them, otherwise zm-api's built-in
/// plugin list.
pub async fn validate(
    state: &AppState,
    monitor_id: u32,
    graph_doc: &Value,
    scope: &MonitorScope,
) -> AppResult<crate::dto::response::monitor_pipeline::PipelineValidationResponse> {
    use crate::dto::response::monitor_pipeline::PipelineValidationResponse;
    crate::service::monitor::get_by_id(state, monitor_id, scope).await?;
    let schemas = worker_schemas(state, monitor_id).await;
    let errors = problems(state, graph_doc, schemas.as_ref()).await?;
    // An error with no path is from zm-api's rules, before the schemas.
    let builtin = errors.iter().any(|e| e.path.is_empty());
    Ok(PipelineValidationResponse {
        valid: errors.is_empty(),
        checked_against: match schemas {
            Some((_, source)) if !builtin => source,
            _ => "builtin".into(),
        },
        errors,
    })
}

pub(super) fn invalid_pipeline(
    message: &str,
    errors: Vec<crate::service::zmnext::control::PathError>,
) -> AppError {
    AppError::InvalidPipelineError {
        message: message.to_string(),
        errors: errors.into_iter().map(|e| (e.path, e.message)).collect(),
    }
}

/// The monitor's worker hello, when it says the worker accepts control
/// commands from zm-api.
async fn control_hello(
    state: &AppState,
    monitor_id: u32,
) -> Option<crate::streaming::source::protocol::WorkerHello> {
    let router = state.source_router.as_ref()?;
    router
        .current_worker_hello(monitor_id, std::time::Duration::from_secs(2))
        .await
        .filter(|h| h.protocol.control >= 1 && h.control_peer)
}

/// Change a plugin's schema to what a graph may say here: only the hardware this
/// server can use, and a switch where zm-next takes a folder for its log.
pub(super) fn as_offered(state: &AppState, kind: &str, schema: &mut Value) {
    match kind {
        "decode_detect" => installed::limit_hardware(
            schema,
            state
                .source_router
                .as_ref()
                .and_then(|r| r.hw_backends())
                .as_deref(),
            state.config.zmnext.share_inference.enabled,
        ),
        "lpr" => installed::switch_plate_log(schema),
        _ => {}
    }
}

fn offered(state: &AppState, (mut schemas, source): Schemas) -> Schemas {
    for (kind, schema) in &mut schemas {
        as_offered(state, kind, schema);
    }
    (schemas, source)
}

/// The plugin schemas installed beside the worker, for a monitor whose worker
/// isn't there to ask.
fn installed_schemas(state: &AppState) -> Option<Schemas> {
    let (worker, _) = state.daemon_manager.as_ref()?.zmcore_installed()?;
    let schemas = installed::schemas(&worker);
    let source = match installed::version(&worker) {
        Some(version) => format!("zm-next {version} schemas"),
        None => "installed zm-next schemas".to_string(),
    };
    (!schemas.is_empty()).then_some((schemas, source))
}

/// The worker's plugin schemas and where they came from: the worker itself, or
/// else the files it was installed with. `None` when neither has them (zmc, or
/// an older zm-next).
async fn worker_schemas(state: &AppState, monitor_id: u32) -> Option<Schemas> {
    Some(offered(state, own_schemas(state, monitor_id).await?))
}

async fn own_schemas(state: &AppState, monitor_id: u32) -> Option<Schemas> {
    let Some(hello) = control_hello(state, monitor_id).await else {
        return installed_schemas(state);
    };
    let router = state.source_router.as_ref()?;
    match crate::service::zmnext::control::fetch_schemas(
        router,
        monitor_id,
        &hello,
        crate::service::zmnext::control::schema_cache(),
        std::time::Duration::from_secs(5),
    )
    .await
    {
        Ok(schemas) => Some((
            schemas,
            format!("zm-next {} schemas", hello.zm_next.version),
        )),
        Err(e) => {
            tracing::warn!("monitor {monitor_id}: couldn't fetch plugin schemas: {e}");
            installed_schemas(state)
        }
    }
}

/// How a graph change reached the worker.
pub(super) enum WorkerApply {
    /// Applied in place with `configure`.
    Configured,
    /// Restarted, or picked up at its next start.
    Restarted,
    /// The worker checked the pipeline and refused it; nothing changed.
    Refused(Vec<crate::service::zmnext::control::PathError>),
}

/// Apply the stored graph to the monitor's worker: `configure` when its hello
/// says it can take one, otherwise a restart as before. When neither can be done now,
/// the worker keeps its pipeline and gets this one later.
pub(super) async fn apply_to_worker(state: &AppState, monitor_id: u32) -> WorkerApply {
    match try_apply(state, monitor_id).await {
        Ok(applied) => applied,
        Err(why) => {
            tracing::warn!("monitor {monitor_id}: can't change its pipeline now: {why}");
            refresh_soon(state, monitor_id, "settings");
            WorkerApply::Restarted
        }
    }
}

/// [`apply_to_worker`], or why the worker still has the old pipeline.
async fn try_apply(state: &AppState, monitor_id: u32) -> Result<WorkerApply, String> {
    if let Some(applied) = configure_worker(state, monitor_id).await? {
        if let (WorkerApply::Configured, Some(snapshots)) = (&applied, &state.snapshot_service) {
            snapshots.forget(monitor_id);
        }
        return Ok(applied);
    }
    reload_worker(state, monitor_id).await?;
    Ok(WorkerApply::Restarted)
}

/// Give the worker its pipeline while it runs. `None` when it has to be restarted.
async fn configure_worker(
    state: &AppState,
    monitor_id: u32,
) -> Result<Option<WorkerApply>, String> {
    use crate::service::zmnext::control::{configure_command, configure_errors};
    use crate::streaming::source::command::CommandError;

    let (Some(mgr), Some(router), Some(_)) = (
        state.daemon_manager.as_ref(),
        state.source_router.as_ref(),
        control_hello(state, monitor_id).await,
    ) else {
        return Ok(None);
    };
    let _turn = mgr.pipeline_turn(monitor_id).await;
    let (mut pipeline, secrets) = match mgr.zmnext_configure_pipeline(monitor_id).await {
        Ok(Some(p)) => p,
        Ok(None) => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    if let Some((schemas, _)) = own_schemas(state, monitor_id).await {
        let left_out = fit::leave_out_unknown(&mut pipeline, &schemas);
        for what in &left_out {
            tracing::warn!("monitor {monitor_id}: its zm-next doesn't have {what}; left out");
        }
        // Started before an update. The pipeline is for the zm-next installed now.
        if left_out
            .iter()
            .any(|what| what.contains("`output_stream_id`"))
        {
            return Ok(None);
        }
    }
    crate::service::zmnext::pipeline::let_rules_pick_sounds(
        &mut pipeline,
        &state.config.zmnext.pipeline,
    );
    let salt = match crate::service::zmnext::secrets::secrets_salt(
        &state.config.zmnext.secrets.key_file,
        monitor_id,
    ) {
        Ok(salt) => salt,
        Err(e) => {
            tracing::warn!("monitor {monitor_id}: no secrets salt ({e}); restarting instead");
            return Ok(None);
        }
    };
    let command = configure_command(&pipeline, &secrets, &salt, "restart");
    match router
        .send_control(monitor_id, command, std::time::Duration::from_secs(30))
        .await
    {
        Ok(data) => {
            tracing::info!(
                "monitor {monitor_id}: worker reconfigured in place (pipeline {})",
                data.get("pipeline_hash")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("hash not reported")
            );
            // A crash restart gives the worker what the supervisor holds.
            if let Err(e) = mgr.refresh_zmnext_payload(monitor_id).await {
                tracing::warn!(
                    "monitor {monitor_id}: a crash restart would use the old pipeline: {e}"
                );
            }
            Ok(Some(WorkerApply::Configured))
        }
        // A worker that has the hello but not configure yet.
        Err(CommandError::Refused { message, .. }) if message.starts_with("unknown_command") => {
            Ok(None)
        }
        Err(CommandError::Refused { message, data }) => Ok(Some(WorkerApply::Refused(
            configure_errors(&message, &data),
        ))),
        Err(e) => {
            tracing::warn!("monitor {monitor_id}: configure didn't complete ({e}); restarting");
            Ok(None)
        }
    }
}

/// [`apply_to_worker`] where there is nothing to roll back to: a refusal is
/// logged, and the worker keeps its current pipeline.
async fn apply_or_log(state: &AppState, monitor_id: u32) {
    if let WorkerApply::Refused(errors) = apply_to_worker(state, monitor_id).await {
        tracing::error!("monitor {monitor_id}: worker refused its default pipeline: {errors:?}");
    }
}

/// Restart the monitor's worker so a graph change is applied now, or leave it stopped
/// if the monitor is switched off. An error means it still has the old pipeline. The
/// change is already persisted, so that needn't fail the request.
pub(super) async fn reload_worker(state: &AppState, monitor_id: u32) -> Result<(), String> {
    if state.daemon_manager.is_none() {
        return Ok(());
    }
    let monitor = repo::monitors::find_by_id(state.db(), monitor_id).await;
    match monitor.map_err(|e| e.to_string())? {
        Some(monitor) => super::monitor_daemons::try_update(state, &monitor, &monitor).await,
        None => Ok(()),
    }
}

/// [`reload_worker`], and later if that can't be done now.
pub(super) async fn reload_or_later(state: &AppState, monitor_id: u32) {
    if let Err(why) = reload_worker(state, monitor_id).await {
        tracing::warn!("monitor {monitor_id}: couldn't be restarted: {why}");
        refresh_soon(state, monitor_id, "settings");
    }
}
