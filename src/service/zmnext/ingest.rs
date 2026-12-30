//! Ingest of zm-next analysis EVENTs into ZoneMinder's `Events`/`Frames` rows.
//!
//! zm-next never touches the database — zm-api is the only writer. The source
//! router decodes monitor EVENTs off the stream socket and forwards them here
//! as [`MonitorEventEnvelope`]s; this task maps them onto the same Events model
//! the legacy `zmc`/`zma` daemons produce, so zm-next activity shows up on the
//! existing REST surface unchanged.
//!
//! ## Correlation model & id-assignment handshake
//!
//! A recording segment is the unit of correlation, anchored by an event id that
//! zm-api owns end to end:
//!
//! 1. `recording_opening` (store_event began a segment) → zm-api allocates (or
//!    adopts) the `Events` row, computes the Medium-scheme clip location from
//!    `Storage.Path` + the start date + the row id, and replies with a
//!    `0x11 Command` `assign_recording` carrying `event_id`, `dir` and
//!    `video_name`. store_event writes the clip exactly there, so ZoneMinder's
//!    own path derivation resolves it with no schema change.
//! 2. `detection` / `description` decorate the open row (alarm `Frames`, score
//!    aggregates, notes). They also open a row on their own if they arrive
//!    first, which `recording_opening` then adopts.
//! 3. `recording_saved` finalizes the row — preferring the `event_id` echoed
//!    back in its payload — with duration and end time, then closes the session.
//!
//! At most one event is open per monitor at a time, matching ZoneMinder's
//! per-monitor event model. A monitor whose `Recording` is `None` gets no
//! events at all, as in ZoneMinder; its detections still reach live viewers.
//!
//! What the analysis stages found (plates, speeds, faces, reviews) opens no
//! event. It arrives after the fact, so it goes to the event its frame falls
//! in, which may have ended (see [`super::results`]).
//!
//! An event normally ends with its recording. Two cases have no such end: a
//! detection that no recording follows closes once it goes quiet
//! (`idle_finalize_seconds`), and a recording whose worker died closes when
//! the monitor's next one starts.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::util::{time, utc_to_datetime, utc_to_naive_local, utc_to_timestamp};
use jiff::civil::DateTime as Civil;
use jiff::{SignedDuration, Timestamp};
use rust_decimal::Decimal;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, QueryOrder, Set,
};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use super::detail::{
    AnalysisHead, DescriptionDetail, DetectionDetail, FaceDetail, PlatePassDetail,
    RecordingOpeningDetail, RecordingSavedDetail, ReviewDetail, TubeManifest, VehicleSpeedDetail,
};
use super::results::{self, Place, Review, StreamClocks};
use crate::configure::synopsis::SynopsisConfig;
use crate::configure::zmnext::IngestConfig;
use crate::entity::sea_orm_active_enums::{FrameType, Recording, Scheme, SynopsisStatus};
use crate::entity::{event_synopsis, events, frames, monitors, states, storage};
use crate::error::AppResult;
use crate::repo;
use crate::service::search::SearchService;
use crate::streaming::source::{protocol, MonitorEvent, MonitorEventEnvelope};

/// In-memory aggregate for the event currently open on a monitor.
#[derive(Debug, Clone, PartialEq)]
struct OpenEvent {
    event_id: u64,
    monitor_id: u32,
    start: Timestamp,
    /// When something last happened in it, by the worker's clock.
    last: Timestamp,
    /// The same by ours, to tell that it has gone quiet.
    touched: Instant,
    /// The recording that belongs to it, by its clip token. Until there is
    /// one, only detections hold the event open.
    recording: Option<String>,
    /// Where that recording is being written.
    clip: Option<PathBuf>,
    frames: u32,
    alarm_frames: u32,
    tot_score: u64,
    max_score: u16,
    /// Distinct object/class labels seen across this event's detections, used as
    /// the class pre-filter metadata when the description is embedded at ingest.
    labels: BTreeSet<String>,
}

impl OpenEvent {
    fn new(event_id: u64, monitor_id: u32, start: Timestamp) -> Self {
        Self {
            event_id,
            monitor_id,
            start,
            last: start,
            touched: Instant::now(),
            recording: None,
            clip: None,
            frames: 0,
            alarm_frames: 0,
            tot_score: 0,
            max_score: 0,
            labels: BTreeSet::new(),
        }
    }

    fn touch(&mut self, when: Timestamp) {
        self.last = self.last.max(when);
        self.touched = Instant::now();
    }

    /// The end of a recording that was cut short, known by `now` at the latest:
    /// when its file was last written, if that can be read.
    fn recorded_until(&self, now: Timestamp) -> Timestamp {
        self.clip
            .as_ref()
            .and_then(|path| std::fs::metadata(path).ok()?.modified().ok())
            .and_then(|t| Timestamp::try_from(t).ok())
            .map_or(now, |written| {
                written.clamp(self.start, now.max(self.start))
            })
    }

    /// Fold one detection's score into the running aggregate and return the
    /// new frame number (1-based).
    fn record_detection(&mut self, score: u16) -> u32 {
        self.frames += 1;
        self.alarm_frames += 1;
        self.tot_score += score as u64;
        self.max_score = self.max_score.max(score);
        self.frames
    }

    fn avg_score(&self) -> u16 {
        if self.frames == 0 {
            0
        } else {
            (self.tot_score / self.frames as u64) as u16
        }
    }
}

/// Cached monitor attributes needed to open and locate an Events row, so the
/// common path does not re-query the Monitors/Storage tables per event.
#[derive(Debug, Clone)]
struct MonitorDims {
    width: u16,
    height: u16,
    storage_id: Option<u16>,
    /// Filesystem root of the resolved storage (for building the clip path).
    storage_path: Option<String>,
    /// `Recording` is not `None`: activity on this monitor makes events.
    records: bool,
    read_at: Instant,
}

