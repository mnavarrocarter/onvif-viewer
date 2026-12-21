//! Records a synthetic camera through the exported recording functions, as a
//! native app does, and checks the Matroska files they produce: structurally
//! with a small reader of our own, and end to end with FFmpeg when it is
//! installed. The camera is in `tests/camera`.

mod camera;

use std::ffi::{CStr, CString, c_void};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use camera::{Camera, PICTURE_US, PICTURES, Plan};
use viewer_ffi::*;

const WAIT: Duration = Duration::from_secs(15);

/// A recording status copied out of its borrowed strings.
#[derive(Clone, Debug)]
struct Seen {
    state: ViewerRecordingState,
    code: ViewerRecordingErrorCode,
    file_index: u32,
    path: Option<String>,
    message: Option<String>,
    bytes: u64,
    duration_us: u64,
}

fn text(pointer: *const std::ffi::c_char) -> Option<String> {
    // SAFETY: a non-null string from the library is NUL-terminated.
    (!pointer.is_null()).then(|| {
        unsafe { CStr::from_ptr(pointer) }
            .to_str()
            .unwrap()
            .to_owned()
    })
}

fn seen(status: &ViewerRecordingStatus) -> Seen {
    Seen {
        state: status.state,
        code: status.error_code,
        file_index: status.file_index,
        path: text(status.path),
        message: text(status.message),
        bytes: status.bytes,
        duration_us: status.duration_us,
    }
}

fn blank() -> ViewerRecordingStatus {
    ViewerRecordingStatus {
        state: ViewerRecordingState::Idle,
        error_code: ViewerRecordingErrorCode::None,
        file_index: 0,
        path: ptr::null(),
        message: ptr::null(),
        bytes: 0,
        duration_us: 0,
    }
}

#[derive(Clone, Debug)]
enum Entry {
    Recording(Seen),
    Stream(ViewerStreamState),
}

/// What the callbacks saw.
#[derive(Default)]
struct Log {
    entries: Mutex<Vec<Entry>>,
    changed: Condvar,
    frames: AtomicUsize,
    /// Set once the stream call that must silence every callback has returned.
    closed: AtomicBool,
    /// Set once `viewer_stream_stop_recording` has returned: no recording
    /// callback may run after that.
    recording_closed: AtomicBool,
    late: AtomicUsize,
    stream: AtomicPtr<ViewerStream>,
    /// What each recording call got when a recording callback made it, as a
    /// `ViewerStatus`: stop, status, start.
    from_callback: Mutex<Vec<ViewerStatus>>,
    call_back: AtomicBool,
}

impl Log {
    fn push(&self, entry: Entry) {
        let recording = matches!(entry, Entry::Recording(_));
        if self.closed.load(Ordering::SeqCst)
            || (recording && self.recording_closed.load(Ordering::SeqCst))
        {
            self.late.fetch_add(1, Ordering::SeqCst);
        }
        self.entries.lock().unwrap().push(entry);
        self.changed.notify_all();
    }

    fn entries(&self) -> Vec<Entry> {
        self.entries.lock().unwrap().clone()
    }

    fn recording_events(&self) -> Vec<Seen> {
        self.entries()
            .into_iter()
            .filter_map(|entry| match entry {
                Entry::Recording(seen) => Some(seen),
                Entry::Stream(_) => None,
            })
            .collect()
    }

    fn wait_for(&self, what: &str, done: impl Fn(&[Entry]) -> bool) -> Vec<Entry> {
        let deadline = Instant::now() + WAIT;
        let mut entries = self.entries.lock().unwrap();
        while !done(&entries) {
            let left = deadline
                .checked_duration_since(Instant::now())
                .unwrap_or_else(|| panic!("timed out waiting for {what}; saw {entries:#?}"));
            entries = self.changed.wait_timeout(entries, left).unwrap().0;
        }
        entries.clone()
    }
}

fn log(user_data: *mut c_void) -> &'static Log {
    // SAFETY: the tests keep the `Arc<Log>` alive until the session is gone.
    unsafe { &*(user_data as *const Log) }
}

unsafe extern "C" fn on_frame(user_data: *mut c_void, _: *const ViewerFrame) {
    log(user_data).frames.fetch_add(1, Ordering::SeqCst);
}

