//! Recording control for stream sessions: tee the pictures a session already
//! receives into a Matroska file, without decoding or re-encoding anything.
//!
//! # How it works
//!
//! A session has at most one recording at a time. `viewer_stream_start_recording`
//! creates the file at once, so a bad path fails the call, and then waits for
//! the session's next keyframe that comes with codec parameters: that picture
//! is the first one written, and its parameters make the file's track. From
//! then on every picture the session delivers goes into the file, with the
//! session timeline of `ViewerFrame::pts_us` shifted so the file starts at 0.
//!
//! # Threading
//!
//! The pictures are written on the session's thread, from the same place that
//! calls the frame callback. Recording events run on that thread too, one at a
//! time with the stream's own callbacks, and the stream rules apply to them:
//! keep them short, and do not wait for the thread that calls into the library.
//! The recording functions below are called from any thread; they take a lock
//! shared with the session thread, so they wait for a write or a recording
//! callback that is running. They are refused (`VIEWER_STATUS_INVALID_ARGUMENT`)
//! from inside a recording callback, which would wait for itself.
//!
//! `viewer_stream_stop_recording` is synchronous: when it returns the file is
//! complete and no recording callback runs again. It delivers no event
//! itself, because it runs on the caller's thread; it reports the outcome in
//! its out-parameter instead. Recording events are for what the library
//! decides on its own: the first picture written, a new file after the codec
//! parameters changed, a failure, and the end of the session.
//!
//! # When the codec parameters change
//!
//! A Matroska track has one set of parameters, so a keyframe that arrives with
//! different ones (another resolution, another codec) cannot go into the file
//! being written. The file is finished (`VIEWER_RECORDING_STATE_FILE_FINISHED`)
//! and recording goes on in a new file next to it, named like the first with a
//! number before the extension (`camera.mkv`, `camera-1.mkv`, ...), reported by
//! a `VIEWER_RECORDING_STATE_RECORDING` event with the new path. A reconnect
//! with the same parameters continues the same file.
//!
//! # No audio
//!
//! The `stream` crate yields video only, so the files have a video track only.

use std::ffi::{CStr, CString, c_char, c_void};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use recording::mkv::{self, Muxer};
use stream::{AccessUnit, Parameters};

use crate::frames::{ViewerStream, video_config};
use crate::{Failure, ViewerStatus, guard};

/// Where a recording is.
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewerRecordingState {
    /// No recording has been started on this session.
    Idle = 0,
    /// The file exists and the recording is waiting for the next keyframe that
    /// comes with codec parameters. Nothing has been written yet.
    Waiting = 1,
    /// Pictures are being written to `path`. As an event: the first picture was
    /// written to this file.
    Recording = 2,
    /// Event only: the file at `path` is complete, because the codec
    /// parameters changed. `VIEWER_RECORDING_STATE_RECORDING` follows with the
    /// new file, or `VIEWER_RECORDING_STATE_FAILED` if that file could not be
    /// started.
    FileFinished = 3,
    /// The recording ended and its file is complete. As an event, it means the
    /// session ended while recording; `viewer_stream_stop_recording` reports
    /// this state in its out-parameter and sends no event.
    Stopped = 4,
    /// The recording ended because of an error, described by `error_code` and
    /// `message`. After a failed write (`VIEWER_RECORDING_ERROR_CODE_IO`) the
    /// file is left as it was, playable up to its last complete cluster but
    /// without Cues or Duration; after any other failure it is completed. A
    /// file with nothing in it is removed. A new recording can be started.
    Failed = 5,
}

/// Why a recording failed, or `VIEWER_RECORDING_ERROR_CODE_NONE`.
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewerRecordingErrorCode {
    /// Not a failure.
    None = 0,
    /// The file could not be created, written or finished, such as when the
    /// disk is full.
    Io = 1,
    /// The stream's codec parameters or pictures cannot be stored in a file.
    Unsupported = 2,
    /// Any other failure.
    Other = 3,
}

