//! The RTSP exchange with a camera, and the RTP packets it carries.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::time::Duration;

use rtp_types::RtpPacket;
use rtsp_types::headers::{
    CONTENT_BASE, CONTENT_LOCATION, CSEQ, HeaderName, SESSION, TRANSPORT, WWW_AUTHENTICATE,
};
use rtsp_types::{Message, Method, Request, Response, StatusCode, Version};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::time::{Instant, sleep_until, timeout};
use url::{Host, Url};

use crate::auth::Authenticator;
use crate::track::{self, MediaKind, Track};
use crate::{Credentials, Error, ErrorKind};

const DEFAULT_PORT: u16 = 554;
/// The session timeout RFC 2326 assumes when the camera names none.
const DEFAULT_SESSION_TIMEOUT: u64 = 60;
/// More than any RTSP message or interleaved frame is worth buffering.
const MAX_BUFFERED: usize = 256 * 1024;
/// Packets that arrive before the PLAY response is read are kept, up to this
/// many bytes of them.
const MAX_EARLY_BYTES: usize = 4 * 1024 * 1024;
/// The most that is read of a message without finding where it ends.
const MAX_UNFINISHED: usize = 16 * 1024;
const READ_CHUNK: usize = 16 * 1024;
/// A camera may list many tracks; more than this many are not set up.
const MAX_TRACKS: usize = 16;
/// The longest session timeout the camera names that is believed.
const MAX_SESSION_TIMEOUT: u64 = 3600;

/// How to reach and read a camera.
#[derive(Clone, Debug)]
pub struct Options {
    /// The camera's credentials. Credentials in the URL are used when there
    /// are none here, and never sent in a URL.
    pub credentials: Option<Credentials>,
    /// Whether to set up audio tracks next to the video ones.
    pub audio: bool,
    /// How long the TCP connection may take to open.
    pub connect_timeout: Duration,
    /// How long the camera may take to answer one request.
    pub request_timeout: Duration,
    /// How long the camera may send no RTP or RTCP packet while playing. Its
    /// answers to the session's keep-alive requests do not count, as a camera
    /// whose video has stalled often still answers them.
    pub idle_timeout: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            credentials: None,
            audio: true,
            connect_timeout: Duration::from_secs(10),
            request_timeout: Duration::from_secs(10),
            idle_timeout: Duration::from_secs(30),
        }
    }
}

/// One RTP packet of a camera's stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Packet {
    /// The [`Track::index`] it belongs to.
    pub track: usize,
    pub payload_type: u8,
    pub sequence_number: u16,
    /// In ticks of the track's [`clock_rate`](Track::clock_rate).
    pub timestamp: u32,
    pub ssrc: u32,
    /// Whether it ends a frame, for video.
    pub marker: bool,
    /// The codec data after the RTP header.
    pub payload: Vec<u8>,
}

/// A playing RTSP session.
///
/// It reads over TCP, with the RTP packets interleaved on the RTSP
/// connection. Dropping it closes the connection; [`close`](Self::close)
/// also tells the camera.
pub struct Session {
    reader: OwnedReadHalf,
    writer: OwnedWriteHalf,
    /// Bytes read and not yet consumed start at `start`.
    buffer: Vec<u8>,
    start: usize,
    /// Requests queued while playing and not yet written.
    outgoing: Vec<u8>,
    tracks: Vec<Track>,
    /// The interleaved RTP channel of each track.
    channels: Vec<u8>,
    early: VecDeque<Packet>,
    early_bytes: usize,
    /// The URL the session is played and torn down with.
    url: Url,
    session_id: Option<String>,
    cseq: u32,
    auth: Option<Authenticator>,
    credentials: Option<Credentials>,
    options: Options,
    /// When the next keep-alive request is due, and how often they are sent.
    next_keepalive: Instant,
    keepalive_period: Duration,
    last_received: Instant,
    /// Parsing a message again before this many bytes are buffered would only
    /// find it incomplete again.
    parse_at: usize,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The buffers may hold an authorization header.
        f.debug_struct("Session")
            .field("url", &self.url.as_str())
            .field("tracks", &self.tracks)
            .finish_non_exhaustive()
    }
}

/// What came off the connection.
enum Frame {
    Data {
        channel: u8,
        payload: Vec<u8>,
    },
    Response(Response<Vec<u8>>),
    /// A request from the camera, which this client does not answer.
    Request,
}

