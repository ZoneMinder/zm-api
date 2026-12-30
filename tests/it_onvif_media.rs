//! What zm-api reads from an ONVIF camera, tested against a fake one
//! (`common/fake_onvif_camera.rs`). No database and no real camera.

use std::time::Duration;

use crate::common::fake_onvif_camera::{
    Auth, Behaviour, FakeCamera, Media2, ADDRESS, PASSWORD, USER,
};
use zm_api::onvif::camera_media::CameraMedia;
use zm_api::onvif::device::DeviceClient;
use zm_api::onvif::media::{VideoEncoder, VideoEncoderOptions};
use zm_api::onvif::{Credentials, OnvifError, OnvifTransport};
use zm_api::service::discovery::{inspect_device, InspectProfile, InspectResult};

fn login(password: &str) -> Option<Credentials> {
    Some(Credentials::new(USER, password))
}

fn device(camera: &FakeCamera, creds: Option<Credentials>) -> DeviceClient {
    DeviceClient::new(OnvifTransport::new(camera.proxied_client()), ADDRESS, creds)
}

async fn with_auth(auth: Auth) -> FakeCamera {
    FakeCamera::start(Behaviour {
        auth,
        ..Default::default()
    })
    .await
}

#[tokio::test]
async fn logs_in_the_way_the_camera_asks() {
    for auth in [
        Auth::WsSecurity,
        Auth::HttpDigest("MD5"),
        Auth::HttpDigest("SHA-256"),
    ] {
        let camera = with_auth(auth).await;
        let info = device(&camera, login(PASSWORD))
            .get_device_information()
            .await
            .unwrap_or_else(|e| panic!("{auth:?}: {e}"));
        assert_eq!(info.model.as_deref(), Some("FC-T1"), "{auth:?}");
    }
}

/// One more try with HTTP Digest is all a wrong password gets: cameras lock an
/// account after a few.
#[tokio::test]
async fn a_wrong_password_is_an_auth_error_after_one_digest_try() {
    let camera = with_auth(Auth::HttpDigest("MD5")).await;
    let err = device(&camera, login("wrong"))
        .get_device_information()
        .await
        .unwrap_err();
    assert!(matches!(err, OnvifError::Auth), "{err:?}");
    assert_eq!(camera.authorizations().len(), 1);

    // No login to give, so nothing to answer the challenge with.
    let camera = with_auth(Auth::HttpDigest("MD5")).await;
    let err = device(&camera, None)
        .get_device_information()
        .await
        .unwrap_err();
    assert!(matches!(err, OnvifError::Auth), "{err:?}");
    assert!(camera.authorizations().is_empty());
}

/// HTTP Basic sends the password in the clear.
#[tokio::test]
async fn never_answers_a_basic_challenge() {
    let camera = with_auth(Auth::HttpBasic).await;
    let err = device(&camera, login(PASSWORD))
        .get_device_information()
        .await
        .unwrap_err();
    assert!(matches!(err, OnvifError::Auth), "{err:?}");
    assert!(camera.authorizations().is_empty());
}

const HOST: &str = "10.254.213.77";

async fn camera(media: bool, media2: Media2) -> FakeCamera {
    FakeCamera::start(Behaviour {
        media,
        media2,
        ..Default::default()
    })
    .await
}

async fn inspect(camera: &FakeCamera) -> InspectResult {
    let transport = OnvifTransport::new(camera.proxied_client());
    inspect_device(transport, ADDRESS, login(PASSWORD))
        .await
        .unwrap()
}

/// The client `inspect` uses, for the calls it doesn't make.
fn media_of(camera: &FakeCamera, media: bool, media2: Media2) -> CameraMedia {
    let media2_url = format!("http://{HOST}/onvif/media2_service");
    let media_url = format!("http://{HOST}/onvif/media_service");
    CameraMedia::new(
        OnvifTransport::new(camera.proxied_client()),
        (media2 != Media2::Absent).then_some(media2_url.as_str()),
        media.then_some(media_url.as_str()),
        None,
    )
}

fn profile(
    token: &str,
    name: &str,
    encoder: Option<(&str, u32, u32)>,
    stream_uri: String,
) -> InspectProfile {
    InspectProfile {
        token: token.to_string(),
        name: Some(name.to_string()),
        encoding: encoder.map(|(e, ..)| e.to_string()),
        width: encoder.map(|(_, w, _)| w),
        height: encoder.map(|(.., h)| h),
        stream_uri: Some(stream_uri),
    }
}

