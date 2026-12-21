//! Encoded camera frames for native apps: a stream session that plays an RTSP
//! camera and hands its H.264 or H.265 pictures, codec parameters and status
//! changes to C callbacks. Nothing is decoded; the app feeds a platform
//! decoder, or a recorder, with what it receives.
//!
//! # Threading
//!
//! Each session runs on a thread of its own, which the library starts and owns,
//! together with the async runtime the RTSP client needs. The app provides no
//! runtime and no event loop.
//!
//! * Every callback runs on that thread, one at a time and in order, never
//!   concurrently with another callback of the same session. Sessions are
//!   independent of each other and of the thread that calls into the library.
//! * Callbacks must return promptly: while one runs, the session reads nothing
//!   and `viewer_stream_stop` waits for it. A callback must therefore never
//!   wait for the thread that calls `viewer_stream_stop`. Hand frames to a queue or a
//!   decoder rather than doing slow work inside.
//! * `viewer_stream_stop` is synchronous. When it returns, the session thread
//!   has ended and **no callback of that session runs again**. The last
//!   callback, delivered before `viewer_stream_stop` returns, is a status
//!   event with the `Stopped` state.
//! * A callback must not call `viewer_stream_stop` (it is refused with
//!   `VIEWER_STATUS_INVALID_ARGUMENT`) or `viewer_stream_free` for its own
//!   session, which would wait for itself. Ask the app's own thread to do it.
//!
//! # Memory
//!
//! Every pointer a callback receives, and the bytes it points to, is valid only
//! until the callback returns. Copy what must be kept.

use std::ffi::{CStr, CString, c_char, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle, ThreadId};
use std::time::{Duration, Instant};

use recording::mkv::{VideoCodec, VideoConfig};
use stream::{AccessUnit, Credentials, Options, Parameters, VideoStream};
use tokio::sync::Notify;
use viewer_core::reconnect::Backoff;

use crate::recorder::{Control, Texts};
use crate::{Failure, ViewerStatus, guard};

/// How long `viewer_stream_stop` lets the camera be told the session is over,
/// before it gives up and closes the connection.
const TEARDOWN: Duration = Duration::from_millis(500);

/// The video codec of a stream.
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewerCodec {
    /// H.264 (AVC).
    H264 = 1,
    /// H.265 (HEVC).
    H265 = 2,
}

/// Where a stream session is, as reported to the status callback.
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewerStreamState {
    /// Opening the connection to the camera, for the first time or again after
    /// a failure. `attempt` is 0 for the first try.
    Connecting = 1,
    /// Connected and playing. Codec parameters and frames follow, starting at
    /// the first keyframe.
    Streaming = 2,
    /// The connection failed or ended, and the session will connect again in
    /// `delay_ms`. `error_code` and `message` say why.
    Reconnecting = 3,
    /// The session failed in a way that retrying cannot fix, such as rejected
    /// credentials, and has ended. `error_code` and `message` say why.
    /// `VIEWER_STREAM_STATE_STOPPED` follows.
    Error = 4,
    /// The session has ended: it was stopped, or it ended after the error
    /// state. This is the last event of a session, and it comes exactly once.
    Stopped = 5,
}

/// Why a stream session failed, or `VIEWER_STREAM_ERROR_CODE_NONE` for a status
/// that is not a failure.
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewerStreamErrorCode {
    /// Not a failure.
    None = 0,
    /// The camera could not be reached, stopped answering, or ended the
    /// stream. Retrying may help.
    Network = 1,
    /// The camera rejected the credentials, or wants some and has none.
    Authentication = 2,
    /// The camera's stream is not one this library plays: not H.264 or H.265
    /// video, or encrypted RTSP.
    Unsupported = 3,
    /// Any other failure, such as the camera refusing to describe the stream.
    Other = 4,
}