/// Where a recording is and how much has been written. The strings are valid
/// only as long as the function that gave you the struct says: during the
/// callback, or until the next recording call on the same stream handle.
#[repr(C)]
pub struct ViewerRecordingStatus {
    pub state: ViewerRecordingState,
    /// For the failed state, why; none otherwise.
    pub error_code: ViewerRecordingErrorCode,
    /// Which file this is about: 0 for the file started first, 1 for the one
    /// after the first change of codec parameters, and so on.
    pub file_index: u32,
    /// The file as a NUL-terminated UTF-8 string, or NULL when the state is
    /// idle.
    pub path: *const c_char,
    /// For the failed state, a message fit to show the user as a NUL-terminated
    /// UTF-8 string; NULL otherwise.
    pub message: *const c_char,
    /// Bytes in the file so far. The file grows a few seconds of video at a
    /// time, so while recording this lags the video; it is exact once the file
    /// is finished.
    pub bytes: u64,
    /// Length of the video in the file so far, in microseconds, from the first
    /// picture written to the latest.
    pub duration_us: u64,
}

/// Receives recording events. See `ViewerRecordingStatus`.
pub type ViewerRecordingStatusCallback =
    Option<unsafe extern "C" fn(user_data: *mut c_void, status: *const ViewerRecordingStatus)>;

/// What to record. The struct and `path` are only read during
/// `viewer_stream_start_recording`.
#[repr(C)]
pub struct ViewerRecordingConfig {
    /// The file to write, as a NUL-terminated UTF-8 string. Required. Its
    /// folder must exist and the file must not: an existing file is never
    /// overwritten.
    pub path: *const c_char,
    /// Passed to `on_status` as its first argument. Not interpreted.
    pub user_data: *mut c_void,
    /// Receives recording events, on the session's thread. May be NULL.
    pub on_status: ViewerRecordingStatusCallback,
}

/// The app's pointer, carried to the session thread and handed back.
#[derive(Clone, Copy)]
struct UserData(*mut c_void);

// SAFETY: never dereferenced here; the app promises its callback may use it
// from the session thread, as it does for the stream callbacks.
unsafe impl Send for UserData {}

/// A recording's callback and the pointer to give it.
type Callback = (
    unsafe extern "C" fn(*mut c_void, *const ViewerRecordingStatus),
    UserData,
);

/// A copy of a status that owns its strings.
#[derive(Clone)]
struct Snapshot {
    state: ViewerRecordingState,
    code: ViewerRecordingErrorCode,
    file_index: u32,
    path: Option<String>,
    message: Option<String>,
    bytes: u64,
    duration: Duration,
}

impl Snapshot {
    const IDLE: Snapshot = Snapshot {
        state: ViewerRecordingState::Idle,
        code: ViewerRecordingErrorCode::None,
        file_index: 0,
        path: None,
        message: None,
        bytes: 0,
        duration: Duration::ZERO,
    };
}

/// The C strings behind a `ViewerRecordingStatus`.
pub(crate) struct Texts {
    path: Option<CString>,
    message: Option<CString>,
}

fn c_string(text: &Option<String>) -> Option<CString> {
    text.as_ref()
        .map(|text| CString::new(text.replace('\0', "")).unwrap_or_default())
}

impl Snapshot {
    fn texts(&self) -> Texts {
        Texts {
            path: c_string(&self.path),
            message: c_string(&self.message),
        }
    }

    /// The C view of this snapshot, borrowing `texts`.
    fn view(&self, texts: &Texts) -> ViewerRecordingStatus {
        let pointer =
            |text: &Option<CString>| text.as_ref().map_or(std::ptr::null(), |t| t.as_ptr());
        ViewerRecordingStatus {
            state: self.state,
            error_code: self.code,
            file_index: self.file_index,
            path: pointer(&texts.path),
            message: pointer(&texts.message),
            bytes: self.bytes,
            duration_us: u64::try_from(self.duration.as_micros()).unwrap_or(u64::MAX),
        }
    }
}