impl Session {
    /// Connects to the camera at the `rtsp://` URL and starts playing its
    /// stream. The video and audio tracks the camera describes and this crate
    /// understands are in [`tracks`](Self::tracks).
    pub async fn connect(uri: &str, mut options: Options) -> Result<Self, Error> {
        let mut url =
            Url::parse(uri).map_err(|_| Error::other("The camera's stream URL is invalid."))?;
        match url.scheme() {
            "rtsp" => {}
            "rtsps" => {
                return Err(Error::new(
                    ErrorKind::Unsupported,
                    "Encrypted RTSP streams are not supported.",
                ));
            }
            _ => return Err(Error::other("The camera's stream URL is not an RTSP URL.")),
        }
        let address = match url.host() {
            Some(Host::Domain(domain)) => {
                format!("{domain}:{}", url.port().unwrap_or(DEFAULT_PORT))
            }
            Some(Host::Ipv4(ip)) => {
                SocketAddr::from((ip, url.port().unwrap_or(DEFAULT_PORT))).to_string()
            }
            Some(Host::Ipv6(ip)) => {
                SocketAddr::from((ip, url.port().unwrap_or(DEFAULT_PORT))).to_string()
            }
            None => return Err(Error::other("The camera's stream URL has no host.")),
        };
        if options.credentials.is_none() && !url.username().is_empty() {
            options.credentials = Some(Credentials {
                username: percent_decode(url.username()),
                password: percent_decode(url.password().unwrap_or_default()),
            });
        }
        // Credentials never travel in a URL.
        let _ = url.set_username("");
        let _ = url.set_password(None);

        let stream = timeout(options.connect_timeout, TcpStream::connect(&address))
            .await
            .map_err(|_| Error::network("The camera did not answer."))?
            .map_err(|_| Error::network("Could not connect to the camera."))?;
        let _ = stream.set_nodelay(true);
        let (reader, writer) = stream.into_split();
        let now = Instant::now();
        let mut session = Self {
            reader,
            writer,
            buffer: Vec::new(),
            start: 0,
            outgoing: Vec::new(),
            tracks: Vec::new(),
            channels: Vec::new(),
            early: VecDeque::new(),
            early_bytes: 0,
            url,
            session_id: None,
            cseq: 0,
            auth: None,
            credentials: options.credentials.clone(),
            next_keepalive: now + Duration::from_secs(DEFAULT_SESSION_TIMEOUT / 2),
            keepalive_period: Duration::from_secs(DEFAULT_SESSION_TIMEOUT / 2),
            options,
            last_received: now,
            parse_at: 0,
        };
        session.start_playing().await?;
        Ok(session)
    }

    /// The tracks being played.
    pub fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    /// The next RTP packet from the camera. `Ok(None)` means the camera
    /// ended the stream by closing the connection; an error means the
    /// connection failed or the camera went silent.
    ///
    /// Cancelling the future loses nothing. The session keeps itself alive
    /// while the caller is busy elsewhere, as long as the caller returns here
    /// before the camera's session times out.
    pub async fn next_packet(&mut self) -> Result<Option<Packet>, Error> {
        loop {
            self.keep_alive();
            if let Some(packet) = self.early.pop_front() {
                return Ok(Some(packet));
            }
            while let Some(frame) = self.take_frame()? {
                match frame {
                    Frame::Data { channel, payload } => {
                        // RTP or RTCP: the media connection is alive.
                        self.last_received = Instant::now();
                        if let Some(packet) = self.packet(channel, &payload) {
                            return Ok(Some(packet));
                        }
                    }
                    Frame::Response(response) => self.answer_challenge(&response),
                    Frame::Request => {}
                }
            }
            enum Event {
                Read(std::io::Result<usize>),
                Wrote(std::io::Result<usize>),
                KeepAlive,
                Idle,
            }
            let idle = self.last_received + self.options.idle_timeout;
            // Data comes first: a caller that paused for longer than the idle
            // timeout finds the camera's bytes waiting, not silence.
            let event = tokio::select! {
                biased;
                read = self.reader.read_buf(&mut self.buffer) => Event::Read(read),
                wrote = self.writer.write(&self.outgoing), if !self.outgoing.is_empty() => {
                    Event::Wrote(wrote)
                }
                _ = sleep_until(self.next_keepalive) => Event::KeepAlive,
                _ = sleep_until(idle) => Event::Idle,
            };
            match event {
                Event::Read(Ok(0)) if self.start == self.buffer.len() => return Ok(None),
                Event::Read(Ok(0)) => {
                    return Err(Error::network("The camera closed the connection abruptly."));
                }
                Event::Read(Ok(_)) => {
                    if self.buffer.len() - self.start > MAX_BUFFERED {
                        return Err(Error::other("The camera sent an oversized message."));
                    }
                }
                Event::Wrote(Ok(written)) => {
                    self.outgoing.drain(..written);
                }
                Event::Read(Err(_)) | Event::Wrote(Err(_)) => {
                    return Err(Error::network("The connection to the camera was lost."));
                }
                Event::KeepAlive => self.keep_alive(),
                Event::Idle => {
                    return Err(Error::network("The camera stopped sending the stream."));
                }
            }
        }
    }