/// Which camera stream to play. The strings are only read during
/// `viewer_stream_start`.
#[repr(C)]
pub struct ViewerStreamConfig {
    /// The camera's `rtsp://` URL, as a NUL-terminated UTF-8 string. Required.
    /// Credentials in the URL are used when `username` is NULL, and are never
    /// sent as part of a URL.
    pub url: *const c_char,
    /// The user name, or NULL for none.
    pub username: *const c_char,
    /// The password, or NULL for an empty one. Not allowed without a user
    /// name.
    pub password: *const c_char,
}

/// The parameters a decoder needs to read the stream, as raw NAL units
/// without start codes. Delivered before the first frame of each connection
/// and whenever the camera changes them. Every keyframe also carries them
/// in-band.
///
/// All pointers are valid only during the callback.
#[repr(C)]
pub struct ViewerCodecParameters {
    pub codec: ViewerCodec,
    /// The picture size in pixels after cropping, or 0 when it could not be
    /// read from the sequence parameter set.
    pub width: u32,
    pub height: u32,
    /// The video parameter set, which only H.265 has; NULL with length 0 for
    /// H.264.
    pub vps: *const u8,
    pub vps_len: usize,
    /// The sequence parameter set.
    pub sps: *const u8,
    pub sps_len: usize,
    /// The picture parameter set.
    pub pps: *const u8,
    pub pps_len: usize,
}

/// One encoded picture.
///
/// `data` is valid only during the callback.
#[repr(C)]
pub struct ViewerFrame {
    /// The picture's NAL units in Annex-B form: units separated by
    /// `00 00 00 01` start codes. A keyframe begins with its parameter sets.
    pub data: *const u8,
    pub len: usize,
    /// When to present the picture, in microseconds. The timeline starts at 0
    /// with the first frame of the session and keeps counting across
    /// reconnects: after one, it has moved on at least as far as the camera
    /// was away. Frames come in decoding order; a stream with B pictures has
    /// frames whose time is earlier than the previous one's.
    pub pts_us: i64,
    /// Whether a decoder can start from this picture: an IDR picture, or for
    /// H.265 any IRAP picture, or a picture with a recovery point SEI message
    /// (which may show artifacts until the refresh completes).
    pub keyframe: bool,
    /// Whether data may have been lost before this frame: a missing packet, a
    /// dropped picture or a new connection. A decoder that cannot conceal that
    /// waits for the next keyframe.
    pub discontinuity: bool,
}

/// A change in the session's state.
///
/// `message` is valid only during the callback.
#[repr(C)]
pub struct ViewerStreamStatus {
    pub state: ViewerStreamState,
    /// How many times in a row the connection has failed since frames last
    /// flowed: 0 on the first try, 1 for the first retry, and so on. Set for
    /// the connecting, reconnecting and error states.
    pub attempt: u32,
    /// For the reconnecting state, how long until the next try, from the library's
    /// reconnect policy (exponential, with jitter). 0 otherwise.
    pub delay_ms: u64,
    /// For the reconnecting and error states, the failure's kind; none
    /// otherwise.
    pub error_code: ViewerStreamErrorCode,
    /// For the reconnecting and error states, a message fit to show the user, as a
    /// NUL-terminated UTF-8 string. It never contains credentials. NULL
    /// otherwise.
    pub message: *const c_char,
}

/// Receives the codec parameters of the stream. See `ViewerCodecParameters`.
pub type ViewerParametersCallback =
    Option<unsafe extern "C" fn(user_data: *mut c_void, parameters: *const ViewerCodecParameters)>;

/// Receives each encoded picture. See `ViewerFrame`.
pub type ViewerFrameCallback =
    Option<unsafe extern "C" fn(user_data: *mut c_void, frame: *const ViewerFrame)>;

/// Receives state changes. See `ViewerStreamStatus`.
pub type ViewerStatusCallback =
    Option<unsafe extern "C" fn(user_data: *mut c_void, status: *const ViewerStreamStatus)>;

/// The functions to call, and the pointer to give each of them. Any callback
/// may be NULL to ignore that kind of event. The callbacks run on a thread
/// owned by the library, so they and `user_data` must be safe to use from
/// there. The struct is copied by `viewer_stream_start`.
#[repr(C)]
pub struct ViewerStreamCallbacks {
    /// Passed to every callback as its first argument. Not interpreted.
    pub user_data: *mut c_void,
    pub on_parameters: ViewerParametersCallback,
    pub on_frame: ViewerFrameCallback,
    pub on_status: ViewerStatusCallback,
}

