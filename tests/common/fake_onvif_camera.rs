//! A stand-in for an ONVIF camera.
//!
//! It answers the Device, Media and Media2 calls zm-api makes when it inspects
//! a camera. The replies follow the official WSDL and schema
//! (`ver10/media/wsdl`, `ver20/media/wsdl`, `ver10/schema`), and it is strict
//! about the requests: the operation has to carry the right namespace, and it
//! checks the login itself instead of trusting zm-api's own code.
//!
//! The two media services give different stream addresses, so a test can tell
//! which one an answer came from. The main stream is H.265, which the older
//! service has no name for.
//!
//! zm-api never connects to the machine it runs on, so tests reach the fake
//! through [`FakeCamera::proxied_client`]. To try it with a running zm-api, see
//! `examples/fake_onvif_camera.rs`.
#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use quick_xml::events::Event;
use quick_xml::name::ResolveResult;
use quick_xml::reader::NsReader;
use sha2::Digest as _;

pub const USER: &str = "admin";
pub const PASSWORD: &str = "camera-password";

/// Where tests say the camera is. Nothing connects to this address: the
/// proxied client takes the request to the fake.
pub const ADDRESS: &str = "http://10.254.213.77/onvif/device_service";

const DEVICE_NS: &str = "http://www.onvif.org/ver10/device/wsdl";
const MEDIA_NS: &str = "http://www.onvif.org/ver10/media/wsdl";
const MEDIA2_NS: &str = "http://www.onvif.org/ver20/media/wsdl";

/// How the camera's Media2 service behaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Media2 {
    /// Not there.
    Absent,
    Works,
    /// Advertised, but every call is a SOAP fault.
    Faults,
    /// `GetProfiles` works, with tokens the older service doesn't know. The
    /// rest are faults.
    ListsOnly,
    /// Answers without content: profiles that hold no configuration, empty
    /// addresses.
    Hollow,
    /// Accepts the request and never answers.
    Hangs,
}

/// The login the camera asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Auth {
    Open,
    /// A WS-Security UsernameToken in the SOAP header.
    WsSecurity,
    /// HTTP Digest with this algorithm (`MD5` or `SHA-256`). A WS-Security
    /// header doesn't count.
    HttpDigest(&'static str),
    /// HTTP Basic, which would send the password in the clear.
    HttpBasic,
}

#[derive(Debug, Clone, Copy)]
pub struct Behaviour {
    /// Whether the older Media service is there.
    pub media: bool,
    pub media2: Media2,
    pub auth: Auth,
    /// Whether the metadata configuration includes analytics.
    pub analytics: bool,
}

impl Default for Behaviour {
    fn default() -> Self {
        Self {
            media: true,
            media2: Media2::Works,
            auth: Auth::Open,
            analytics: true,
        }
    }
}

struct Camera {
    behaviour: Behaviour,
    calls: Mutex<Vec<String>>,
    authorizations: Mutex<Vec<String>>,
    nonces: Mutex<Vec<String>>,
}

