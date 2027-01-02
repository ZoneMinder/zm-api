//! Source Router for unified streaming source management
//!
//! Provides a unified abstraction over per-monitor stream-socket readers that
//! serves all output protocols (WebRTC, HLS). Manages lazy initialization of
//! monitor sources; one socket connection carries both video and audio.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use dashmap::{DashMap, DashSet};
use tokio::io::AsyncWriteExt;
use tokio::sync::{broadcast, mpsc, watch, RwLock};
use tokio::task::JoinHandle;
use tracing::{debug, error, info, warn};

use super::command::{on_demand_detail, CommandBroker, CommandError};
use super::media::{
    extract_profile_level_id, h264_nal_type, h265_nal_type, AudioCodec, AudioPacket, VideoCodec,
    VideoPacket,
};
use super::protocol::WorkerHello;
use super::protocol::{self, MonitorEvent};
use super::stream_socket::{
    stream_socket_path, SocketEvent, SourceError, SourceStream, StreamSocketReader,
};
use super::worker_status::{StatusChange, WorkerStatus};
use crate::configure::streaming::ZoneMinderConfig;

/// A monitor EVENT decoded off a stream socket, tagged with its monitor, ready
/// for DB ingest. The reader task forwards these to the router's event sink
/// (when one is registered); media flows unaffected.
///
/// `reply` lets the ingest side answer the worker on the *same* connection —
/// the id-assignment handshake replies to a `recording_opening` EVENT with the
/// allocated event id and target path.
#[derive(Debug, Clone)]
pub struct MonitorEventEnvelope {
    pub monitor_id: u32,
    pub event: MonitorEvent,
    pub reply: ControlReply,
}

/// Cloneable handle for sending client→server control messages on one monitor's
/// stream-socket connection. Messages are queued to the reader task, which owns
/// the connection's write half and flushes them. Best-effort by design: if the
/// connection has closed (queue full or receiver gone) the send is dropped, so
/// ingest never blocks or stalls on a dead worker.
#[derive(Debug, Clone)]
pub struct ControlReply {
    tx: mpsc::Sender<Vec<u8>>,
    seq: Arc<AtomicU32>,
}

impl ControlReply {
    fn new(tx: mpsc::Sender<Vec<u8>>) -> Self {
        Self {
            tx,
            seq: Arc::new(AtomicU32::new(0)),
        }
    }

    /// A reply handle with no live connection behind it: every send is dropped
    /// (returns `false`). Models a genuinely one-way EVENT (e.g. `review_assets`,
    /// which never replies) and lets ingest be driven in tests without a socket.
    pub fn detached() -> Self {
        // The receiver is dropped immediately, so `try_send` always errors and
        // `send_command_json` reports `false` — exactly the "connection gone"
        // best-effort semantics.
        let (tx, _rx) = mpsc::channel(1);
        Self::new(tx)
    }

    /// Queue a `0x11 Command` with a JSON payload for the worker. Returns
    /// whether it was queued (false ⇒ connection gone / queue full).
    pub fn send_command_json(&self, json: &str) -> bool {
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        let msg = protocol::build_control_message(protocol::MSG_TYPE_COMMAND, seq, json.as_bytes());
        self.tx.try_send(msg).is_ok()
    }
}

/// Default broadcast channel capacity for source packets
const DEFAULT_SOURCE_CAPACITY: usize = 100;

/// How long an on-demand command waits for a cold reader to connect before
/// giving up (capped by the command's own timeout).
const COMMAND_CONNECT_WAIT: Duration = Duration::from_secs(5);

/// Lives for one stream-socket connection inside the reader task. Dropping it,
/// on disconnect or task abort, withdraws the connection's control handle and
/// fails the commands still waiting on it.
struct ConnectionGuard {
    conn_id: u64,
    monitor_id: u32,
    control_tx: watch::Sender<Option<(u64, ControlReply)>>,
    commands: Arc<CommandBroker>,
    hello_tx: watch::Sender<Option<(u64, WorkerHello)>>,
    /// A hello arrived on this connection, so it was a zm-next worker.
    hello_seen: Arc<std::sync::atomic::AtomicBool>,
    worker_status: Arc<DashMap<u32, WorkerStatus>>,
    status_tx: broadcast::Sender<StatusChange>,
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        let conn_id = self.conn_id;
        self.control_tx.send_if_modified(|current| match current {
            Some((id, _)) if *id == conn_id => {
                *current = None;
                true
            }
            _ => false,
        });
        self.hello_tx.send_if_modified(|current| match current {
            Some((id, _)) if *id == conn_id => {
                *current = None;
                true
            }
            _ => false,
        });
        if self.hello_seen.load(Ordering::Relaxed) {
            let change = self
                .worker_status
                .entry(self.monitor_id)
                .or_default()
                .apply_disconnect(self.monitor_id);
            let _ = self.status_tx.send(change);
        }
        self.commands.on_disconnect(conn_id);
    }
}

/// A source's key: the monitor and which of its sockets.
type SourceKey = (u32, SourceStream);

/// Removes a secondary source that has gone unused for the grace period, so
/// its reader disconnects and zmc can close the camera's second stream.
struct IdleReaper {
    sources: Arc<DashMap<SourceKey, Arc<MonitorSource>>>,
    grace: Duration,
    idle_since: Option<tokio::time::Instant>,
}

impl IdleReaper {
    /// True once `source` has been removed from the router. Its reader task
    /// must then end.
    fn reap(&mut self, source: &Arc<MonitorSource>) -> bool {
        if !source.unused() {
            self.idle_since = None;
            return false;
        }
        let since = *self
            .idle_since
            .get_or_insert_with(tokio::time::Instant::now);
        if since.elapsed() < self.grace {
            return false;
        }
        // Checked again under the map's lock, which a viewer's lookup takes
        // too. The viewer either holds the source by now, and it stays, or
        // finds none and gets a new source with a new reader.
        let removed = self
            .sources
            .remove_if(&(source.monitor_id, source.stream), |_, s| {
                Arc::ptr_eq(s, source) && s.unused()
            })
            .is_some();
        if removed {
            info!(
                "Monitor {}: {} stream unused, closing its reader",
                source.monitor_id,
                source.stream.as_str()
            );
        }
        removed
    }
}

/// Health state of the stream-socket reader task.
///
/// Subscribers (e.g. the coordinator's processing task) can watch this to
/// detect reader failures instead of hanging on a broadcast channel that
/// never closes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReaderHealth {
    /// Reader not started yet
    Idle,
    /// Attempting to connect to the stream socket
    Opening,
    /// Socket connected and producing packets
    Active,
    /// Socket closed or errored, attempting reconnect
    Reconnecting,
    /// Reader task exited (watch sender dropped)
    Stopped,
}

/// Stream topology learned from the socket's connect handshake.
///
/// zmc sends the per-stream HELLOs before any media, so once any media
/// message has arrived the topology is final for that connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamInfo {
    pub video_codec: VideoCodec,
    /// `None` when the monitor has no audio stream.
    pub audio_codec: Option<AudioCodec>,
}

/// Cached keyframe data for fast WebRTC startup.
///
/// When a reader is active, this is populated on each keyframe arrival so
/// that new WebRTC connections can skip codec detection and keyframe waits.
/// The injectable unit is `keyframe_au`: SPS+PPS+IDR for H.264,
/// VPS+SPS+PPS+IRAP for H.265 — everything a decoder needs to initialise.
#[derive(Debug, Clone)]
pub struct CachedKeyframe {
    /// Raw SPS NAL (with Annex B start code)
    pub sps: Vec<u8>,
    /// Raw PPS NAL (with Annex B start code)
    pub pps: Vec<u8>,
    /// Parameter sets + keyframe concatenated (Annex B), ready to inject as
    /// one AU. For H.265 this starts with the VPS.
    pub keyframe_au: Vec<u8>,
    /// profile-level-id extracted from the H.264 SPS (e.g. "4d0033").
    /// Empty for H.265 — the H.265 SDP offer does not use it.
    pub profile_level_id: String,
    /// Video codec
    pub codec: VideoCodec,
    /// Timestamp in microseconds (from reader's monotonic clock)
    pub timestamp_us: i64,
    /// [`VideoPacket::pipeline`].
    pub pipeline: u64,
}

/// Tracks parameter sets across NALs so a complete [`CachedKeyframe`] can be
/// assembled the moment a keyframe slice arrives. H.264 needs SPS+PPS;
/// H.265 additionally needs the VPS. Re-created on each socket reconnect
/// (fresh parameter sets are expected after a stream restart).
#[derive(Default)]
struct KeyframeCacheBuilder {
    /// H.265 VPS (unused for H.264)
    vps: Option<Vec<u8>>,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    /// Extracted from the H.264 SPS (None for H.265)
    profile_level_id: Option<String>,
}

impl KeyframeCacheBuilder {
    /// Feed one NAL packet. Returns a complete cache entry when the packet
    /// is a keyframe slice and all required parameter sets have been seen.
    fn push(&mut self, packet: &VideoPacket) -> Option<CachedKeyframe> {
        match packet.codec {
            VideoCodec::H264 => match h264_nal_type(&packet.data)? {
                7 => {
                    self.sps = Some(packet.data.clone());
                    self.profile_level_id = extract_profile_level_id(&packet.data);
                    None
                }
                8 => {
                    self.pps = Some(packet.data.clone());
                    None
                }
                5 => {
                    let (sps, pps, plid) = (
                        self.sps.as_ref()?,
                        self.pps.as_ref()?,
                        self.profile_level_id.as_ref()?,
                    );
                    let mut keyframe_au =
                        Vec::with_capacity(sps.len() + pps.len() + packet.data.len());
                    keyframe_au.extend_from_slice(sps);
                    keyframe_au.extend_from_slice(pps);
                    keyframe_au.extend_from_slice(&packet.data);
                    Some(CachedKeyframe {
                        sps: sps.clone(),
                        pps: pps.clone(),
                        keyframe_au,
                        profile_level_id: plid.clone(),
                        codec: VideoCodec::H264,
                        timestamp_us: packet.timestamp_us,
                        pipeline: packet.pipeline,
                    })
                }
                _ => None,
            },
            VideoCodec::H265 => match h265_nal_type(&packet.data)? {
                32 => {
                    self.vps = Some(packet.data.clone());
                    None
                }
                33 => {
                    self.sps = Some(packet.data.clone());
                    None
                }
                34 => {
                    self.pps = Some(packet.data.clone());
                    None
                }
                // IRAP pictures (BLA 16-18, IDR 19-20, CRA 21) are valid
                // decoder entry points.
                t if (16..=21).contains(&t) => {
                    let (vps, sps, pps) =
                        (self.vps.as_ref()?, self.sps.as_ref()?, self.pps.as_ref()?);
                    let mut keyframe_au =
                        Vec::with_capacity(vps.len() + sps.len() + pps.len() + packet.data.len());
                    keyframe_au.extend_from_slice(vps);
                    keyframe_au.extend_from_slice(sps);
                    keyframe_au.extend_from_slice(pps);
                    keyframe_au.extend_from_slice(&packet.data);
                    Some(CachedKeyframe {
                        sps: sps.clone(),
                        pps: pps.clone(),
                        keyframe_au,
                        profile_level_id: String::new(),
                        codec: VideoCodec::H265,
                        timestamp_us: packet.timestamp_us,
                        pipeline: packet.pipeline,
                    })
                }
                _ => None,
            },
            VideoCodec::Unknown => None,
        }
    }
}

/// Represents an active monitor source with video and optional audio streams
pub struct MonitorSource {
    monitor_id: u32,
    /// Which of the monitor's sockets this source reads.
    stream: SourceStream,
    /// Broadcast sender for video packets
    video_tx: broadcast::Sender<VideoPacket>,
    /// Broadcast sender for audio packets. Always present — whether the
    /// monitor actually has audio is only known after the socket handshake
    /// (see [`StreamInfo`]); a no-audio monitor's channel simply never
    /// carries packets.
    audio_tx: broadcast::Sender<AudioPacket>,
    /// Background reader task handle
    reader_handle: RwLock<Option<JoinHandle<()>>>,
    /// Audio packets read since the source was created
    audio_packets: Arc<std::sync::atomic::AtomicU64>,
    /// Detected video codec
    codec: RwLock<VideoCodec>,
    /// Whether the source is actively reading
    active: RwLock<bool>,
    /// Reader health watch — subscribers get notified on state transitions.
    /// When the reader task exits, the sender is dropped and receivers get Err.
    reader_health_tx: watch::Sender<ReaderHealth>,
    reader_health_rx: watch::Receiver<ReaderHealth>,
    /// Stream topology from the socket handshake; `None` until the reader
    /// has seen the connect HELLOs confirmed by a first media message.
    stream_info_tx: watch::Sender<Option<StreamInfo>>,
    stream_info_rx: watch::Receiver<Option<StreamInfo>>,
    /// Cached keyframe (SPS+PPS+IDR) for fast WebRTC startup.
    /// Updated each time an IDR is seen by the reader task.
    keyframe_cache_tx: watch::Sender<Option<CachedKeyframe>>,
    keyframe_cache_rx: watch::Receiver<Option<CachedKeyframe>>,
    /// Counts the pipelines a zm-next worker made the pictures with.
    pipeline_tx: watch::Sender<u64>,
    /// The live connection's control handle and broker connection id; `None`
    /// while disconnected. On-demand commands are sent through it.
    control_tx: watch::Sender<Option<(u64, ControlReply)>>,
    control_rx: watch::Receiver<Option<(u64, ControlReply)>>,
    /// The live connection's WorkerHello and broker connection id; `None`
    /// while disconnected or for a producer that sends none (zmc, older zm-next).
    hello_tx: watch::Sender<Option<(u64, WorkerHello)>>,
    hello_rx: watch::Receiver<Option<(u64, WorkerHello)>>,
    /// Whether anyone wants video and audio. A zm-next worker kept only for its
    /// events ([`SourceRouter::keep_events_for`]) is asked to send none.
    media_wanted: watch::Sender<bool>,
}

