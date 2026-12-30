//! Response DTOs for the natural-language / semantic event search endpoints.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::error::{AppError, AppResponseError};
use crate::service::search::store::Hit;
use crate::service::search::understand::Understood;
use crate::service::search::ApproximateCount;

/// One retrieved event in a search response — the verifiable ground truth.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SearchCitation {
    pub event_id: u64,
    pub monitor_id: u32,
    /// Event time, epoch seconds.
    pub ts: i64,
    /// Relevance score (reranker score when reranking is on, else the RRF score;
    /// higher is better).
    pub score: f32,
    /// Snippet of the indexed description text.
    pub snippet: String,
    /// API path to the full event.
    pub url: String,
}

impl From<Hit> for SearchCitation {
    fn from(h: Hit) -> Self {
        let url = crate::configure::server::public_path(&format!("/api/v3/events/{}", h.event_id));
        Self {
            event_id: h.event_id,
            monitor_id: h.monitor_id,
            ts: h.ts,
            score: h.score,
            snippet: h.snippet,
            url,
        }
    }
}

/// Response for `GET /api/v3/search`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SearchResponse {
    /// Grounded NL answer when the router LLM is reachable; else `null` and the
    /// client renders the citations directly.
    pub answer: Option<String>,
    /// For "how many …" queries, how many events match everything the query
    /// asks. It counts events, not the objects in them. `null` for other
    /// queries, and when `approximate_count` is there instead.
    pub count: Option<u64>,
    /// The retrieved events.
    pub citations: Vec<SearchCitation>,
    /// Resolved vector backend (diagnostic): `mariadb`.
    pub backend: String,
    /// The words of the query that were read as a time or an object. The
    /// results and the counts all follow it. Absent when there were none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub understood: Option<SearchUnderstood>,
    /// The count when some of the question is left out of it. Don't show it as
    /// the exact answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approximate_count: Option<SearchApproximateCount>,
}

/// The filter the words of a query were read as.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SearchUnderstood {
    /// The words, to show the user.
    #[schema(example = "cars, yesterday")]
    pub text: String,
    /// The first second of the time range, epoch seconds. It is worked out in
    /// the server's timezone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<i64>,
    /// The last second of the time range, epoch seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<i64>,
    /// The object classes looked for.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schema(example = json!(["car"]))]
    pub classes: Vec<String>,
}

impl From<Understood> for SearchUnderstood {
    fn from(u: Understood) -> Self {
        let mut classes: Vec<String> = Vec::new();
        for class in u.objects.into_iter().flatten() {
            if !classes.contains(&class) {
                classes.push(class);
            }
        }
        Self {
            text: u.summary,
            from: u.from,
            to: u.to,
            classes,
        }
    }
}

/// A count that doesn't answer the question as asked.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SearchApproximateCount {
    /// How many events match `understood` and the filters of the request.
    pub count: u64,
    /// The words of the query it leaves out.
    #[schema(example = json!(["red"]))]
    pub ignored: Vec<String>,
    /// Whether some events that it would cover are not in the index: they are not
    /// indexed yet, or were left out.
    pub indexing: bool,
}

impl From<ApproximateCount> for SearchApproximateCount {
    fn from(a: ApproximateCount) -> Self {
        Self {
            count: a.count,
            ignored: a.ignored,
            indexing: a.indexing,
        }
    }
}

/// The 503 of the search endpoints: the usual error, and why search is off.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SearchOffResponse {
    #[serde(flatten)]
    pub error: AppResponseError,
    /// Why event search is off, in plain words.
    pub reason: String,
}

impl SearchOffResponse {
    pub fn new(reason: &str) -> Self {
        let (_, error) = AppError::ServiceUnavailableError(reason.into()).response();
        Self {
            error,
            reason: reason.into(),
        }
    }
}

/// Response for `GET /api/v3/search/status`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SearchStatusResponse {
    /// Whether event search can be used.
    pub enabled: bool,
    /// Resolved vector backend: `mariadb` | `none`.
    pub backend: String,
    /// Why it is off. Absent when it is on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Response for `GET /api/v3/events/{id}/similar`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SimilarResponse {
    /// Events nearest the source event's embedding.
    pub citations: Vec<SearchCitation>,
    /// Resolved vector backend (diagnostic).
    pub backend: String,
}
