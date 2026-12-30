//! ONVIF Media2 service client (Profile T, `ver20/media/wsdl`).
//!
//! The same questions as [`media`](super::media) asks, put the way the newer
//! service wants them, with answers in the same types. This service can name
//! H.265; the older one can't.
//!
//! Many cameras have both services and get this one partly wrong, so callers
//! go through [`camera_media`](super::camera_media), which falls back to the
//! older service.

use std::time::Duration;

use crate::onvif::error::{OnvifError, OnvifResult};
use crate::onvif::media::{
    parse_bool, parse_media_uri, parse_profiles, parse_video_encoders, range, resolutions,
    xml_escape, MediaClient, MediaProfile, MediaUri, VideoEncoder, VideoEncoderOptions,
};
use crate::onvif::transport::OnvifTransport;
use crate::onvif::types::Credentials;
use crate::onvif::xml_tree::Element;

/// ONVIF Media2 service WSDL namespace (`tr2:` by convention).
const MEDIA2_NS: &str = "http://www.onvif.org/ver20/media/wsdl";

/// Media2 service client bound to a single device's Media2 XAddr.
#[derive(Debug, Clone)]
pub struct Media2Client {
    transport: OnvifTransport,
    service_url: String,
    creds: Option<Credentials>,
    timeout: Duration,
}

impl Media2Client {
    /// Construct a client for the given Media2 service XAddr.
    pub fn new(
        transport: OnvifTransport,
        service_url: impl Into<String>,
        creds: Option<Credentials>,
    ) -> Self {
        Self {
            transport,
            service_url: service_url.into(),
            creds,
            timeout: MediaClient::DEFAULT_TIMEOUT,
        }
    }

    /// Override the per-operation timeout.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Call `operation` with the XML of its parameters.
    async fn call(&self, operation: &str, parameters: &str) -> OnvifResult<String> {
        self.transport
            .call(
                &self.service_url,
                &format!("{MEDIA2_NS}/{operation}"),
                &format!(
                    "<tr2:{operation} xmlns:tr2=\"{MEDIA2_NS}\">{parameters}</tr2:{operation}>"
                ),
                self.creds.as_ref(),
                self.timeout,
            )
            .await
    }

    /// `GetProfiles` — the media profiles with their video encoders. Without a
    /// `Type` the camera would leave the encoders out.
    pub async fn get_profiles(&self) -> OnvifResult<Vec<MediaProfile>> {
        let xml = self
            .call("GetProfiles", "<tr2:Type>VideoEncoder</tr2:Type>")
            .await?;
        let mut profiles = parse_profiles(&xml)?;
        for p in &mut profiles {
            p.encoding = p.encoding.take().map(encoding_name);
        }
        Ok(profiles)
    }

    /// `GetStreamUri` — the RTSP address of a profile, with the media over the
    /// RTSP connection. That is what the older service's
    /// [`StreamTransport::RtspUnicast`](super::media::StreamTransport) asks for.
    pub async fn get_stream_uri(&self, profile_token: &str) -> OnvifResult<MediaUri> {
        let parameters = format!(
            "<tr2:Protocol>RTSP</tr2:Protocol><tr2:ProfileToken>{}</tr2:ProfileToken>",
            xml_escape(profile_token)
        );
        parse_media_uri(&self.call("GetStreamUri", &parameters).await?)
    }

    /// `GetSnapshotUri` — the address of a JPEG of a profile.
    pub async fn get_snapshot_uri(&self, profile_token: &str) -> OnvifResult<MediaUri> {
        let parameters = format!(
            "<tr2:ProfileToken>{}</tr2:ProfileToken>",
            xml_escape(profile_token)
        );
        parse_media_uri(&self.call("GetSnapshotUri", &parameters).await?)
    }

    /// `GetVideoEncoderConfigurations` — how the video encoders are set.
    pub async fn get_video_encoders(&self) -> OnvifResult<Vec<VideoEncoder>> {
        let mut encoders =
            parse_video_encoders(&self.call("GetVideoEncoderConfigurations", "").await?)?;
        for e in &mut encoders {
            e.encoding = e.encoding.take().map(encoding_name);
        }
        Ok(encoders)
    }

    /// `GetVideoEncoderConfigurationOptions` — what one encoder can be set to,
    /// an entry per encoding.
    pub async fn get_video_encoder_options(
        &self,
        encoder_token: &str,
    ) -> OnvifResult<Vec<VideoEncoderOptions>> {
        let parameters = format!(
            "<tr2:ConfigurationToken>{}</tr2:ConfigurationToken>",
            xml_escape(encoder_token)
        );
        let xml = self
            .call("GetVideoEncoderConfigurationOptions", &parameters)
            .await?;
        parse_video_encoder_options(&xml)
    }

    /// `GetMetadataConfigurations` — whether one of the camera's metadata
    /// configurations has analytics in it. That is the metadata Profile M is
    /// about: what the camera itself detected.
    pub async fn has_analytics_metadata(&self) -> OnvifResult<bool> {
        parse_has_analytics(&self.call("GetMetadataConfigurations", "").await?)
    }
}