impl MonitorSource {
    /// Create a new monitor source
    fn new(monitor_id: u32, stream: SourceStream) -> Self {
        let (video_tx, _) = broadcast::channel(DEFAULT_SOURCE_CAPACITY);
        let (audio_tx, _) = broadcast::channel(DEFAULT_SOURCE_CAPACITY);
        let (reader_health_tx, reader_health_rx) = watch::channel(ReaderHealth::Idle);
        let (stream_info_tx, stream_info_rx) = watch::channel(None);
        let (keyframe_cache_tx, keyframe_cache_rx) = watch::channel(None);
        let (control_tx, control_rx) = watch::channel(None);
        let (hello_tx, hello_rx) = watch::channel(None);

        Self {
            monitor_id,
            stream,
            video_tx,
            audio_tx,
            reader_handle: RwLock::new(None),
            audio_packets: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            codec: RwLock::new(VideoCodec::Unknown),
            active: RwLock::new(false),
            reader_health_tx,
            reader_health_rx,
            stream_info_tx,
            stream_info_rx,
            keyframe_cache_tx,
            keyframe_cache_rx,
            pipeline_tx: watch::Sender::new(0),
            control_tx,
            control_rx,
            hello_tx,
            hello_rx,
            media_wanted: watch::channel(false).0,
        }
    }

    /// Whether the reader task is running, connected or not.
    async fn reader_alive(&self) -> bool {
        let handle = self.reader_handle.read().await;
        handle.as_ref().is_some_and(|h| !h.is_finished())
    }

    /// Number of audio packets read since the source was created
    pub fn audio_packet_count(&self) -> u64 {
        self.audio_packets
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Subscribe to receive video packets
    pub fn subscribe_video(&self) -> broadcast::Receiver<VideoPacket> {
        self.video_tx.subscribe()
    }

    /// Subscribe to receive audio packets. For a monitor without audio the
    /// receiver simply never yields (check [`Self::has_audio`]).
    pub fn subscribe_audio(&self) -> broadcast::Receiver<AudioPacket> {
        self.audio_tx.subscribe()
    }

    /// Whether the socket handshake announced an audio stream.
    pub fn has_audio(&self) -> bool {
        self.audio_codec().is_some()
    }

    /// The audio codec, when the monitor has audio. `None` also while the
    /// handshake has not completed yet — see [`Self::wait_for_stream_info`].
    pub fn audio_codec(&self) -> Option<AudioCodec> {
        self.stream_info_rx.borrow().as_ref()?.audio_codec
    }

    /// Stream topology, once the socket handshake has completed.
    pub fn stream_info(&self) -> Option<StreamInfo> {
        *self.stream_info_rx.borrow()
    }

    /// Wait until the socket handshake has revealed the stream topology, or
    /// the timeout elapses (zmc not running / camera not delivering).
    pub async fn wait_for_stream_info(&self, timeout: Duration) -> Option<StreamInfo> {
        let mut rx = self.stream_info_rx.clone();
        let result = tokio::time::timeout(timeout, rx.wait_for(|info| info.is_some())).await;
        match result {
            Ok(Ok(info)) => *info,
            _ => None,
        }
    }

    /// Get the monitor ID
    pub fn monitor_id(&self) -> u32 {
        self.monitor_id
    }

    /// Which of the monitor's streams this source carries. A viewer who asked
    /// for the secondary stream reads this to learn what it got.
    pub fn stream(&self) -> SourceStream {
        self.stream
    }

    /// Nobody holds this source or is subscribed to it. The router's map and
    /// the reader task hold one reference each.
    fn unused(self: &Arc<Self>) -> bool {
        Arc::strong_count(self) <= 2
            && self.video_tx.receiver_count() == 0
            && self.audio_tx.receiver_count() == 0
    }

    /// Get the detected video codec
    pub async fn codec(&self) -> VideoCodec {
        *self.codec.read().await
    }

    /// Check if the source is actively reading
    pub async fn is_active(&self) -> bool {
        *self.active.read().await
    }

    /// Subscribe to reader health state changes.
    ///
    /// Returns a watch receiver. When the reader task exits, the sender is
    /// dropped and `changed().await` returns `Err`, which the caller should
    /// interpret as `ReaderHealth::Stopped`.
    pub fn subscribe_reader_health(&self) -> watch::Receiver<ReaderHealth> {
        self.reader_health_rx.clone()
    }

    /// Get the current cached keyframe synchronously (non-blocking).
    ///
    /// Returns `None` if no keyframe has been seen yet by the reader task.
    pub fn cached_keyframe(&self) -> Option<CachedKeyframe> {
        self.keyframe_cache_rx.borrow().clone()
    }

    /// Changes when the pictures sent so far were made by a pipeline that is no more.
    /// What is kept of them is not to be shown any longer.
    pub fn subscribe_pipeline(&self) -> watch::Receiver<u64> {
        self.pipeline_tx.subscribe()
    }

    fn forget_pictures(&self) {
        self.keyframe_cache_tx.send_replace(None);
        self.pipeline_tx.send_modify(|n| *n += 1);
    }

    /// Subscribe to keyframe cache updates.
    ///
    /// Useful for waiting until the first keyframe is cached (cold start).
    pub fn subscribe_keyframe_cache(&self) -> watch::Receiver<Option<CachedKeyframe>> {
        self.keyframe_cache_rx.clone()
    }

    /// Get the number of video subscribers
    pub fn video_subscriber_count(&self) -> usize {
        self.video_tx.receiver_count()
    }

    /// Get the number of audio subscribers
    pub fn audio_subscriber_count(&self) -> usize {
        self.audio_tx.receiver_count()
    }
}

/// Router errors
#[derive(Debug, thiserror::Error)]
pub enum RouterError {
    #[error("Monitor {0} source not available")]
    SourceNotAvailable(u32),

    #[error("Monitor {0} stream socket not found")]
    SocketNotFound(u32),

    #[error("Failed to start reader for monitor {0}: {1}")]
    ReaderStartFailed(u32, String),

    #[error("Source error: {0}")]
    SourceError(#[from] SourceError),
}

/// Configuration for the source router
#[derive(Debug, Clone)]
pub struct RouterConfig {
    /// ZoneMinder stream-socket configuration
    pub zoneminder: ZoneMinderConfig,
    /// Broadcast channel capacity
    pub channel_capacity: usize,
    /// Whether to automatically start readers on subscription
    pub auto_start: bool,
    /// Maximum number of active sources
    pub max_active_sources: usize,
    /// How long a viewer who asked for the secondary stream waits for the
    /// camera's second stream to open before it gets the primary instead.
    /// zmc opens that stream when the first consumer connects.
    pub secondary_open_wait: Duration,
    /// How long a secondary source may go unused before its reader
    /// disconnects. zmc keeps the camera's second stream open while any
    /// consumer is connected, so an idle reader would hold that camera
    /// session for good.
    pub secondary_idle_grace: Duration,
}

impl Default for RouterConfig {
    fn default() -> Self {
        Self {
            zoneminder: ZoneMinderConfig::default(),
            channel_capacity: DEFAULT_SOURCE_CAPACITY,
            auto_start: true,
            max_active_sources: 50,
            secondary_open_wait: Duration::from_secs(10),
            secondary_idle_grace: Duration::from_secs(10),
        }
    }
}

impl RouterConfig {
    /// Create config from ZoneMinder config
    pub fn from_zoneminder(zm_config: ZoneMinderConfig) -> Self {
        Self {
            zoneminder: zm_config,
            ..Default::default()
        }
    }
}

/// Unified source router that manages stream-socket readers and serves all
/// output protocols
pub struct SourceRouter {
    /// Active monitor sources, one per monitor stream in use
    active_sources: Arc<DashMap<SourceKey, Arc<MonitorSource>>>,
    /// Configuration
    config: RouterConfig,
    /// Optional sink for monitor EVENTs decoded off the stream sockets. When
    /// `Some`, each reader task forwards `MonitorEventEnvelope`s here (via
    /// `try_send`, so a slow/backed-up ingest never stalls the media reader).
    /// `None` means events are simply not ingested (e.g. tests, or DB absent).
    event_sink: Option<mpsc::Sender<MonitorEventEnvelope>>,
    /// Most-recent WebRTC startup timing per monitor, recorded by the signaling
    /// handler and surfaced on `/live/{id}/stats` to confirm cold-vs-warm.
    webrtc_startup: DashMap<u32, WebRtcStartupTiming>,
    /// Correlates on-demand worker commands with their results.
    commands: Arc<CommandBroker>,
    /// Status folded from each zm-next worker's hello and status EVENTs.
    worker_status: Arc<DashMap<u32, WorkerStatus>>,
    /// Every status change, for SSE subscribers.
    status_tx: broadcast::Sender<StatusChange>,
    /// Monitors whose worker connection, on the primary socket, stays open for
    /// events with no viewer.
    kept: Arc<DashSet<u32>>,
}

/// Server-side WebRTC startup profile for a monitor's most recent session.
/// All `*_ms` are milliseconds from WS connect, so the phases nest:
/// `get_source_ms ≤ offer_ms ≤ ice_connected_ms ≤ connected_ms ≤ first_rtp_ms`.
#[derive(Debug, Clone, Default)]
pub struct WebRtcStartupTiming {
    /// Reader was already hot at connect (no reader spin-up on the offer path).
    pub warm_start: bool,
    /// connect → `get_source` returned — the reader acquire/restart cost (the
    /// suspected cold-offer culprit).
    pub get_source_ms: Option<u64>,
    /// connect → SDP offer sent.
    pub offer_ms: Option<u64>,
    /// connect → ICE-connected (first usable candidate pair). With trickle ICE
    /// this is the lower bound of the offer→connected window; the remaining gap
    /// to `connected_ms` is the DTLS handshake, so the two split the ICE cost
    /// from the DTLS cost.
    pub ice_connected_ms: Option<u64>,
    /// connect → peer connection `Connected` (ICE + DTLS complete). The
    /// `connected_ms − ice_connected_ms` gap is the DTLS handshake.
    pub connected_ms: Option<u64>,
    /// connect → first video RTP written to the track.
    pub first_rtp_ms: Option<u64>,
}

impl SourceRouter {
    /// Create a new source router with default configuration
    pub fn new() -> Self {
        Self::with_config(RouterConfig::default())
    }

    /// Create a new source router with custom configuration
    pub fn with_config(config: RouterConfig) -> Self {
        Self {
            active_sources: Arc::new(DashMap::new()),
            config,
            event_sink: None,
            webrtc_startup: DashMap::new(),
            commands: Arc::new(CommandBroker::new()),
            worker_status: Arc::new(DashMap::new()),
            status_tx: broadcast::channel(256).0,
            kept: Arc::new(DashSet::new()),
        }
    }

    /// Register a sink to receive monitor EVENTs decoded off the stream
    /// sockets. Call before any reader starts (i.e. before wrapping the router
    /// in an `Arc` / handing it to the coordinator). Readers started after this
    /// forward events to `sink`; without a sink, EVENTs are dropped after
    /// decoding.
    pub fn set_event_sink(&mut self, sink: mpsc::Sender<MonitorEventEnvelope>) {
        self.event_sink = Some(sink);
    }

    /// Create a source router from ZoneMinder configuration
    pub fn from_zoneminder_config(zm_config: ZoneMinderConfig) -> Self {
        Self::with_config(RouterConfig::from_zoneminder(zm_config))
    }

    /// Create a source for a monitor without starting the reader.
    ///
    /// Use this when you need to subscribe to the broadcast channel before
    /// packets start flowing (avoids losing initial SPS/PPS NAL units).
    /// Call `start_reader()` separately after subscribing.
    pub async fn create_source(&self, monitor_id: u32) -> Result<Arc<MonitorSource>, RouterError> {
        self.create_stream_source(monitor_id, SourceStream::Primary)
    }

    fn create_stream_source(
        &self,
        monitor_id: u32,
        stream: SourceStream,
    ) -> Result<Arc<MonitorSource>, RouterError> {
        // Return existing if already created
        if let Some(source) = self.active_sources.get(&(monitor_id, stream)) {
            return Ok(source.clone());
        }

        // Kept monitors are open whether or not anyone watches, so they don't
        // use up a viewer's place.
        let watched = self.active_sources.len().saturating_sub(self.kept.len());
        if watched >= self.config.max_active_sources {
            warn!(
                "Max active sources ({}) reached, cannot add monitor {}",
                self.config.max_active_sources, monitor_id
            );
            return Err(RouterError::SourceNotAvailable(monitor_id));
        }

        if !self.socket_exists(monitor_id, stream) {
            return Err(RouterError::SocketNotFound(monitor_id));
        }

        let source = Arc::new(MonitorSource::new(monitor_id, stream));
        self.active_sources
            .insert((monitor_id, stream), source.clone());

        info!(
            "Created {} source for monitor {}",
            stream.as_str(),
            monitor_id
        );
        Ok(source)
    }

    /// Get an existing source for a monitor without creating or starting one.
    ///
    /// Returns `None` if no source is currently active for this monitor.
    /// Useful for piggybacking on an already-running reader (e.g. snapshots).
    pub fn get_existing_source(&self, monitor_id: u32) -> Option<Arc<MonitorSource>> {
        self.active_sources
            .get(&(monitor_id, SourceStream::Primary))
            .map(|s| s.clone())
    }