/// What the older service says. It can't name the main stream's H.265.
fn from_media() -> Vec<InspectProfile> {
    let uri = |token| format!("rtsp://{HOST}/media/{token}");
    vec![
        profile("Profile_1", "MainStream", None, uri("Profile_1")),
        profile(
            "Profile_2",
            "SubStream",
            Some(("H264", 640, 360)),
            uri("Profile_2"),
        ),
    ]
}

fn from_media2() -> Vec<InspectProfile> {
    let uri = |token| format!("rtsp://{HOST}/media2/stream?a=1&p={token}");
    vec![
        profile(
            "Profile_1",
            "MainStream",
            Some(("H265", 3840, 2160)),
            uri("Profile_1"),
        ),
        profile(
            "Profile_2",
            "SubStream",
            Some(("H264", 640, 360)),
            uri("Profile_2"),
        ),
    ]
}

#[tokio::test]
async fn a_media_only_camera_is_read_as_before() {
    let camera = camera(true, Media2::Absent).await;
    let result = inspect(&camera).await;
    assert_eq!(result.profiles, from_media());
    assert_eq!(
        result.media_service,
        Some(format!("http://{HOST}/onvif/media_service"))
    );
    assert_eq!(result.analytics_metadata, None);
}

#[tokio::test]
async fn a_media2_only_camera_is_read_with_media2() {
    let camera = camera(false, Media2::Works).await;
    let result = inspect(&camera).await;
    assert_eq!(result.profiles, from_media2());
    assert_eq!(
        result.media_service,
        Some(format!("http://{HOST}/onvif/media2_service"))
    );
    assert_eq!(result.analytics_metadata, Some(true));
}

#[tokio::test]
async fn media2_is_preferred_when_a_camera_has_both() {
    let camera = camera(true, Media2::Works).await;
    let result = inspect(&camera).await;
    assert_eq!(result.profiles, from_media2());
    assert_eq!(camera.calls_to("media"), 0, "{:?}", camera.calls());
    // Clients have always been given the older service's address here.
    assert_eq!(
        result.media_service,
        Some(format!("http://{HOST}/onvif/media_service"))
    );
}

#[tokio::test]
async fn media2_that_gives_no_usable_answer_changes_nothing() {
    // `Hollow` answers the metadata question: it has none.
    for (media2, analytics) in [(Media2::Faults, None), (Media2::Hollow, Some(false))] {
        let camera = camera(true, media2).await;
        let result = inspect(&camera).await;
        assert_eq!(result.profiles, from_media(), "{media2:?}");
        assert_eq!(result.analytics_metadata, analytics, "{media2:?}");
    }
}

/// Media2 lists its own profile tokens and won't give an address for them.
/// The older service works, but with tokens of its own.
#[tokio::test]
async fn profiles_come_from_the_service_that_has_addresses_for_them() {
    let camera = camera(true, Media2::ListsOnly).await;
    assert_eq!(inspect(&camera).await.profiles, from_media());
}

#[tokio::test]
async fn a_camera_with_only_faulty_media2_is_still_identified() {
    let camera = camera(false, Media2::Faults).await;
    let result = inspect(&camera).await;
    assert_eq!(result.model.as_deref(), Some("FC-T1"));
    assert!(result.profiles.is_empty());
}

/// Each unanswered call costs a whole timeout, so Media2 gets one.
#[tokio::test]
async fn media2_that_hangs_is_asked_once() {
    let camera = camera(true, Media2::Hangs).await;
    let media = media_of(&camera, true, Media2::Hangs).with_timeout(Duration::from_millis(500));
    let profiles = media.profiles_with_streams().await.unwrap();
    let uris: Vec<_> = profiles.into_iter().filter_map(|(_, uri)| uri).collect();
    assert_eq!(
        uris,
        [
            format!("rtsp://{HOST}/media/Profile_1"),
            format!("rtsp://{HOST}/media/Profile_2")
        ]
    );
    assert_eq!(media.has_analytics_metadata().await, None);
    assert_eq!(camera.calls_to("media2"), 1, "{:?}", camera.calls());
}

