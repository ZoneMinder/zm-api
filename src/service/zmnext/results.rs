//! Keeps what zm-next's analysis stages find: number plates (`lpr`), vehicle
//! speeds (`vehicle_speed`), enrolled people (`recognize_face`), and the
//! descriptions and reviews of vision models (`describe_vlm`,
//! `llm_event_review`).
//!
//! [`EventIngestor`](super::EventIngestor) says which event a result belongs to
//! and [`Place`] writes it. [`spawn_sweep`] removes results whose event is
//! gone, and those older than `[zmnext.results]` keeps them.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use jiff::{SignedDuration, Timestamp};
use sea_orm::{ActiveModelTrait, DatabaseConnection, DbErr, Set};
use tracing::{info, warn};

use super::detail::{PlatePassDetail, VehicleSpeedDetail};
use crate::configure::zmnext::ResultsConfig;
use crate::entity::{zmnext_face, zmnext_plate, zmnext_review, zmnext_speed};
use crate::repo::zmnext_results::{self as repo, utc_column};

/// A person out of view for longer than this comes back as another sighting.
const SIGHTING_GAP: SignedDuration = SignedDuration::from_secs(60);

/// How long after a doubtful plate the certain one that replaces it may come.
const REPLACES_WITHIN: SignedDuration = SignedDuration::from_hours(1);

/// How often old results are removed.
const SWEEP_EVERY: Duration = Duration::from_secs(3600);

/// The characters of an event's descriptions and reviews that go in its search
/// entry. An embedding model reads about 500 tokens.
const SEARCH_TEXT: usize = 2000;

/// The ratings a review can have, mildest first.
pub const RATINGS: [&str; 3] = ["normal", "unusual", "urgent"];

/// The clocks of the monitors' streams. A result carries the time of a frame on
/// the stream's clock and is sent later: a plate three seconds after the car
/// has gone, a review whenever the model is done. Events sent with their frame
/// tell what that clock says in real time.
#[derive(Debug, Default)]
pub struct StreamClocks(HashMap<(u32, u32), i64>);

impl StreamClocks {
    /// Whether an event of this kind leaves the worker right after its frame.
    pub fn is_prompt(kind: &str) -> bool {
        matches!(
            kind,
            "detection" | "motion" | "zone_motion" | "tracked_detection" | "face" | "lpr"
        )
    }

    pub fn follow(&mut self, monitor_id: u32, stream_id: u32, pts_usec: i64, sent: Timestamp) {
        let offset = sent.as_microsecond().saturating_sub(pts_usec);
        self.0.insert((monitor_id, stream_id), offset);
    }

    /// When the frame at `pts_usec` was, for an event sent at `sent`. `None`
    /// when the clock isn't known, or has started again since.
    pub fn time_of(
        &self,
        monitor_id: u32,
        stream_id: u32,
        pts_usec: i64,
        sent: Timestamp,
    ) -> Option<Timestamp> {
        let offset = self.0.get(&(monitor_id, stream_id))?;
        let at = Timestamp::from_microsecond(pts_usec.checked_add(*offset)?).ok()?;
        let age = sent.duration_since(at);
        let plausible = SignedDuration::from_secs(-2)..=SignedDuration::from_hours(1);
        plausible.contains(&age).then(|| at.min(sent))
    }
}

/// Where and when a result belongs.
#[derive(Debug, Clone)]
pub struct Place {
    pub monitor_id: u32,
    pub stream_id: u32,
    pub event_id: Option<u64>,
    pub at: Timestamp,
}

/// A description or a review.
#[derive(Debug, Clone, Default)]
pub struct Review {
    pub kind: &'static str,
    pub summary: String,
    pub rating: Option<&'static str>,
    pub track_id: Option<i64>,
    pub label: String,
    pub mode: String,
    pub model: String,
    pub provider: String,
}