    /// Get or create a source for a monitor - lazy initialization
    ///
    /// This will create a MonitorSource if one doesn't exist, and optionally
    /// start the background reader task if auto_start is enabled.
    pub async fn get_source(&self, monitor_id: u32) -> Result<Arc<MonitorSource>, RouterError> {
        self.stream_source(monitor_id, SourceStream::Primary).await
    }

    /// The source a viewer who asked for `want` gets, with its reader
    /// running. A viewer who asked for the secondary stream gets the primary
    /// instead when the monitor has no secondary socket (no `SecondPath`), or
    /// when the camera's second stream doesn't open within
    /// `secondary_open_wait`. [`MonitorSource::stream`] says which it is.
    pub async fn acquire(
        &self,
        monitor_id: u32,
        want: SourceStream,
    ) -> Result<Arc<MonitorSource>, RouterError> {
        if self.resolve(monitor_id, want) == SourceStream::Secondary {
            let wait = self.config.secondary_open_wait;
            match self
                .stream_source(monitor_id, SourceStream::Secondary)
                .await
            {
                // zmc opens the camera's second stream when the first
                // consumer connects, so its HELLOs can be seconds away.
                Ok(source) if source.wait_for_stream_info(wait).await.is_some() => {
                    return Ok(source)
                }
                Ok(_) => warn!(
                    "Monitor {monitor_id}: secondary stream did not open in {wait:?}; \
                     using the primary"
                ),
                Err(e) => warn!("Monitor {monitor_id}: secondary stream: {e}; using the primary"),
            }
        }
        self.get_source(monitor_id).await
    }

    /// The stream a viewer who asked for `want` can have right now: the
    /// secondary only while zmc serves its socket.
    pub fn resolve(&self, monitor_id: u32, want: SourceStream) -> SourceStream {
        match want {
            SourceStream::Secondary if self.socket_exists(monitor_id, want) => want,
            _ => SourceStream::Primary,
        }
    }

    async fn stream_source(
        &self,
        monitor_id: u32,
        stream: SourceStream,
    ) -> Result<Arc<MonitorSource>, RouterError> {
        // Reuse an existing source, or create one. Either way we must still
        // ensure its reader task is running below: a source can outlive its
        // reader (`stop_reader` aborts the task but leaves the source in
        // `active_sources`), and a subscriber to a source whose reader is
        // dead hangs forever on the broadcast channel — it never closes
        // while the `MonitorSource` holds the `Sender`.
        // Bound to a name so the map's lock is released before
        // `create_stream_source` inserts.
        let existing = self
            .active_sources
            .get(&(monitor_id, stream))
            .map(|s| s.clone());
        let source = match existing {
            Some(source) => source,
            None => self.create_stream_source(monitor_id, stream)?,
        };

        // Start the reader if auto_start is enabled. `start_reader` is
        // idempotent — a no-op when a reader task is already alive.
        if self.config.auto_start {
            self.start_stream_reader(&source).await;
        }

        Ok(source)
    }

    /// Start the background reader task for a monitor
    pub async fn start_reader(&self, monitor_id: u32) -> Result<(), RouterError> {
        let source = self
            .active_sources
            .get(&(monitor_id, SourceStream::Primary))
            .ok_or(RouterError::SourceNotAvailable(monitor_id))?
            .clone();
        self.start_stream_reader(&source).await;
        Ok(())
    }

    async fn start_stream_reader(&self, source: &Arc<MonitorSource>) {
        source.media_wanted.send_replace(true);
        self.spawn_reader(source).await;
    }

    /// Start the reader task unless it is running. Whether it also asks for
    /// media is up to `media_wanted`.
    async fn spawn_reader(&self, source: &Arc<MonitorSource>) {
        let monitor_id = source.monitor_id;
        let stream = source.stream;
        // Commands, worker status and monitor events belong to the primary
        // socket. The secondary carries media, and events about the second
        // stream alone.
        let primary = stream == SourceStream::Primary;
        // Held to the end, so two callers can't both start one: a second reader
        // would store every event twice.
        let mut handle_guard = source.reader_handle.write().await;

        // Skip only when a reader task is still alive. The `active` flag is
        // not a reliable "running" signal: it is false during normal
        // reconnect cycles, and it stays false on a source whose reader was
        // aborted by `stop_reader`. Keying off the `JoinHandle` instead means
        // a dead/aborted/panicked reader is correctly restarted, while a live
        // one (even mid-reconnect) is never duplicated.
        if let Some(handle) = handle_guard.as_ref() {
            if !handle.is_finished() {
                debug!("Reader already running for monitor {}", monitor_id);
                return;
            }
        }

        // Create and start the reader task
        let config = self.config.zoneminder.clone();
        let video_tx = source.video_tx.clone();
        let audio_tx = source.audio_tx.clone();
        let audio_packets = source.audio_packets.clone();
        let source_for_task = source.clone();
        // Clone the health sender into the task — when the task exits (or is
        // aborted), this sender is dropped and subscribers see Err from changed().
        let health_tx = source.reader_health_tx.clone();
        let stream_info_tx = source.stream_info_tx.clone();
        let keyframe_cache_tx = source.keyframe_cache_tx.clone();
        let event_sink = self.event_sink.clone();
        let control_tx = source.control_tx.clone();
        let commands = self.commands.clone();
        let hello_tx = source.hello_tx.clone();
        let worker_status = self.worker_status.clone();
        let status_tx = self.status_tx.clone();
        let kept = self.kept.clone();
        let mut media_wanted = source.media_wanted.subscribe();
        let mut reaper = IdleReaper {
            sources: self.active_sources.clone(),
            grace: self.config.secondary_idle_grace,
            idle_since: None,
        };

        let handle = tokio::spawn(async move {
            info!(
                "Starting {} stream socket reader task for monitor {}",
                stream.as_str(),
                monitor_id
            );
            let mut idle_tick = tokio::time::interval(
                (reaper.grace / 2).clamp(Duration::from_millis(10), Duration::from_secs(1)),
            );

            let mut connect_failed = false;

            // Outer loop: handles reconnection when the socket closes or errors
            loop {
                // Checked here as well as while connected: a socket that has
                // gone (the monitor lost its SecondPath) never connects.
                if !primary && reaper.reap(&source_for_task) {
                    return;
                }
                let mut reader = StreamSocketReader::for_stream(monitor_id, stream, config.clone());
                let _ = health_tx.send(ReaderHealth::Opening);

                // Keyframe cache state — tracks parameter sets across NALs so
                // we can assemble a complete CachedKeyframe when a keyframe
                // arrives. Re-initialized on each reconnect (new parameter
                // sets expected). The watch channel is not cleared here: zmc's
                // last keyframe is still usable during brief reconnects.
                let mut keyframe_cache_builder = KeyframeCacheBuilder::default();

                match reader.connect().await {
                    Ok(()) => {
                        connect_failed = false;
                        *source_for_task.active.write().await = true;
                        let _ = health_tx.send(ReaderHealth::Active);
                    }
                    Err(SourceError::NotFound { .. }) => {
                        debug!(
                            "Stream socket not found for monitor {}, waiting to retry...",
                            monitor_id
                        );
                        // A recording can open soon after the worker starts.
                        let turns = if primary && kept.contains(&monitor_id) {
                            1
                        } else {
                            5
                        };
                        tokio::time::sleep(Duration::from_millis(
                            config.reconnect_delay_ms * turns,
                        ))
                        .await;
                        continue;
                    }
                    Err(e) => {
                        // Once per outage: this retries every second, and a
                        // worker that is down is the supervisor's to report.
                        if !connect_failed {
                            connect_failed = true;
                            error!(
                                "Failed to connect stream socket for monitor {}: {}; \
                                 retrying until it is back",
                                monitor_id, e
                            );
                        }
                        tokio::time::sleep(Duration::from_millis(config.reconnect_delay_ms)).await;
                        continue;
                    }
                }

                // Per-connection control channel for the id-assignment
                // handshake: ingest queues replies here and the reader task
                // writes them to this connection's write half. Recreated each
                // reconnect; the old channel + writer drop with the old socket.
                let mut writer = reader.take_writer();
                let (cmd_tx, mut cmd_rx) = mpsc::channel::<Vec<u8>>(8);
                let control_reply = ControlReply::new(cmd_tx.clone());
                let _cmd_keepalive = cmd_tx; // hold the channel open for this connection

                // Publish this connection for on-demand commands. The guard
                // withdraws it and fails its pending commands when the
                // connection ends, including when the task is aborted.
                let conn_id = commands.connection_id();
                let hello_seen = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let _conn_guard = primary.then(|| {
                    let _ = control_tx.send(Some((conn_id, control_reply.clone())));
                    ConnectionGuard {
                        conn_id,
                        monitor_id,
                        control_tx: control_tx.clone(),
                        commands: commands.clone(),
                        hello_tx: hello_tx.clone(),
                        hello_seen: hello_seen.clone(),
                        worker_status: worker_status.clone(),
                        status_tx: status_tx.clone(),
                    }
                });

                // Topology of this connection. zmc sends every stream's HELLO
                // before any media, so the first media event confirms the
                // handshake is complete and the audio answer is final.
                let mut video_codec = VideoCodec::Unknown;
                let mut audio_codec: Option<AudioCodec> = None;
                let mut announced = false;

                // What a zm-next worker sends us now: everything, until told
                // otherwise. `None` for zmc, which takes no Subscribe.
                let mut gets_media: Option<bool> = None;
                let mut subscribe_seq = 0u32;

                // Inner loop: read events until the socket closes or an
                // unrecoverable error occurs. `select!` also drains queued
                // control replies, writing them on this connection (biased so a
                // pending id-assignment is flushed before the next read).
                loop {
                    let want_media = *media_wanted.borrow_and_update();
                    if gets_media.is_some_and(|now| now != want_media) {
                        gets_media = Some(want_media);
                        if !want_media {
                            let _ = keyframe_cache_tx.send(None);
                        }
                        let ask = serde_json::json!({
                            "video": want_media, "audio": want_media, "events": true,
                        });
                        let msg = super::protocol::build_control_message(
                            super::protocol::MSG_TYPE_SUBSCRIBE,
                            subscribe_seq,
                            ask.to_string().as_bytes(),
                        );
                        subscribe_seq = subscribe_seq.wrapping_add(1);
                        if let Some(w) = writer.as_mut() {
                            if let Err(e) = w.write_all(&msg).await {
                                warn!("Monitor {}: subscribe failed: {}", monitor_id, e);
                            }
                        }
                    }
                    tokio::select! {
                        biased;
                        Ok(()) = media_wanted.changed() => {}
                        Some(bytes) = cmd_rx.recv() => {
                            if let Some(w) = writer.as_mut() {
                                if let Err(e) = w.write_all(&bytes).await {
                                    warn!("Monitor {}: control write failed: {}", monitor_id, e);
                                } else {
                                    let _ = w.flush().await;
                                }
                            }
                        }
                        _ = idle_tick.tick(), if !primary => {
                            if reaper.reap(&source_for_task) {
                                return;
                            }
                        }
                        result = reader.next_event() => {
                    match result {
                        Ok(
                            SocketEvent::WorkerHello(_)
                            | SocketEvent::WorkerRates(_)
                            | SocketEvent::MonitorEvent(_)
                            | SocketEvent::CommandResponse(_),
                        ) if !primary => {
                            // The second stream's own connect and failure
                            // events. They say nothing about the monitor's
                            // capture, so they stay out of worker status
                            // and ingest.
                        }
                        Ok(SocketEvent::VideoParams { codec }) => {
                            video_codec = codec;
                            let mut codec_guard = source_for_task.codec.write().await;
                            if *codec_guard != codec {
                                *codec_guard = codec;
                                info!("Monitor {} video codec: {}", monitor_id, codec.as_str());
                            }
                        }
                        Ok(SocketEvent::AudioParams { codec }) => {
                            audio_codec = Some(codec);
                            if announced {
                                // Audio appeared after the initial handshake
                                // (e.g. zmc primed it later) — update.
                                let _ = stream_info_tx.send(Some(StreamInfo {
                                    video_codec,
                                    audio_codec,
                                }));
                            }
                        }
                        // Still on its way when it was turned off.
                        Ok(SocketEvent::Video(_) | SocketEvent::Audio(_)) if !want_media => {}
                        Ok(SocketEvent::Video(mut packet)) => {
                            packet.pipeline = *source_for_task.pipeline_tx.borrow();
                            if !announced {
                                announced = true;
                                let _ = stream_info_tx.send(Some(StreamInfo {
                                    video_codec,
                                    audio_codec,
                                }));
                            }

                            // --- Keyframe cache: assemble parameter sets +
                            // keyframe per the packet's codec ---
                            if let Some(cached) = keyframe_cache_builder.push(&packet) {
                                let _ = keyframe_cache_tx.send(Some(cached));
                                debug!("Updated keyframe cache for monitor {}", monitor_id);
                            }

                            // Broadcast the packet (ignore errors if no receivers)
                            if video_tx.send(packet).is_err() {
                                // No receivers - this is fine, just means no one is subscribed
                                debug!("No receivers for monitor {}", monitor_id);
                            }
                        }
                        Ok(SocketEvent::Audio(packet)) => {
                            if !announced {
                                announced = true;
                                let _ = stream_info_tx.send(Some(StreamInfo {
                                    video_codec,
                                    audio_codec,
                                }));
                            }
                            audio_packets.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            // No receivers is fine — nobody listening.
                            let _ = audio_tx.send(packet);
                        }
                        Ok(SocketEvent::WorkerHello(hello)) => {
                            info!(
                                "Monitor {}: zm-next worker hello (state {}, control protocol {})",
                                monitor_id, hello.state, hello.protocol.control
                            );
                            hello_seen.store(true, Ordering::Relaxed);
                            gets_media = Some(true);
                            let mut status = worker_status.entry(monitor_id).or_default();
                            let before = status.pipeline();
                            let change = status.apply_hello(monitor_id, &hello);
                            if status.pipeline() != before {
                                source_for_task.forget_pictures();
                            }
                            drop(status);
                            let _ = status_tx.send(change);
                            let _ = hello_tx.send(Some((conn_id, hello)));
                        }
                        Ok(SocketEvent::WorkerRates(rates)) => {
                            worker_status.entry(monitor_id).or_default().rates = rates;
                        }
                        Ok(SocketEvent::MonitorEvent(event)) if on_demand_detail(&event).is_some() => {
                            // An on-demand command result. It answers a request
                            // (ours or another client's) and is not activity, so
                            // it never reaches ingest: a "describe now" must not
                            // open or annotate an Event row.
                            commands.on_event(monitor_id, &event);
                        }
                        Ok(SocketEvent::MonitorEvent(event)) => {
                            // Worker status for the API and SSE. zmc's lifecycle
                            // codes count too: the same health, one model.
                            let mut status = worker_status.entry(monitor_id).or_default();
                            let before = status.pipeline();
                            let change = status.apply(monitor_id, &event);
                            // The last keyframe is the old pipeline's, and the new
                            // one may make no video at all.
                            if status.pipeline() != before {
                                source_for_task.forget_pictures();
                            }
                            drop(status);
                            if let Some(change) = change {
                                let _ = status_tx.send(change);
                            }
                            // Forward to DB ingest. `try_send` keeps the media
                            // reader non-blocking: if ingest is backed up or
                            // absent we drop the event rather than stall video.
                            // `reply` lets ingest answer on this connection.
                            if let Some(sink) = &event_sink {
                                if let Err(e) = sink.try_send(MonitorEventEnvelope {
                                    monitor_id,
                                    event,
                                    reply: control_reply.clone(),
                                }) {
                                    warn!(
                                        "Monitor {}: dropping EVENT, ingest sink unavailable: {}",
                                        monitor_id, e
                                    );
                                }
                            }
                        }
                        Ok(SocketEvent::CommandResponse(resp)) => {
                            debug!(
                                "Monitor {}: command response request_id={} ok={} {}",
                                monitor_id, resp.request_id, resp.ok, resp.message
                            );
                            commands.on_response(conn_id, &resp);
                        }
                        Err(SourceError::Timeout { .. }) => {
                            // Expected when no media is flowing (idle camera);
                            // STATS messages keep a healthy connection chatty.
                            debug!("Read timeout for monitor {}, continuing...", monitor_id);
                            continue;
                        }
                        Err(SourceError::Closed) => {
                            warn!(
                                "Stream socket closed for monitor {}, will reconnect...",
                                monitor_id
                            );
                            break; // Break inner loop to reconnect
                        }
                        Err(e) => {
                            error!(
                                "Error reading stream socket for monitor {}: {}",
                                monitor_id, e
                            );
                            tokio::time::sleep(Duration::from_millis(config.reconnect_delay_ms))
                                .await;
                            break; // Break inner loop to reconnect with fresh state
                        }
                    }
                        }
                    }
                }

                if hello_seen.load(Ordering::Relaxed) {
                    source_for_task.forget_pictures();
                }

                // Signal reconnecting before the delay
                *source_for_task.active.write().await = false;
                let _ = health_tx.send(ReaderHealth::Reconnecting);

                // Brief delay before reconnecting
                tokio::time::sleep(Duration::from_millis(config.reconnect_delay_ms)).await;
            }

            // Reached if the task is aborted — health_tx is dropped, signaling Stopped
        });

        *handle_guard = Some(handle);
    }

