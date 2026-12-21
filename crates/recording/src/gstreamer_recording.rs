//! The GStreamer recording path: an `rtspsrc` pipeline remuxed into Matroska
//! by `matroskamux`.

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, Receiver, Sender, TryRecvError},
    },
    thread,
    time::{Duration, Instant},
};

use gst::prelude::*;
use gstreamer as gst;

/// A recording is not watched live, so it can buffer generously: network
/// jitter then delays packets instead of losing them.
const RTSP_LATENCY_MS: u32 = 2000;
const STOP_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a stop waits for the camera side to pass end-of-stream on before
/// the muxer's tracks are ended directly.
const EOS_FALLBACK: Duration = Duration::from_secs(5);
/// Failed recordings smaller than this are removed. A Matroska header with no
/// media is a few hundred bytes, and a fraction of a second of video is not
/// worth keeping.
const MIN_RECORDING_BYTES: u64 = 4096;
/// How long a stop waits for tracks it released from the [`TrackGate`] to
/// bring a video keyframe before concluding that nothing was recorded.
const KEYFRAME_GRACE: Duration = Duration::from_millis(500);
const NOTHING_RECORDED: &str =
    "Nothing was recorded because no video or audio arrived from the camera.";
/// How long to wait for the camera's other tracks after the first one starts.
/// rtspsrc only reports "all tracks added" once every listed track has sent a
/// packet, and many cameras list an audio track they never send.
const TRACK_SETTLE: Duration = Duration::from_secs(2);

/// Parameters for a new local recording. They are only retained by its worker.
pub struct Request {
    pub uri: String,
    pub username: String,
    pub password: String,
    /// A new file for the recording; see [`validate_destination`]. It is
    /// removed again if the recording fails before saving usable media.
    pub destination: PathBuf,
}

/// State changes emitted by a recording worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Started,
    Finished,
    Failed(String),
}

enum Command {
    Stop,
}

/// A running recording controlled independently from a GTK window.
/// Dropping it stops the recording, like [`Recording::stop`].
pub struct Recording {
    commands: Sender<Command>,
}

impl Recording {
    /// Starts a dedicated GStreamer worker, which calls `on_event` on its
    /// own thread for each state change: [`Event::Started`] once the stream
    /// is active, then [`Event::Finished`] or [`Event::Failed`] as its last
    /// event. `on_event` is dropped after the last event, or without one if
    /// the worker panics.
    pub fn start(
        request: Request,
        on_event: impl Fn(Event) + Send + 'static,
    ) -> Result<Self, String> {
        let (commands_tx, commands_rx) = mpsc::channel();
        thread::Builder::new()
            .name("camera-recording".into())
            .spawn(move || worker(request, commands_rx, &on_event))
            .map_err(|error| format!("Could not start the recording worker: {error}"))?;
        Ok(Self {
            commands: commands_tx,
        })
    }

    /// Requests a clean stop. `Finished` means the container was finalized.
    pub fn stop(&self) {
        let _ = self.commands.send(Command::Stop);
    }
}

fn worker(request: Request, commands: Receiver<Command>, events: &dyn Fn(Event)) {
    events(match run(request, commands, events) {
        Ok(()) => Event::Finished,
        Err(message) => Event::Failed(message),
    });
}

fn run(
    request: Request,
    commands: Receiver<Command>,
    events: &dyn Fn(Event),
) -> Result<(), String> {
    gst::init().map_err(|_| "Could not initialize GStreamer for recording.".to_owned())?;
    let (pipeline, gate) = build_pipeline(&request, TRACK_SETTLE)?;
    record(&pipeline, &gate, &request.destination, commands, events)
}

/// Runs a built pipeline until the recording ends, then shuts it down so the
/// file is closed on every outcome. `Ok` means the container was finalized.
/// A failed recording that saved no usable media is removed, so its file
/// name can be used again.
fn record(
    pipeline: &gst::Pipeline,
    gate: &TrackGate,
    destination: &Path,
    commands: Receiver<Command>,
    events: &dyn Fn(Event),
) -> Result<(), String> {
    let result = drive(pipeline, gate, commands, events);
    let _ = pipeline.set_state(gst::State::Null);
    result.map_err(|failure| {
        // Only now is it known whether the file was kept.
        let removed = remove_if_empty(destination);
        match (failure.partial, removed) {
            (true, false) => format!(
                "{} The part recorded before the error was saved.",
                failure.message
            ),
            (true, true) => format!(
                "{} Nothing usable was recorded before the error, so the file was removed.",
                failure.message
            ),
            (false, _) => failure.message,
        }
    })
}

/// Why a recording ended without finalizing normally.
#[derive(Debug)]
struct Failure {
    message: String,
    /// The muxer was finished after a camera error, so the file may hold
    /// the part recorded before it.
    partial: bool,
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self {
            message,
            partial: false,
        }
    }
}

impl From<&str> for Failure {
    fn from(message: &str) -> Self {
        message.to_owned().into()
    }
}