/// Why a recording failed.
struct Problem {
    code: ViewerRecordingErrorCode,
    message: String,
}

impl Problem {
    fn of(error: &mkv::Error) -> Self {
        let code = match error {
            mkv::Error::Io(_) => ViewerRecordingErrorCode::Io,
            mkv::Error::InvalidConfig(_) => ViewerRecordingErrorCode::Unsupported,
            mkv::Error::InvalidFrame(_) => ViewerRecordingErrorCode::Other,
        };
        Self {
            code,
            message: error.to_string(),
        }
    }

    fn io(what: &str, path: &Path, error: &io::Error) -> Self {
        Self {
            code: ViewerRecordingErrorCode::Io,
            message: format!("{what} {}: {error}", path.display()),
        }
    }
}

/// The file being written.
struct Current {
    muxer: Muxer<File>,
    /// Another handle on the file, for its size.
    probe: File,
    path: PathBuf,
    index: u32,
    /// The parameters the file's track was made from.
    parameters: Parameters,
    /// The session time of the first picture, which is time 0 in the file.
    origin: Duration,
    /// The latest time written, in the file's time.
    end: Duration,
}

impl Current {
    fn snapshot(&self, state: ViewerRecordingState) -> Snapshot {
        Snapshot {
            state,
            code: ViewerRecordingErrorCode::None,
            file_index: self.index,
            path: Some(self.path.to_string_lossy().into_owned()),
            message: None,
            bytes: self.probe.metadata().map_or(0, |meta| meta.len()),
            duration: self.end,
        }
    }

    /// Completes the file: writes the last cluster and the Cues, and fills in
    /// the Segment size and Duration.
    fn finish(self, state: ViewerRecordingState) -> Result<Snapshot, (Problem, Snapshot)> {
        let mut snapshot = self.snapshot(state);
        match self.muxer.finish() {
            Ok(file) => {
                snapshot.bytes = file.metadata().map_or(snapshot.bytes, |meta| meta.len());
                Ok(snapshot)
            }
            Err(error) => {
                snapshot.state = ViewerRecordingState::Failed;
                Err((Problem::of(&error), snapshot))
            }
        }
    }
}

/// A recording that has been asked for.
struct Recording {
    base: PathBuf,
    callback: Option<Callback>,
    /// The file created at the start, until a keyframe gives it a track.
    pending: Option<(PathBuf, File)>,
    current: Option<Current>,
    /// How many files this recording has started.
    started: u32,
    /// The number the next rolled file's name gets.
    suffix: u32,
}

#[derive(Default)]
struct State {
    /// The session has ended: no more recordings.
    ended: bool,
    active: Option<Recording>,
    /// How the last recording ended.
    last: Option<Snapshot>,
}

/// The recording of one session, shared by the session thread and the app's.
#[derive(Default)]
pub(crate) struct Control {
    state: Mutex<State>,
    /// Set while the session thread runs a recording callback.
    in_callback: AtomicBool,
}

fn create(path: &Path) -> io::Result<File> {
    OpenOptions::new().write(true).create_new(true).open(path)
}

/// `camera.mkv` and 3 give `camera-3.mkv`.
fn numbered(base: &Path, number: u32) -> PathBuf {
    let stem = base.file_stem().unwrap_or_default().to_string_lossy();
    let name = match base.extension() {
        Some(extension) => format!("{stem}-{number}.{}", extension.to_string_lossy()),
        None => format!("{stem}-{number}"),
    };
    base.with_file_name(name)
}

impl Recording {
    /// Opens the next file: the one made at the start, or a new one.
    fn open(&mut self) -> Result<(PathBuf, File), Problem> {
        if let Some(pending) = self.pending.take() {
            return Ok(pending);
        }
        loop {
            self.suffix += 1;
            let path = numbered(&self.base, self.suffix);
            match create(&path) {
                Ok(file) => return Ok((path, file)),
                // A file left from before is never overwritten: use the next
                // number.
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => {
                    return Err(Problem::io(
                        "The recording file cannot be created:",
                        &path,
                        &error,
                    ));
                }
            }
        }
    }

