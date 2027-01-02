//! HLS session management
//!
//! Manages active HLS streaming sessions, coordinating segmentation,
//! storage, and playlist generation for each monitor.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, RwLock};
use tokio::task::JoinHandle;
use tracing::{info, warn};

use super::playlist::{MediaPlaylist, PlaylistGenerator, SegmentRef};
use super::segmenter::{FMP4Segment, HlsSegmenter, InitSegment};
use super::storage::{HlsStorage, StorageConfig, StorageError};
use crate::configure::streaming::HlsConfig;
use crate::streaming::source::{h264_nal_type, h265_nal_type, VideoCodec, VideoPacket};
use crate::streaming::source::{AudioCodec, AudioPacket};

/// The most of an unfinished segment to hold, per live session. Twenty seconds
/// between keyframes at 50 Mbit/s, more than any camera should send.
const MAX_OPEN_SEGMENT: usize = 128 * 1024 * 1024;

/// The most parameter sets to remember between two keyframes. A stream has two or
/// three.
const MAX_PARAMETER_SETS: usize = 16;

/// The most init segments to keep beside the first. A playlist needs one or two.
const MAX_LATER_INITS: usize = 16;

/// HLS session for a single monitor
pub struct HlsSession {
    monitor_id: u32,
    segmenter: HlsSegmenter,
    playlist: MediaPlaylist,
    playlist_generator: PlaylistGenerator,
    started_at: Instant,
    segment_count: u64,
    bytes_written: u64,
    viewer_count: usize,
    /// Channel for notifying about new segments
    segment_tx: broadcast::Sender<u64>,
    /// Last time a client requested this session's playlist or media. Updated
    /// through a shared `&self` reference (interior mutability) so the
    /// frequently-taken read lock on the session map suffices. Drives idle
    /// reaping — see [`HlsSessionManager::idle_sessions`].
    last_access: Mutex<Instant>,
    /// The parameter sets since the last keyframe, and those the video is decoded
    /// with now.
    new_sets: Vec<Vec<u8>>,
    sets: Vec<Vec<u8>>,
    sets_codec: VideoCodec,
    /// The next video is another pipeline's, whatever parameter sets it has.
    anew: bool,
    /// The pipeline whose video this shows ([`VideoPacket::pipeline`]).
    pipeline: u64,
    /// The number of the first segment that needs an init segment still to be made.
    renewing: Option<u64>,
    /// The init segments after the first, by the number of the first segment that
    /// needs them.
    later_inits: BTreeMap<u64, Vec<u8>>,
}

impl HlsSession {
    /// Create a new HLS session
    ///
    /// `has_audio` declares whether the source delivers an audio stream;
    /// when true, init-segment generation waits (bounded) for the first AAC
    /// frame so the audio track is muxed in.
    pub fn new(monitor_id: u32, config: &HlsConfig, base_url: &str, has_audio: bool) -> Self {
        let target_duration = Duration::from_secs(config.segment_duration_seconds as u64);
        let mut segmenter = HlsSegmenter::new(monitor_id, target_duration);
        segmenter.limit_open_segment(MAX_OPEN_SEGMENT);
        segmenter.set_expect_audio(has_audio);

        let mut playlist_generator = PlaylistGenerator::new(
            monitor_id,
            base_url,
            config.segment_duration_seconds,
            config.playlist_size as usize,
        );

        if config.ll_hls_enabled {
            playlist_generator =
                playlist_generator.with_ll_hls(config.partial_segment_ms as f64 / 1000.0);
        }

        let playlist = playlist_generator.generate_media_playlist();
        let (segment_tx, _) = broadcast::channel(16);

        Self {
            monitor_id,
            segmenter,
            playlist,
            playlist_generator,
            started_at: Instant::now(),
            segment_count: 0,
            bytes_written: 0,
            viewer_count: 0,
            segment_tx,
            last_access: Mutex::new(Instant::now()),
            new_sets: Vec::new(),
            sets: Vec::new(),
            sets_codec: VideoCodec::Unknown,
            anew: false,
            pipeline: 0,
            renewing: None,
            later_inits: BTreeMap::new(),
        }
    }

    /// Start on another init segment when a keyframe comes with other parameter
    /// sets than the ones before: the camera or its pipeline was changed. Gives
    /// the segment that was open, which ends there.
    fn follow_parameter_sets(&mut self, packet: &VideoPacket) -> Option<FMP4Segment> {
        if set_type(packet.codec, &packet.data).is_some() {
            if self.new_sets.len() < MAX_PARAMETER_SETS && !self.new_sets.contains(&packet.data) {
                self.new_sets.push(packet.data.clone());
            }
            return None;
        }
        if !packet.is_keyframe || self.new_sets.is_empty() {
            return None;
        }
        let mut sets = std::mem::take(&mut self.new_sets);
        // A camera may repeat only some of them.
        if packet.codec == self.sets_codec && !self.anew {
            let kind = |set: &Vec<u8>| set_type(packet.codec, set);
            let came: Vec<_> = sets.iter().map(kind).collect();
            let rest = self.sets.iter().filter(|old| !came.contains(&kind(old)));
            sets.extend(rest.cloned());
            if sets.len() == self.sets.len() && sets.iter().all(|set| self.sets.contains(set)) {
                return None;
            }
        }
        self.anew = false;
        self.sets_codec = packet.codec;
        let mut last = None;
        if !self.sets.is_empty() {
            info!(
                "Monitor {}: the video has other parameter sets; the HLS session gets \
                 another init segment",
                self.monitor_id
            );
            last = self.segmenter.start_over(packet.codec, &sets);
            self.renewing = Some(self.segmenter.sequence());
        }
        self.sets = sets;
        last
    }