fn drive(
    pipeline: &gst::Pipeline,
    gate: &TrackGate,
    commands: Receiver<Command>,
    events: &dyn Fn(Event),
) -> Result<(), Failure> {
    let bus = pipeline
        .bus()
        .ok_or_else(|| "Could not monitor the recording pipeline.".to_owned())?;
    let mux = pipeline
        .by_name("mux")
        .ok_or_else(|| "Could not configure the recording muxer.".to_owned())?;
    let sink = pipeline
        .by_name("sink")
        .ok_or_else(|| "Could not configure the recording destination.".to_owned())?;
    if pipeline.set_state(gst::State::Playing).is_err() {
        return Err(start_error(&bus).into());
    }

    let mut announced = false;
    let mut stopping_since = None;
    let mut eos_sent = false;
    let mut muxer_finished = false;
    // A camera-side error that is being recovered from by finishing the file.
    let mut failure: Option<String> = None;
    loop {
        match commands.try_recv() {
            Ok(Command::Stop) | Err(TryRecvError::Disconnected) if stopping_since.is_none() => {
                // Held tracks would also hold back EOS, so release them first.
                // Without any track, or before video reached its first
                // keyframe, the muxer has nothing to finalize, and the
                // pipeline would never start playing to pass EOS on. Held
                // tracks may still bring the keyframe, so they get a moment.
                let released = gate.is_open();
                if !gate.open() || (released && gate.awaiting_keyframe()) {
                    return Err(NOTHING_RECORDED.into());
                }
                stopping_since = Some(Instant::now());
            }
            Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) | Ok(_) => {}
        }
        // EOS lets matroskamux write its indexes before the file is closed.
        // It waits until the pipeline is playing: sending it while the sink
        // is still prerolling can deadlock, because the event holds the
        // pipeline's state lock that completing the preroll needs.
        if stopping_since.is_some() && announced && !eos_sent && !muxer_finished {
            // The result says whether a source accepted the event, and
            // rtspsrc answers false when its connection is already closing
            // even though the EOS went through. The camera side may also not
            // pass it on, so a stop is always completed by the EOS fallback
            // and timeout below, never by this result.
            let _ = pipeline.send_event(gst::event::Eos::new());
            eos_sent = true;
        }
        if let Some(since) = stopping_since {
            if !announced && gate.awaiting_keyframe() && since.elapsed() > KEYFRAME_GRACE {
                return Err(NOTHING_RECORDED.into());
            }
            // The camera side may never pass EOS on, for example when its
            // connection stalled, so end the tracks at the muxer instead.
            if !muxer_finished && since.elapsed() > EOS_FALLBACK {
                finish_muxer(&mux);
                muxer_finished = true;
            }
            if since.elapsed() > STOP_TIMEOUT {
                return Err(failure
                    .unwrap_or_else(|| "Timed out while finalizing the recording.".into())
                    .into());
            }
        }
        gate.open_if_settled(Instant::now());
        if let Some(message) = bus.timed_pop(gst::ClockTime::from_mseconds(100)) {
            match message.view() {
                gst::MessageView::Error(error) => {
                    let message = format!("Recording failed: {}", error.error());
                    let from_muxer_or_file = error.src().is_some_and(|source| {
                        source == mux.upcast_ref::<gst::Object>()
                            || source == sink.upcast_ref::<gst::Object>()
                    });
                    // Once the muxer has written its header, a camera that
                    // fails mid-recording should not cost the part already
                    // recorded: end the file cleanly so it keeps its index.
                    // The camera side often reports several errors as it
                    // shuts down; only the first one is kept.
                    if !announced || from_muxer_or_file {
                        return Err(failure.unwrap_or(message).into());
                    }
                    if failure.is_none() {
                        gate.open();
                        if !muxer_finished {
                            finish_muxer(&mux);
                            muxer_finished = true;
                        }
                        stopping_since.get_or_insert_with(Instant::now);
                        failure = Some(message);
                    }
                }
                gst::MessageView::Eos(..) => {
                    return match failure {
                        Some(message) => Err(Failure {
                            message,
                            partial: true,
                        }),
                        None => Ok(()),
                    };
                }
                gst::MessageView::StateChanged(state)
                    if state
                        .src()
                        .is_some_and(|source| source == pipeline.upcast_ref::<gst::Object>())
                        && state.current() == gst::State::Playing
                        && !announced =>
                {
                    announced = true;
                    events(Event::Started);
                }
                _ => {}
            }
        }
    }
}

/// Ends every track at the muxer itself, so it writes its index even when the
/// camera side can no longer deliver end-of-stream. Each track is ended from
/// its own thread: a track's streaming thread may hold that track while it
/// waits for another one, and the pipeline's shutdown releases any that stay
/// blocked.
fn finish_muxer(mux: &gst::Element) {
    for pad in mux.sink_pads() {
        let _ = thread::Builder::new()
            .name("recording-eos".into())
            .spawn(move || pad.send_event(gst::event::Eos::new()));
    }
}

/// Removes a recording that holds no usable media, such as the empty file a
/// camera that could not be reached leaves behind. Returns whether it did.
fn remove_if_empty(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.len() < MIN_RECORDING_BYTES)
        && std::fs::remove_file(path).is_ok()
}

/// Describes why the pipeline could not start, quoting the element's own
/// error, such as the file sink being unable to open the destination.
fn start_error(bus: &gst::Bus) -> String {
    if let Some(message) = bus.pop_filtered(&[gst::MessageType::Error])
        && let gst::MessageView::Error(error) = message.view()
    {
        format!("Could not start recording: {}", error.error())
    } else {
        "Could not start recording. Check the GStreamer plugins.".into()
    }
}