/// An opaque handle to a running stream session.
///
/// Create it with `viewer_stream_start`, end it with `viewer_stream_stop` and
/// release it with `viewer_stream_free`. Like other handles it is not thread
/// safe: use it from one thread at a time.
pub struct ViewerStream {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
    session_thread: ThreadId,
    /// The strings of the last recording status given out, which stay valid
    /// until the next one.
    texts: Option<Texts>,
}

impl ViewerStream {
    pub(crate) fn control(&self) -> &Control {
        &self.shared.recording
    }

    pub(crate) fn session_thread(&self) -> ThreadId {
        self.session_thread
    }

    pub(crate) fn keep_texts(&mut self, texts: Texts) -> &Texts {
        self.texts.insert(texts)
    }
}

/// What the handle and its session thread share.
struct Shared {
    stop: AtomicBool,
    wake: Notify,
    /// Set when the handle was freed from one of its own callbacks: the thread
    /// is left to wind down on its own, and says nothing more.
    silent: AtomicBool,
    /// The recording of this session, if any.
    recording: Control,
}

impl Shared {
    fn request_stop(&self) {
        self.stop.store(true, Ordering::Release);
        // A permit is kept if the session is not waiting right now.
        self.wake.notify_one();
    }

    async fn stopped(&self) {
        while !self.stop.load(Ordering::Acquire) {
            self.wake.notified().await;
        }
    }
}

/// The app's `user_data`, which the library only carries to the session
/// thread and hands back.
#[derive(Clone, Copy)]
struct UserData(*mut c_void);

// SAFETY: the pointer is never dereferenced here. The app promises, by
// registering it, that its callbacks may use it from the session thread.
unsafe impl Send for UserData {}

/// Everything the session thread needs.
struct Job {
    url: String,
    credentials: Option<Credentials>,
    user_data: UserData,
    on_parameters: ViewerParametersCallback,
    on_frame: ViewerFrameCallback,
    on_status: ViewerStatusCallback,
}

/// Delivers events to the app's callbacks.
struct Sink<'a> {
    job: &'a Job,
    shared: &'a Shared,
}

impl Sink<'_> {
    fn deliver(&self) -> bool {
        !self.shared.silent.load(Ordering::Acquire)
    }

    fn status(
        &self,
        state: ViewerStreamState,
        attempt: u32,
        delay: Duration,
        failure: Option<&Problem>,
    ) {
        let Some(callback) = self.job.on_status.filter(|_| self.deliver()) else {
            return;
        };
        let message = failure
            .map(|failure| CString::new(failure.message.replace('\0', "")).unwrap_or_default());
        let status = ViewerStreamStatus {
            state,
            attempt,
            delay_ms: u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
            error_code: failure.map_or(ViewerStreamErrorCode::None, |failure| failure.code),
            message: message.as_ref().map_or(std::ptr::null(), |m| m.as_ptr()),
        };
        // SAFETY: the app registered the callback to be called with its own
        // `user_data` and a status, from this thread.
        unsafe { callback(self.job.user_data.0, &status) };
    }

    fn parameters(&self, parameters: &Parameters) {
        let Some(callback) = self.job.on_parameters.filter(|_| self.deliver()) else {
            return;
        };
        let (width, height) = picture_size(parameters);
        let (vps, vps_len) = bytes(parameters.vps.as_deref());
        let report = ViewerCodecParameters {
            codec: match parameters.codec {
                stream::Codec::H264 => ViewerCodec::H264,
                stream::Codec::H265 => ViewerCodec::H265,
            },
            width,
            height,
            vps,
            vps_len,
            sps: parameters.sps.as_ptr(),
            sps_len: parameters.sps.len(),
            pps: parameters.pps.as_ptr(),
            pps_len: parameters.pps.len(),
        };
        // SAFETY: as for `status`.
        unsafe { callback(self.job.user_data.0, &report) };
    }

    fn frame(&self, unit: &AccessUnit, pts: Duration, discontinuity: bool) {
        let Some(callback) = self.job.on_frame.filter(|_| self.deliver()) else {
            return;
        };
        let frame = ViewerFrame {
            data: unit.data.as_ptr(),
            len: unit.data.len(),
            pts_us: i64::try_from(pts.as_micros()).unwrap_or(i64::MAX),
            keyframe: unit.keyframe,
            discontinuity,
        };
        // SAFETY: as for `status`.
        unsafe { callback(self.job.user_data.0, &frame) };
    }
}