/// How long a monitor's row is trusted before it is read again, so an edit to
/// its recording setting or storage applies without a restart.
const MONITOR_CACHE: Duration = Duration::from_secs(10);

/// How long after its event ended a result may still belong to it, when the
/// time of its frame is known.
const FRAME_SLACK: SignedDuration = SignedDuration::from_secs(2);

/// The same when only the time it was sent is known. zm-next waits three
/// seconds to be sure that a vehicle has gone.
const SENT_SLACK: SignedDuration = SignedDuration::from_secs(15);

/// The same for a review, which waits for a model.
const REVIEW_SLACK: SignedDuration = SignedDuration::from_mins(10);

/// Consumes [`MonitorEventEnvelope`]s and writes Events/Frames rows (and, for
/// `review_assets`, `event_synopsis` rows).
pub struct EventIngestor {
    db: Arc<DatabaseConnection>,
    config: IngestConfig,
    /// Synopsis config — used for the `review_assets` retention window.
    synopsis: SynopsisConfig,
    /// Optional NL/semantic search service to index events with. `None` (or a
    /// disabled service) makes indexing a no-op.
    search: Option<Arc<SearchService>>,
    open: HashMap<u32, OpenEvent>,
    clocks: StreamClocks,
    dims: HashMap<u32, MonitorDims>,
    /// Cached active monitoring-state id. `Events.StateId` is NOT NULL with no
    /// DB default, so every Events row must carry one.
    active_state_id: Option<u32>,
    /// Where live boxes go, for clients drawing them over the video.
    detections: Option<Arc<crate::service::detection_stream::DetectionHub>>,
}

impl EventIngestor {
    pub fn new(
        db: Arc<DatabaseConnection>,
        config: IngestConfig,
        synopsis: SynopsisConfig,
        search: Option<Arc<SearchService>>,
    ) -> Self {
        Self {
            db,
            config,
            synopsis,
            search,
            open: HashMap::new(),
            clocks: StreamClocks::default(),
            dims: HashMap::new(),
            active_state_id: None,
            detections: None,
        }
    }

    /// Also publish each detection's boxes to `hub`.
    pub fn with_detection_hub(
        mut self,
        hub: Arc<crate::service::detection_stream::DetectionHub>,
    ) -> Self {
        self.detections = Some(hub);
        self
    }

    /// Resolve and cache the active monitoring-state id used for `Events.StateId`
    /// (NOT NULL, no DB default). Prefers the `States` row flagged active, else
    /// the lowest-id state, else `1` (ZoneMinder's implicit default state).
    async fn active_state_id(&mut self) -> AppResult<u32> {
        if let Some(id) = self.active_state_id {
            return Ok(id);
        }
        let id = match states::Entity::find()
            .filter(states::Column::IsActive.eq(1))
            .one(&*self.db)
            .await?
        {
            Some(s) => s.id,
            None => states::Entity::find()
                .order_by_asc(states::Column::Id)
                .one(&*self.db)
                .await?
                .map(|s| s.id)
                .unwrap_or(1),
        };
        self.active_state_id = Some(id);
        Ok(id)
    }