    /// Queues a keep-alive request when one is due, and writes what the
    /// connection takes without waiting. A caller that is behind on packets
    /// would otherwise never reach the select that sends it.
    fn keep_alive(&mut self) {
        if Instant::now() >= self.next_keepalive {
            self.next_keepalive = Instant::now() + self.keepalive_period;
            // A camera that does not read leaves its backlog to the idle timeout.
            if self.outgoing.is_empty() {
                let url = self.url.clone();
                if let Ok(bytes) = self.encode(Method::Options, &url, &[]) {
                    self.outgoing.extend_from_slice(&bytes);
                }
            }
        }
        if !self.outgoing.is_empty()
            && let Ok(written) = self.writer.try_write(&self.outgoing)
        {
            self.outgoing.drain(..written);
        }
    }

    /// Takes the fresh challenge of a camera that turned a keep-alive request
    /// down, as when its nonce expired, for the requests that follow.
    fn answer_challenge(&mut self, response: &Response<Vec<u8>>) {
        if response.status() != StatusCode::Unauthorized {
            return;
        }
        if let Some(credentials) = self.credentials.clone()
            && let Some(auth) = Authenticator::from_challenges(credentials, challenges(response))
        {
            self.auth = Some(auth);
            // Ask again now: the next ping could come after the session expired.
            self.next_keepalive = Instant::now();
        }
    }

    /// Tells the camera to end the session, without waiting long for it.
    pub async fn close(mut self) {
        let url = self.url.clone();
        if let Ok(bytes) = self.encode(Method::Teardown, &url, &[]) {
            let _ = timeout(Duration::from_secs(2), async {
                self.writer.write_all(&self.outgoing).await?;
                self.writer.write_all(&bytes).await?;
                self.writer.shutdown().await
            })
            .await;
        }
    }