    /// Stop the reader for a monitor. A kept monitor's connection stays open
    /// for its events; only the media stops.
    pub async fn stop_reader(&self, monitor_id: u32) -> Result<(), RouterError> {
        let source = self
            .active_sources
            .get(&(monitor_id, SourceStream::Primary))
            .ok_or(RouterError::SourceNotAvailable(monitor_id))?
            .clone();

        source.media_wanted.send_replace(false);
        // The next viewer comes later.
        source.keyframe_cache_tx.send_replace(None);
        if self.kept.contains(&monitor_id) {
            info!(
                "Stopped media for monitor {}, still reading events",
                monitor_id
            );
            return Ok(());
        }

        let mut handle_guard = source.reader_handle.write().await;
        if let Some(handle) = handle_guard.take() {
            handle.abort();
            info!("Stopped reader for monitor {}", monitor_id);
        }

        *source.active.write().await = false;
        Ok(())
    }

    /// Remove a source completely
    pub async fn remove_source(&self, monitor_id: u32) -> Result<(), RouterError> {
        // Stop the reader first
        let key = (monitor_id, SourceStream::Primary);
        if self.active_sources.contains_key(&key) {
            self.stop_reader(monitor_id).await?;
        }

        if self.kept.contains(&monitor_id) {
            return Ok(());
        }
        self.active_sources.remove(&key);
        info!("Removed source for monitor {}", monitor_id);
        Ok(())
    }

    /// Subscribe to video packets for a monitor
    ///
    /// This is a convenience method that gets or creates the source and subscribes.
    pub async fn subscribe_video(
        &self,
        monitor_id: u32,
    ) -> Result<broadcast::Receiver<VideoPacket>, RouterError> {
        let source = self.get_source(monitor_id).await?;
        Ok(source.subscribe_video())
    }

    /// Subscribe to audio packets for a monitor
    pub async fn subscribe_audio(
        &self,
        monitor_id: u32,
    ) -> Result<broadcast::Receiver<AudioPacket>, RouterError> {
        let source = self.get_source(monitor_id).await?;
        Ok(source.subscribe_audio())
    }

    /// Check if a monitor's stream socket exists (without creating a source).
    ///
    /// The socket appears when zmc starts and survives camera reconnects.
    pub fn is_available(&self, monitor_id: u32) -> bool {
        self.socket_exists(monitor_id, SourceStream::Primary)
    }

    fn socket_exists(&self, monitor_id: u32, stream: SourceStream) -> bool {
        stream_socket_path(&self.config.zoneminder, monitor_id, stream).exists()
    }

    /// Start a fresh WebRTC startup profile for a monitor at offer time,
    /// recording whether the reader was hot and how long `get_source` took.
    pub fn record_webrtc_offer(
        &self,
        monitor_id: u32,
        warm_start: bool,
        get_source_ms: u64,
        offer_ms: u64,
    ) {
        self.webrtc_startup.insert(
            monitor_id,
            WebRtcStartupTiming {
                warm_start,
                get_source_ms: Some(get_source_ms),
                offer_ms: Some(offer_ms),
                ice_connected_ms: None,
                connected_ms: None,
                first_rtp_ms: None,
            },
        );
    }

    /// Record connect → ICE-connected (first usable candidate pair), only the
    /// first per session.
    pub fn record_webrtc_ice_connected(&self, monitor_id: u32, ice_connected_ms: u64) {
        if let Some(mut t) = self.webrtc_startup.get_mut(&monitor_id) {
            if t.ice_connected_ms.is_none() {
                t.ice_connected_ms = Some(ice_connected_ms);
            }
        }
    }

    /// Record connect → peer `Connected` (ICE+DTLS done), only the first per
    /// session.
    pub fn record_webrtc_connected(&self, monitor_id: u32, connected_ms: u64) {
        if let Some(mut t) = self.webrtc_startup.get_mut(&monitor_id) {
            if t.connected_ms.is_none() {
                t.connected_ms = Some(connected_ms);
            }
        }
    }

    /// Record the WS-connect → first-video-RTP time (only the first per session).
    pub fn record_webrtc_first_rtp(&self, monitor_id: u32, first_rtp_ms: u64) {
        if let Some(mut t) = self.webrtc_startup.get_mut(&monitor_id) {
            if t.first_rtp_ms.is_none() {
                t.first_rtp_ms = Some(first_rtp_ms);
            }
        }
    }

    /// The most-recent WebRTC startup profile for a monitor, if any.
    pub fn webrtc_startup(&self, monitor_id: u32) -> Option<WebRtcStartupTiming> {
        self.webrtc_startup.get(&monitor_id).map(|t| t.clone())
    }

    /// Whether a stream's reader is already hot: the source exists, its reader
    /// task is alive and it is getting media. Checked *before* `get_source` so
    /// the offer path can report whether it paid a reader spin-up.
    pub async fn is_reader_hot(&self, monitor_id: u32, stream: SourceStream) -> bool {
        let source = self
            .active_sources
            .get(&(monitor_id, stream))
            .map(|s| s.clone());
        match source {
            Some(source) => *source.media_wanted.borrow() && source.reader_alive().await,
            None => false,
        }
    }

    /// Whether the monitor's primary socket has a live reader, with or without
    /// media.
    async fn reader_alive(&self, monitor_id: u32) -> bool {
        match self.get_existing_source(monitor_id) {
            Some(source) => source.reader_alive().await,
            None => false,
        }
    }

    /// Ensure a monitor's reader is running, creating the source if needed.
    /// Idempotent; skips silently when the socket isn't present yet. Returns
    /// whether the reader is now (or already was) being kept warm.
    pub async fn ensure_warm(&self, monitor_id: u32) -> bool {
        if !self.is_available(monitor_id) {
            debug!("prewarm: monitor {monitor_id} socket not present yet; will retry");
            return false;
        }
        if let Err(e) = self.create_source(monitor_id).await {
            warn!("prewarm: create_source({monitor_id}) failed: {e}");
            return false;
        }
        if let Err(e) = self.start_reader(monitor_id).await {
            warn!("prewarm: start_reader({monitor_id}) failed: {e}");
            return false;
        }
        true
    }

    /// Make sure something reads the monitor's socket, for its events and status.
    /// Doesn't start media for a kept monitor, whose connection is open anyway.
    pub async fn ensure_connected(&self, monitor_id: u32) -> bool {
        if !self.kept.contains(&monitor_id) {
            return self.ensure_warm(monitor_id).await;
        }
        self.is_available(monitor_id) && self.reader_alive(monitor_id).await
    }

    /// Send an on-demand command (`snapshot_now`, `describe_now`) to a
    /// monitor's worker and wait up to `timeout` for its result EVENT's JSON
    /// detail. Starts the monitor's reader if it isn't running, and reuses its
    /// connection when it is.
    pub async fn send_command(
        &self,
        monitor_id: u32,
        command: serde_json::Value,
        timeout: Duration,
    ) -> Result<serde_json::Value, CommandError> {
        if !self.ensure_connected(monitor_id).await {
            return Err(CommandError::NotConnected(monitor_id));
        }
        let source = self
            .get_existing_source(monitor_id)
            .ok_or(CommandError::NotConnected(monitor_id))?;
        let mut control = source.control_rx.clone();
        let wait = timeout.min(COMMAND_CONNECT_WAIT);
        let (conn_id, reply) =
            match tokio::time::timeout(wait, control.wait_for(Option::is_some)).await {
                Ok(Ok(current)) => current.clone().expect("wait_for matched Some"),
                _ => return Err(CommandError::NotConnected(monitor_id)),
            };
        self.commands
            .request(monitor_id, conn_id, command, timeout, |json| {
                reply.send_command_json(json)
            })
            .await
    }

    /// Send a control command (`describe_plugins`, `configure`) whose result is
    /// the worker's Response. Needs a connection whose hello says it may control.
    pub async fn send_control(
        &self,
        monitor_id: u32,
        command: serde_json::Value,
        timeout: Duration,
    ) -> Result<serde_json::Value, CommandError> {
        if !self.ensure_connected(monitor_id).await {
            return Err(CommandError::NotConnected(monitor_id));
        }
        let source = self
            .get_existing_source(monitor_id)
            .ok_or(CommandError::NotConnected(monitor_id))?;
        let mut control = source.control_rx.clone();
        let wait = timeout.min(COMMAND_CONNECT_WAIT);
        let (conn_id, reply) =
            match tokio::time::timeout(wait, control.wait_for(Option::is_some)).await {
                Ok(Ok(current)) => current.clone().expect("wait_for matched Some"),
                _ => return Err(CommandError::NotConnected(monitor_id)),
            };
        self.commands
            .request_response(monitor_id, conn_id, command, timeout, |json| {
                reply.send_command_json(json)
            })
            .await
    }

    /// The monitor's current WorkerHello, if its connection sent one.
    pub fn worker_hello(&self, monitor_id: u32) -> Option<WorkerHello> {
        let source = self.get_existing_source(monitor_id)?;
        let hello = source.hello_rx.borrow().as_ref().map(|(_, h)| h.clone());
        hello
    }

    /// The hardware zm-next is built for here (`cuda`, `vaapi`, …), as one of its
    /// workers says. `None` when none that says so is connected.
    pub fn hw_backends(&self) -> Option<Vec<String>> {
        self.active_sources.iter().find_map(|source| {
            let hello = source.hello_rx.borrow();
            let backends = hello.as_ref()?.1.hw.get("backends")?.clone();
            serde_json::from_value(backends).ok()
        })
    }

