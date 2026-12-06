//! Snapshots and recordings of a camera's stream, shared by the grid tiles
//! and the camera windows: their buttons, and the steps from choosing a
//! file to saving it.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Duration;

use adw::prelude::*;
use adw::{glib, gtk};
use gstreamer as gst;

use crate::storage::Source;
use crate::timer::SingleTimer;

/// The stream that is playing, which snapshots and recordings capture.
struct Stream {
    player: gst::Element,
    /// Its URI, without credentials.
    uri: String,
}

#[derive(Default)]
struct State {
    /// The camera's name, for file names.
    name: String,
    username: String,
    password: String,
    stream: Option<Stream>,
    snapshot_response: Option<Receiver<Result<Vec<u8>, &'static str>>>,
    snapshot_dialog: Option<gtk::FileChooserNative>,
    snapshot_save: Option<gtk::gio::Cancellable>,
    /// Changes when a snapshot is cancelled, so its late steps are ignored.
    snapshot_generation: u64,
    recording: Option<recording::Recording>,
    recording_dialog: Option<gtk::FileChooserNative>,
    recording_starting: bool,
    recording_stopping: bool,
    closed: bool,
}

impl State {
    fn snapshot_busy(&self) -> bool {
        self.snapshot_response.is_some()
            || self.snapshot_dialog.is_some()
            || self.snapshot_save.is_some()
    }
}

/// The snapshot and record buttons of one view of a camera.
pub(crate) struct Capture {
    snapshot_button: gtk::Button,
    record_button: gtk::Button,
    /// The window that dialogs belong to.
    window: Box<dyn Fn() -> Option<gtk::Window>>,
    /// Collects the workers' results while any are awaited.
    poll: SingleTimer,
    state: RefCell<State>,
}

impl Capture {
    /// Makes the buttons. Dialogs open over the window `window` returns.
    pub(crate) fn new(
        source: &Source,
        window: impl Fn() -> Option<gtk::Window> + 'static,
    ) -> Rc<Self> {
        let snapshot_button = gtk::Button::from_icon_name("camera-photo-symbolic");
        snapshot_button.set_tooltip_text(Some("Take Snapshot"));
        snapshot_button.add_css_class("flat");
        snapshot_button.add_css_class("circular");
        snapshot_button.set_sensitive(false);
        let record_button = gtk::Button::from_icon_name("media-record-symbolic");
        record_button.set_tooltip_text(Some("Start Recording"));
        record_button.add_css_class("flat");
        record_button.add_css_class("circular");
        record_button.set_sensitive(false);
        let capture = Rc::new(Self {
            snapshot_button,
            record_button,
            window: Box::new(window),
            poll: SingleTimer::default(),
            state: RefCell::default(),
        });
        capture.set_camera(source);
        let weak = Rc::downgrade(&capture);
        capture.snapshot_button.connect_clicked(move |_| {
            if let Some(capture) = weak.upgrade() {
                capture.capture();
            }
        });
        let weak = Rc::downgrade(&capture);
        capture.record_button.connect_clicked(move |_| {
            if let Some(capture) = weak.upgrade() {
                capture.choose_recording();
            }
        });
        capture
    }

    pub(crate) fn snapshot_button(&self) -> &gtk::Button {
        &self.snapshot_button
    }

    pub(crate) fn record_button(&self) -> &gtk::Button {
        &self.record_button
    }

    /// Uses `source`'s name and credentials for later snapshots and
    /// recordings. A running recording keeps the ones it started with.
    pub(crate) fn set_camera(&self, source: &Source) {
        let mut state = self.state.borrow_mut();
        state.name = source.name.clone();
        state.username = source.username.clone();
        state.password = source.password.clone();
    }

    /// Sets the stream that is playing, if any: `player`, playing `uri`.
    /// A running recording continues without it, as it has its own
    /// connection.
    pub(crate) fn set_stream(&self, stream: Option<(&gst::Element, &str)>) {
        self.state.borrow_mut().stream = stream.map(|(player, uri)| Stream {
            player: player.clone(),
            uri: uri.to_owned(),
        });
        self.update_buttons();
    }

    /// Whether a snapshot or recording waits for its worker.
    fn is_waiting(&self) -> bool {
        let state = self.state.borrow();
        state.snapshot_response.is_some() || state.recording.is_some()
    }

    fn ensure_poll(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.poll.start(Duration::from_millis(100), move || {
            let Some(capture) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            capture.collect();
            if capture.is_waiting() {
                glib::ControlFlow::Continue
            } else {
                glib::ControlFlow::Break
            }
        });
    }

