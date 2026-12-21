//! The session against a synthetic RTSP camera on a local socket.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use md5::{Digest, Md5};
use stream::{Credentials, MediaKind, Options, Packet, Session};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const SDP: &str = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=Camera\r\nc=IN IP4 0.0.0.0\r\nt=0 0\r\n\
    a=control:*\r\n\
    m=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\n\
    a=fmtp:96 packetization-mode=1\r\na=control:trackID=0\r\n\
    m=audio 0 RTP/AVP 8\r\na=rtpmap:8 PCMA/8000\r\na=control:trackID=1\r\n";

/// What a request looked like to the camera.
#[derive(Clone, Debug)]
struct Seen {
    method: String,
    uri: String,
    headers: HashMap<String, String>,
}

/// How the camera behaves.
#[derive(Clone)]
struct Camera {
    sdp: String,
    /// The `user:password` the camera demands, with Digest.
    digest: Option<(String, String)>,
    /// The `user:password` the camera accepts with Basic.
    basic: Option<(String, String)>,
    session_timeout: u64,
    /// Whether the camera leaves the sequence number out of its responses.
    omit_cseq: bool,
    /// Whether the camera turns the first keep-alive down with a new nonce.
    rotate_nonce: bool,
    describe_status: u16,
    /// Interleaved frames sent with the PLAY response: after it, or in the
    /// same write before it when `frames_before_response` is set.
    frames: Vec<Vec<u8>>,
    frames_before_response: bool,
    /// How many bytes at most each write carries.
    chunk: usize,
    /// Whether to keep the connection open after the frames.
    hold: bool,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Camera {
    fn new() -> Self {
        Self {
            sdp: SDP.into(),
            digest: None,
            basic: None,
            session_timeout: 60,
            omit_cseq: false,
            rotate_nonce: false,
            describe_status: 200,
            frames: Vec::new(),
            frames_before_response: false,
            chunk: usize::MAX,
            hold: false,
            seen: Arc::default(),
        }
    }

    /// Serves one client and returns the camera's URL.
    async fn serve(&self) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let camera = self.clone();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            camera.run(stream).await;
        });
        format!("rtsp://{address}/stream")
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    async fn run(&self, mut stream: TcpStream) {
        let mut buffer = Vec::new();
        let mut nonce = 0;
        let mut rotated = false;
        loop {
            let end = loop {
                if let Some(end) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                    break end + 4;
                }
                let mut chunk = [0; 4096];
                match stream.read(&mut chunk).await {
                    Ok(0) | Err(_) => return,
                    Ok(n) => buffer.extend_from_slice(&chunk[..n]),
                }
            };
            let text = String::from_utf8_lossy(&buffer[..end]).into_owned();
            buffer.drain(..end);
            let mut lines = text.lines();
            let mut request = lines.next().unwrap().split(' ');
            let method = request.next().unwrap().to_owned();
            let uri = request.next().unwrap().to_owned();
            let headers: HashMap<String, String> = lines
                .filter_map(|line| line.split_once(':'))
                .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
                .collect();
            self.seen.lock().unwrap().push(Seen {
                method: method.clone(),
                uri: uri.clone(),
                headers: headers.clone(),
            });
            let cseq = headers["cseq"].clone();
            let reply = |status: &str, extra: &str, body: &str| {
                let cseq = if self.omit_cseq {
                    String::new()
                } else {
                    format!("CSeq: {cseq}\r\n")
                };
                format!(
                    "RTSP/1.0 {status}\r\n{cseq}{extra}Content-Length: {}\r\n\r\n{body}",
                    body.len()
                )
            };

            if method == "TEARDOWN" {
                return;
            }
            let rotate = self.rotate_nonce
                && !rotated
                && method == "OPTIONS"
                && headers.contains_key("session");
            if rotate || !self.authorized(&method, &headers, nonce) {
                rotated |= rotate;
                nonce += 1;
                let mut challenge = String::new();
                if self.digest.is_some() {
                    challenge.push_str(&format!(
                        "WWW-Authenticate: Digest realm=\"cam\", nonce=\"nonce{nonce}\", qop=\"auth\"\r\n"
                    ));
                }
                if self.basic.is_some() {
                    challenge.push_str("WWW-Authenticate: Basic realm=\"cam\"\r\n");
                }
                self.send(
                    &mut stream,
                    reply("401 Unauthorized", &challenge, "").as_bytes(),
                )
                .await;
                continue;
            }
            let session = format!("Session: abc123;timeout={}\r\n", self.session_timeout);
            match method.as_str() {
                "OPTIONS" => {
                    let extra = if headers.contains_key("session") {
                        &session
                    } else {
                        ""
                    };
                    self.send(&mut stream, reply("200 OK", extra, "").as_bytes())
                        .await;
                }
                "DESCRIBE" if self.describe_status != 200 => {
                    let status = format!("{} Error", self.describe_status);
                    self.send(&mut stream, reply(&status, "", "").as_bytes())
                        .await;
                }
                "DESCRIBE" => {
                    let extra = format!(
                        "Content-Base: {}/\r\nContent-Type: application/sdp\r\n",
                        uri.trim_end_matches('/')
                    );
                    self.send(&mut stream, reply("200 OK", &extra, &self.sdp).as_bytes())
                        .await;
                }
                "SETUP" => {
                    let transport = &headers["transport"];
                    assert!(transport.starts_with("RTP/AVP/TCP;unicast;interleaved="));
                    let extra = format!("{session}Transport: {transport}\r\n");
                    self.send(&mut stream, reply("200 OK", &extra, "").as_bytes())
                        .await;
                }
                "PLAY" => {
                    assert_eq!(headers["session"], "abc123");
                    let mut bytes = reply("200 OK", &session, "").into_bytes();
                    if !self.frames_before_response {
                        self.send(&mut stream, &bytes).await;
                        bytes.clear();
                    }
                    let frames: Vec<u8> = self.frames.concat();
                    if self.frames_before_response {
                        bytes.splice(0..0, frames);
                    } else {
                        bytes.extend_from_slice(&frames);
                    }
                    self.send(&mut stream, &bytes).await;
                    if !self.hold {
                        return;
                    }
                }
                _ => {
                    self.send(&mut stream, reply("501 Not Implemented", "", "").as_bytes())
                        .await
                }
            }
        }
    }

    async fn send(&self, stream: &mut TcpStream, bytes: &[u8]) {
        for chunk in bytes.chunks(self.chunk.max(1)) {
            stream.write_all(chunk).await.unwrap();
            stream.flush().await.unwrap();
            if self.chunk != usize::MAX {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
    }

    fn authorized(&self, method: &str, headers: &HashMap<String, String>, nonce: u32) -> bool {
        let Some(authorization) = headers.get("authorization") else {
            return self.digest.is_none() && self.basic.is_none();
        };
        if let Some((user, password)) = &self.digest
            && let Some(rest) = authorization.strip_prefix("Digest ")
        {
            let field = |name: &str| {
                rest.split(", ")
                    .find_map(|part| part.strip_prefix(&format!("{name}=")))
                    .map(|value| value.trim_matches('"').to_owned())
                    .unwrap_or_default()
            };
            let md5 = |input: String| {
                Md5::digest(input.as_bytes())
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>()
            };
            let ha1 = md5(format!("{user}:cam:{password}"));
            let ha2 = md5(format!("{method}:{}", field("uri")));
            let expected = md5(format!(
                "{ha1}:{}:{}:{}:auth:{ha2}",
                field("nonce"),
                field("nc"),
                field("cnonce")
            ));
            return field("nonce") == format!("nonce{nonce}")
                && field("username") == *user
                && field("response") == expected;
        }
        if let Some((user, password)) = &self.basic {
            return *authorization
                == format!("Basic {}", STANDARD.encode(format!("{user}:{password}")));
        }
        false
    }
}

fn rtp(payload_type: u8, marker: bool, sequence: u16, timestamp: u32, payload: &[u8]) -> Vec<u8> {
    let mut packet = vec![0x80, payload_type | if marker { 0x80 } else { 0 }];
    packet.extend_from_slice(&sequence.to_be_bytes());
    packet.extend_from_slice(&timestamp.to_be_bytes());
    packet.extend_from_slice(&0xdead_beef_u32.to_be_bytes());
    packet.extend_from_slice(payload);
    packet
}

fn interleaved(channel: u8, packet: &[u8]) -> Vec<u8> {
    let mut frame = vec![b'$', channel];
    frame.extend_from_slice(&(packet.len() as u16).to_be_bytes());
    frame.extend_from_slice(packet);
    frame
}

fn credentials(user: &str, password: &str) -> Option<Credentials> {
    Some(Credentials {
        username: user.into(),
        password: password.into(),
    })
}

async fn packets(session: &mut Session) -> Vec<Packet> {
    let mut packets = Vec::new();
    while let Some(packet) = session.next_packet().await.unwrap() {
        packets.push(packet);
    }
    packets
}

fn stream_of_frames() -> Vec<Vec<u8>> {
    vec![
        interleaved(0, &rtp(96, false, 10, 1000, b"first")),
        interleaved(1, b"\x80\xc8 receiver report, not RTP media"),
        interleaved(2, &rtp(8, false, 500, 160, b"audio")),
        interleaved(0, &rtp(96, true, 11, 1000, b"second")),
        interleaved(0, b"short"),
    ]
}

#[tokio::test]
async fn yields_the_packets_of_each_track() {
    let mut camera = Camera::new();
    camera.frames = stream_of_frames();
    let uri = camera.serve().await;
    let mut session = Session::connect(&uri, Options::default()).await.unwrap();

    let tracks = session.tracks();
    assert_eq!(tracks.len(), 2);
    assert_eq!(tracks[0].kind, MediaKind::Video);
    assert!(tracks[0].is_encoding("H264"));
    assert_eq!(
        (tracks[1].kind, tracks[1].clock_rate),
        (MediaKind::Audio, 8000)
    );

    let packets = packets(&mut session).await;
    // The RTCP frame and the damaged packet are dropped.
    assert_eq!(packets.len(), 3);
    assert_eq!(
        packets[0],
        Packet {
            track: 0,
            payload_type: 96,
            sequence_number: 10,
            timestamp: 1000,
            ssrc: 0xdead_beef,
            marker: false,
            payload: b"first".to_vec(),
        }
    );
    assert_eq!(
        (packets[1].track, packets[1].payload.as_slice()),
        (1, &b"audio"[..])
    );
    assert!(packets[2].marker);

    let requests: Vec<_> = camera.seen().iter().map(|r| r.method.clone()).collect();
    assert_eq!(requests, ["OPTIONS", "DESCRIBE", "SETUP", "SETUP", "PLAY"]);
    let seen = camera.seen();
    assert!(seen[2].uri.ends_with("/stream/trackID=0"));
    assert!(seen[2].headers["transport"].ends_with("interleaved=0-1"));
    assert!(seen[3].headers["transport"].ends_with("interleaved=2-3"));
    assert!(seen[4].headers["range"].starts_with("npt="));
}

#[tokio::test]
async fn keeps_packets_that_arrive_before_the_play_response() {
    let mut camera = Camera::new();
    camera.frames = stream_of_frames();
    camera.frames_before_response = true;
    let uri = camera.serve().await;
    let mut session = Session::connect(&uri, Options::default()).await.unwrap();
    let sequences: Vec<_> = packets(&mut session)
        .await
        .iter()
        .map(|p| p.sequence_number)
        .collect();
    assert_eq!(sequences, [10, 500, 11]);
}

#[tokio::test]
async fn reads_a_stream_that_arrives_in_small_pieces() {
    let mut camera = Camera::new();
    camera.frames = stream_of_frames();
    camera.chunk = 3;
    let uri = camera.serve().await;
    let mut session = Session::connect(&uri, Options::default()).await.unwrap();
    assert_eq!(packets(&mut session).await.len(), 3);
}

#[tokio::test]
async fn audio_can_be_left_out() {
    let mut camera = Camera::new();
    camera.frames = stream_of_frames();
    let uri = camera.serve().await;
    let options = Options {
        audio: false,
        ..Options::default()
    };
    let mut session = Session::connect(&uri, options).await.unwrap();
    assert_eq!(session.tracks().len(), 1);
    let packets = packets(&mut session).await;
    assert_eq!(packets.len(), 2);
    assert!(packets.iter().all(|p| p.track == 0));
    let setups = camera.seen().iter().filter(|r| r.method == "SETUP").count();
    assert_eq!(setups, 1);
}

#[tokio::test]
async fn answers_a_digest_challenge() {
    let mut camera = Camera::new();
    camera.digest = Some(("admin".into(), "s3cret".into()));
    camera.frames = stream_of_frames();
    let uri = camera.serve().await;
    let options = Options {
        credentials: credentials("admin", "s3cret"),
        ..Options::default()
    };
    let mut session = Session::connect(&uri, options).await.unwrap();
    assert_eq!(packets(&mut session).await.len(), 3);
    // Every request after the first is authorized without another challenge.
    let seen = camera.seen();
    assert!(!seen[0].headers.contains_key("authorization"));
    assert!(
        seen[1..]
            .iter()
            .all(|r| r.headers.contains_key("authorization"))
    );
    assert_eq!(seen.iter().filter(|r| r.method == "OPTIONS").count(), 2);
}

#[tokio::test]
async fn answers_a_basic_challenge() {
    let mut camera = Camera::new();
    camera.basic = Some(("admin".into(), "s3cret".into()));
    camera.frames = stream_of_frames();
    let uri = camera.serve().await;
    let options = Options {
        credentials: credentials("admin", "s3cret"),
        ..Options::default()
    };
    let mut session = Session::connect(&uri, options).await.unwrap();
    assert_eq!(packets(&mut session).await.len(), 3);
}

#[tokio::test]
async fn a_camera_may_leave_out_the_sequence_number() {
    let mut camera = Camera::new();
    camera.omit_cseq = true;
    camera.frames = stream_of_frames();
    let uri = camera.serve().await;
    let mut session = Session::connect(&uri, Options::default()).await.unwrap();
    assert_eq!(packets(&mut session).await.len(), 3);
}

#[tokio::test]
async fn takes_credentials_from_the_url_and_never_sends_it() {
    let mut camera = Camera::new();
    camera.digest = Some(("admin".into(), "p@ss".into()));
    camera.frames = stream_of_frames();
    let uri = camera
        .serve()
        .await
        .replace("rtsp://", "rtsp://admin:p%40ss@");
    let mut session = Session::connect(&uri, Options::default()).await.unwrap();
    assert_eq!(packets(&mut session).await.len(), 3);
    assert!(camera.seen().iter().all(|r| !r.uri.contains('@')));
}

#[tokio::test]
async fn rejected_credentials_are_reported_without_them() {
    let mut camera = Camera::new();
    camera.digest = Some(("admin".into(), "s3cret".into()));
    let uri = camera.serve().await;
    let options = Options {
        credentials: credentials("admin", "wrong-password"),
        ..Options::default()
    };
    let error = Session::connect(&uri, options.clone()).await.unwrap_err();
    assert!(error.is_authentication());
    assert!(!error.to_string().contains("wrong-password"));
    assert!(!format!("{options:?}").contains("wrong-password"));
    // The bare OPTIONS and its answered retry; nothing else was attempted.
    assert_eq!(camera.seen().len(), 2);
}

#[tokio::test]
async fn missing_credentials_are_reported() {
    let mut camera = Camera::new();
    camera.digest = Some(("admin".into(), "s3cret".into()));
    let uri = camera.serve().await;
    let error = Session::connect(&uri, Options::default())
        .await
        .unwrap_err();
    assert!(error.is_authentication());
}

#[tokio::test]
async fn reports_a_camera_without_the_stream() {
    let mut camera = Camera::new();
    camera.describe_status = 404;
    let uri = camera.serve().await;
    let error = Session::connect(&uri, Options::default())
        .await
        .unwrap_err();
    assert!(!error.is_network() && !error.is_authentication());
}

#[tokio::test]
async fn reports_a_stream_without_supported_media() {
    let mut camera = Camera::new();
    camera.sdp =
        "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=x\r\nt=0 0\r\nm=application 0 RTP/AVP 107\r\n".into();
    let uri = camera.serve().await;
    let error = Session::connect(&uri, Options::default())
        .await
        .unwrap_err();
    assert!(error.is_unsupported());
}

#[tokio::test]
async fn refuses_other_schemes() {
    let error = Session::connect("rtsps://127.0.0.1/stream", Options::default())
        .await
        .unwrap_err();
    assert!(error.is_unsupported());
    assert!(
        Session::connect("http://127.0.0.1/", Options::default())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn an_unreachable_camera_is_a_network_error() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let error = Session::connect(&format!("rtsp://{address}/"), Options::default())
        .await
        .unwrap_err();
    assert!(error.is_network());
}

#[tokio::test]
async fn a_silent_camera_times_out() {
    let mut camera = Camera::new();
    camera.hold = true;
    let uri = camera.serve().await;
    let options = Options {
        idle_timeout: Duration::from_millis(300),
        ..Options::default()
    };
    let mut session = Session::connect(&uri, options).await.unwrap();
    let error = session.next_packet().await.unwrap_err();
    assert!(error.is_network());
}

#[tokio::test]
async fn keeps_the_session_alive() {
    let mut camera = Camera::new();
    camera.hold = true;
    camera.session_timeout = 2;
    let uri = camera.serve().await;
    let mut session = Session::connect(&uri, Options::default()).await.unwrap();
    // The camera sends no media; the session still pings it about every second.
    let wait = tokio::time::timeout(Duration::from_millis(1800), session.next_packet()).await;
    assert!(wait.is_err());
    let seen = camera.seen();
    let ping = seen.last().unwrap();
    assert_eq!(ping.method, "OPTIONS");
    assert_eq!(ping.headers["session"], "abc123");
    assert!(seen.iter().filter(|r| r.method == "OPTIONS").count() >= 2);
}

#[tokio::test]
async fn close_tears_the_session_down() {
    let mut camera = Camera::new();
    camera.hold = true;
    let uri = camera.serve().await;
    let session = Session::connect(&uri, Options::default()).await.unwrap();
    session.close().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(camera.seen().last().unwrap().method, "TEARDOWN");
}

#[tokio::test]
async fn a_hostile_session_timeout_does_not_panic() {
    let mut camera = Camera::new();
    camera.session_timeout = u64::MAX;
    camera.frames = stream_of_frames();
    let uri = camera.serve().await;
    let mut session = Session::connect(&uri, Options::default()).await.unwrap();
    assert_eq!(packets(&mut session).await.len(), 3);
}

#[tokio::test]
async fn a_slow_consumer_does_not_make_the_camera_look_silent() {
    let mut camera = Camera::new();
    camera.frames = stream_of_frames();
    camera.hold = true;
    let uri = camera.serve().await;
    let options = Options {
        idle_timeout: Duration::from_millis(100),
        ..Options::default()
    };
    let mut session = Session::connect(&uri, options).await.unwrap();
    // The packets wait while the consumer does something else for longer than
    // the idle timeout.
    tokio::time::sleep(Duration::from_millis(300)).await;
    for _ in 0..3 {
        assert!(session.next_packet().await.unwrap().is_some());
    }
}

#[tokio::test]
async fn a_connection_cut_in_the_middle_of_a_frame_is_an_error() {
    let mut camera = Camera::new();
    camera.frames = vec![
        interleaved(0, &rtp(96, false, 10, 1000, b"first")),
        vec![b'$', 0, 0, 50, 1, 2, 3],
    ];
    let uri = camera.serve().await;
    let mut session = Session::connect(&uri, Options::default()).await.unwrap();
    assert!(session.next_packet().await.unwrap().is_some());
    assert!(session.next_packet().await.unwrap_err().is_network());
}

#[tokio::test]
async fn cancelling_next_packet_loses_nothing() {
    let mut camera = Camera::new();
    camera.frames = stream_of_frames();
    camera.chunk = 3;
    let uri = camera.serve().await;
    let mut session = Session::connect(&uri, Options::default()).await.unwrap();
    let mut sequences = Vec::new();
    let mut cancelled = 0;
    loop {
        // The camera writes a few bytes a millisecond, so most of these end
        // part-way through a frame.
        match tokio::time::timeout(Duration::from_micros(700), session.next_packet()).await {
            Ok(Ok(Some(packet))) => sequences.push(packet.sequence_number),
            Ok(Ok(None)) => break,
            Ok(Err(error)) => panic!("{error}"),
            Err(_) => cancelled += 1,
        }
    }
    assert_eq!(sequences, [10, 500, 11]);
    assert!(cancelled > 0);
}

#[tokio::test]
async fn answers_a_new_nonce_sent_in_reply_to_a_keep_alive() {
    let mut camera = Camera::new();
    camera.digest = Some(("admin".into(), "s3cret".into()));
    camera.rotate_nonce = true;
    camera.session_timeout = 2;
    camera.hold = true;
    let uri = camera.serve().await;
    let options = Options {
        credentials: credentials("admin", "s3cret"),
        ..Options::default()
    };
    let mut session = Session::connect(&uri, options).await.unwrap();
    // The first keep-alive is turned down; the one after it is answered.
    let wait = tokio::time::timeout(Duration::from_millis(1800), session.next_packet()).await;
    assert!(wait.is_err());
    let seen = camera.seen();
    let pings: Vec<_> = seen
        .iter()
        .filter(|r| r.method == "OPTIONS" && r.headers.contains_key("session"))
        .collect();
    assert!(pings.len() >= 2);
    assert!(pings[0].headers["authorization"].contains("nonce1"));
    assert!(pings[1].headers["authorization"].contains("nonce2"));
}

#[tokio::test]
async fn answers_that_are_not_media_do_not_keep_a_stalled_stream_alive() {
    let mut camera = Camera::new();
    camera.hold = true;
    camera.session_timeout = 2;
    let uri = camera.serve().await;
    let options = Options {
        idle_timeout: Duration::from_millis(2500),
        ..Options::default()
    };
    let mut session = Session::connect(&uri, options).await.unwrap();
    // The camera answers every keep-alive and sends no media.
    let error = session.next_packet().await.unwrap_err();
    assert!(error.is_network());
    assert!(
        camera
            .seen()
            .iter()
            .filter(|r| r.method == "OPTIONS")
            .count()
            >= 2
    );
}

#[tokio::test]
async fn endless_blank_lines_do_not_fill_the_buffer() {
    let mut camera = Camera::new();
    camera.frames = vec![vec![b'\n'; 64 * 1024]; 64];
    camera.hold = true;
    let uri = camera.serve().await;
    let options = Options {
        idle_timeout: Duration::from_millis(500),
        ..Options::default()
    };
    let mut session = Session::connect(&uri, options).await.unwrap();
    // 4 MiB of blank lines carry no media, so the camera is soon found silent.
    assert!(session.next_packet().await.unwrap_err().is_network());
}
