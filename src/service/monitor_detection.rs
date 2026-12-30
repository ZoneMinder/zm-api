//! Service for the detector settings a monitor has of its own
//! ([`crate::service::zmnext::detection`]), and for the plugins and models the
//! installed zm-next offers.

use serde_json::{json, Value};

use super::monitor_acl::MonitorScope;
use super::monitor_pipeline::{
    apply_to_worker, as_offered, available, invalid_pipeline, models, reload_or_later, runs_here,
    WorkerApply,
};
use crate::dto::response::monitor_detection::*;
use crate::entity::monitors;
use crate::entity::sea_orm_active_enums::Analysing;
use crate::error::{AppError, AppResult, Resource, ResourceType};
use crate::migration::upstream::zm_1_39_17::COCO;
use crate::repo;
use crate::server::state::AppState;
use crate::service::zmnext::detection::{problems, Detection, Settings};
use crate::service::zmnext::models::no_model;
use crate::service::zmnext::{control::PathError, graph, installed, onnx_info, pipeline};

pub(super) async fn visible(
    state: &AppState,
    monitor_id: u32,
    scope: &MonitorScope,
) -> AppResult<monitors::Model> {
    crate::service::monitor::get_by_id(state, monitor_id, scope).await?;
    repo::monitors::find_by_id(state.db(), monitor_id)
        .await?
        .ok_or_else(|| {
            AppError::NotFoundError(Resource {
                details: vec![("id".into(), monitor_id.to_string())],
                resource_type: ResourceType::Monitor,
            })
        })
}

pub(super) fn worker(state: &AppState) -> Option<std::path::PathBuf> {
    Some(state.daemon_manager.as_ref()?.zmcore_installed()?.0)
}

/// The settings the monitor's pipeline is made with on this server.
pub(super) async fn pipeline_config(
    state: &AppState,
    monitor_id: u32,
) -> crate::configure::zmnext::PipelineConfig {
    let made_with = match &state.daemon_manager {
        Some(manager) => manager.zmnext_pipeline_config(monitor_id).await,
        None => None,
    };
    made_with.unwrap_or_else(|| state.config.zmnext.pipeline.current())
}

/// Whether the monitor's detector takes its settings from here.
pub(super) async fn in_use(state: &AppState, monitor_id: u32) -> AppResult<bool> {
    Ok(runs_here(state, monitor_id).await?
        && repo::monitor_pipeline::find_by_monitor(state.db(), monitor_id)
            .await?
            .is_none())
}

async fn response(
    state: &AppState,
    monitor: &monitors::Model,
) -> AppResult<MonitorDetectionResponse> {
    let synopsis = state.config.synopsis.enabled
        && state.config.synopsis.enabled_monitors.contains(&monitor.id);
    let detection = Detection::load(
        state.db(),
        &pipeline_config(state, monitor.id).await,
        worker(state).as_deref(),
        monitor,
        synopsis,
    )
    .await?;
    Ok(MonitorDetectionResponse {
        monitor_id: monitor.id,
        settings: detection.settings,
        effective: detection.effective,
        defaults: detection.defaults,
        applies: detection.applies,
        in_use: in_use(state, monitor.id).await?,
    })
}

/// The monitor's detector settings. 404 if it is unknown or the caller may not
/// see it.
pub async fn get(
    state: &AppState,
    monitor_id: u32,
    scope: &MonitorScope,
) -> AppResult<MonitorDetectionResponse> {
    response(state, &visible(state, monitor_id, scope).await?).await
}

/// Replace the settings the monitor has of its own and give its worker the
/// result. If the worker refuses them, the old ones are put back.
pub async fn replace(
    state: &AppState,
    monitor_id: u32,
    body: Value,
    scope: &MonitorScope,
) -> AppResult<MonitorDetectionResponse> {
    let monitor = visible(state, monitor_id, scope).await?;
    available(state).map_err(AppError::ServiceUnavailableError)?;
    let Value::Object(settings) = body else {
        return Err(AppError::BadRequestError(
            "the settings must be a JSON object".into(),
        ));
    };
    let schema = worker(state).and_then(|w| installed::schema(&w, "decode_detect"));
    let mut schema = schema.ok_or_else(|| {
        AppError::ServiceUnavailableError(
            "the zm-next installed on this server has no plugin schemas to check settings with; \
             it needs a newer zm-next"
                .into(),
        )
    })?;
    as_offered(state, "decode_detect", &mut schema);
    let mut errors = problems(&settings, &schema);
    if errors.is_empty() {
        errors = Detection::conflicts(
            &settings,
            &models(state).await?,
            &schema,
            pipeline::second_stream(&monitor).is_some(),
        );
    }
    if !errors.is_empty() {
        return Err(invalid_pipeline(
            "these detection settings can't be used",
            errors,
        ));
    }

    let previous = repo::zmnext_detection::find(state.db(), monitor_id).await?;
    let text = (!settings.is_empty()).then(|| Value::Object(settings.clone()).to_string());
    save(state, monitor_id, text).await?;
    let refused = apply(state, &monitor, &settings).await?;
    if !refused.is_empty() {
        // The worker kept its pipeline; put the settings back in step.
        save(state, monitor_id, previous).await?;
        return Err(invalid_pipeline(
            "the worker refused the settings and kept its current ones",
            refused,
        ));
    }
    response(state, &monitor).await
}

