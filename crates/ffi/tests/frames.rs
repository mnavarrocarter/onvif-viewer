//! Plays a synthetic camera through the exported stream functions, as a
//! native app does: raw pointers, status codes and C callbacks. The camera is
//! in `tests/camera`.

mod camera;

use std::ffi::{CStr, CString, c_void};
use std::ptr;
use std::slice;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use camera::{Camera, PICTURE_US, PICTURES, Plan};
use viewer_ffi::*;

const WAIT: Duration = Duration::from_secs(10);

#[derive(Clone, Debug)]
enum Event {
    Status {
        state: ViewerStreamState,
        attempt: u32,
        delay_ms: u64,
        code: ViewerStreamErrorCode,
        message: Option<String>,
    },
    Parameters {
        codec: ViewerCodec,
        width: u32,
        height: u32,
        sps: Vec<u8>,
        pps: Vec<u8>,
        has_vps: bool,
    },
    Frame {
        data: Vec<u8>,
        pts_us: i64,
        keyframe: bool,
        discontinuity: bool,
    },
}

/// What the callbacks saw, plus what the tests need to watch them.
#[derive(Default)]
struct Recorder {
    events: Mutex<Vec<Event>>,
    changed: Condvar,
    /// Set once `viewer_stream_stop` or `_free` has returned; a callback that
    /// runs after that is counted.
    closed: AtomicBool,
    late: AtomicUsize,
    /// The handle, for tests whose callbacks call back into the library.
    stream: AtomicPtr<ViewerStream>,
    /// What a callback got when it called `viewer_stream_stop` on its own
    /// session, as a `ViewerStatus` value, or -1 if it has not.
    stop_from_callback: Mutex<Option<ViewerStatus>>,
    action: Mutex<Action>,
}

#[derive(Clone, Copy, Default, PartialEq)]
enum Action {
    #[default]
    Nothing,
    StopOnFrame,
    FreeOnFrame,
}

impl Recorder {
    fn push(&self, event: Event) {
        if self.closed.load(Ordering::SeqCst) {
            self.late.fetch_add(1, Ordering::SeqCst);
        }
        self.events.lock().unwrap().push(event);
        self.changed.notify_all();
    }

    /// Wakes `wait_for` after a change that is not an event. Taking the lock
    /// first means the waiter is either not yet checking or already waiting.
    fn signal(&self) {
        let _events = self.events.lock().unwrap();
        self.changed.notify_all();
    }

    fn events(&self) -> Vec<Event> {
        self.events.lock().unwrap().clone()
    }

    fn count(&self) -> usize {
        self.events.lock().unwrap().len()
    }

    /// Waits until `done` holds for the events so far.
    fn wait_for(&self, what: &str, done: impl Fn(&[Event]) -> bool) -> Vec<Event> {
        let deadline = Instant::now() + WAIT;
        let mut events = self.events.lock().unwrap();
        while !done(&events) {
            let left = deadline
                .checked_duration_since(Instant::now())
                .unwrap_or_else(|| panic!("timed out waiting for {what}; saw {events:#?}"));
            events = self.changed.wait_timeout(events, left).unwrap().0;
        }
        events.clone()
    }
}

fn recorder(user_data: *mut c_void) -> &'static Recorder {
    // SAFETY: the tests keep the `Arc<Recorder>` alive until after the session
    // is stopped, and the callbacks only run before that.
    unsafe { &*(user_data as *const Recorder) }
}

unsafe extern "C" fn on_status(user_data: *mut c_void, status: *const ViewerStreamStatus) {
    // SAFETY: the library passes a valid status for the duration of the call.
    let status = unsafe { &*status };
    let message = (!status.message.is_null())
        // SAFETY: a non-null message is NUL-terminated.
        .then(|| {
            unsafe { CStr::from_ptr(status.message) }
                .to_str()
                .unwrap()
                .to_owned()
        });
    recorder(user_data).push(Event::Status {
        state: status.state,
        attempt: status.attempt,
        delay_ms: status.delay_ms,
        code: status.error_code,
        message,
    });
}