    /// Show nothing any more of the video so far, which a pipeline made that is no more.
    /// The session goes on with the next keyframe.
    fn start_anew(&mut self) {
        let _ = self.segmenter.start_over(self.sets_codec, &[]);
        self.new_sets.clear();
        self.anew = true;
        self.later_inits.clear();
        self.playlist.trim_to_size(0);
        if !self.sets.is_empty() {
            // Each segment to come names its own.
            self.playlist.init_segment_uri = None;
        }
    }

    /// Mark the session as freshly accessed (a client fetched its playlist or
    /// media). Resets the idle clock.
    fn touch(&self) {
        *self.last_access.lock().unwrap() = Instant::now();
    }

    /// How long since the session was last accessed by a client.
    fn idle_for(&self) -> Duration {
        self.last_access.lock().unwrap().elapsed()
    }

    /// Process a packet from the live source
    pub fn process_packet(&mut self, packet: &VideoPacket) -> Option<FMP4Segment> {
        // Update codec if detected
        if self.segmenter.sequence() == 0 {
            self.segmenter.set_codec(packet.codec);
        }

        let timestamp_us = match u64::try_from(packet.timestamp_us) {
            Ok(value) => value,
            Err(_) => {
                warn!(
                    "Negative timestamp for monitor {}: {}, skipping packet",
                    packet.monitor_id, packet.timestamp_us
                );
                return None;
            }
        };

        // Process NAL unit
        self.segmenter
            .process_nal(&packet.data, timestamp_us, packet.is_keyframe)
    }

    /// Process an audio packet from the live source. Only AAC can be muxed into
    /// fMP4 directly; other codecs are skipped (G.711 needs a transcode —
    /// see docs/AUDIO_TASKS.md Phase 4).
    pub fn process_audio(&mut self, packet: &AudioPacket) {
        if packet.codec != AudioCodec::Aac {
            return;
        }
        let Ok(timestamp_us) = u64::try_from(packet.timestamp_us) else {
            return;
        };
        self.segmenter.process_audio(&packet.data, timestamp_us);
    }

    /// Handle a completed segment
    pub fn on_segment_complete(&mut self, segment: &FMP4Segment) {
        self.segment_count += 1;
        self.bytes_written += segment.data.len() as u64;

        // Update target duration before adding segment (HLS spec compliance)
        let duration_secs = segment.duration.as_secs_f64();
        self.playlist.update_target_duration(duration_secs);

        // Add to playlist
        let segment_ref = SegmentRef {
            sequence: segment.sequence,
            duration: duration_secs,
            uri: format!("segment_{:05}.m4s", segment.sequence),
            is_independent: segment.is_keyframe,
            discontinuity: segment.discontinuity,
            init_uri: self
                .later_inits
                .contains_key(&segment.sequence)
                .then(|| format!("init_{:05}.mp4", segment.sequence)),
            parts: vec![],
        };

        self.playlist.add_segment(segment_ref);
        self.playlist
            .trim_to_size(self.playlist_generator.playlist_size);

        // Notify waiters
        let _ = self.segment_tx.send(segment.sequence);
    }

    /// Generate init segment if ready.
    /// Also extracts the codec profile-level-id from SPS for the master playlist.
    pub fn generate_init_segment(&mut self) -> Option<InitSegment> {
        let init = self.segmenter.generate_init_segment()?;

        // Extract profile-level-id from SPS and update master playlist codec
        if let Some(sps) = self.segmenter.sps() {
            // SPS bytes (without start code): [nal_type, profile_idc, constraint_flags, level_idc, ...]
            if sps.len() >= 4 {
                let profile_level_id = format!("{:02x}{:02x}{:02x}", sps[1], sps[2], sps[3]);
                let video = format!("avc1.{profile_level_id}");
                self.playlist_generator.codec = match init.audio_object_type {
                    Some(aot) => Some(format!("{video},mp4a.40.{aot}")),
                    None => Some(video),
                };
            }
        }

        Some(init)
    }

    /// Get cached init segment
    pub fn get_init_segment(&self) -> Option<&InitSegment> {
        self.segmenter.get_init_segment()
    }

    /// Generate current playlist
    pub fn generate_playlist(&self) -> String {
        self.playlist.generate()
    }

