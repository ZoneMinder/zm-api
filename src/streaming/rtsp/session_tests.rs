//! The server against a fake monitor, played by `retina` (a real RTSP
//! client) and probed with raw requests for the error paths.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use retina::client::{PlayOptions, SessionOptions, SetupOptions, Transport};
use retina::codec::{CodecItem, ParametersRef};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use super::*;
use crate::streaming::rtsp::rtp::nal_units;

const H264: &[u8] = include_bytes!("testdata/h264.annexb");
const H265: &[u8] = include_bytes!("testdata/h265.annexb");
const FRAME_US: i64 = 200_000;

#[derive(Clone)]
struct Fake {
    codec: VideoCodec,
    stream: &'static [u8],
    valid: Arc<AtomicBool>,
    packets: broadcast::Sender<VideoPacket>,
    reauth: Duration,
    /// How long a link lasts, in seconds.
    ttl: i64,
    /// The stream each `open` asked for.
    opened: Arc<Mutex<Vec<SourceStream>>>,
    watching: Arc<Mutex<Vec<(u32, u32)>>>,
}

fn is_vcl(codec: VideoCodec, nal: &[u8]) -> bool {
    match codec {
        VideoCodec::H265 => (nal[0] >> 1) & 0x3F < 32,
        _ => (1..=5).contains(&(nal[0] & 0x1F)),
    }
}

fn is_key(codec: VideoCodec, nal: &[u8]) -> bool {
    match codec {
        VideoCodec::H265 => (16..=21).contains(&((nal[0] >> 1) & 0x3F)),
        _ => nal[0] & 0x1F == 5,
    }
}

fn annexb(nal: &[u8]) -> Vec<u8> {
    let mut v = vec![0, 0, 0, 1];
    v.extend_from_slice(nal);
    v
}

impl Fake {
    fn new(codec: VideoCodec, stream: &'static [u8]) -> Self {
        let (packets, _) = broadcast::channel(256);
        let fake = Self {
            codec,
            stream,
            valid: Arc::new(AtomicBool::new(true)),
            packets,
            reauth: Duration::from_secs(60),
            ttl: 3600,
            opened: Arc::default(),
            watching: Arc::default(),
        };
        // zmc's stream socket, one NAL per packet, looping the fixture.
        let feed = fake.clone();
        tokio::spawn(async move {
            let mut ts = FRAME_US;
            loop {
                for nal in nal_units(feed.stream) {
                    let _ = feed.packets.send(VideoPacket {
                        pipeline: 0,
                        monitor_id: 1,
                        timestamp_us: ts,
                        data: annexb(nal),
                        is_keyframe: is_key(feed.codec, nal),
                        codec: feed.codec,
                    });
                    if is_vcl(feed.codec, nal) {
                        ts += FRAME_US;
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                }
            }
        });
        fake
    }

    /// Parameter sets plus the first picture.
    fn keyframe(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for nal in nal_units(self.stream) {
            out.extend(annexb(nal));
            if is_vcl(self.codec, nal) {
                break;
            }
        }
        out
    }
}

impl Backend for Fake {
    fn playing(&self, grant: &Grant, monitor_id: u32, _peer: &str) {
        self.watching.lock().unwrap().push((grant.uid, monitor_id));
    }

    async fn authorize(&self, token: &str, monitor_id: u32) -> Result<Grant, u16> {
        match (token, monitor_id) {
            ("good", 1) if self.valid.load(Ordering::SeqCst) => Ok(Grant {
                uid: 7,
                exp: crate::util::time::unix_now() + self.ttl,
            }),
            ("good", 1) => Err(401),
            ("good", _) => Err(404),
            _ => Err(401),
        }
    }

    async fn open(&self, monitor_id: u32, stream: SourceStream) -> Result<Media, u16> {
        if monitor_id != 1 {
            return Err(404);
        }
        self.opened.lock().unwrap().push(stream);
        Ok(Media {
            codec: self.codec,
            keyframe: self.keyframe(),
            keyframe_us: 0,
            packets: self.packets.subscribe(),
            keyframe_pipeline: 0,
            pipeline: watch::channel(0).1,
        })
    }