fn build_pipeline(
    request: &Request,
    settle: Duration,
) -> Result<(gst::Pipeline, Arc<TrackGate>), String> {
    // Create branches only for streams the camera actually advertises.
    // Pre-requesting muxer pads for absent streams prevents muxing and preroll.
    let description = format!(
        "matroskamux name=mux ! filesink name=sink \
         rtspsrc name=source latency={RTSP_LATENCY_MS} drop-on-latency=false protocols=tcp"
    );
    let pipeline = gst::parse::launch(&description)
        .map_err(|_| {
            "Could not build the recording pipeline. Required GStreamer plugins may be missing."
                .to_owned()
        })?
        .downcast::<gst::Pipeline>()
        .map_err(|_| "Could not build the recording pipeline.".to_owned())?;
    let source = pipeline
        .by_name("source")
        .ok_or_else(|| "Could not configure the recording source.".to_owned())?;
    source.set_property("location", &request.uri);
    source.set_property("user-id", &request.username);
    source.set_property("user-pw", &request.password);
    let mux = pipeline
        .by_name("mux")
        .ok_or_else(|| "Could not configure the recording muxer.".to_owned())?;
    let weak_pipeline = pipeline.downgrade();
    let weak_mux = mux.downgrade();
    let gate = Arc::new(TrackGate::new(settle));
    let all_added = Arc::clone(&gate);
    source.connect_no_more_pads(move |source| {
        // rtspsrc exposes each track from its own thread, so this can run
        // while another track's pad-added handler is still in flight.
        all_added.all_pads_added(source.src_pads().len());
    });
    let added = Arc::clone(&gate);
    source.connect_pad_added(move |source, pad| {
        let _handled = HandledPad(&added);
        let Some(caps) = pad.current_caps() else {
            return;
        };
        let Some(structure) = caps.structure(0) else {
            return;
        };
        let media = structure.get::<&str>("media").unwrap_or("");
        let encoding = structure.get::<&str>("encoding-name").unwrap_or("");
        let video = media == "video";
        let branch = match (media, encoding) {
            ("video", "H264") => "rtph264depay ! h264parse config-interval=-1",
            ("video", "H265") => "rtph265depay ! h265parse config-interval=-1",
            ("audio", "MPEG4-GENERIC") => "rtpmp4gdepay ! aacparse",
            ("audio", "OPUS") => "rtpopusdepay ! opusparse",
            ("audio", "PCMA") => "rtppcmadepay",
            ("audio", "PCMU") => "rtppcmudepay",
            _ => return,
        };
        let result = weak_pipeline
            .upgrade()
            .zip(weak_mux.upgrade())
            .ok_or(())
            .and_then(|(pipeline, mux)| {
                add_recording_stream(&pipeline, &mux, &added, pad, branch, video).map_err(|_| ())
            });
        if result.is_err() {
            gst::element_error!(
                source,
                gst::StreamError::Failed,
                ("Could not configure a recording stream. Check the GStreamer plugins.")
            );
        }
    });
    let destination = request.destination.to_string_lossy();
    let sink = pipeline
        .by_name("sink")
        .ok_or_else(|| "Could not configure the recording destination.".to_owned())?;
    sink.set_property("location", destination.as_ref());
    Ok((pipeline, gate))
}

/// Holds the first packets of each camera track until every track the camera
/// will send has requested a muxer pad; otherwise Matroska may write its header
/// before a later track exists. The gate opens when rtspsrc reports all tracks
/// added, or once the settle period after the first track has passed, so a
/// listed track that never sends cannot stall the recording.
struct TrackGate {
    settle: Duration,
    state: Mutex<GateState>,
    /// Recorded video tracks still dropping frames until their first
    /// keyframe.
    awaiting_keyframes: Arc<AtomicUsize>,
}

#[derive(Default)]
struct GateState {
    open: bool,
    /// How many pads rtspsrc had exposed when it reported all tracks added.
    expected_pads: Option<usize>,
    /// How many of the pad-added handlers have finished.
    handled_pads: usize,
    first_track: Option<Instant>,
    held: Vec<(gst::Pad, gst::PadProbeId)>,
}

impl GateState {
    /// Blocks `pad` until the gate opens. Returns `false`, holding nothing,
    /// when the gate is already open and the track arrived too late to record.
    fn hold(&mut self, pad: &gst::Pad) -> bool {
        if self.open {
            return false;
        }
        self.first_track.get_or_insert_with(Instant::now);
        if let Some(probe) = pad.add_probe(gst::PadProbeType::BLOCK_DOWNSTREAM, |_, _| {
            gst::PadProbeReturn::Ok
        }) {
            self.held.push((pad.clone(), probe));
        }
        true
    }
}

impl TrackGate {
    fn new(settle: Duration) -> Self {
        Self {
            settle,
            state: Mutex::default(),
            awaiting_keyframes: Arc::default(),
        }
    }

    /// Opens the gate once every pad rtspsrc exposed has been handled. A
    /// handler that is still running must get its track recorded, not
    /// discarded as late.
    fn all_pads_added(&self, pads: usize) {
        let mut state = self.state.lock().unwrap();
        state.expected_pads = Some(pads);
        if state.handled_pads >= pads {
            Self::release(&mut state);
        }
    }

    fn pad_handled(&self) {
        let mut state = self.state.lock().unwrap();
        state.handled_pads += 1;
        if state
            .expected_pads
            .is_some_and(|pads| state.handled_pads >= pads)
        {
            Self::release(&mut state);
        }
    }

    /// Opens the gate, so tracks that arrive from now on are discarded.
    /// Returns whether any track arrived before, to be recorded.
    fn open(&self) -> bool {
        let mut state = self.state.lock().unwrap();
        Self::release(&mut state);
        state.first_track.is_some()
    }

    fn is_open(&self) -> bool {
        self.state.lock().unwrap().open
    }

    /// Whether a recorded video track has not reached its first keyframe,
    /// so nothing has been written for it yet.
    fn awaiting_keyframe(&self) -> bool {
        self.awaiting_keyframes.load(Ordering::Acquire) > 0
    }

    fn open_if_settled(&self, now: Instant) {
        let mut state = self.state.lock().unwrap();
        if state
            .first_track
            .is_some_and(|first| now.duration_since(first) >= self.settle)
        {
            Self::release(&mut state);
        }
    }

    fn release(state: &mut GateState) {
        state.open = true;
        for (pad, probe) in state.held.drain(..) {
            pad.remove_probe(probe);
        }
    }
}

/// Counts a pad-added handler as finished when it returns, however it does.
struct HandledPad<'a>(&'a TrackGate);

impl Drop for HandledPad<'_> {
    fn drop(&mut self) {
        self.0.pad_handled();
    }
}

/// Records a camera track, or discards it when it started after the muxer
/// already began writing.
fn add_recording_stream(
    pipeline: &gst::Pipeline,
    mux: &gst::Element,
    gate: &TrackGate,
    pad: &gst::Pad,
    description: &str,
    video: bool,
) -> Result<(), gst::glib::BoolError> {
    // Keep the gate locked while linking so it cannot open half-way through.
    let mut state = gate.state.lock().unwrap();
    if state.hold(pad) {
        let keyframe = video.then(|| {
            gate.awaiting_keyframes.fetch_add(1, Ordering::AcqRel);
            Arc::clone(&gate.awaiting_keyframes)
        });
        link_recording_stream(pipeline, mux, pad, description, keyframe)
    } else {
        discard_stream(pipeline, pad)
    }
}