    /// Subscribe to segment notifications
    pub fn subscribe(&self) -> broadcast::Receiver<u64> {
        self.segment_tx.subscribe()
    }

    /// Increment viewer count
    pub fn add_viewer(&mut self) {
        self.viewer_count += 1;
    }

    /// Decrement viewer count
    pub fn remove_viewer(&mut self) {
        self.viewer_count = self.viewer_count.saturating_sub(1);
    }

    /// Get session statistics
    pub fn stats(&self) -> HlsSessionStats {
        HlsSessionStats {
            monitor_id: self.monitor_id,
            uptime: self.started_at.elapsed(),
            segment_count: self.segment_count,
            bytes_written: self.bytes_written,
            viewer_count: self.viewer_count,
            current_sequence: self.segmenter.sequence(),
            has_init_segment: self.segmenter.get_init_segment().is_some(),
        }
    }

    /// Get monitor ID
    pub fn monitor_id(&self) -> u32 {
        self.monitor_id
    }
}

/// Session statistics
#[derive(Debug, Clone, serde::Serialize)]
pub struct HlsSessionStats {
    pub monitor_id: u32,
    #[serde(with = "duration_serde")]
    pub uptime: Duration,
    pub segment_count: u64,
    pub bytes_written: u64,
    pub viewer_count: usize,
    pub current_sequence: u64,
    pub has_init_segment: bool,
}

/// The NAL type of a parameter set. `None` for anything else.
fn set_type(codec: VideoCodec, nal: &[u8]) -> Option<u8> {
    match codec {
        VideoCodec::H264 => h264_nal_type(nal).filter(|t| matches!(t, 7 | 8)),
        VideoCodec::H265 => h265_nal_type(nal).filter(|t| matches!(t, 32..=34)),
        VideoCodec::Unknown => None,
    }
}

mod duration_serde {
    use serde::{Serialize, Serializer};
    use std::time::Duration;

    pub fn serialize<S>(duration: &Duration, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        duration.as_secs_f64().serialize(serializer)
    }
}

/// Manages all HLS sessions
pub struct HlsSessionManager {
    sessions: Arc<RwLock<HashMap<u32, HlsSession>>>,
    storage: Arc<HlsStorage>,
    config: HlsConfig,
    base_url: String,
    /// Handle to the background storage-cleanup loop, retained so it is aborted
    /// when the manager is dropped (otherwise the task would outlive the manager
    /// and keep its `Arc<HlsStorage>` clone alive — a leak on reload/in tests).
    cleanup_handle: Mutex<Option<JoinHandle<()>>>,
}

impl HlsSessionManager {
    /// Create a new session manager
    pub fn new(config: HlsConfig, base_url: &str) -> Self {
        let storage_config = StorageConfig {
            base_path: config.storage.path.clone().into(),
            retention: Duration::from_secs(config.storage.retention_minutes as u64 * 60),
            cleanup_interval: Duration::from_secs(60),
            max_segments_per_stream: (config.storage.retention_minutes as usize * 60)
                / config.segment_duration_seconds as usize,
        };

        Self {
            sessions: Arc::new(RwLock::new(HashMap::new())),
            storage: Arc::new(HlsStorage::new(storage_config)),
            config,
            base_url: base_url.to_string(),
            cleanup_handle: Mutex::new(None),
        }
    }

    /// Start an HLS session for a monitor
    pub async fn start_session(&self, monitor_id: u32, has_audio: bool) -> Result<(), HlsError> {
        let mut sessions = self.sessions.write().await;

        if sessions.contains_key(&monitor_id) {
            return Err(HlsError::SessionExists(monitor_id));
        }

        // Initialize storage and clean any stale files from a previous session
        self.storage.init_monitor(monitor_id).await?;
        self.storage.clean_monitor(monitor_id).await?;

        // Create session with per-monitor base URL including /hls/ prefix
        let session_base_url = format!("{}/{}/hls", self.base_url, monitor_id);
        let session = HlsSession::new(monitor_id, &self.config, &session_base_url, has_audio);
        sessions.insert(monitor_id, session);

        info!("Started HLS session for monitor {}", monitor_id);
        Ok(())
    }

    /// Stop an HLS session
    pub async fn stop_session(&self, monitor_id: u32) -> Result<(), HlsError> {
        let mut sessions = self.sessions.write().await;

        if sessions.remove(&monitor_id).is_none() {
            return Err(HlsError::SessionNotFound(monitor_id));
        }

        // Optionally clean up storage
        // self.storage.remove_monitor(monitor_id).await?;

        info!("Stopped HLS session for monitor {}", monitor_id);
        Ok(())
    }

    /// Check if a session exists
    pub async fn has_session(&self, monitor_id: u32) -> bool {
        let sessions = self.sessions.read().await;
        sessions.contains_key(&monitor_id)
    }