/// A running fake camera. Dropping it stops the server.
pub struct FakeCamera {
    port: u16,
    camera: Arc<Camera>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for FakeCamera {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl FakeCamera {
    pub async fn start(behaviour: Behaviour) -> Self {
        Self::listen("127.0.0.1:0", behaviour).await
    }

    pub async fn listen(bind: &str, behaviour: Behaviour) -> Self {
        let listener = tokio::net::TcpListener::bind(bind).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let camera = Arc::new(Camera {
            behaviour,
            calls: Mutex::default(),
            authorizations: Mutex::default(),
            nonces: Mutex::default(),
        });
        let app = axum::Router::new()
            .fallback(answer)
            .with_state(camera.clone());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { port, camera, task }
    }

    /// A client that takes every request to this fake, whatever address it
    /// is for.
    pub fn proxied_client(&self) -> reqwest::Client {
        let proxy = reqwest::Proxy::http(format!("http://127.0.0.1:{}", self.port)).unwrap();
        reqwest::Client::builder()
            .proxy(proxy)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap()
    }

    /// The calls that got past the login, as `media2:GetProfiles`.
    pub fn calls(&self) -> Vec<String> {
        self.camera.calls.lock().unwrap().clone()
    }

    /// How many calls the given service answered.
    pub fn calls_to(&self, service: &str) -> usize {
        let prefix = format!("{service}:");
        let calls = self.calls();
        calls.iter().filter(|c| c.starts_with(&prefix)).count()
    }

    /// Every `Authorization` header received.
    pub fn authorizations(&self) -> Vec<String> {
        self.camera.authorizations.lock().unwrap().clone()
    }

    /// Wait for the server to end, which it doesn't by itself.
    pub async fn wait(mut self) {
        let _ = (&mut self.task).await;
    }
}

/// The operation in a SOAP request: its namespace, name and the text of the
/// elements in it.
struct Operation {
    namespace: String,
    name: String,
    fields: Vec<(String, String)>,
}

impl Operation {
    fn field(&self, name: &str) -> Option<&str> {
        let found = self.fields.iter().find(|(n, _)| n == name);
        found.map(|(_, v)| v.as_str())
    }

    fn parse(xml: &str) -> Option<Self> {
        let mut reader = NsReader::from_str(xml);
        let mut path: Vec<String> = Vec::new();
        let mut op: Option<Operation> = None;
        let mut text = String::new();
        loop {
            let (ns, event) = reader.read_resolved_event().ok()?;
            let ns = match ns {
                ResolveResult::Bound(n) => n.as_ref().to_string(),
                _ => String::new(),
            };
            match event {
                Event::Start(e) => {
                    let name = e.local_name().as_ref().to_string();
                    if op.is_none() && path.last().is_some_and(|p| p == "Body") {
                        op = Some(Operation::new(ns, name.clone()));
                    }
                    text.clear();
                    path.push(name);
                }
                Event::Empty(e) if path.last().is_some_and(|p| p == "Body") => {
                    op = Some(Operation::new(ns, e.local_name().as_ref().to_string()));
                }
                Event::Text(t) => text.push_str(&t.xml10_content()),
                Event::GeneralRef(r) => {
                    let name: &str = &r;
                    text.push_str(quick_xml::escape::resolve_predefined_entity(name)?);
                }
                Event::End(_) => {
                    let name = path.pop()?;
                    if let Some(op) = op.as_mut() {
                        op.fields.push((name, std::mem::take(&mut text)));
                    }
                }
                Event::Eof => return op,
                _ => {}
            }
        }
    }

    fn new(namespace: String, name: String) -> Self {
        Self {
            namespace,
            name,
            fields: Vec::new(),
        }
    }
}

async fn answer(
    State(camera): State<Arc<Camera>>,
    uri: Uri,
    headers: HeaderMap,
    body: String,
) -> Response {
    let Some(op) = Operation::parse(&body) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let (service, namespace) = match uri.path() {
        "/onvif/device_service" => ("device", DEVICE_NS),
        "/onvif/media_service" if camera.behaviour.media => ("media", MEDIA_NS),
        "/onvif/media2_service" if camera.behaviour.media2 != Media2::Absent => {
            ("media2", MEDIA2_NS)
        }
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    if op.namespace != namespace {
        return fault("ter:ActionNotSupported", "wrong namespace");
    }
    // The specification lets anyone ask which services there are.
    if op.name != "GetServices" {
        if let Some(refusal) = camera.refuse_login(&uri, &headers, &body) {
            return refusal;
        }
    }
    camera
        .calls
        .lock()
        .unwrap()
        .push(format!("{service}:{}", op.name));

    let host = headers[header::HOST].to_str().unwrap();
    match service {
        "device" => camera.device(&op, host),
        "media" => media(&op, host),
        _ => camera.media2(&op, host).await,
    }
}

impl Camera {
    /// The answer to a request without the right login, `None` if it has it.
    fn refuse_login(&self, uri: &Uri, headers: &HeaderMap, body: &str) -> Option<Response> {
        let authorization = headers
            .get(header::AUTHORIZATION)
            .map(|v| v.to_str().unwrap().to_string());
        if let Some(a) = &authorization {
            self.authorizations.lock().unwrap().push(a.clone());
        }
        match self.behaviour.auth {
            Auth::Open => None,
            Auth::WsSecurity if ws_security_ok(body) => None,
            Auth::WsSecurity => Some(fault("ter:NotAuthorized", "Sender not authorized")),
            Auth::HttpDigest(algorithm) => {
                // The core specification asks clients not to send both.
                if authorization.is_some() && body.contains("UsernameToken") {
                    return Some(fault("ter:InvalidArgVal", "two logins in one request"));
                }
                if authorization.is_some_and(|a| self.digest_ok(algorithm, &a, uri)) {
                    return None;
                }
                let nonce = uuid::Uuid::new_v4().simple().to_string();
                self.nonces.lock().unwrap().push(nonce.clone());
                Some(challenge(format!(
                    "Digest realm=\"fake camera\", qop=\"auth\", algorithm={algorithm}, \
                     nonce=\"{nonce}\", opaque=\"5b6ea228\""
                )))
            }
            Auth::HttpBasic => Some(challenge("Basic realm=\"fake camera\"".to_string())),
        }
    }

    /// RFC 7616 `qop=auth`. A nonce works once.
    fn digest_ok(&self, algorithm: &str, authorization: &str, uri: &Uri) -> bool {
        let Some(rest) = authorization.strip_prefix("Digest ") else {
            return false;
        };
        let params: HashMap<&str, &str> = rest
            .split(',')
            .filter_map(|p| p.trim().split_once('='))
            .map(|(k, v)| (k, v.trim_matches('"')))
            .collect();
        let get = |k: &str| params.get(k).copied().unwrap_or_default();
        let hash = |s: String| -> String {
            match algorithm {
                "MD5" => hex(&md5::Md5::digest(s)),
                _ => hex(&sha2::Sha256::digest(s)),
            }
        };
        let path = uri.path_and_query().unwrap().as_str();
        let login = hash(format!("{USER}:fake camera:{PASSWORD}"));
        let request = hash(format!("POST:{path}"));
        let expected = hash(format!(
            "{login}:{}:{}:{}:auth:{request}",
            get("nonce"),
            get("nc"),
            get("cnonce")
        ));
        let mut nonces = self.nonces.lock().unwrap();
        let Some(i) = nonces.iter().position(|n| n == get("nonce")) else {
            return false;
        };
        nonces.remove(i);
        get("username") == USER && get("uri") == path && get("response") == expected
    }

    fn device(&self, op: &Operation, host: &str) -> Response {
        match op.name.as_str() {
            "GetDeviceInformation" => soap(
                "<tds:GetDeviceInformationResponse>\
                 <tds:Manufacturer>Fake</tds:Manufacturer>\
                 <tds:Model>FC-T1</tds:Model>\
                 <tds:FirmwareVersion>1.0</tds:FirmwareVersion>\
                 <tds:SerialNumber>0001</tds:SerialNumber>\
                 <tds:HardwareId>FC</tds:HardwareId>\
                 </tds:GetDeviceInformationResponse>",
            ),
            "GetServices" => {
                let mut services = vec![(DEVICE_NS, "device_service")];
                // Newest first, so nothing passes by taking the last one.
                if self.behaviour.media2 != Media2::Absent {
                    services.push((MEDIA2_NS, "media2_service"));
                }
                if self.behaviour.media {
                    services.push((MEDIA_NS, "media_service"));
                }
                let list: String = services
                    .iter()
                    .map(|(ns, path)| {
                        format!(
                            "<tds:Service><tds:Namespace>{ns}</tds:Namespace>\
                             <tds:XAddr>http://{host}/onvif/{path}</tds:XAddr>\
                             <tds:Version><tt:Major>2</tt:Major><tt:Minor>60</tt:Minor></tds:Version>\
                             </tds:Service>"
                        )
                    })
                    .collect();
                soap(&format!(
                    "<tds:GetServicesResponse>{list}</tds:GetServicesResponse>"
                ))
            }
            _ => fault("ter:ActionNotSupported", "not supported"),
        }
    }

    async fn media2(&self, op: &Operation, host: &str) -> Response {
        let known: &[&str] = match self.behaviour.media2 {
            Media2::Faults => return fault("ter:ActionNotSupported", "not supported"),
            Media2::ListsOnly if op.name != "GetProfiles" => {
                return fault("ter:ActionNotSupported", "not supported")
            }
            Media2::Hangs => {
                tokio::time::sleep(Duration::from_secs(600)).await;
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            Media2::Hollow => return hollow(op),
            Media2::ListsOnly => &["Media2_Main", "Media2_Sub"],
            _ => &["Profile_1", "Profile_2"],
        };
        let encoders = [
            encoder2("VideoEncoder", "Encoder_1", "H265", 3840, 2160),
            encoder2("VideoEncoder", "Encoder_2", "H264", 640, 360),
        ];
        match op.name.as_str() {
            "GetProfiles" => {
                // Without a Type the specification has the profiles come back
                // bare.
                let wanted = matches!(op.field("Type"), Some("All" | "VideoEncoder"));
                let list: String = known
                    .iter()
                    .zip(["MainStream", "SubStream"])
                    .zip(&encoders)
                    .map(|((token, name), encoder)| {
                        let configurations = if wanted {
                            format!("<tr2:Configurations>{encoder}</tr2:Configurations>")
                        } else {
                            String::new()
                        };
                        format!(
                            "<tr2:Profiles token=\"{token}\" fixed=\"true\">\
                             <tr2:Name>{name}</tr2:Name>{configurations}</tr2:Profiles>"
                        )
                    })
                    .collect();
                soap(&format!(
                    "<tr2:GetProfilesResponse>{list}</tr2:GetProfilesResponse>"
                ))
            }
            "GetStreamUri" | "GetSnapshotUri" => {
                let token = op.field("ProfileToken").unwrap_or_default();
                if !known.contains(&token) {
                    return fault("ter:NoProfile", "no such profile");
                }
                let address = match (op.name.as_str(), op.field("Protocol")) {
                    ("GetSnapshotUri", _) => {
                        format!("http://{host}/media2/snapshot?a=1&amp;p={token}")
                    }
                    (_, Some("RTSP")) => format!("rtsp://{host}/media2/stream?a=1&amp;p={token}"),
                    _ => return fault("ter:InvalidStreamSetup", "protocol not supported"),
                };
                soap(&format!(
                    "<tr2:{op}Response><tr2:Uri>{address}</tr2:Uri></tr2:{op}Response>",
                    op = op.name
                ))
            }
            "GetVideoEncoderConfigurations" => soap(&format!(
                "<tr2:GetVideoEncoderConfigurationsResponse>{}{}\
                 </tr2:GetVideoEncoderConfigurationsResponse>",
                encoder2("Configurations", "Encoder_1", "H265", 3840, 2160),
                encoder2("Configurations", "Encoder_2", "H264", 640, 360),
            )),
            "GetVideoEncoderConfigurationOptions" => soap(
                "<tr2:GetVideoEncoderConfigurationOptionsResponse>\
                 <tr2:Options GovLengthRange=\"1 400\" FrameRatesSupported=\"25 20 12.5 1\" \
                 ProfilesSupported=\"Main Main10\" ConstantBitRateSupported=\"true\">\
                 <tt:Encoding>H265</tt:Encoding>\
                 <tt:QualityRange><tt:Min>0</tt:Min><tt:Max>5</tt:Max></tt:QualityRange>\
                 <tt:ResolutionsAvailable><tt:Width>3840</tt:Width><tt:Height>2160</tt:Height></tt:ResolutionsAvailable>\
                 <tt:ResolutionsAvailable><tt:Width>1920</tt:Width><tt:Height>1080</tt:Height></tt:ResolutionsAvailable>\
                 <tt:BitrateRange><tt:Min>32</tt:Min><tt:Max>16384</tt:Max></tt:BitrateRange>\
                 </tr2:Options>\
                 <tr2:Options GovLengthRange=\"1 250\" FrameRatesSupported=\"25 1\" \
                 ProfilesSupported=\"Main High\">\
                 <tt:Encoding>H264</tt:Encoding>\
                 <tt:QualityRange><tt:Min>0</tt:Min><tt:Max>5</tt:Max></tt:QualityRange>\
                 <tt:ResolutionsAvailable><tt:Width>640</tt:Width><tt:Height>360</tt:Height></tt:ResolutionsAvailable>\
                 <tt:BitrateRange><tt:Min>32</tt:Min><tt:Max>8192</tt:Max></tt:BitrateRange>\
                 </tr2:Options>\
                 </tr2:GetVideoEncoderConfigurationOptionsResponse>",
            ),
            "GetMetadataConfigurations" => soap(&format!(
                "<tr2:GetMetadataConfigurationsResponse>\
                 <tr2:Configurations token=\"Metadata_1\">\
                 <tt:Name>Metadata</tt:Name><tt:UseCount>1</tt:UseCount>\
                 <tt:Analytics>{}</tt:Analytics>{MULTICAST}\
                 <tt:SessionTimeout>PT60S</tt:SessionTimeout>\
                 </tr2:Configurations>\
                 </tr2:GetMetadataConfigurationsResponse>",
                self.behaviour.analytics
            )),
            _ => fault("ter:ActionNotSupported", "not supported"),
        }
    }
}

/// The older Media service. It has no name for H.265, so the main profile
/// comes without an encoder.
fn media(op: &Operation, host: &str) -> Response {
    match op.name.as_str() {
        "GetProfiles" => soap(&format!(
            "<trt:GetProfilesResponse>\
             <trt:Profiles token=\"Profile_1\" fixed=\"true\"><tt:Name>MainStream</tt:Name></trt:Profiles>\
             <trt:Profiles token=\"Profile_2\" fixed=\"true\"><tt:Name>SubStream</tt:Name>{}</trt:Profiles>\
             </trt:GetProfilesResponse>",
            encoder("tt:VideoEncoderConfiguration")
        )),
        "GetStreamUri" | "GetSnapshotUri" => {
            let token = op.field("ProfileToken").unwrap_or_default();
            if !["Profile_1", "Profile_2"].contains(&token) {
                return fault("ter:NoProfile", "no such profile");
            }
            let address = match (op.name.as_str(), op.field("Stream"), op.field("Protocol")) {
                ("GetSnapshotUri", ..) => format!("http://{host}/media/snapshot?p={token}"),
                (_, Some("RTP-Unicast"), Some("RTSP")) => format!("rtsp://{host}/media/{token}"),
                _ => return fault("ter:InvalidStreamSetup", "stream setup not supported"),
            };
            soap(&format!(
                "<trt:{op}Response><trt:MediaUri><tt:Uri>{address}</tt:Uri>\
                 <tt:InvalidAfterConnect>false</tt:InvalidAfterConnect>\
                 <tt:InvalidAfterReboot>false</tt:InvalidAfterReboot>\
                 <tt:Timeout>PT0S</tt:Timeout></trt:MediaUri></trt:{op}Response>",
                op = op.name
            ))
        }
        "GetVideoEncoderConfigurations" => soap(&format!(
            "<trt:GetVideoEncoderConfigurationsResponse>{}\
             </trt:GetVideoEncoderConfigurationsResponse>",
            encoder("trt:Configurations")
        )),
        "GetVideoEncoderConfigurationOptions" => {
            let h264 = "<tt:ResolutionsAvailable><tt:Width>640</tt:Width><tt:Height>360</tt:Height></tt:ResolutionsAvailable>\
                        <tt:GovLengthRange><tt:Min>1</tt:Min><tt:Max>250</tt:Max></tt:GovLengthRange>\
                        <tt:FrameRateRange><tt:Min>1</tt:Min><tt:Max>25</tt:Max></tt:FrameRateRange>\
                        <tt:EncodingIntervalRange><tt:Min>1</tt:Min><tt:Max>1</tt:Max></tt:EncodingIntervalRange>\
                        <tt:H264ProfilesSupported>Main</tt:H264ProfilesSupported>\
                        <tt:H264ProfilesSupported>High</tt:H264ProfilesSupported>";
            soap(&format!(
                "<trt:GetVideoEncoderConfigurationOptionsResponse><trt:Options>\
                 <tt:QualityRange><tt:Min>0</tt:Min><tt:Max>5</tt:Max></tt:QualityRange>\
                 <tt:H264>{h264}</tt:H264>\
                 <tt:Extension><tt:H264>{h264}<tt:BitrateRange><tt:Min>32</tt:Min>\
                 <tt:Max>8192</tt:Max></tt:BitrateRange></tt:H264></tt:Extension>\
                 </trt:Options></trt:GetVideoEncoderConfigurationOptionsResponse>"
            ))
        }
        _ => fault("ter:ActionNotSupported", "not supported"),
    }
}

/// Replies with nothing useful in them.
fn hollow(op: &Operation) -> Response {
    let content = match op.name.as_str() {
        "GetProfiles" => {
            "<tr2:Profiles token=\"Profile_1\"><tr2:Name>MainStream</tr2:Name></tr2:Profiles>\
             <tr2:Profiles token=\"Profile_2\"><tr2:Name>SubStream</tr2:Name></tr2:Profiles>"
        }
        "GetStreamUri" | "GetSnapshotUri" => "<tr2:Uri></tr2:Uri>",
        _ => "",
    };
    soap(&format!(
        "<tr2:{op}Response>{content}</tr2:{op}Response>",
        op = op.name
    ))
}

const MULTICAST: &str =
    "<tt:Multicast><tt:Address><tt:Type>IPv4</tt:Type><tt:IPv4Address>0.0.0.0</tt:IPv4Address>\
     </tt:Address><tt:Port>0</tt:Port><tt:TTL>1</tt:TTL><tt:AutoStart>false</tt:AutoStart></tt:Multicast>";

/// A Media2 encoder configuration (`tt:VideoEncoder2Configuration`).
fn encoder2(element: &str, token: &str, encoding: &str, width: u32, height: u32) -> String {
    format!(
        "<tr2:{element} token=\"{token}\" GovLength=\"50\" Profile=\"Main\">\
         <tt:Name>{token}</tt:Name><tt:UseCount>1</tt:UseCount>\
         <tt:Encoding>{encoding}</tt:Encoding>\
         <tt:Resolution><tt:Width>{width}</tt:Width><tt:Height>{height}</tt:Height></tt:Resolution>\
         <tt:RateControl ConstantBitRate=\"false\"><tt:FrameRateLimit>12.5</tt:FrameRateLimit>\
         <tt:BitrateLimit>4096</tt:BitrateLimit></tt:RateControl>\
         <tt:Quality>3</tt:Quality></tr2:{element}>"
    )
}

/// The sub stream's encoder as the older service gives it
/// (`tt:VideoEncoderConfiguration`).
fn encoder(element: &str) -> String {
    format!(
        "<{element} token=\"Encoder_2\"><tt:Name>Encoder_2</tt:Name><tt:UseCount>1</tt:UseCount>\
         <tt:Encoding>H264</tt:Encoding>\
         <tt:Resolution><tt:Width>640</tt:Width><tt:Height>360</tt:Height></tt:Resolution>\
         <tt:Quality>3</tt:Quality>\
         <tt:RateControl><tt:FrameRateLimit>12</tt:FrameRateLimit>\
         <tt:EncodingInterval>1</tt:EncodingInterval><tt:BitrateLimit>512</tt:BitrateLimit></tt:RateControl>\
         <tt:H264><tt:GovLength>50</tt:GovLength><tt:H264Profile>Main</tt:H264Profile></tt:H264>\
         {MULTICAST}<tt:SessionTimeout>PT60S</tt:SessionTimeout></{element}>"
    )
}

fn envelope(body: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <s:Envelope xmlns:s=\"http://www.w3.org/2003/05/soap-envelope\" \
         xmlns:tt=\"http://www.onvif.org/ver10/schema\" xmlns:tds=\"{DEVICE_NS}\" \
         xmlns:trt=\"{MEDIA_NS}\" xmlns:tr2=\"{MEDIA2_NS}\" \
         xmlns:ter=\"http://www.onvif.org/ver10/error\"><s:Body>{body}</s:Body></s:Envelope>"
    )
}

const SOAP_TYPE: (header::HeaderName, &str) =
    (header::CONTENT_TYPE, "application/soap+xml; charset=utf-8");

fn soap(body: &str) -> Response {
    ([SOAP_TYPE], envelope(body)).into_response()
}

fn challenge(value: String) -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, value)],
    )
        .into_response()
}