    fn reauth_interval(&self) -> Duration {
        self.reauth
    }

    fn auth_deadline(&self) -> Duration {
        Duration::from_millis(500)
    }

    fn write_timeout(&self) -> Duration {
        Duration::from_millis(500)
    }
}

async fn start(fake: Fake) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (sock, peer) = listener.accept().await.unwrap();
            tokio::spawn(serve(sock, fake.clone(), peer.to_string()));
        }
    });
    port
}

/// Play `url` with retina; the stream's pixel size and the first frames.
async fn play(url: &str, frames: usize) -> ((u32, u32), Vec<bool>) {
    let mut session =
        retina::client::Session::describe(url::Url::parse(url).unwrap(), SessionOptions::default())
            .await
            .expect("describe");
    session
        .setup(
            0,
            SetupOptions::default().transport(Transport::Tcp(Default::default())),
        )
        .await
        .expect("setup");
    let dims = match session.streams()[0].parameters() {
        Some(ParametersRef::Video(v)) => v.pixel_dimensions(),
        other => panic!("no video parameters: {other:?}"),
    };
    let mut demuxed = session
        .play(PlayOptions::default())
        .await
        .expect("play")
        .demuxed()
        .expect("demux");
    let mut keys = Vec::new();
    while keys.len() < frames {
        let item = tokio::time::timeout(Duration::from_secs(5), demuxed.next())
            .await
            .expect("a frame within 5 s")
            .expect("stream open")
            .expect("valid item");
        if let CodecItem::VideoFrame(f) = item {
            keys.push(f.is_random_access_point());
        }
    }
    (dims, keys)
}

#[tokio::test]
async fn retina_plays_h264() {
    let fake = Fake::new(VideoCodec::H264, H264);
    let watching = fake.watching.clone();
    let port = start(fake).await;
    let (dims, keys) = play(&format!("rtsp://127.0.0.1:{port}/live/1?st=good"), 6).await;
    assert_eq!(dims, (64, 64));
    assert_eq!(
        *watching.lock().unwrap(),
        [(7, 1)],
        "who watched what, once"
    );
    assert!(keys[0], "starts on the cached keyframe");
    assert!(keys.iter().skip(1).any(|k| *k), "later keyframes arrive");
}

/// A link's `stream=secondary` reaches the backend, and the track URL
/// carries it too, so the whole session plays from one `open`.
#[tokio::test]
async fn a_secondary_link_opens_the_secondary_stream() {
    let fake = Fake::new(VideoCodec::H264, H264);
    let opened = fake.opened.clone();
    let port = start(fake).await;
    let url = format!("rtsp://127.0.0.1:{port}/live/1?st=good&stream=secondary");
    let (_, keys) = play(&url, 2).await;
    assert!(keys[0]);
    assert_eq!(*opened.lock().unwrap(), [SourceStream::Secondary]);
}

#[tokio::test]
async fn a_plain_link_opens_the_primary_stream() {
    let fake = Fake::new(VideoCodec::H264, H264);
    let opened = fake.opened.clone();
    let port = start(fake).await;
    play(&format!("rtsp://127.0.0.1:{port}/live/1?st=good"), 2).await;
    assert_eq!(*opened.lock().unwrap(), [SourceStream::Primary]);
}

#[tokio::test]
async fn retina_plays_h265() {
    let port = start(Fake::new(VideoCodec::H265, H265)).await;
    let (dims, keys) = play(&format!("rtsp://127.0.0.1:{port}/live/1?st=good"), 6).await;
    assert_eq!(dims, (64, 64));
    assert!(keys[0]);
}

