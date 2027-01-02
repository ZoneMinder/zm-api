//! HTTP handlers for natural-language / semantic event search.
//!
//! All retrieval is bounded by the caller's [`MonitorScope`] ACL: a restricted
//! user only ever sees events from monitors they may view, and a request for a
//! monitor outside their scope yields empty results (never a leak). Search is
//! off by default; when it is off the endpoints return `503` with a `reason`.

use std::sync::Arc;

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use garde::Validate;
use tracing::instrument;

use crate::dto::request::search::{SearchQueryParams, SimilarQueryParams};
use crate::dto::response::search::{
    SearchCitation, SearchOffResponse, SearchResponse, SearchStatusResponse, SimilarResponse,
};
use crate::error::{AppError, AppResponseError};
use crate::handlers::events_playback::get_event_entity;
use crate::server::state::AppState;
use crate::service::monitor_acl::MonitorScope;
use crate::service::search::backfill::BackfillProgress;
use crate::service::search::store::{Backend, Filter, OFF_BY_SETTING};
use crate::service::search::{SearchError, SearchOutcome, SearchService};
use crate::util::authz::Level;

/// Default page size when the caller omits `k`.
const DEFAULT_K: usize = 10;

/// Why a search was not done.
#[derive(Debug)]
pub enum SearchFailure {
    /// Search is off, for this reason.
    Off(&'static str),
    Other(AppError),
}

impl From<AppError> for SearchFailure {
    fn from(e: AppError) -> Self {
        Self::Other(e)
    }
}

impl From<SearchError> for SearchFailure {
    fn from(e: SearchError) -> Self {
        // The backends' own words: addresses, and what they answered.
        tracing::warn!("event search failed: {e}");
        Self::Other(AppError::InternalServerError(
            "event search failed; the server log says why".into(),
        ))
    }
}

impl IntoResponse for SearchFailure {
    fn into_response(self) -> Response {
        match self {
            Self::Off(reason) => (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(SearchOffResponse::new(reason)),
            )
                .into_response(),
            Self::Other(e) => e.into_response(),
        }
    }
}

/// Why search is off, or `None` when it is on.
fn search_off(state: &AppState) -> Option<&'static str> {
    match state.search_service.as_ref() {
        Some(s) => s.off(),
        None => Some(OFF_BY_SETTING),
    }
}

/// The search service, or why there is none.
fn require_search(state: &AppState) -> Result<Arc<SearchService>, SearchFailure> {
    match (search_off(state), state.search_service.as_ref()) {
        (None, Some(s)) => Ok(s.clone()),
        (off, _) => Err(SearchFailure::Off(off.unwrap_or(OFF_BY_SETTING))),
    }
}

/// The monitor pre-filter after applying the caller's ACL.
enum ScopeFilter {
    /// Run the query over these monitor ids. An empty vec means "all monitors"
    /// (only reachable for unrestricted callers).
    Run(Vec<u32>),
    /// The caller may see no matching monitors — short-circuit to empty results.
    Empty,
}

/// Intersect the requested monitor filter with the caller's visible monitors.
fn resolve_monitor_ids(scope: &MonitorScope, requested: Option<u32>) -> ScopeFilter {
    match scope.visible_ids(Level::View) {
        // Unrestricted: honour the optional single-monitor filter, else all.
        None => ScopeFilter::Run(requested.into_iter().collect()),
        Some(visible) => match requested {
            // Requested a specific monitor: allow only if it's visible.
            Some(m) if visible.contains(&m) => ScopeFilter::Run(vec![m]),
            Some(_) => ScopeFilter::Empty,
            // No specific monitor: scope to the visible allowlist.
            None if visible.is_empty() => ScopeFilter::Empty,
            None => ScopeFilter::Run(visible),
        },
    }
}

/// Split a comma-separated class filter into normalised, deduped labels.
fn parse_classes(raw: Option<&str>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Some(raw) = raw {
        for part in raw.split(',') {
            let c = part.trim().to_lowercase();
            if !c.is_empty() && !out.contains(&c) {
                out.push(c);
            }
        }
    }
    out
}

