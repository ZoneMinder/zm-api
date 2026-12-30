//! HTTP handlers for what zm-next's analysis stages found: number plates,
//! vehicle speeds, enrolled faces, and descriptions and reviews.
//!
//! Every one is bounded by the caller's [`MonitorScope`]: a list leaves out
//! the monitors they may not view, and an event on one of those is a 404.

use axum::{
    extract::{Path, Query, State},
    Json,
};
use garde::Validate;
use sea_orm::{ColumnTrait, Condition};
use tracing::instrument;

use crate::dto::request::results::{
    parse_ratings, FaceQueryParams, PlateMatch, PlateQueryParams, ResultQueryParams,
    ReviewQueryParams, SpeedQueryParams,
};
use crate::dto::response::results::{
    EventResultsResponse, PaginatedFacesResponse, PaginatedPlatesResponse,
    PaginatedReviewsResponse, PaginatedSpeedsResponse,
};
use crate::dto::PaginatedResponse;
use crate::entity::{zmnext_face, zmnext_plate, zmnext_review, zmnext_speed};
use crate::error::{AppError, AppResponseError, AppResult};
use crate::handlers::events_playback::get_event_entity;
use crate::repo::zmnext_results::{self as repo, ResultFilter, ResultTable};
use crate::server::state::AppState;
use crate::service::monitor_acl::MonitorScope;
use crate::service::zmnext::results::normalise_plate;
use crate::util::authz::Level;

/// The rows of each kind that `GET /events/{id}/results` returns at most.
const EVENT_LIMIT: u64 = 1000;

/// One page of `E`, within what the caller may see.
async fn list<E, R>(
    state: &AppState,
    scope: &MonitorScope,
    params: &ResultQueryParams,
    matching: Condition,
) -> AppResult<PaginatedResponse<R>>
where
    E: ResultTable,
    E::Model: Sync,
    R: From<E::Model>,
{
    params.validate().map_err(AppError::InvalidInputError)?;
    let filter = ResultFilter {
        monitor_ids: visible_monitors(scope, params.monitor_id),
        event_id: params.event_id,
        from: params.start_time.as_ref().map(|t| t.0),
        to: params.end_time.as_ref().map(|t| t.0),
    };
    let page = params.pagination();
    let (rows, total) = repo::find_page::<E>(state.db(), &filter, matching, &page).await?;
    let items = rows.into_iter().map(R::from).collect();
    Ok(PaginatedResponse::from_params(items, total, &page))
}

/// The monitors to look in: the one asked for or all, as far as the caller may
/// view them. `None` is no limit; an empty list finds nothing.
pub(crate) fn visible_monitors(scope: &MonitorScope, asked: Option<u32>) -> Option<Vec<u32>> {
    match asked {
        Some(id) if scope.allows(id, Level::View) => Some(vec![id]),
        Some(_) => Some(Vec::new()),
        None => scope.visible_ids(Level::View),
    }
}

/// List and search the number plates that passed, newest first.
#[utoipa::path(
    get,
    path = "/api/v3/plates",
    operation_id = "listPlates",
    tag = "Analysis Results",
    params(ResultQueryParams, PlateQueryParams),
    responses(
        (status = 200, description = "Plates, newest first", body = PaginatedPlatesResponse),
        (status = 400, description = "Bad request", body = AppResponseError),
        (status = 401, description = "Unauthorized", body = AppResponseError),
    ),
    security(("jwt" = []))
)]
// Plates and names are personal data, so the parameters stay out of the log.
#[instrument(level = "debug", skip_all)]
pub async fn list_plates(
    State(state): State<AppState>,
    scope: MonitorScope,
    Query(params): Query<ResultQueryParams>,
    Query(query): Query<PlateQueryParams>,
) -> AppResult<Json<PaginatedPlatesResponse>> {
    query.validate().map_err(AppError::InvalidInputError)?;
    use zmnext_plate::Column;
    let mut matching = Condition::all();
    if let Some(plate) = &query.plate {
        matching = matching.add(plate_condition(
            &normalise_plate(plate),
            query.plate_match.unwrap_or_default(),
        ));
    }
    if let Some(result) = query.result {
        matching = matching.add(Column::Result.eq(result.as_str()));
    }
    if let Some(watchlisted) = query.watchlisted {
        matching = matching.add(Column::Watchlisted.eq(watchlisted));
    }
    let page = list::<zmnext_plate::Entity, _>(&state, &scope, &params, matching).await?;
    Ok(Json(page.into()))
}

/// `plate` is letters and digits only, so it holds no wildcard of its own.
pub(crate) fn plate_condition(plate: &str, how: PlateMatch) -> Condition {
    use zmnext_plate::Column::Plate;
    match how {
        PlateMatch::Exact => Condition::all().add(Plate.eq(plate)),
        PlateMatch::Partial => Condition::all().add(Plate.like(format!("%{plate}%"))),
        // The plate itself matches too: `_` is any character.
        PlateMatch::Similar => (0..plate.len()).fold(Condition::any(), |any, i| {
            any.add(Plate.like(format!("{}_{}", &plate[..i], &plate[i + 1..])))
        }),
    }
}