unsafe extern "C" fn on_parameters(
    user_data: *mut c_void,
    parameters: *const ViewerCodecParameters,
) {
    // SAFETY: valid for the duration of the call.
    let p = unsafe { &*parameters };
    // SAFETY: each pointer and length describe bytes valid during the call.
    let (sps, pps) = unsafe {
        (
            slice::from_raw_parts(p.sps, p.sps_len).to_vec(),
            slice::from_raw_parts(p.pps, p.pps_len).to_vec(),
        )
    };
    recorder(user_data).push(Event::Parameters {
        codec: p.codec,
        width: p.width,
        height: p.height,
        sps,
        pps,
        has_vps: !p.vps.is_null() && p.vps_len > 0,
    });
}

unsafe extern "C" fn on_frame(user_data: *mut c_void, frame: *const ViewerFrame) {
    // SAFETY: valid for the duration of the call.
    let frame = unsafe { &*frame };
    let recorder = recorder(user_data);
    recorder.push(Event::Frame {
        // SAFETY: `data` and `len` describe bytes valid during the call.
        data: unsafe { slice::from_raw_parts(frame.data, frame.len) }.to_vec(),
        pts_us: frame.pts_us,
        keyframe: frame.keyframe,
        discontinuity: frame.discontinuity,
    });
    let action = *recorder.action.lock().unwrap();
    if action == Action::Nothing {
        return;
    }
    // The handle is stored right after `viewer_stream_start` returns.
    let stream = loop {
        let stream = recorder.stream.load(Ordering::SeqCst);
        if !stream.is_null() {
            break stream;
        }
        std::thread::yield_now();
    };
    match action {
        Action::StopOnFrame => {
            // SAFETY: `stream` is the live handle of this very session.
            let status = unsafe { viewer_stream_stop(stream) };
            *recorder.stop_from_callback.lock().unwrap() = Some(status);
            recorder.signal();
            *recorder.action.lock().unwrap() = Action::Nothing;
        }
        Action::FreeOnFrame => {
            *recorder.action.lock().unwrap() = Action::Nothing;
            // SAFETY: the handle is live and freed once; the library defers
            // the release of the session to its own thread.
            unsafe { viewer_stream_free(stream) };
            *recorder.stop_from_callback.lock().unwrap() = Some(ViewerStatus::Ok);
            recorder.signal();
        }
        Action::Nothing => {}
    }
}

/// A session under test. Dropping it frees the handle, unless a test has
/// already done so.
struct Session {
    stream: *mut ViewerStream,
    recorder: Arc<Recorder>,
    freed: bool,
}

impl Session {
    fn start(url: &str, credentials: Option<(&str, &str)>) -> Self {
        Self::start_with(url, credentials, Action::Nothing)
    }

    fn start_with(url: &str, credentials: Option<(&str, &str)>, action: Action) -> Self {
        let recorder = Arc::new(Recorder::default());
        *recorder.action.lock().unwrap() = action;
        let url = CString::new(url).unwrap();
        let user = credentials.map(|(user, _)| CString::new(user).unwrap());
        let password = credentials.map(|(_, password)| CString::new(password).unwrap());
        let config = ViewerStreamConfig {
            url: url.as_ptr(),
            username: user.as_ref().map_or(ptr::null(), |user| user.as_ptr()),
            password: password
                .as_ref()
                .map_or(ptr::null(), |password| password.as_ptr()),
        };
        let callbacks = ViewerStreamCallbacks {
            user_data: Arc::as_ptr(&recorder) as *mut c_void,
            on_parameters: Some(on_parameters),
            on_frame: Some(on_frame),
            on_status: Some(on_status),
        };
        let mut stream = ptr::null_mut();
        // SAFETY: the structs and strings are valid and `stream` is writable.
        let status = unsafe { viewer_stream_start(&config, &callbacks, &mut stream) };
        assert_eq!(status, ViewerStatus::Ok);
        assert!(!stream.is_null());
        assert!(viewer_last_error().is_null());
        recorder.stream.store(stream, Ordering::SeqCst);
        Self {
            stream,
            recorder,
            freed: false,
        }
    }