impl Place {
    pub async fn save_plate(
        &self,
        db: &DatabaseConnection,
        pass: PlatePassDetail,
        first_seen: Timestamp,
    ) -> Result<(), DbErr> {
        if let Some(visit) = pass.replaces_visit {
            let since = self.at - REPLACES_WITHIN;
            repo::delete_doubtful_visit(db, self.monitor_id, self.stream_id, visit, since).await?;
        }
        zmnext_plate::ActiveModel {
            event_id: Set(self.event_id),
            monitor_id: Set(self.monitor_id),
            stream_id: Set(self.stream_id),
            track_id: Set(pass.track_id),
            occurred_at: Set(utc_column(self.at)),
            first_seen_at: Set(utc_column(first_seen.min(self.at))),
            visit: Set(pass.visit),
            plate: Set(pass
                .plate
                .map(|p| cut(&normalise_plate(&p), 16))
                .filter(|p| !p.is_empty())),
            result: Set(cut(&pass.result, 16)),
            confidence: Set(pass.confidence),
            views: Set(pass.views),
            plate_px: Set(pass.plate_px),
            direction: Set(cut(&pass.direction, 16)),
            label: Set(cut(&pass.label, 64)),
            watchlisted: Set(pass.watchlisted),
            ..Default::default()
        }
        .insert(db)
        .await?;
        Ok(())
    }

    pub async fn save_speed(
        &self,
        db: &DatabaseConnection,
        speed: VehicleSpeedDetail,
    ) -> Result<(), DbErr> {
        zmnext_speed::ActiveModel {
            event_id: Set(self.event_id),
            monitor_id: Set(self.monitor_id),
            stream_id: Set(self.stream_id),
            track_id: Set(speed.track_id),
            occurred_at: Set(utc_column(self.at)),
            kmh: Set(speed.kmh),
            margin_kmh: Set(speed.margin_kmh),
            direction: Set(cut(&speed.direction, 16)),
            label: Set(cut(&speed.label, 64)),
            length_m: Set(speed.length_m),
            distance_m: Set(speed.distance_m),
            frames: Set(speed.frames),
            limit_kmh: Set(speed.limit_kmh),
            over_limit: Set(speed.over_limit),
            ..Default::default()
        }
        .insert(db)
        .await?;
        Ok(())
    }

    /// An enrolled person was in one frame. The frames of one sighting are one
    /// row.
    pub async fn saw_person(
        &self,
        db: &DatabaseConnection,
        name: &str,
        similarity: f64,
    ) -> Result<(), DbErr> {
        let name = cut(name, 128);
        // The worker's floats have noise after the seventh digit.
        let similarity = (similarity * 1000.0).round() / 1000.0;
        let (monitor, event, at) = (self.monitor_id, self.event_id, self.at);
        if repo::extend_sighting(db, monitor, event, &name, similarity, at, SIGHTING_GAP).await? {
            return Ok(());
        }
        zmnext_face::ActiveModel {
            event_id: Set(event),
            monitor_id: Set(monitor),
            stream_id: Set(self.stream_id),
            track_id: Set(None),
            occurred_at: Set(utc_column(at)),
            first_seen_at: Set(utc_column(at)),
            name: Set(name),
            similarity: Set(similarity),
            frames: Set(1),
            ..Default::default()
        }
        .insert(db)
        .await?;
        Ok(())
    }

    pub async fn save_review(&self, db: &DatabaseConnection, review: Review) -> Result<(), DbErr> {
        zmnext_review::ActiveModel {
            event_id: Set(self.event_id),
            monitor_id: Set(self.monitor_id),
            stream_id: Set(self.stream_id),
            track_id: Set(review.track_id),
            occurred_at: Set(utc_column(self.at)),
            kind: Set(review.kind.to_string()),
            rating: Set(review.rating.map(str::to_string)),
            summary: Set(review.summary),
            label: Set(cut(&review.label, 64)),
            mode: Set(cut(&review.mode, 16)),
            model: Set(cut(&review.model, 128)),
            provider: Set(cut(&review.provider, 64)),
            ..Default::default()
        }
        .insert(db)
        .await?;
        Ok(())
    }
}