fn fault(subcode: &str, reason: &str) -> Response {
    let body = format!(
        "<s:Fault><s:Code><s:Value>s:Sender</s:Value>\
         <s:Subcode><s:Value>{subcode}</s:Value></s:Subcode></s:Code>\
         <s:Reason><s:Text xml:lang=\"en\">{reason}</s:Text></s:Reason></s:Fault>"
    );
    (StatusCode::BAD_REQUEST, [SOAP_TYPE], envelope(&body)).into_response()
}

/// Check the UsernameToken against the OASIS formula.
fn ws_security_ok(body: &str) -> bool {
    let text = |tag: &str| {
        let start = body.find(&format!("<{tag}"))?;
        let rest = &body[start..];
        let rest = &rest[rest.find('>')? + 1..];
        Some(&rest[..rest.find('<')?])
    };
    let (Some(user), Some(password), Some(nonce), Some(created)) = (
        text("wsse:Username>"),
        text("wsse:Password"),
        text("wsse:Nonce"),
        text("wsu:Created"),
    ) else {
        return false;
    };
    let b64 = base64::engine::general_purpose::STANDARD;
    let Ok(mut input) = b64.decode(nonce) else {
        return false;
    };
    input.extend_from_slice(created.as_bytes());
    input.extend_from_slice(PASSWORD.as_bytes());
    user == USER && password == b64.encode(sha1::Sha1::digest(&input))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