    fn stop(&self) -> ViewerStatus {
        // SAFETY: the handle is live.
        let status = unsafe { viewer_stream_stop(self.stream) };
        self.recorder.closed.store(true, Ordering::SeqCst);
        status
    }

    fn free(&mut self) {
        // SAFETY: the handle is live and freed once.
        unsafe { viewer_stream_free(self.stream) };
        self.freed = true;
        self.recorder.closed.store(true, Ordering::SeqCst);
    }

    fn wait_for(&self, what: &str, done: impl Fn(&[Event]) -> bool) -> Vec<Event> {
        self.recorder.wait_for(what, done)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if !self.freed {
            self.free();
        }
    }
}

fn states(events: &[Event]) -> Vec<ViewerStreamState> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::Status { state, .. } => Some(*state),
            _ => None,
        })
        .collect()
}

fn frames(events: &[Event]) -> Vec<&Event> {
    events
        .iter()
        .filter(|event| matches!(event, Event::Frame { .. }))
        .collect()
}

fn last_state(events: &[Event]) -> Option<ViewerStreamState> {
    states(events).last().copied()
}

fn at_least_frames(count: usize) -> impl Fn(&[Event]) -> bool {
    move |events| frames(events).len() >= count
}

#[test]
fn delivers_parameters_before_the_frames_and_frames_in_order() {
    let camera = Camera::start(&[Plan::Endless], None);
    let session = Session::start(&camera.url, None);
    // More than one pass of the capture, so the timeline has to continue.
    session.wait_for("frames", at_least_frames(PICTURES + 5));
    assert_eq!(session.stop(), ViewerStatus::Ok);
    assert_eq!(session.recorder.late.load(Ordering::SeqCst), 0);

    let events = session.recorder.events();
    // The session says it is connecting, then streaming, then parameters and
    // frames follow, and the last word is that it stopped.
    assert!(matches!(
        events[0],
        Event::Status {
            state: ViewerStreamState::Connecting,
            attempt: 0,
            ..
        }
    ));
    assert!(matches!(
        events[1],
        Event::Status {
            state: ViewerStreamState::Streaming,
            ..
        }
    ));
    let Event::Parameters {
        codec,
        width,
        height,
        sps,
        pps,
        has_vps,
    } = &events[2]
    else {
        panic!("parameters come before the first frame: {events:#?}");
    };
    assert_eq!(*codec, ViewerCodec::H264);
    assert!(*width > 0 && *height > 0, "{width}x{height}");
    assert!(!has_vps);
    assert!(matches!(events[3], Event::Frame { .. }));
    assert_eq!(
        states(&events),
        [
            ViewerStreamState::Connecting,
            ViewerStreamState::Streaming,
            ViewerStreamState::Stopped
        ]
    );
    assert!(matches!(
        events.last(),
        Some(Event::Status {
            state: ViewerStreamState::Stopped,
            ..
        })
    ));
    // The parameters are announced once while they do not change.
    let announced = events
        .iter()
        .filter(|event| matches!(event, Event::Parameters { .. }))
        .count();
    assert_eq!(announced, 1);

    for (index, frame) in frames(&events).into_iter().enumerate() {
        let Event::Frame {
            data,
            pts_us,
            keyframe,
            discontinuity,
        } = frame
        else {
            unreachable!()
        };
        // Annex-B, with a keyframe's parameter sets in it.
        assert_eq!(&data[..4], [0, 0, 0, 1]);
        assert_eq!(*keyframe, index % 10 == 0, "frame {index}");
        if *keyframe {
            let contains = |needle: &[u8]| data.windows(needle.len()).any(|w| w == needle);
            assert!(contains(sps) && contains(pps));
        }
        assert!(!discontinuity, "frame {index}");
        assert_eq!(*pts_us, index as i64 * PICTURE_US, "frame {index}");
    }
}