/// The rating a review came with, if it is one of [`RATINGS`].
pub fn rating(value: &serde_json::Value) -> Option<&'static str> {
    let given = value.as_str()?.trim();
    RATINGS.into_iter().find(|r| r.eq_ignore_ascii_case(given))
}

/// A plate as zm-next writes them: capital letters and digits only.
pub fn normalise_plate(plate: &str) -> String {
    plate
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

/// The first `most` characters, for a column that holds no more.
fn cut(text: &str, most: usize) -> String {
    text.trim().chars().take(most).collect()
}

/// What an event's descriptions and reviews say, newest first, for its one
/// entry in the search index.
pub async fn search_text(db: &DatabaseConnection, event_id: u64) -> Result<String, DbErr> {
    let mut out = String::new();
    for text in repo::summaries_newest_first(db, event_id, 50).await? {
        if !out.is_empty() {
            if out.chars().count() + text.chars().count() >= SEARCH_TEXT {
                break;
            }
            out.push('\n');
        }
        out.push_str(&text);
    }
    Ok(out)
}

/// Remove the results of deleted events, and those kept for long enough by
/// `now`. Returns how many.
pub async fn sweep(
    db: &DatabaseConnection,
    config: &ResultsConfig,
    now: Timestamp,
) -> Result<u64, DbErr> {
    let before = |days: u32| {
        (days > 0)
            .then(|| now.checked_sub(SignedDuration::from_hours(24 * i64::from(days))))
            .and_then(Result::ok)
    };
    let old = before(config.retention_days);
    let mut removed = repo::prune::<zmnext_plate::Entity>(db, old, old).await?;
    removed += repo::prune::<zmnext_speed::Entity>(db, old, old).await?;
    removed += repo::prune::<zmnext_face::Entity>(db, old, old).await?;
    let old_review = before(config.review_retention_days);
    removed += repo::prune::<zmnext_review::Entity>(db, old_review, old).await?;
    Ok(removed)
}

/// [`sweep`] now and every hour. It doesn't need zm-next: results have to go
/// after it was switched off too.
pub fn spawn_sweep(db: Arc<DatabaseConnection>, config: ResultsConfig) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(SWEEP_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            match sweep(&db, &config, Timestamp::now()).await {
                Ok(0) => {}
                Ok(n) => {
                    info!("zm-next results: removed {n} that were old or had lost their event")
                }
                Err(e) => warn!("zm-next results: could not remove old ones: {e}"),
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_result_gets_the_time_of_its_frame() {
        let sent = |s: i64| Timestamp::from_second(1_700_000_000 + s).unwrap();
        let mut clocks = StreamClocks::default();
        assert_eq!(clocks.time_of(1, 0, 5_000_000, sent(5)), None, "not known");
        clocks.follow(1, 0, 5_000_000, sent(5));
        assert_eq!(clocks.time_of(1, 0, 6_000_000, sent(9)), Some(sent(6)));
        assert_eq!(clocks.time_of(1, 1, 6_000_000, sent(9)), None, "a stream");
        assert_eq!(clocks.time_of(2, 0, 6_000_000, sent(9)), None, "a monitor");
        // A worker that restarted has a new clock.
        assert_eq!(clocks.time_of(1, 0, 90_000_000, sent(9)), None);
        clocks.follow(1, 0, 90_000_000, sent(9));
        assert_eq!(clocks.time_of(1, 0, 89_000_000, sent(12)), Some(sent(8)));
    }

    #[test]
    fn only_a_known_rating_is_taken() {
        assert_eq!(rating(&json!("urgent")), Some("urgent"));
        assert_eq!(rating(&json!(" Unusual ")), Some("unusual"));
        for other in [json!("HIGH"), json!(3), json!(null), json!({})] {
            assert_eq!(rating(&other), None, "{other}");
        }
    }

    #[test]
    fn plates_are_compared_as_zm_next_writes_them() {
        assert_eq!(normalise_plate(" 1ab-2cd "), "1AB2CD");
        assert_eq!(normalise_plate("%_"), "");
    }
}