    fn error(&self, title: &str, message: &str) {
        if let Some(window) = (self.window)() {
            let dialog = adw::MessageDialog::new(Some(&window), Some(title), Some(message));
            dialog.add_response("close", "Close");
            dialog.present();
        }
    }

    fn update_buttons(&self) {
        let state = self.state.borrow();
        self.snapshot_button
            .set_sensitive(!state.closed && state.stream.is_some() && !state.snapshot_busy());
        let (icon, tooltip, enabled) = if state.recording_stopping {
            ("media-playback-stop-symbolic", "Saving Recording…", false)
        } else if state.recording_starting {
            ("media-record-symbolic", "Starting Recording…", false)
        } else if state.recording.is_some() {
            ("media-playback-stop-symbolic", "Stop Recording", true)
        } else {
            (
                "media-record-symbolic",
                "Start Recording",
                state.stream.is_some(),
            )
        };
        self.record_button.set_icon_name(icon);
        self.record_button.set_tooltip_text(Some(tooltip));
        if state.recording.is_some() {
            self.record_button.add_css_class("recording");
        } else {
            self.record_button.remove_css_class("recording");
        }
        self.record_button
            .set_sensitive(enabled && !state.closed && state.recording_dialog.is_none());
    }

    fn capture(self: &Rc<Self>) {
        let player = {
            let state = self.state.borrow();
            if state.closed || state.snapshot_busy() {
                return;
            }
            let Some(stream) = &state.stream else {
                return;
            };
            stream.player.clone()
        };
        let (tx, rx) = mpsc::channel();
        if std::thread::Builder::new()
            .name("snapshot-encoder".into())
            .spawn(move || {
                let _ = tx.send(capture_frame(&player));
            })
            .is_err()
        {
            self.error(
                "Could not capture snapshot",
                "Could not start the snapshot worker.",
            );
            return;
        }
        self.state.borrow_mut().snapshot_response = Some(rx);
        self.ensure_poll();
        self.update_buttons();
    }

    fn save_snapshot(self: &Rc<Self>, bytes: Vec<u8>) {
        let Some(window) = (self.window)() else {
            return;
        };
        let dialog = gtk::FileChooserNative::new(
            Some("Save Snapshot"),
            Some(&window),
            gtk::FileChooserAction::Save,
            Some("Save"),
            Some("Cancel"),
        );
        dialog.set_modal(true);
        dialog.set_current_name(&timestamped_filename(
            &self.state.borrow().name,
            "snapshot",
            "jpg",
        ));
        let generation = self.state.borrow().snapshot_generation;
        let bytes = RefCell::new(Some(bytes));
        let weak = Rc::downgrade(self);
        dialog.connect_response(move |dialog, response| {
            let Some(capture) = weak.upgrade() else {
                return;
            };
            {
                let mut state = capture.state.borrow_mut();
                if state.closed || state.snapshot_generation != generation {
                    return;
                }
                state.snapshot_dialog = None;
            }
            if response == gtk::ResponseType::Accept {
                if let (Some(file), Some(bytes)) = (dialog.file(), bytes.borrow_mut().take()) {
                    let cancel = gtk::gio::Cancellable::new();
                    capture.state.borrow_mut().snapshot_save = Some(cancel.clone());
                    let weak = Rc::downgrade(&capture);
                    file.replace_contents_async(
                        bytes,
                        None,
                        false,
                        gtk::gio::FileCreateFlags::NONE,
                        Some(&cancel),
                        move |result| {
                            let Some(capture) = weak.upgrade() else {
                                return;
                            };
                            {
                                let mut state = capture.state.borrow_mut();
                                if state.closed || state.snapshot_generation != generation {
                                    return;
                                }
                                state.snapshot_save = None;
                            }
                            capture.update_buttons();
                            if let Err((_, error)) = result {
                                capture.error("Could not save snapshot", &error.to_string());
                            }
                        },
                    );
                    return;
                }
                capture.error("Could not save snapshot", "No destination was selected.");
            }
            capture.update_buttons();
        });
        self.state.borrow_mut().snapshot_dialog = Some(dialog.clone());
        self.update_buttons();
        dialog.show();
    }