#[test]
fn sends_the_credentials_it_was_given() {
    let camera = Camera::start(&[Plan::Endless], Some(("viewer", "s3cret")));
    let session = Session::start(&camera.url, Some(("viewer", "s3cret")));
    session.wait_for("a frame", at_least_frames(1));
    assert_eq!(session.stop(), ViewerStatus::Ok);
}

#[test]
fn rejected_credentials_end_the_session_without_retrying() {
    let camera = Camera::start(&[Plan::Endless], Some(("viewer", "s3cret")));
    let session = Session::start(&camera.url, Some(("viewer", "wrong")));
    let events = session.wait_for("the session to end", |events| {
        last_state(events) == Some(ViewerStreamState::Stopped)
    });
    let Event::Status {
        code,
        message,
        state,
        ..
    } = &events[events.len() - 2]
    else {
        panic!("the error comes before the end: {events:#?}");
    };
    assert_eq!(*state, ViewerStreamState::Error);
    assert_eq!(*code, ViewerStreamErrorCode::Authentication);
    let message = message.as_deref().unwrap();
    assert!(
        !message.is_empty() && !message.contains("wrong"),
        "{message}"
    );
    assert!(frames(&events).is_empty());

    // The policy would retry in about a second; nothing comes.
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(camera.connections(), 1);
    assert_eq!(session.recorder.count(), events.len());
    // Stopping a session that has ended is fine, and silent.
    assert_eq!(session.stop(), ViewerStatus::Ok);
    assert_eq!(session.recorder.count(), events.len());
}

#[test]
fn a_camera_that_hangs_up_is_reconnected_with_the_policy_delay() {
    let camera = Camera::start(&[Plan::Burst, Plan::Endless], None);
    let session = Session::start(&camera.url, None);
    let events = session.wait_for("frames after a reconnect", at_least_frames(PICTURES + 3));
    assert_eq!(session.stop(), ViewerStatus::Ok);
    assert_eq!(session.recorder.late.load(Ordering::SeqCst), 0);
    assert_eq!(camera.connections(), 2);

    assert_eq!(
        states(&session.recorder.events()),
        [
            ViewerStreamState::Connecting,
            ViewerStreamState::Streaming,
            ViewerStreamState::Reconnecting,
            ViewerStreamState::Connecting,
            ViewerStreamState::Streaming,
            ViewerStreamState::Stopped,
        ]
    );
    let Some(Event::Status {
        attempt,
        delay_ms,
        code,
        message,
        ..
    }) = events.iter().find(|event| {
        matches!(
            event,
            Event::Status {
                state: ViewerStreamState::Reconnecting,
                ..
            }
        )
    })
    else {
        panic!("no reconnecting status");
    };
    // The first retry, after the first delay of the core's backoff policy
    // (one second, give or take 20 % of jitter).
    assert_eq!(*attempt, 1);
    assert!((800..=1200).contains(delay_ms), "{delay_ms} ms");
    assert_eq!(*code, ViewerStreamErrorCode::Network);
    assert!(message.is_some());
    let connecting_again = events.iter().any(|event| {
        matches!(
            event,
            Event::Status {
                state: ViewerStreamState::Connecting,
                attempt: 1,
                ..
            }
        )
    });
    assert!(connecting_again);

    // The codec parameters come again with the new connection, and its first
    // frame is a keyframe flagged as following a gap, on a timeline that
    // moved on.
    let announced = events
        .iter()
        .filter(|event| matches!(event, Event::Parameters { .. }))
        .count();
    assert_eq!(announced, 2);
    let all = frames(&events);
    let (
        Event::Frame { pts_us: before, .. },
        Event::Frame {
            pts_us: after,
            keyframe,
            discontinuity,
            ..
        },
    ) = (all[PICTURES - 1], all[PICTURES])
    else {
        unreachable!()
    };
    assert!(*keyframe && *discontinuity);
    // The camera played its whole capture at once, so its pictures ran ahead
    // of the clock; the timeline still never steps back (what moves it on by
    // the time away is unit tested).
    assert!(after > before, "the timeline went from {before} to {after}");
    for (index, frame) in all.iter().enumerate() {
        let Event::Frame { discontinuity, .. } = frame else {
            unreachable!()
        };
        assert_eq!(*discontinuity, index == PICTURES, "frame {index}");
    }
}