fn bytes(slice: Option<&[u8]>) -> (*const u8, usize) {
    slice.map_or((std::ptr::null(), 0), |slice| (slice.as_ptr(), slice.len()))
}

/// The picture size the parameter sets announce, or `(0, 0)` when unknown.
fn picture_size(parameters: &Parameters) -> (u32, u32) {
    video_config(parameters).map_or((0, 0), |config| config.size())
}

/// The track description of a file that holds pictures with `parameters`.
pub(crate) fn video_config(parameters: &Parameters) -> Result<VideoConfig, recording::mkv::Error> {
    let codec = match parameters.codec {
        stream::Codec::H264 => VideoCodec::H264,
        stream::Codec::H265 => VideoCodec::H265,
    };
    VideoConfig::new(
        codec,
        parameters.vps.clone(),
        parameters.sps.clone(),
        parameters.pps.clone(),
    )
}

/// Why a connection ended.
struct Problem {
    code: ViewerStreamErrorCode,
    message: String,
}

impl Problem {
    fn of(error: &stream::Error) -> Self {
        let code = if error.is_authentication() {
            ViewerStreamErrorCode::Authentication
        } else if error.is_unsupported() {
            ViewerStreamErrorCode::Unsupported
        } else if error.is_network() {
            ViewerStreamErrorCode::Network
        } else {
            ViewerStreamErrorCode::Other
        };
        Self {
            code,
            message: error.to_string(),
        }
    }

    /// Whether connecting again can help.
    fn retryable(&self) -> bool {
        !matches!(
            self.code,
            ViewerStreamErrorCode::Authentication | ViewerStreamErrorCode::Unsupported
        )
    }
}

/// Maps the cameras' presentation times onto one timeline for the session,
/// which is what lets frames from before and after a reconnect be recorded
/// together.
#[derive(Default)]
struct Timeline {
    origin: Option<Instant>,
    base: Duration,
    last: Option<Duration>,
}

impl Timeline {
    /// The session time of a picture at `pts` of its connection. `first` marks
    /// the first picture of a connection, which is when `now` places it.
    fn map(&mut self, now: Instant, pts: Duration, first: bool) -> Duration {
        if first {
            let wall = now.saturating_duration_since(*self.origin.get_or_insert(now));
            self.base = match self.last {
                // Never step back, even if the camera's pictures ran ahead of
                // the clock before it went away.
                Some(last) => wall.max(last + Duration::from_micros(1)),
                None => wall,
            };
        }
        let time = self.base + pts;
        self.last = Some(self.last.map_or(time, |last| last.max(time)));
        time
    }
}