    /// Wait up to `timeout` for the monitor's connection to send a hello.
    /// `None` means an older worker (or zmc) that never will.
    pub async fn wait_for_worker_hello(
        &self,
        monitor_id: u32,
        timeout: Duration,
    ) -> Option<WorkerHello> {
        if !self.ensure_connected(monitor_id).await {
            return None;
        }
        let mut rx = self.get_existing_source(monitor_id)?.hello_rx.clone();
        let hello = match tokio::time::timeout(timeout, rx.wait_for(Option::is_some)).await {
            Ok(Ok(current)) => current.as_ref().map(|(_, h)| h.clone()),
            _ => None,
        };
        hello
    }

    /// The monitor's WorkerHello, starting its reader if needed. A reader that
    /// was already running answers at once (it has seen the hello or never
    /// will); a reader started here gets up to `timeout` for the hello.
    pub async fn current_worker_hello(
        &self,
        monitor_id: u32,
        timeout: Duration,
    ) -> Option<WorkerHello> {
        if self.reader_alive(monitor_id).await {
            if let Some(source) = self.get_existing_source(monitor_id) {
                if *source.reader_health_rx.borrow() == ReaderHealth::Active {
                    return self.worker_hello(monitor_id);
                }
            }
        }
        self.wait_for_worker_hello(monitor_id, timeout).await
    }

    /// What is known about the monitor's worker, from hellos and status EVENTs.
    pub fn worker_status(&self, monitor_id: u32) -> Option<WorkerStatus> {
        self.worker_status.get(&monitor_id).map(|s| s.clone())
    }

    /// Every worker status change, as it happens.
    pub fn subscribe_worker_status(&self) -> broadcast::Receiver<StatusChange> {
        self.status_tx.subscribe()
    }

    /// Keep a connection open to each zm-next worker in `monitors`, so its events
    /// are read with nobody watching, and let go of any that is no longer listed.
    /// It asks for media only while something else does. Safe to call again: it
    /// restarts a reader that died.
    pub async fn keep_events_for(&self, monitors: &[u32]) {
        let dropped: Vec<u32> = self
            .kept
            .iter()
            .map(|id| *id)
            .filter(|id| !monitors.contains(id))
            .collect();
        for monitor_id in dropped {
            self.kept.remove(&monitor_id);
            let watched = self
                .get_existing_source(monitor_id)
                .is_some_and(|s| *s.media_wanted.borrow());
            if !watched {
                let _ = self.stop_reader(monitor_id).await;
            }
        }
        for &monitor_id in monitors {
            self.kept.insert(monitor_id);
            // Not `create_source`: the worker's socket may not be there yet.
            let source = self
                .active_sources
                .entry((monitor_id, SourceStream::Primary))
                .or_insert_with(|| Arc::new(MonitorSource::new(monitor_id, SourceStream::Primary)))
                .clone();
            self.spawn_reader(&source).await;
        }
    }

    /// Spawn the warm-keeper: every `interval` it re-ensures each monitor in
    /// `monitors` has a live reader (restarting any stopped by the HLS reaper or
    /// a crash, and starting them once their socket appears). This keeps the
    /// keyframe cache hot so the first viewer skips cold spin-up. A `Weak` ref
    /// lets the task exit when the router is dropped. No-op when the list is
    /// empty or `interval` is zero.
    pub fn spawn_prewarm_task(self: &Arc<Self>, monitors: Vec<u32>, interval: Duration) {
        if monitors.is_empty() || interval.is_zero() {
            info!("source pre-warming disabled");
            return;
        }
        info!(
            "source pre-warming enabled for monitors {:?} (every {:?})",
            monitors, interval
        );
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                let Some(router) = weak.upgrade() else { break };
                for &monitor_id in &monitors {
                    router.ensure_warm(monitor_id).await;
                }
                // Release the strong ref before sleeping so it never pins the
                // router across the interval.
                drop(router);
            }
        });
    }

    /// Get the list of active monitor IDs
    pub fn active_monitor_ids(&self) -> Vec<u32> {
        let mut ids: Vec<u32> = self
            .active_sources
            .iter()
            .map(|entry| entry.key().0)
            .collect();
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    /// Get the number of active sources
    pub fn active_source_count(&self) -> usize {
        self.active_sources.len()
    }

    /// Get statistics for all active sources
    pub async fn stats(&self) -> Vec<SourceStats> {
        let mut stats = Vec::new();

        for entry in self.active_sources.iter() {
            stats.push(Self::source_stats(entry.value()).await);
        }

        stats
    }

    /// Get statistics for a specific monitor
    pub async fn get_source_stats(&self, monitor_id: u32) -> Option<SourceStats> {
        let source = self.get_existing_source(monitor_id)?;
        Some(Self::source_stats(&source).await)
    }

    async fn source_stats(source: &MonitorSource) -> SourceStats {
        SourceStats {
            monitor_id: source.monitor_id,
            stream: source.stream,
            codec: source.codec().await,
            active: source.is_active().await,
            video_subscribers: source.video_subscriber_count(),
            audio_subscribers: source.audio_subscriber_count(),
            has_audio: source.has_audio(),
            audio_packets: source.audio_packet_count(),
        }
    }
}

impl Default for SourceRouter {
    fn default() -> Self {
        Self::new()
    }
}

/// Statistics for a single source
#[derive(Debug, Clone, serde::Serialize)]
pub struct SourceStats {
    pub monitor_id: u32,
    /// Which of the monitor's streams this source reads
    pub stream: SourceStream,
    pub codec: VideoCodec,
    pub active: bool,
    pub video_subscribers: usize,
    pub audio_subscribers: usize,
    pub has_audio: bool,
    /// Audio packets read since the source was created
    pub audio_packets: u64,
}

#[cfg(test)]
mod tests {
    use super::super::protocol::test_encode::*;
    use super::super::protocol::FLAG_KEYFRAME;
    use super::super::stream_socket::test_support::*;
    use super::*;

    #[test]
    fn test_router_config_default() {
        let config = RouterConfig::default();
        assert!(config.auto_start);
        assert_eq!(config.channel_capacity, 100);
        assert_eq!(config.max_active_sources, 50);
    }

    #[test]
    fn test_router_creation() {
        let router = SourceRouter::new();
        assert_eq!(router.active_source_count(), 0);
        assert!(router.active_monitor_ids().is_empty());
    }

    #[test]
    fn test_monitor_source_creation() {
        let source = MonitorSource::new(1, SourceStream::Primary);
        assert_eq!(source.monitor_id(), 1);
        // Audio presence is unknown until the socket handshake completes.
        assert!(!source.has_audio());
        assert!(source.stream_info().is_none());
        assert_eq!(source.video_subscriber_count(), 0);
    }

    #[tokio::test]
    async fn test_monitor_source_initial_state() {
        let source = MonitorSource::new(1, SourceStream::Primary);
        assert!(!source.is_active().await);
        assert_eq!(source.codec().await, VideoCodec::Unknown);
    }

    #[test]
    fn test_is_available_nonexistent() {
        let router = SourceRouter::new();
        // This will return false for a non-existent monitor
        // since the stream socket won't exist
        assert!(!router.is_available(99999));
    }

    #[test]
    fn webrtc_startup_timing_records_phases() {
        let router = SourceRouter::new();
        assert!(router.webrtc_startup(3).is_none(), "no session yet");

        // A new session records warm flag + get_source/offer, clearing later phases.
        router.record_webrtc_offer(3, true, 5, 120);
        let t = router.webrtc_startup(3).unwrap();
        assert!(t.warm_start);
        assert_eq!(t.get_source_ms, Some(5));
        assert_eq!(t.offer_ms, Some(120));
        assert_eq!(t.ice_connected_ms, None);
        assert_eq!(t.connected_ms, None);
        assert_eq!(t.first_rtp_ms, None);

        // ICE-connected, Connected + first RTP are each recorded once; later
        // calls don't clobber.
        router.record_webrtc_ice_connected(3, 140);
        router.record_webrtc_ice_connected(3, 9999);
        router.record_webrtc_connected(3, 1240);
        router.record_webrtc_connected(3, 9999);
        router.record_webrtc_first_rtp(3, 1300);
        router.record_webrtc_first_rtp(3, 9999);
        let t = router.webrtc_startup(3).unwrap();
        assert_eq!(t.ice_connected_ms, Some(140));
        assert_eq!(t.connected_ms, Some(1240));
        assert_eq!(t.first_rtp_ms, Some(1300));

        // A fresh session resets the whole profile.
        router.record_webrtc_offer(3, false, 2100, 2130);
        let t = router.webrtc_startup(3).unwrap();
        assert!(!t.warm_start);
        assert_eq!(t.get_source_ms, Some(2100));
        assert_eq!(t.ice_connected_ms, None);
        assert_eq!(t.connected_ms, None);
        assert_eq!(t.first_rtp_ms, None);
    }

    #[test]
    fn test_monitor_source_cached_keyframe_initially_none() {
        let source = MonitorSource::new(1, SourceStream::Primary);
        assert!(source.cached_keyframe().is_none());
    }

    fn h264_packet(nal_byte: u8, payload: &[u8]) -> VideoPacket {
        let mut data = vec![0x00, 0x00, 0x00, 0x01, nal_byte];
        data.extend_from_slice(payload);
        VideoPacket {
            pipeline: 0,
            monitor_id: 1,
            timestamp_us: 100,
            data,
            is_keyframe: (nal_byte & 0x1F) == 5,
            codec: VideoCodec::H264,
        }
    }

    fn h265_packet(nal_type: u8, payload: &[u8]) -> VideoPacket {
        let mut data = vec![0x00, 0x00, 0x00, 0x01, nal_type << 1, 0x01];
        data.extend_from_slice(payload);
        VideoPacket {
            pipeline: 0,
            monitor_id: 1,
            timestamp_us: 100,
            data,
            is_keyframe: (16..=21).contains(&nal_type),
            codec: VideoCodec::H265,
        }
    }

    #[test]
    fn test_keyframe_cache_builder_h264_assembles_on_idr() {
        let mut builder = KeyframeCacheBuilder::default();

        // SPS (Main 5.1), PPS — no cache yet
        assert!(builder
            .push(&h264_packet(0x67, &[0x4D, 0x00, 0x33]))
            .is_none());
        assert!(builder.push(&h264_packet(0x68, &[0xCE, 0x3C])).is_none());
        // P-slice does not assemble
        assert!(builder.push(&h264_packet(0x41, &[0x9A])).is_none());

        // IDR assembles SPS+PPS+IDR
        let ck = builder
            .push(&h264_packet(0x65, &[0x88, 0x84]))
            .expect("cache entry on IDR");
        assert_eq!(ck.codec, VideoCodec::H264);
        assert_eq!(ck.profile_level_id, "4d0033");
        assert_eq!(ck.timestamp_us, 100);
        let starts = ck
            .keyframe_au
            .windows(4)
            .filter(|w| w == &[0, 0, 0, 1])
            .count();
        assert_eq!(starts, 3, "SPS+PPS+IDR expected in keyframe AU");
    }

    #[test]
    fn test_keyframe_cache_builder_h264_requires_sps_and_pps() {
        let mut builder = KeyframeCacheBuilder::default();
        // IDR with no parameter sets seen — nothing to cache
        assert!(builder.push(&h264_packet(0x65, &[0x88])).is_none());
        // Only SPS — still nothing
        assert!(builder
            .push(&h264_packet(0x67, &[0x4D, 0x00, 0x33]))
            .is_none());
        assert!(builder.push(&h264_packet(0x65, &[0x88])).is_none());
    }

    #[test]
    fn test_keyframe_cache_builder_h265_assembles_on_irap() {
        let mut builder = KeyframeCacheBuilder::default();

        // VPS (32), SPS (33), PPS (34)
        assert!(builder.push(&h265_packet(32, &[0x0C, 0x01])).is_none());
        assert!(builder.push(&h265_packet(33, &[0x01, 0x01])).is_none());
        assert!(builder.push(&h265_packet(34, &[0xC1, 0x62])).is_none());
        // TRAIL_R does not assemble
        assert!(builder.push(&h265_packet(1, &[0x9A])).is_none());

        // IDR_W_RADL (19) assembles VPS+SPS+PPS+IDR
        let ck = builder
            .push(&h265_packet(19, &[0x88]))
            .expect("cache entry on IRAP");
        assert_eq!(ck.codec, VideoCodec::H265);
        // profile_level_id is an H.264 SDP concept; empty for H.265
        assert!(ck.profile_level_id.is_empty());
        let starts = ck
            .keyframe_au
            .windows(4)
            .filter(|w| w == &[0, 0, 0, 1])
            .count();
        assert_eq!(starts, 4, "VPS+SPS+PPS+IDR expected in keyframe AU");
        // VPS must come first — the decoder cannot init without it
        assert_eq!((ck.keyframe_au[4] >> 1) & 0x3F, 32);
    }

    #[test]
    fn test_keyframe_cache_builder_h265_requires_vps() {
        let mut builder = KeyframeCacheBuilder::default();
        // SPS + PPS but no VPS — IRAP must not assemble a cache entry
        assert!(builder.push(&h265_packet(33, &[0x01])).is_none());
        assert!(builder.push(&h265_packet(34, &[0xC1])).is_none());
        assert!(builder.push(&h265_packet(19, &[0x88])).is_none());

        // VPS arrives; next IRAP assembles
        assert!(builder.push(&h265_packet(32, &[0x0C])).is_none());
        assert!(builder.push(&h265_packet(19, &[0x88])).is_some());
    }

    #[test]
    fn test_keyframe_cache_builder_h265_cra_assembles() {
        // CRA (21) is an IRAP — a valid stream entry point worth caching.
        let mut builder = KeyframeCacheBuilder::default();
        assert!(builder.push(&h265_packet(32, &[0x0C])).is_none());
        assert!(builder.push(&h265_packet(33, &[0x01])).is_none());
        assert!(builder.push(&h265_packet(34, &[0xC1])).is_none());
        assert!(builder.push(&h265_packet(21, &[0x88])).is_some());
    }