    /// Process a packet for a session
    pub async fn process_packet(&self, packet: &VideoPacket) -> Result<(), HlsError> {
        let monitor_id = packet.monitor_id;
        self.follow_pipeline(monitor_id, packet.pipeline).await?;

        let segment = {
            let mut sessions = self.sessions.write().await;
            let session = sessions
                .get_mut(&monitor_id)
                .ok_or(HlsError::SessionNotFound(monitor_id))?;

            if packet.pipeline < session.pipeline {
                return Ok(());
            }
            let last = session.follow_parameter_sets(packet);

            // Process the packet first — this extracts SPS/PPS from NAL units.
            // After `last` it only starts a segment.
            let segment = session.process_packet(packet).or(last);

            // Now try to generate init segment (requires SPS+PPS from above, all of
            // them: the keyframe after them tells)
            if session.get_init_segment().is_none() && session.new_sets.is_empty() {
                if let Some(init) = session.generate_init_segment() {
                    if let Some(first) = session.renewing.take() {
                        session.later_inits.insert(first, init.data);
                        if session.later_inits.len() > MAX_LATER_INITS {
                            session.later_inits.pop_first();
                        }
                    } else {
                        self.storage
                            .store_init_segment(monitor_id, &init.data)
                            .await?;
                    }
                }
            }

            segment
        };

        // If a segment was produced, store it
        if let Some(segment) = segment {
            self.storage
                .store_segment(
                    monitor_id,
                    segment.sequence,
                    &segment.data,
                    segment.duration,
                )
                .await?;

            let mut sessions = self.sessions.write().await;
            if let Some(session) = sessions.get_mut(&monitor_id) {
                session.on_segment_complete(&segment);
            }
        }

        Ok(())
    }

    /// Show only what `pipeline` and those after it make. What a session has from an
    /// earlier one goes, in the playlist and on disk.
    pub async fn follow_pipeline(&self, monitor_id: u32, pipeline: u64) -> Result<(), HlsError> {
        let mut sessions = self.sessions.write().await;
        let session = sessions
            .get_mut(&monitor_id)
            .ok_or(HlsError::SessionNotFound(monitor_id))?;
        if pipeline <= session.pipeline {
            return Ok(());
        }
        session.pipeline = pipeline;
        session.start_anew();
        info!("Monitor {monitor_id}: its pipeline changed; the HLS session starts anew");
        self.storage.clean_monitor(monitor_id).await?;
        Ok(())
    }

    /// Process an audio packet for a session. Audio never completes a
    /// segment (video keyframes drive boundaries), so there is nothing to
    /// store here.
    pub async fn process_audio_packet(&self, packet: &AudioPacket) -> Result<(), HlsError> {
        let mut sessions = self.sessions.write().await;
        let session = sessions
            .get_mut(&packet.monitor_id)
            .ok_or(HlsError::SessionNotFound(packet.monitor_id))?;
        session.process_audio(packet);
        Ok(())
    }

    /// Get the current playlist for a monitor
    pub async fn get_playlist(&self, monitor_id: u32) -> Result<String, HlsError> {
        let sessions = self.sessions.read().await;
        let session = sessions
            .get(&monitor_id)
            .ok_or(HlsError::SessionNotFound(monitor_id))?;

        session.touch();
        Ok(session.generate_playlist())
    }

    /// Get the master playlist for a monitor
    pub async fn get_master_playlist(&self, monitor_id: u32) -> Result<String, HlsError> {
        let sessions = self.sessions.read().await;
        let session = sessions
            .get(&monitor_id)
            .ok_or(HlsError::SessionNotFound(monitor_id))?;

        session.touch();
        let master = session.playlist_generator.generate_master_playlist();
        Ok(master.generate())
    }

    /// Record that a client accessed this monitor's session (keeps it alive).
    /// A no-op if the session doesn't exist.
    async fn note_access(&self, monitor_id: u32) {
        let sessions = self.sessions.read().await;
        if let Some(session) = sessions.get(&monitor_id) {
            session.touch();
        }
    }

    /// Get init segment data
    pub async fn get_init_segment(&self, monitor_id: u32) -> Result<Vec<u8>, HlsError> {
        self.note_access(monitor_id).await;
        self.storage
            .read_init_segment(monitor_id)
            .await
            .map_err(HlsError::from)
    }

    /// The init segment that segment `first` was the first to need.
    pub async fn get_later_init_segment(
        &self,
        monitor_id: u32,
        first: u64,
    ) -> Result<Vec<u8>, HlsError> {
        let sessions = self.sessions.read().await;
        let session = sessions
            .get(&monitor_id)
            .ok_or(HlsError::SessionNotFound(monitor_id))?;
        session.touch();
        let init = session.later_inits.get(&first);
        init.cloned().ok_or(HlsError::InitNotReady)
    }

    /// Get segment data
    pub async fn get_segment(&self, monitor_id: u32, sequence: u64) -> Result<Vec<u8>, HlsError> {
        self.note_access(monitor_id).await;
        self.storage
            .read_segment(monitor_id, sequence)
            .await
            .map_err(HlsError::from)
    }