#[test]
fn no_callback_runs_after_stop_returns() {
    let camera = Camera::start(&[Plan::Endless], None);
    // Stop at different points of a busy stream, and free without stopping.
    for round in 0..8_u64 {
        let mut session = Session::start(&camera.url, None);
        session.wait_for("a frame", at_least_frames(1 + round as usize));
        if round % 2 == 0 {
            assert_eq!(session.stop(), ViewerStatus::Ok);
        } else {
            session.free();
        }
        let seen = session.recorder.count();
        assert!(matches!(
            session.recorder.events().last(),
            Some(Event::Status {
                state: ViewerStreamState::Stopped,
                ..
            })
        ));
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(session.recorder.count(), seen, "round {round}");
        assert_eq!(session.recorder.late.load(Ordering::SeqCst), 0);
        // Exactly one stopped status.
        assert_eq!(
            states(&session.recorder.events())
                .iter()
                .filter(|state| **state == ViewerStreamState::Stopped)
                .count(),
            1
        );
    }
}

#[test]
fn stop_is_prompt_while_waiting_to_reconnect() {
    let camera = Camera::start(&[Plan::Burst], None);
    let session = Session::start(&camera.url, None);
    session.wait_for("a reconnect to be scheduled", |events| {
        states(events).contains(&ViewerStreamState::Reconnecting)
    });
    let started = Instant::now();
    assert_eq!(session.stop(), ViewerStatus::Ok);
    assert!(started.elapsed() < Duration::from_millis(500));
    assert_eq!(
        last_state(&session.recorder.events()),
        Some(ViewerStreamState::Stopped)
    );
    std::thread::sleep(Duration::from_millis(1400));
    assert_eq!(camera.connections(), 1, "it connected again after stop");
}

#[test]
fn stop_is_prompt_while_the_camera_does_not_answer() {
    let camera = Camera::start(&[Plan::Silent], None);
    let session = Session::start(&camera.url, None);
    session.wait_for("a connection attempt", |events| !events.is_empty());
    std::thread::sleep(Duration::from_millis(100));
    let started = Instant::now();
    assert_eq!(session.stop(), ViewerStatus::Ok);
    assert!(started.elapsed() < Duration::from_millis(500));
    assert_eq!(
        states(&session.recorder.events()),
        [ViewerStreamState::Connecting, ViewerStreamState::Stopped]
    );
}

#[test]
fn a_callback_cannot_stop_its_own_session() {
    let camera = Camera::start(&[Plan::Endless], None);
    let session = Session::start_with(&camera.url, None, Action::StopOnFrame);
    session.wait_for("the callback to try", |_| {
        session
            .recorder
            .stop_from_callback
            .lock()
            .unwrap()
            .is_some()
    });
    assert_eq!(
        *session.recorder.stop_from_callback.lock().unwrap(),
        Some(ViewerStatus::InvalidArgument)
    );
    // The session carries on, and stops from outside as usual.
    session.wait_for("more frames", at_least_frames(3));
    assert_eq!(session.stop(), ViewerStatus::Ok);
}

#[test]
fn a_callback_that_frees_its_session_does_not_deadlock() {
    let camera = Camera::start(&[Plan::Endless], None);
    let mut session = Session::start_with(&camera.url, None, Action::FreeOnFrame);
    session.wait_for("the callback to free the session", |_| {
        session
            .recorder
            .stop_from_callback
            .lock()
            .unwrap()
            .is_some()
    });
    // The handle is gone; the session winds down quietly on its own.
    session.freed = true;
    session.recorder.closed.store(true, Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(300));
    let seen = session.recorder.count();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(session.recorder.count(), seen);
    assert_ne!(
        last_state(&session.recorder.events()),
        Some(ViewerStreamState::Stopped)
    );
}