/// Plays the camera until stopped or until it fails for good.
async fn play(job: &Job, shared: &Shared) {
    let sink = Sink { job, shared };
    let mut backoff = Backoff::default();
    let mut timeline = Timeline::default();
    let mut attempt = 0_u32;
    let mut reconnected = false;
    loop {
        sink.status(ViewerStreamState::Connecting, attempt, Duration::ZERO, None);
        let options = Options {
            credentials: job.credentials.clone(),
            ..Options::default()
        };
        let connected = tokio::select! {
            biased;
            () = shared.stopped() => return,
            connected = VideoStream::connect(&job.url, options) => connected,
        };
        let problem = match connected {
            Err(error) => Problem::of(&error),
            Ok(mut video) => {
                sink.status(ViewerStreamState::Streaming, attempt, Duration::ZERO, None);
                backoff.playing(Instant::now());
                let mut first = true;
                let mut announced: Option<Parameters> = None;
                loop {
                    let next = tokio::select! {
                        biased;
                        () = shared.stopped() => {
                            let _ = tokio::time::timeout(TEARDOWN, video.close()).await;
                            return;
                        }
                        next = video.next_frame() => next,
                    };
                    let unit = match next {
                        Ok(Some(unit)) => unit,
                        Ok(None) => {
                            break Problem {
                                code: ViewerStreamErrorCode::Network,
                                message: "The camera ended the stream.".into(),
                            };
                        }
                        Err(error) => break Problem::of(&error),
                    };
                    attempt = 0;
                    let parameters = unit.parameters.clone().or_else(|| {
                        // A picture that does not carry them still needs them
                        // announced before the first.
                        announced.is_none().then(|| video.parameters()).flatten()
                    });
                    if let Some(parameters) = parameters
                        && announced.as_ref() != Some(&parameters)
                    {
                        sink.parameters(&parameters);
                        announced = Some(parameters);
                    }
                    let pts = timeline.map(Instant::now(), unit.pts, first);
                    // The first picture of a connection after the first
                    // follows a gap, whatever the depacketizer saw.
                    let discontinuity = unit.discontinuity || (first && reconnected);
                    sink.frame(&unit, pts, discontinuity);
                    shared
                        .recording
                        .feed(&unit, pts, announced.as_ref(), &|| sink.deliver());
                    first = false;
                    reconnected = true;
                }
            }
        };
        if !problem.retryable() {
            sink.status(
                ViewerStreamState::Error,
                attempt,
                Duration::ZERO,
                Some(&problem),
            );
            return;
        }
        attempt = attempt.saturating_add(1);
        let delay = backoff.next_delay(Instant::now());
        sink.status(
            ViewerStreamState::Reconnecting,
            attempt,
            delay,
            Some(&problem),
        );
        tokio::select! {
            biased;
            () = shared.stopped() => return,
            () = tokio::time::sleep(delay) => {}
        }
    }
}

/// The body of the session thread.
fn run(runtime: tokio::runtime::Runtime, job: Job, shared: Arc<Shared>) {
    let outcome = catch_unwind(AssertUnwindSafe(|| runtime.block_on(play(&job, &shared))));
    let sink = Sink {
        job: &job,
        shared: &shared,
    };
    if outcome.is_err() {
        let problem = Problem {
            code: ViewerStreamErrorCode::Other,
            message: "The stream session failed unexpectedly.".into(),
        };
        sink.status(ViewerStreamState::Error, 0, Duration::ZERO, Some(&problem));
    }
    // A recording that is still going is completed before the last event, so
    // that the file is whole by the time the app hears the session is over.
    shared.recording.end_session(&|| sink.deliver());
    // Nothing of the session is left that could call back after this.
    sink.status(ViewerStreamState::Stopped, 0, Duration::ZERO, None);
    // A host name lookup that `stop` cancelled may still be running on the
    // runtime's blocking pool, for as long as the resolver takes. Dropping the
    // runtime would wait for it, and `stop` waits for this thread. The lookup
    // finishes on its own and calls nothing.
    runtime.shutdown_background();
}

/// Reads an optional NUL-terminated UTF-8 string argument.
///
/// # Safety
///
/// `text` must be NULL or point to a NUL-terminated string.
unsafe fn optional_text(
    text: *const c_char,
    name: &'static str,
) -> Result<Option<String>, Failure> {
    if text.is_null() {
        return Ok(None);
    }
    // SAFETY: non-null and, by the caller's promise, NUL-terminated.
    unsafe { CStr::from_ptr(text) }
        .to_str()
        .map(|text| Some(text.to_owned()))
        .map_err(|_| Failure(ViewerStatus::InvalidArgument, name))
}

