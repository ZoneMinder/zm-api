//! What zm-next's analysis stages found: plates, speeds, faces and reviews.

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::dto::request::results::{PlateResult, ReviewKind};
use crate::dto::wrappers::DateTimeWrapper;
use crate::dto::PaginatedResponse;
use crate::entity::{zmnext_face, zmnext_plate, zmnext_review, zmnext_speed};
use crate::util::time::utc_instant;

/// A vehicle that passed a number plate reader.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PlatePassResponse {
    pub id: u64,
    /// The event it was in; `null` when none covers it.
    #[schema(example = 512)]
    pub event_id: Option<u64>,
    #[schema(example = 3)]
    pub monitor_id: u32,
    /// The vehicle's number in the worker's tracker. The same number in the
    /// same event is the same vehicle, in speeds and reviews too.
    #[schema(example = 9)]
    pub track_id: Option<i64>,
    /// When it was last seen.
    pub occurred_at: DateTimeWrapper,
    pub first_seen_at: DateTimeWrapper,
    /// Letters and digits only; `null` when unreadable.
    #[schema(example = "1AB2CD")]
    pub plate: Option<String>,
    pub result: PlateResult,
    /// 0 to 1.
    #[schema(example = 0.94)]
    pub confidence: f64,
    /// Frames the plate was read in.
    #[schema(example = 21)]
    pub views: u32,
    /// Width of the plate in the picture, in pixels. Under 50 is hard to read.
    #[schema(example = 118)]
    pub plate_px: u32,
    /// `left`, `right`, `towards`, `away` or `still`, as the camera sees it.
    #[schema(example = "towards")]
    pub direction: String,
    #[schema(example = "car")]
    pub label: String,
    /// It is on the reader's watch list.
    pub watchlisted: bool,
}

impl From<zmnext_plate::Model> for PlatePassResponse {
    fn from(m: zmnext_plate::Model) -> Self {
        Self {
            id: m.id,
            event_id: m.event_id,
            monitor_id: m.monitor_id,
            track_id: m.track_id,
            occurred_at: utc_instant(m.occurred_at).into(),
            first_seen_at: utc_instant(m.first_seen_at).into(),
            result: match m.result.as_str() {
                "confident" => PlateResult::Confident,
                "doubtful" => PlateResult::Doubtful,
                _ => PlateResult::Unreadable,
            },
            plate: m.plate,
            confidence: m.confidence,
            views: m.views,
            plate_px: m.plate_px,
            direction: m.direction,
            label: m.label,
            watchlisted: m.watchlisted,
        }
    }
}

/// A vehicle whose speed was measured.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct VehicleSpeedResponse {
    pub id: u64,
    /// The event it was in; `null` when none covers it.
    #[schema(example = 512)]
    pub event_id: Option<u64>,
    #[schema(example = 3)]
    pub monitor_id: u32,
    /// The vehicle's number in the worker's tracker. The same number in the
    /// same event is the same vehicle, in plates and reviews too.
    #[schema(example = 9)]
    pub track_id: Option<i64>,
    pub occurred_at: DateTimeWrapper,
    /// Its average speed over the measuring zone.
    #[schema(example = 47.3)]
    pub kmh: f64,
    /// The error margin: the speed is `kmh` give or take this much. Show it
    /// with the speed. It is a measurement, not legal evidence.
    #[schema(example = 1.6)]
    pub margin_kmh: f64,
    /// `forward` or `reverse` along the calibrated road.
    #[schema(example = "forward")]
    pub direction: String,
    #[schema(example = "car")]
    pub label: String,
    #[schema(example = 4.5)]
    pub length_m: f64,
    /// How far it was followed.
    #[schema(example = 18.2)]
    pub distance_m: f64,
    #[schema(example = 36)]
    pub frames: u32,
    /// The limit set for the monitor at the time, if any.
    #[schema(example = 40.0)]
    pub limit_kmh: Option<f64>,
    /// Over the limit by more than the margin. `null` with no limit set.
    #[schema(example = true)]
    pub over_limit: Option<bool>,
}

impl From<zmnext_speed::Model> for VehicleSpeedResponse {
    fn from(m: zmnext_speed::Model) -> Self {
        Self {
            id: m.id,
            event_id: m.event_id,
            monitor_id: m.monitor_id,
            track_id: m.track_id,
            occurred_at: utc_instant(m.occurred_at).into(),
            kmh: m.kmh,
            margin_kmh: m.margin_kmh,
            direction: m.direction,
            label: m.label,
            length_m: m.length_m,
            distance_m: m.distance_m,
            frames: m.frames,
            limit_kmh: m.limit_kmh,
            over_limit: m.over_limit,
        }
    }
}