    #[test]
    fn test_cached_keyframe_populated_via_watch() {
        let source = MonitorSource::new(1, SourceStream::Primary);

        // Initially empty
        assert!(source.cached_keyframe().is_none());

        // Simulate the reader task populating the cache
        let cached = CachedKeyframe {
            pipeline: 0,
            sps: vec![0x00, 0x00, 0x00, 0x01, 0x67, 0x4D, 0x00, 0x33],
            pps: vec![0x00, 0x00, 0x00, 0x01, 0x68, 0xCE, 0x3C, 0x80],
            keyframe_au: vec![
                0x00, 0x00, 0x00, 0x01, 0x67, 0x4D, 0x00, 0x33, // SPS
                0x00, 0x00, 0x00, 0x01, 0x68, 0xCE, 0x3C, 0x80, // PPS
                0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x00, // IDR
            ],
            profile_level_id: "4d0033".to_string(),
            codec: VideoCodec::H264,
            timestamp_us: 12345,
        };
        let _ = source.keyframe_cache_tx.send(Some(cached));

        // Now cached_keyframe() should return the data
        let result = source.cached_keyframe();
        assert!(result.is_some());
        let ck = result.unwrap();
        assert_eq!(ck.profile_level_id, "4d0033");
        assert_eq!(ck.codec, VideoCodec::H264);
        assert_eq!(ck.timestamp_us, 12345);
        assert_eq!(ck.sps[4] & 0x1F, 7); // SPS NAL type
        assert_eq!(ck.pps[4] & 0x1F, 8); // PPS NAL type
    }

    #[test]
    fn test_subscribe_keyframe_cache_receives_updates() {
        let source = MonitorSource::new(1, SourceStream::Primary);
        let rx = source.subscribe_keyframe_cache();

        // Initially None
        assert!(rx.borrow().is_none());

        // Send a cached keyframe
        let cached = CachedKeyframe {
            pipeline: 0,
            sps: vec![0x00, 0x00, 0x00, 0x01, 0x67, 0x4D, 0x00, 0x33],
            pps: vec![0x00, 0x00, 0x00, 0x01, 0x68, 0xCE, 0x3C, 0x80],
            keyframe_au: vec![0x00, 0x00, 0x00, 0x01, 0x65, 0x88],
            profile_level_id: "4d0033".to_string(),
            codec: VideoCodec::H264,
            timestamp_us: 0,
        };
        let _ = source.keyframe_cache_tx.send(Some(cached));

        // Subscriber should see the update
        assert!(rx.borrow().is_some());
        assert_eq!(rx.borrow().as_ref().unwrap().profile_level_id, "4d0033");
    }

