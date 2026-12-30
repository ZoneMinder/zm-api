//! Query parameters for what zm-next's analysis stages found: plates, speeds,
//! faces and reviews.

use garde::Validate;
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

use crate::dto::wrappers::DateTimeWrapper;
use crate::dto::PaginationParams;
use crate::service::zmnext::results::{normalise_plate, RATINGS};

/// The parameters every list takes. Each list has its own beside these.
#[derive(Debug, Default, Deserialize, Validate, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ResultQueryParams {
    /// Page number, from 1.
    #[garde(range(min = 1))]
    #[param(minimum = 1, example = 1)]
    pub page: Option<u64>,

    /// Items per page (default 25, at most 1000).
    #[garde(range(min = 1, max = 1000))]
    #[param(minimum = 1, maximum = 1000, example = 25)]
    pub page_size: Option<u64>,

    /// Only this monitor's.
    #[garde(skip)]
    pub monitor_id: Option<u32>,

    /// Only this event's.
    #[garde(skip)]
    pub event_id: Option<u64>,

    /// From this time on, RFC 3339.
    #[garde(skip)]
    #[param(value_type = Option<String>, format = DateTime, example = "2026-12-30T00:00:00Z")]
    pub start_time: Option<DateTimeWrapper>,

    /// Up to and including this time, RFC 3339.
    #[garde(skip)]
    #[param(value_type = Option<String>, format = DateTime, example = "2026-12-30T23:59:59Z")]
    pub end_time: Option<DateTimeWrapper>,
}

impl ResultQueryParams {
    pub fn pagination(&self) -> PaginationParams {
        PaginationParams {
            page: self.page,
            page_size: self.page_size,
        }
    }
}

/// How `plate` is compared.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PlateMatch {
    /// The whole plate.
    #[default]
    Exact,
    /// Any part of the plate.
    Partial,
    /// The whole plate, with at most one character that is another one.
    Similar,
}

/// How sure the reader is of a plate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PlateResult {
    Confident,
    /// It has a plate that may be wrong.
    Doubtful,
    /// It has no plate.
    Unreadable,
}

impl PlateResult {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Confident => "confident",
            Self::Doubtful => "doubtful",
            Self::Unreadable => "unreadable",
        }
    }
}

fn valid_plate(value: &Option<String>, _: &()) -> garde::Result {
    let Some(plate) = value else { return Ok(()) };
    match normalise_plate(plate).len() {
        1..=16 => Ok(()),
        _ => Err(garde::Error::new("must have 1 to 16 letters or digits")),
    }
}

/// `GET /api/v3/plates`, beside [`ResultQueryParams`].
#[derive(Debug, Default, Deserialize, Validate, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct PlateQueryParams {
    /// The plate to look for. Case, spaces and dashes don't matter.
    #[garde(custom(valid_plate))]
    #[param(example = "1AB2CD")]
    pub plate: Option<String>,

    /// How to compare `plate` (default `exact`).
    #[garde(skip)]
    #[serde(rename = "match")]
    #[param(inline)]
    pub plate_match: Option<PlateMatch>,

    /// Only passes with this result.
    #[garde(skip)]
    #[param(inline)]
    pub result: Option<PlateResult>,

    /// Only plates that are on the reader's watch list, or only those that
    /// aren't.
    #[garde(skip)]
    pub watchlisted: Option<bool>,
}

/// `GET /api/v3/speeds`, beside [`ResultQueryParams`].
#[derive(Debug, Default, Deserialize, Validate, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct SpeedQueryParams {
    /// Only vehicles measured at this speed or more, in km/h.
    #[garde(skip)]
    #[param(example = 60.0)]
    pub min_kmh: Option<f64>,

    /// `true`: only vehicles over the limit by more than the margin. `false`:
    /// only those that aren't. Both leave out vehicles measured with no limit
    /// set.
    #[garde(skip)]
    pub over_limit: Option<bool>,
}

/// `GET /api/v3/faces`, beside [`ResultQueryParams`].
#[derive(Debug, Default, Deserialize, Validate, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct FaceQueryParams {
    /// Only this person, by the whole name they are enrolled under.
    #[garde(length(min = 1, max = 128))]
    #[param(example = "Ada")]
    pub name: Option<String>,
}

/// Who wrote a review.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReviewKind {
    /// `describe_vlm`: what the picture shows.
    Description,
    /// `llm_event_review`: what one person or vehicle did.
    Review,
}

impl ReviewKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Description => "description",
            Self::Review => "review",
        }
    }
}

/// The ratings in a comma-separated list.
pub fn parse_ratings(raw: &str) -> Result<Vec<&'static str>, garde::Error> {
    raw.split(',')
        .map(|given| {
            RATINGS
                .into_iter()
                .find(|r| *r == given.trim())
                .ok_or_else(|| {
                    garde::Error::new("must be normal, unusual or urgent, or several with commas")
                })
        })
        .collect()
}

fn valid_ratings(value: &Option<String>, _: &()) -> garde::Result {
    value
        .as_deref()
        .map_or(Ok(()), |raw| parse_ratings(raw).map(|_| ()))
}

/// `GET /api/v3/reviews`, beside [`ResultQueryParams`].
#[derive(Debug, Default, Deserialize, Validate, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ReviewQueryParams {
    /// Only these ratings: `normal`, `unusual`, `urgent`, or several with
    /// commas.
    #[garde(custom(valid_ratings))]
    #[param(example = "unusual,urgent")]
    pub rating: Option<String>,

    /// Only descriptions, or only reviews.
    #[garde(skip)]
    #[param(inline)]
    pub kind: Option<ReviewKind>,
}