unsafe extern "C" fn on_status(user_data: *mut c_void, status: *const ViewerStreamStatus) {
    // SAFETY: valid for the duration of the call.
    log(user_data).push(Entry::Stream(unsafe { &*status }.state));
}

unsafe extern "C" fn on_recording(user_data: *mut c_void, status: *const ViewerRecordingStatus) {
    let log = log(user_data);
    // SAFETY: valid for the duration of the call.
    log.push(Entry::Recording(seen(unsafe { &*status })));
    if log.call_back.swap(false, Ordering::SeqCst) {
        let stream = log.stream.load(Ordering::SeqCst);
        let mut out = blank();
        let path = CString::new("never-created.mkv").unwrap();
        let config = ViewerRecordingConfig {
            path: path.as_ptr(),
            user_data: ptr::null_mut(),
            on_status: None,
        };
        // SAFETY: the handle is live; the library must refuse all of these.
        let results = unsafe {
            [
                viewer_stream_stop_recording(stream, &mut out),
                viewer_stream_recording_status(stream, &mut out),
                viewer_stream_start_recording(stream, &config),
            ]
        };
        *log.from_callback.lock().unwrap() = results.to_vec();
        // Under the lock the waiter checks with, so the wake-up is not lost.
        let _entries = log.entries.lock().unwrap();
        log.changed.notify_all();
    }
}

struct Session {
    stream: *mut ViewerStream,
    log: Arc<Log>,
    gone: bool,
}

impl Session {
    fn start(url: &str) -> Self {
        let log = Arc::new(Log::default());
        let url = CString::new(url).unwrap();
        let config = ViewerStreamConfig {
            url: url.as_ptr(),
            username: ptr::null(),
            password: ptr::null(),
        };
        let callbacks = ViewerStreamCallbacks {
            user_data: Arc::as_ptr(&log) as *mut c_void,
            on_parameters: None,
            on_frame: Some(on_frame),
            on_status: Some(on_status),
        };
        let mut stream = ptr::null_mut();
        // SAFETY: the structs and strings are valid and `stream` is writable.
        let status = unsafe { viewer_stream_start(&config, &callbacks, &mut stream) };
        assert_eq!(status, ViewerStatus::Ok);
        log.stream.store(stream, Ordering::SeqCst);
        Self {
            stream,
            log,
            gone: false,
        }
    }

    fn start_recording(&self, path: &Path) -> ViewerStatus {
        let path = CString::new(path.to_str().unwrap()).unwrap();
        let config = ViewerRecordingConfig {
            path: path.as_ptr(),
            user_data: Arc::as_ptr(&self.log) as *mut c_void,
            on_status: Some(on_recording),
        };
        // SAFETY: the handle is live and the struct and path are valid.
        unsafe { viewer_stream_start_recording(self.stream, &config) }
    }

    fn stop_recording(&self) -> (ViewerStatus, Seen) {
        let mut out = blank();
        // SAFETY: the handle is live and `out` is writable.
        let status = unsafe { viewer_stream_stop_recording(self.stream, &mut out) };
        self.log.recording_closed.store(true, Ordering::SeqCst);
        (status, seen(&out))
    }

    fn status(&self) -> Seen {
        let mut out = blank();
        // SAFETY: the handle is live and `out` is writable.
        let status = unsafe { viewer_stream_recording_status(self.stream, &mut out) };
        assert_eq!(status, ViewerStatus::Ok);
        seen(&out)
    }