    /// Drain the channel until all senders drop. Per-event DB failures are
    /// logged and skipped; the task itself only ends when the router is gone.
    pub async fn run(mut self, mut rx: mpsc::Receiver<MonitorEventEnvelope>) {
        info!("zm-next event ingest task started");
        let idle = match self.config.idle_finalize_seconds {
            0 => None,
            secs => Some(Duration::from_secs(secs)),
        };
        let mut ticker = tokio::time::interval(
            idle.map_or(Duration::from_secs(3600), |d| d / 2)
                .max(Duration::from_millis(500)),
        );
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                env = rx.recv() => {
                    let Some(env) = env else { break };
                    if let Err(e) = self.handle(&env).await {
                        warn!(
                            "zm-next ingest: monitor {} event {:#06x} failed: {}",
                            env.monitor_id, env.event.code, e
                        );
                    }
                }
                _ = ticker.tick() => {
                    if let Some(idle) = idle {
                        self.close_quiet_events(idle).await;
                    }
                }
            }
        }
        info!("zm-next event ingest task stopped (router dropped)");
    }

    /// End the events only detections held open, once none has come for `idle`.
    /// One with a recording ends with the recording instead.
    async fn close_quiet_events(&mut self, idle: Duration) {
        let quiet: Vec<OpenEvent> = self
            .open
            .values()
            .filter(|o| o.recording.is_none() && o.touched.elapsed() >= idle)
            .cloned()
            .collect();
        for open in quiet {
            if let Err(e) = self.close_event(&open, open.last).await {
                // Still in `open`, so the next tick tries again.
                warn!(
                    "zm-next ingest: monitor {} could not close event {}: {e}",
                    open.monitor_id, open.event_id
                );
                continue;
            }
            debug!(
                "zm-next ingest: monitor {} event {} had no recording and went quiet; closed",
                open.monitor_id, open.event_id
            );
            self.open.remove(&open.monitor_id);
        }
    }

    /// End an event that gets no `recording_saved` to end it.
    async fn close_event(&self, open: &OpenEvent, end: Timestamp) -> AppResult<()> {
        let seconds = end.duration_since(open.start).as_millis() as f64 / 1000.0;
        events::ActiveModel {
            id: Set(open.event_id),
            end_date_time: Set(Some(utc_to_datetime(end))),
            length: Set(decimal_seconds(seconds)),
            ..Default::default()
        }
        .update(&*self.db)
        .await?;
        if let Some(clip) = &open.clip {
            self.record_disk_space(open.event_id, clip).await;
        }
        self.index_labels(open).await;
        Ok(())
    }

    /// Record the room an event's files take, now that its clip is finished.
    async fn record_disk_space(&self, event_id: u64, clip: &Path) {
        let Some(bytes) = event_bytes(event_id, clip) else {
            return;
        };
        if let Err(e) = repo::events::set_disk_space(&self.db, event_id, bytes).await {
            warn!("zm-next ingest: event {event_id}'s disk space isn't recorded: {e}");
        }
    }

    /// Whether activity on this monitor belongs in an event: one is open, or
    /// the monitor records.
    async fn makes_events(&mut self, monitor_id: u32) -> AppResult<bool> {
        Ok(self.open.contains_key(&monitor_id) || self.monitor_dims(monitor_id).await?.records)
    }

    async fn handle(&mut self, env: &MonitorEventEnvelope) -> AppResult<()> {
        let monitor_id = env.monitor_id;
        let head = analysis_head(&env.event);
        if let Some(pts) = head
            .pts_usec
            .filter(|_| StreamClocks::is_prompt(&head.kind))
        {
            self.clocks
                .follow(monitor_id, head.stream_id, pts, event_time(&env.event));
        }
        match env.event.code {
            protocol::EVENT_DETECTION => self.handle_detection(monitor_id, &env.event).await,
            protocol::EVENT_DESCRIPTION => {
                self.handle_description(monitor_id, &env.event, &head).await
            }
            protocol::EVENT_RECORDING_OPENING => {
                self.handle_recording_opening(monitor_id, &env.event, &env.reply)
                    .await
            }
            protocol::EVENT_RECORDING_SAVED => {
                self.handle_recording_saved(monitor_id, &env.event).await
            }
            // Motion-synopsis ingredients announced. One-way: no ControlReply
            // (unlike recording_opening's assign handshake).
            protocol::EVENT_REVIEW_ASSETS => {
                self.handle_review_assets(monitor_id, &env.event).await
            }
            // Lifecycle codes: an explicit return to a non-recording state ends
            // any open session; the rest are advisory and just logged.
            protocol::EVENT_STATE_CHANGED
            | protocol::EVENT_CONNECTION_FAILED
            | protocol::EVENT_CAPTURE_FAILED => {
                debug!(
                    "zm-next ingest: monitor {} lifecycle {:#06x} ({:?})",
                    monitor_id, env.event.code, env.event.state_name
                );
                Ok(())
            }
            // Results have no code of their own yet, so their type tells.
            other => match head.kind.as_str() {
                "plate_pass" => self.handle_plate_pass(monitor_id, &env.event, &head).await,
                "vehicle_speed" => self.handle_speed(monitor_id, &env.event, &head).await,
                "face" => self.handle_faces(monitor_id, &env.event, &head).await,
                "reasoning" => self.handle_review(monitor_id, &env.event, &head).await,
                _ => {
                    debug!("zm-next ingest: monitor {monitor_id} ignoring event {other:#06x}");
                    Ok(())
                }
            },
        }
    }

    async fn handle_detection(&mut self, monitor_id: u32, ev: &MonitorEvent) -> AppResult<()> {
        let detail = ev
            .json_detail
            .as_deref()
            .and_then(|j| DetectionDetail::parse(j).ok())
            .unwrap_or_default();
        // Live boxes first: a viewer should not wait on the database.
        if let Some(hub) = self.detections.as_ref().filter(|h| h.has_subscribers()) {
            if let Some(live) =
                crate::service::detection_stream::normalise(monitor_id, &detail, ev.wall_clock_us)
            {
                hub.publish(live);
            }
        }
        // No recording follows a parked car, so its event would have no video.
        if detail.nothing_moved() || !self.makes_events(monitor_id).await? {
            return Ok(());
        }
        // Where movement is a reason to record, the recording opens the event.
        if detail.only_movement() && !self.open.contains_key(&monitor_id) {
            return Ok(());
        }
        let when = event_time(ev);
        let cause = non_empty(detail.cause_summary());
        let score = detail.peak_score();

        let event_id = self.ensure_open_event(monitor_id, when, cause).await?;

        // Fold the detection into the running aggregate, then persist a frame
        // and the updated event totals. Accumulate distinct object labels for
        // the search class-filter metadata.
        let (frame_no, agg) = {
            let open = self
                .open
                .get_mut(&monitor_id)
                .expect("session opened above");
            let frame_no = open.record_detection(score);
            open.touch(when);
            for obj in detail.active_objects() {
                let label = obj.label.trim();
                if !label.is_empty() {
                    open.labels.insert(label.to_lowercase());
                }
            }
            (frame_no, open.clone())
        };

        let delta = decimal_seconds(when.duration_since(agg.start).as_millis() as f64 / 1000.0);
        frames::ActiveModel {
            event_id: Set(event_id),
            frame_id: Set(frame_no),
            r#type: Set(FrameType::Alarm),
            time_stamp: Set(utc_to_timestamp(when)),
            delta: Set(delta),
            score: Set(score),
            ..Default::default()
        }
        .insert(&*self.db)
        .await?;

        events::ActiveModel {
            id: Set(event_id),
            frames: Set(Some(agg.frames)),
            alarm_frames: Set(Some(agg.alarm_frames)),
            tot_score: Set(agg.tot_score as u32),
            avg_score: Set(Some(agg.avg_score())),
            max_score: Set(Some(agg.max_score)),
            ..Default::default()
        }
        .update(&*self.db)
        .await?;

        Ok(())
    }

    async fn handle_description(
        &mut self,
        monitor_id: u32,
        ev: &MonitorEvent,
        head: &AnalysisHead,
    ) -> AppResult<()> {
        let detail: DescriptionDetail = parse_detail(ev).unwrap_or_default();
        let text = detail.text.trim().to_string();
        if text.is_empty() {
            return Ok(());
        }
        let mut place = self.place(monitor_id, ev, head, SENT_SLACK).await?;
        if place.event_id.is_none() && self.makes_events(monitor_id).await? {
            // A description on its own still implies activity worth a row.
            place.event_id = Some(self.ensure_open_event(monitor_id, place.at, None).await?);
        }
        let review = Review {
            kind: "description",
            summary: text.clone(),
            label: detail.label,
            model: detail.model.unwrap_or_default(),
            provider: detail.provider,
            ..Default::default()
        };
        let event_id = place.event_id;
        let saved = self.save_review(place, review).await;
        // ZoneMinder's own column has room for one: the last. It may be latin1
        // and refuse a text that zm-api's table takes.
        if let Some(event_id) = event_id {
            let row = events::ActiveModel {
                id: Set(event_id),
                notes: Set(Some(text)),
                ..Default::default()
            };
            if let Err(e) = row.update(&*self.db).await {
                warn!(
                    "zm-next ingest: event {event_id}'s Notes don't have its last description: {e}"
                );
            }
        }
        saved
    }

    async fn handle_review(
        &mut self,
        monitor_id: u32,
        ev: &MonitorEvent,
        head: &AnalysisHead,
    ) -> AppResult<()> {
        let Some(detail) = parse_detail::<ReviewDetail>(ev).filter(|d| !d.text.trim().is_empty())
        else {
            return Ok(());
        };
        let mut place = self.place(monitor_id, ev, head, REVIEW_SLACK).await?;
        // A narrative sums up a track and names no frame. It belongs with the
        // reviews it is made from.
        if let (None, Some(track)) = (head.pts_usec, detail.track_id) {
            let since = place.at - SignedDuration::from_hours(1);
            let event = repo::zmnext_results::event_of_track(
                &self.db,
                monitor_id,
                head.stream_id,
                track,
                since,
            );
            place.event_id = event.await?.or(place.event_id);
        }
        let review = Review {
            kind: "review",
            summary: detail.text.trim().to_string(),
            rating: results::rating(&detail.rating),
            track_id: detail.track_id,
            label: detail.label,
            mode: detail.mode,
            model: detail.model,
            provider: detail.provider,
        };
        self.save_review(place, review).await
    }

    /// Keep a description or review, and make it searchable with the others of
    /// its event.
    async fn save_review(&self, place: Place, review: Review) -> AppResult<()> {
        let label = review.label.to_lowercase();
        place.save_review(&self.db, review).await?;
        let Some(event_id) = place.event_id else {
            return Ok(());
        };
        let open = self.open.get(&place.monitor_id);
        let mut labels = open
            .filter(|open| open.event_id == event_id)
            .map(|open| open.labels.clone())
            .unwrap_or_default();
        if !label.is_empty() {
            labels.insert(label);
        }
        self.index_for_search(event_id, &labels).await;
        Ok(())
    }

    async fn handle_plate_pass(
        &mut self,
        monitor_id: u32,
        ev: &MonitorEvent,
        head: &AnalysisHead,
    ) -> AppResult<()> {
        let Some(pass) = parse_detail::<PlatePassDetail>(ev) else {
            return Ok(());
        };
        let place = self.place(monitor_id, ev, head, SENT_SLACK).await?;
        // How long it was in view, whichever clock `at` is from.
        let in_view = match (head.pts_usec, pass.first_pts_usec) {
            (Some(last), Some(first)) => SignedDuration::from_micros(last.saturating_sub(first))
                .clamp(SignedDuration::ZERO, SignedDuration::from_hours(24)),
            _ => SignedDuration::ZERO,
        };
        let first_seen = place.at - in_view;
        Ok(place.save_plate(&self.db, pass, first_seen).await?)
    }

    async fn handle_speed(
        &mut self,
        monitor_id: u32,
        ev: &MonitorEvent,
        head: &AnalysisHead,
    ) -> AppResult<()> {
        let Some(speed) = parse_detail::<VehicleSpeedDetail>(ev) else {
            return Ok(());
        };
        let place = self.place(monitor_id, ev, head, SENT_SLACK).await?;
        Ok(place.save_speed(&self.db, speed).await?)
    }

    async fn handle_faces(
        &mut self,
        monitor_id: u32,
        ev: &MonitorEvent,
        head: &AnalysisHead,
    ) -> AppResult<()> {
        let detail: FaceDetail = parse_detail(ev).unwrap_or_default();
        let people = detail.enrolled();
        if people.is_empty() {
            return Ok(());
        }
        let place = self.place(monitor_id, ev, head, FRAME_SLACK).await?;
        for (name, similarity) in people {
            place.saw_person(&self.db, name, similarity).await?;
        }
        Ok(())
    }

    /// When a result's frame was, and the event that covers it. `slack` is for
    /// a result whose frame time isn't known.
    async fn place(
        &self,
        monitor_id: u32,
        ev: &MonitorEvent,
        head: &AnalysisHead,
        slack: SignedDuration,
    ) -> AppResult<Place> {
        let sent = event_time(ev);
        let frame = head
            .pts_usec
            .and_then(|pts| self.clocks.time_of(monitor_id, head.stream_id, pts, sent));
        let (at, slack) = match frame {
            Some(at) => (at, FRAME_SLACK),
            None => (sent, slack),
        };
        // Workers stop with zm-api, so an event that is still running is one
        // this task opened.
        let event_id = match self.open.get(&monitor_id) {
            Some(open) if open.start <= at + SignedDuration::from_secs(1) => Some(open.event_id),
            open => {
                let running = open.map(|open| open.event_id);
                repo::zmnext_results::event_at(&self.db, monitor_id, at, slack, running).await?
            }
        };
        Ok(Place {
            monitor_id,
            stream_id: head.stream_id,
            event_id,
            at,
        })
    }

    /// Have search index an event that has something new, which it reads from the
    /// database. Never waits for the model server: every camera's recordings
    /// wait for this task. No-op when search is off.
    async fn index_for_search(&self, event_id: u64, labels: &BTreeSet<String>) {
        let Some(search) = &self.search else {
            return;
        };
        let labels: Vec<String> = labels.iter().cloned().collect();
        if let Err(e) = search.save_labels(event_id, &labels).await {
            warn!("zm-next ingest: event {event_id}'s labels are not kept for search: {e}");
        }
        search.queue_event(event_id);
    }

    /// Tell search what was detected in an event that is over.
    async fn index_labels(&self, open: &OpenEvent) {
        if !open.labels.is_empty() {
            self.index_for_search(open.event_id, &open.labels).await;
        }
    }

    /// store_event opened a recording segment: allocate (or adopt) the event
    /// row, set its Medium-scheme video name, and reply with the event id +
    /// target directory so store_event writes the clip where ZoneMinder will
    /// later resolve it. This is the id-assignment handshake.
    async fn handle_recording_opening(
        &mut self,
        monitor_id: u32,
        ev: &MonitorEvent,
        reply: &crate::streaming::source::router::ControlReply,
    ) -> AppResult<()> {
        let detail = ev
            .json_detail
            .as_deref()
            .and_then(|j| RecordingOpeningDetail::parse(j).ok())
            .unwrap_or_default();
        let when = event_time(ev);
        let cause = cause_from_trigger(detail.trigger.as_deref());

        // The row as it is now: a clip placed by a stale one would land in the
        // storage the monitor used to have.
        self.dims.remove(&monitor_id);

        // A different recording still open never got saved: its worker died.
        // Sharing its event would send both clips to one file.
        if let Some(lost) = self
            .open
            .get(&monitor_id)
            .filter(|o| {
                o.recording
                    .as_ref()
                    .is_some_and(|token| *token != detail.clip_token)
            })
            .cloned()
        {
            warn!(
                "zm-next ingest: monitor {monitor_id} started another recording before event {} \
                 was saved; closing that event",
                lost.event_id
            );
            self.close_event(&lost, lost.recorded_until(when)).await?;
            self.open.remove(&monitor_id);
        }

        // Adopt an event already opened by an earlier detection, else create
        // one now. Either way the id is what store_event will name the clip.
        // The clip has the seconds before its trigger in it, so it starts earlier.
        let clip_start = when - detail.pre_roll();
        let event_id = self
            .ensure_open_event(monitor_id, clip_start, Some(cause.clone()))
            .await?;
        self.start_earlier(monitor_id, clip_start).await?;
        let mut start = when;
        if let Some(open) = self.open.get_mut(&monitor_id) {
            open.recording = Some(detail.clip_token.clone());
            open.touch(when);
            start = open.start;
        }
        let dims = self.monitor_dims(monitor_id).await?;

        let Some((dir, video_name)) =
            Self::clip_path(&dims, monitor_id, event_id, utc_to_naive_local(start))
        else {
            warn!(
                "zm-next ingest: monitor {monitor_id} has no resolvable storage path; \
                 cannot assign a clip path for event {event_id}"
            );
            return Ok(());
        };

        if let Some(open) = self.open.get_mut(&monitor_id) {
            open.clip = Some(PathBuf::from(&dir).join(&video_name));
        }

        // Record the Medium-scheme video name + the cause so playback derives
        // the same path (Cause is set here even when the row was opened by an
        // earlier detection, so it reflects the recording trigger).
        events::ActiveModel {
            id: Set(event_id),
            cause: Set(Some(cause)),
            scheme: Set(Scheme::Medium),
            default_video: Set(video_name.clone()),
            ..Default::default()
        }
        .update(&*self.db)
        .await?;

        let command = serde_json::json!({
            "cmd": "assign_recording",
            "clip_token": detail.clip_token,
            "event_id": event_id,
            "dir": dir,
            "video_name": video_name,
        })
        .to_string();
        if !reply.send_command_json(&command) {
            warn!(
                "zm-next ingest: monitor {monitor_id} could not deliver assign_recording \
                 for event {event_id} (connection gone)"
            );
        } else {
            debug!("zm-next ingest: assigned event {event_id} → {dir}/{video_name}");
        }
        Ok(())
    }

    /// Have the monitor's open event start at `start`, if that is earlier: a time
    /// in the event is then the same time in its clip. The frames it has already
    /// stay where they were.
    async fn start_earlier(&mut self, monitor_id: u32, start: Timestamp) -> AppResult<()> {
        // Here only: its `max` gets in the way of the numbers'.
        use sea_orm::sea_query::{Expr, ExprTrait};
        let Some(open) = self.open.get_mut(&monitor_id).filter(|o| start < o.start) else {
            return Ok(());
        };
        let moved = open.start.duration_since(start).as_millis() as f64 / 1000.0;
        frames::Entity::update_many()
            .col_expr(
                frames::Column::Delta,
                Expr::col(frames::Column::Delta).add(decimal_seconds(moved)),
            )
            .filter(frames::Column::EventId.eq(open.event_id))
            .exec(&*self.db)
            .await?;
        events::ActiveModel {
            id: Set(open.event_id),
            start_date_time: Set(Some(utc_to_datetime(start))),
            ..Default::default()
        }
        .update(&*self.db)
        .await?;
        open.start = start;
        Ok(())
    }

    async fn handle_recording_saved(
        &mut self,
        monitor_id: u32,
        ev: &MonitorEvent,
    ) -> AppResult<()> {
        let detail = ev
            .json_detail
            .as_deref()
            .and_then(|j| RecordingSavedDetail::parse(j).ok())
            .unwrap_or_default();
        let end = event_time(ev);

        // Prefer the echoed event id from the handshake (treating 0/absent as
        // "no assignment"); fall back to the open session, or index a standalone
        // clip if neither is available (clip closed before assign / zm-api
        // restarted mid-event).
        let event_id = match detail
            .assigned_event_id()
            .or_else(|| self.open.get(&monitor_id).map(|o| o.event_id))
        {
            Some(id) => id,
            None => {
                let cause = detail.cause.clone().map(|c| cause_from_trigger(Some(&c)));
                self.ensure_open_event(monitor_id, end, cause).await?
            }
        };

        let mut model = events::ActiveModel {
            id: Set(event_id),
            end_date_time: Set(Some(utc_to_datetime(end))),
            default_video: Set(detail.file_name().to_string()),
            ..Default::default()
        };
        if let Some(d) = detail.duration {
            model.length = Set(decimal_seconds(d));
        }
        if let Some(f) = detail.frames {
            model.frames = Set(Some(f));
        }
        model.update(&*self.db).await?;
        self.record_disk_space(event_id, Path::new(&detail.path))
            .await;

        info!(
            "zm-next ingest: monitor {monitor_id} indexed clip {:?} ({}s) → event {event_id}",
            detail.path,
            detail.duration.unwrap_or(0.0)
        );
        // After a zm-api restart the saved recording's event isn't the open
        // one; that one ends by itself.
        if self
            .open
            .get(&monitor_id)
            .is_some_and(|o| o.event_id == event_id)
        {
            if let Some(open) = self.open.get(&monitor_id) {
                self.index_labels(open).await;
            }
            self.open.remove(&monitor_id);
        }
        Ok(())
    }

    /// Persist (or refresh) the `event_synopsis` row for a `review_assets`
    /// (0x0306) manifest. One-way: no `ControlReply`. Keyed by the reconciled
    /// `event_id` when present, else by `(monitor_id, clip_token)`. Re-arriving
    /// manifests reset the row to `pending` so a stale render is re-done.
    async fn handle_review_assets(&mut self, monitor_id: u32, ev: &MonitorEvent) -> AppResult<()> {
        // zm-next guarantees the manifest rides TLV 0x10 (json_detail). An empty
        // payload means the zm-next side regressed — fail loudly, don't drop it.
        let Some(json) = ev.json_detail.as_deref() else {
            warn!(
                "zm-next ingest: monitor {monitor_id} review_assets (0x0306) had empty \
                 json_detail — the manifest must ride TLV 0x10; zm-next regressed"
            );
            return Ok(());
        };
        let whole = whole_manifest(json).await;
        let json = whole.as_deref().unwrap_or(json);

        let manifest = match TubeManifest::parse(json) {
            Ok(m) if m.is_review_assets() => m,
            Ok(m) => {
                warn!(
                    "zm-next ingest: monitor {monitor_id} review_assets had unexpected type {:?}; \
                     ignoring",
                    m.kind
                );
                return Ok(());
            }
            Err(e) => {
                warn!(
                    "zm-next ingest: monitor {monitor_id} review_assets manifest parse failed: {e}"
                );
                return Ok(());
            }
        };

        // Resolve the asset directory (relative → under the clip dir) and reject
        // any `..` traversal exactly like the playback path resolver does.
        let Some(asset_dir) = manifest.asset_dir() else {
            warn!(
                "zm-next ingest: monitor {monitor_id} review_assets has no resolvable asset dir \
                 (path_base={:?}, clip_path={:?}); skipping",
                manifest.path_base, manifest.clip_path
            );
            return Ok(());
        };
        let asset_dir = asset_dir.to_string_lossy().into_owned();
        if crate::util::path::contains_traversal(&asset_dir) {
            warn!("zm-next ingest: monitor {monitor_id} review_assets asset dir has '..' traversal: {asset_dir:?}");
            return Ok(());
        }

        let event_id = manifest.assigned_event_id();
        let clip_token = manifest.clip_token.clone();
        let tube_count = manifest.tubes.len() as u32;
        let now = time::utc_now();
        let expires_at = (self.synopsis.retention_days > 0)
            .then(|| {
                let days = self.synopsis.retention_days as i64;
                now.saturating_add(jiff::SignedDuration::from_secs(days.saturating_mul(86_400)))
            })
            .map(time::db_datetime);

        // Locate an existing row: the (monitor, clip_token) key is stable across
        // the handshake; fall back to event_id when no token was sent.
        let existing = if !clip_token.is_empty() {
            repo::event_synopsis::find_by_monitor_clip(&self.db, monitor_id, &clip_token).await?
        } else if let Some(eid) = event_id {
            repo::event_synopsis::find_by_event_id(&self.db, eid).await?
        } else {
            None
        };

        match existing {
            Some(row) => {
                let mut model = event_synopsis::ActiveModel {
                    id: Set(row.id),
                    manifest_json: Set(json.to_string()),
                    asset_dir: Set(asset_dir),
                    tube_count: Set(tube_count),
                    source_w: Set(manifest.source_w),
                    source_h: Set(manifest.source_h),
                    status: Set(SynopsisStatus::Pending),
                    rendered_path: Set(None),
                    expires_at: Set(expires_at),
                    ..Default::default()
                };
                // Reconcile the event id once the handshake assigns one.
                if let Some(eid) = event_id {
                    model.event_id = Set(Some(eid));
                }
                model.update(&*self.db).await?;
                debug!(
                    "zm-next ingest: monitor {monitor_id} refreshed synopsis row {} \
                     ({tube_count} tubes, event {event_id:?})",
                    row.id
                );
            }
            None => {
                let model = event_synopsis::ActiveModel {
                    event_id: Set(event_id),
                    monitor_id: Set(monitor_id),
                    clip_token: Set(clip_token),
                    manifest_json: Set(json.to_string()),
                    asset_dir: Set(asset_dir),
                    status: Set(SynopsisStatus::Pending),
                    rendered_path: Set(None),
                    tube_count: Set(tube_count),
                    source_w: Set(manifest.source_w),
                    source_h: Set(manifest.source_h),
                    created_at: Set(time::db_datetime(now)),
                    expires_at: Set(expires_at),
                    ..Default::default()
                };
                let inserted = model.insert(&*self.db).await?;
                debug!(
                    "zm-next ingest: monitor {monitor_id} stored synopsis row {} \
                     ({tube_count} tubes, event {event_id:?})",
                    inserted.id
                );
            }
        }
        Ok(())
    }

    /// Return the open event's id for `monitor_id`, creating the Events row (and
    /// caching the session) if none is open.
    async fn ensure_open_event(
        &mut self,
        monitor_id: u32,
        start: Timestamp,
        cause: Option<String>,
    ) -> AppResult<u64> {
        if let Some(open) = self.open.get(&monitor_id) {
            return Ok(open.event_id);
        }

        let dims = self.monitor_dims(monitor_id).await?;
        let state_id = self.active_state_id().await?;
        let model = events::ActiveModel {
            monitor_id: Set(monitor_id),
            name: Set(self.config.event_name.clone()),
            cause: Set(cause),
            start_date_time: Set(Some(utc_to_datetime(start))),
            state_id: Set(state_id),
            width: Set(dims.width),
            height: Set(dims.height),
            storage_id: Set(dims.storage_id),
            scheme: Set(Scheme::Shallow),
            length: Set(Decimal::ZERO),
            default_video: Set(String::new()),
            ..Default::default()
        }
        .insert(&*self.db)
        .await?;

        debug!(
            "zm-next ingest: opened event {} for monitor {monitor_id}",
            model.id
        );
        if let Err(e) =
            repo::events::count_new(&self.db, model.id, monitor_id, utc_to_datetime(start)).await
        {
            warn!(
                "zm-next ingest: event {} isn't in the event counts: {e}",
                model.id
            );
        }
        self.open
            .insert(monitor_id, OpenEvent::new(model.id, monitor_id, start));
        Ok(model.id)
    }

    async fn monitor_dims(&mut self, monitor_id: u32) -> AppResult<MonitorDims> {
        if let Some(d) = self
            .dims
            .get(&monitor_id)
            .filter(|d| d.read_at.elapsed() < MONITOR_CACHE)
        {
            return Ok(d.clone());
        }
        let dims = match monitors::Entity::find_by_id(monitor_id)
            .one(&*self.db)
            .await?
        {
            Some(m) => {
                let storage_id = self.config.default_storage_id.or(m.storage_id);
                let storage_path = self.storage_path(storage_id).await;
                let (width, height) = crate::repo::monitors::capture_size(&m);
                MonitorDims {
                    width,
                    height,
                    storage_id,
                    storage_path,
                    records: m.recording != Recording::None,
                    read_at: Instant::now(),
                }
            }
            None => MonitorDims {
                width: 0,
                height: 0,
                storage_id: None,
                storage_path: None,
                records: false,
                read_at: Instant::now(),
            },
        };
        self.dims.insert(monitor_id, dims.clone());
        Ok(dims)
    }

    /// Resolve a storage row's filesystem path: the given id, else the default
    /// (lowest-id) storage. `None` when no storage row is found.
    async fn storage_path(&self, storage_id: Option<u16>) -> Option<String> {
        use sea_orm::QueryOrder;

        let row = match storage_id {
            Some(sid) if sid != 0 => storage::Entity::find_by_id(sid).one(&*self.db).await.ok()?,
            _ => storage::Entity::find()
                .order_by_asc(storage::Column::Id)
                .one(&*self.db)
                .await
                .ok()?,
        }?;
        Some(row.path).filter(|p| !p.is_empty())
    }

    /// The directory + file name a clip for `event_id` must live at under the
    /// Medium scheme: `{storage}/{monitor}/{YYYY-MM-DD}/{event_id}` +
    /// `{event_id}-video.mp4`. This is exactly what ZoneMinder's playback
    /// derives, so handing it to `store_event` keeps the clip natively
    /// resolvable. `start` is the server's local time, whose date ZoneMinder
    /// puts in the path. `None` when the storage path is unknown.
    fn clip_path(
        dims: &MonitorDims,
        monitor_id: u32,
        event_id: u64,
        start: Civil,
    ) -> Option<(String, String)> {
        let root = dims.storage_path.as_deref()?;
        let date = start.strftime("%Y-%m-%d");
        let dir = format!(
            "{}/{monitor_id}/{date}/{event_id}",
            root.trim_end_matches('/')
        );
        let video_name = format!("{event_id}-video.mp4");
        Some((dir, video_name))
    }
}