    /// Abandons a snapshot being taken or saved, as when its stream stops.
    pub(crate) fn cancel_snapshot(&self) {
        let (dialog, save) = {
            let mut state = self.state.borrow_mut();
            state.snapshot_generation = state.snapshot_generation.wrapping_add(1);
            state.snapshot_response = None;
            (state.snapshot_dialog.take(), state.snapshot_save.take())
        };
        if let Some(dialog) = dialog {
            dialog.hide();
        }
        if let Some(save) = save {
            save.cancel();
        }
        self.update_buttons();
    }

    /// Stops the recording, or asks where to save a new one.
    fn choose_recording(self: &Rc<Self>) {
        {
            let mut state = self.state.borrow_mut();
            if state.closed || state.recording_starting || state.recording_stopping {
                return;
            }
            if let Some(recorder) = &state.recording {
                recorder.stop();
                state.recording_stopping = true;
                drop(state);
                self.update_buttons();
                return;
            }
            if state.stream.is_none() || state.recording_dialog.is_some() {
                return;
            }
        }
        let Some(window) = (self.window)() else {
            return;
        };
        let dialog = gtk::FileChooserNative::new(
            Some("Save Recording"),
            Some(&window),
            gtk::FileChooserAction::Save,
            Some("Start Recording"),
            Some("Cancel"),
        );
        dialog.set_modal(true);
        dialog.set_current_name(&timestamped_filename(
            &self.state.borrow().name,
            "recording",
            "mkv",
        ));
        let weak = Rc::downgrade(self);
        dialog.connect_response(move |dialog, response| {
            let Some(capture) = weak.upgrade() else {
                return;
            };
            capture.state.borrow_mut().recording_dialog = None;
            if response == gtk::ResponseType::Accept {
                if let Some(path) = dialog.file().and_then(|file| file.path()) {
                    capture.start_recording(path);
                } else {
                    capture.error(
                        "Could not record camera feed",
                        "No local recording location was selected.",
                    );
                }
            }
            capture.update_buttons();
        });
        self.state.borrow_mut().recording_dialog = Some(dialog.clone());
        self.update_buttons();
        dialog.show();
    }

    fn start_recording(self: &Rc<Self>, destination: PathBuf) {
        if let Err(error) = recording::validate_destination(&destination) {
            self.error("Could not record camera feed", &error);
            return;
        }
        let request = {
            let state = self.state.borrow();
            if state.closed || state.recording.is_some() {
                return;
            }
            let Some(stream) = &state.stream else {
                drop(state);
                self.error(
                    "Could not record camera feed",
                    "The stream is no longer active.",
                );
                return;
            };
            recording::Request {
                uri: stream.uri.clone(),
                username: state.username.clone(),
                password: state.password.clone(),
                destination,
            }
        };
        match recording::Recording::start(request) {
            Ok(recorder) => {
                let mut state = self.state.borrow_mut();
                state.recording = Some(recorder);
                state.recording_starting = true;
                drop(state);
                self.ensure_poll();
            }
            Err(error) => self.error("Could not record camera feed", &error),
        }
        self.update_buttons();
    }

    /// Collects the snapshot and recording workers' results.
    fn collect(self: &Rc<Self>) {
        let snapshot = self
            .state
            .borrow()
            .snapshot_response
            .as_ref()
            .map(Receiver::try_recv);
        match snapshot {
            Some(Ok(result)) => {
                self.state.borrow_mut().snapshot_response = None;
                match result {
                    Ok(bytes) => self.save_snapshot(bytes),
                    Err(error) => self.error("Could not capture snapshot", error),
                }
                self.update_buttons();
            }
            Some(Err(TryRecvError::Disconnected)) => {
                self.state.borrow_mut().snapshot_response = None;
                self.update_buttons();
                self.error(
                    "Could not capture snapshot",
                    "The snapshot worker ended unexpectedly.",
                );
            }
            Some(Err(TryRecvError::Empty)) | None => {}
        }
        let event = self
            .state
            .borrow()
            .recording
            .as_ref()
            .map(|recorder| recorder.try_event());
        let failure = match event {
            Some(Ok(recording::Event::Started)) => {
                self.state.borrow_mut().recording_starting = false;
                self.update_buttons();
                return;
            }
            Some(Ok(recording::Event::Finished)) => None,
            Some(Ok(recording::Event::Failed(error))) => Some(error),
            Some(Err(TryRecvError::Disconnected)) => {
                Some("The recording worker ended unexpectedly.".to_owned())
            }
            Some(Err(TryRecvError::Empty)) | None => return,
        };
        let mut state = self.state.borrow_mut();
        state.recording = None;
        state.recording_starting = false;
        state.recording_stopping = false;
        drop(state);
        self.update_buttons();
        if let Some(error) = failure {
            self.error("Could not record camera feed", &error);
        }
    }