/// Send one request and read the status code and headers of the reply.
/// Status 0 means the server had closed the connection.
async fn exchange(sock: &mut TcpStream, req: &str) -> (u16, String) {
    // Writing to, or reading from, a connection the server closed is EOF on
    // Linux but can be a reset or abort on Windows (a close with data still
    // unread sends RST there). All of them mean closed.
    let closed = |e: &std::io::Error| {
        matches!(
            e.kind(),
            std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
        )
    };
    match sock.write_all(req.as_bytes()).await {
        Err(e) if closed(&e) => return (0, String::new()),
        other => other.unwrap(),
    }
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        let n = match tokio::time::timeout(Duration::from_secs(5), sock.read(&mut byte))
            .await
            .expect("reply within 5 s")
        {
            Err(e) if closed(&e) => 0,
            other => other.unwrap(),
        };
        if n == 0 {
            return (0, String::new());
        }
        head.push(byte[0]);
    }
    let text = String::from_utf8(head).unwrap();
    let mut body_len = 0;
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("Content-Length: ") {
            body_len = v.parse().unwrap();
        }
    }
    let mut body = vec![0u8; body_len];
    sock.read_exact(&mut body).await.unwrap();
    (text[9..12].parse().unwrap(), text)
}

fn req(method: &str, url: &str, cseq: u32, extra: &str) -> String {
    format!("{method} {url} RTSP/1.0\r\nCSeq: {cseq}\r\n{extra}\r\n")
}

#[tokio::test]
async fn links_are_required_and_bad_ones_get_401_until_the_limit() {
    let port = start(Fake::new(VideoCodec::H264, H264)).await;
    let base = format!("rtsp://127.0.0.1:{port}/live/1");
    let mut sock = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let (code, _) = exchange(&mut sock, &req("OPTIONS", "*", 1, "")).await;
    assert_eq!(code, 200);
    let (code, _) = exchange(&mut sock, &req("DESCRIBE", &base, 2, "")).await;
    assert_eq!(code, 401, "no link");
    for cseq in 3..=5 {
        let url = format!("{base}?st=forged");
        let (code, _) = exchange(&mut sock, &req("DESCRIBE", &url, cseq, "")).await;
        assert_eq!(code, 401, "bad link, connection still open");
    }
    let (code, _) = exchange(&mut sock, &req("OPTIONS", "*", 6, "")).await;
    assert_eq!(code, 0, "closed after three failed checks");
}

#[tokio::test]
async fn a_connection_stays_on_its_monitor_and_tcp_only() {
    let port = start(Fake::new(VideoCodec::H264, H264)).await;
    let url = format!("rtsp://127.0.0.1:{port}/live/1?st=good");
    let mut sock = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let (code, text) = exchange(&mut sock, &req("DESCRIBE", &url, 1, "")).await;
    assert_eq!(code, 200, "{text}");
    let other = format!("rtsp://127.0.0.1:{port}/live/2");
    let (code, _) = exchange(&mut sock, &req("DESCRIBE", &other, 2, "")).await;
    assert_eq!(code, 403, "bound to monitor 1");
    let track = format!("rtsp://127.0.0.1:{port}/live/1/track0");
    let udp = "Transport: RTP/AVP;unicast;client_port=5000-5001\r\n";
    let (code, _) = exchange(&mut sock, &req("SETUP", &track, 3, udp)).await;
    assert_eq!(code, 461, "UDP refused");
    let (code, _) = exchange(&mut sock, &req("PLAY", &url, 4, "Session: nope\r\n")).await;
    assert_eq!(code, 454);
    let tcp =
        "Transport: RTP/AVP;unicast;client_port=5000-5001,RTP/AVP/TCP;unicast;interleaved=2-3\r\n";
    let (code, text) = exchange(&mut sock, &req("SETUP", &track, 5, tcp)).await;
    assert_eq!(code, 200);
    assert!(text.contains("interleaved=2-3"), "{text}");
}

/// The RTP timestamp of each frame `stream` sends a viewer who joined on the
/// keyframe at `keyframe_us`. `true` marks a keyframe. The last frame only
/// completes the one before it.
async fn sent_timestamps(keyframe_us: i64, frames: &[(i64, bool)]) -> Vec<u32> {
    let (_same, pipeline) = watch::channel(0);
    sent_since(pipeline, keyframe_us, frames).await
}