/// The manifest from the file beside the clip, when the socket cut `json` off.
/// The length of a message field is 16 bits, so it holds 64 KB.
async fn whole_manifest(json: &str) -> Option<String> {
    if json.len() < usize::from(u16::MAX) || TubeManifest::parse(json).is_ok() {
        return None;
    }
    let file = TubeManifest::file_of_cut(json)?;
    if crate::util::path::contains_traversal(&file) {
        return None;
    }
    tokio::fs::read_to_string(&file)
        .await
        .inspect_err(|e| warn!("zm-next ingest: could not read {}: {e}", file.display()))
        .ok()
}

/// The size of everything in the event's directory, which has its clip in it.
/// A clip the worker named itself, because it got no assignment, shares its
/// directory with others and counts alone. `None` when there is no clip.
fn event_bytes(event_id: u64, clip: &Path) -> Option<u64> {
    let own = std::fs::metadata(clip).ok()?.len();
    let dir = clip.parent()?;
    if dir.file_name()?.to_str()? != event_id.to_string() {
        return Some(own);
    }
    let files = std::fs::read_dir(dir).ok()?.flatten();
    let sizes = files.filter_map(|f| f.metadata().ok().filter(|m| m.is_file()));
    Some(sizes.map(|m| m.len()).sum())
}