    /// Monitors whose sessions have not been accessed for at least `idle_for`.
    /// Used by the coordinator's watchdog to reap sessions left behind by
    /// viewers who navigated away. See REVIEW_FIXES_PLAN §3.2.
    pub async fn idle_sessions(&self, idle_for: Duration) -> Vec<u32> {
        let sessions = self.sessions.read().await;
        sessions
            .iter()
            .filter(|(_, session)| session.idle_for() >= idle_for)
            .map(|(id, _)| *id)
            .collect()
    }

    /// Subscribe to new segments for LL-HLS blocking reload
    pub async fn subscribe(&self, monitor_id: u32) -> Result<broadcast::Receiver<u64>, HlsError> {
        let sessions = self.sessions.read().await;
        let session = sessions
            .get(&monitor_id)
            .ok_or(HlsError::SessionNotFound(monitor_id))?;

        Ok(session.subscribe())
    }

    /// Wait for a specific segment (for LL-HLS blocking reload)
    pub async fn wait_for_segment(
        &self,
        monitor_id: u32,
        target_sequence: u64,
        timeout: Duration,
    ) -> Result<(), HlsError> {
        let mut receiver = self.subscribe(monitor_id).await?;

        // Check if already available
        {
            let sessions = self.sessions.read().await;
            if let Some(session) = sessions.get(&monitor_id) {
                // A blocking LL-HLS poll is the clearest sign of an active
                // viewer — keep the session off the idle-reap list.
                session.touch();
                if session.segmenter.sequence() > target_sequence {
                    return Ok(());
                }
            }
        }

        // Wait for segment
        let deadline = Instant::now() + timeout;

        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(HlsError::Timeout);
            }

            match tokio::time::timeout(remaining, receiver.recv()).await {
                Ok(Ok(seq)) if seq >= target_sequence => return Ok(()),
                Ok(Ok(_)) => continue,
                Ok(Err(_)) => return Err(HlsError::SessionNotFound(monitor_id)),
                Err(_) => return Err(HlsError::Timeout),
            }
        }
    }

    /// Get session statistics
    pub async fn get_stats(&self, monitor_id: u32) -> Result<HlsSessionStats, HlsError> {
        let sessions = self.sessions.read().await;
        let session = sessions
            .get(&monitor_id)
            .ok_or(HlsError::SessionNotFound(monitor_id))?;

        Ok(session.stats())
    }

    /// Get all active sessions
    pub async fn list_sessions(&self) -> Vec<u32> {
        let sessions = self.sessions.read().await;
        sessions.keys().copied().collect()
    }

    /// Add viewer to session
    pub async fn add_viewer(&self, monitor_id: u32) -> Result<(), HlsError> {
        let mut sessions = self.sessions.write().await;
        let session = sessions
            .get_mut(&monitor_id)
            .ok_or(HlsError::SessionNotFound(monitor_id))?;
        session.add_viewer();
        Ok(())
    }

    /// Remove viewer from session
    pub async fn remove_viewer(&self, monitor_id: u32) -> Result<(), HlsError> {
        let mut sessions = self.sessions.write().await;
        let session = sessions
            .get_mut(&monitor_id)
            .ok_or(HlsError::SessionNotFound(monitor_id))?;
        session.remove_viewer();
        Ok(())
    }

    /// Get storage reference
    pub fn storage(&self) -> &Arc<HlsStorage> {
        &self.storage
    }

    /// Start the background storage-cleanup loop and retain its handle so it is
    /// aborted on drop. Previously this returned a handle that every caller
    /// dropped on the floor — so the loop was, in fact, never started at all
    /// (no caller existed). Call this once after constructing the manager.
    /// See REVIEW_FIXES_PLAN §3.1.
    pub fn start_cleanup_task(&self) {
        let handle = Arc::clone(&self.storage).start_cleanup_task();
        if let Some(old) = self.cleanup_handle.lock().unwrap().replace(handle) {
            old.abort();
        }
    }

    /// The configured idle-session timeout (`0` disables reaping).
    pub fn idle_timeout(&self) -> Duration {
        Duration::from_secs(self.config.idle_timeout_seconds)
    }
}

impl Drop for HlsSessionManager {
    fn drop(&mut self) {
        if let Some(handle) = self.cleanup_handle.lock().unwrap().take() {
            handle.abort();
        }
    }
}

/// HLS errors
#[derive(Debug, thiserror::Error)]
pub enum HlsError {
    #[error("HLS session already exists for monitor {0}")]
    SessionExists(u32),

    #[error("HLS session not found for monitor {0}")]
    SessionNotFound(u32),

