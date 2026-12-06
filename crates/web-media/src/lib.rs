//! GTK-independent, shared RTSP-to-WebRTC media for a trusted HTTP server.
//!
//! Calls can block on GStreamer and must run on a blocking worker, not an async
//! executor or GTK thread. Keys identify a camera/profile and MUST NOT contain
//! credentials. A key must not be reused for different sources while in use.
//! SDP contains network addresses and must only be exchanged with authorized
//! clients. This crate does not implement HTTP, authentication, or TLS.

use std::{
    collections::HashMap,
    fmt,
    sync::{
        Arc, Condvar, Mutex, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use gst::prelude::*;
use gstreamer as gst;
use gstreamer_sdp as sdp;
use gstreamer_webrtc as webrtc;

const TIMEOUT: Duration = Duration::from_secs(15);
/// How long to wait for the camera's other tracks after the first one starts.
/// rtspsrc only reports "all tracks added" once every listed track has sent a
/// packet, and many cameras list an audio track they never send.
const TRACK_SETTLE: Duration = Duration::from_secs(2);
const MAX_SDP: usize = 256 * 1024;
/// Video for a new viewer starts once WebRTC reports the browser connected.
/// Should it never report that, video starts after this long anyway.
const CONNECTED_FALLBACK: Duration = Duration::from_secs(5);
// videorate must not fill long input gaps: when the transcoder valve reopens
// after idling, it would otherwise duplicate the stale last frame for the
// whole idle period and flood x264enc. Gaps above one second are skipped.
const VIDEO_TRANSCODE: &str = "decodebin ! videoconvert ! videoscale ! videorate max-duplication-time=1000000000 ! video/x-raw,format=I420,width=(int)[16,1280],height=(int)[16,720],framerate=(fraction)[0/1,30/1] ! x264enc tune=zerolatency speed-preset=ultrafast key-int-max=60 bitrate=2000 ! video/x-h264,profile=constrained-baseline ! h264parse name=web_output config-interval=-1";
const AUDIO_TRANSCODE: &str =
    "decodebin ! audioconvert ! audioresample ! opusenc name=web_output bitrate=64000";

/// The camera URI can itself contain credentials. Never log this value.
pub struct Request {
    pub uri: String,
    pub username: String,
    pub password: String,
}

/// An error safe to return to an authenticated client; no source URI or SDP is included.
#[derive(Debug, Clone)]
pub struct Error(String);
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Error {}
fn error(message: impl Into<String>) -> Error {
    Error(message.into())
}

// RFC 7587 RTP Opus is 48 kHz and advertises two channels even for mono.
// Nonstandard or underspecified camera caps retain the decoder/encoder path.
fn browser_opus_rtp(caps: &gst::StructureRef) -> bool {
    caps.get::<i32>("clock-rate").ok() == Some(48_000)
        && caps.get::<&str>("encoding-params").ok() == Some("2")
}

// rtph264pay may emit STAP-A, which RFC 6184 permits only in mode 1.
fn browser_rtp_compatible(caps: &gst::StructureRef, codec: &str) -> bool {
    caps.get::<&str>("encoding-name")
        .ok()
        .is_some_and(|name| name.eq_ignore_ascii_case(codec))
        && (codec != "H264" || caps.get::<&str>("packetization-mode").ok() == Some("1"))
}
fn browser_constrained_level(browser: &gst::StructureRef) -> Option<u8> {
    let value = browser.get::<&str>("profile-level-id").ok()?;
    if value.len() != 6 || !value.is_ascii() {
        return None;
    }
    let profile = u8::from_str_radix(&value[..2], 16).ok()?;
    let constraints = u8::from_str_radix(&value[2..4], 16).ok()?;
    if profile != 0x42 || constraints & 0x40 == 0 || constraints & 0x03 != 0 {
        return None;
    }
    let level = u8::from_str_radix(&value[4..], 16).ok()?;
    if !matches!(
        level,
        10 | 11
            | 12
            | 13
            | 20
            | 21
            | 22
            | 30
            | 31
            | 32
            | 40
            | 41
            | 42
            | 50
            | 51
            | 52
            | 60
            | 61
            | 62
    ) {
        return None;
    }
    // Level 1b uses level_idc 11 with constraint_set3_flag; round down
    // rather than incorrectly allowing a level 1.1 camera.
    Some(if level == 11 && constraints & 0x10 != 0 {
        10
    } else {
        level
    })
}

// Only pass camera video through when both caps prove a bounded WebRTC-compatible
// constrained-baseline stream. Missing or unusual caps always transcode.
fn compatible_camera_h264(camera: &gst::StructureRef, browser: &gst::StructureRef) -> bool {
    let (Ok(width), Ok(height), Ok(rate)) = (
        camera.get::<i32>("width"),
        camera.get::<i32>("height"),
        camera.get::<gst::Fraction>("framerate"),
    ) else {
        return false;
    };
    if !(16..=1280).contains(&width)
        || !(16..=720).contains(&height)
        || rate.denom() <= 0
        || rate.numer() <= 0
        || i64::from(rate.numer()) > 30 * i64::from(rate.denom())
        || camera.get::<&str>("profile").ok() != Some("constrained-baseline")
    {
        return false;
    }
    let level = camera.get::<&str>("level").ok().and_then(|s| {
        let (major, minor) = s.split_once('.').unwrap_or((s, "0"));
        major
            .parse::<u8>()
            .ok()?
            .checked_mul(10)?
            .checked_add(minor.parse::<u8>().ok()?)
    });
    let Some(level) = level else { return false };
    let (max_frame, max_rate) = match level {
        10 => (99, 1485),
        11 => (396, 3000),
        12 => (396, 6000),
        13 | 20 => (396, 11880),
        21 => (792, 19800),
        22 => (1620, 20250),
        30 => (1620, 40500),
        31 => (3600, 108000),
        _ => return false,
    };
    let frame = i64::from((width + 15) / 16) * i64::from((height + 15) / 16);
    let macroblocks = frame * i64::from(rate.numer());
    let denominator = i64::from(rate.denom());
    let within_optional_limit = |key: &str, value: i64| {
        !browser.has_field(key)
            || browser
                .get::<&str>(key)
                .ok()
                .and_then(|limit| limit.parse::<i64>().ok())
                .is_some_and(|limit| value <= limit)
    };
    frame <= max_frame
        && macroblocks <= max_rate * denominator
        && browser_constrained_level(browser).is_some_and(|maximum| level <= maximum)
        && within_optional_limit("max-fs", frame)
        && within_optional_limit("max-mbps", (macroblocks + denominator - 1) / denominator)
        && !["max-br", "max-cpb", "max-dpb"]
            .iter()
            .any(|key| browser.has_field(*key))
}

fn outbound_caps(caps: &gst::Caps, codec: &str) -> gst::Caps {
    let mut result = caps.clone();
    if codec == "H264" {
        // 42c0 and 42e0 both describe constrained-baseline, but caps
        // compare profile-level-id byte-for-byte rather than by profile.
        result
            .make_mut()
            .structure_mut(0)
            .unwrap()
            .remove_field("profile-level-id");
    }
    result
}

/// Drops the video passing `pad` until its first keyframe, then removes
/// itself. A decoder or viewer that joins a stream mid-sequence would
/// otherwise get frames that refer to ones it never saw, and show corrupted
/// pictures until the camera's next keyframe.
fn drop_until_keyframe(pad: &gst::Pad) {
    drop_until_ready_keyframe(pad, || true, Arc::default());
}

/// Like [`drop_until_keyframe`], but also drops every frame, keyframes
/// included, while `ready` returns false. `skipped` counts the frames dropped
/// once ready, while waiting for a keyframe.
fn drop_until_ready_keyframe(
    pad: &gst::Pad,
    ready: impl Fn() -> bool + Send + Sync + 'static,
    skipped: Arc<AtomicUsize>,
) {
    let delta = |buffer: &gst::BufferRef| buffer.flags().contains(gst::BufferFlags::DELTA_UNIT);
    pad.add_probe(
        gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
        move |_, info| match &mut info.data {
            Some(gst::PadProbeData::Buffer(_) | gst::PadProbeData::BufferList(_)) if !ready() => {
                gst::PadProbeReturn::Drop
            }
            Some(gst::PadProbeData::Buffer(buffer)) if delta(buffer) => {
                skipped.fetch_add(1, Ordering::Relaxed);
                gst::PadProbeReturn::Drop
            }
            Some(gst::PadProbeData::BufferList(list)) => {
                match list.iter().position(|buffer| !delta(buffer)) {
                    None => {
                        skipped.fetch_add(list.len(), Ordering::Relaxed);
                        gst::PadProbeReturn::Drop
                    }
                    Some(first) => {
                        if first > 0 {
                            skipped.fetch_add(first, Ordering::Relaxed);
                            list.make_mut().remove(..first);
                        }
                        gst::PadProbeReturn::Remove
                    }
                }
            }
            Some(gst::PadProbeData::Buffer(_)) => gst::PadProbeReturn::Remove,
            _ => gst::PadProbeReturn::Ok,
        },
    );
}

/// Whether a new viewer's video can start: once WebRTC reports the browser
/// connected, or after [`CONNECTED_FALLBACK`] in case it never does.
fn video_ready(connected: bool, waited: Duration) -> bool {
    connected || waited >= CONNECTED_FALLBACK
}

/// Asks upstream for a keyframe, so a viewer that just joined does not wait
/// for the next scheduled one. The shared encoder makes one at once; for a
/// camera passed through, rtspsrc's RTP session can turn the request into a
/// picture loss indication, which a camera may answer or ignore.
fn force_key_unit() -> gst::Event {
    gst::event::CustomUpstream::new(
        gst::Structure::builder("GstForceKeyUnit")
            .field("all-headers", true)
            .build(),
    )
}

/// Lets video through the shared transcoder again. Its decoder still holds the
/// pictures from before the valve closed, so it starts again at a keyframe.
fn open_transcoder(valve: &gst::Element) {
    if let Some(output) = valve.static_pad("src") {
        drop_until_keyframe(&output);
    }
    valve.set_property("drop", false);
}

fn media_decoder_bin(depay: &str, tail: &str) -> Result<gst::Bin, String> {
    let bin = gst::parse::bin_from_description(&format!("{depay} name=web_depay ! {tail}"), false)
        .map_err(|_| {
            "Could not construct the camera media decoder; check depayloader and decoder plugins."
                .to_owned()
        })?;
    for (element, pad, name) in [("web_depay", "sink", "sink"), ("web_output", "src", "src")] {
        let target = bin
            .by_name(element)
            .and_then(|element| element.static_pad(pad))
            .ok_or_else(|| "The camera media decoder is missing a pad.".to_owned())?;
        let ghost = gst::GhostPad::builder_with_target(&target)
            .map_err(|_| "Could not configure the camera media decoder pad.".to_owned())?
            .name(name)
            .build();
        bin.add_pad(&ghost)
            .map_err(|_| "Could not add the camera media decoder pad.".to_owned())?;
    }
    Ok(bin)
}

type Failure = Arc<Mutex<Option<Error>>>;
/// The top-level pipeline elements each viewer owns (its webrtcbin and media
/// branch bins), paired with that viewer's own failure slot.
type ViewerElements = Arc<Mutex<Vec<(gst::Element, Failure)>>>;

fn record(slot: &Mutex<Option<Error>>, failure: Error) {
    let mut slot = slot.lock().unwrap();
    if slot.is_none() {
        *slot = Some(failure);
    }
}

/// The failure slot of the viewer that owns `source`, if any of its ancestors
/// is a viewer element.
fn viewer_failure(viewers: &ViewerElements, source: &gst::Object) -> Option<Failure> {
    let viewers = viewers.lock().unwrap();
    let mut current = Some(source.clone());
    while let Some(object) = current {
        if let Some((_, failure)) = viewers
            .iter()
            .find(|(element, _)| element.upcast_ref::<gst::Object>() == &object)
        {
            return Some(Arc::clone(failure));
        }
        current = object.parent();
    }
    None
}

// Every viewer adds its own elements to the shared camera pipeline. Errors
// from those elements fail only that viewer; errors anywhere else (camera
// source, depayloaders, decoders, the shared transcoder and tees) and EOS fail
// the stream for every viewer.
fn monitor(
    pipeline: &gst::Pipeline,
    stream: Failure,
    viewers: ViewerElements,
) -> Result<(), Error> {
    pipeline
        .bus()
        .ok_or_else(|| error("Could not monitor camera ingest."))?
        .set_sync_handler(move |_, message| {
            match message.view() {
                gst::MessageView::Error(message) => {
                    let factory = message
                        .src()
                        .and_then(|source| source.downcast_ref::<gst::Element>())
                        .and_then(|element| element.factory())
                        .map(|factory| factory.name().to_string())
                        .unwrap_or_else(|| "GStreamer".to_owned());
                    let category = message.error().kind::<gst::StreamError>();
                    let reason = message.debug().and_then(|debug| {
                        ["not-negotiated", "not-linked", "not-supported", "flushing"]
                            .into_iter()
                            .find(|reason| debug.contains(reason))
                    });
                    match message.src().and_then(|source| viewer_failure(&viewers, source)) {
                        Some(viewer) => record(
                            &viewer,
                            error(format!("Viewer media failed in {factory} ({category:?}, {reason:?}).")),
                        ),
                        None => record(
                            &stream,
                            error(format!("Camera media failed in {factory} ({category:?}, {reason:?}). Check camera connectivity and GStreamer codec plugins.")),
                        ),
                    }
                }
                gst::MessageView::Eos(_) => record(&stream, error("Camera media ended.")),
                _ => {}
            }
            gst::BusSyncReply::Drop
        });
    Ok(())
}

/// Owns the registry of shared ingests. Dropping it does not stop retained streams.
pub struct MediaManager {
    streams: Mutex<HashMap<String, Weak<Inner>>>,
    max_streams: usize,
    max_peers: usize,
}

impl MediaManager {
    pub fn new(max_streams: usize, max_peers_per_stream: usize) -> Result<Self, Error> {
        if max_streams == 0 || max_peers_per_stream == 0 {
            return Err(error("Media limits must be greater than zero."));
        }
        gst::init().map_err(|_| error("Could not initialize GStreamer."))?;
        Ok(Self {
            streams: Mutex::new(HashMap::new()),
            max_streams,
            max_peers: max_peers_per_stream,
        })
    }

    /// Reuses an existing ingest for `key`, otherwise starts a new one. The
    /// supplied request is ignored when the key already exists.
    pub fn open(&self, key: &str, request: Request) -> Result<Stream, Error> {
        let mut streams = self.streams.lock().unwrap();
        streams.retain(|_, value| value.strong_count() > 0);
        if let Some(inner) = streams.get(key).and_then(Weak::upgrade) {
            return Ok(Stream { inner });
        }
        if streams.len() >= self.max_streams {
            return Err(error("The active camera stream limit has been reached."));
        }
        for name in [
            "rtspsrc",
            "decodebin",
            "queue",
            "tee",
            "valve",
            "fakesink",
            "videoconvert",
            "videoscale",
            "videorate",
            "x264enc",
            "h264parse",
            "audioconvert",
            "audioresample",
            "opusenc",
            "rtph264pay",
            "rtpopuspay",
            "webrtcbin",
        ] {
            if gst::ElementFactory::find(name).is_none() {
                return Err(error(format!(
                    "Missing GStreamer element {name}; install the corresponding GStreamer plugin."
                )));
            }
        }
        let inner = Arc::new(Inner::start(request, self.max_peers)?);
        streams.insert(key.to_owned(), Arc::downgrade(&inner));
        Ok(Stream { inner })
    }
}

#[derive(Default)]
struct Tracks {
    video: bool,
    audio: bool,
    unsupported_audio: bool,
    /// rtspsrc reported that every listed track has started.
    ready: bool,
    first_track: Option<Instant>,
    failed: Option<String>,
}
impl Tracks {
    /// Whether viewers can use the tracks seen so far: every listed track has
    /// started, or the others had [`TRACK_SETTLE`] to follow the first one.
    fn settled(&self, now: Instant) -> bool {
        self.ready
            || self
                .first_track
                .is_some_and(|first| now.duration_since(first) >= TRACK_SETTLE)
    }
}
struct Inner {
    pipeline: gst::Pipeline,
    video: gst::Element,
    raw_video: gst::Element,
    video_valve: Arc<Mutex<Option<gst::Element>>>,
    transcode_peers: Mutex<usize>,
    audio: gst::Element,
    tracks: Arc<(Mutex<Tracks>, Condvar)>,
    peers: Mutex<usize>,
    failure: Failure,
    viewers: ViewerElements,
    max_peers: usize,
}
impl Drop for Inner {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

impl Inner {
    fn start(request: Request, max_peers: usize) -> Result<Self, Error> {
        let pipeline = gst::parse::launch(
            "rtspsrc name=source latency=500 drop-on-latency=true protocols=tcp \
             tee name=video allow-not-linked=true tee name=raw_video allow-not-linked=true tee name=audio allow-not-linked=true",
        )
        .map_err(|_| error("Could not construct the camera pipeline. Check GStreamer plugins."))?
        .downcast::<gst::Pipeline>()
        .map_err(|_| error("Could not construct the camera pipeline."))?;
        let failure = Arc::new(Mutex::new(None));
        let viewers = ViewerElements::default();
        monitor(&pipeline, Arc::clone(&failure), Arc::clone(&viewers))?;
        let source = pipeline
            .by_name("source")
            .ok_or_else(|| error("Could not configure the camera source."))?;
        let video = pipeline
            .by_name("video")
            .ok_or_else(|| error("Could not configure video."))?;
        let raw_video = pipeline
            .by_name("raw_video")
            .ok_or_else(|| error("Could not configure the H.264 camera output."))?;
        let video_valve = Arc::new(Mutex::new(None));
        let pending_valve = Arc::clone(&video_valve);
        let audio = pipeline
            .by_name("audio")
            .ok_or_else(|| error("Could not configure audio."))?;
        source.set_property("location", &request.uri);
        source.set_property("user-id", &request.username);
        source.set_property("user-pw", &request.password);
        let tracks = Arc::new((Mutex::new(Tracks::default()), Condvar::new()));
        let pending = Arc::clone(&tracks);
        let weak_pipeline = pipeline.downgrade();
        let weak_video = video.downgrade();
        let weak_raw_video = raw_video.downgrade();
        let weak_audio = audio.downgrade();
        source.connect_pad_added(move |source, pad| {
            let Some(caps) = pad.current_caps() else { return; };
            let Some(s) = caps.structure(0) else { return; };
            let media = s.get::<&str>("media").unwrap_or("");
            let codec = s.get::<&str>("encoding-name").unwrap_or("");
            pending.0.lock().unwrap().first_track.get_or_insert_with(Instant::now);
            let depay = match (media, codec) {
                ("video", "H264") => "rtph264depay",
                ("video", "H265") => "rtph265depay",
                ("video", "JPEG") => "rtpjpegdepay",
                ("audio", "OPUS") => "rtpopusdepay",
                ("audio", "PCMA") => "rtppcmadepay",
                ("audio", "PCMU") => "rtppcmudepay",
                ("audio", "MPEG4-GENERIC") => "rtpmp4gdepay",
                _ => {
                    if media == "audio" { pending.0.lock().unwrap().unsupported_audio = true; }
                    return;
                },
            };
            let (lock, ready) = &*pending;
            let mut state = lock.lock().unwrap();
            if (media == "video" && state.video) || (media == "audio" && state.audio) { return; }
            let tail = if media == "video" {
                VIDEO_TRANSCODE
            } else if codec == "OPUS" && browser_opus_rtp(s) && gst::ElementFactory::find("opusparse").is_some() {
                "opusparse name=web_output"
            } else {
                AUDIO_TRANSCODE
            };
            let result = (|| -> Result<(), String> {
                let pipeline = weak_pipeline.upgrade().ok_or("The camera media pipeline closed.")?;
                let tee = if media == "video" { weak_video.upgrade() } else { weak_audio.upgrade() }
                    .ok_or("The camera media output closed.")?;
                let bin = if media == "video" && codec == "H264" {
                    let raw = weak_raw_video.upgrade().ok_or("The H.264 camera output closed.")?;
                    let source_bin = media_decoder_bin(depay, "h264parse name=web_output config-interval=-1")?;
                    let transcode = media_decoder_bin(
                        "queue",
                        &format!("valve name=web_valve drop=true drop-mode=forward-sticky-events ! {VIDEO_TRANSCODE}"),
                    )?;
                    let valve = transcode.by_name("web_valve").ok_or("Could not configure the video transcoder.")?;
                    pipeline.add_many([&source_bin, &transcode])
                        .map_err(|_| "Could not add the camera video branches.")?;
                    source_bin.link(&raw).map_err(|_| "Could not link the H.264 camera output.")?;
                    raw.link(&transcode).map_err(|_| "Could not attach the video transcoder.")?;
                    transcode.link(&tee).map_err(|_| "Could not link the video transcoder output.")?;
                    transcode.sync_state_with_parent().map_err(|_| "Could not start the video transcoder.")?;
                    *pending_valve.lock().unwrap() = Some(valve);
                    source_bin
                } else {
                    let bin = media_decoder_bin(depay, tail)?;
                    pipeline.add(&bin).map_err(|_| "Could not add the camera media decoder.")?;
                    bin.link(&tee).map_err(|_| "Could not link the camera media decoder to its output.")?;
                    bin
                };
                bin.sync_state_with_parent().map_err(|_| "Could not start the camera media decoder.")?;
                let sink = bin.static_pad("sink").ok_or("The camera media decoder has no sink pad.")?;
                pad.link(&sink).map_err(|_| format!("Could not connect the camera RTP stream to {depay}; check camera codec settings."))?;
                Ok(())
            })();
            if let Err(message) = result {
                state.failed = Some(message);
                ready.notify_all();
                gst::element_error!(source, gst::StreamError::Failed, ("Could not decode camera media. Check the camera codec and GStreamer decoder plugins."));
            } else if media == "video" { state.video = true; } else { state.audio = true; }
        });
        let pending = Arc::clone(&tracks);
        source.connect_no_more_pads(move |_| {
            let (lock, ready) = &*pending;
            lock.lock().unwrap().ready = true;
            ready.notify_all();
        });
        if pipeline.set_state(gst::State::Playing).is_err() {
            let _ = pipeline.set_state(gst::State::Null);
            return Err(error(
                "Could not start camera ingest. Check the camera and GStreamer plugins.",
            ));
        }
        Ok(Self {
            pipeline,
            video,
            raw_video,
            video_valve,
            transcode_peers: Mutex::new(0),
            audio,
            tracks,
            peers: Mutex::new(0),
            failure,
            viewers,
            max_peers,
        })
    }

    fn check(&self) -> Result<(), Error> {
        match self.failure.lock().unwrap().as_ref() {
            Some(failure) => Err(failure.clone()),
            None => Ok(()),
        }
    }
}

/// A handle to one camera/profile ingest. Clones and peers keep it alive.
#[derive(Clone)]
pub struct Stream {
    inner: Arc<Inner>,
}
impl Stream {
    /// Check for a camera-side pipeline failure, which every viewer shares and
    /// which remains visible. A single viewer's failure closes only its [`Peer`].
    pub fn check(&self) -> Result<(), Error> {
        self.inner.check()
    }

    /// Consume a fully gathered browser offer and return a fully gathered answer.
    /// The browser must offer H.264 video and, for audio, Opus receive transceivers.
    /// No trickle ICE is required. Keep the returned peer for the HTTP session.
    pub fn add_peer(&self, offer_sdp: &str) -> Result<(Peer, String), Error> {
        if offer_sdp.len() > MAX_SDP {
            return Err(error("SDP offer is too large."));
        }
        let offer = sdp::SDPMessage::parse_buffer(offer_sdp.as_bytes())
            .map_err(|_| error("Invalid SDP offer."))?;
        if offer.medias_len() > 8 {
            return Err(error("SDP offer has too many media sections."));
        }
        let deadline = Instant::now() + TIMEOUT;
        let (lock, ready) = &*self.inner.tracks;
        let mut tracks = lock.lock().unwrap();
        while !tracks.settled(Instant::now())
            && tracks.failed.is_none()
            && Instant::now() < deadline
        {
            self.inner.check()?;
            let (next, _) = ready
                .wait_timeout(tracks, Duration::from_millis(100))
                .unwrap();
            tracks = next;
        }
        if let Some(message) = tracks.failed.as_ref() {
            return Err(error(message.clone()));
        }
        if !tracks.settled(Instant::now()) {
            return Err(error(
                "Timed out waiting for camera tracks. Check camera connectivity and credentials.",
            ));
        }
        if !tracks.video {
            return Err(error(
                "Camera has no supported video track (H.264, H.265, or JPEG).",
            ));
        }
        if tracks.unsupported_audio && !tracks.audio {
            return Err(error(
                "Camera audio codec is unsupported; use Opus, AAC, PCMA, or PCMU.",
            ));
        }
        let has_audio = tracks.audio;
        drop(tracks);
        self.inner.check()?;
        let mut raw_caps = None;
        if self.inner.video_valve.lock().unwrap().is_some() {
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                raw_caps = self
                    .inner
                    .raw_video
                    .static_pad("sink")
                    .and_then(|pad| pad.current_caps());
                if raw_caps
                    .as_ref()
                    .and_then(|caps| caps.structure(0))
                    .is_some_and(|format| {
                        format.has_field("profile")
                            && format.has_field("level")
                            && format.has_field("width")
                            && format.has_field("height")
                            && format.has_field("framerate")
                    })
                {
                    break;
                }
                self.inner.check()?;
                std::thread::sleep(Duration::from_millis(25));
            }
        }
        {
            let mut peers = self.inner.peers.lock().unwrap();
            if *peers >= self.inner.max_peers {
                return Err(error("The camera viewer limit has been reached."));
            }
            *peers += 1;
        }
        let mut peer = Peer::new(Arc::clone(&self.inner))?;
        let description =
            webrtc::WebRTCSessionDescription::new(webrtc::WebRTCSDPType::Offer, offer.clone());
        signal_promise(
            &peer.webrtc,
            "set-remote-description",
            Some(&description),
            false,
        )?;
        let mut video_added = false;
        let mut audio_added = false;
        for (index, media) in offer.medias().enumerate() {
            let (codec, tee) = match media.media() {
                Some("video") if !video_added => ("H264", &self.inner.video),
                Some("audio") if has_audio && !audio_added => ("OPUS", &self.inner.audio),
                _ => continue,
            };
            if media.port() == 0 {
                continue;
            }
            let mut caps = None;
            for candidate in media
                .formats()
                .filter_map(|f| f.parse::<i32>().ok())
                .filter_map(|pt| media.caps_from_media(pt))
            {
                let Some(format) = candidate.structure(0) else {
                    continue;
                };
                if !browser_rtp_compatible(format, codec) {
                    continue;
                }
                let preferred = codec != "H264" || browser_constrained_level(format).is_some();
                if caps.is_none() || preferred {
                    caps = Some(candidate);
                }
                if preferred {
                    break;
                }
            }
            if let Some(mut caps) = caps {
                caps.make_mut()
                    .structure_mut(0)
                    .unwrap()
                    .set_name("application/x-rtp");
                let passthrough = codec == "H264"
                    && raw_caps
                        .as_ref()
                        .and_then(|caps| caps.structure(0))
                        .zip(caps.structure(0))
                        .is_some_and(|(camera, browser)| compatible_camera_h264(camera, browser));
                if codec == "H264" && !passthrough {
                    peer.enable_video_transcoding();
                }
                let tee = if passthrough {
                    &self.inner.raw_video
                } else {
                    tee
                };
                peer.attach(tee, codec, index as u32, &caps, passthrough)?;
                if codec == "H264" {
                    video_added = true;
                } else {
                    audio_added = true;
                }
            }
        }
        if !video_added {
            return Err(error(
                "The browser did not offer H.264 with packetization mode 1.",
            ));
        }
        if has_audio && !audio_added {
            return Err(error("The browser did not offer Opus audio."));
        }
        let (gathered_tx, gathered_rx) = mpsc::sync_channel(1);
        let notify = peer
            .webrtc
            .connect_notify(Some("ice-gathering-state"), move |webrtc, _| {
                if webrtc.property::<webrtc::WebRTCICEGatheringState>("ice-gathering-state")
                    == webrtc::WebRTCICEGatheringState::Complete
                {
                    let _ = gathered_tx.try_send(());
                }
            });
        let answer = signal_promise(&peer.webrtc, "create-answer", None, true)?
            .ok_or_else(|| error("WebRTC did not produce an answer."))?;
        signal_promise(&peer.webrtc, "set-local-description", Some(&answer), false)?;
        let gathered = gathered_rx.recv_timeout(TIMEOUT);
        peer.webrtc.disconnect(notify);
        gathered.map_err(|_| error("Timed out gathering WebRTC network candidates."))?;
        let local = peer
            .webrtc
            .property::<Option<webrtc::WebRTCSessionDescription>>("local-description")
            .ok_or_else(|| error("WebRTC did not produce a local description."))?;
        let text = local
            .sdp()
            .as_text()
            .map_err(|_| error("Could not serialize the WebRTC answer."))?;
        Ok((peer, text))
    }
}

fn signal_promise(
    element: &gst::Element,
    signal: &str,
    description: Option<&webrtc::WebRTCSessionDescription>,
    answer: bool,
) -> Result<Option<webrtc::WebRTCSessionDescription>, Error> {
    let (tx, rx) = mpsc::sync_channel(1);
    let promise = gst::Promise::with_change_func(move |reply| {
        let result = reply
            .map_err(|_| error("WebRTC negotiation failed."))
            .and_then(|reply| {
                if let Some(reply) = reply {
                    if reply.has_field("error") {
                        return Err(error(
                            "WebRTC negotiation failed; check the browser offer and media codecs.",
                        ));
                    }
                    if answer {
                        return reply
                            .get::<webrtc::WebRTCSessionDescription>("answer")
                            .map(Some)
                            .map_err(|_| error("WebRTC did not produce an answer."));
                    }
                }
                if answer {
                    Err(error("WebRTC did not produce an answer."))
                } else {
                    Ok(None)
                }
            });
        let _ = tx.send(result);
    });
    if let Some(description) = description {
        element.emit_by_name::<()>(signal, &[description, &promise]);
    } else {
        element.emit_by_name::<()>(signal, &[&None::<gst::Structure>, &promise]);
    }
    match rx.recv_timeout(TIMEOUT) {
        Ok(result) => result,
        Err(_) => {
            promise.interrupt();
            Err(error("Timed out negotiating WebRTC."))
        }
    }
}

// The viewer branch's side of a shared tee. A tee stops feeding every branch
// when one returns a fatal flow, and refuses a new camera format when any
// branch refuses it, so either would let one viewer stop the shared ingest.
// This pad accepts whatever the camera sends, records a failure for this
// viewer alone, and reports the data to the tee as handled.
//
// A viewer that gets the camera's H.264 passed through has the browser's
// negotiated `passthrough` caps. When the camera changes its video format,
// the new format must still fit them, or only this viewer fails.
fn viewer_input(
    target: &gst::Pad,
    failure: Failure,
    passthrough: Option<gst::Structure>,
) -> Result<gst::GhostPad, Error> {
    let chain_failure = Arc::clone(&failure);
    let list_failure = Arc::clone(&failure);
    Ok(gst::GhostPad::builder_with_target(target)
        .map_err(|_| error("Could not configure the WebRTC media branch input."))?
        .name("sink")
        .chain_function(move |pad, parent, buffer| {
            isolate(&chain_failure, || {
                gst::ProxyPad::chain_default(pad, parent, buffer)
            })
        })
        .chain_list_function(move |pad, parent, list| {
            isolate(&list_failure, || {
                gst::ProxyPad::chain_list_default(pad, parent, list)
            })
        })
        .event_function(move |pad, parent, event| {
            if let gst::EventView::Caps(caps) = event.view()
                && let Some(browser) = &passthrough
                && !caps
                    .caps()
                    .structure(0)
                    .is_some_and(|camera| compatible_camera_h264(camera, browser))
            {
                record(
                    &failure,
                    error("The camera changed to a video format this viewer cannot receive."),
                );
                return true;
            }
            let sticky = event.is_sticky();
            if gst::Pad::event_default(pad, parent, event) {
                true
            } else if sticky {
                record(
                    &failure,
                    error("The viewer could not accept the camera media format."),
                );
                true
            } else {
                false
            }
        })
        // Caps the viewer cannot handle fail the viewer above, not the camera.
        .query_function(|pad, parent, query| match query.view_mut() {
            gst::QueryViewMut::AcceptCaps(query) => {
                query.set_result(true);
                true
            }
            gst::QueryViewMut::Caps(query) => {
                let caps = query.filter_owned().unwrap_or_else(gst::Caps::new_any);
                query.set_result(&caps);
                true
            }
            _ => gst::Pad::query_default(pad, parent, query),
        })
        .build())
}

fn isolate(
    failure: &Mutex<Option<Error>>,
    push: impl FnOnce() -> Result<gst::FlowSuccess, gst::FlowError>,
) -> Result<gst::FlowSuccess, gst::FlowError> {
    if failure.lock().unwrap().is_some() {
        return Ok(gst::FlowSuccess::Ok);
    }
    match push() {
        Ok(success) => Ok(success),
        // The branch is being torn down; nothing failed.
        Err(gst::FlowError::Flushing) => Ok(gst::FlowSuccess::Ok),
        Err(flow) => {
            record(failure, error(format!("Viewer media stopped ({flow:?}).")));
            Ok(gst::FlowSuccess::Ok)
        }
    }
}

struct Branch {
    tee: gst::Element,
    tee_pad: gst::Pad,
    sink_pad: gst::Pad,
    bin: gst::Bin,
}
/// A single browser connection. Drop it to detach without stopping other viewers.
pub struct Peer {
    inner: Arc<Inner>,
    webrtc: gst::Element,
    uses_transcode: bool,
    branches: Mutex<Vec<Branch>>,
    failure: Failure,
    /// Video frames dropped after the connection was up, while this viewer
    /// waited for a keyframe.
    #[cfg_attr(not(test), allow(dead_code))]
    keyframe_wait: Arc<AtomicUsize>,
}
impl Peer {
    fn new(inner: Arc<Inner>) -> Result<Self, Error> {
        let webrtc = match gst::ElementFactory::make("webrtcbin").build() {
            Ok(element) => element,
            Err(_) => {
                *inner.peers.lock().unwrap() -= 1;
                return Err(error(
                    "Could not create WebRTC; install GStreamer WebRTC and ICE plugins.",
                ));
            }
        };
        webrtc.set_property_from_str("bundle-policy", "max-bundle");
        let peer = Self {
            inner,
            webrtc,
            uses_transcode: false,
            branches: Mutex::new(Vec::new()),
            failure: Arc::new(Mutex::new(None)),
            keyframe_wait: Arc::default(),
        };
        // Register before the element can post errors to the shared bus.
        peer.own(&peer.webrtc);
        peer.inner
            .pipeline
            .add(&peer.webrtc)
            .map_err(|_| error("Could not add the WebRTC connection."))?;
        peer.webrtc
            .sync_state_with_parent()
            .map_err(|_| error("Could not start the WebRTC connection. Check ICE plugins."))?;
        Ok(peer)
    }
    fn own(&self, element: &impl IsA<gst::Element>) {
        self.inner
            .viewers
            .lock()
            .unwrap()
            .push((element.clone().upcast(), Arc::clone(&self.failure)));
    }
    fn enable_video_transcoding(&mut self) {
        let guard = self.inner.video_valve.lock().unwrap();
        if let Some(valve) = guard.as_ref() {
            let mut count = self.inner.transcode_peers.lock().unwrap();
            if *count == 0 {
                open_transcoder(valve);
            }
            *count += 1;
            self.uses_transcode = true;
        }
    }
    fn attach(
        &self,
        tee: &gst::Element,
        codec: &str,
        index: u32,
        caps: &gst::Caps,
        passthrough: bool,
    ) -> Result<(), Error> {
        let pt = caps
            .structure(0)
            .and_then(|s| s.get::<i32>("payload").ok())
            .ok_or_else(|| error("Browser SDP is missing a payload type."))?;
        let pay = if codec == "H264" {
            "rtph264pay config-interval=-1 aggregate-mode=zero-latency"
        } else {
            "rtpopuspay"
        };
        // GStreamer 1.24 creates the transceiver on sink-pad request, while
        // newer versions may already have created it from the remote offer.
        if let Some(transceiver) = self
            .webrtc
            .emit_by_name::<Option<webrtc::WebRTCRTPTransceiver>>(
                "get-transceiver",
                &[&(index as i32)],
            )
        {
            transceiver.set_property("direction", webrtc::WebRTCRTPTransceiverDirection::Sendonly);
        }
        let bin = gst::parse::bin_from_description(&format!("queue name=branch_input max-size-buffers=30 max-size-bytes=0 max-size-time=0 leaky=downstream ! {pay} pt={pt} ! capsfilter name=filter"), false)
            .map_err(|_| error("Could not construct a WebRTC media branch. Check GStreamer RTP plugins."))?;
        let pad = |element: &str, pad: &str| {
            bin.by_name(element)
                .and_then(|element| element.static_pad(pad))
                .ok_or_else(|| error("The WebRTC media branch is missing a pad."))
        };
        let output = gst::GhostPad::builder_with_target(&pad("filter", "src")?)
            .map_err(|_| error("Could not configure the WebRTC media branch."))?
            .name("src")
            .build();
        let browser = caps
            .structure(0)
            .filter(|_| passthrough)
            .map(|s| s.to_owned());
        let input = viewer_input(
            &pad("branch_input", "sink")?,
            Arc::clone(&self.failure),
            browser,
        )?;
        bin.add_pad(&output)
            .and_then(|_| bin.add_pad(&input))
            .map_err(|_| error("Could not configure the WebRTC media branch."))?;
        let filter_caps = outbound_caps(caps, codec);
        bin.by_name("filter")
            .ok_or_else(|| error("Could not configure RTP caps."))?
            .set_property("caps", &filter_caps);
        self.own(&bin);
        self.inner
            .pipeline
            .add(&bin)
            .map_err(|_| error("Could not add a WebRTC media branch."))?;
        let tee_pad = match tee.request_pad_simple("src_%u") {
            Some(p) => p,
            None => {
                let _ = self.inner.pipeline.remove(&bin);
                return Err(error("Could not attach a camera track."));
            }
        };
        let sink_pad = match self.webrtc.request_pad_simple(&format!("sink_{index}")) {
            Some(p) => p,
            None => {
                tee.release_request_pad(&tee_pad);
                let _ = self.inner.pipeline.remove(&bin);
                return Err(error("Could not attach a WebRTC track."));
            }
        };
        let transceiver = sink_pad.property::<webrtc::WebRTCRTPTransceiver>("transceiver");
        transceiver.set_property("direction", webrtc::WebRTCRTPTransceiverDirection::Sendonly);
        self.branches.lock().unwrap().push(Branch {
            tee: tee.clone(),
            tee_pad: tee_pad.clone(),
            sink_pad: sink_pad.clone(),
            bin: bin.clone(),
        });
        bin.static_pad("src")
            .ok_or_else(|| error("Missing RTP source pad."))?
            .link(&sink_pad)
            .map_err(|reason| {
                error(format!("Could not link the WebRTC {codec} track: {reason}"))
            })?;
        let branch_sink = bin
            .static_pad("sink")
            .ok_or_else(|| error("Missing RTP sink pad."))?;
        if codec == "H264" {
            self.start_at_keyframe(&pad("branch_input", "src")?, &branch_sink);
        }
        tee_pad.link(&branch_sink).map_err(|reason| {
            error(format!("Could not link the {codec} camera track: {reason}"))
        })?;
        bin.sync_state_with_parent()
            .map_err(|_| error("Could not start the WebRTC media branch."))?;
        Ok(())
    }
    /// Starts this viewer's video at a keyframe. WebRTC discards media until
    /// the browser connection is up, so frames are dropped until then too,
    /// and the first frame the browser gets is a keyframe. Once connected,
    /// the viewer asks upstream for a keyframe. Should WebRTC never report
    /// the connection, video starts after [`CONNECTED_FALLBACK`] anyway. ICE
    /// being connected is not enough: media is still discarded until the
    /// DTLS handshake that follows it is done.
    fn start_at_keyframe(&self, output: &gst::Pad, input: &gst::Pad) {
        let connected = Arc::new(AtomicBool::new(false));
        let ready = Arc::clone(&connected);
        let attached = Instant::now();
        drop_until_ready_keyframe(
            output,
            move || video_ready(ready.load(Ordering::Acquire), attached.elapsed()),
            Arc::clone(&self.keyframe_wait),
        );
        let input = input.downgrade();
        let on_change = move |webrtc: &gst::Element| {
            if webrtc.property::<webrtc::WebRTCPeerConnectionState>("connection-state")
                == webrtc::WebRTCPeerConnectionState::Connected
                && !connected.swap(true, Ordering::AcqRel)
                && let Some(input) = input.upgrade()
            {
                input.push_event(force_key_unit());
            }
        };
        on_change(&self.webrtc);
        self.webrtc
            .connect_notify(Some("connection-state"), move |webrtc, _| on_change(webrtc));
    }
    /// True after WebRTC reports failure or closure, or after this viewer's own
    /// media elements failed. Disconnected may be transient.
    pub fn is_closed(&self) -> bool {
        self.failure.lock().unwrap().is_some()
            || matches!(
                self.webrtc
                    .property::<webrtc::WebRTCPeerConnectionState>("connection-state"),
                webrtc::WebRTCPeerConnectionState::Failed
                    | webrtc::WebRTCPeerConnectionState::Closed
            )
    }
}
impl Drop for Peer {
    fn drop(&mut self) {
        for branch in self.branches.lock().unwrap().drain(..) {
            // Quiesce the tee before unlinking: a flushing flow return from a
            // removed branch must not propagate into the shared ingest.
            let (idle_tx, idle_rx) = mpsc::sync_channel(1);
            let probe = branch
                .tee_pad
                .add_probe(gst::PadProbeType::IDLE, move |_, _| {
                    let _ = idle_tx.try_send(());
                    gst::PadProbeReturn::Ok
                });
            let _ = idle_rx.recv_timeout(TIMEOUT);
            if let Some(sink) = branch.bin.static_pad("sink") {
                let _ = branch.tee_pad.unlink(&sink);
            }
            if let Some(probe) = probe {
                branch.tee_pad.remove_probe(probe);
            }
            if let Some(sink) = branch.bin.static_pad("sink") {
                let _ = sink.send_event(gst::event::FlushStart::new());
            }
            if let Some(src) = branch.bin.static_pad("src") {
                let _ = src.unlink(&branch.sink_pad);
            }
            branch.tee.release_request_pad(&branch.tee_pad);
            self.webrtc.release_request_pad(&branch.sink_pad);
            let _ = branch.bin.set_state(gst::State::Null);
            let _ = self.inner.pipeline.remove(&branch.bin);
        }
        if self.uses_transcode {
            let valve = self.inner.video_valve.lock().unwrap();
            let mut count = self.inner.transcode_peers.lock().unwrap();
            *count -= 1;
            if *count == 0
                && let Some(valve) = valve.as_ref()
            {
                valve.set_property("drop", true);
            }
        }
        let _ = self.webrtc.set_state(gst::State::Null);
        let _ = self.inner.pipeline.remove(&self.webrtc);
        // Only now that its elements left the pipeline can they no longer
        // post errors that would otherwise be blamed on the shared stream.
        self.inner
            .viewers
            .lock()
            .unwrap()
            .retain(|(_, failure)| !Arc::ptr_eq(failure, &self.failure));
        *self.inner.peers.lock().unwrap() -= 1;
    }
}

#[cfg(test)]
#[path = "../../../test-support/rtsp_camera.rs"]
mod rtsp_camera;

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_CAMERA: &str = "videotestsrc is-live=true ! videoconvert ! capsfilter name=format caps=video/x-raw,width=320,height=240,framerate=15/1 ! x264enc tune=zerolatency speed-preset=ultrafast key-int-max=15 ! video/x-h264,profile=constrained-baseline ! h264parse";

    /// A shared stream fed by the test camera, monitored like a real ingest.
    fn test_stream() -> (Stream, gst::Element) {
        test_stream_from(TEST_CAMERA)
    }

    /// A shared stream fed by `camera`, monitored like a real ingest.
    fn test_stream_from(camera: &str) -> (Stream, gst::Element) {
        test_stream_with(camera, 4)
    }

    /// A shared stream fed by `camera` that allows `max_peers` viewers.
    fn test_stream_with(camera: &str, max_peers: usize) -> (Stream, gst::Element) {
        gst::init().unwrap();
        let pipeline = gst::parse::launch(&format!("{camera} ! tee name=raw_video allow-not-linked=true tee name=video allow-not-linked=true tee name=audio allow-not-linked=true"))
            .unwrap().downcast::<gst::Pipeline>().unwrap();
        let raw_video = pipeline.by_name("raw_video").unwrap();
        let video = pipeline.by_name("video").unwrap();
        let audio = pipeline.by_name("audio").unwrap();
        let transcode = media_decoder_bin(
            "queue",
            &format!(
                "valve name=web_valve drop=true drop-mode=forward-sticky-events ! {VIDEO_TRANSCODE}"
            ),
        )
        .unwrap();
        let valve = transcode.by_name("web_valve").unwrap();
        pipeline.add(&transcode).unwrap();
        raw_video.link(&transcode).unwrap();
        transcode.link(&video).unwrap();
        let failure = Failure::default();
        let viewers = ViewerElements::default();
        monitor(&pipeline, Arc::clone(&failure), Arc::clone(&viewers)).unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        let stream = Stream {
            inner: Arc::new(Inner {
                pipeline,
                video,
                raw_video,
                video_valve: Arc::new(Mutex::new(Some(valve.clone()))),
                transcode_peers: Mutex::new(0),
                audio,
                tracks: Arc::new((
                    Mutex::new(Tracks {
                        video: true,
                        ready: true,
                        ..Default::default()
                    }),
                    Condvar::new(),
                )),
                peers: Mutex::new(0),
                failure,
                viewers,
                max_peers,
            }),
        };
        (stream, valve)
    }

    /// Whether the first picture slice in an H.264 RTP packet belongs to a
    /// keyframe, or `None` when it holds no slice start, such as one with only
    /// parameter sets. The receiver's own depayloader cannot tell: it marks a
    /// picture as a keyframe when parameter sets come before it.
    fn first_h264_slice(packet: &[u8]) -> Option<bool> {
        let csrc = usize::from(*packet.first()? & 0x0f) * 4;
        let mut offset = 12 + csrc;
        if packet[0] & 0x10 != 0 {
            let words = u16::from_be_bytes([*packet.get(offset + 2)?, *packet.get(offset + 3)?]);
            offset += 4 + usize::from(words) * 4;
        }
        let payload = packet.get(offset..)?;
        let slice = |nal: u8| match nal & 0x1f {
            1 => Some(false),
            5 => Some(true),
            _ => None,
        };
        match *payload.first()? & 0x1f {
            // STAP-A: 16-bit sizes, each followed by a NAL unit.
            24 => {
                let mut rest = &payload[1..];
                while rest.len() > 2 {
                    let size = usize::from(u16::from_be_bytes([rest[0], rest[1]]));
                    if let Some(found) = slice(*rest.get(2)?) {
                        return Some(found);
                    }
                    rest = rest.get(2 + size..)?;
                }
                None
            }
            // FU-A: only the first fragment starts a slice.
            28 if payload.get(1)? & 0x80 != 0 => slice(*payload.get(1)?),
            28 => None,
            nal => slice(nal),
        }
    }

    /// A WebRTC receiver that signals every decoded frame.
    struct Receiver {
        pipeline: gst::Pipeline,
        webrtc: gst::Element,
        frames: mpsc::Receiver<()>,
        /// Whether the first H.264 frame received was a keyframe.
        first_keyframe: mpsc::Receiver<bool>,
    }
    impl Receiver {
        fn new(profile_level_id: &str) -> Self {
            let pipeline = gst::parse::launch("webrtcbin name=receiver bundle-policy=max-bundle rtph264depay name=depay ! decodebin ! videoconvert ! fakesink name=output sync=false")
                .unwrap().downcast::<gst::Pipeline>().unwrap();
            let webrtc = pipeline.by_name("receiver").unwrap();
            let depay = pipeline.by_name("depay").unwrap();
            let (first_tx, first_keyframe) = mpsc::sync_channel(1);
            depay.static_pad("sink").unwrap().add_probe(
                gst::PadProbeType::BUFFER,
                move |_, info| {
                    let slice = info
                        .buffer()
                        .and_then(|packet| packet.map_readable().ok())
                        .and_then(|packet| first_h264_slice(&packet));
                    match slice {
                        Some(keyframe) => {
                            let _ = first_tx.try_send(keyframe);
                            gst::PadProbeReturn::Remove
                        }
                        None => gst::PadProbeReturn::Ok,
                    }
                },
            );
            webrtc.connect_pad_added(move |_, pad| {
                let sink = depay.static_pad("sink").unwrap();
                if !sink.is_linked() {
                    let _ = pad.link(&sink);
                }
            });
            let (frame_tx, frames) = mpsc::sync_channel(1);
            pipeline
                .by_name("output")
                .unwrap()
                .static_pad("sink")
                .unwrap()
                .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                    let _ = frame_tx.try_send(());
                    gst::PadProbeReturn::Ok
                });
            let wanted = gst::Caps::builder("application/x-rtp")
                .field("media", "video")
                .field("encoding-name", "H264")
                .field("clock-rate", 90_000i32)
                .field("payload", 102i32)
                .field("packetization-mode", "1")
                .field("profile-level-id", profile_level_id)
                .build();
            webrtc.emit_by_name::<webrtc::WebRTCRTPTransceiver>(
                "add-transceiver",
                &[&webrtc::WebRTCRTPTransceiverDirection::Recvonly, &wanted],
            );
            pipeline.set_state(gst::State::Playing).unwrap();
            Self {
                pipeline,
                webrtc,
                frames,
                first_keyframe,
            }
        }

        fn offer(&self) -> String {
            let (offer_tx, offer_rx) = mpsc::sync_channel(1);
            let promise = gst::Promise::with_change_func(move |reply| {
                let offer = reply
                    .ok()
                    .flatten()
                    .and_then(|reply| reply.get::<webrtc::WebRTCSessionDescription>("offer").ok());
                let _ = offer_tx.send(offer);
            });
            self.webrtc
                .emit_by_name::<()>("create-offer", &[&None::<gst::Structure>, &promise]);
            let offer = offer_rx.recv_timeout(TIMEOUT).unwrap().unwrap();
            let (gather_tx, gather_rx) = mpsc::sync_channel(1);
            let notify = self
                .webrtc
                .connect_notify(Some("ice-gathering-state"), move |peer, _| {
                    if peer.property::<webrtc::WebRTCICEGatheringState>("ice-gathering-state")
                        == webrtc::WebRTCICEGatheringState::Complete
                    {
                        let _ = gather_tx.try_send(());
                    }
                });
            signal_promise(&self.webrtc, "set-local-description", Some(&offer), false).unwrap();
            gather_rx.recv_timeout(TIMEOUT).unwrap();
            self.webrtc.disconnect(notify);
            self.webrtc
                .property::<Option<webrtc::WebRTCSessionDescription>>("local-description")
                .unwrap()
                .sdp()
                .as_text()
                .unwrap()
        }

        fn connect(&self, stream: &Stream) -> Peer {
            self.connect_with(stream, &self.offer())
        }

        /// Connects with an offer this receiver already made; it can only
        /// make one.
        fn connect_with(&self, stream: &Stream, offer: &str) -> Peer {
            let (peer, answer) = stream.add_peer(offer).unwrap();
            let answer = webrtc::WebRTCSessionDescription::new(
                webrtc::WebRTCSDPType::Answer,
                sdp::SDPMessage::parse_buffer(answer.as_bytes()).unwrap(),
            );
            signal_promise(&self.webrtc, "set-remote-description", Some(&answer), false).unwrap();
            peer
        }

        /// Wait for a frame decoded after this call.
        fn expect_new_frame(&self, within: Duration, context: &str) {
            while self.frames.try_recv().is_ok() {}
            self.frames
                .recv_timeout(within)
                .unwrap_or_else(|_| panic!("{context}"));
        }
    }
    impl Drop for Receiver {
        fn drop(&mut self) {
            let _ = self.pipeline.set_state(gst::State::Null);
        }
    }

    /// Waits until the caps on `pad` match.
    fn wait_for_caps(pad: &gst::Pad, matches: impl Fn(&gst::StructureRef) -> bool) {
        let deadline = Instant::now() + TIMEOUT;
        while !pad
            .current_caps()
            .and_then(|caps| caps.structure(0).map(&matches))
            .unwrap_or(false)
        {
            assert!(
                Instant::now() < deadline,
                "{} never got the expected caps: {:?}",
                pad.name(),
                pad.current_caps()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn wait_until_closed(peer: &Peer, context: &str) {
        let deadline = Instant::now() + TIMEOUT;
        while !peer.is_closed() {
            assert!(Instant::now() < deadline, "{context}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn tracks_settle_without_every_listed_track() {
        let now = Instant::now();
        let waiting = Tracks::default();
        assert!(!waiting.settled(now + TIMEOUT), "no track has started yet");
        let started = Tracks {
            video: true,
            first_track: Some(now),
            ..Default::default()
        };
        assert!(!started.settled(now));
        assert!(started.settled(now + TRACK_SETTLE));
        let all_added = Tracks {
            ready: true,
            ..started
        };
        assert!(all_added.settled(now));
    }

    #[test]
    fn viewer_plays_when_a_listed_track_never_arrives() {
        let (stream, _) = test_stream();
        // Video started, but rtspsrc never reports that all tracks were added
        // because the camera's listed audio track never sends.
        let started = Instant::now();
        {
            let mut tracks = stream.inner.tracks.0.lock().unwrap();
            tracks.ready = false;
            tracks.first_track = Some(started);
        }
        let receiver = Receiver::new("42e01f");
        let _peer = receiver.connect(&stream);
        assert!(
            started.elapsed() >= TRACK_SETTLE,
            "the viewer did not give the other tracks time to arrive"
        );
        receiver.expect_new_frame(
            Duration::from_secs(15),
            "viewer of a camera with a silent audio track decoded no frames",
        );
    }

    #[test]
    fn shared_h264_passthrough_and_transcoding_are_independent() {
        let (stream, valve) = test_stream();
        let receiver = Receiver::new("42e01f");
        let offer = receiver.offer();
        let (direct, answer) = stream.add_peer(&offer).unwrap();
        let answer = webrtc::WebRTCSessionDescription::new(
            webrtc::WebRTCSDPType::Answer,
            sdp::SDPMessage::parse_buffer(answer.as_bytes()).unwrap(),
        );
        signal_promise(
            &receiver.webrtc,
            "set-remote-description",
            Some(&answer),
            false,
        )
        .unwrap();
        assert!(!direct.uses_transcode);
        assert!(valve.property::<bool>("drop"));
        receiver.expect_new_frame(
            Duration::from_secs(15),
            "passthrough receiver decoded no frames",
        );
        let fallback_offer = offer.replace("profile-level-id=42e01f", "profile-level-id=42001f");
        let (fallback, _) = stream.add_peer(&fallback_offer).unwrap();
        assert!(fallback.uses_transcode);
        assert!(!valve.property::<bool>("drop"));
        drop(fallback);
        assert!(valve.property::<bool>("drop"));
        receiver.expect_new_frame(
            Duration::from_secs(5),
            "passthrough stopped when another viewer left",
        );
        drop(direct);
    }

    #[test]
    fn keyframe_gate_starts_at_the_first_keyframe() {
        gst::init().unwrap();
        let frame = |pts: u64, keyframe: bool| {
            let mut buffer = gst::Buffer::new();
            let data = buffer.get_mut().unwrap();
            data.set_pts(gst::ClockTime::from_mseconds(pts));
            if !keyframe {
                data.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
            buffer
        };
        let received = Arc::new(Mutex::new(Vec::new()));
        let (buffers, lists) = (Arc::clone(&received), Arc::clone(&received));
        let output = gst::Pad::builder(gst::PadDirection::Sink)
            .chain_function(move |_, _, buffer| {
                buffers
                    .lock()
                    .unwrap()
                    .push(buffer.pts().unwrap().mseconds());
                Ok(gst::FlowSuccess::Ok)
            })
            .chain_list_function(move |_, _, list| {
                let mut received = lists.lock().unwrap();
                received.extend(list.iter().map(|b| b.pts().unwrap().mseconds()));
                Ok(gst::FlowSuccess::Ok)
            })
            .build();
        let input = gst::Pad::builder(gst::PadDirection::Src).build();
        input.link(&output).unwrap();
        output.set_active(true).unwrap();
        input.set_active(true).unwrap();
        input.push_event(gst::event::StreamStart::new("keyframes"));
        input.push_event(gst::event::Segment::new(&gst::FormattedSegment::<
            gst::ClockTime,
        >::new()));

        drop_until_keyframe(&input);
        for (pts, keyframe) in [(0, false), (1, false), (2, true), (3, false)] {
            input.push(frame(pts, keyframe)).unwrap();
        }
        assert_eq!(*received.lock().unwrap(), [2, 3]);

        // A keyframe in the middle of a list drops only what precedes it.
        received.lock().unwrap().clear();
        drop_until_keyframe(&input);
        input
            .push_list(gst::BufferList::from_iter([frame(4, false)]))
            .unwrap();
        input
            .push_list(gst::BufferList::from_iter([
                frame(5, false),
                frame(6, true),
                frame(7, false),
            ]))
            .unwrap();
        input.push(frame(8, false)).unwrap();
        assert_eq!(*received.lock().unwrap(), [6, 7, 8]);

        // Until ready, keyframes are dropped too; once ready, only the
        // frames before the next keyframe count as skipped.
        received.lock().unwrap().clear();
        let ready = Arc::new(AtomicBool::new(false));
        let skipped = Arc::new(AtomicUsize::new(0));
        let is_ready = Arc::clone(&ready);
        drop_until_ready_keyframe(
            &input,
            move || is_ready.load(Ordering::Acquire),
            Arc::clone(&skipped),
        );
        input.push(frame(9, true)).unwrap();
        input.push(frame(10, false)).unwrap();
        ready.store(true, Ordering::Release);
        input.push(frame(11, false)).unwrap();
        input.push(frame(12, true)).unwrap();
        assert_eq!(*received.lock().unwrap(), [12]);
        assert_eq!(skipped.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn video_starts_without_a_connected_report_after_a_while() {
        assert!(!video_ready(false, Duration::ZERO));
        assert!(!video_ready(false, CONNECTED_FALLBACK / 2));
        assert!(video_ready(true, Duration::ZERO));
        assert!(video_ready(false, CONNECTED_FALLBACK));
    }

    #[test]
    fn new_viewers_start_at_a_keyframe() {
        // A camera with a keyframe every three seconds that ignores
        // keyframe requests, so viewers are certain to join mid-sequence.
        let (stream, _) = test_stream_from(&TEST_CAMERA.replace(
            "key-int-max=15 ! video/x-h264,profile=constrained-baseline ! h264parse",
            "key-int-max=45 ! video/x-h264,profile=constrained-baseline ! h264parse name=camera",
        ));
        let camera = stream
            .inner
            .pipeline
            .by_name("camera")
            .unwrap()
            .static_pad("src")
            .unwrap();
        let requested = Arc::new(AtomicBool::new(false));
        let request_seen = Arc::clone(&requested);
        camera.add_probe(gst::PadProbeType::EVENT_UPSTREAM, move |_, info| {
            let is_request = info.event().is_some_and(|event| {
                event
                    .structure()
                    .is_some_and(|s| s.name() == "GstForceKeyUnit")
            });
            if is_request {
                request_seen.store(true, Ordering::Release);
                gst::PadProbeReturn::Drop
            } else {
                gst::PadProbeReturn::Ok
            }
        });
        // Join just after a keyframe.
        let (keyframe_tx, keyframe) = mpsc::sync_channel(1);
        camera.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if info
                .buffer()
                .is_some_and(|b| !b.flags().contains(gst::BufferFlags::DELTA_UNIT))
            {
                let _ = keyframe_tx.try_send(());
                gst::PadProbeReturn::Remove
            } else {
                gst::PadProbeReturn::Ok
            }
        });
        keyframe.recv_timeout(TIMEOUT).unwrap();

        let direct = Receiver::new("42e01f");
        let direct_peer = direct.connect(&stream);
        let transcoded = Receiver::new("42001f");
        let transcoded_peer = transcoded.connect(&stream);
        assert!(!direct_peer.uses_transcode);
        assert!(transcoded_peer.uses_transcode);
        for (receiver, kind) in [(&direct, "passthrough"), (&transcoded, "transcoding")] {
            let keyframe = receiver
                .first_keyframe
                .recv_timeout(Duration::from_secs(15))
                .unwrap_or_else(|_| panic!("the {kind} viewer received no video"));
            assert!(keyframe, "the {kind} viewer started mid-sequence");
        }
        assert!(
            direct_peer.keyframe_wait.load(Ordering::Relaxed) > 0,
            "the passthrough viewer did not join mid-sequence, so the gate was not exercised"
        );
        assert!(
            requested.load(Ordering::Acquire),
            "the passthrough viewer did not ask the camera for a keyframe"
        );
    }

    #[test]
    fn one_viewer_failure_leaves_other_viewers_playing() {
        let (stream, _) = test_stream();
        let receivers: Vec<_> = (0..3).map(|_| Receiver::new("42e01f")).collect();
        let peers: Vec<_> = receivers.iter().map(|r| r.connect(&stream)).collect();
        for receiver in &receivers {
            receiver.expect_new_frame(Duration::from_secs(15), "a viewer decoded no frames");
        }

        // Make the second viewer's branch fail as a rejected format would: its
        // queue gets a fatal flow return, posts an error and refuses more data.
        let failing = &peers[1];
        let queue_output = failing.branches.lock().unwrap()[0]
            .bin
            .by_name("branch_input")
            .unwrap()
            .static_pad("src")
            .unwrap();
        queue_output.add_probe(gst::PadProbeType::BUFFER, |_, info| {
            info.data.take();
            info.flow_res = Err(gst::FlowError::NotNegotiated);
            gst::PadProbeReturn::Handled
        });
        wait_until_closed(failing, "the failing viewer was not closed");

        for index in [0, 2] {
            receivers[index].expect_new_frame(
                Duration::from_secs(5),
                "another viewer stopped playing after one viewer failed",
            );
            assert!(!peers[index].is_closed(), "another viewer was closed");
        }
        assert!(
            stream.check().is_ok(),
            "one viewer's failure failed the shared stream: {:?}",
            stream.check().err()
        );
    }

    #[test]
    fn viewer_element_errors_close_only_that_viewer() {
        let (stream, _) = test_stream();
        let receivers: Vec<_> = (0..2).map(|_| Receiver::new("42e01f")).collect();
        let peers: Vec<_> = receivers.iter().map(|r| r.connect(&stream)).collect();
        let post_error = |element: &gst::Element| {
            gst::element_error!(element, gst::StreamError::Failed, ("test failure"));
        };

        // An element nested inside the first viewer's webrtcbin, as when its
        // DTLS or ICE transport fails.
        let nested = peers[0]
            .webrtc
            .downcast_ref::<gst::Bin>()
            .unwrap()
            .iterate_recurse()
            .into_iter()
            .filter_map(Result::ok)
            .find(|element| element.parent().as_ref() != Some(peers[0].webrtc.upcast_ref()))
            .expect("webrtcbin has no nested elements");
        post_error(&nested);
        assert!(peers[0].is_closed());
        assert!(!peers[1].is_closed());
        assert!(stream.check().is_ok());

        // An element of the second viewer's own media branch.
        let payloader = peers[1].branches.lock().unwrap()[0]
            .bin
            .iterate_elements()
            .into_iter()
            .filter_map(Result::ok)
            .find(|element| element.factory().is_some_and(|f| f.name() == "rtph264pay"))
            .unwrap();
        post_error(&payloader);
        assert!(peers[1].is_closed());
        assert!(stream.check().is_ok());

        // Camera-side errors still fail the stream for everyone.
        let camera = stream
            .inner
            .pipeline
            .iterate_elements()
            .into_iter()
            .filter_map(Result::ok)
            .find(|element| {
                element
                    .factory()
                    .is_some_and(|f| f.name() == "videotestsrc")
            })
            .unwrap();
        post_error(&camera);
        assert!(stream.check().is_err());
    }

    /// Connects a passthrough and a transcoding viewer, switches the test
    /// camera to `format`, and checks that the transcoding viewer and the
    /// stream are unaffected. Returns the passthrough viewer and its receiver.
    fn change_camera_format(format: gst::Caps) -> (Stream, Receiver, Peer) {
        let (stream, _) = test_stream();
        let direct_receiver = Receiver::new("42e01f");
        let direct = direct_receiver.connect(&stream);
        let transcoded_receiver = Receiver::new("42001f");
        let transcoded = transcoded_receiver.connect(&stream);
        assert!(!direct.uses_transcode);
        assert!(transcoded.uses_transcode);
        direct_receiver.expect_new_frame(Duration::from_secs(15), "passthrough decoded no frames");
        transcoded_receiver
            .expect_new_frame(Duration::from_secs(15), "transcoding decoded no frames");

        stream
            .inner
            .pipeline
            .by_name("format")
            .unwrap()
            .set_property("caps", format.clone());
        let raw_input = stream.inner.raw_video.static_pad("sink").unwrap();
        let wanted = format.structure(0).unwrap().to_owned();
        wait_for_caps(&raw_input, |caps| {
            caps.get::<i32>("width") == wanted.get::<i32>("width")
                && caps.get::<i32>("height") == wanted.get::<i32>("height")
                && caps.get::<gst::Fraction>("framerate")
                    == wanted.get::<gst::Fraction>("framerate")
        });

        transcoded_receiver.expect_new_frame(
            Duration::from_secs(10),
            "the transcoding viewer stopped after the camera format changed",
        );
        assert!(!transcoded.is_closed(), "the transcoding viewer was closed");
        assert!(
            stream.check().is_ok(),
            "a passthrough viewer's format change failed the shared stream: {:?}",
            stream.check().err()
        );
        (stream, direct_receiver, direct)
    }

    #[test]
    fn compatible_camera_format_change_keeps_passthrough_viewers() {
        gst::init().unwrap();
        let (_stream, receiver, direct) = change_camera_format(
            gst::Caps::builder("video/x-raw")
                .field("width", 640i32)
                .field("height", 480i32)
                .field("framerate", gst::Fraction::new(15, 1))
                .build(),
        );
        receiver.expect_new_frame(
            Duration::from_secs(10),
            "the passthrough viewer stopped after a compatible format change",
        );
        let decoded = receiver
            .pipeline
            .by_name("output")
            .unwrap()
            .static_pad("sink")
            .unwrap();
        wait_for_caps(&decoded, |caps| caps.get::<i32>("width") == Ok(640));
        assert!(!direct.is_closed(), "the passthrough viewer was closed");
    }

    #[test]
    fn incompatible_camera_format_change_closes_only_passthrough_viewers() {
        gst::init().unwrap();
        // The browser was negotiated for at most 30 frames per second.
        let (_stream, _receiver, direct) = change_camera_format(
            gst::Caps::builder("video/x-raw")
                .field("width", 320i32)
                .field("height", 240i32)
                .field("framerate", gst::Fraction::new(60, 1))
                .build(),
        );
        wait_until_closed(&direct, "the passthrough viewer was not closed");
    }

    #[test]
    fn reopening_the_transcoder_after_a_long_close_does_not_flood_duplicates() {
        gst::init().unwrap();
        let pipeline = gst::parse::launch("videotestsrc is-live=true ! video/x-raw,width=320,height=240,framerate=25/1 ! x264enc tune=zerolatency speed-preset=ultrafast key-int-max=5 ! h264parse name=camera fakesink name=output sync=false")
            .unwrap().downcast::<gst::Pipeline>().unwrap();
        let transcode = media_decoder_bin(
            "queue",
            &format!(
                "valve name=web_valve drop=false drop-mode=forward-sticky-events ! {VIDEO_TRANSCODE}"
            ),
        )
        .unwrap();
        let valve = transcode.by_name("web_valve").unwrap();
        let rate = transcode
            .iterate_elements()
            .into_iter()
            .filter_map(Result::ok)
            .find(|element| element.factory().is_some_and(|f| f.name() == "videorate"))
            .unwrap();
        pipeline.add(&transcode).unwrap();
        let camera = pipeline.by_name("camera").unwrap();
        let output = pipeline.by_name("output").unwrap();
        gst::Element::link_many([&camera, transcode.upcast_ref(), &output]).unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        let bus = pipeline.bus().unwrap();
        let wait_for_frames = |minimum: u64| {
            let deadline = Instant::now() + TIMEOUT;
            while rate.property::<u64>("out") < minimum {
                if let Some(message) = bus.pop_filtered(&[gst::MessageType::Error]) {
                    panic!("transcoder failed: {message:?}");
                }
                assert!(Instant::now() < deadline, "transcoder produced no frames");
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        wait_for_frames(10);

        // Close for several times the duplication limit, as when the last
        // transcoding viewer leaves while a passthrough viewer stays.
        valve.set_property("drop", true);
        std::thread::sleep(Duration::from_secs(4));
        let duplicates = rate.property::<u64>("duplicate");
        let frames = rate.property::<u64>("out");
        valve.set_property("drop", false);
        wait_for_frames(frames + 25);

        let flooded = rate.property::<u64>("duplicate") - duplicates;
        pipeline.set_state(gst::State::Null).unwrap();
        // At 25 fps, one second of gap filling is 25 frames.
        assert!(
            flooded <= 30,
            "reopening the transcoder produced {flooded} duplicate frames"
        );
    }

    #[test]
    fn reopened_transcoder_starts_at_a_keyframe() {
        gst::init().unwrap();
        let pipeline = gst::parse::launch("videotestsrc is-live=true ! video/x-raw,width=320,height=240,framerate=25/1 ! x264enc tune=zerolatency speed-preset=ultrafast key-int-max=25 ! h264parse name=camera fakesink name=output sync=false")
            .unwrap().downcast::<gst::Pipeline>().unwrap();
        let transcode = media_decoder_bin(
            "queue",
            &format!(
                "valve name=web_valve drop=false drop-mode=forward-sticky-events ! {VIDEO_TRANSCODE}"
            ),
        )
        .unwrap();
        let valve = transcode.by_name("web_valve").unwrap();
        let decoder_input = valve.static_pad("src").unwrap().peer().unwrap();
        pipeline.add(&transcode).unwrap();
        let camera = pipeline.by_name("camera").unwrap();
        let output = pipeline.by_name("output").unwrap();
        gst::Element::link_many([&camera, transcode.upcast_ref(), &output]).unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        std::thread::sleep(Duration::from_millis(500));

        // Reopen mid-sequence, as when a transcoding viewer joins while
        // only passthrough viewers were watching.
        valve.set_property("drop", true);
        std::thread::sleep(Duration::from_millis(1300));
        let (first_tx, first) = mpsc::sync_channel(1);
        decoder_input.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if let Some(buffer) = info.buffer() {
                let _ = first_tx.try_send(!buffer.flags().contains(gst::BufferFlags::DELTA_UNIT));
            }
            gst::PadProbeReturn::Remove
        });
        open_transcoder(&valve);
        let keyframe = first
            .recv_timeout(TIMEOUT)
            .expect("the reopened transcoder received no video");
        pipeline.set_state(gst::State::Null).unwrap();
        assert!(keyframe, "the reopened transcoder started mid-sequence");
    }

    #[test]
    fn passthrough_requires_compatible_camera_and_browser_caps() {
        gst::init().unwrap();
        let camera = gst::Structure::builder("video/x-h264")
            .field("profile", "constrained-baseline")
            .field("level", "3.1")
            .field("width", 1280i32)
            .field("height", 720i32)
            .field("framerate", gst::Fraction::new(25, 1))
            .build();
        let browser = gst::Structure::builder("application/x-rtp")
            .field("profile", "constrained-baseline")
            .field("profile-level-id", "42e01f")
            .build();
        assert!(compatible_camera_h264(&camera, &browser));
        let mut unsupported = camera.clone();
        unsupported.set("width", 1920i32);
        assert!(!compatible_camera_h264(&unsupported, &browser));
        unsupported = camera.clone();
        unsupported.set("profile", "high");
        assert!(!compatible_camera_h264(&unsupported, &browser));
        unsupported = camera.clone();
        unsupported.set("level", "2.1");
        assert!(!compatible_camera_h264(&unsupported, &browser));
        let mut restricted = browser.clone();
        restricted.set("max-fs", "1000");
        assert!(!compatible_camera_h264(&camera, &restricted));
        let mut lower_level = browser.clone();
        lower_level.set("profile-level-id", "42e016");
        assert!(!compatible_camera_h264(&camera, &lower_level));
        lower_level.set("profile-level-id", "42e1ff");
        assert!(!compatible_camera_h264(&camera, &lower_level));
        lower_level.set("profile-level-id", "42f00b");
        unsupported = camera.clone();
        unsupported.set("level", "1.1");
        assert!(!compatible_camera_h264(&unsupported, &lower_level));
    }

    #[test]
    fn constrained_baseline_sender_accepts_equivalent_browser_profile() {
        gst::init().unwrap();
        let pipeline = gst::parse::launch(
            "videotestsrc num-buffers=8 ! videoconvert ! video/x-raw,width=1280,height=720,framerate=25/1 ! x264enc tune=zerolatency speed-preset=ultrafast ! video/x-h264,profile=constrained-baseline ! h264parse ! rtph264pay pt=102 ! capsfilter name=filter ! fakesink sync=false"
        ).unwrap().downcast::<gst::Pipeline>().unwrap();
        let offer = gst::Caps::builder("application/x-rtp")
            .field("media", "video")
            .field("encoding-name", "H264")
            .field("clock-rate", 90_000i32)
            .field("payload", 102i32)
            .field("packetization-mode", "1")
            .field("profile", "constrained-baseline")
            .field("profile-level-id", "42e01f")
            .build();
        pipeline
            .by_name("filter")
            .unwrap()
            .set_property("caps", outbound_caps(&offer, "H264"));
        pipeline.set_state(gst::State::Playing).unwrap();
        let message = pipeline
            .bus()
            .unwrap()
            .timed_pop_filtered(
                gst::ClockTime::from_seconds(10),
                &[gst::MessageType::Eos, gst::MessageType::Error],
            )
            .expect("RTP output did not finish");
        if let gst::MessageView::Error(error) = message.view() {
            panic!("RTP negotiation failed: {}", error.error());
        }
        pipeline.set_state(gst::State::Null).unwrap();
    }

    #[test]
    fn rtp_decoders_accept_audio_and_video_with_dynamic_decodebin() {
        gst::init().unwrap();
        for (source, depay, tail) in [
            (
                "audiotestsrc num-buffers=20 ! audioconvert ! mulawenc ! rtppcmupay name=rtp",
                "rtppcmudepay",
                AUDIO_TRANSCODE,
            ),
            (
                "videotestsrc num-buffers=20 ! videoconvert ! x264enc tune=zerolatency ! rtph264pay name=rtp",
                "rtph264depay",
                VIDEO_TRANSCODE,
            ),
        ] {
            let pipeline = gst::parse::launch(&format!("{source} fakesink name=output sync=false"))
                .unwrap()
                .downcast::<gst::Pipeline>()
                .unwrap();
            let decoder = media_decoder_bin(depay, tail).unwrap();
            pipeline.add(&decoder).unwrap();
            let input = pipeline.by_name("rtp").unwrap();
            let output = pipeline.by_name("output").unwrap();
            gst::Element::link_many([&input, decoder.upcast_ref(), &output]).unwrap();
            pipeline.set_state(gst::State::Playing).unwrap();
            let message = pipeline
                .bus()
                .unwrap()
                .timed_pop_filtered(
                    gst::ClockTime::from_seconds(15),
                    &[gst::MessageType::Error, gst::MessageType::Eos],
                )
                .expect("media pipeline did not finish");
            if let gst::MessageView::Error(error) = message.view() {
                panic!("media pipeline failed: {}", error.error());
            }
            pipeline.set_state(gst::State::Null).unwrap();
        }
    }

    #[test]
    fn h264_negotiation_skips_incompatible_packetization_mode() {
        gst::init().unwrap();
        let offer = b"v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\nm=video 9 UDP/TLS/RTP/SAVPF 104 102\r\na=rtpmap:104 H264/90000\r\na=fmtp:104 packetization-mode=0;profile-level-id=42001f\r\na=rtpmap:102 H264/90000\r\na=fmtp:102 packetization-mode=1;profile-level-id=42001f\r\n";
        let offer = sdp::SDPMessage::parse_buffer(offer).unwrap();
        let media = offer.media(0).unwrap();
        let selected = media
            .formats()
            .filter_map(|f| f.parse::<i32>().ok())
            .filter_map(|pt| media.caps_from_media(pt))
            .find(|caps| {
                caps.structure(0)
                    .is_some_and(|s| browser_rtp_compatible(s, "H264"))
            })
            .unwrap();
        assert_eq!(
            selected
                .structure(0)
                .unwrap()
                .get::<i32>("payload")
                .unwrap(),
            102
        );
    }

    #[test]
    fn opus_passthrough_requires_standard_rtp_parameters() {
        gst::init().unwrap();
        let standard = gst::Structure::builder("application/x-rtp")
            .field("clock-rate", 48_000i32)
            .field("encoding-params", "2")
            .build();
        assert!(browser_opus_rtp(&standard));
        let nonstandard = gst::Structure::builder("application/x-rtp")
            .field("clock-rate", 8_000i32)
            .field("encoding-params", "1")
            .build();
        assert!(!browser_opus_rtp(&nonstandard));
        let missing = gst::Structure::builder("application/x-rtp").build();
        assert!(!browser_opus_rtp(&missing));
    }

    #[test]
    fn media_limits_must_be_positive() {
        for (streams, peers) in [(0, 1), (1, 0)] {
            let Err(error) = MediaManager::new(streams, peers) else {
                panic!("accepted {streams} streams of {peers} viewers");
            };
            assert_eq!(error.to_string(), "Media limits must be greater than zero.");
        }
    }

    /// A request for a camera that refuses connections. Its ingest starts,
    /// and fails later on its own bus.
    fn unreachable_camera(path: &str) -> Request {
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = closed.local_addr().unwrap();
        drop(closed);
        Request {
            uri: format!("rtsp://{address}/{path}"),
            username: String::new(),
            password: String::new(),
        }
    }

    #[test]
    fn the_registry_shares_streams_and_limits_them() {
        let manager = MediaManager::new(1, 1).unwrap();
        let first = manager.open("camera-1", unreachable_camera("one")).unwrap();
        // The same key shares the running ingest, whatever the request.
        let again = manager
            .open("camera-1", unreachable_camera("other"))
            .unwrap();
        assert!(Arc::ptr_eq(&first.inner, &again.inner));
        let Err(error) = manager.open("camera-2", unreachable_camera("two")) else {
            panic!("opened more streams than the limit");
        };
        assert_eq!(
            error.to_string(),
            "The active camera stream limit has been reached."
        );
        // A clone still holds the stream.
        drop(first);
        assert!(manager.open("camera-2", unreachable_camera("two")).is_err());
        // Once nothing holds it, its place is free, and the key starts anew.
        let old = Arc::downgrade(&again.inner);
        drop(again);
        assert!(old.upgrade().is_none());
        let second = manager.open("camera-2", unreachable_camera("two")).unwrap();
        drop(second);
        let reopened = manager.open("camera-1", unreachable_camera("one")).unwrap();
        assert_eq!(Arc::strong_count(&reopened.inner), 1);
    }

    #[test]
    fn viewers_are_limited_and_failed_offers_free_their_place() {
        let (stream, _) = test_stream_with(TEST_CAMERA, 1);
        let first = Receiver::new("42e01f");
        let offer = first.offer();
        // An offer refused after its viewer was set up gives its place back.
        let Err(error) = stream.add_peer(&offer.replace("H264", "VP8")) else {
            panic!("accepted an offer without H.264");
        };
        assert_eq!(
            error.to_string(),
            "The browser did not offer H.264 with packetization mode 1."
        );
        let peer = first.connect_with(&stream, &offer);
        first.expect_new_frame(
            Duration::from_secs(15),
            "the first viewer decoded no frames",
        );

        let second = Receiver::new("42e01f");
        let offer = second.offer();
        let Err(error) = stream.add_peer(&offer) else {
            panic!("accepted more viewers than the limit");
        };
        assert_eq!(
            error.to_string(),
            "The camera viewer limit has been reached."
        );
        assert_eq!(*stream.inner.peers.lock().unwrap(), 1);

        // A viewer that leaves makes room for another.
        drop(peer);
        assert_eq!(*stream.inner.peers.lock().unwrap(), 0);
        let _peer = second.connect_with(&stream, &offer);
        second.expect_new_frame(
            Duration::from_secs(15),
            "the second viewer decoded no frames",
        );
    }

    /// Opens the ingest of an RTSP camera through rtspsrc.
    fn open_rtsp_camera(manager: &MediaManager, audio_sends: bool) -> Stream {
        manager
            .open(
                "camera",
                Request {
                    uri: rtsp_camera::serve(audio_sends),
                    username: String::new(),
                    password: String::new(),
                },
            )
            .unwrap()
    }

    #[test]
    fn rtsp_camera_sending_every_track_reports_them_all_added() {
        let manager = MediaManager::new(1, 1).unwrap();
        let stream = open_rtsp_camera(&manager, true);
        let deadline = Instant::now() + TIMEOUT;
        let (lock, _) = &*stream.inner.tracks;
        // Only rtspsrc's no-more-pads marks the tracks ready.
        while !lock.lock().unwrap().ready {
            stream.check().unwrap();
            assert!(Instant::now() < deadline, "rtspsrc never added every track");
            std::thread::sleep(Duration::from_millis(20));
        }
        let tracks = lock.lock().unwrap();
        assert!(tracks.video && tracks.audio && !tracks.unsupported_audio);
        assert!(tracks.failed.is_none());
    }

    #[test]
    fn rtsp_camera_with_a_silent_track_plays_after_the_settle_period() {
        let manager = MediaManager::new(1, 1).unwrap();
        let stream = open_rtsp_camera(&manager, false);
        let receiver = Receiver::new("42e01f");
        let _peer = receiver.connect(&stream);
        {
            let tracks = stream.inner.tracks.0.lock().unwrap();
            assert!(tracks.video && !tracks.audio);
            assert!(!tracks.ready, "rtspsrc added a track that never sent");
            assert!(
                tracks
                    .first_track
                    .is_some_and(|first| first.elapsed() >= TRACK_SETTLE),
                "the viewer did not give the silent track time to arrive"
            );
        }
        receiver.expect_new_frame(
            Duration::from_secs(15),
            "viewer of an RTSP camera with a silent track decoded no frames",
        );
    }
}