/// Starts playing a camera and reports its frames, codec parameters and
/// status changes to the callbacks. The session connects, and reconnects
/// after failures, on its own thread; the threading and memory rules are in the header comment at the top of
/// `viewer.h`.
///
/// The first callback is a connecting status, which may run before this
/// function returns. On success `*out` owns the session and must be released
/// with `viewer_stream_free` (which stops it first if needed). On failure
/// `*out` is set to NULL (when `out` itself is not NULL) and no callback runs.
///
/// Fails with `VIEWER_STATUS_INVALID_ARGUMENT` for a URL that is not an
/// `rtsp://` URL with a host, a password without a user name, or a string
/// that is not UTF-8, and with `VIEWER_STATUS_FAILED` when the library cannot
/// start the thread.
///
/// # Safety
///
/// `config` and `callbacks` must be NULL or point to valid structs, `config`'s
/// strings must be NULL or NUL-terminated, and `out` must be NULL or point to
/// memory valid for writing one pointer. The callbacks and `user_data` must
/// stay usable until `viewer_stream_stop` or `viewer_stream_free` returns.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn viewer_stream_start(
    config: *const ViewerStreamConfig,
    callbacks: *const ViewerStreamCallbacks,
    out: *mut *mut ViewerStream,
) -> ViewerStatus {
    guard(|| {
        if out.is_null() {
            return Err(Failure(ViewerStatus::NullPointer, "out is NULL"));
        }
        // SAFETY: `out` is non-null and the caller guarantees it is writable.
        unsafe { out.write(std::ptr::null_mut()) };
        // SAFETY: the caller guarantees non-null pointers are valid structs.
        let config = unsafe { config.as_ref() }
            .ok_or(Failure(ViewerStatus::NullPointer, "config is NULL"))?;
        // SAFETY: as above.
        let callbacks = unsafe { callbacks.as_ref() }
            .ok_or(Failure(ViewerStatus::NullPointer, "callbacks is NULL"))?;
        if config.url.is_null() {
            return Err(Failure(ViewerStatus::NullPointer, "config.url is NULL"));
        }
        // SAFETY: the caller guarantees the strings are NUL-terminated.
        let (url, username, password) = unsafe {
            (
                optional_text(config.url, "config.url is not valid UTF-8")?,
                optional_text(config.username, "config.username is not valid UTF-8")?,
                optional_text(config.password, "config.password is not valid UTF-8")?,
            )
        };
        let url = url.unwrap_or_default();
        let valid =
            url::Url::parse(&url).is_ok_and(|url| url.scheme() == "rtsp" && url.host().is_some());
        if !valid {
            return Err(Failure(
                ViewerStatus::InvalidArgument,
                "config.url is not an rtsp:// URL with a host",
            ));
        }
        let credentials = match (username, password) {
            (Some(username), password) => Some(Credentials {
                username,
                password: password.unwrap_or_default(),
            }),
            (None, None) => None,
            (None, Some(_)) => {
                return Err(Failure(
                    ViewerStatus::InvalidArgument,
                    "config.password needs config.username",
                ));
            }
        };

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| Failure(ViewerStatus::Failed, "could not start the stream runtime"))?;
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            wake: Notify::new(),
            silent: AtomicBool::new(false),
            recording: Control::default(),
        });
        let job = Job {
            url,
            credentials,
            user_data: UserData(callbacks.user_data),
            on_parameters: callbacks.on_parameters,
            on_frame: callbacks.on_frame,
            on_status: callbacks.on_status,
        };
        let thread = thread::Builder::new()
            .name("viewer-stream".into())
            .spawn({
                let shared = Arc::clone(&shared);
                move || run(runtime, job, shared)
            })
            .map_err(|_| Failure(ViewerStatus::Failed, "could not start the stream thread"))?;
        let stream = Box::new(ViewerStream {
            shared,
            session_thread: thread.thread().id(),
            thread: Some(thread),
            texts: None,
        });
        // SAFETY: `out` is non-null and writable, as above.
        unsafe { out.write(Box::into_raw(stream)) };
        Ok(())
    })
}