/// Remove the settings the monitor has of its own.
pub async fn delete(
    state: &AppState,
    monitor_id: u32,
    scope: &MonitorScope,
) -> AppResult<MonitorDetectionResponse> {
    let monitor = visible(state, monitor_id, scope).await?;
    save(state, monitor_id, None).await?;
    apply(state, &monitor, &Settings::new()).await?;
    response(state, &monitor).await
}

async fn save(state: &AppState, monitor_id: u32, settings: Option<String>) -> AppResult<()> {
    let now = crate::util::time::utc_now();
    Ok(repo::zmnext_detection::save(state.db(), monitor_id, settings, now).await?)
}

/// Give the monitor's worker its new settings, if it is using them. Returns what
/// it refused of them.
async fn apply(
    state: &AppState,
    monitor: &monitors::Model,
    settings: &Settings,
) -> AppResult<Vec<PathError>> {
    if monitor.analysing == Analysing::None || !in_use(state, monitor.id).await? {
        return Ok(Vec::new());
    }
    let WorkerApply::Refused(errors) = apply_to_worker(state, monitor.id).await else {
        return Ok(Vec::new());
    };
    let about_settings: Vec<PathError> = errors
        .iter()
        .filter_map(|e| within_settings(e.clone(), settings))
        .collect();
    if about_settings.is_empty() {
        // Something else in the pipeline zm-api makes, which a worker that
        // starts with it takes.
        tracing::warn!(
            "monitor {}: worker refused its default pipeline ({errors:?}); restarting it",
            monitor.id
        );
        reload_or_later(state, monitor.id).await;
    }
    Ok(about_settings)
}

/// A worker's complaint about a detector setting, by its path within the
/// settings. `None` when it is about something else in the pipeline.
fn within_settings(error: PathError, settings: &Settings) -> Option<PathError> {
    let (_, path) = error.path.split_once(".cfg.")?;
    let key = path.split(['.', '[']).next()?;
    settings
        .contains_key(key)
        .then(|| PathError::new(path, error.message))
}

/// The plugins a pipeline can be built from, with the schemas of their settings.
pub async fn plugins(state: &AppState) -> AppResult<ZmNextPluginsResponse> {
    available(state).map_err(AppError::ServiceUnavailableError)?;
    let worker = worker(state).unwrap_or_default();
    let plugins = installed::plugins(&worker)
        .into_iter()
        .filter(|p| p.is_offered() && graph::may_use(&p.kind))
        .filter_map(|p| {
            let version = p.version().map(str::to_string);
            let mut schema = p.schema?;
            as_offered(state, &p.kind, &mut schema);
            let settings = schema.get_mut("properties").and_then(Value::as_object_mut);
            for (key, rules) in settings.into_iter().flatten() {
                if let (false, Some(rules)) = (graph::may_set(&p.kind, key), rules.as_object_mut())
                {
                    rules.insert("x-server".into(), json!(true));
                }
            }
            Some(ZmNextPlugin {
                kind: p.kind,
                version,
                schema,
            })
        })
        .collect();
    Ok(ZmNextPluginsResponse {
        zm_next_version: match installed::version(&worker) {
            Some(version) => Some(version),
            None => running_version(state).await,
        },
        plugins,
    })
}

/// The version a running worker gives.
async fn running_version(state: &AppState) -> Option<String> {
    let router = state.source_router.as_ref()?;
    let monitors = repo::zmnext_monitor::enabled_ids(state.db()).await.ok()?;
    monitors
        .into_iter()
        .find_map(|id| router.worker_status(id)?.zm_next_version)
}

/// The models a detector can be given.
pub async fn available_models(state: &AppState) -> AppResult<ZmNextModelsResponse> {
    available(state).map_err(AppError::ServiceUnavailableError)?;
    let installed = models(state).await?;
    let mut out = Vec::new();
    for (name, file) in installed.usable() {
        let mut info = onnx_info::read(&file);
        let class_names = match info.class_names.take() {
            Some(names) => Some(names),
            None => repo::ai::class_names_of_model(state.db(), &name).await?,
        };
        // What zm-next calls the classes of a detector it isn't told about.
        let coco = || info.format.map(|_| COCO.map(str::to_string).to_vec());
        out.push(ZmNextModel {
            name,
            size: std::fs::metadata(&file).ok().map(|m| m.len()),
            input_size: info.input_size,
            class_names: class_names.or_else(coco),
            settings: info.settings(),
            license: info.license,
        });
    }
    Ok(ZmNextModelsResponse {
        models: out,
        default: installed.default_name(),
        no_model: worker(state).and_then(|worker| no_model(&state.config.zmnext.pipeline, &worker)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_workers_complaint_is_the_settings_only_when_it_is_about_one() {
        let settings = json!({"motion": {"min_cells": 1}, "class_filter": [1]});
        let settings = settings.as_object().unwrap();
        let path = |p: &str| within_settings(PathError::new(p, "no"), settings).map(|e| e.path);
        let at = |key: &str| path(&format!("plugins[0].children[0].cfg.{key}"));
        assert_eq!(at("motion.min_cells").unwrap(), "motion.min_cells");
        assert_eq!(at("class_filter[0]").unwrap(), "class_filter[0]");
        assert_eq!(at("ep"), None);
        assert_eq!(path("plugins[0].children[1]"), None);
        assert_eq!(path(""), None);
    }
}
