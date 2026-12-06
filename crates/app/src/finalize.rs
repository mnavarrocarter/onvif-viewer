//! Finishing a recording after the window that started it has closed.

use std::sync::mpsc::TryRecvError;
use std::time::Duration;

use adw::prelude::*;
use adw::{glib, gtk};

/// Stops `recorder` and keeps the application alive until its file is
/// finalized, so quitting cannot kill the worker before the muxer has written
/// its index. A failure is shown over `parent` while it is still visible, and
/// printed otherwise.
pub(crate) fn finish_in_background(
    recorder: recording::Recording,
    parent: Option<glib::WeakRef<gtk::Window>>,
) {
    recorder.stop();
    let hold = gtk::gio::Application::default().map(|app| app.hold());
    glib::timeout_add_local(Duration::from_millis(100), move || {
        let _hold = &hold;
        match recorder.try_event() {
            Ok(recording::Event::Finished) => glib::ControlFlow::Break,
            Ok(recording::Event::Failed(error)) => {
                if let Some(window) = parent
                    .as_ref()
                    .and_then(|window| window.upgrade())
                    .filter(|window| window.is_visible())
                {
                    let dialog = adw::MessageDialog::new(
                        Some(&window),
                        Some("Could not finalize recording"),
                        Some(&error),
                    );
                    dialog.add_response("close", "Close");
                    dialog.present();
                } else {
                    eprintln!("Could not finalize recording: {error}");
                }
                glib::ControlFlow::Break
            }
            Err(TryRecvError::Disconnected) => {
                eprintln!("The recording worker ended unexpectedly while finalizing.");
                glib::ControlFlow::Break
            }
            Ok(recording::Event::Started) | Err(TryRecvError::Empty) => glib::ControlFlow::Continue,
        }
    });
}