/// This service's name for an encoding as the older service has it, which is
/// what API clients know. Only MPEG-4 differs.
fn encoding_name(encoding: String) -> String {
    match encoding.as_str() {
        "MPV4-ES" => "MPEG4".to_string(),
        _ => encoding,
    }
}

/// Parse a `GetVideoEncoderConfigurationOptionsResponse`: one `<Options>` per
/// encoding, with the lists in attributes.
fn parse_video_encoder_options(xml: &str) -> OnvifResult<Vec<VideoEncoderOptions>> {
    let doc = Element::parse(xml)?;
    let response = doc
        .find("GetVideoEncoderConfigurationOptionsResponse")
        .ok_or_else(|| OnvifError::Parse("no encoder options".to_string()))?;
    Ok(response
        .children("Options")
        .filter_map(|o| {
            let numbers = |name| -> Vec<f32> {
                let list = o.attribute(name).unwrap_or_default().split_whitespace();
                list.filter_map(|v| v.parse().ok()).collect()
            };
            let frame_rates = numbers("FrameRatesSupported");
            let gov = numbers("GovLengthRange");
            Some(VideoEncoderOptions {
                encoding: encoding_name(o.text_of("Encoding")?.to_string()),
                resolutions: resolutions(o),
                frame_rate: bounds(&frame_rates),
                frame_rates,
                bitrate: range(o, "BitrateRange"),
                gov_length: bounds(&gov).map(|(low, high)| (low as u32, high as u32)),
                quality: range(o, "QualityRange"),
                profiles: o
                    .attribute("ProfilesSupported")
                    .unwrap_or_default()
                    .split_whitespace()
                    .map(String::from)
                    .collect(),
            })
        })
        .collect())
}

/// The lowest and highest of `values`, which come in any order.
fn bounds(values: &[f32]) -> Option<(f32, f32)> {
    let low = values.iter().copied().reduce(f32::min)?;
    let high = values.iter().copied().reduce(f32::max)?;
    Some((low, high))
}

/// Whether a `GetMetadataConfigurationsResponse` has a configuration with
/// `<Analytics>` on.
fn parse_has_analytics(xml: &str) -> OnvifResult<bool> {
    let doc = Element::parse(xml)?;
    let response = doc
        .find("GetMetadataConfigurationsResponse")
        .ok_or_else(|| OnvifError::Parse("no metadata configurations".to_string()))?;
    let on = response
        .children("Configurations")
        .any(|c| c.text_of("Analytics").and_then(parse_bool) == Some(true));
    Ok(on)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn envelope(body: &str) -> String {
        // Prefixes of the camera's own choosing.
        format!(
            "<e:Envelope xmlns:e=\"http://www.w3.org/2003/05/soap-envelope\" \
             xmlns:m=\"{MEDIA2_NS}\" xmlns=\"http://www.onvif.org/ver10/schema\">\
             <e:Body>{body}</e:Body></e:Envelope>"
        )
    }

    #[test]
    fn options_without_their_lists_still_parse() {
        let xml = envelope(
            "<m:GetVideoEncoderConfigurationOptionsResponse>\
             <m:Options><Encoding>MPV4-ES</Encoding>\
             <ResolutionsAvailable><Width>704</Width><Height>576</Height></ResolutionsAvailable>\
             <ResolutionsAvailable><Width>wide</Width></ResolutionsAvailable></m:Options>\
             <m:Options><QualityRange><Min>1</Min><Max>5</Max></QualityRange></m:Options>\
             </m:GetVideoEncoderConfigurationOptionsResponse>",
        );
        let options = parse_video_encoder_options(&xml).unwrap();
        // The second has no encoding, so there is nothing to say it is for.
        assert_eq!(
            options,
            [VideoEncoderOptions {
                encoding: "MPEG4".to_string(),
                resolutions: vec![(704, 576)],
                ..Default::default()
            }]
        );
    }

    #[test]
    fn analytics_metadata_has_to_be_on() {
        for (configurations, expected) in [
            ("", false),
            ("<m:Configurations token=\"a\"/>", false),
            (
                "<m:Configurations token=\"a\"><Analytics>false</Analytics></m:Configurations>",
                false,
            ),
            (
                "<m:Configurations token=\"a\"/>\
                 <m:Configurations token=\"b\"><Analytics>1</Analytics></m:Configurations>",
                true,
            ),
        ] {
            let xml = envelope(&format!(
                "<m:GetMetadataConfigurationsResponse>{configurations}\
                 </m:GetMetadataConfigurationsResponse>"
            ));
            assert_eq!(parse_has_analytics(&xml).unwrap(), expected, "{xml}");
        }
        // Not an answer to the question at all.
        assert!(parse_has_analytics(&envelope("<m:Other/>")).is_err());
    }
}