fn discard_stream(pipeline: &gst::Pipeline, pad: &gst::Pad) -> Result<(), gst::glib::BoolError> {
    let sink = gst::ElementFactory::make("fakesink")
        .property("sync", false)
        .property("async", false)
        .build()?;
    pipeline.add(&sink)?;
    sink.sync_state_with_parent()?;
    let input = sink
        .static_pad("sink")
        .ok_or_else(|| gst::glib::bool_error!("Missing discard sink pad"))?;
    pad.link(&input)
        .map_err(|_| gst::glib::bool_error!("Could not discard a late recording stream"))?;
    Ok(())
}

/// Links a camera track to the muxer. A video track, given the count of
/// tracks `awaiting_keyframe`, is recorded from its first keyframe: the
/// camera's stream is joined mid-sequence, and frames before the first
/// keyframe refer to pictures the recording never had, so players would show
/// them corrupted. The count goes down once the keyframe has passed.
fn link_recording_stream(
    pipeline: &gst::Pipeline,
    mux: &gst::Element,
    pad: &gst::Pad,
    description: &str,
    awaiting_keyframe: Option<Arc<AtomicUsize>>,
) -> Result<(), gst::glib::BoolError> {
    let bin = gst::parse::bin_from_description(description, true)
        .map_err(|_| gst::glib::bool_error!("Could not create recording stream"))?;
    if let Some(awaiting) = awaiting_keyframe {
        let output = bin
            .static_pad("src")
            .ok_or_else(|| gst::glib::bool_error!("Missing recording source pad"))?;
        drop_until_keyframe(&output, move || {
            awaiting.fetch_sub(1, Ordering::AcqRel);
        });
    }
    pipeline.add(&bin)?;
    bin.link(mux)?;
    bin.sync_state_with_parent()?;
    let sink = bin
        .static_pad("sink")
        .ok_or_else(|| gst::glib::bool_error!("Missing recording sink pad"))?;
    pad.link(&sink)
        .map_err(|_| gst::glib::bool_error!("Could not link recording stream"))?;
    Ok(())
}

/// Drops the frames passing `pad` until its first keyframe, then calls
/// `passed` and removes itself.
fn drop_until_keyframe(pad: &gst::Pad, passed: impl Fn() + Send + Sync + 'static) {
    let delta = |buffer: &gst::BufferRef| buffer.flags().contains(gst::BufferFlags::DELTA_UNIT);
    pad.add_probe(
        gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
        move |_, info| match &mut info.data {
            Some(gst::PadProbeData::Buffer(buffer)) if delta(buffer) => gst::PadProbeReturn::Drop,
            Some(gst::PadProbeData::BufferList(list)) => {
                match list.iter().position(|buffer| !delta(buffer)) {
                    None => gst::PadProbeReturn::Drop,
                    Some(first) => {
                        if first > 0 {
                            list.make_mut().remove(..first);
                        }
                        passed();
                        gst::PadProbeReturn::Remove
                    }
                }
            }
            Some(gst::PadProbeData::Buffer(_)) => {
                passed();
                gst::PadProbeReturn::Remove
            }
            _ => gst::PadProbeReturn::Ok,
        },
    );
}