    /// OPTIONS, DESCRIBE, SETUP of every track and PLAY.
    async fn start_playing(&mut self) -> Result<(), Error> {
        let url = self.url.clone();
        let options = self.request(Method::Options, &url, &[]).await?;
        // Cameras differ on OPTIONS; the later requests say what matters.
        let _ = options;

        let describe = self
            .request(Method::Describe, &url, &[("Accept", "application/sdp")])
            .await?;
        expect_ok(&describe, "DESCRIBE")?;
        let base = [CONTENT_BASE, CONTENT_LOCATION]
            .iter()
            .find_map(|name| header(&describe, name))
            .filter(|base| Url::parse(base).is_ok())
            .map_or_else(|| url.to_string(), str::to_owned);
        let sdp = describe.body().as_slice();
        let sdp = sdp.strip_suffix(&[0]).unwrap_or(sdp);
        let tracks = track::tracks(sdp, &base, self.options.audio).map_err(Error::other)?;
        let aggregate = aggregate_control(sdp, &base);
        if tracks.is_empty() {
            return Err(Error::new(
                ErrorKind::Unsupported,
                "The camera offers no video or audio this app can read.",
            ));
        }

        let mut channel = 0u8;
        for track in tracks.into_iter().take(MAX_TRACKS) {
            // Both the RTP and the RTCP channel are asked for.
            let transport = format!(
                "RTP/AVP/TCP;unicast;interleaved={channel}-{}",
                channel.wrapping_add(1)
            );
            let control = Url::parse(&track.control)
                .map_err(|_| Error::other("The camera described an invalid track URL."))?;
            let response = self
                .request(Method::Setup, &control, &[("Transport", &transport)])
                .await?;
            if !is_success(&response) {
                if track.kind == MediaKind::Audio {
                    // Video is what matters; audio is optional.
                    continue;
                }
                return Err(status_error("SETUP", &response));
            }
            let Some(granted) = header(&response, &TRANSPORT).and_then(interleaved_channel) else {
                if track.kind == MediaKind::Audio {
                    continue;
                }
                return Err(Error::new(
                    ErrorKind::Unsupported,
                    "The camera does not stream over the RTSP connection.",
                ));
            };
            if let Some(value) = header(&response, &SESSION) {
                let (id, session_timeout) = parse_session(value);
                if self.session_id.is_none() {
                    self.session_id = Some(id);
                    // Twice within the session timeout, and within the idle one.
                    let period =
                        Duration::from_secs(session_timeout.clamp(2, MAX_SESSION_TIMEOUT) / 2)
                            .min(self.options.idle_timeout / 2)
                            .max(Duration::from_secs(1));
                    self.keepalive_period = period;
                    self.next_keepalive = Instant::now() + period;
                }
            }
            if self.channels.contains(&granted) {
                return Err(Error::other("The camera reused an interleaved channel."));
            }
            let mut track = track;
            track.index = self.tracks.len();
            self.tracks.push(track);
            self.channels.push(granted);
            channel = channel.wrapping_add(2);
        }
        if self.tracks.is_empty() {
            return Err(Error::new(
                ErrorKind::Unsupported,
                "The camera offers no video or audio this app can read.",
            ));
        }

        let play_url = Url::parse(&aggregate)
            .map_err(|_| Error::other("The camera described an invalid stream URL."))?;
        let play = self
            .request(Method::Play, &play_url, &[("Range", "npt=0.000-")])
            .await?;
        if !is_success(&play) {
            return Err(status_error("PLAY", &play));
        }
        self.url = play_url;
        self.last_received = Instant::now();
        Ok(())
    }

    /// Sends a request and waits for its response, answering one 401 with the
    /// credentials. Packets that arrive in the meantime are kept.
    async fn request(
        &mut self,
        method: Method,
        url: &Url,
        headers: &[(&str, &str)],
    ) -> Result<Response<Vec<u8>>, Error> {
        let mut challenged = false;
        loop {
            let response = self.exchange(method.clone(), url, headers).await?;
            if response.status() != StatusCode::Unauthorized {
                return Ok(response);
            }
            let Some(credentials) = self.credentials.clone() else {
                return Err(Error::new(
                    ErrorKind::Authentication,
                    "The camera requires a user name and password.",
                ));
            };
            // A camera may hand out a new nonce with every request, so a
            // challenge is answered once per request.
            if challenged {
                return Err(Error::new(
                    ErrorKind::Authentication,
                    "The camera rejected the credentials.",
                ));
            }
            let challenges = challenges(&response);
            let none = challenges.is_empty();
            let Some(authenticator) = Authenticator::from_challenges(credentials, challenges)
            else {
                return Err(if none {
                    Error::new(
                        ErrorKind::Authentication,
                        "The camera rejected the credentials.",
                    )
                } else {
                    Error::new(
                        ErrorKind::Unsupported,
                        "The camera needs a way of signing in this app does not support.",
                    )
                });
            };
            self.auth = Some(authenticator);
            challenged = true;
        }
    }

    async fn exchange(
        &mut self,
        method: Method,
        url: &Url,
        headers: &[(&str, &str)],
    ) -> Result<Response<Vec<u8>>, Error> {
        let bytes = self.encode(method, url, headers)?;
        let cseq = self.cseq;
        let limit = Instant::now() + self.options.request_timeout;
        tokio::time::timeout_at(limit, self.writer.write_all(&bytes))
            .await
            .map_err(|_| Error::network("The camera did not answer."))?
            .map_err(|_| Error::network("The connection to the camera was lost."))?;
        loop {
            if Instant::now() >= limit {
                return Err(Error::network("The camera did not answer."));
            }
            while let Some(frame) = self.take_frame()? {
                match frame {
                    // Some cameras leave the sequence number out. Only one request
                    // is outstanding while setting up.
                    Frame::Response(response)
                        if response_cseq(&response).is_none_or(|received| received == cseq) =>
                    {
                        return Ok(response);
                    }
                    Frame::Data { channel, payload } => {
                        if let Some(packet) = self.packet(channel, &payload) {
                            self.early_bytes += packet.payload.len();
                            if self.early_bytes > MAX_EARLY_BYTES {
                                return Err(Error::other(
                                    "The camera sent too much before it started playing.",
                                ));
                            }
                            self.early.push_back(packet);
                        }
                    }
                    Frame::Response(_) | Frame::Request => {}
                }
            }
            let read = tokio::time::timeout_at(limit, self.reader.read_buf(&mut self.buffer))
                .await
                .map_err(|_| Error::network("The camera did not answer."))?
                .map_err(|_| Error::network("The connection to the camera was lost."))?;
            if read == 0 {
                return Err(Error::network("The camera closed the connection."));
            }
            self.last_received = Instant::now();
            if self.buffer.len() - self.start > MAX_BUFFERED {
                return Err(Error::other("The camera sent an oversized message."));
            }
        }
    }