/// Natural-language event search: hybrid retrieval (vector ANN + lexical FTS,
/// RRF-fused and cross-encoder reranked), an exact count for "how many …"
/// queries, and a grounded NL answer when the router LLM is reachable. Time and
/// object words in the query ("cars yesterday") become filters, unless the
/// request sets `from`, `to` or `class` itself.
#[utoipa::path(
    get,
    path = "/api/v3/search",
    operation_id = "searchEvents",
    tag = "Search",
    params(
        ("q" = String, Query, description = "Natural-language query", example = "person at the front door at night"),
        ("monitor_id" = Option<u32>, Query, description = "Restrict to one monitor (subject to ACL)", example = 1),
        ("from" = Option<i64>, Query, description = "Inclusive lower time bound, epoch seconds", example = 1700000000_i64),
        ("to" = Option<i64>, Query, description = "Inclusive upper time bound, epoch seconds", example = 1700003600_i64),
        ("class" = Option<String>, Query, description = "Comma-separated object/class pre-filter", example = "person,car"),
        ("k" = Option<usize>, Query, description = "Number of results (1-50, default 10)", example = 10),
    ),
    responses(
        (status = 200, description = "Search results", body = SearchResponse),
        (status = 400, description = "Bad request", body = AppResponseError),
        (status = 401, description = "Unauthorized", body = AppResponseError),
        (status = 503, description = "Search is off; `reason` says why", body = SearchOffResponse),
    ),
    security(("jwt" = []))
)]
#[instrument(level = "debug", skip(state, scope))]
pub async fn search_events(
    State(state): State<AppState>,
    scope: MonitorScope,
    Query(params): Query<SearchQueryParams>,
) -> Result<Json<SearchResponse>, SearchFailure> {
    params.validate().map_err(AppError::InvalidInputError)?;
    let search = require_search(&state)?;
    let k = params.k.unwrap_or(DEFAULT_K);
    let backend = search.backend().as_str().to_string();

    let mut filter = Filter {
        from: params.from,
        to: params.to,
        classes: parse_classes(params.class.as_deref()),
        ..Default::default()
    };
    let outcome = match resolve_monitor_ids(&scope, params.monitor_id) {
        ScopeFilter::Run(ids) => {
            filter.monitor_ids = ids;
            search.answer(&params.q, &filter, k).await?
        }
        ScopeFilter::Empty => SearchOutcome {
            understood: search.read(&params.q, &filter).0.understood,
            ..Default::default()
        },
    };
    Ok(Json(SearchResponse {
        answer: outcome.answer,
        count: outcome.count,
        citations: outcome
            .citations
            .into_iter()
            .map(SearchCitation::from)
            .collect(),
        backend,
        understood: outcome.understood.map(Into::into),
        approximate_count: outcome.approximate.map(Into::into),
    }))
}

/// Whether event search can be used, and if not, why. Any signed-in user may
/// ask. It asks no model and reads no event.
#[utoipa::path(
    get,
    path = "/api/v3/search/status",
    operation_id = "getSearchStatus",
    tag = "Search",
    responses(
        (status = 200, description = "Whether search is on", body = SearchStatusResponse),
        (status = 401, description = "Unauthorized", body = AppResponseError),
    ),
    security(("jwt" = []))
)]
pub async fn search_status(State(state): State<AppState>) -> Json<SearchStatusResponse> {
    let off = search_off(&state);
    let backend = match (off, state.search_service.as_ref()) {
        (None, Some(s)) => s.backend(),
        _ => Backend::None,
    };
    Json(SearchStatusResponse {
        enabled: off.is_none(),
        backend: backend.as_str().into(),
        reason: off.map(Into::into),
    })
}

/// How far the indexing of older events is. Events recorded before search was
/// on are indexed in the background, newest first.
#[utoipa::path(
    get,
    path = "/api/v3/search/index",
    operation_id = "getSearchIndexProgress",
    tag = "Search",
    responses(
        (status = 200, description = "Progress of the indexing", body = BackfillProgress),
        (status = 401, description = "Unauthorized", body = AppResponseError),
        (status = 403, description = "Needs the System view permission", body = AppResponseError),
        (status = 503, description = "Search is off; `reason` says why", body = SearchOffResponse),
    ),
    security(("jwt" = []))
)]
pub async fn search_index_progress(
    State(state): State<AppState>,
) -> Result<Json<BackfillProgress>, SearchFailure> {
    Ok(Json(require_search(&state)?.backfill()))
}