async fn sent_since(
    pipeline: watch::Receiver<u64>,
    keyframe_us: i64,
    frames: &[(i64, bool)],
) -> Vec<u32> {
    let fake = Fake::new(VideoCodec::H264, H264);
    let nals = nal_units(H264);
    let idr = *nals.iter().find(|n| is_key(VideoCodec::H264, n)).unwrap();
    let delta = *nals.iter().find(|n| n[0] & 0x1F == 1).unwrap();
    let (live, packets) = broadcast::channel(16);
    for &(timestamp_us, is_keyframe) in frames {
        live.send(VideoPacket {
            pipeline: 0,
            monitor_id: 1,
            timestamp_us,
            data: annexb(if is_keyframe { idr } else { delta }),
            is_keyframe,
            codec: VideoCodec::H264,
        })
        .unwrap();
    }
    drop(live);
    let media = Media {
        codec: VideoCodec::H264,
        keyframe: fake.keyframe(),
        keyframe_us,
        packets,
        keyframe_pipeline: 0,
        pipeline,
    };
    let (tx, mut rx) = mpsc::channel(64);
    stream(
        fake,
        "good".into(),
        1,
        crate::util::time::unix_now() + 3600,
        Packetizer::new(VideoCodec::H264, 1, 0),
        media,
        0,
        0,
        tx,
        Arc::new(Notify::new()),
    )
    .await;
    let mut sent = Vec::new();
    while let Ok(pkt) = rx.try_recv() {
        let rtp = &pkt[4..];
        // The marker bit is on a frame's last packet.
        if rtp[1] & 0x80 != 0 {
            sent.push(u32::from_be_bytes(rtp[4..8].try_into().unwrap()));
        }
    }
    sent
}

/// The first viewer of a stream waits for its first keyframe, and the frames
/// that arrive during the wait queue up. They belong before the keyframe, so
/// the viewer must not get them after it.
#[tokio::test]
async fn frames_older_than_the_first_keyframe_are_not_sent() {
    let sent = sent_timestamps(
        300_000,
        &[
            (100_000, false),
            (200_000, false),
            (300_000, true),
            (400_000, false),
            (500_000, false),
            (600_000, false),
        ],
    )
    .await;
    assert_eq!(sent, [0, 9_000, 18_000]);
}

/// zmc's clock starts again at zero when the camera reconnects. A viewer who
/// joined an hour in must not get one timestamp for the next hour.
#[tokio::test]
async fn timestamps_keep_advancing_when_the_camera_reconnects() {
    let hour = 3_600_000_000;
    let sent = sent_timestamps(
        hour,
        &[
            (hour, true),
            (hour + 100_000, false),
            (0, true),
            (100_000, false),
            (200_000, false),
            (300_000, false),
        ],
    )
    .await;
    assert_eq!(sent, [0, 9_000, 12_600, 21_600, 30_600]);
}

/// Frames that arrive out of display order (B-frames) are not a new clock.
#[tokio::test]
async fn reordered_frames_keep_their_own_timestamps() {
    let sent = sent_timestamps(
        0,
        &[
            (0, true),
            (300_000, false),
            (100_000, false),
            (200_000, false),
            (400_000, false),
            (500_000, false),
        ],
    )
    .await;
    assert_eq!(sent, [0, 27_000, 9_000, 18_000, 36_000]);
}

/// The session was set up for one codec. A client that connects again gets the
/// other one.
#[tokio::test]
async fn another_codec_ends_the_stream() {
    let fake = Fake::new(VideoCodec::H265, H265);
    let media = fake.open(1, SourceStream::Primary).await.unwrap();
    let live = fake.packets.clone();
    let (tx, mut rx) = mpsc::channel(1024);
    let playing = tokio::spawn(stream(
        fake,
        "good".into(),
        1,
        crate::util::time::unix_now() + 3600,
        Packetizer::new(VideoCodec::H265, 1, 0),
        media,
        0,
        0,
        tx,
        Arc::new(Notify::new()),
    ));
    rx.recv().await.expect("the keyframe");
    live.send(VideoPacket {
        pipeline: 0,
        monitor_id: 1,
        timestamp_us: 0,
        data: annexb(nal_units(H264)[0]),
        is_keyframe: false,
        codec: VideoCodec::H264,
    })
    .unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(5), playing).await;
    ended.expect("stream still running").unwrap();
}