    /// Starts a file with this keyframe, which has `parameters`.
    fn begin(
        &mut self,
        unit: &AccessUnit,
        pts: Duration,
        parameters: &Parameters,
    ) -> Result<Snapshot, (Problem, Option<PathBuf>)> {
        let (path, file) = self.open().map_err(|problem| (problem, None))?;
        let abandon = |problem: Problem| (problem, Some(path.clone()));
        let config = video_config(parameters).map_err(|error| abandon(Problem::of(&error)))?;
        let probe = file.try_clone().map_err(|error| {
            abandon(Problem::io(
                "The recording file cannot be used:",
                &path,
                &error,
            ))
        })?;
        let mut muxer =
            Muxer::new(file, Some(config), None).map_err(|error| abandon(Problem::of(&error)))?;
        muxer
            .write_video(Duration::ZERO, true, &unit.data)
            .map_err(|error| abandon(Problem::of(&error)))?;
        let current = Current {
            muxer,
            probe,
            path,
            index: self.started,
            parameters: parameters.clone(),
            origin: pts,
            end: Duration::ZERO,
        };
        self.started += 1;
        let snapshot = current.snapshot(ViewerRecordingState::Recording);
        self.current = Some(current);
        Ok(snapshot)
    }
}

impl State {
    /// Ends the active recording with an error, keeping what was written.
    fn fail(&mut self, problem: Problem, mut at: Snapshot, events: &mut Vec<Snapshot>) {
        at.state = ViewerRecordingState::Failed;
        at.code = problem.code;
        at.message = Some(problem.message);
        self.active = None;
        self.last = Some(at.clone());
        events.push(at);
    }

    /// Writes one picture of the session, and reports what that changed.
    fn feed(
        &mut self,
        unit: &AccessUnit,
        pts: Duration,
        parameters: Option<&Parameters>,
    ) -> Vec<Snapshot> {
        let mut events = Vec::new();
        let Some(recording) = self.active.as_mut() else {
            return events;
        };

        let changed = recording.current.as_ref().is_some_and(|current| {
            unit.keyframe && parameters.is_some_and(|parameters| *parameters != current.parameters)
        });
        if changed && let Some(current) = recording.current.take() {
            match current.finish(ViewerRecordingState::FileFinished) {
                Ok(finished) => events.push(finished),
                Err((problem, at)) => {
                    self.fail(problem, at, &mut events);
                    return events;
                }
            }
        }

        let Some(recording) = self.active.as_mut() else {
            return events;
        };
        let Some(current) = recording.current.as_mut() else {
            // Waiting for the first picture of a file: a keyframe, with the
            // parameters its track is made from.
            let Some(parameters) = parameters.filter(|_| unit.keyframe) else {
                return events;
            };
            match recording.begin(unit, pts, parameters) {
                Ok(started) => events.push(started),
                Err((problem, path)) => {
                    // Nothing was written to a file that failed to begin.
                    if let Some(path) = &path {
                        let _ = fs::remove_file(path);
                    }
                    let at = Snapshot {
                        path: path.map(|path| path.to_string_lossy().into_owned()),
                        file_index: recording.started,
                        ..Snapshot::IDLE
                    };
                    self.fail(problem, at, &mut events);
                }
            }
            return events;
        };

        let time = pts.saturating_sub(current.origin);
        match current.muxer.write_video(time, unit.keyframe, &unit.data) {
            Ok(()) => current.end = current.end.max(time),
            Err(error) => {
                let problem = Problem::of(&error);
                let mut at = current.snapshot(ViewerRecordingState::Failed);
                // A picture the file cannot take leaves the destination
                // fine, so the file is completed. After a failed write it is in
                // an unknown state: keep it as it is, readable up to the last
                // complete cluster.
                if problem.code != ViewerRecordingErrorCode::Io
                    && let Some(current) = recording.current.take()
                {
                    at = match current.finish(ViewerRecordingState::Failed) {
                        Ok(finished) | Err((_, finished)) => finished,
                    };
                }
                self.fail(problem, at, &mut events);
            }
        }
        events
    }