/// List vehicle speeds with their error margin, newest first.
#[utoipa::path(
    get,
    path = "/api/v3/speeds",
    operation_id = "listSpeeds",
    tag = "Analysis Results",
    params(ResultQueryParams, SpeedQueryParams),
    responses(
        (status = 200, description = "Speeds, newest first", body = PaginatedSpeedsResponse),
        (status = 400, description = "Bad request", body = AppResponseError),
        (status = 401, description = "Unauthorized", body = AppResponseError),
    ),
    security(("jwt" = []))
)]
#[instrument(level = "debug", skip_all)]
pub async fn list_speeds(
    State(state): State<AppState>,
    scope: MonitorScope,
    Query(params): Query<ResultQueryParams>,
    Query(query): Query<SpeedQueryParams>,
) -> AppResult<Json<PaginatedSpeedsResponse>> {
    use zmnext_speed::Column;
    let mut matching = Condition::all();
    if let Some(kmh) = query.min_kmh {
        matching = matching.add(Column::Kmh.gte(kmh));
    }
    if let Some(over) = query.over_limit {
        matching = matching.add(Column::OverLimit.eq(over));
    }
    let page = list::<zmnext_speed::Entity, _>(&state, &scope, &params, matching).await?;
    Ok(Json(page.into()))
}

/// List when enrolled people were in view, newest first. Faces that match
/// nobody are never kept.
#[utoipa::path(
    get,
    path = "/api/v3/faces",
    operation_id = "listFaces",
    tag = "Analysis Results",
    params(ResultQueryParams, FaceQueryParams),
    responses(
        (status = 200, description = "Sightings, newest first", body = PaginatedFacesResponse),
        (status = 400, description = "Bad request", body = AppResponseError),
        (status = 401, description = "Unauthorized", body = AppResponseError),
    ),
    security(("jwt" = []))
)]
#[instrument(level = "debug", skip_all)]
pub async fn list_faces(
    State(state): State<AppState>,
    scope: MonitorScope,
    Query(params): Query<ResultQueryParams>,
    Query(query): Query<FaceQueryParams>,
) -> AppResult<Json<PaginatedFacesResponse>> {
    query.validate().map_err(AppError::InvalidInputError)?;
    let mut matching = Condition::all();
    if let Some(name) = &query.name {
        matching = matching.add(zmnext_face::Column::Name.eq(name.trim()));
    }
    let page = list::<zmnext_face::Entity, _>(&state, &scope, &params, matching).await?;
    Ok(Json(page.into()))
}

/// List what vision models wrote, newest first: descriptions of a picture, and
/// reviews of what a person or vehicle did, with their rating.
#[utoipa::path(
    get,
    path = "/api/v3/reviews",
    operation_id = "listReviews",
    tag = "Analysis Results",
    params(ResultQueryParams, ReviewQueryParams),
    responses(
        (status = 200, description = "Descriptions and reviews, newest first", body = PaginatedReviewsResponse),
        (status = 400, description = "Bad request", body = AppResponseError),
        (status = 401, description = "Unauthorized", body = AppResponseError),
    ),
    security(("jwt" = []))
)]
#[instrument(level = "debug", skip_all)]
pub async fn list_reviews(
    State(state): State<AppState>,
    scope: MonitorScope,
    Query(params): Query<ResultQueryParams>,
    Query(query): Query<ReviewQueryParams>,
) -> AppResult<Json<PaginatedReviewsResponse>> {
    query.validate().map_err(AppError::InvalidInputError)?;
    use zmnext_review::Column;
    let mut matching = Condition::all();
    if let Some(ratings) = query.rating.as_deref().and_then(|r| parse_ratings(r).ok()) {
        matching = matching.add(Column::Rating.is_in(ratings));
    }
    if let Some(kind) = query.kind {
        matching = matching.add(Column::Kind.eq(kind.as_str()));
    }
    let page = list::<zmnext_review::Entity, _>(&state, &scope, &params, matching).await?;
    Ok(Json(page.into()))
}

/// Everything zm-next found in one event: plates, speeds, faces and reviews,
/// each in the order it happened.
#[utoipa::path(
    get,
    path = "/api/v3/events/{id}/results",
    operation_id = "getEventResults",
    tag = "Analysis Results",
    params(("id" = u64, Path, description = "Event id")),
    responses(
        (status = 200, description = "What was found; empty lists when nothing was", body = EventResultsResponse),
        (status = 401, description = "Unauthorized", body = AppResponseError),
        (status = 404, description = "Event not found / not visible", body = AppResponseError),
    ),
    security(("jwt" = []))
)]
#[instrument(level = "debug", skip(state, scope))]
pub async fn get_event_results(
    State(state): State<AppState>,
    scope: MonitorScope,
    Path(id): Path<u64>,
) -> AppResult<Json<EventResultsResponse>> {
    let event = get_event_entity(&state, id, &scope).await?;
    async fn found<E: ResultTable, R: From<E::Model>>(
        state: &AppState,
        id: u64,
    ) -> AppResult<Vec<R>> {
        let rows = repo::find_by_event::<E>(state.db(), id, EVENT_LIMIT).await?;
        Ok(rows.into_iter().map(R::from).collect())
    }
    Ok(Json(EventResultsResponse {
        event_id: id,
        monitor_id: event.monitor_id,
        plates: found::<zmnext_plate::Entity, _>(&state, id).await?,
        speeds: found::<zmnext_speed::Entity, _>(&state, id).await?,
        faces: found::<zmnext_face::Entity, _>(&state, id).await?,
        reviews: found::<zmnext_review::Entity, _>(&state, id).await?,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn a_list_covers_only_the_monitors_the_caller_may_view() {
        assert_eq!(visible_monitors(&MonitorScope::All, None), None);
        assert_eq!(visible_monitors(&MonitorScope::ViewOnly, None), None);
        assert_eq!(visible_monitors(&MonitorScope::All, Some(4)), Some(vec![4]));
        let scope = MonitorScope::Restricted(HashMap::from([(1, Level::View), (2, Level::None)]));
        assert_eq!(visible_monitors(&scope, None), Some(vec![1]));
        assert_eq!(visible_monitors(&scope, Some(1)), Some(vec![1]));
        assert_eq!(visible_monitors(&scope, Some(2)), Some(vec![]));
        assert_eq!(visible_monitors(&scope, Some(3)), Some(vec![]));
    }
}