#[tokio::test]
async fn a_whole_inspection_works_with_each_login() {
    for auth in [
        Auth::WsSecurity,
        Auth::HttpDigest("MD5"),
        Auth::HttpDigest("SHA-256"),
    ] {
        for (media2, expected) in [
            (Media2::Works, from_media2()),
            (Media2::Faults, from_media()),
        ] {
            let camera = FakeCamera::start(Behaviour {
                media2,
                auth,
                ..Default::default()
            })
            .await;
            assert_eq!(
                inspect(&camera).await.profiles,
                expected,
                "{auth:?} {media2:?}"
            );
        }
    }
}

#[tokio::test]
async fn analytics_metadata_that_is_off_is_reported_as_off() {
    let camera = FakeCamera::start(Behaviour {
        analytics: false,
        ..Default::default()
    })
    .await;
    assert_eq!(inspect(&camera).await.analytics_metadata, Some(false));
}

#[tokio::test]
async fn snapshot_addresses_fall_back_too() {
    for (service, media, media2) in [
        ("media", true, Media2::Absent),
        ("media2", false, Media2::Works),
        ("media2", true, Media2::Works),
        ("media", true, Media2::Faults),
        ("media", true, Media2::Hollow),
    ] {
        let camera = camera(media, media2).await;
        let uri = media_of(&camera, media, media2)
            .get_snapshot_uri("Profile_2")
            .await
            .unwrap()
            .uri;
        let expected = match service {
            "media" => format!("http://{HOST}/media/snapshot?p=Profile_2"),
            _ => format!("http://{HOST}/media2/snapshot?a=1&p=Profile_2"),
        };
        assert_eq!(uri, expected, "{media} {media2:?}");
    }
}

#[tokio::test]
async fn encoder_settings_and_options_come_from_media2() {
    let camera = camera(true, Media2::Works).await;
    let media = media_of(&camera, true, Media2::Works);

    let encoders = media.get_video_encoders().await.unwrap();
    assert_eq!(encoders.len(), 2);
    assert_eq!(
        encoders[0],
        VideoEncoder {
            token: "Encoder_1".to_string(),
            name: Some("Encoder_1".to_string()),
            encoding: Some("H265".to_string()),
            width: Some(3840),
            height: Some(2160),
            frame_rate: Some(12.5),
            bitrate: Some(4096),
            gov_length: Some(50),
            profile: Some("Main".to_string()),
        }
    );

    let options = media.get_video_encoder_options("Encoder_1").await.unwrap();
    assert_eq!(options.len(), 2);
    assert_eq!(
        options[0],
        VideoEncoderOptions {
            encoding: "H265".to_string(),
            resolutions: vec![(3840, 2160), (1920, 1080)],
            frame_rate: Some((1.0, 25.0)),
            frame_rates: vec![25.0, 20.0, 12.5, 1.0],
            bitrate: Some((32, 16384)),
            gov_length: Some((1, 400)),
            quality: Some((0.0, 5.0)),
            profiles: vec!["Main".to_string(), "Main10".to_string()],
        }
    );
    assert_eq!(options[1].encoding, "H264");
    assert_eq!(camera.calls_to("media"), 0);
}

#[tokio::test]
async fn encoder_settings_and_options_fall_back_to_media() {
    for media2 in [Media2::Absent, Media2::Faults, Media2::Hollow] {
        let camera = camera(true, media2).await;
        let media = media_of(&camera, true, media2);
        assert_eq!(
            media.get_video_encoders().await.unwrap(),
            [VideoEncoder {
                token: "Encoder_2".to_string(),
                name: Some("Encoder_2".to_string()),
                encoding: Some("H264".to_string()),
                width: Some(640),
                height: Some(360),
                frame_rate: Some(12.0),
                bitrate: Some(512),
                gov_length: Some(50),
                profile: Some("Main".to_string()),
            }],
            "{media2:?}"
        );
        assert_eq!(
            media.get_video_encoder_options("Encoder_2").await.unwrap(),
            [VideoEncoderOptions {
                encoding: "H264".to_string(),
                resolutions: vec![(640, 360)],
                frame_rate: Some((1.0, 25.0)),
                frame_rates: vec![],
                bitrate: Some((32, 8192)),
                gov_length: Some((1, 250)),
                quality: Some((0.0, 5.0)),
                profiles: vec!["Main".to_string(), "High".to_string()],
            }],
            "{media2:?}"
        );
    }
}