    /// Ends the active recording the way the app asked, or because the session
    /// ended. Returns what happened.
    fn finish(&mut self) -> Option<Snapshot> {
        let mut recording = self.active.take()?;
        let snapshot = if let Some(current) = recording.current.take() {
            match current.finish(ViewerRecordingState::Stopped) {
                Ok(snapshot) => snapshot,
                Err((problem, mut at)) => {
                    at.code = problem.code;
                    at.message = Some(problem.message);
                    at
                }
            }
        } else {
            // No keyframe came: there is nothing to keep.
            let path = recording.pending.take().map(|(path, _)| path);
            if let Some(path) = &path {
                let _ = fs::remove_file(path);
            }
            Snapshot {
                state: ViewerRecordingState::Stopped,
                path: path.map(|path| path.to_string_lossy().into_owned()),
                ..Snapshot::IDLE
            }
        };
        self.last = Some(snapshot.clone());
        Some(snapshot)
    }

    fn snapshot(&self) -> Snapshot {
        match &self.active {
            Some(Recording {
                current: Some(current),
                ..
            }) => current.snapshot(ViewerRecordingState::Recording),
            Some(recording) => Snapshot {
                state: ViewerRecordingState::Waiting,
                path: recording
                    .pending
                    .as_ref()
                    .map(|(path, _)| path.to_string_lossy().into_owned()),
                ..Snapshot::IDLE
            },
            None => self.last.clone().unwrap_or(Snapshot::IDLE),
        }
    }
}

impl Control {
    fn lock(&self) -> MutexGuard<'_, State> {
        // A panic on the session thread leaves the state usable: the worst case
        // is a recording that ends in a failure on the next write.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs the recording's callback for each event, if `deliver`. Called with
    /// the lock held, which is what keeps callbacks from running after
    /// `viewer_stream_stop_recording` returns.
    fn emit(&self, callback: Option<Callback>, events: &[Snapshot], deliver: &dyn Fn() -> bool) {
        let Some((callback, user_data)) = callback else {
            return;
        };
        self.in_callback.store(true, Ordering::Release);
        for event in events {
            // An earlier event's callback may have freed the stream.
            if !deliver() {
                break;
            }
            let texts = event.texts();
            let status = event.view(&texts);
            // SAFETY: the app registered the callback to be called with its
            // own `user_data` and a status, from the session thread.
            unsafe { callback(user_data.0, &status) };
        }
        self.in_callback.store(false, Ordering::Release);
    }

    /// Writes a picture of the session if recording. Called on the session
    /// thread after the frame callback. `deliver` is false once the app freed
    /// the handle from one of its own callbacks.
    pub(crate) fn feed(
        &self,
        unit: &AccessUnit,
        pts: Duration,
        parameters: Option<&Parameters>,
        deliver: &dyn Fn() -> bool,
    ) {
        let mut state = self.lock();
        if state.active.is_none() {
            return;
        }
        let callback = state
            .active
            .as_ref()
            .and_then(|recording| recording.callback);
        let events = state.feed(unit, pts, parameters);
        self.emit(callback, &events, deliver);
    }

    /// Ends a recording that is still going when the session ends, and refuses
    /// new ones. Called on the session thread, last before the stopped status.
    pub(crate) fn end_session(&self, deliver: &dyn Fn() -> bool) {
        let mut state = self.lock();
        state.ended = true;
        let callback = state
            .active
            .as_ref()
            .and_then(|recording| recording.callback);
        if let Some(snapshot) = state.finish() {
            self.emit(callback, &[snapshot], deliver);
        }
    }

    /// Whether the caller is a recording callback, which must not call in.
    fn refuses(&self, stream: &ViewerStream) -> bool {
        thread::current().id() == stream.session_thread()
            && self.in_callback.load(Ordering::Acquire)
    }
}

const FROM_CALLBACK: &str = "a recording callback cannot control its own recording";

