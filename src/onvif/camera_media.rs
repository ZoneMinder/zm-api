//! A camera's media services as one: Media2 where the camera has it, the older
//! Media service where it doesn't or where Media2 gives no usable answer.
//!
//! The choice is made for each call, because many cameras implement only part
//! of Media2 or answer it with faults.

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tracing::{debug, warn};

use crate::onvif::error::{OnvifError, OnvifResult};
use crate::onvif::media::{
    MediaClient, MediaProfile, MediaUri, StreamTransport, VideoEncoder, VideoEncoderOptions,
};
use crate::onvif::media2::Media2Client;
use crate::onvif::transport::OnvifTransport;
use crate::onvif::types::Credentials;

/// Client for whichever media services a camera has.
#[derive(Debug)]
pub struct CameraMedia {
    media2: Option<Media2Client>,
    media: Option<MediaClient>,
    /// Set once Media2 gave no answer at all. Asking again would cost a
    /// timeout per profile.
    media2_silent: AtomicBool,
}

impl CameraMedia {
    /// Construct a client from the XAddrs of the services the camera has.
    pub fn new(
        transport: OnvifTransport,
        media2_url: Option<&str>,
        media_url: Option<&str>,
        creds: Option<Credentials>,
    ) -> Self {
        Self {
            media2: media2_url.map(|u| Media2Client::new(transport.clone(), u, creds.clone())),
            media: media_url.map(|u| MediaClient::new(transport, u, creds)),
            media2_silent: AtomicBool::new(false),
        }
    }

    /// Override the per-operation timeout.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.media2 = self.media2.map(|c| c.with_timeout(timeout));
        self.media = self.media.map(|c| c.with_timeout(timeout));
        self
    }

    /// The media profiles.
    pub async fn get_profiles(&self) -> OnvifResult<Vec<MediaProfile>> {
        self.prefer_media2(
            "GetProfiles",
            self.media2.as_ref().map(|c| c.get_profiles()),
            self.media.as_ref().map(|c| c.get_profiles()),
            // Some cameras list Media2 profiles without what is in them.
            |profiles| profiles.iter().any(|p| p.encoding.is_some()),
        )
        .await
    }

    /// The RTSP address of a profile.
    pub async fn get_stream_uri(&self, profile_token: &str) -> OnvifResult<MediaUri> {
        self.prefer_media2(
            "GetStreamUri",
            self.media2
                .as_ref()
                .map(|c| c.get_stream_uri(profile_token)),
            self.media
                .as_ref()
                .map(|c| c.get_stream_uri(profile_token, StreamTransport::RtspUnicast)),
            |_| true,
        )
        .await
    }

    /// The address of a JPEG of a profile.
    pub async fn get_snapshot_uri(&self, profile_token: &str) -> OnvifResult<MediaUri> {
        self.prefer_media2(
            "GetSnapshotUri",
            self.media2
                .as_ref()
                .map(|c| c.get_snapshot_uri(profile_token)),
            self.media
                .as_ref()
                .map(|c| c.get_snapshot_uri(profile_token)),
            |_| true,
        )
        .await
    }

    /// How the video encoders are set.
    pub async fn get_video_encoders(&self) -> OnvifResult<Vec<VideoEncoder>> {
        self.prefer_media2(
            "GetVideoEncoderConfigurations",
            self.media2.as_ref().map(|c| c.get_video_encoders()),
            self.media.as_ref().map(|c| c.get_video_encoders()),
            |encoders| !encoders.is_empty(),
        )
        .await
    }

    /// What one video encoder can be set to, an entry per encoding.
    pub async fn get_video_encoder_options(
        &self,
        encoder_token: &str,
    ) -> OnvifResult<Vec<VideoEncoderOptions>> {
        self.prefer_media2(
            "GetVideoEncoderConfigurationOptions",
            self.media2
                .as_ref()
                .map(|c| c.get_video_encoder_options(encoder_token)),
            self.media
                .as_ref()
                .map(|c| c.get_video_encoder_options(encoder_token)),
            |options| !options.is_empty(),
        )
        .await
    }

    /// The media profiles, each with its RTSP address if the camera gave one.
    pub async fn profiles_with_streams(&self) -> OnvifResult<Vec<(MediaProfile, Option<String>)>> {
        let mut found = Vec::new();
        for p in self.get_profiles().await? {
            let uri = self.get_stream_uri(&p.token).await;
            if let Err(e) = &uri {
                warn!(error = %e, token = %p.token, "GetStreamUri failed for profile.");
            }
            found.push((p, uri.ok().map(|u| u.uri)));
        }
        if found.iter().any(|(_, uri)| uri.is_some()) || self.media2.is_none() {
            return Ok(found);
        }

        // Not one address. The two services can use different profile tokens,
        // and then the older one knows none of those Media2 listed.
        let Some(media) = &self.media else {
            return Ok(found);
        };
        let mut older = Vec::new();
        for p in media.get_profiles().await.unwrap_or_default() {
            if found.iter().any(|(tried, _)| tried.token == p.token) {
                continue;
            }
            let uri = media.get_stream_uri(&p.token, StreamTransport::RtspUnicast);
            if let Ok(uri) = uri.await {
                older.push((p, Some(uri.uri)));
            }
        }
        Ok(if older.is_empty() { found } else { older })
    }

    /// Whether the camera has metadata from its own analytics set up
    /// (Profile M). `None` when it doesn't offer the question, which only
    /// Media2 has.
    pub async fn has_analytics_metadata(&self) -> Option<bool> {
        let media2 = self.media2.as_ref()?;
        if self.media2_silent.load(Ordering::Relaxed) {
            return None;
        }
        media2
            .has_analytics_metadata()
            .await
            .inspect_err(|e| debug!(error = %e, "GetMetadataConfigurations failed."))
            .ok()
    }

    /// Ask Media2, and the older service if that fails or the answer isn't
    /// `usable`. A Media2 answer that isn't usable is still better than an
    /// error from the older service.
    async fn prefer_media2<T>(
        &self,
        operation: &str,
        media2: Option<impl Future<Output = OnvifResult<T>>>,
        media: Option<impl Future<Output = OnvifResult<T>>>,
        usable: impl Fn(&T) -> bool,
    ) -> OnvifResult<T> {
        let skip = media.is_some() && self.media2_silent.load(Ordering::Relaxed);
        let first = match media2 {
            Some(call) if !skip => call.await,
            _ => {
                return match media {
                    Some(call) => call.await,
                    None => Err(OnvifError::Parse("the camera has no media service".into())),
                }
            }
        };
        if matches!(first, Err(OnvifError::Timeout | OnvifError::Http(_))) {
            self.media2_silent.store(true, Ordering::Relaxed);
        }
        match (first, media) {
            (Ok(answer), _) if usable(&answer) => Ok(answer),
            (first, None) => first,
            (first, Some(call)) => {
                let error = first.as_ref().err().map(tracing::field::display);
                debug!(
                    operation,
                    error, "No usable Media2 answer; asking the older Media service."
                );
                match (first, call.await) {
                    (_, Ok(answer)) if usable(&answer) => Ok(answer),
                    (Ok(answer), _) => Ok(answer),
                    (Err(_), older) => older,
                }
            }
        }
    }
}