#[tokio::test]
async fn a_revoked_link_ends_the_stream() {
    let mut fake = Fake::new(VideoCodec::H264, H264);
    fake.reauth = Duration::from_millis(300);
    let valid = fake.valid.clone();
    let port = start(fake).await;
    let url = format!("rtsp://127.0.0.1:{port}/live/1?st=good");
    let mut session =
        retina::client::Session::describe(url::Url::parse(&url).unwrap(), Default::default())
            .await
            .unwrap();
    session
        .setup(
            0,
            SetupOptions::default().transport(Transport::Tcp(Default::default())),
        )
        .await
        .unwrap();
    let mut demuxed = session
        .play(PlayOptions::default())
        .await
        .unwrap()
        .demuxed()
        .unwrap();
    demuxed.next().await.unwrap().unwrap();
    valid.store(false, Ordering::SeqCst);
    let ended = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(_)) = demuxed.next().await {}
    })
    .await;
    assert!(ended.is_ok(), "stream still running after revocation");
}

#[test]
fn transports() {
    assert_eq!(tcp_channel("RTP/AVP/TCP;unicast;interleaved=0-1"), Some(0));
    assert_eq!(
        tcp_channel("RTP/AVP;unicast,RTP/AVP/TCP;interleaved=4-5"),
        Some(4)
    );
    assert_eq!(tcp_channel("RTP/AVP/TCP;unicast"), Some(0));
    assert_eq!(tcp_channel("RTP/AVP;unicast;client_port=1-2"), None);
    assert_eq!(tcp_channel("RTP/AVP/TCP;interleaved=255-256"), None);
}