    /// Poll `is_active()` until it reaches `want`, or panic after ~2s.
    async fn await_active(router: &SourceRouter, monitor_id: u32, want: bool) {
        for _ in 0..200 {
            if let Some(source) = router.get_existing_source(monitor_id) {
                if source.is_active().await == want {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("monitor {monitor_id} reader never reached active={want}");
    }

    fn test_zm_config(dir: &std::path::Path) -> ZoneMinderConfig {
        ZoneMinderConfig {
            socks_path: dir.to_string_lossy().into_owned(),
            ..ZoneMinderConfig::default()
        }
    }

    const SPS: &[u8] = &[0x00, 0x00, 0x00, 0x01, 0x67, 0x4D, 0x00, 0x33];
    const PPS: &[u8] = &[0x00, 0x00, 0x00, 0x01, 0x68, 0xCE, 0x3C, 0x80];

    fn h264_extradata() -> Vec<u8> {
        let mut e = SPS.to_vec();
        e.extend_from_slice(PPS);
        e
    }

    /// A canned zmc connect script: video HELLO (+ optional audio HELLO),
    /// then a keyframe AU.
    fn connect_script(with_audio: bool) -> Vec<u8> {
        let mut script = Vec::new();
        script.extend_from_slice(&encode_message(
            0x01,
            0,
            0,
            0,
            0,
            0,
            &hello_payload(h264_codec_id(), &h264_extradata()),
        ));
        if with_audio {
            script.extend_from_slice(&encode_message(
                0x01,
                1,
                0,
                0,
                0,
                0,
                &hello_payload(aac_codec_id(), &[0x14, 0x08]),
            ));
        }
        script.extend_from_slice(&encode_message(
            0x03,
            0,
            FLAG_KEYFRAME,
            0,
            0,
            1_000_000,
            &[0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x00],
        ));
        if with_audio {
            script.extend_from_slice(&encode_message(
                0x02,
                1,
                0,
                0,
                0,
                1_020_000,
                &[0x21, 0x1B, 0x55],
            ));
        }
        script
    }

    /// Regression test: a source can outlive its reader task. `stop_reader`
    /// aborts the reader but leaves the `MonitorSource` registered, so a
    /// later `get_source` must restart the reader instead of handing back a
    /// source whose broadcast channel has no producer (subscribers of such a
    /// source hang forever — the channel never closes while the `Sender`
    /// lives). This is the bug that froze WebRTC after the first keyframe.
    #[tokio::test]
    async fn test_get_source_restarts_dead_reader() {
        let dir = test_sock_dir("router_restart");
        let server = spawn_fake_zmc(dir.join("stream_7.sock"), connect_script(false), false);

        let router = SourceRouter::from_zoneminder_config(test_zm_config(&dir));

        // First acquisition creates the source and starts the reader.
        router
            .get_source(7)
            .await
            .expect("first get_source should succeed");
        await_active(&router, 7, true).await;

        // Simulate a session ending: the reader is aborted but the source
        // stays registered in `active_sources`.
        router
            .stop_reader(7)
            .await
            .expect("stop_reader should succeed");
        await_active(&router, 7, false).await;

        // Re-acquiring the existing source must bring the reader back to
        // life — not hand back a source with a dead broadcast channel.
        router
            .get_source(7)
            .await
            .expect("second get_source should succeed");
        await_active(&router, 7, true).await;

        let _ = router.stop_reader(7).await;
        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ensure_warm_starts_reader_only_when_socket_present() {
        let dir = test_sock_dir("router_ensure_warm");
        let router = SourceRouter::from_zoneminder_config(test_zm_config(&dir));

        // No socket yet → warming is a no-op (the camera/zmc isn't up).
        assert!(
            !router.ensure_warm(7).await,
            "no socket present → not warmed"
        );

        // Socket appears → warming starts the reader, and is idempotent.
        let server = spawn_fake_zmc(dir.join("stream_7.sock"), connect_script(false), false);
        assert!(router.ensure_warm(7).await, "socket present → warmed");
        await_active(&router, 7, true).await;
        assert!(router.ensure_warm(7).await, "second call keeps it warm");

        let _ = router.stop_reader(7).await;
        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn prewarm_task_brings_reader_up() {
        let dir = test_sock_dir("router_prewarm_task");
        let server = spawn_fake_zmc(dir.join("stream_5.sock"), connect_script(false), false);
        let router = Arc::new(SourceRouter::from_zoneminder_config(test_zm_config(&dir)));

        // The warm-keeper's first tick fires immediately and starts the reader.
        router.spawn_prewarm_task(vec![5], Duration::from_millis(50));
        await_active(&router, 5, true).await;

        let _ = router.stop_reader(5).await;
        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// End-to-end: a fake zmc with video + audio streams. The reader task
    /// publishes stream info from the handshake, broadcasts ADTS-framed
    /// audio, and populates the keyframe cache from the keyframe message.
    #[tokio::test]
    async fn test_reader_broadcasts_av_and_announces_topology() {
        let dir = test_sock_dir("router_av");
        let server = spawn_fake_zmc(dir.join("stream_8.sock"), connect_script(true), false);

        let router = SourceRouter::from_zoneminder_config(test_zm_config(&dir));
        let source = router.create_source(8).await.expect("create_source");

        // Subscribe BEFORE starting the reader so nothing is missed.
        let mut video_rx = source.subscribe_video();
        let mut audio_rx = source.subscribe_audio();
        router.start_reader(8).await.expect("start_reader");

        // The handshake reveals the topology.
        let info = source
            .wait_for_stream_info(Duration::from_secs(5))
            .await
            .expect("stream info within 5s");
        assert_eq!(info.video_codec, VideoCodec::H264);
        assert_eq!(info.audio_codec, Some(AudioCodec::Aac));
        assert!(source.has_audio());

        // Video packets flow (extradata SPS/PPS prepended to the keyframe).
        let first = tokio::time::timeout(Duration::from_secs(5), video_rx.recv())
            .await
            .expect("video packet within 5s")
            .expect("video channel alive");
        assert_eq!(first.monitor_id, 8);
        assert_eq!(first.codec, VideoCodec::H264);

        // Audio is ADTS-framed from the HELLO's ASC.
        let audio = tokio::time::timeout(Duration::from_secs(5), audio_rx.recv())
            .await
            .expect("audio packet within 5s")
            .expect("audio channel alive");
        assert_eq!(audio.codec, AudioCodec::Aac);
        assert!(super::super::media::AdtsHeader::parse(&audio.data).is_some());
        assert_eq!(audio.timestamp_us, 20_000); // 20ms after the video keyframe
        assert!(source.audio_packet_count() >= 1);

        // The keyframe message populated the cache (SPS+PPS+IDR).
        for _ in 0..200 {
            if source.cached_keyframe().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let ck = source.cached_keyframe().expect("keyframe cache populated");
        assert_eq!(ck.codec, VideoCodec::H264);
        assert_eq!(ck.profile_level_id, "4d0033");

        let _ = router.stop_reader(8).await;
        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The id-assignment handshake round-trips over a real socket: the worker
    /// emits a recording_opening EVENT, the consumer replies via the EVENT
    /// envelope, and the reply lands back on the same connection as a 0x11
    /// Command — exercising the reader's write half and ControlReply encoding.
    #[tokio::test]
    async fn test_control_reply_round_trips_to_worker() {
        use super::super::protocol::{
            parse_header, EVENT_RECORDING_OPENING, HEADER_SIZE, MSG_TYPE_COMMAND,
        };
        use super::super::stream_socket::test_support::spawn_fake_zmc_capturing;

        let dir = test_sock_dir("router_control");
        // Script: video HELLO, then a recording_opening EVENT on the monitor
        // stream carrying a clip_token.
        let mut script = encode_message(
            0x01,
            0,
            0,
            0,
            0,
            0,
            &hello_payload(h264_codec_id(), &h264_extradata()),
        );
        let opening = event_payload(
            EVENT_RECORDING_OPENING,
            &tlv(0x10, br#"{"clip_token":"tok-1"}"#),
        );
        script.extend_from_slice(&encode_message(0x06, 2, 0, 0, 0, 0, &opening));
        let (server, mut captured) = spawn_fake_zmc_capturing(dir.join("stream_20.sock"), script);

        let mut router = SourceRouter::from_zoneminder_config(test_zm_config(&dir));
        let (ev_tx, mut ev_rx) = mpsc::channel(8);
        router.set_event_sink(ev_tx);
        router.get_source(20).await.expect("get_source");

        // Receive the EVENT envelope and reply on its connection.
        let env = tokio::time::timeout(Duration::from_secs(5), ev_rx.recv())
            .await
            .expect("event within 5s")
            .expect("envelope");
        assert_eq!(env.monitor_id, 20);
        assert_eq!(env.event.code, EVENT_RECORDING_OPENING);
        assert!(env
            .reply
            .send_command_json(r#"{"cmd":"assign_recording","event_id":42}"#));

        // The worker reads the reply: a 0x11 Command framing our JSON.
        let mut buf = Vec::new();
        for _ in 0..50 {
            if let Ok(Some(chunk)) =
                tokio::time::timeout(Duration::from_millis(200), captured.recv()).await
            {
                buf.extend_from_slice(&chunk);
                if buf.len() >= HEADER_SIZE {
                    break;
                }
            }
        }
        let header = parse_header(buf[..HEADER_SIZE].try_into().unwrap()).expect("valid header");
        assert_eq!(header.msg_type, MSG_TYPE_COMMAND);
        assert_eq!(header.stream, 2); // Monitor
        let payload = &buf[HEADER_SIZE..HEADER_SIZE + header.payload_len];
        let json: serde_json::Value = serde_json::from_slice(payload).expect("json payload");
        assert_eq!(json["cmd"], "assign_recording");
        assert_eq!(json["event_id"], 42);

        let _ = router.stop_reader(20).await;
        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A router whose secondary waits are short enough to test.
    fn secondary_router(dir: &std::path::Path) -> SourceRouter {
        SourceRouter::with_config(RouterConfig {
            secondary_open_wait: Duration::from_millis(300),
            secondary_idle_grace: Duration::from_millis(100),
            ..RouterConfig::from_zoneminder(test_zm_config(dir))
        })
    }

    /// The secondary script carries audio and the primary doesn't, so audio
    /// on the source proves which socket the reader connected to.
    #[tokio::test]
    async fn acquire_secondary_reads_the_secondary_socket() {
        let dir = test_sock_dir("rt_sec");
        let primary = spawn_fake_zmc(dir.join("stream_7.sock"), connect_script(false), false);
        let secondary = spawn_fake_zmc(
            dir.join("stream_7_secondary.sock"),
            connect_script(true),
            false,
        );
        let router = secondary_router(&dir);

        assert_eq!(
            router.resolve(7, SourceStream::Secondary),
            SourceStream::Secondary
        );
        let source = router
            .acquire(7, SourceStream::Secondary)
            .await
            .expect("acquire");
        assert_eq!(source.stream(), SourceStream::Secondary);
        assert!(source.has_audio(), "read from the secondary socket");
        assert!(router.is_reader_hot(7, SourceStream::Secondary).await);
        assert!(
            router.get_existing_source(7).is_none(),
            "a secondary viewer doesn't start the primary reader"
        );
        let stats = router.stats().await;
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].stream, SourceStream::Secondary);

        primary.abort();
        secondary.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A monitor without a SecondPath has no secondary socket.
    #[tokio::test]
    async fn acquire_secondary_falls_back_when_the_socket_is_missing() {
        let dir = test_sock_dir("rt_sec_none");
        let primary = spawn_fake_zmc(dir.join("stream_7.sock"), connect_script(false), false);
        let router = secondary_router(&dir);

        assert_eq!(
            router.resolve(7, SourceStream::Secondary),
            SourceStream::Primary
        );
        let source = router
            .acquire(7, SourceStream::Secondary)
            .await
            .expect("acquire");
        assert_eq!(source.stream(), SourceStream::Primary);

        let _ = router.stop_reader(7).await;
        primary.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// zmc serves the socket but the camera's second stream never opens, so
    /// no HELLO arrives. The viewer gets the primary after the wait.
    #[tokio::test]
    async fn acquire_secondary_falls_back_when_the_stream_never_opens() {
        let dir = test_sock_dir("rt_sec_dead");
        let primary = spawn_fake_zmc(dir.join("stream_7.sock"), connect_script(false), false);
        let secondary = spawn_fake_zmc(dir.join("stream_7_secondary.sock"), Vec::new(), false);
        let router = secondary_router(&dir);

        let source = router
            .acquire(7, SourceStream::Secondary)
            .await
            .expect("acquire");
        assert_eq!(source.stream(), SourceStream::Primary);

        let _ = router.stop_reader(7).await;
        primary.abort();
        secondary.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The secondary socket's events describe the second stream alone. One
    /// that reached ingest or worker status would read as the monitor's.
    #[tokio::test]
    async fn secondary_events_stay_out_of_ingest_and_worker_status() {
        use super::super::protocol::EVENT_RECORDING_OPENING;

        let dir = test_sock_dir("rt_sec_ev");
        let mut script = encode_message(
            0x01,
            0,
            0,
            0,
            0,
            0,
            &hello_payload(h264_codec_id(), &h264_extradata()),
        );
        let event = event_payload(
            EVENT_RECORDING_OPENING,
            &tlv(0x10, br#"{"clip_token":"t"}"#),
        );
        script.extend_from_slice(&encode_message(0x06, 2, 0, 0, 0, 0, &event));
        script.extend_from_slice(&encode_message(
            0x03,
            0,
            FLAG_KEYFRAME,
            0,
            0,
            1_000_000,
            &[0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x00],
        ));
        let secondary = spawn_fake_zmc(dir.join("stream_20_secondary.sock"), script, false);

        let mut router = secondary_router(&dir);
        let (ev_tx, mut ev_rx) = mpsc::channel(8);
        router.set_event_sink(ev_tx);

        // The keyframe follows the event, so once the stream has opened the
        // reader has already dealt with the event.
        let source = router
            .acquire(20, SourceStream::Secondary)
            .await
            .expect("acquire");
        assert_eq!(source.stream(), SourceStream::Secondary);
        assert!(ev_rx.try_recv().is_err(), "no event reaches ingest");
        assert!(router.worker_status(20).is_none());

        secondary.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// zmc keeps the camera's second stream open while a consumer is
    /// connected. The reader has to disconnect once nobody watches.
    #[tokio::test]
    async fn an_unused_secondary_reader_disconnects() {
        use crate::util::uds::UnixListener;
        use tokio::io::AsyncReadExt;

        let dir = test_sock_dir("rt_sec_idle");
        let listener = UnixListener::bind(dir.join("stream_7_secondary.sock")).expect("bind");
        let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();
        let script = connect_script(false);
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept");
            stream.write_all(&script).await.expect("write");
            let mut buf = [0u8; 64];
            while matches!(stream.read(&mut buf).await, Ok(n) if n > 0) {}
            let _ = closed_tx.send(());
            std::future::pending::<()>().await;
        });
        let router = secondary_router(&dir);

        let source = router
            .acquire(7, SourceStream::Secondary)
            .await
            .expect("acquire");
        let rx = source.subscribe_video();
        drop(source);
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(
            router.is_reader_hot(7, SourceStream::Secondary).await,
            "a subscribed source keeps its reader"
        );

        drop(rx);
        tokio::time::timeout(Duration::from_secs(5), closed_rx)
            .await
            .expect("the reader disconnects")
            .expect("server saw the close");
        assert!(router.stats().await.is_empty(), "the source is gone");

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Only the secondary reader stops when idle. The primary keeps running
    /// for events and commands.
    #[tokio::test]
    async fn an_unused_primary_reader_keeps_running() {
        let dir = test_sock_dir("rt_pri_idle");
        let primary = spawn_fake_zmc(dir.join("stream_7.sock"), connect_script(false), false);
        let router = secondary_router(&dir);

        drop(
            router
                .acquire(7, SourceStream::Primary)
                .await
                .expect("acquire"),
        );
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(router.is_reader_hot(7, SourceStream::Primary).await);

        let _ = router.stop_reader(7).await;
        primary.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// How a scripted fake worker answers the first command it reads.
    #[derive(Clone, Copy)]
    enum WorkerAnswer {
        /// Result EVENT first, then the Response (the order zm-next often uses).
        ResultThenResponse,
        /// Close the connection without answering (worker restart).
        Hangup,
    }

    /// A fake zm-next worker: sends a video HELLO, reads one `0x11 Command`,
    /// and answers it as `answer` says. Also emits a routine detection EVENT
    /// after the result, so tests can check what reaches ingest.
    fn spawn_fake_worker(
        path: std::path::PathBuf,
        answer: WorkerAnswer,
    ) -> tokio::task::JoinHandle<()> {
        use super::super::protocol::{
            parse_header, EVENT_DETECTION, EVENT_SNAPSHOT_SAVED, HEADER_SIZE,
        };
        use tokio::io::AsyncReadExt;

        let listener = crate::util::uds::UnixListener::bind(&path).expect("bind fake worker");
        tokio::spawn(async move {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let hello = encode_message(
                0x01,
                0,
                0,
                0,
                0,
                0,
                &hello_payload(h264_codec_id(), &h264_extradata()),
            );
            stream.write_all(&hello).await.unwrap();

            let mut head = [0u8; HEADER_SIZE];
            stream.read_exact(&mut head).await.unwrap();
            let header = parse_header(&head).unwrap();
            assert_eq!(header.msg_type, 0x11);
            let mut body = vec![0u8; header.payload_len];
            stream.read_exact(&mut body).await.unwrap();
            let cmd: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let request_id = cmd["request_id"].as_u64().unwrap();

            match answer {
                WorkerAnswer::Hangup => {}
                WorkerAnswer::ResultThenResponse => {
                    let detail = serde_json::json!({
                        "event": "EventSnapshot", "path": "/snaps/a.jpg",
                        "request_id": request_id, "on_demand": true, "ok": true,
                    });
                    let result = event_payload(
                        EVENT_SNAPSHOT_SAVED,
                        &tlv(0x10, detail.to_string().as_bytes()),
                    );
                    stream
                        .write_all(&encode_message(0x06, 2, 0, 0, 0, 0, &result))
                        .await
                        .unwrap();
                    let resp = serde_json::json!({
                        "request_id": request_id, "ok": true, "message": "dispatched", "data": "",
                    });
                    stream
                        .write_all(&encode_message(
                            0x12,
                            2,
                            0,
                            0,
                            0,
                            0,
                            resp.to_string().as_bytes(),
                        ))
                        .await
                        .unwrap();
                    let detection =
                        event_payload(EVENT_DETECTION, &tlv(0x10, br#"{"objects":[]}"#));
                    stream
                        .write_all(&encode_message(0x06, 2, 0, 1, 0, 0, &detection))
                        .await
                        .unwrap();
                    // Hold the connection until the client leaves.
                    let mut sink = [0u8; 64];
                    while let Ok(n) = stream.read(&mut sink).await {
                        if n == 0 {
                            break;
                        }
                    }
                }
            }
        })
    }

    /// A command sent through the router reaches the worker on the monitor's
    /// connection and resolves on its result EVENT, which arrives before the
    /// Response. The result is kept away from ingest; routine events are not.
    #[tokio::test]
    async fn send_command_resolves_on_result_and_skips_ingest() {
        use super::super::protocol::EVENT_DETECTION;

        let dir = test_sock_dir("router_command");
        let server =
            spawn_fake_worker(dir.join("stream_30.sock"), WorkerAnswer::ResultThenResponse);

        let mut router = SourceRouter::from_zoneminder_config(test_zm_config(&dir));
        let (ev_tx, mut ev_rx) = mpsc::channel(8);
        router.set_event_sink(ev_tx);

        // No reader is running yet: send_command must start one.
        let detail = router
            .send_command(
                30,
                serde_json::json!({"cmd": "snapshot_now"}),
                Duration::from_secs(5),
            )
            .await
            .expect("command resolves");
        assert_eq!(detail["path"], "/snaps/a.jpg");

        // Ingest sees the routine detection but never the on-demand result.
        let env = tokio::time::timeout(Duration::from_secs(5), ev_rx.recv())
            .await
            .expect("event within 5s")
            .expect("envelope");
        assert_eq!(env.event.code, EVENT_DETECTION);

        let _ = router.stop_reader(30).await;
        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn send_command_fails_when_worker_drops_the_connection() {
        let dir = test_sock_dir("router_command_hangup");
        let server = spawn_fake_worker(dir.join("stream_31.sock"), WorkerAnswer::Hangup);
        let router = SourceRouter::from_zoneminder_config(test_zm_config(&dir));

        let started = std::time::Instant::now();
        let outcome = router
            .send_command(
                31,
                serde_json::json!({"cmd": "describe_now"}),
                Duration::from_secs(30),
            )
            .await;
        assert_eq!(outcome, Err(CommandError::Disconnected));
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "a dropped connection must fail fast, not wait out the timeout"
        );

        let _ = router.stop_reader(31).await;
        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn send_command_without_a_socket_fails_fast() {
        let dir = test_sock_dir("router_command_nosock");
        let router = SourceRouter::from_zoneminder_config(test_zm_config(&dir));
        let outcome = router
            .send_command(
                32,
                serde_json::json!({"cmd": "snapshot_now"}),
                Duration::from_secs(30),
            )
            .await;
        assert_eq!(outcome, Err(CommandError::NotConnected(32)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A Phase 1 zm-next worker: hello, a connection_failed status (detail in
    /// the message TLV), then answers one control command with a Response.
    #[tokio::test]
    async fn worker_hello_status_and_control_commands_flow_through_the_router() {
        use super::super::protocol::{parse_header, EVENT_CONNECTION_FAILED, HEADER_SIZE};
        use super::super::worker_status::StreamState;
        use tokio::io::AsyncReadExt;

        let dir = test_sock_dir("router_hello");
        let listener = crate::util::uds::UnixListener::bind(dir.join("stream_40.sock")).unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let hello = serde_json::json!({
                "protocol": {"canonical": 1, "control": 1},
                "zm_next": {"version": "0.1.0", "commit": "abc1234"},
                "monitor_id": 40, "state": "running", "pipeline_hash": "sha256:00",
                "plugins": [{"kind": "tracker", "version": "1.2.0", "schema_sha256": "77e0"}],
                "control_peer": true
            });
            stream
                .write_all(&encode_message(
                    0x14,
                    2,
                    0,
                    0,
                    0,
                    0,
                    hello.to_string().as_bytes(),
                ))
                .await
                .unwrap();
            let failed = event_payload(
                EVENT_CONNECTION_FAILED,
                &tlv(
                    0x02,
                    br#"{"stream_id":0,"error":"401 Unauthorized","retry_in_sec":60}"#,
                ),
            );
            stream
                .write_all(&encode_message(0x06, 2, 0, 0, 0, 0, &failed))
                .await
                .unwrap();

            let mut head = [0u8; HEADER_SIZE];
            stream.read_exact(&mut head).await.unwrap();
            let header = parse_header(&head).unwrap();
            let mut body = vec![0u8; header.payload_len];
            stream.read_exact(&mut body).await.unwrap();
            let cmd: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(cmd["cmd"], "describe_plugins");
            let data =
                serde_json::json!({"tracker": {"version": "1.2.0", "schema": {"type": "object"}}});
            let resp = serde_json::json!({
                "request_id": cmd["request_id"], "ok": true, "message": "",
                // zm-core's current encoding: data as a JSON string.
                "data": data.to_string()
            });
            stream
                .write_all(&encode_message(
                    0x12,
                    2,
                    0,
                    0,
                    0,
                    0,
                    resp.to_string().as_bytes(),
                ))
                .await
                .unwrap();
            let mut sink = [0u8; 64];
            while let Ok(n) = stream.read(&mut sink).await {
                if n == 0 {
                    break;
                }
            }
        });

        let router = SourceRouter::from_zoneminder_config(test_zm_config(&dir));
        let mut changes = router.subscribe_worker_status();
        let hello = router
            .wait_for_worker_hello(40, Duration::from_secs(5))
            .await
            .expect("hello");
        assert_eq!(hello.protocol.control, 1);
        assert_eq!(
            router.worker_hello(40).unwrap().pipeline_hash.as_deref(),
            Some("sha256:00")
        );

        let data = router
            .send_control(
                40,
                serde_json::json!({"cmd": "describe_plugins", "kinds": ["tracker"]}),
                Duration::from_secs(5),
            )
            .await
            .expect("describe_plugins");
        assert_eq!(data["tracker"]["schema"]["type"], "object");

        let mut kinds = Vec::new();
        while kinds.len() < 2 {
            let c = tokio::time::timeout(Duration::from_secs(5), changes.recv())
                .await
                .expect("status change")
                .unwrap();
            kinds.push(c.kind);
        }
        assert_eq!(kinds, ["hello", "connection_failed"]);
        let status = router.worker_status(40).expect("status");
        assert_eq!(status.state.as_deref(), Some("running"));
        assert_eq!(status.streams[&0].state, StreamState::ConnectionFailed);
        assert_eq!(status.streams[&0].retry_in_sec, Some(60.0));

        // The worker goes away: state unknown, broadcast as a disconnect.
        server.abort();
        let _ = router.stop_reader(40).await;
        let c = tokio::time::timeout(Duration::from_secs(5), changes.recv())
            .await
            .expect("disconnect change")
            .unwrap();
        assert_eq!(c.kind, "disconnected");
        assert_eq!(router.worker_status(40).unwrap().state, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A zm-next worker that says hello, then does what the test tells it, and
    /// reports each Subscribe it gets as `(video, audio, events)`.
    struct ScriptedWorker {
        send: mpsc::Sender<Vec<u8>>,
        subscribed: mpsc::Receiver<(bool, bool, bool)>,
        task: tokio::task::JoinHandle<()>,
    }

    impl ScriptedWorker {
        fn spawn(path: std::path::PathBuf) -> Self {
            use super::super::protocol::{parse_header, HEADER_SIZE};
            use tokio::io::AsyncReadExt;

            let listener = crate::util::uds::UnixListener::bind(&path).expect("bind worker");
            let (send, mut to_send) = mpsc::channel::<Vec<u8>>(16);
            let (sub_tx, subscribed) = mpsc::channel(16);
            let task = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let (mut rd, mut wr) = tokio::io::split(stream);
                let hello = br#"{"protocol":{"canonical":1,"control":1},
                    "zm_next":{"version":"0.1.0","commit":"abc1234"},"monitor_id":50,
                    "state":"running","plugins":[],"control_peer":true}"#;
                wr.write_all(&encode_message(0x14, 2, 0, 0, 0, 0, hello))
                    .await
                    .unwrap();
                let reads = tokio::spawn(async move {
                    let mut head = [0u8; HEADER_SIZE];
                    while rd.read_exact(&mut head).await.is_ok() {
                        let header = parse_header(&head).unwrap();
                        let mut body = vec![0u8; header.payload_len];
                        rd.read_exact(&mut body).await.unwrap();
                        assert_eq!(header.msg_type, 0x10, "only Subscribe is expected");
                        let j: serde_json::Value = serde_json::from_slice(&body).unwrap();
                        let want = |k: &str| j[k].as_bool().unwrap();
                        let _ = sub_tx
                            .send((want("video"), want("audio"), want("events")))
                            .await;
                    }
                });
                while let Some(bytes) = to_send.recv().await {
                    if wr.write_all(&bytes).await.is_err() {
                        break;
                    }
                }
                reads.abort();
            });
            Self {
                send,
                subscribed,
                task,
            }
        }

        async fn next_subscribe(&mut self) -> Option<(bool, bool, bool)> {
            tokio::time::timeout(Duration::from_secs(3), self.subscribed.recv())
                .await
                .ok()
                .flatten()
        }

        async fn detect(&self) {
            use super::super::protocol::EVENT_DETECTION;
            let ev = event_payload(EVENT_DETECTION, &tlv(0x10, br#"{"objects":[]}"#));
            self.send
                .send(encode_message(0x06, 2, 0, 0, 0, 0, &ev))
                .await
                .unwrap();
        }
    }

    async fn next_ingested(rx: &mut mpsc::Receiver<MonitorEventEnvelope>) -> Option<u32> {
        tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .ok()
            .flatten()
            .map(|e| e.monitor_id)
    }

    const EVENTS_ONLY: (bool, bool, bool) = (false, false, true);
    const EVERYTHING: (bool, bool, bool) = (true, true, true);

    /// Events must reach ingest whether or not anyone is watching, and an
    /// always-on reader must not copy video all day.
    #[tokio::test]
    async fn a_kept_monitor_is_read_for_events_and_for_media_only_while_watched() {
        let dir = test_sock_dir("router_kept");
        let mut router = SourceRouter::from_zoneminder_config(test_zm_config(&dir));
        let (tx, mut ingested) = mpsc::channel(8);
        router.set_event_sink(tx);

        // Kept from before the worker is up: nothing it says is missed.
        router.keep_events_for(&[50]).await;
        let mut worker = ScriptedWorker::spawn(dir.join("stream_50.sock"));
        assert_eq!(worker.next_subscribe().await, Some(EVENTS_ONLY));
        assert!(
            !router.is_reader_hot(50, SourceStream::Primary).await,
            "no media, so not warm"
        );
        worker.detect().await;
        assert_eq!(next_ingested(&mut ingested).await, Some(50));

        // A viewer arrives on the same connection.
        let source = router.get_source(50).await.unwrap();
        assert_eq!(worker.next_subscribe().await, Some(EVERYTHING));
        assert!(router.is_reader_hot(50, SourceStream::Primary).await);

        // The viewer leaves: media stops, events don't.
        router.stop_reader(50).await.unwrap();
        assert_eq!(worker.next_subscribe().await, Some(EVENTS_ONLY));
        worker.detect().await;
        assert_eq!(next_ingested(&mut ingested).await, Some(50));

        // A snapshot timing out removes the source; that must not end it either.
        router.remove_source(50).await.unwrap();
        worker.detect().await;
        assert_eq!(next_ingested(&mut ingested).await, Some(50));
        assert!(Arc::ptr_eq(
            &source,
            &router.get_existing_source(50).unwrap()
        ));

        // Switched back to zmc: the connection is closed.
        router.keep_events_for(&[]).await;
        assert!(source.reader_handle.read().await.is_none());
        worker.task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Keeping a monitor is about its primary socket. A viewer of the secondary
    /// stream gets media, doesn't start the primary's, and is let go when idle.
    #[tokio::test]
    async fn a_kept_monitors_secondary_stream_plays_and_is_reaped() {
        let dir = test_sock_dir("rt_kept_sec");
        let mut worker = ScriptedWorker::spawn(dir.join("stream_50.sock"));
        let secondary = spawn_fake_zmc(
            dir.join("stream_50_secondary.sock"),
            connect_script(true),
            false,
        );
        let mut router = secondary_router(&dir);
        let (tx, mut ingested) = mpsc::channel(8);
        router.set_event_sink(tx);
        router.keep_events_for(&[50]).await;
        assert_eq!(worker.next_subscribe().await, Some(EVENTS_ONLY));

        let source = router.acquire(50, SourceStream::Secondary).await.unwrap();
        assert_eq!(source.stream(), SourceStream::Secondary);
        let mut cache = source.subscribe_keyframe_cache();
        tokio::time::timeout(Duration::from_secs(3), cache.wait_for(Option::is_some))
            .await
            .expect("media on the secondary stream")
            .unwrap();
        assert!(router.is_reader_hot(50, SourceStream::Secondary).await);
        assert!(!router.is_reader_hot(50, SourceStream::Primary).await);

        drop((cache, source));
        tokio::time::timeout(Duration::from_secs(3), async {
            while router.is_reader_hot(50, SourceStream::Secondary).await {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the idle secondary reader ends");

        // The primary outlives it, still for events only.
        assert!(worker.subscribed.try_recv().is_err());
        worker.detect().await;
        assert_eq!(next_ingested(&mut ingested).await, Some(50));
        worker.task.abort();
        secondary.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A keyframe cached while someone watched is old by the next viewer.
    #[tokio::test]
    async fn a_kept_monitor_forgets_its_keyframe_when_the_last_viewer_leaves() {
        let dir = test_sock_dir("router_kept_keyframe");
        let router = SourceRouter::from_zoneminder_config(test_zm_config(&dir));
        let worker = ScriptedWorker::spawn(dir.join("stream_50.sock"));
        router.keep_events_for(&[50]).await;
        let source = router.get_source(50).await.unwrap();
        worker.send.send(connect_script(false)).await.unwrap();
        let mut cache = source.subscribe_keyframe_cache();
        tokio::time::timeout(Duration::from_secs(3), cache.wait_for(Option::is_some))
            .await
            .expect("keyframe cached while watched")
            .unwrap();

        router.stop_reader(50).await.unwrap();
        assert!(source.cached_keyframe().is_none());
        // Video still on its way when it was turned off must not refill it.
        worker.send.send(connect_script(false)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(source.cached_keyframe().is_none());
        worker.task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The next worker may have another pipeline, and may be long in coming.
    #[tokio::test]
    async fn a_worker_that_goes_takes_its_pictures_with_it() {
        let dir = test_sock_dir("router_worker_gone");
        let router = SourceRouter::from_zoneminder_config(test_zm_config(&dir));
        let worker = ScriptedWorker::spawn(dir.join("stream_50.sock"));
        let source = router.get_source(50).await.unwrap();
        let mut cache = source.subscribe_keyframe_cache();
        let mut pipeline = source.subscribe_pipeline();
        worker.send.send(connect_script(false)).await.unwrap();
        let wait = Duration::from_secs(3);
        tokio::time::timeout(wait, cache.wait_for(Option::is_some))
            .await
            .expect("a keyframe is cached")
            .unwrap();
        pipeline.borrow_and_update();
        drop(worker);
        tokio::time::timeout(wait, cache.wait_for(Option::is_none))
            .await
            .expect("it is forgotten")
            .unwrap();
        assert!(pipeline.has_changed().unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A picture from before a change of the pipeline is not what the camera shows now,
    /// and when the new pipeline makes no video, none would ever replace it.
    #[tokio::test]
    async fn a_keyframe_is_forgotten_when_the_pipeline_changes() {
        use super::super::protocol::EVENT_WORKER_STATE;
        let dir = test_sock_dir("router_pipeline_keyframe");
        let router = SourceRouter::from_zoneminder_config(test_zm_config(&dir));
        let worker = ScriptedWorker::spawn(dir.join("stream_50.sock"));
        let source = router.get_source(50).await.unwrap();
        let mut cache = source.subscribe_keyframe_cache();
        let state = |detail: &str| {
            let event = event_payload(EVENT_WORKER_STATE, &tlv(0x10, detail.as_bytes()));
            encode_message(0x06, 2, 0, 0, 0, 0, &event)
        };
        let steps = [
            (r#"{"state":"configuring","pipeline_hash":"b"}"#, true),
            (
                r#"{"state":"running","pipeline_hash":"b","reason":"configured"}"#,
                true,
            ),
            (r#"{"state":"running","pipeline_hash":"b"}"#, false),
        ];
        for (detail, forgets) in steps {
            worker.send.send(connect_script(false)).await.unwrap();
            let wait = Duration::from_secs(3);
            tokio::time::timeout(wait, cache.wait_for(Option::is_some))
                .await
                .expect("a keyframe is cached")
                .unwrap();
            worker.send.send(state(detail)).await.unwrap();
            let wait = Duration::from_millis(500);
            let gone = tokio::time::timeout(wait, cache.wait_for(Option::is_none)).await;
            assert_eq!(gone.is_ok(), forgets, "{detail}");
        }
        worker.task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Commands and status need the connection, not the video.
    #[tokio::test]
    async fn asking_a_kept_worker_for_its_hello_does_not_start_media() {
        let dir = test_sock_dir("router_kept_control");
        let router = SourceRouter::from_zoneminder_config(test_zm_config(&dir));
        let mut worker = ScriptedWorker::spawn(dir.join("stream_50.sock"));
        router.keep_events_for(&[50]).await;
        assert!(router
            .wait_for_worker_hello(50, Duration::from_secs(3))
            .await
            .is_some());
        assert_eq!(worker.next_subscribe().await, Some(EVENTS_ONLY));
        assert!(router
            .current_worker_hello(50, Duration::from_secs(1))
            .await
            .is_some());
        router.ensure_connected(50).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(300), worker.subscribed.recv())
                .await
                .is_err(),
            "nothing asked for media"
        );
        worker.task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// zmc and pre-Phase-1 zm-next send no hello.
    #[tokio::test]
    async fn no_hello_from_an_older_producer() {
        let dir = test_sock_dir("router_nohello");
        let server = spawn_fake_zmc(dir.join("stream_41.sock"), connect_script(false), false);
        let router = SourceRouter::from_zoneminder_config(test_zm_config(&dir));
        assert!(router
            .wait_for_worker_hello(41, Duration::from_millis(300))
            .await
            .is_none());
        let _ = router.stop_reader(41).await;
        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A monitor without audio: the handshake completes with no audio codec.
    #[tokio::test]
    async fn test_reader_announces_video_only_topology() {
        let dir = test_sock_dir("router_vo");
        let server = spawn_fake_zmc(dir.join("stream_9.sock"), connect_script(false), false);

        let router = SourceRouter::from_zoneminder_config(test_zm_config(&dir));
        let source = router.get_source(9).await.expect("get_source");

        let info = source
            .wait_for_stream_info(Duration::from_secs(5))
            .await
            .expect("stream info within 5s");
        assert_eq!(info.video_codec, VideoCodec::H264);
        assert_eq!(info.audio_codec, None);
        assert!(!source.has_audio());
        assert!(source.audio_codec().is_none());

        let _ = router.stop_reader(9).await;
        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