/// The JSON of an analysis event. One without a code of its own has it in the
/// message TLV (zm-next's `WorkerLink::publishEventJson`).
fn analysis_json(ev: &MonitorEvent) -> Option<&str> {
    ev.json_detail.as_deref().or(ev.message.as_deref())
}

fn analysis_head(ev: &MonitorEvent) -> AnalysisHead {
    analysis_json(ev)
        .and_then(|json| serde_json::from_str(json).ok())
        .unwrap_or_default()
}

/// The detail of an analysis event, or `None` with a log entry when it isn't
/// what zm-next sends. The error would quote the contents, which may be
/// personal, so only its place is logged.
fn parse_detail<T: serde::de::DeserializeOwned>(ev: &MonitorEvent) -> Option<T> {
    serde_json::from_str(analysis_json(ev)?)
        .inspect_err(|e| {
            let (kind, column) = (e.classify(), e.column());
            warn!("zm-next ingest: skipping an event that can't be read ({kind:?} at {column})");
        })
        .ok()
}

/// When the event happened: the wall-clock TLV when present, else now.
fn event_time(ev: &MonitorEvent) -> Timestamp {
    ev.wall_clock_us
        .and_then(|us| i64::try_from(us).ok())
        .and_then(|us| Timestamp::from_microsecond(us).ok())
        .unwrap_or_else(Timestamp::now)
}