/// FFmpeg (Home Assistant's stream worker uses it) reads the stream, with
/// TCP forced and with its default of trying UDP first. Skipped when
/// `ffprobe` isn't installed.
#[tokio::test]
async fn ffprobe_reads_the_stream() {
    if std::process::Command::new("ffprobe")
        .arg("-version")
        .output()
        .is_err()
    {
        eprintln!("ffprobe not installed; skipping");
        return;
    }
    let port = start(Fake::new(VideoCodec::H264, H264)).await;
    let url = format!("rtsp://127.0.0.1:{port}/live/1?st=good");
    for transport in [&["-rtsp_transport", "tcp"][..], &[][..]] {
        let out = tokio::time::timeout(
            Duration::from_secs(20),
            tokio::process::Command::new("ffprobe")
                .args(["-v", "error"])
                .args(transport)
                .args([
                    "-show_entries",
                    "stream=codec_name,width,height",
                    "-of",
                    "csv=p=0",
                ])
                .arg(&url)
                .output(),
        )
        .await
        .expect("ffprobe finished")
        .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(
            stdout.trim(),
            "h264,64,64",
            "{transport:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// A connection that never presents a working link is closed at the
/// deadline, however busy it keeps itself; one that did isn't.
#[tokio::test]
async fn a_connection_must_authorize_before_the_deadline() {
    let port = start(Fake::new(VideoCodec::H264, H264)).await;
    let mut idle = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let mut authed = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let url = format!("rtsp://127.0.0.1:{port}/live/1?st=good");
    let (code, _) = exchange(&mut authed, &req("DESCRIBE", &url, 1, "")).await;
    assert_eq!(code, 200);

    let mut cseq = 1;
    let mut open = true;
    for _ in 0..10 {
        cseq += 1;
        let (code, _) = exchange(&mut idle, &req("OPTIONS", "*", cseq, "")).await;
        if code == 0 {
            open = false;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(!open, "OPTIONS keepalives held the slot past the deadline");

    let (code, _) = exchange(&mut authed, &req("OPTIONS", "*", cseq + 1, "")).await;
    assert_eq!(code, 200, "an authorized connection stays");
}

/// A client that asks and never reads the answers can't hold its slot: the
/// connection ends, and nothing is left writing to it.
#[tokio::test]
async fn a_client_that_never_reads_is_dropped() {
    let (server, client) = tokio::io::duplex(256);
    let (mut rd, mut wr) = tokio::io::split(client);
    let served = tokio::spawn(serve(
        server,
        Fake::new(VideoCodec::H264, H264),
        "test".to_string(),
    ));
    tokio::spawn(async move {
        // More than the queue holds.
        for cseq in 0..5000 {
            if wr
                .write_all(req("OPTIONS", "*", cseq, "").as_bytes())
                .await
                .is_err()
            {
                break;
            }
        }
        std::future::pending::<()>().await;
    });
    tokio::time::timeout(Duration::from_secs(5), served)
        .await
        .expect("the connection ends")
        .unwrap();
    let mut rest = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), rd.read_to_end(&mut rest))
        .await
        .expect("the socket is closed")
        .unwrap();
}

fn session_of(reply: &str) -> String {
    let line = reply.lines().find_map(|l| l.strip_prefix("Session: "));
    let id = line.expect("a session").split(';').next().unwrap();
    format!("Session: {id}\r\n")
}

/// A URL without the link's token relies on the one the connection showed
/// earlier. That one has to be good still when playing starts.
#[tokio::test]
async fn play_checks_the_link_again() {
    let fake = Fake::new(VideoCodec::H264, H264);
    let valid = fake.valid.clone();
    let port = start(fake).await;
    let mut sock = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let bare = format!("rtsp://127.0.0.1:{port}/live/1");
    let good = format!("{bare}?st=good");
    let transport = "Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n";
    assert_eq!(
        exchange(&mut sock, &req("DESCRIBE", &good, 1, "")).await.0,
        200
    );
    let (code, reply) = exchange(&mut sock, &req("SETUP", &good, 2, transport)).await;
    assert_eq!(code, 200, "{reply}");
    valid.store(false, Ordering::SeqCst);
    let play = req("PLAY", &bare, 3, &session_of(&reply));
    assert_eq!(exchange(&mut sock, &play).await.0, 401);
    // Good again: the token stays bound to the connection.
    valid.store(true, Ordering::SeqCst);
    assert_eq!(exchange(&mut sock, &play).await.0, 200);
}

/// Showing a link once must not hold the connection open past its expiry.
#[tokio::test]
async fn an_idle_connection_ends_when_its_link_expires() {
    let mut fake = Fake::new(VideoCodec::H264, H264);
    fake.ttl = 1;
    let port = start(fake).await;
    let mut sock = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let url = format!("rtsp://127.0.0.1:{port}/live/1?st=good");
    assert_eq!(
        exchange(&mut sock, &req("DESCRIBE", &url, 1, "")).await.0,
        200
    );
    let mut open = true;
    for cseq in 2..20 {
        tokio::time::sleep(Duration::from_millis(200)).await;
        if exchange(&mut sock, &req("GET_PARAMETER", "*", cseq, ""))
            .await
            .0
            == 0
        {
            open = false;
            break;
        }
    }
    assert!(!open, "keepalives held an expired link's connection");
}

/// What was kept at `DESCRIBE` is out of date when the pipeline changes before `PLAY`.
#[tokio::test]
async fn a_viewer_gets_nothing_from_before_a_change_of_the_pipeline() {
    let frames = [(40_000, true), (80_000, false), (120_000, true)];
    let (changes, pipeline) = watch::channel(0);
    assert!(!sent_since(pipeline.clone(), 40_000, &frames)
        .await
        .is_empty());
    changes.send(1).unwrap();
    assert!(sent_since(pipeline, 40_000, &frames).await.is_empty());
}