fn fail(status: ViewerStatus, message: impl Into<String>) -> Failure<String> {
    Failure(status, message.into())
}

/// Starts recording a session to a Matroska file.
///
/// The file is created now (so a path that cannot be used fails this call),
/// and the first picture is written at the next keyframe that comes with codec
/// parameters, which may be some seconds away; the recording event with the
/// state `VIEWER_RECORDING_STATE_RECORDING` says it happened. Pictures are
/// copied into the file as they are, without decoding. The file starts at time
/// 0 whatever the stream's `pts_us` is. The recording goes on across
/// reconnects, and into a new file if the camera changes its codec parameters.
///
/// A session records one file at a time. Fails with `VIEWER_STATUS_FAILED`
/// when a recording is already active, when the session has ended, or when
/// the file cannot be created or already exists, and with
/// `VIEWER_STATUS_INVALID_ARGUMENT` for a path that is empty or not UTF-8, or
/// when called from a recording callback. The message is in
/// `viewer_last_error()`.
///
/// # Safety
///
/// `stream` must be NULL or a live handle from `viewer_stream_start`, `config`
/// must be NULL or point to a valid struct whose `path` is a NUL-terminated
/// string, and the callback and `user_data` must stay usable until
/// `viewer_stream_stop_recording`, `viewer_stream_stop` or
/// `viewer_stream_free` returns.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn viewer_stream_start_recording(
    stream: *mut ViewerStream,
    config: *const ViewerRecordingConfig,
) -> ViewerStatus {
    guard(|| {
        // SAFETY: the caller guarantees a non-null `stream` is a live handle.
        let stream = unsafe { stream.as_mut() }
            .ok_or_else(|| fail(ViewerStatus::NullPointer, "stream is NULL"))?;
        // SAFETY: the caller guarantees a non-null `config` is a valid struct.
        let config = unsafe { config.as_ref() }
            .ok_or_else(|| fail(ViewerStatus::NullPointer, "config is NULL"))?;
        if config.path.is_null() {
            return Err(fail(ViewerStatus::NullPointer, "config.path is NULL"));
        }
        let control = stream.control();
        if control.refuses(stream) {
            return Err(fail(ViewerStatus::InvalidArgument, FROM_CALLBACK));
        }
        // SAFETY: non-null and NUL-terminated, by the caller's promise.
        let path = unsafe { CStr::from_ptr(config.path) }
            .to_str()
            .map_err(|_| {
                fail(
                    ViewerStatus::InvalidArgument,
                    "config.path is not valid UTF-8",
                )
            })?;
        if path.is_empty() {
            return Err(fail(ViewerStatus::InvalidArgument, "config.path is empty"));
        }
        let path = PathBuf::from(path);

        let mut state = control.lock();
        if state.ended {
            return Err(fail(ViewerStatus::Failed, "the stream session has ended"));
        }
        if state.active.is_some() {
            return Err(fail(ViewerStatus::Failed, "a recording is already active"));
        }
        let file = create(&path).map_err(|error| {
            fail(
                ViewerStatus::Failed,
                format!(
                    "The recording file cannot be created: {}: {error}",
                    path.display()
                ),
            )
        })?;
        state.active = Some(Recording {
            base: path.clone(),
            callback: config
                .on_status
                .map(|callback| (callback, UserData(config.user_data))),
            pending: Some((path, file)),
            current: None,
            started: 0,
            suffix: 0,
        });
        state.last = None;
        Ok(())
    })
}