    /// Serializes a request with the next sequence number, the session and the
    /// authorization, if they exist.
    fn encode(
        &mut self,
        method: Method,
        url: &Url,
        headers: &[(&str, &str)],
    ) -> Result<Vec<u8>, Error> {
        self.cseq += 1;
        let name = method_name(&method);
        let mut builder = Request::builder(method, Version::V1_0)
            .request_uri(url.clone())
            .header(CSEQ, self.cseq.to_string());
        for (key, value) in headers {
            let key = HeaderName::try_from(*key).map_err(|_| Error::other("Invalid header."))?;
            builder = builder.header(key, *value);
        }
        if let Some(id) = &self.session_id {
            builder = builder.header(SESSION, id.as_str());
        }
        if let Some(auth) = &mut self.auth {
            builder = builder.header(
                HeaderName::try_from("Authorization").expect("a valid name"),
                auth.authorize(name, url.as_str()),
            );
        }
        let mut bytes = Vec::new();
        builder
            .empty()
            .write(&mut bytes)
            .map_err(|_| Error::other("Could not write a request."))?;
        Ok(bytes)
    }

    /// The next complete frame of the buffer, consumed from it.
    fn take_frame(&mut self) -> Result<Option<Frame>, Error> {
        // Cameras sometimes follow a message with a stray line break.
        while self
            .buffer
            .get(self.start)
            .is_some_and(|byte| matches!(byte, b'\r' | b'\n' | b' ' | 0))
        {
            self.start += 1;
        }
        self.compact();
        if self.buffer.len() < self.parse_at {
            return Ok(None);
        }
        let available = &self.buffer[self.start..];
        let frame = if available.first() == Some(&b'$') {
            if available.len() < 4 {
                return Ok(None);
            }
            let length = usize::from(u16::from_be_bytes([available[2], available[3]]));
            if available.len() < 4 + length {
                return Ok(None);
            }
            let frame = Frame::Data {
                channel: available[1],
                payload: available[4..4 + length].to_vec(),
            };
            self.start += 4 + length;
            frame
        } else if available.is_empty() {
            return Ok(None);
        } else {
            match Message::<Vec<u8>>::parse(available) {
                Ok((message, consumed)) => {
                    self.start += consumed;
                    match message {
                        Message::Response(response) => Frame::Response(response),
                        Message::Request(_) => Frame::Request,
                        Message::Data(data) => Frame::Data {
                            channel: data.channel_id(),
                            payload: data.into_body(),
                        },
                    }
                }
                Err(rtsp_types::ParseError::Incomplete(None))
                    if available.len() > MAX_UNFINISHED =>
                {
                    return Err(Error::other("The camera sent an unreadable message."));
                }
                Err(rtsp_types::ParseError::Incomplete(needed)) => {
                    self.parse_at = needed.map_or(0, |needed| self.buffer.len() + needed.get());
                    return Ok(None);
                }
                Err(_) => return Err(Error::other("The camera sent an unreadable message.")),
            }
        };
        self.parse_at = 0;
        self.compact();
        Ok(Some(frame))
    }

    /// Forgets the bytes already consumed.
    fn compact(&mut self) {
        if self.start == self.buffer.len() {
            self.buffer.clear();
            self.start = 0;
        } else if self.start >= READ_CHUNK * 4 {
            self.buffer.drain(..self.start);
            self.start = 0;
            self.parse_at = 0;
        }
    }