/// Ends a session and waits for it. When this returns, the session's thread
/// has ended and no callback of it will run again; the last callback, run
/// before this returns, is the stopped status (unless the session had
/// already ended on its own, in which case it was delivered earlier).
/// Stopping a session that has stopped is not an error.
///
/// This may take a moment: it waits for a running callback to return, and
/// for the camera to be told the session is over, for at most about half a
/// second. It does not wait for a host name lookup in progress. Do not call it
/// from a thread a callback is waiting on, such as a UI thread that a callback
/// dispatches to synchronously.
///
/// Fails with `VIEWER_STATUS_INVALID_ARGUMENT`, changing nothing, when called
/// from a callback of the same session.
///
/// # Safety
///
/// `stream` must be NULL or a live handle from `viewer_stream_start`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn viewer_stream_stop(stream: *mut ViewerStream) -> ViewerStatus {
    guard(|| {
        // SAFETY: the caller guarantees a non-null `stream` is a live handle.
        let stream = unsafe { stream.as_mut() }
            .ok_or(Failure(ViewerStatus::NullPointer, "stream is NULL"))?;
        if thread::current().id() == stream.session_thread {
            return Err(Failure(
                ViewerStatus::InvalidArgument,
                "a stream callback cannot stop its own stream",
            ));
        }
        stream.shared.request_stop();
        if let Some(thread) = stream.thread.take() {
            // The thread contains its own panics, so a join error has nothing
            // more to say.
            let _ = thread.join();
        }
        Ok(())
    })
}

/// Releases a handle from `viewer_stream_start`, stopping the session first
/// as `viewer_stream_stop` does if it is still running. NULL is accepted and
/// ignored.
///
/// Do not call it from a callback of the same session. If it happens anyway,
/// the session is told to stop without waiting for it and says nothing more,
/// not even the stopped status; the app must keep `user_data` valid until its callback
/// returns.
///
/// # Safety
///
/// `stream` must be NULL or a handle from `viewer_stream_start` that has not
/// been freed, and it must not be used afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn viewer_stream_free(stream: *mut ViewerStream) {
    if stream.is_null() {
        return;
    }
    // A panic while dropping must not unwind into the caller.
    // SAFETY: the caller guarantees `stream` came from `viewer_stream_start`
    // and is freed only once.
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let mut stream = unsafe { Box::from_raw(stream) };
        if thread::current().id() == stream.session_thread {
            // Joining would wait for this very callback to return.
            stream.shared.silent.store(true, Ordering::Release);
            stream.shared.request_stop();
            return;
        }
        stream.shared.request_stop();
        if let Some(thread) = stream.thread.take() {
            let _ = thread.join();
        }
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_connection_starts_the_timeline_at_zero() {
        let mut timeline = Timeline::default();
        let now = Instant::now();
        assert_eq!(timeline.map(now, Duration::ZERO, true), Duration::ZERO);
        let later = now + Duration::from_secs(5);
        // Pictures follow the camera's own times, not the clock.
        assert_eq!(
            timeline.map(later, Duration::from_millis(100), false),
            Duration::from_millis(100)
        );
    }

    #[test]
    fn a_reconnect_moves_the_timeline_on_by_the_time_away() {
        let mut timeline = Timeline::default();
        let start = Instant::now();
        timeline.map(start, Duration::ZERO, true);
        timeline.map(start, Duration::from_secs(2), false);
        let back = start + Duration::from_secs(10);
        assert_eq!(
            timeline.map(back, Duration::ZERO, true),
            Duration::from_secs(10)
        );
        assert_eq!(
            timeline.map(back, Duration::from_millis(40), false),
            Duration::from_millis(10_040)
        );
    }

    #[test]
    fn a_reconnect_never_steps_back() {
        let mut timeline = Timeline::default();
        let start = Instant::now();
        timeline.map(start, Duration::ZERO, true);
        // The camera's pictures ran ahead of the clock (sent in a burst).
        timeline.map(start, Duration::from_secs(30), false);
        let back = start + Duration::from_secs(1);
        let first = timeline.map(back, Duration::ZERO, true);
        assert!(first > Duration::from_secs(30), "{first:?}");
    }
}