#[test]
fn bad_arguments_are_reported_and_nothing_is_started() {
    fn start(
        config: *const ViewerStreamConfig,
        callbacks: *const ViewerStreamCallbacks,
        out: *mut *mut ViewerStream,
    ) -> ViewerStatus {
        // SAFETY: the pointers are NULL or valid; the library checks for NULL.
        unsafe { viewer_stream_start(config, callbacks, out) }
    }
    fn error() -> String {
        // SAFETY: a failure sets a NUL-terminated message.
        unsafe { CStr::from_ptr(viewer_last_error()) }
            .to_str()
            .unwrap()
            .to_owned()
    }
    let callbacks = ViewerStreamCallbacks {
        user_data: ptr::null_mut(),
        on_parameters: None,
        on_frame: None,
        on_status: None,
    };
    let url = |text: &'static CStr| ViewerStreamConfig {
        url: text.as_ptr(),
        username: ptr::null(),
        password: ptr::null(),
    };
    let good = url(c"rtsp://127.0.0.1:1/x");
    let mut out: *mut ViewerStream = ptr::dangling_mut();

    assert_eq!(
        start(&good, &callbacks, ptr::null_mut()),
        ViewerStatus::NullPointer
    );
    assert_eq!(error(), "out is NULL");
    assert_eq!(
        start(ptr::null(), &callbacks, &mut out),
        ViewerStatus::NullPointer
    );
    assert!(out.is_null(), "the handle is NULL after a failure");
    assert_eq!(
        start(&good, ptr::null(), &mut out),
        ViewerStatus::NullPointer
    );
    let no_url = ViewerStreamConfig {
        url: ptr::null(),
        username: ptr::null(),
        password: ptr::null(),
    };
    assert_eq!(
        start(&no_url, &callbacks, &mut out),
        ViewerStatus::NullPointer
    );

    for bad in [
        c"http://127.0.0.1/x",
        c"rtsps://127.0.0.1/x",
        c"not a url",
        c"rtsp://",
        c"\xff\xfe",
    ] {
        let config = url(bad);
        out = ptr::dangling_mut();
        assert_eq!(
            start(&config, &callbacks, &mut out),
            ViewerStatus::InvalidArgument,
            "{bad:?}"
        );
        assert!(out.is_null());
    }
    let password_only = ViewerStreamConfig {
        password: c"pw".as_ptr(),
        ..url(c"rtsp://127.0.0.1:1/x")
    };
    assert_eq!(
        start(&password_only, &callbacks, &mut out),
        ViewerStatus::InvalidArgument
    );
    assert_eq!(error(), "config.password needs config.username");

    // SAFETY: NULL is accepted by both.
    unsafe {
        assert_eq!(
            viewer_stream_stop(ptr::null_mut()),
            ViewerStatus::NullPointer
        );
        viewer_stream_free(ptr::null_mut());
    }
}

#[test]
fn a_session_with_no_callbacks_still_runs_and_stops() {
    let camera = Camera::start(&[Plan::Endless], None);
    let url = CString::new(camera.url.clone()).unwrap();
    let config = ViewerStreamConfig {
        url: url.as_ptr(),
        username: ptr::null(),
        password: ptr::null(),
    };
    let callbacks = ViewerStreamCallbacks {
        user_data: ptr::null_mut(),
        on_parameters: None,
        on_frame: None,
        on_status: None,
    };
    let mut stream = ptr::null_mut();
    // SAFETY: valid structs and out-pointer; the handle is stopped, then freed.
    unsafe {
        assert_eq!(
            viewer_stream_start(&config, &callbacks, &mut stream),
            ViewerStatus::Ok
        );
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(viewer_stream_stop(stream), ViewerStatus::Ok);
        viewer_stream_free(stream);
    }
}