/// An enrolled person who was in view. Faces that match nobody are not kept.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct FaceSightingResponse {
    pub id: u64,
    /// The event it was in; `null` when none covers it.
    #[schema(example = 512)]
    pub event_id: Option<u64>,
    #[schema(example = 3)]
    pub monitor_id: u32,
    /// When they were last seen.
    pub occurred_at: DateTimeWrapper,
    pub first_seen_at: DateTimeWrapper,
    #[schema(example = "Ada")]
    pub name: String,
    /// The best match with the enrolled face while they were in view, up to 1.
    #[schema(example = 0.81)]
    pub similarity: f64,
    /// Frames they were recognised in.
    #[schema(example = 42)]
    pub frames: u32,
}

impl From<zmnext_face::Model> for FaceSightingResponse {
    fn from(m: zmnext_face::Model) -> Self {
        Self {
            id: m.id,
            event_id: m.event_id,
            monitor_id: m.monitor_id,
            occurred_at: utc_instant(m.occurred_at).into(),
            first_seen_at: utc_instant(m.first_seen_at).into(),
            name: m.name,
            similarity: m.similarity,
            frames: m.frames,
        }
    }
}

/// How much attention a review asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReviewRating {
    Normal,
    Unusual,
    Urgent,
}

/// What a vision model wrote about a picture or about what someone did.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ReviewResponse {
    pub id: u64,
    /// The event it is about; `null` when none covers it.
    #[schema(example = 512)]
    pub event_id: Option<u64>,
    #[schema(example = 3)]
    pub monitor_id: u32,
    /// The number of the person or vehicle in the worker's tracker; `null` for
    /// a description, which is about the whole picture.
    #[schema(example = 7)]
    pub track_id: Option<i64>,
    /// When the picture was taken, or for a narrative, when it was written.
    pub occurred_at: DateTimeWrapper,
    pub kind: ReviewKind,
    /// `null` when the model gave none. It is a model's opinion: use it to sort
    /// and label, not to hide anything.
    pub rating: Option<ReviewRating>,
    /// The model's text, which can repeat words that were in the picture. Show
    /// it as plain text.
    #[schema(example = "A person walks to the front door carrying a parcel.")]
    pub summary: String,
    /// What was detected; empty when unknown.
    #[schema(example = "person")]
    pub label: String,
    /// What a review was made from: `single` or `montage` pictures, or
    /// `narrative`, which sums up the reviews before it. Empty for a
    /// description.
    #[schema(example = "montage")]
    pub mode: String,
    #[schema(example = "qwen3-vl-8b")]
    pub model: String,
    /// Empty when the worker didn't say.
    #[schema(example = "local")]
    pub provider: String,
}

impl From<zmnext_review::Model> for ReviewResponse {
    fn from(m: zmnext_review::Model) -> Self {
        Self {
            id: m.id,
            event_id: m.event_id,
            monitor_id: m.monitor_id,
            track_id: m.track_id,
            occurred_at: utc_instant(m.occurred_at).into(),
            kind: match m.kind.as_str() {
                "description" => ReviewKind::Description,
                _ => ReviewKind::Review,
            },
            rating: match m.rating.as_deref() {
                Some("normal") => Some(ReviewRating::Normal),
                Some("unusual") => Some(ReviewRating::Unusual),
                Some("urgent") => Some(ReviewRating::Urgent),
                _ => None,
            },
            summary: m.summary,
            label: m.label,
            mode: m.mode,
            model: m.model,
            provider: m.provider,
        }
    }
}

/// Everything found in one event, each list in the order it happened. A list
/// holds the first 1000; the rest are on the list endpoints with `event_id`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct EventResultsResponse {
    #[schema(example = 512)]
    pub event_id: u64,
    #[schema(example = 3)]
    pub monitor_id: u32,
    pub plates: Vec<PlatePassResponse>,
    pub speeds: Vec<VehicleSpeedResponse>,
    pub faces: Vec<FaceSightingResponse>,
    pub reviews: Vec<ReviewResponse>,
}

macro_rules! paginated {
    ($($name:ident of $item:ident),*) => {$(
        /// One page, newest first.
        #[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
        pub struct $name {
            pub items: Vec<$item>,
            pub total: u64,
            pub per_page: u64,
            pub current_page: u64,
            pub last_page: u64,
        }

        impl From<PaginatedResponse<$item>> for $name {
            fn from(r: PaginatedResponse<$item>) -> Self {
                Self {
                    items: r.items,
                    total: r.total,
                    per_page: r.per_page,
                    current_page: r.current_page,
                    last_page: r.last_page,
                }
            }
        }
    )*};
}
paginated!(
    PaginatedPlatesResponse of PlatePassResponse,
    PaginatedSpeedsResponse of VehicleSpeedResponse,
    PaginatedFacesResponse of FaceSightingResponse,
    PaginatedReviewsResponse of ReviewResponse
);
