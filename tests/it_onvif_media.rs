//! What zm-api reads from an ONVIF camera, tested against a fake one
//! (`common/fake_onvif_camera.rs`). No database and no real camera.

use crate::common::fake_onvif_camera::{Auth, Behaviour, FakeCamera, ADDRESS, PASSWORD, USER};
use zm_api::onvif::device::DeviceClient;
use zm_api::onvif::{Credentials, OnvifError, OnvifTransport};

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