    /// Ends this view's captures: an unsaved snapshot is dropped, and a
    /// recording is stopped and finalized in the background, reporting a
    /// failure over `report_to`.
    pub(crate) fn close(&self, report_to: Option<glib::WeakRef<gtk::Window>>) {
        self.cancel_snapshot();
        let (recording_dialog, recorder) = {
            let mut state = self.state.borrow_mut();
            state.closed = true;
            state.recording_starting = false;
            state.recording_stopping = false;
            state.stream = None;
            (state.recording_dialog.take(), state.recording.take())
        };
        if let Some(dialog) = recording_dialog {
            dialog.hide();
        }
        if let Some(recorder) = recorder {
            crate::finalize::finish_in_background(recorder, report_to);
        }
        self.update_buttons();
    }
}

/// Encodes the frame `player` shows as a JPEG.
pub(crate) fn capture_frame(player: &gst::Element) -> Result<Vec<u8>, &'static str> {
    let caps = gst::Caps::builder("image/jpeg").build();
    let sample = player
        .emit_by_name::<Option<gst::Sample>>("convert-sample", &[&caps])
        .ok_or("No video frame is available, or the GStreamer JPEG encoder is missing.")?;
    let buffer = sample
        .buffer()
        .ok_or("The captured video frame is empty.")?;
    let map = buffer
        .map_readable()
        .map_err(|_| "Could not read the captured video frame.")?;
    Ok(map.as_slice().to_vec())
}

fn suggested_filename(name: &str, kind: &str, extension: &str, timestamp: &str) -> String {
    let stem: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .collect();
    format!(
        "{}-{kind}-{timestamp}.{extension}",
        if stem.is_empty() { "camera" } else { &stem }
    )
}

fn timestamped_filename(name: &str, kind: &str, extension: &str) -> String {
    let timestamp = chrono::Local::now()
        .format("%Y-%m-%d_%H-%M-%S%.3f")
        .to_string();
    suggested_filename(name, kind, extension, &timestamp)
}

#[cfg(test)]
mod tests {
    use super::{capture_frame, suggested_filename};
    use gst::prelude::*;
    use gstreamer as gst;

    #[test]
    fn captures_decoded_frame_as_jpeg() {
        gst::init().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.avi");
        let generator = gst::parse::launch(
            "videotestsrc num-buffers=10 ! video/x-raw,width=64,height=48,framerate=10/1 ! jpegenc ! avimux ! filesink name=output",
        )
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        generator
            .by_name("output")
            .unwrap()
            .set_property("location", path.to_str().unwrap());
        generator.set_state(gst::State::Playing).unwrap();
        let message = generator
            .bus()
            .unwrap()
            .timed_pop_filtered(
                gst::ClockTime::from_seconds(10),
                &[gst::MessageType::Eos, gst::MessageType::Error],
            )
            .expect("video generation timed out");
        assert!(
            matches!(message.view(), gst::MessageView::Eos(_)),
            "{message:?}"
        );
        generator.set_state(gst::State::Null).unwrap();

        let sink = gst::ElementFactory::make("fakesink").build().unwrap();
        let player = gst::ElementFactory::make("playbin")
            .property("uri", url::Url::from_file_path(path).unwrap().as_str())
            .property("video-sink", sink)
            .build()
            .unwrap();
        assert!(capture_frame(&player).is_err());
        player.set_state(gst::State::Paused).unwrap();
        let (result, current, _) = player.state(gst::ClockTime::from_seconds(10));
        result.unwrap();
        assert_eq!(current, gst::State::Paused);
        let jpeg = capture_frame(&player).unwrap();
        assert!(jpeg.starts_with(&[0xff, 0xd8, 0xff]));
        assert!(jpeg.ends_with(&[0xff, 0xd9]));
        player.set_state(gst::State::Null).unwrap();
    }

    #[test]
    fn capture_filenames_include_safe_camera_name_and_timestamp() {
        assert_eq!(
            suggested_filename(
                "Front / Door",
                "recording",
                "mkv",
                "2026-11-21_13-05-09.123"
            ),
            "Front---Door-recording-2026-11-21_13-05-09.123.mkv"
        );
        assert_eq!(
            suggested_filename("", "snapshot", "jpg", "2026-11-21_13-05-09.123"),
            "camera-snapshot-2026-11-21_13-05-09.123.jpg"
        );
    }
}