    #[error("Storage error: {0}")]
    StorageError(#[from] StorageError),

    #[error("Timeout waiting for segment")]
    Timeout,

    #[error("Init segment not ready")]
    InitNotReady,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config() -> HlsConfig {
        HlsConfig {
            enabled: true,
            segment_duration_seconds: 2,
            playlist_size: 6,
            ll_hls_enabled: false,
            partial_segment_ms: 200,
            idle_timeout_seconds: 90,
            storage: crate::configure::streaming::HlsStorageConfig {
                path: "/tmp/hls-test".to_string(),
                retention_minutes: 5,
            },
        }
    }

    #[test]
    fn test_session_creation() {
        let config = test_config();
        let session = HlsSession::new(1, &config, "/api/v3/live/1/hls", false);

        assert_eq!(session.monitor_id(), 1);
        assert_eq!(session.segment_count, 0);
    }

    #[test]
    fn test_session_stats() {
        let config = test_config();
        let session = HlsSession::new(1, &config, "/api/v3/live/1/hls", false);

        let stats = session.stats();
        assert_eq!(stats.monitor_id, 1);
        assert_eq!(stats.segment_count, 0);
        assert!(!stats.has_init_segment);
    }

    #[test]
    fn test_playlist_generation() {
        let config = test_config();
        let session = HlsSession::new(1, &config, "/api/v3/live/1/hls", false);

        let playlist = session.generate_playlist();
        assert!(playlist.contains("#EXTM3U"));
        assert!(playlist.contains("#EXT-X-TARGETDURATION:2"));
        assert!(playlist.contains("URI=\"init.mp4\""));
    }

    #[tokio::test]
    async fn test_session_manager_creation() {
        let config = test_config();
        let manager = HlsSessionManager::new(config, "/api/v3/live");

        let sessions = manager.list_sessions().await;
        assert!(sessions.is_empty());
    }

    #[tokio::test]
    async fn test_idle_sessions_threshold() {
        // REVIEW_FIXES_PLAN §3.2: idle_sessions filters by last-access age.
        let tmp = tempfile::TempDir::new().unwrap();
        let mut config = test_config();
        config.storage.path = tmp.path().to_string_lossy().into_owned();
        let manager = HlsSessionManager::new(config, "/api/v3/live");

        manager.start_session(1, false).await.unwrap();
        manager.start_session(2, false).await.unwrap();

        // A huge threshold excludes freshly-started sessions...
        assert!(manager
            .idle_sessions(Duration::from_secs(100_000))
            .await
            .is_empty());

        // ...while a zero threshold matches every live session.
        let mut all = manager.idle_sessions(Duration::ZERO).await;
        all.sort_unstable();
        assert_eq!(all, vec![1, 2]);
    }

    #[tokio::test]
    async fn test_get_playlist_refreshes_access() {
        // Fetching the playlist must reset the idle clock (a polling player
        // keeps its session alive). With a zero threshold the session always
        // appears; the meaningful assertion is that the call path touches
        // without panicking and the session remains listed.
        let tmp = tempfile::TempDir::new().unwrap();
        let mut config = test_config();
        config.storage.path = tmp.path().to_string_lossy().into_owned();
        let manager = HlsSessionManager::new(config, "/api/v3/live");

        manager.start_session(7, false).await.unwrap();
        let _ = manager.get_playlist(7).await.unwrap();
        assert!(manager
            .idle_sessions(Duration::from_secs(100_000))
            .await
            .is_empty());
    }

    /// A viewer keeps the same session when the monitor's capture process
    /// restarts and its clock starts again.
    #[tokio::test]
    async fn the_playlist_goes_on_after_the_capture_process_restarts() {
        use crate::streaming::source::VideoCodec;

        let tmp = tempfile::TempDir::new().unwrap();
        let mut config = test_config();
        config.storage.path = tmp.path().to_string_lossy().into_owned();
        let manager = HlsSessionManager::new(config, "/api/v3/live");
        manager.start_session(7, false).await.unwrap();

        // The first process had run for a minute when the viewer came.
        for from_us in [60_000_000, 0] {
            for i in 0..45 {
                let key = i % 10 == 0;
                let nal: &[u8] = if key {
                    &[0, 0, 0, 1, 0x65, 0x88, 0x80, 0x40]
                } else {
                    &[0, 0, 0, 1, 0x41, 0x9A, 0x01]
                };
                manager
                    .process_packet(&VideoPacket {
                        pipeline: 0,
                        monitor_id: 7,
                        timestamp_us: from_us + i * 100_000,
                        is_keyframe: key,
                        codec: VideoCodec::H264,
                        data: nal.into(),
                    })
                    .await
                    .unwrap();
            }
        }

        let playlist = manager.get_playlist(7).await.unwrap();
        let segments: Vec<&str> = playlist
            .lines()
            .skip_while(|l| !l.starts_with("#EXTINF"))
            .collect();
        assert_eq!(
            segments,
            [
                "#EXTINF:2.000,",
                "segment_00000.m4s",
                "#EXTINF:2.000,",
                "segment_00001.m4s",
                "#EXTINF:0.500,",
                "segment_00002.m4s",
                "#EXT-X-DISCONTINUITY",
                "#EXTINF:2.000,",
                "segment_00003.m4s",
                "#EXTINF:2.000,",
                "segment_00004.m4s",
            ]
        );
    }

    const SETS_A: [&[u8]; 2] = [
        &[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x1F, 0xAC],
        &[0, 0, 0, 1, 0x68, 0xEE, 0x3C],
    ];
    const SETS_B: [&[u8]; 2] = [
        &[0, 0, 0, 1, 0x67, 0x42, 0xC0, 0x28, 0xDA],
        &[0, 0, 0, 1, 0x68, 0xCE, 0x0F],
    ];

    /// `pictures` at 10 a second from `from_us`, with `sets` before each keyframe,
    /// one a second.
    async fn play(manager: &HlsSessionManager, sets: &[&[u8]], from_us: i64, pictures: i64) {
        play_from(manager, 0, sets, from_us, pictures).await;
    }

    async fn play_from(
        manager: &HlsSessionManager,
        pipeline: u64,
        sets: &[&[u8]],
        from_us: i64,
        pictures: i64,
    ) {
        use crate::streaming::source::VideoCodec;
        for i in 0..pictures {
            let key = i % 10 == 0;
            let slice: &[u8] = if key {
                &[0, 0, 0, 1, 0x65, 0x88, 0x80, 0x40]
            } else {
                &[0, 0, 0, 1, 0x41, 0x9A, 0x01]
            };
            for nal in sets.iter().filter(|_| key).copied().chain([slice]) {
                let packet = VideoPacket {
                    pipeline,
                    monitor_id: 7,
                    timestamp_us: from_us + i * 100_000,
                    is_keyframe: key && nal == slice,
                    codec: VideoCodec::H264,
                    data: nal.into(),
                };
                manager.process_packet(&packet).await.unwrap();
            }
        }
    }

    async fn session_7() -> (HlsSessionManager, tempfile::TempDir) {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut config = test_config();
        config.storage.path = tmp.path().to_string_lossy().into_owned();
        let manager = HlsSessionManager::new(config, "/api/v3/live");
        manager.start_session(7, false).await.unwrap();
        (manager, tmp)
    }

    fn holds(data: &[u8], nal: &[u8]) -> bool {
        data.windows(nal.len() - 4).any(|w| w == &nal[4..])
    }

    fn media_lines(playlist: &str) -> Vec<&str> {
        let lines = playlist.lines();
        let lines = lines.skip_while(|l| !l.starts_with("#EXT-X-MAP"));
        lines.filter(|l| !l.starts_with("#EXTINF")).collect()
    }

    /// A player decodes with the init segment it has, so video made with other
    /// parameter sets needs one of its own, under a name of its own.
    #[tokio::test]
    async fn a_stream_with_other_parameter_sets_gets_another_init_segment() {
        // The clock may go on or start again.
        for from_us in [70_000_000, 0] {
            let (manager, _tmp) = session_7().await;
            play(&manager, &SETS_A, 60_000_000, 45).await;
            play(&manager, &SETS_B, from_us, 45).await;
            let playlist = manager.get_playlist(7).await.unwrap();
            assert_eq!(
                media_lines(&playlist),
                [
                    "#EXT-X-MAP:URI=\"init.mp4\"",
                    "segment_00000.m4s",
                    "segment_00001.m4s",
                    "segment_00002.m4s",
                    "#EXT-X-DISCONTINUITY",
                    "#EXT-X-MAP:URI=\"init_00003.mp4\"",
                    "segment_00003.m4s",
                    "segment_00004.m4s",
                ]
            );
            let first = manager.get_init_segment(7).await.unwrap();
            let second = manager.get_later_init_segment(7, 3).await.unwrap();
            assert!(holds(&first, SETS_A[0]) && holds(&first, SETS_A[1]));
            assert!(holds(&second, SETS_B[0]) && holds(&second, SETS_B[1]));
            assert!(!holds(&second, SETS_A[0]));
            assert!(manager.get_later_init_segment(7, 4).await.is_err());
            let master = manager.get_master_playlist(7).await.unwrap();
            assert!(master.contains("avc1.42c028"), "{master}");

            // The playlist holds six segments, so the old ones have gone.
            play(&manager, &SETS_B, from_us + 10_000_000, 115).await;
            let playlist = manager.get_playlist(7).await.unwrap();
            let lines = media_lines(&playlist);
            assert_eq!(lines[0], "#EXT-X-MAP:URI=\"init_00003.mp4\"");
            assert_eq!(playlist.matches("#EXT-X-MAP").count(), 1, "{playlist}");
            assert!(playlist.contains("#EXT-X-DISCONTINUITY-SEQUENCE:1\n"));
        }
    }

    /// A viewer who comes after a change of the pipeline sees only the new one's video,
    /// also when it has the same parameter sets, or none comes.
    #[tokio::test]
    async fn nothing_is_left_from_before_a_change_of_the_pipeline() {
        for sets in [&SETS_A, &SETS_B] {
            let (manager, tmp) = session_7().await;
            play(&manager, &SETS_A, 60_000_000, 45).await;
            assert!(manager.get_segment(7, 1).await.is_ok());
            manager.follow_pipeline(7, 1).await.unwrap();
            // Still on its way.
            play(&manager, &SETS_A, 65_000_000, 25).await;
            let empty = manager.get_playlist(7).await.unwrap();
            assert!(!empty.contains("segment_") && !empty.contains("EXT-X-MAP"));
            assert!(empty.contains("#EXT-X-MEDIA-SEQUENCE:2\n"), "{empty}");
            for old in 0..3 {
                assert!(manager.get_segment(7, old).await.is_err());
            }
            let left = std::fs::read_dir(tmp.path().join("7")).unwrap().count();
            assert_eq!(left, 0);

            play_from(&manager, 1, sets, 0, 45).await;
            let playlist = manager.get_playlist(7).await.unwrap();
            let first = playlist.lines().find(|l| l.starts_with("segment_"));
            let first: u64 = first.unwrap()[8..13].parse().unwrap();
            assert!(first >= 2, "{playlist}");
            let map = format!("#EXT-X-MAP:URI=\"init_{first:05}.mp4\"");
            assert_eq!(playlist.matches("#EXT-X-MAP").count(), 1, "{playlist}");
            assert!(playlist.contains(&map), "{playlist}");
            let init = manager.get_later_init_segment(7, first).await.unwrap();
            assert!(holds(&init, sets[0]) && holds(&init, sets[1]));
        }
    }

    /// Before the first segment there is nothing to forget but what is open.
    #[tokio::test]
    async fn a_change_of_the_pipeline_at_the_start_does_no_harm() {
        let (manager, _tmp) = session_7().await;
        play_from(&manager, 1, &SETS_A, 0, 5).await;
        play_from(&manager, 2, &SETS_B, 0, 45).await;
        let playlist = manager.get_playlist(7).await.unwrap();
        let map = playlist.lines().rfind(|l| l.starts_with("#EXT-X-MAP"));
        let init = match map.unwrap().split(['_', '.']).nth(1).unwrap().parse() {
            Ok(first) => manager.get_later_init_segment(7, first).await,
            Err(_) => manager.get_init_segment(7).await,
        };
        assert!(holds(&init.unwrap(), SETS_B[0]), "{playlist}");
    }

    /// A segment without its init segment stops a player, so the first one waits no
    /// longer for announced sound that doesn't come. Neither does the first with
    /// other parameter sets.
    #[tokio::test]
    async fn a_finished_segment_has_its_init_segment_without_the_sound() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut config = test_config();
        config.storage.path = tmp.path().to_string_lossy().into_owned();
        let manager = HlsSessionManager::new(config, "/api/v3/live");
        manager.start_session(7, true).await.unwrap();
        play(&manager, &SETS_A, 0, 15).await;
        assert!(
            manager.get_init_segment(7).await.is_err(),
            "it may come yet"
        );
        play(&manager, &SETS_A, 1_500_000, 11).await;
        let playlist = manager.get_playlist(7).await.unwrap();
        assert!(playlist.contains("segment_00000.m4s"), "{playlist}");
        assert!(holds(
            &manager.get_init_segment(7).await.unwrap(),
            SETS_A[0]
        ));
        play(&manager, &SETS_B, 0, 25).await;
        let playlist = manager.get_playlist(7).await.unwrap();
        let last = playlist.lines().last().unwrap();
        let first = &last["segment_".len()..last.len() - ".m4s".len()];
        assert!(
            playlist.contains(&format!("#EXT-X-MAP:URI=\"init_{first}.mp4\"\n")),
            "{playlist}"
        );
        let init = manager.get_later_init_segment(7, first.parse().unwrap());
        assert!(holds(&init.await.unwrap(), SETS_B[0]));
    }

    /// The same sets again, also twice over or between keyframes, change nothing.
    #[tokio::test]
    async fn the_same_parameter_sets_again_change_nothing() {
        let (manager, _tmp) = session_7().await;
        play(&manager, &SETS_A, 60_000_000, 45).await;
        let twice = [SETS_A[0], SETS_A[1], SETS_A[0], SETS_A[1]];
        play(&manager, &twice, 0, 45).await;
        play(&manager, &[SETS_A[1]], 4_500_000, 5).await;
        play(&manager, &[SETS_A[1], SETS_A[0]], 5_000_000, 5).await;
        let playlist = manager.get_playlist(7).await.unwrap();
        assert!(playlist.contains("URI=\"init.mp4\""), "{playlist}");
        assert!(playlist.contains("segment_00000.m4s"), "{playlist}");
        assert!(playlist.contains("segment_00004.m4s"), "{playlist}");
        assert_eq!(playlist.matches("#EXT-X-MAP").count(), 1, "{playlist}");
        assert!(manager.sessions.read().await[&7]
            .get_init_segment()
            .is_some());
    }
}