/// Seconds (possibly fractional) as a ZoneMinder `Decimal`, clamped at 0.
fn decimal_seconds(seconds: f64) -> Decimal {
    Decimal::from_f64_retain(seconds.max(0.0)).unwrap_or(Decimal::ZERO)
}

/// Map a `recording_opening` trigger to a ZoneMinder `Cause` string:
/// "continuous" → "Continuous", motion/detection triggers to their familiar ZM
/// causes, anything else passed through (capitalized). Absent → "Event".
fn cause_from_trigger(trigger: Option<&str>) -> String {
    match trigger.map(str::trim).unwrap_or("") {
        "" => "Event".to_string(),
        "continuous" => "Continuous".to_string(),
        "motion" => "Motion".to_string(),
        "detection" | "tracked_detection" => "Detection".to_string(),
        "audio_event" => "Audio".to_string(),
        other => {
            let mut c = other.chars();
            match c.next() {
                Some(first) => first.to_uppercase().collect::<String>() + c.as_str(),
                None => "Event".to_string(),
            }
        }
    }
}

fn non_empty(s: String) -> Option<String> {
    if s.trim().is_empty() {
        None
    } else {
        Some(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_event_aggregates_scores() {
        let start = Timestamp::from_second(1_700_000_000).unwrap();
        let mut open = OpenEvent::new(42, 1, start);

        assert_eq!(open.record_detection(80), 1);
        assert_eq!(open.record_detection(40), 2);
        assert_eq!(open.record_detection(90), 3);

        assert_eq!(open.frames, 3);
        assert_eq!(open.alarm_frames, 3);
        assert_eq!(open.tot_score, 210);
        assert_eq!(open.max_score, 90);
        assert_eq!(open.avg_score(), 70);
    }

    #[test]
    fn decimal_seconds_clamps_negative() {
        assert_eq!(decimal_seconds(-3.0), Decimal::ZERO);
        assert_eq!(decimal_seconds(12.5).to_string(), "12.5");
    }

    #[test]
    fn non_empty_filters_blank() {
        assert_eq!(non_empty("  ".to_string()), None);
        assert_eq!(non_empty("x".to_string()), Some("x".to_string()));
    }

    #[test]
    fn cause_from_trigger_maps_known_and_unknown() {
        assert_eq!(cause_from_trigger(Some("continuous")), "Continuous");
        assert_eq!(cause_from_trigger(Some("motion")), "Motion");
        assert_eq!(cause_from_trigger(Some("detection")), "Detection");
        assert_eq!(cause_from_trigger(Some("tracked_detection")), "Detection");
        assert_eq!(cause_from_trigger(Some("audio_event")), "Audio");
        // Unknown trigger is passed through, capitalized.
        assert_eq!(cause_from_trigger(Some("linecross")), "Linecross");
        assert_eq!(cause_from_trigger(None), "Event");
        assert_eq!(cause_from_trigger(Some("  ")), "Event");
    }

    #[test]
    fn clip_path_builds_medium_scheme_layout() {
        let dims = MonitorDims {
            width: 1920,
            height: 1080,
            storage_id: Some(1),
            storage_path: Some("/var/lib/zm/events/".to_string()),
            records: true,
            read_at: Instant::now(),
        };
        let start: Civil = "2023-11-14T22:13:20".parse().unwrap();
        let (dir, name) = EventIngestor::clip_path(&dims, 3, 512, start).unwrap();
        assert_eq!(dir, "/var/lib/zm/events/3/2023-11-14/512");
        assert_eq!(name, "512-video.mp4");

        // No storage path → cannot place the clip.
        let no_storage = MonitorDims {
            storage_path: None,
            ..dims
        };
        assert!(EventIngestor::clip_path(&no_storage, 3, 512, start).is_none());
    }
}