    fn wait_for_status(&self, what: &str, done: impl Fn(&Seen) -> bool) -> Seen {
        let deadline = Instant::now() + WAIT;
        loop {
            let status = self.status();
            if done(&status) {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}: {status:?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn wait_for_frames(&self, count: usize) {
        let deadline = Instant::now() + WAIT;
        while self.log.frames.load(Ordering::SeqCst) < count {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {count} frames"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn stop(&mut self) {
        // SAFETY: the handle is live.
        assert_eq!(unsafe { viewer_stream_stop(self.stream) }, ViewerStatus::Ok);
        self.log.closed.store(true, Ordering::SeqCst);
    }

    fn free(&mut self) {
        // SAFETY: the handle is live and freed once.
        unsafe { viewer_stream_free(self.stream) };
        self.gone = true;
        self.log.closed.store(true, Ordering::SeqCst);
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if !self.gone {
            self.free();
        }
    }
}

// ---- A reader of the files, to check them without trusting the writer ----

const SEGMENT: u32 = 0x1853_8067;
const SEEK_HEAD: u32 = 0x114D_9B74;
const SEEK: u32 = 0x4DBB;
const SEEK_ID: u32 = 0x53AB;
const SEEK_POSITION: u32 = 0x53AC;
const INFO: u32 = 0x1549_A966;
const DURATION: u32 = 0x4489;
const TRACKS: u32 = 0x1654_AE6B;
const TRACK_ENTRY: u32 = 0xAE;
const CODEC_ID: u32 = 0x86;
const CLUSTER: u32 = 0x1F43_B675;
const TIMECODE: u32 = 0xE7;
const SIMPLE_BLOCK: u32 = 0xA3;
const CUES: u32 = 0x1C53_BB6B;
const CUE_POINT: u32 = 0xBB;
const CUE_TRACK_POSITIONS: u32 = 0xB7;
const CUE_CLUSTER_POSITION: u32 = 0xF1;

struct Element<'a> {
    id: u32,
    /// Where its header starts in the parent's data.
    offset: usize,
    data: &'a [u8],
}

fn children(buffer: &[u8]) -> Vec<Element<'_>> {
    let mut elements = Vec::new();
    let mut at = 0;
    while at < buffer.len() {
        let first = buffer[at];
        let id_len = first.leading_zeros() as usize + 1;
        let id = buffer[at..at + id_len]
            .iter()
            .fold(0_u32, |id, byte| (id << 8) | u32::from(*byte));
        let size_at = at + id_len;
        let size_len = buffer[size_at].leading_zeros() as usize + 1;
        let mut size = u64::from(buffer[size_at]) & ((1 << (8 - size_len)) - 1);
        for byte in &buffer[size_at + 1..size_at + size_len] {
            size = (size << 8) | u64::from(*byte);
        }
        let all_ones = size == (1 << (7 * size_len)) - 1;
        assert!(!all_ones, "element {id:x} has an unknown size");
        let start = size_at + size_len;
        let end = start + usize::try_from(size).unwrap();
        assert!(end <= buffer.len(), "element {id:x} runs past its parent");
        elements.push(Element {
            id,
            offset: at,
            data: &buffer[start..end],
        });
        at = end;
    }
    elements
}

fn unsigned(data: &[u8]) -> u64 {
    data.iter()
        .fold(0, |value, byte| (value << 8) | u64::from(*byte))
}

fn find<'a, 'b>(elements: &'b [Element<'a>], id: u32) -> &'b Element<'a> {
    elements
        .iter()
        .find(|element| element.id == id)
        .unwrap_or_else(|| panic!("element {id:x} is missing"))
}

/// What the structure of a finished file says.
#[derive(Debug)]
struct Mkv {
    codec_id: String,
    duration_ms: f64,
    /// (track, absolute time in ms, keyframe), in file order.
    blocks: Vec<(u8, i64, bool)>,
    cues: usize,
}

/// Checks that the file is a complete Matroska file, as `Muxer::finish` leaves
/// it, and reads what the checks below need.
fn read_mkv(path: &Path) -> Mkv {
    let file = std::fs::read(path).unwrap();
    let top = children(&file);
    assert_eq!(top.len(), 2, "an EBML header and one Segment");
    assert_eq!(top[0].id, 0x1A45_DFA3);
    assert_eq!(top[1].id, SEGMENT);
    // The Segment size was patched in: it covers the rest of the file.
    let segment = top[1].data;
    let segment_start = file.len() - segment.len();
    let parts = children(segment);

    let info = children(find(&parts, INFO).data);
    let duration = find(&info, DURATION).data;
    assert_eq!(duration.len(), 8, "Duration is a 64-bit float");
    let duration_ms = f64::from_be_bytes(duration.try_into().unwrap());

    let tracks = children(find(&parts, TRACKS).data);
    let entry = children(find(&tracks, TRACK_ENTRY).data);
    let codec_id = String::from_utf8(find(&entry, CODEC_ID).data.to_vec()).unwrap();

    // The SeekHead points at the Cues.
    let cues = find(&parts, CUES);
    assert_eq!(parts.last().unwrap().id, CUES, "the Cues end the file");
    let seeks = children(find(&parts, SEEK_HEAD).data);
    let to_cues = seeks
        .iter()
        .filter(|seek| seek.id == SEEK)
        .map(|seek| children(seek.data))
        .find(|fields| unsigned(find(fields, SEEK_ID).data) == u64::from(CUES))
        .expect("the SeekHead has a Cues entry");
    assert_eq!(
        unsigned(find(&to_cues, SEEK_POSITION).data),
        cues.offset as u64
    );
    let points: Vec<_> = children(cues.data)
        .into_iter()
        .filter(|point| point.id == CUE_POINT)
        .collect();
    assert!(!points.is_empty());
    let mut last_cue = 0;
    for point in &points {
        let fields = children(point.data);
        let positions = children(find(&fields, CUE_TRACK_POSITIONS).data);
        let cluster =
            usize::try_from(unsigned(find(&positions, CUE_CLUSTER_POSITION).data)).unwrap();
        // A cue points at the start of a Cluster.
        assert_eq!(segment[cluster..cluster + 4], [0x1F, 0x43, 0xB6, 0x75]);
        assert!(cluster >= last_cue);
        last_cue = cluster;
    }

    let mut blocks = Vec::new();
    for cluster in parts.iter().filter(|part| part.id == CLUSTER) {
        let fields = children(cluster.data);
        let timecode = i64::try_from(unsigned(find(&fields, TIMECODE).data)).unwrap();
        for block in fields.iter().filter(|field| field.id == SIMPLE_BLOCK) {
            let track = block.data[0] & 0x7F;
            let offset = i64::from(i16::from_be_bytes([block.data[1], block.data[2]]));
            blocks.push((track, timecode + offset, block.data[3] & 0x80 != 0));
        }
    }
    let _ = segment_start;
    Mkv {
        codec_id,
        duration_ms,
        blocks,
        cues: points.len(),
    }
}

/// Decodes the file with FFmpeg, if it is installed, and returns how many
/// pictures it decoded.
fn decode(path: &Path) -> Option<usize> {
    let probe = Command::new("ffprobe")
        .args(["-v", "error", "-count_frames", "-select_streams", "v:0"])
        .args(["-show_entries", "stream=nb_read_frames", "-of", "csv=p=0"])
        .arg(path)
        .output()
        .ok()?;
    assert!(probe.status.success(), "ffprobe: {probe:?}");
    let decoded = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(path)
        .args(["-f", "null", "-"])
        .output()
        .ok()?;
    assert!(decoded.status.success(), "ffmpeg: {decoded:?}");
    assert!(
        decoded.stderr.is_empty(),
        "ffmpeg complained: {}",
        String::from_utf8_lossy(&decoded.stderr)
    );
    Some(
        String::from_utf8(probe.stdout)
            .unwrap()
            .trim()
            .parse()
            .unwrap(),
    )
}

fn assert_valid(path: &Path, codec_id: &str, pictures: usize) -> Mkv {
    let mkv = read_mkv(path);
    assert_eq!(mkv.codec_id, codec_id);
    assert_eq!(mkv.blocks.len(), pictures);
    assert!(mkv.cues >= 1);
    // The first picture is a keyframe, at time 0, and every block is video.
    assert_eq!(mkv.blocks[0], (1, 0, true));
    assert!(mkv.blocks.iter().all(|block| block.0 == 1));
    let last = mkv.blocks.iter().map(|block| block.1).max().unwrap();
    assert_eq!(mkv.duration_ms, last as f64);
    match decode(path) {
        Some(decoded) => assert_eq!(decoded, pictures),
        None => eprintln!("ffmpeg is not installed: skipping the decode check"),
    }
    mkv
}

fn folder() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

fn files(folder: &Path) -> Vec<PathBuf> {
    let mut files: Vec<_> = std::fs::read_dir(folder)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    files.sort();
    files
}

// ---- Tests ----

#[test]
fn records_a_session_into_a_complete_file() {
    let camera = Camera::start(&[Plan::Endless], None);
    let dir = folder();
    let path = dir.path().join("camera.mkv");
    let mut session = Session::start(&camera.url);
    assert_eq!(session.status().state, ViewerRecordingState::Idle);
    assert_eq!(session.start_recording(&path), ViewerStatus::Ok);
    assert!(viewer_last_error().is_null());
    assert!(path.exists(), "the file exists as soon as the call returns");

    // Three seconds of video, which is more than one pass of the capture and
    // more than one cluster.
    let running = session.wait_for_status("three seconds", |status| {
        status.state == ViewerRecordingState::Recording && status.duration_us >= 3_000_000
    });
    assert_eq!(running.path.as_deref(), path.to_str());
    assert_eq!(running.file_index, 0);
    assert!(running.bytes > 0);

    let (status, stopped) = session.stop_recording();
    assert_eq!(status, ViewerStatus::Ok);
    assert!(viewer_last_error().is_null());
    assert_eq!(stopped.state, ViewerRecordingState::Stopped);
    assert_eq!(stopped.code, ViewerRecordingErrorCode::None);
    assert_eq!(stopped.path.as_deref(), path.to_str());
    assert_eq!(stopped.bytes, std::fs::metadata(&path).unwrap().len());
    assert!(stopped.duration_us >= running.duration_us);

    // The only event is the first picture; stopping sends none.
    let events = session.log.recording_events();
    assert_eq!(events.len(), 1, "{events:#?}");
    assert_eq!(events[0].state, ViewerRecordingState::Recording);
    assert_eq!(events[0].duration_us, 0);
    assert!(events[0].bytes > 0, "the headers are written");

    // The pictures went in as the session timeline had them, from 0.
    let mkv = assert_valid(&path, "V_MPEG4/ISO/AVC", mkv_pictures(&path));
    assert!(mkv.blocks.len() > PICTURES);
    for (index, block) in mkv.blocks.iter().enumerate() {
        assert_eq!(block.1, index as i64 * PICTURE_US / 1000, "block {index}");
        assert_eq!(block.2, index % 10 == 0, "block {index}");
    }
    assert_eq!(
        stopped.duration_us as i64,
        (mkv.blocks.len() as i64 - 1) * PICTURE_US
    );

    // Nothing more is written, and no callback runs, while the session goes on.
    let size = std::fs::metadata(&path).unwrap().len();
    let frames = session.log.frames.load(Ordering::SeqCst);
    session.wait_for_frames(frames + 10);
    assert_eq!(std::fs::metadata(&path).unwrap().len(), size);
    assert_eq!(session.status().state, ViewerRecordingState::Stopped);
    // Stopping again is fine, and says how it ended.
    let (status, again) = session.stop_recording();
    assert_eq!(status, ViewerStatus::Ok);
    assert_eq!(again.state, ViewerRecordingState::Stopped);
    session.stop();
    assert_eq!(session.log.late.load(Ordering::SeqCst), 0);
    assert_eq!(session.log.recording_events().len(), 1);
}

fn mkv_pictures(path: &Path) -> usize {
    read_mkv(path).blocks.len()
}

#[test]
fn stopping_the_session_finishes_the_recording_before_the_last_event() {
    let camera = Camera::start(&[Plan::Endless], None);
    let dir = folder();
    let path = dir.path().join("camera.mkv");
    let mut session = Session::start(&camera.url);
    assert_eq!(session.start_recording(&path), ViewerStatus::Ok);
    session.wait_for_status("some video", |status| status.duration_us >= 1_000_000);
    session.stop();
    assert_eq!(session.log.late.load(Ordering::SeqCst), 0);

    // The file is whole, and the app was told so before the session ended.
    assert_valid(&path, "V_MPEG4/ISO/AVC", mkv_pictures(&path));
    let entries = session.log.entries();
    let position = |wanted: &dyn Fn(&Entry) -> bool| entries.iter().position(wanted).unwrap();
    let finished = position(
        &|entry| matches!(entry, Entry::Recording(seen) if seen.state == ViewerRecordingState::Stopped),
    );
    let ended = position(&|entry| matches!(entry, Entry::Stream(ViewerStreamState::Stopped)));
    assert!(finished < ended, "{entries:#?}");
    let Entry::Recording(event) = &entries[finished] else {
        unreachable!()
    };
    assert_eq!(event.bytes, std::fs::metadata(&path).unwrap().len());
    assert_eq!(event.code, ViewerRecordingErrorCode::None);

    // The outcome stays available, and a recording cannot be started on a
    // session that is over.
    assert_eq!(session.status().state, ViewerRecordingState::Stopped);
    assert_eq!(
        session.start_recording(&dir.path().join("again.mkv")),
        ViewerStatus::Failed
    );
    assert!(!viewer_last_error().is_null());
    assert!(!dir.path().join("again.mkv").exists());
}

#[test]
fn freeing_the_session_finishes_the_recording() {
    let camera = Camera::start(&[Plan::Endless], None);
    let dir = folder();
    let path = dir.path().join("camera.mkv");
    let mut session = Session::start(&camera.url);
    assert_eq!(session.start_recording(&path), ViewerStatus::Ok);
    session.wait_for_status("some video", |status| status.duration_us >= 1_000_000);
    session.free();
    assert_valid(&path, "V_MPEG4/ISO/AVC", mkv_pictures(&path));
    assert_eq!(session.log.late.load(Ordering::SeqCst), 0);
}

#[test]
fn the_same_file_goes_on_across_a_reconnect() {
    let camera = Camera::start(&[Plan::Stall, Plan::Burst], None);
    let dir = folder();
    let path = dir.path().join("camera.mkv");
    let mut session = Session::start(&camera.url);
    assert_eq!(session.start_recording(&path), ViewerStatus::Ok);
    // Two passes of the capture, a reconnect apart.
    session.wait_for_frames(2 * PICTURES);
    session.stop();
    assert!(camera.connections() >= 2);

    let frames = session.log.frames.load(Ordering::SeqCst);
    let mkv = assert_valid(&path, "V_MPEG4/ISO/AVC", frames);
    assert_eq!(files(dir.path()), [path]);
    // The second pass starts at a keyframe on the session timeline, which
    // moved on by at least the time the camera was away.
    let second = mkv.blocks[PICTURES];
    assert!(second.2);
    assert!(
        second.1 >= PICTURES as i64 * PICTURE_US / 1000,
        "{second:?}"
    );
    assert_eq!(session.log.recording_events().len(), 2);
}

#[test]
fn new_codec_parameters_go_into_a_new_file() {
    // The camera comes back as H.265.
    let camera = Camera::start(&[Plan::Burst, Plan::BurstH265], None);
    let dir = folder();
    let path = dir.path().join("camera.mkv");
    let mut session = Session::start(&camera.url);
    assert_eq!(session.start_recording(&path), ViewerStatus::Ok);
    session.wait_for_frames(2 * PICTURES);
    session.stop();

    let second = dir.path().join("camera-1.mkv");
    let mut both = [path.clone(), second.clone()];
    both.sort();
    assert_eq!(files(dir.path()), both);
    assert_valid(&path, "V_MPEG4/ISO/AVC", PICTURES);
    // Time 0 again: each file starts at its own first picture.
    assert_valid(&second, "V_MPEGH/ISO/HEVC", PICTURES);

    let events = session.log.recording_events();
    let states: Vec<_> = events
        .iter()
        .map(|event| (event.state, event.file_index))
        .collect();
    assert_eq!(
        states,
        [
            (ViewerRecordingState::Recording, 0),
            (ViewerRecordingState::FileFinished, 0),
            (ViewerRecordingState::Recording, 1),
            (ViewerRecordingState::Stopped, 1),
        ],
        "{events:#?}"
    );
    assert_eq!(events[1].path.as_deref(), path.to_str());
    assert_eq!(events[1].bytes, std::fs::metadata(&path).unwrap().len());
    assert_eq!(events[2].path.as_deref(), second.to_str());
    assert_eq!(events[3].path.as_deref(), second.to_str());
    assert_eq!(events[3].bytes, std::fs::metadata(&second).unwrap().len());
}

#[test]
fn a_rolled_file_never_replaces_one_that_exists() {
    let camera = Camera::start(&[Plan::Burst, Plan::BurstH265], None);
    let dir = folder();
    let path = dir.path().join("camera.mkv");
    std::fs::write(dir.path().join("camera-1.mkv"), b"keep me").unwrap();
    let mut session = Session::start(&camera.url);
    assert_eq!(session.start_recording(&path), ViewerStatus::Ok);
    session.wait_for_frames(2 * PICTURES);
    session.stop();
    assert_eq!(
        std::fs::read(dir.path().join("camera-1.mkv")).unwrap(),
        b"keep me"
    );
    assert_valid(
        &dir.path().join("camera-2.mkv"),
        "V_MPEGH/ISO/HEVC",
        PICTURES,
    );
}

#[test]
fn start_checks_its_arguments_and_the_file() {
    let camera = Camera::start(&[Plan::Endless], None);
    let dir = folder();
    let session = Session::start(&camera.url);

    let missing = dir.path().join("no-such-folder").join("camera.mkv");
    assert_eq!(session.start_recording(&missing), ViewerStatus::Failed);
    let message = text(viewer_last_error()).unwrap();
    assert!(message.contains("no-such-folder"), "{message}");
    assert_eq!(session.status().state, ViewerRecordingState::Idle);

    // An existing file is never overwritten.
    let existing = dir.path().join("existing.mkv");
    std::fs::write(&existing, b"precious").unwrap();
    assert_eq!(session.start_recording(&existing), ViewerStatus::Failed);
    assert_eq!(std::fs::read(&existing).unwrap(), b"precious");

    assert_eq!(
        session.start_recording(Path::new("")),
        ViewerStatus::InvalidArgument
    );
    assert!(!viewer_last_error().is_null());

    // SAFETY: the pointer arguments below are NULL, which the functions
    // check; the config is valid.
    unsafe {
        let config = ViewerRecordingConfig {
            path: ptr::null(),
            user_data: ptr::null_mut(),
            on_status: None,
        };
        assert_eq!(
            viewer_stream_start_recording(session.stream, &config),
            ViewerStatus::NullPointer
        );
        assert_eq!(
            viewer_stream_start_recording(session.stream, ptr::null()),
            ViewerStatus::NullPointer
        );
        assert_eq!(
            viewer_stream_start_recording(ptr::null_mut(), &config),
            ViewerStatus::NullPointer
        );
        assert_eq!(
            viewer_stream_stop_recording(ptr::null_mut(), ptr::null_mut()),
            ViewerStatus::NullPointer
        );
        assert_eq!(
            viewer_stream_recording_status(session.stream, ptr::null_mut()),
            ViewerStatus::NullPointer
        );
        assert_eq!(
            viewer_stream_recording_status(ptr::null_mut(), ptr::null_mut()),
            ViewerStatus::NullPointer
        );
        // The out-parameter of stop is optional.
        assert_eq!(
            viewer_stream_stop_recording(session.stream, ptr::null_mut()),
            ViewerStatus::Ok
        );
    }

    // Only one recording at a time.
    let first = dir.path().join("first.mkv");
    assert_eq!(session.start_recording(&first), ViewerStatus::Ok);
    assert_eq!(
        session.start_recording(&dir.path().join("second.mkv")),
        ViewerStatus::Failed
    );
    assert!(!dir.path().join("second.mkv").exists());
    session.wait_for_status("a picture", |status| {
        status.state == ViewerRecordingState::Recording
    });
    assert_eq!(session.stop_recording().0, ViewerStatus::Ok);
    // And a new one can follow.
    let next = dir.path().join("next.mkv");
    assert_eq!(session.start_recording(&next), ViewerStatus::Ok);
    session.wait_for_status("a picture", |status| {
        status.state == ViewerRecordingState::Recording
    });
    assert_eq!(session.status().path.as_deref(), next.to_str());
    assert_eq!(session.stop_recording().0, ViewerStatus::Ok);
    assert_valid(&first, "V_MPEG4/ISO/AVC", mkv_pictures(&first));
    assert_valid(&next, "V_MPEG4/ISO/AVC", mkv_pictures(&next));
}

#[test]
fn a_recording_that_never_got_a_keyframe_leaves_no_file() {
    // A camera that never answers: nothing arrives to record.
    let camera = Camera::start(&[Plan::Silent], None);
    let dir = folder();
    let path = dir.path().join("camera.mkv");
    let mut session = Session::start(&camera.url);
    assert_eq!(session.start_recording(&path), ViewerStatus::Ok);
    let waiting = session.status();
    assert_eq!(waiting.state, ViewerRecordingState::Waiting);
    assert_eq!(waiting.path.as_deref(), path.to_str());
    assert_eq!(waiting.bytes, 0);

    let (status, stopped) = session.stop_recording();
    assert_eq!(status, ViewerStatus::Ok);
    assert_eq!(stopped.state, ViewerRecordingState::Stopped);
    assert_eq!(stopped.bytes, 0);
    assert!(!path.exists());

    // The same when the session ends while waiting.
    assert_eq!(session.start_recording(&path), ViewerStatus::Ok);
    session.free();
    assert!(!path.exists());
    // The session's end is the only event: the recording was over before it
    // began.
    let events = session.log.recording_events();
    assert_eq!(events.len(), 1, "{events:#?}");
    assert_eq!(events[0].state, ViewerRecordingState::Stopped);
    assert_eq!(events[0].bytes, 0);
}

#[test]
fn recording_callbacks_cannot_control_their_own_recording() {
    let camera = Camera::start(&[Plan::Endless], None);
    let dir = folder();
    let path = dir.path().join("camera.mkv");
    let session = Session::start(&camera.url);
    session.log.call_back.store(true, Ordering::SeqCst);
    assert_eq!(session.start_recording(&path), ViewerStatus::Ok);
    session.log.wait_for("the callback to call back", |_| {
        !session.log.from_callback.lock().unwrap().is_empty()
    });
    assert_eq!(
        *session.log.from_callback.lock().unwrap(),
        [ViewerStatus::InvalidArgument; 3]
    );
    // The refusals changed nothing: the recording goes on.
    session.wait_for_status("more video", |status| {
        status.state == ViewerRecordingState::Recording && status.duration_us >= 500_000
    });
    assert!(!dir.path().join("never-created.mkv").exists());
}

#[cfg(unix)]
#[test]
fn a_failure_ends_the_recording_but_not_the_session() {
    use std::os::unix::fs::PermissionsExt;

    let camera = Camera::start(&[Plan::Burst, Plan::BurstH265], None);
    let dir = folder();
    let path = dir.path().join("camera.mkv");
    // The roll to the next file will find the folder closed.
    let locked = std::fs::Permissions::from_mode(0o555);
    let open = std::fs::Permissions::from_mode(0o755);
    let mut session = Session::start(&camera.url);
    assert_eq!(session.start_recording(&path), ViewerStatus::Ok);
    std::fs::set_permissions(dir.path(), locked).unwrap();
    if std::fs::File::create(dir.path().join("probe")).is_ok() {
        // Running as root: permissions do not apply.
        std::fs::set_permissions(dir.path(), open).unwrap();
        eprintln!("permissions are not enforced here: skipping");
        return;
    }
    let failed = session.wait_for_status("the failure", |status| {
        status.state == ViewerRecordingState::Failed
    });
    assert_eq!(failed.code, ViewerRecordingErrorCode::Io);
    assert!(failed.message.as_deref().unwrap().contains("camera-1.mkv"));
    // The report is about the file that was not started.
    assert_eq!(failed.file_index, 1);

    // The first file was finished before the roll, and is whole.
    std::fs::set_permissions(dir.path(), open).unwrap();
    assert_valid(&path, "V_MPEG4/ISO/AVC", PICTURES);
    assert!(!dir.path().join("camera-1.mkv").exists());

    // The session carries on; stopping the recording reports how it ended and
    // a new one can start.
    let (status, ended) = session.stop_recording();
    assert_eq!(status, ViewerStatus::Ok);
    assert_eq!(ended.state, ViewerRecordingState::Failed);
    assert_eq!(
        session.start_recording(&dir.path().join("next.mkv")),
        ViewerStatus::Ok
    );
    session.stop();
    assert!(
        session
            .log
            .recording_events()
            .iter()
            .any(|event| event.state == ViewerRecordingState::Failed
                && event.code == ViewerRecordingErrorCode::Io)
    );
}
