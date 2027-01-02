//! Serve the tests' fake ONVIF camera, to try `/api/v3/discovery/inspect`
//! against a running zm-api.
//!
//! zm-api refuses to connect to the machine it runs on, so give the fake an
//! address of its own, such as a container's:
//!
//! ```text
//! cargo build --example fake_onvif_camera
//! docker run --rm -v "$PWD/target/debug/examples:/x:ro" ubuntu:24.04 \
//!     /x/fake_onvif_camera both sha-256
//! ```
//!
//! The first argument is `media`, `media2`, `both`, `faults`, `lists-only`,
//! `hollow` or `hangs`. The second is the login it asks for: `open`,
//! `ws-security`, `md5` or `sha-256`. The user is `admin` and the password
//! `camera-password`.

#[path = "../tests/common/fake_onvif_camera.rs"]
mod fake;

use fake::{Auth, Behaviour, FakeCamera, Media2};

#[tokio::main]
async fn main() {
    let mut args = std::env::args().skip(1);
    let services = args.next().unwrap_or_else(|| "both".to_string());
    let (media, media2) = match services.as_str() {
        "media" => (true, Media2::Absent),
        "media2" => (false, Media2::Works),
        "both" => (true, Media2::Works),
        "faults" => (true, Media2::Faults),
        "lists-only" => (true, Media2::ListsOnly),
        "hollow" => (true, Media2::Hollow),
        "hangs" => (true, Media2::Hangs),
        other => panic!("unknown services: {other}"),
    };
    let login = args.next().unwrap_or_else(|| "open".to_string());
    let auth = match login.as_str() {
        "open" => Auth::Open,
        "ws-security" => Auth::WsSecurity,
        "md5" => Auth::HttpDigest("MD5"),
        "sha-256" => Auth::HttpDigest("SHA-256"),
        other => panic!("unknown login: {other}"),
    };
    let behaviour = Behaviour {
        media,
        media2,
        auth,
        ..Default::default()
    };
    println!("port 8000, services {services}, login {login}");
    FakeCamera::listen("0.0.0.0:8000", behaviour)
        .await
        .wait()
        .await;
}
