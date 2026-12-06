//! A recording as a camera view sees it: its events arrive on the main
//! loop as they happen, and once the view closes, it finishes in the
//! background.

use std::cell::RefCell;
use std::rc::Rc;

use adw::prelude::*;
use adw::{glib, gtk};
use tokio::sync::mpsc;

const WORKER_ENDED: &str = "The recording worker ended unexpectedly.";

/// A recording that no view shows any more.
struct Background {
    /// Where to report a failure, while that window is visible.
    parent: Option<glib::WeakRef<gtk::Window>>,
    /// Keeps the application running until the file is finalized.
    _hold: Option<gtk::gio::ApplicationHoldGuard>,
}

pub(crate) struct Recorder {
    recording: recording::Recording,
    background: RefCell<Option<Background>>,
}

impl Recorder {
    /// Starts `request`'s recording. Until [`finish_in_background`] is
    /// called, `on_event` gets its events on the main loop: `Started`, then
    /// `Finished` or `Failed` as the last one, also if the worker ends
    /// without saying how.
    ///
    /// [`finish_in_background`]: Self::finish_in_background
    pub(crate) fn start(
        request: recording::Request,
        on_event: impl Fn(recording::Event) + 'static,
    ) -> Result<Rc<Self>, String> {
        let (sender, mut events) = mpsc::unbounded_channel();
        let recording = recording::Recording::start(request, move |event| {
            let _ = sender.send(event);
        })?;
        let recorder = Rc::new(Self {
            recording,
            background: RefCell::new(None),
        });
        // The task keeps the recording until it ends, so dropping the view
        // never cuts it short.
        let follower = Rc::clone(&recorder);
        glib::spawn_future_local(async move {
            loop {
                let event = events
                    .recv()
                    .await
                    .unwrap_or_else(|| recording::Event::Failed(WORKER_ENDED.into()));
                let last = event != recording::Event::Started;
                if let Some(background) = &*follower.background.borrow() {
                    if let recording::Event::Failed(error) = &event {
                        background.report(error);
                    }
                } else {
                    on_event(event);
                }
                if last {
                    // Lets the application quit, if it waited for this.
                    follower.background.borrow_mut().take();
                    break;
                }
            }
        });
        Ok(recorder)
    }

    /// Requests a clean stop; the outcome arrives as an event.
    pub(crate) fn stop(&self) {
        self.recording.stop();
    }

    /// Stops the recording for a view that is closing. It finishes without
    /// sending events, keeping the application running until its file is
    /// finalized. A failure is shown over `parent` while that is visible,
    /// and printed otherwise.
    pub(crate) fn finish_in_background(&self, parent: Option<glib::WeakRef<gtk::Window>>) {
        self.recording.stop();
        *self.background.borrow_mut() = Some(Background {
            parent,
            _hold: gtk::gio::Application::default().map(|app| app.hold()),
        });
    }
}

impl Background {
    fn report(&self, error: &str) {
        if let Some(window) = self
            .parent
            .as_ref()
            .and_then(|window| window.upgrade())
            .filter(|window| window.is_visible())
        {
            let dialog = adw::MessageDialog::new(
                Some(&window),
                Some("Could not finalize recording"),
                Some(error),
            );
            dialog.add_response("close", "Close");
            dialog.present();
        } else {
            eprintln!("Could not finalize recording: {error}");
        }
    }
}

#[cfg(test)]
#[path = "../../../test-support/rtsp_camera.rs"]
mod rtsp_camera;

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::testing::with_main_context;

    /// A recording from a camera that accepts the connection but never
    /// answers, so it ends with nothing recorded once it is stopped.
    fn silent_recording(
        camera: &std::net::TcpListener,
        dir: &tempfile::TempDir,
    ) -> recording::Request {
        recording::Request {
            uri: format!("rtsp://{}/stream", camera.local_addr().unwrap()),
            username: String::new(),
            password: String::new(),
            destination: dir.path().join("clip.mkv"),
        }
    }

    fn run_until(context: &glib::MainContext, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < deadline, "timed out");
            context.iteration(true);
        }
    }

    // The main loop is shared, so both checks share one test.
    #[test]
    fn events_reach_the_view_until_it_closes() {
        with_main_context(|context| {
            let camera = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let dir = tempfile::tempdir().unwrap();

            // While a view shows it, the outcome reaches the view.
            let events = Rc::new(RefCell::new(Vec::new()));
            let seen = Rc::clone(&events);
            let recorder = Recorder::start(silent_recording(&camera, &dir), move |event| {
                seen.borrow_mut().push(event);
            })
            .unwrap();
            let _connection = camera.accept().unwrap();
            recorder.stop();
            run_until(context, || !events.borrow().is_empty());
            assert!(matches!(
                events.borrow().as_slice(),
                [recording::Event::Failed(_)]
            ));

            // A camera that streams: the recording starts, and finishes once
            // stopped.
            let events = Rc::new(RefCell::new(Vec::new()));
            let seen = Rc::clone(&events);
            let recorder = Recorder::start(
                recording::Request {
                    uri: super::rtsp_camera::serve(true),
                    destination: dir.path().join("streamed.mkv"),
                    ..silent_recording(&camera, &dir)
                },
                move |event| seen.borrow_mut().push(event),
            )
            .unwrap();
            run_until(context, || !events.borrow().is_empty());
            assert_eq!(*events.borrow(), [recording::Event::Started]);
            recorder.stop();
            run_until(context, || events.borrow().len() == 2);
            assert_eq!(
                *events.borrow(),
                [recording::Event::Started, recording::Event::Finished]
            );

            // Once the view has closed, the recording finishes on its own,
            // without events, and is released when it has.
            let events = Rc::new(RefCell::new(Vec::new()));
            let seen = Rc::clone(&events);
            let recorder = Recorder::start(silent_recording(&camera, &dir), move |event| {
                seen.borrow_mut().push(event);
            })
            .unwrap();
            let _connection = camera.accept().unwrap();
            recorder.finish_in_background(None);
            let released = Rc::downgrade(&recorder);
            drop(recorder);
            run_until(context, || released.upgrade().is_none());
            assert!(events.borrow().is_empty());
        });
    }
}
