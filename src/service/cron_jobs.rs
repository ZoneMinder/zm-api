//! ZoneMinder 1.39.43's `CronJobs`, mirroring `web/includes/actions/cron.php`:
//! a command run on a schedule from the ZoneMinder block of the web user's
//! crontab. Anyone who can edit these can run commands as the web user, so the
//! routes need System (View to read, Edit to change), as ZoneMinder gates its
//! own page. Every change rebuilds the crontab.

use sea_orm::{ActiveModelTrait, EntityTrait, NotSet, QueryOrder, Set};

use crate::dto::request::cron_jobs::{CreateCronJobRequest, UpdateCronJobRequest};
use crate::dto::response::cron_jobs::{CronJobResponse, CronJobSavedResponse};
use crate::entity::cron_jobs;
use crate::error::{AppError, AppResult};
use crate::server::state::AppState;
use crate::service::crontab::{self, CrontabStatus};

fn not_found(id: u32) -> AppError {
    AppError::NotFoundError(crate::error::Resource {
        details: vec![("id".into(), id.to_string())],
        resource_type: crate::error::ResourceType::CronJob,
    })
}

/// A request's schedule as it is stored: canonical when it is one, otherwise
/// as given, for [`check`] to refuse by name.
fn stored_schedule(spec: &str) -> String {
    crontab::canonical_schedule(spec).unwrap_or_else(|| spec.to_string())
}

/// Schedule and command checked as ZoneMinder checks them before they reach a
/// crontab line, with the allow-list's refusal naming what is allowed.
async fn check(
    state: &AppState,
    schedule: &str,
    command: &str,
    server_id: Option<u32>,
) -> AppResult<()> {
    if !crontab::schedule_is_valid(schedule) {
        return Err(AppError::BadRequestError(format!(
            "schedule {schedule:?} is not a five-field cron spec this can run \
             (minute hour day-of-month month day-of-week; *, lists, ranges, steps)"
        )));
    }
    if !crontab::command_is_valid(command) {
        return Err(AppError::BadRequestError(
            "command must be one line, with every % written \\% and no trailing lone backslash"
                .into(),
        ));
    }
    let allowed = crontab::allowed_commands(state).await;
    if !crontab::command_is_allowed(command, &allowed) {
        return Err(AppError::PermissionDeniedError(format!(
            "ZM_ALLOWED_COMMANDS allows only: {} (and no ;, |, &, ` or $( in the command)",
            allowed
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }
    if let Some(id) = server_id {
        if crate::repo::servers::find_by_id(state.db(), id)
            .await?
            .is_none()
        {
            return Err(AppError::BadRequestError(format!(
                "server {id} does not exist"
            )));
        }
    }
    Ok(())
}

async fn find(state: &AppState, id: u32) -> AppResult<cron_jobs::Model> {
    cron_jobs::Entity::find_by_id(id)
        .one(state.db())
        .await?
        .ok_or_else(|| not_found(id))
}

pub async fn list(state: &AppState) -> AppResult<Vec<CronJobResponse>> {
    Ok(cron_jobs::Entity::find()
        .order_by_asc(cron_jobs::Column::Id)
        .all(state.db())
        .await?
        .iter()
        .map(CronJobResponse::from)
        .collect())
}

pub async fn get(state: &AppState, id: u32) -> AppResult<CronJobResponse> {
    Ok(CronJobResponse::from(&find(state, id).await?))
}

pub async fn create(
    state: &AppState,
    req: CreateCronJobRequest,
) -> AppResult<CronJobSavedResponse> {
    let schedule = stored_schedule(&req.schedule);
    let command = req.command.trim().to_string();
    check(state, &schedule, &command, req.server_id).await?;
    let name = req
        .name
        .map(|n| n.trim().to_string())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| command.chars().take(64).collect());
    let saved = cron_jobs::ActiveModel {
        id: NotSet,
        name: Set(name),
        enabled: Set(u8::from(req.enabled.unwrap_or(true))),
        schedule: Set(schedule),
        command: Set(command),
        server_id: Set(req.server_id),
    }
    .insert(state.db())
    .await?;
    tracing::info!(
        "added scheduled task {}: {} {}",
        saved.id,
        saved.schedule,
        saved.command
    );
    Ok(CronJobSavedResponse {
        job: CronJobResponse::from(&saved),
        crontab: crontab::rebuild(state).await,
    })
}

pub async fn update(
    state: &AppState,
    id: u32,
    req: UpdateCronJobRequest,
) -> AppResult<CronJobSavedResponse> {
    let row = find(state, id).await?;
    let schedule = req
        .schedule
        .as_deref()
        .map_or(row.schedule.clone(), stored_schedule);
    let command = req
        .command
        .as_deref()
        .map_or(row.command.clone(), |c| c.trim().to_string());
    let server_id = req.server_id.unwrap_or(row.server_id);
    check(state, &schedule, &command, server_id).await?;
    let mut am: cron_jobs::ActiveModel = row.into();
    if let Some(name) = req
        .name
        .map(|n| n.trim().to_string())
        .filter(|n| !n.is_empty())
    {
        am.name = Set(name);
    }
    if let Some(v) = req.enabled {
        am.enabled = Set(u8::from(v));
    }
    am.schedule = Set(schedule);
    am.command = Set(command);
    am.server_id = Set(server_id);
    let saved = am.update(state.db()).await?;
    tracing::info!(
        "updated scheduled task {}: {} {}",
        saved.id,
        saved.schedule,
        saved.command
    );
    Ok(CronJobSavedResponse {
        job: CronJobResponse::from(&saved),
        crontab: crontab::rebuild(state).await,
    })
}

pub async fn delete(state: &AppState, id: u32) -> AppResult<CrontabStatus> {
    let res = cron_jobs::Entity::delete_by_id(id).exec(state.db()).await?;
    if res.rows_affected == 0 {
        return Err(not_found(id));
    }
    tracing::info!("deleted scheduled task {id}");
    Ok(crontab::rebuild(state).await)
}