/// Stops recording, synchronously: when this returns the file is complete
/// (its Segment size, Duration and Cues are written, unless the recording had
/// already failed with an I/O error) and no recording callback runs again. A recording that never got its first keyframe leaves no file.
/// No event is delivered for it; the outcome is in `*out`.
///
/// `out` may be NULL. Otherwise, on success, it receives the final status of
/// the last file, with the state `VIEWER_RECORDING_STATE_STOPPED`, or
/// `VIEWER_RECORDING_STATE_FAILED` if the recording had already ended with an
/// error. Its strings are valid until the next recording call on this handle,
/// or until the handle is freed. Stopping when nothing is recording is not an
/// error: `*out` then describes how the last recording ended, or is idle.
///
/// Fails with `VIEWER_STATUS_FAILED`, with the message in
/// `viewer_last_error()`, when the file could not be completed (the recording
/// is over, and `viewer_stream_recording_status` describes the failure), and
/// with `VIEWER_STATUS_INVALID_ARGUMENT` when called from a recording
/// callback. Do not call it from a thread a recording callback is waiting on.
///
/// # Safety
///
/// `stream` must be NULL or a live handle from `viewer_stream_start`, and
/// `out` must be NULL or point to memory valid for writing one
/// `ViewerRecordingStatus`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn viewer_stream_stop_recording(
    stream: *mut ViewerStream,
    out: *mut ViewerRecordingStatus,
) -> ViewerStatus {
    guard(|| {
        // SAFETY: the caller guarantees a non-null `stream` is a live handle.
        let stream = unsafe { stream.as_mut() }
            .ok_or_else(|| fail(ViewerStatus::NullPointer, "stream is NULL"))?;
        let control = stream.control();
        if control.refuses(stream) {
            return Err(fail(ViewerStatus::InvalidArgument, FROM_CALLBACK));
        }
        let (snapshot, finished) = {
            let mut state = control.lock();
            let finished = state.finish();
            (state.snapshot(), finished)
        };
        if let Some(finished) = &finished
            && let Some(message) = &finished.message
        {
            return Err(fail(ViewerStatus::Failed, message.clone()));
        }
        // SAFETY: `out` is NULL or writable, by the caller's promise.
        unsafe { publish(stream, out, snapshot) };
        Ok(())
    })
}

/// Reads where the recording is: the active one, or how the last one ended
/// (`VIEWER_RECORDING_STATE_STOPPED` or `_FAILED`), or idle if none was
/// started. Poll it for the size and length so far.
///
/// The strings in `*out` are valid until the next recording call on this
/// handle, or until the handle is freed. Fails with
/// `VIEWER_STATUS_INVALID_ARGUMENT` when called from a recording callback.
///
/// # Safety
///
/// `stream` must be NULL or a live handle from `viewer_stream_start`, and
/// `out` must be NULL or point to memory valid for writing one
/// `ViewerRecordingStatus`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn viewer_stream_recording_status(
    stream: *mut ViewerStream,
    out: *mut ViewerRecordingStatus,
) -> ViewerStatus {
    guard(|| {
        // SAFETY: the caller guarantees a non-null `stream` is a live handle.
        let stream = unsafe { stream.as_mut() }
            .ok_or_else(|| fail(ViewerStatus::NullPointer, "stream is NULL"))?;
        if out.is_null() {
            return Err(fail(ViewerStatus::NullPointer, "out is NULL"));
        }
        let control = stream.control();
        if control.refuses(stream) {
            return Err(fail(ViewerStatus::InvalidArgument, FROM_CALLBACK));
        }
        let snapshot = control.lock().snapshot();
        // SAFETY: `out` is non-null and writable.
        unsafe { publish(stream, out, snapshot) };
        Ok(())
    })
}

/// Writes `snapshot` to `out` (unless NULL), keeping its strings on the handle.
///
/// # Safety
///
/// `out` must be NULL or writable.
unsafe fn publish(stream: &mut ViewerStream, out: *mut ViewerRecordingStatus, snapshot: Snapshot) {
    if out.is_null() {
        return;
    }
    let texts = stream.keep_texts(snapshot.texts());
    // SAFETY: as the caller promises.
    unsafe { out.write(snapshot.view(texts)) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rolled_files_are_numbered_before_the_extension() {
        assert_eq!(
            numbered(Path::new("/x/camera.mkv"), 3),
            PathBuf::from("/x/camera-3.mkv")
        );
        assert_eq!(
            numbered(Path::new("/x/camera"), 1),
            PathBuf::from("/x/camera-1")
        );
    }
}
