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

use quick_xml::events::Event;
use quick_xml::reader::Reader;

use crate::onvif::error::{OnvifError, OnvifResult};
use crate::onvif::media::{
    local_name, parse_bool, parse_media_uri, parse_profiles, xml_escape, MediaClient, MediaProfile,
    MediaUri,
};
use crate::onvif::transport::OnvifTransport;
use crate::onvif::types::Credentials;
use crate::onvif::xml::text_content;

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

/// Whether a `GetMetadataConfigurationsResponse` has a configuration with
/// `<Analytics>` on.
fn parse_has_analytics(xml: &str) -> OnvifResult<bool> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().expand_empty_elements = true;

    let mut open: Vec<String> = Vec::new();
    let mut answered = false;
    let mut on = false;
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => open.push(local_name(e.name().as_ref())),
            Ok(Event::Text(t)) => {
                if let [.., parent, element] = open.as_slice() {
                    if parent == "Configurations" && element == "Analytics" {
                        on |= parse_bool(&text_content(&t)) == Some(true);
                    }
                }
            }
            Ok(Event::End(_)) => {
                let closed = open.pop();
                answered |= closed.as_deref() == Some("GetMetadataConfigurationsResponse");
            }
            Ok(Event::Eof) if answered => return Ok(on),
            Ok(Event::Eof) => {
                return Err(OnvifError::Parse("no metadata configurations".to_string()))
            }
            Err(e) => {
                return Err(OnvifError::Parse(format!(
                    "GetMetadataConfigurations XML: {e}"
                )))
            }
            _ => {}
        }
    }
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
        // Not an answer to the question at all, and one that is cut short.
        assert!(parse_has_analytics(&envelope("<m:Other/>")).is_err());
        assert!(parse_has_analytics("<m:GetMetadataConfigurationsResponse>").is_err());
    }
}