    /// The packet in an interleaved frame, when it is a well-formed RTP packet
    /// of a track. RTCP and damaged packets are dropped.
    fn packet(&self, channel: u8, payload: &[u8]) -> Option<Packet> {
        let track = self.channels.iter().position(|rtp| *rtp == channel)?;
        let rtp = RtpPacket::parse(payload).ok()?;
        Some(Packet {
            track,
            payload_type: rtp.payload_type(),
            sequence_number: rtp.sequence_number(),
            timestamp: rtp.timestamp(),
            ssrc: rtp.ssrc(),
            marker: rtp.marker_bit(),
            payload: rtp.payload().to_vec(),
        })
    }
}

fn method_name(method: &Method) -> &'static str {
    match method {
        Method::Describe => "DESCRIBE",
        Method::Options => "OPTIONS",
        Method::Play => "PLAY",
        Method::Setup => "SETUP",
        Method::Teardown => "TEARDOWN",
        _ => "OPTIONS",
    }
}

fn header<'a>(response: &'a Response<Vec<u8>>, name: &HeaderName) -> Option<&'a str> {
    response.header(name).map(|value| value.as_str())
}

fn challenges(response: &Response<Vec<u8>>) -> Vec<&str> {
    response
        .headers()
        .filter(|(name, _)| **name == WWW_AUTHENTICATE)
        .map(|(_, value)| value.as_str())
        .collect()
}

fn response_cseq(response: &Response<Vec<u8>>) -> Option<u32> {
    header(response, &CSEQ)?.trim().parse().ok()
}

fn is_success(response: &Response<Vec<u8>>) -> bool {
    u16::from(response.status()) / 100 == 2
}

fn expect_ok(response: &Response<Vec<u8>>, method: &str) -> Result<(), Error> {
    if is_success(response) {
        Ok(())
    } else {
        Err(status_error(method, response))
    }
}

fn status_error(method: &str, response: &Response<Vec<u8>>) -> Error {
    let status = u16::from(response.status());
    match status {
        404 => Error::other("The camera has no stream at this address."),
        401 | 403 => Error::new(
            ErrorKind::Authentication,
            "The camera rejected the credentials.",
        ),
        503 => Error::network("The camera is busy."),
        _ => Error::other(format!("The camera answered {status} to {method}.")),
    }
}

/// The `Session` header's id and timeout in seconds.
fn parse_session(value: &str) -> (String, u64) {
    let mut parts = value.split(';');
    let id = parts.next().unwrap_or_default().trim().to_owned();
    let timeout = parts
        .filter_map(|part| part.trim().split_once('='))
        .find(|(key, _)| key.trim().eq_ignore_ascii_case("timeout"))
        .and_then(|(_, value)| value.trim().parse().ok())
        .unwrap_or(DEFAULT_SESSION_TIMEOUT);
    (id, timeout)
}

/// The RTP channel of the `interleaved=a-b` parameter of a `Transport` header.
fn interleaved_channel(value: &str) -> Option<u8> {
    value.split(';').find_map(|part| {
        let (key, channels) = part.trim().split_once('=')?;
        if !key.trim().eq_ignore_ascii_case("interleaved") {
            return None;
        }
        channels.split('-').next()?.trim().parse().ok()
    })
}

/// The URL that plays every track: the session-level `a=control` when it is a
/// URL or a path, else the base.
fn aggregate_control(sdp: &[u8], base: &str) -> String {
    sdp_types::Session::parse(sdp)
        .ok()
        .and_then(|sdp| {
            sdp.get_first_attribute_value("control")
                .flatten()
                .map(|control| track::resolve(base, control.trim()))
        })
        .unwrap_or_else(|| base.to_owned())
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && let Some(hex) = value.get(index + 1..index + 3)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            decoded.push(byte);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_session_header() {
        assert_eq!(parse_session("abc123"), ("abc123".into(), 60));
        assert_eq!(parse_session("abc123 ; timeout=30"), ("abc123".into(), 30));
    }

    #[test]
    fn reads_the_granted_channel() {
        assert_eq!(
            interleaved_channel("RTP/AVP/TCP;unicast;interleaved=4-5;ssrc=1"),
            Some(4)
        );
        assert_eq!(interleaved_channel("RTP/AVP;unicast;client_port=1-2"), None);
    }

    #[test]
    fn decodes_percent_escaped_credentials() {
        assert_eq!(percent_decode("p%40ss%3Aword"), "p@ss:word");
        assert_eq!(percent_decode("100%"), "100%");
    }
}