/// "More like this": events nearest the given event's stored embedding. The
/// source event is ACL-checked (a 404 hides events outside the caller's scope),
/// and results are bounded by the same scope.
#[utoipa::path(
    get,
    path = "/api/v3/events/{id}/similar",
    operation_id = "similarEvents",
    tag = "Search",
    params(
        ("id" = u64, Path, description = "Source event id"),
        ("k" = Option<usize>, Query, description = "Number of results (1-50, default 10)", example = 10),
    ),
    responses(
        (status = 200, description = "Similar events", body = SimilarResponse),
        (status = 401, description = "Unauthorized", body = AppResponseError),
        (status = 404, description = "Event not found / not visible", body = AppResponseError),
        (status = 503, description = "Search is off; `reason` says why", body = SearchOffResponse),
    ),
    security(("jwt" = []))
)]
#[instrument(level = "debug", skip(state, scope))]
pub async fn similar_events(
    State(state): State<AppState>,
    scope: MonitorScope,
    Path(id): Path<u64>,
    Query(params): Query<SimilarQueryParams>,
) -> Result<Json<SimilarResponse>, SearchFailure> {
    params.validate().map_err(AppError::InvalidInputError)?;
    let search = require_search(&state)?;
    let k = params.k.unwrap_or(DEFAULT_K);
    let backend = search.backend().as_str().to_string();

    // Row-level ACL + existence: hides events of monitors outside the scope.
    get_event_entity(&state, id, &scope).await?;

    let monitor_ids = match resolve_monitor_ids(&scope, None) {
        ScopeFilter::Run(ids) => ids,
        ScopeFilter::Empty => {
            return Ok(Json(SimilarResponse {
                citations: Vec::new(),
                backend,
            }));
        }
    };
    let filter = Filter {
        monitor_ids,
        ..Default::default()
    };
    let hits = search.similar(id, &filter, k).await?;
    let citations = hits.into_iter().map(SearchCitation::from).collect();
    Ok(Json(SimilarResponse { citations, backend }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::authz::Level;
    use std::collections::HashMap;

    fn restricted(ids: &[(u32, Level)]) -> MonitorScope {
        MonitorScope::Restricted(ids.iter().copied().collect::<HashMap<_, _>>())
    }

    #[test]
    fn parse_classes_normalises_and_dedups() {
        assert_eq!(
            parse_classes(Some("Person, car ,person,")),
            vec!["person".to_string(), "car".to_string()]
        );
        assert!(parse_classes(None).is_empty());
        assert!(parse_classes(Some("  , ,")).is_empty());
    }

    #[test]
    fn unrestricted_scope_passes_request_through() {
        // No filter requested -> all monitors (empty vec = no monitor filter).
        match resolve_monitor_ids(&MonitorScope::All, None) {
            ScopeFilter::Run(ids) => assert!(ids.is_empty()),
            ScopeFilter::Empty => panic!("unrestricted should run"),
        }
        // Specific monitor requested -> that monitor only.
        match resolve_monitor_ids(&MonitorScope::All, Some(7)) {
            ScopeFilter::Run(ids) => assert_eq!(ids, vec![7]),
            ScopeFilter::Empty => panic!("unrestricted should run"),
        }
    }

    #[test]
    fn restricted_scope_enforces_allowlist() {
        let scope = restricted(&[(1, Level::View), (2, Level::View)]);
        // No specific monitor -> scoped to the visible allowlist.
        match resolve_monitor_ids(&scope, None) {
            ScopeFilter::Run(mut ids) => {
                ids.sort();
                assert_eq!(ids, vec![1, 2]);
            }
            ScopeFilter::Empty => panic!("should run over visible ids"),
        }
        // Visible monitor requested -> allowed.
        assert!(matches!(
            resolve_monitor_ids(&scope, Some(1)),
            ScopeFilter::Run(ids) if ids == vec![1]
        ));
        // Non-visible monitor requested -> empty (no leak).
        assert!(matches!(
            resolve_monitor_ids(&scope, Some(99)),
            ScopeFilter::Empty
        ));
    }

    #[test]
    fn restricted_with_no_visible_monitors_is_empty() {
        let scope = restricted(&[]);
        assert!(matches!(
            resolve_monitor_ids(&scope, None),
            ScopeFilter::Empty
        ));
    }

    #[tokio::test]
    async fn off_says_why_beside_the_usual_error() {
        let res = SearchFailure::Off("no vectors here").into_response();
        assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = axum::body::to_bytes(res.into_body(), 4096).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["reason"], "no vectors here");
        assert_eq!(body["kind"], "SERVICE_UNAVAILABLE_ERROR");
        assert!(body["error_message"]
            .as_str()
            .unwrap()
            .contains("no vectors here"));
    }

    /// The backend's text carries its address, and more.
    #[test]
    fn a_backend_error_is_not_passed_on() {
        let err = SearchFailure::from(SearchError::Store(
            "http://user:pw@10.0.0.9:6333 refused".into(),
        ));
        let text = format!("{err:?}");
        assert!(!text.contains("10.0.0.9"), "{text}");
    }
}