/// Validates the destination before the worker starts, producing an actionable
/// storage error instead of an opaque pipeline failure.
pub fn validate_destination(path: &Path) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "The selected recording location has no folder.".to_owned())?;
    if !parent.is_dir() {
        return Err("The selected recording folder is not available.".into());
    }
    if path.exists() {
        return Err("A file already exists at the selected recording location.".into());
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../../test-support/rtsp_camera.rs"]
mod rtsp_camera;

#[cfg(test)]
mod tests {
    use super::*;

    const LIVE_H264_CAMERA: &str = "videotestsrc is-live=true ! video/x-raw,width=320,height=240,framerate=15/1 ! x264enc tune=zerolatency speed-preset=ultrafast key-int-max=15 ! rtph264pay";
    const H264_BRANCH: &str = "rtph264depay ! h264parse config-interval=-1";

    /// A recording pipeline whose camera source is removed, so tests can add
    /// their own tracks the way rtspsrc would.
    fn test_pipeline(path: &Path, settle: Duration) -> (gst::Pipeline, Arc<TrackGate>) {
        gst::init().unwrap();
        let (pipeline, gate) = build_pipeline(
            &Request {
                uri: "rtsp://127.0.0.1/test".into(),
                username: String::new(),
                password: String::new(),
                destination: path.to_owned(),
            },
            settle,
        )
        .unwrap();
        pipeline
            .remove(&pipeline.by_name("source").unwrap())
            .unwrap();
        (pipeline, gate)
    }

    /// Adds a camera track as rtspsrc's pad-added handler would.
    fn add_track(
        pipeline: &gst::Pipeline,
        gate: &TrackGate,
        camera: &str,
        branch: &str,
    ) -> gst::Bin {
        let source = gst::parse::bin_from_description(camera, true).unwrap();
        pipeline.add(&source).unwrap();
        add_recording_stream(
            pipeline,
            &pipeline.by_name("mux").unwrap(),
            gate,
            &source.static_pad("src").unwrap(),
            branch,
            branch.starts_with("rtph26"),
        )
        .unwrap();
        source.sync_state_with_parent().unwrap();
        source
    }

    /// Runs the recording worker loop on `pipeline` in the background.
    fn spawn_worker(
        pipeline: gst::Pipeline,
        gate: Arc<TrackGate>,
        path: &Path,
    ) -> (Sender<Command>, Receiver<Event>, thread::JoinHandle<()>) {
        let (commands_tx, commands_rx) = mpsc::channel();
        let (events_tx, events_rx) = mpsc::channel();
        let path = path.to_owned();
        let worker = thread::spawn(move || {
            let events = |event| {
                let _ = events_tx.send(event);
            };
            let result = record(&pipeline, &gate, &path, commands_rx, &events);
            let _ = events_tx.send(match result {
                Ok(()) => Event::Finished,
                Err(message) => Event::Failed(message),
            });
        });
        (commands_tx, events_rx, worker)
    }

    fn played_tracks(path: &Path) -> Vec<String> {
        let decoder = gst::parse::launch("filesrc name=input ! matroskademux name=demux")
            .unwrap()
            .downcast::<gst::Pipeline>()
            .unwrap();
        decoder
            .by_name("input")
            .unwrap()
            .set_property("location", path.to_str().unwrap());
        let tracks = Arc::new(Mutex::new(Vec::new()));
        let found = Arc::clone(&tracks);
        let weak_decoder = decoder.downgrade();
        decoder
            .by_name("demux")
            .unwrap()
            .connect_pad_added(move |_, pad| {
                found.lock().unwrap().push(pad.name().to_string());
                let decoder = weak_decoder.upgrade().unwrap();
                // The demuxer feeds every track from one thread, so a sink
                // that blocked it to preroll would starve the other tracks'.
                let sink = gst::ElementFactory::make("fakesink")
                    .property("async", false)
                    .build()
                    .unwrap();
                decoder.add(&sink).unwrap();
                sink.sync_state_with_parent().unwrap();
                pad.link(&sink.static_pad("sink").unwrap()).unwrap();
            });
        decoder.set_state(gst::State::Playing).unwrap();
        let message = decoder
            .bus()
            .unwrap()
            .timed_pop_filtered(
                gst::ClockTime::from_seconds(10),
                &[gst::MessageType::Eos, gst::MessageType::Error],
            )
            .expect("recording playback timed out");
        decoder.set_state(gst::State::Null).unwrap();
        assert!(
            matches!(message.view(), gst::MessageView::Eos(_)),
            "{message:?}"
        );
        tracks.lock().unwrap().clone()
    }

    #[test]
    fn records_when_a_listed_track_never_arrives() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clip.mkv");
        let settle = Duration::from_millis(500);
        let (pipeline, gate) = test_pipeline(&path, settle);
        // Only video arrives, and rtspsrc never reports that all tracks were
        // added because the camera's listed audio track never sends.
        add_track(&pipeline, &gate, LIVE_H264_CAMERA, H264_BRANCH);
        let added = Instant::now();
        let (commands, events, worker) = spawn_worker(pipeline.clone(), Arc::clone(&gate), &path);
        assert_eq!(
            events.recv_timeout(Duration::from_secs(10)),
            Ok(Event::Started)
        );
        assert!(
            added.elapsed() >= settle,
            "the recording started before the other tracks had time to arrive"
        );
        // A track that starts after the muxer began writing is discarded
        // instead of failing the recording.
        add_track(
            &pipeline,
            &gate,
            "audiotestsrc is-live=true ! audioconvert ! alawenc ! rtppcmapay",
            "rtppcmadepay",
        );
        thread::sleep(Duration::from_millis(500));
        commands.send(Command::Stop).unwrap();
        assert_eq!(
            events.recv_timeout(Duration::from_secs(10)),
            Ok(Event::Finished)
        );
        worker.join().unwrap();
        assert_eq!(played_tracks(&path), ["video_0"]);
    }

    /// Whether the first video frame of a recording is a keyframe.
    fn starts_at_keyframe(path: &Path) -> bool {
        let decoder =
            gst::parse::launch("filesrc name=input ! matroskademux ! fakesink name=output")
                .unwrap()
                .downcast::<gst::Pipeline>()
                .unwrap();
        decoder
            .by_name("input")
            .unwrap()
            .set_property("location", path.to_str().unwrap());
        let (first_tx, first) = mpsc::sync_channel(1);
        decoder
            .by_name("output")
            .unwrap()
            .static_pad("sink")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                if let Some(buffer) = info.buffer() {
                    let _ =
                        first_tx.try_send(!buffer.flags().contains(gst::BufferFlags::DELTA_UNIT));
                }
                gst::PadProbeReturn::Remove
            });
        decoder.set_state(gst::State::Playing).unwrap();
        let keyframe = first
            .recv_timeout(Duration::from_secs(10))
            .expect("the recording holds no video");
        decoder.set_state(gst::State::Null).unwrap();
        keyframe
    }

    #[test]
    fn recording_joined_mid_sequence_starts_at_a_keyframe() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clip.mkv");
        let (pipeline, gate) = test_pipeline(&path, Duration::from_millis(200));
        let camera = add_track(
            &pipeline,
            &gate,
            "videotestsrc is-live=true ! video/x-raw,width=320,height=240,framerate=15/1 ! x264enc tune=zerolatency speed-preset=ultrafast key-int-max=15 ! identity name=join ! rtph264pay",
            H264_BRANCH,
        );
        // The camera's stream is joined part-way between two keyframes.
        let skipped = std::sync::atomic::AtomicU32::new(0);
        camera
            .by_name("join")
            .unwrap()
            .static_pad("src")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                if skipped.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 5 {
                    gst::PadProbeReturn::Drop
                } else {
                    gst::PadProbeReturn::Remove
                }
            });
        let (commands, events, worker) = spawn_worker(pipeline, gate, &path);
        assert_eq!(
            events.recv_timeout(Duration::from_secs(10)),
            Ok(Event::Started)
        );
        thread::sleep(Duration::from_millis(1500));
        commands.send(Command::Stop).unwrap();
        assert_eq!(
            events.recv_timeout(Duration::from_secs(10)),
            Ok(Event::Finished)
        );
        worker.join().unwrap();
        assert!(
            starts_at_keyframe(&path),
            "the recording started mid-sequence"
        );
    }

    /// Adds a camera track with a keyframe every ten seconds, joined just
    /// after one.
    fn add_long_gop_track(pipeline: &gst::Pipeline, gate: &TrackGate) {
        let camera = add_track(
            pipeline,
            gate,
            "videotestsrc is-live=true ! video/x-raw,width=320,height=240,framerate=15/1 ! x264enc tune=zerolatency speed-preset=ultrafast key-int-max=150 ! identity name=join ! rtph264pay",
            H264_BRANCH,
        );
        let skipped = std::sync::atomic::AtomicU32::new(0);
        camera
            .by_name("join")
            .unwrap()
            .static_pad("src")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                if skipped.fetch_add(1, Ordering::Relaxed) < 5 {
                    gst::PadProbeReturn::Drop
                } else {
                    gst::PadProbeReturn::Remove
                }
            });
    }

    /// Stops a recording `after` it started, before its first keyframe, and
    /// checks that it ends at once with nothing recorded and no file.
    fn stop_before_keyframe(settle: Duration, after: Duration) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clip.mkv");
        let (pipeline, gate) = test_pipeline(&path, settle);
        add_long_gop_track(&pipeline, &gate);
        let (commands, events, worker) = spawn_worker(pipeline, Arc::clone(&gate), &path);
        thread::sleep(after);
        commands.send(Command::Stop).unwrap();
        let stopped = Instant::now();
        assert_eq!(
            events.recv_timeout(Duration::from_secs(10)),
            Ok(Event::Failed(NOTHING_RECORDED.into()))
        );
        assert!(
            stopped.elapsed() < Duration::from_secs(1),
            "stopping took {:?}",
            stopped.elapsed()
        );
        worker.join().unwrap();
        assert!(!path.exists(), "the empty recording was left behind");
    }

    #[test]
    fn stop_before_the_first_keyframe_ends_at_once_without_a_file() {
        stop_before_keyframe(Duration::from_millis(200), Duration::from_millis(1500));
    }

    #[test]
    fn stop_while_tracks_are_held_without_a_keyframe_ends_without_a_file() {
        // The camera's tracks are still held waiting for other tracks.
        stop_before_keyframe(Duration::from_secs(3600), Duration::from_millis(500));
    }

    #[test]
    fn stop_finalizes_while_waiting_for_listed_tracks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clip.mkv");
        let (pipeline, gate) = test_pipeline(&path, Duration::from_secs(3600));
        add_track(&pipeline, &gate, LIVE_H264_CAMERA, H264_BRANCH);
        let (commands, events, worker) = spawn_worker(pipeline, gate, &path);
        thread::sleep(Duration::from_millis(500));
        commands.send(Command::Stop).unwrap();
        let stopped = Instant::now();
        let mut finished = false;
        while let Ok(event) = events.recv_timeout(Duration::from_secs(5)) {
            match event {
                Event::Started => {}
                Event::Finished => {
                    finished = true;
                    break;
                }
                Event::Failed(message) => panic!("{message}"),
            }
        }
        assert!(
            finished && stopped.elapsed() < STOP_TIMEOUT,
            "stopping a recording that was still waiting for tracks did not finalize"
        );
        worker.join().unwrap();
    }

    #[test]
    fn start_failure_stops_the_pipeline_and_quotes_the_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing").join("clip.mkv");
        let (pipeline, gate) = test_pipeline(&path, TRACK_SETTLE);
        add_track(&pipeline, &gate, LIVE_H264_CAMERA, H264_BRANCH);
        let (_commands, events, worker) = spawn_worker(pipeline.clone(), gate, &path);
        let event = events.recv_timeout(Duration::from_secs(10)).unwrap();
        worker.join().unwrap();
        let Event::Failed(message) = event else {
            panic!("expected a failure, got {event:?}");
        };
        assert!(
            message.starts_with("Could not start recording: ") && message.contains("for writing"),
            "the failure did not quote the file sink's error: {message}"
        );
        assert_eq!(pipeline.current_state(), gst::State::Null);
    }

    /// Whether a Matroska file holds the seek index matroskamux writes when
    /// it is finalized.
    fn has_seek_index(path: &Path) -> bool {
        const CUES: [u8; 4] = [0x1C, 0x53, 0xBB, 0x6B];
        std::fs::read(path)
            .unwrap()
            .windows(CUES.len())
            .any(|window| window == CUES)
    }

    /// Records from `camera` for `duration`, then fails it the way rtspsrc
    /// does when it loses its connection: with errors from the camera side
    /// that never pass end-of-stream on to the muxer. Returns the failure.
    fn fail_camera_mid_recording(path: &Path, camera: &str, duration: Duration) -> String {
        let (pipeline, gate) = test_pipeline(path, Duration::from_millis(200));
        let camera = add_track(&pipeline, &gate, camera, H264_BRANCH);
        let (_commands, events, worker) = spawn_worker(pipeline, gate, path);
        assert_eq!(
            events.recv_timeout(Duration::from_secs(10)),
            Ok(Event::Started)
        );
        thread::sleep(duration);
        gst::element_error!(
            camera,
            gst::ResourceError::Read,
            ("Could not read from the camera.")
        );
        gst::element_error!(
            camera,
            gst::StreamError::Failed,
            ("Internal data stream error.")
        );
        let started = Instant::now();
        let event = events.recv_timeout(Duration::from_secs(10)).unwrap();
        worker.join().unwrap();
        assert!(
            started.elapsed() < EOS_FALLBACK,
            "the muxer was not finished as soon as the camera failed"
        );
        let Event::Failed(message) = event else {
            panic!("expected a failure, got {event:?}");
        };
        assert!(
            message.starts_with("Recording failed: Could not read from the camera."),
            "{message}"
        );
        message
    }

    #[test]
    fn camera_error_mid_recording_keeps_a_finalized_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clip.mkv");
        let message = fail_camera_mid_recording(&path, LIVE_H264_CAMERA, Duration::from_secs(1));
        assert!(
            message.ends_with("The part recorded before the error was saved."),
            "{message}"
        );
        assert!(has_seek_index(&path), "the recording was not finalized");
        assert_eq!(played_tracks(&path), ["video_0"]);
    }

    #[test]
    fn camera_error_mid_recording_reports_a_removed_fragment() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clip.mkv");
        // A tiny black picture encodes to far less than MIN_RECORDING_BYTES.
        let camera = "videotestsrc is-live=true pattern=black ! video/x-raw,width=16,height=16,framerate=15/1 ! x264enc tune=zerolatency speed-preset=ultrafast key-int-max=15 ! rtph264pay";
        let message = fail_camera_mid_recording(&path, camera, Duration::from_millis(100));
        assert!(
            message.ends_with(
                "Nothing usable was recorded before the error, so the file was removed."
            ),
            "{message}"
        );
        assert!(!path.exists(), "the fragment was left behind");
    }

    #[test]
    fn camera_error_before_any_media_removes_the_empty_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clip.mkv");
        let (pipeline, gate) = test_pipeline(&path, TRACK_SETTLE);
        let bus = pipeline.bus().unwrap();
        let (_commands, events, worker) = spawn_worker(pipeline, gate, &path);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !path.exists() {
            assert!(Instant::now() < deadline, "the file sink never opened");
            thread::sleep(Duration::from_millis(10));
        }
        // Like rtspsrc failing to reach the camera.
        let camera = gst::ElementFactory::make("fakesrc").build().unwrap();
        bus.post(
            gst::message::Error::builder(
                gst::ResourceError::OpenRead,
                "Could not open the camera stream.",
            )
            .src(&camera)
            .build(),
        )
        .unwrap();
        assert_eq!(
            events.recv_timeout(Duration::from_secs(10)),
            Ok(Event::Failed(
                "Recording failed: Could not open the camera stream.".into()
            ))
        );
        worker.join().unwrap();
        assert!(!path.exists(), "the empty recording was left behind");
        assert_eq!(validate_destination(&path), Ok(()));
    }

    #[test]
    fn stop_before_any_track_ends_at_once_without_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clip.mkv");
        let (pipeline, gate) = test_pipeline(&path, TRACK_SETTLE);
        let (commands, events, worker) = spawn_worker(pipeline, gate, &path);
        thread::sleep(Duration::from_millis(300));
        commands.send(Command::Stop).unwrap();
        assert_eq!(
            events.recv_timeout(Duration::from_secs(2)),
            Ok(Event::Failed(NOTHING_RECORDED.into()))
        );
        worker.join().unwrap();
        assert!(!path.exists(), "the empty recording was left behind");
    }

    #[test]
    fn camera_source_keeps_late_packets() {
        gst::init().unwrap();
        let (pipeline, _) = build_pipeline(
            &Request {
                uri: "rtsp://127.0.0.1/test".into(),
                username: String::new(),
                password: String::new(),
                destination: PathBuf::from("clip.mkv"),
            },
            TRACK_SETTLE,
        )
        .unwrap();
        let source = pipeline.by_name("source").unwrap();
        assert_eq!(source.property::<u32>("latency"), RTSP_LATENCY_MS);
        assert!(!source.property::<bool>("drop-on-latency"));
    }

    #[test]
    fn records_and_finalizes_a_single_audio_stream() {
        gst::init().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clip.mkv");
        let (pipeline, _) = test_pipeline(&path, TRACK_SETTLE);
        let source = gst::parse::bin_from_description(
            "audiotestsrc num-buffers=50 ! audioconvert ! alawenc ! rtppcmapay",
            true,
        )
        .unwrap();
        pipeline.add(&source).unwrap();
        link_recording_stream(
            &pipeline,
            &pipeline.by_name("mux").unwrap(),
            &source.static_pad("src").unwrap(),
            "rtppcmadepay",
            None,
        )
        .unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        let bus = pipeline.bus().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut started = false;
        let mut finished = false;
        while Instant::now() < deadline {
            if let Some(message) = bus.timed_pop(gst::ClockTime::from_mseconds(100)) {
                match message.view() {
                    gst::MessageView::StateChanged(state)
                        if state
                            .src()
                            .is_some_and(|s| s == pipeline.upcast_ref::<gst::Object>())
                            && state.current() == gst::State::Playing =>
                    {
                        started = true
                    }
                    gst::MessageView::Eos(..) => {
                        finished = true;
                        break;
                    }
                    gst::MessageView::Error(error) => panic!("Recording failed: {}", error.error()),
                    _ => {}
                }
            }
        }
        pipeline.set_state(gst::State::Null).unwrap();
        assert!(started, "single-stream pipeline never started");
        assert!(finished, "single-stream pipeline never finalized");
        assert!(std::fs::metadata(&path).unwrap().len() > 1024);
        let decoder = gst::parse::launch("filesrc name=input ! matroskademux ! alawdec ! fakesink")
            .unwrap()
            .downcast::<gst::Pipeline>()
            .unwrap();
        decoder
            .by_name("input")
            .unwrap()
            .set_property("location", path.to_str().unwrap());
        decoder.set_state(gst::State::Playing).unwrap();
        let message = decoder
            .bus()
            .unwrap()
            .timed_pop_filtered(
                gst::ClockTime::from_seconds(10),
                &[gst::MessageType::Eos, gst::MessageType::Error],
            )
            .expect("recording playback timed out");
        decoder.set_state(gst::State::Null).unwrap();
        assert!(
            matches!(message.view(), gst::MessageView::Eos(_)),
            "{message:?}"
        );
    }

    #[test]
    fn records_video_and_audio_together() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clip.mkv");
        let (pipeline, gate) = test_pipeline(&path, Duration::from_secs(1));
        add_track(&pipeline, &gate, LIVE_H264_CAMERA, H264_BRANCH);
        add_track(
            &pipeline,
            &gate,
            "audiotestsrc is-live=true ! audioconvert ! alawenc ! rtppcmapay",
            "rtppcmadepay",
        );
        let (commands, events, worker) = spawn_worker(pipeline, gate, &path);
        assert_eq!(
            events.recv_timeout(Duration::from_secs(10)),
            Ok(Event::Started)
        );
        thread::sleep(Duration::from_millis(1500));
        commands.send(Command::Stop).unwrap();
        assert_eq!(
            events.recv_timeout(Duration::from_secs(10)),
            Ok(Event::Finished)
        );
        worker.join().unwrap();
        assert!(has_seek_index(&path), "the recording was not finalized");
        let mut tracks = played_tracks(&path);
        tracks.sort();
        assert_eq!(tracks, ["audio_0", "video_0"]);
    }

    #[test]
    fn an_unwritable_folder_fails_to_start_and_leaves_no_file() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("read-only");
        std::fs::create_dir(&folder).unwrap();
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o555)).unwrap();
        // Permissions do not bind a privileged user.
        if std::fs::File::create(folder.join("probe")).is_ok() {
            eprintln!("skipped: the folder is writable despite its permissions");
            return;
        }
        let path = folder.join("clip.mkv");
        // The folder exists and the file does not, so only opening the file
        // can tell.
        assert_eq!(validate_destination(&path), Ok(()));
        let (pipeline, gate) = test_pipeline(&path, TRACK_SETTLE);
        add_track(&pipeline, &gate, LIVE_H264_CAMERA, H264_BRANCH);
        let (_commands, events, worker) = spawn_worker(pipeline.clone(), gate, &path);
        let event = events.recv_timeout(Duration::from_secs(10)).unwrap();
        worker.join().unwrap();
        let Event::Failed(message) = event else {
            panic!("expected a failure, got {event:?}");
        };
        assert!(
            message.starts_with("Could not start recording: ") && message.contains("for writing"),
            "the failure did not quote the file sink's error: {message}"
        );
        assert_eq!(pipeline.current_state(), gst::State::Null);
        assert!(!path.exists());
    }

    #[test]
    fn destinations_are_checked_before_recording() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(validate_destination(&dir.path().join("clip.mkv")), Ok(()));
        assert_eq!(
            validate_destination(&dir.path().join("missing").join("clip.mkv")),
            Err("The selected recording folder is not available.".into())
        );
        let existing = dir.path().join("existing.mkv");
        std::fs::write(&existing, b"keep").unwrap();
        assert_eq!(
            validate_destination(&existing),
            Err("A file already exists at the selected recording location.".into())
        );
        assert_eq!(std::fs::read(&existing).unwrap(), b"keep");
        assert_eq!(
            validate_destination(Path::new("/")),
            Err("The selected recording location has no folder.".into())
        );
    }

    #[test]
    fn stopping_while_the_camera_connects_ends_at_once_without_a_file() {
        // A camera that accepts the connection but never answers.
        let camera = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clip.mkv");
        let (events_tx, events) = mpsc::channel();
        let recording = Recording::start(
            Request {
                uri: format!("rtsp://{}/stream", camera.local_addr().unwrap()),
                username: "user".into(),
                password: "password".into(),
                destination: path.clone(),
            },
            move |event| {
                let _ = events_tx.send(event);
            },
        )
        .unwrap();
        // Wait until the recording asked the camera for its stream.
        let (_connection, _) = camera.accept().unwrap();
        recording.stop();
        let stopped = Instant::now();
        let event = events
            .recv_timeout(Duration::from_secs(5))
            .expect("stop hung, or the worker ended silently");
        assert_eq!(event, Event::Failed(NOTHING_RECORDED.into()));
        assert!(
            stopped.elapsed() < Duration::from_secs(2),
            "stopping took {:?}",
            stopped.elapsed()
        );
        assert!(!path.exists(), "the empty recording was left behind");
    }

    /// Records from `uri` through rtspsrc with the given settle period and
    /// returns how long it took to start and the recorded tracks.
    fn record_from_rtsp(uri: String, settle: Duration) -> (Duration, Vec<String>) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clip.mkv");
        let (pipeline, gate) = build_pipeline(
            &Request {
                uri,
                username: String::new(),
                password: String::new(),
                destination: path.clone(),
            },
            settle,
        )
        .unwrap();
        let started = Instant::now();
        let (commands, events, worker) = spawn_worker(pipeline, Arc::clone(&gate), &path);
        assert_eq!(
            events.recv_timeout(Duration::from_secs(20)),
            Ok(Event::Started)
        );
        let took = started.elapsed();
        // Started only means the pipeline is playing: rtspsrc is still
        // connecting and adding tracks. Stopping before the gate opens would
        // record whichever tracks happened to be added by then, so wait for
        // the tracks to be released and the video to reach its keyframe.
        let deadline = Instant::now() + Duration::from_secs(20);
        while !gate.is_open() || gate.awaiting_keyframe() {
            assert!(Instant::now() < deadline, "the camera never started");
            thread::sleep(Duration::from_millis(20));
        }
        thread::sleep(Duration::from_millis(1500));
        commands.send(Command::Stop).unwrap();
        assert_eq!(
            events.recv_timeout(Duration::from_secs(15)),
            Ok(Event::Finished)
        );
        worker.join().unwrap();
        assert!(has_seek_index(&path), "the recording was not finalized");
        let mut tracks = played_tracks(&path);
        tracks.sort();
        (took, tracks)
    }

    #[test]
    fn the_gate_waits_for_pad_handlers_still_running_when_all_pads_are_added() {
        let gate = TrackGate::new(Duration::from_secs(3600));
        // rtspsrc reported both pads, but only one handler has finished.
        gate.pad_handled();
        gate.all_pads_added(2);
        assert!(!gate.is_open());
        gate.pad_handled();
        assert!(gate.is_open());
    }

    #[test]
    fn the_gate_opens_when_the_last_handler_finishes_after_the_report() {
        let gate = TrackGate::new(Duration::from_secs(3600));
        gate.all_pads_added(1);
        assert!(!gate.is_open());
        gate.pad_handled();
        assert!(gate.is_open());
    }

    #[test]
    fn rtsp_camera_sending_every_track_starts_once_all_are_added() {
        // Only rtspsrc reporting that every track was added can start this
        // recording: the settle period would take an hour.
        let (_, tracks) = record_from_rtsp(rtsp_camera::serve(true), Duration::from_secs(3600));
        assert_eq!(tracks, ["audio_0", "video_0"]);
    }

    #[test]
    fn rtsp_camera_with_a_silent_track_starts_after_the_settle_period() {
        let settle = Duration::from_secs(1);
        let (took, tracks) = record_from_rtsp(rtsp_camera::serve(false), settle);
        assert!(
            took >= settle,
            "started after {took:?}, before the settle period"
        );
        assert_eq!(tracks, ["video_0"]);
    }
}
