use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use adw::prelude::*;
use adw::{glib, gtk};
use gst::prelude::*;
use gstreamer as gst;

use crate::capture::Capture;
use crate::stream::{self, Connecting, Connection, PlayerOptions, ProfileChoice};
use crate::zoom_view::ZoomView;
use viewer_core::reconnect::{self, Backoff, StartError};
use viewer_core::storage::Source;
/// A playing tile that stays out of view this long, scrolled away or with
/// its window minimized, stops streaming until it is seen again, unless its
/// sound can be heard.
const HIDDEN_GRACE: Duration = Duration::from_secs(10);

/// What a playing tile is doing, for [`next_step`].
struct Activity {
    /// The user wants the tile to play.
    playing: bool,
    /// It is connecting to the camera or playing its stream.
    streaming: bool,
    /// Its stream was closed because the tile was out of view.
    paused: bool,
    /// Its sound can be heard: it is unmuted with some volume. Someone may
    /// be listening, so it keeps playing out of view.
    audible: bool,
    hidden_since: Option<Instant>,
    retry_at: Option<Instant>,
}

#[derive(Debug, PartialEq, Eq)]
enum Step {
    Wait,
    /// Close the stream of a tile that stayed out of view.
    Pause,
    /// Connect again after a pause or a failure.
    Reconnect,
}

fn next_step(activity: &Activity, now: Instant) -> Step {
    if !activity.playing {
        return Step::Wait;
    }
    match activity.hidden_since {
        Some(since)
            if !activity.paused
                && !activity.audible
                && now.duration_since(since) >= HIDDEN_GRACE =>
        {
            Step::Pause
        }
        Some(_) => Step::Wait,
        None if !activity.streaming
            && (activity.paused || activity.retry_at.is_some_and(|at| now >= at)) =>
        {
            Step::Reconnect
        }
        None => Step::Wait,
    }
}

struct State {
    /// Whether the user wants the tile to play. It stays set while the
    /// stream waits to reconnect.
    playing: bool,
    /// When to reconnect a stream that ended or failed.
    retry_at: Option<Instant>,
    backoff: Backoff,
    /// Since when the tile has been out of view, while it is.
    hidden_since: Option<Instant>,
    /// The stream was closed because the tile was out of view.
    paused: bool,
    muted: bool,
    volume: f64,
    /// The camera connection being made.
    connecting: Option<Connecting>,
    player: Option<gst::Element>,
    poll_source: Option<glib::SourceId>,
}

pub struct GridPlayback {
    source: RefCell<Source>,
    widget: gtk::Overlay,
    picture: gtk::Picture,
    zoom: Rc<ZoomView>,
    status: adw::StatusPage,
    capture: Rc<Capture>,
    /// Called when the tile stops playing by itself.
    on_stopped: RefCell<Option<Box<dyn Fn()>>>,
    state: RefCell<State>,
}

impl GridPlayback {
    pub fn new(source: Source) -> Rc<Self> {
        let picture = gtk::Picture::new();
        picture.set_can_shrink(true);
        picture.set_keep_aspect_ratio(true);
        picture.set_hexpand(true);
        picture.set_vexpand(true);

        // A compact status page: plain text for the normal states, with an
        // error icon above it when playback failed for good.
        let status = adw::StatusPage::builder()
            .description("Stopped")
            .css_classes(["compact", "grid-status"])
            .build();
        // Wheel and drag over the status still reach the zoomed picture.
        status.set_can_target(false);
        status.set_focusable(false);
        status.set_focus_on_click(false);

        let widget = gtk::Overlay::new();
        widget.set_hexpand(true);
        widget.set_vexpand(true);
        // Keep the paintable's intrinsic resolution out of the grid's size request.
        // The picture is allocated to the overlay instead of measuring the tile.
        widget.set_child(Some(&gtk::Box::new(gtk::Orientation::Vertical, 0)));
        let zoom = ZoomView::new(&picture);
        widget.add_overlay(&zoom.widget());
        widget.add_overlay(&status);

        let weak_widget = widget.downgrade();
        let capture = Capture::new(&source, move || {
            weak_widget
                .upgrade()?
                .root()?
                .downcast::<gtk::Window>()
                .ok()
        });
        Rc::new(Self {
            source: RefCell::new(source),
            widget,
            picture,
            zoom,
            status,
            capture,
            on_stopped: RefCell::new(None),
            state: RefCell::new(State {
                playing: false,
                retry_at: None,
                backoff: Backoff::default(),
                hidden_since: None,
                paused: false,
                muted: true,
                volume: 1.0,
                connecting: None,
                player: None,
                poll_source: None,
            }),
        })
    }

    pub fn widget(&self) -> gtk::Widget {
        self.widget.clone().upcast()
    }

    /// The digital zoom of the tile's picture.
    pub fn zoom(&self) -> &Rc<ZoomView> {
        &self.zoom
    }

    /// Calls `on_stopped` whenever the tile stops playing by itself, after
    /// a failure that retrying cannot fix.
    pub fn connect_stopped(&self, on_stopped: impl Fn() + 'static) {
        *self.on_stopped.borrow_mut() = Some(Box::new(on_stopped));
    }

    pub fn snapshot_button(&self) -> &gtk::Button {
        self.capture.snapshot_button()
    }

    pub fn record_button(&self) -> &gtk::Button {
        self.capture.record_button()
    }

    fn window(&self) -> Option<gtk::Window> {
        self.widget.root()?.downcast::<gtk::Window>().ok()
    }

    /// Stops the tile for good: its stream, and its snapshot and recording,
    /// which is finalized in the background.
    pub fn close(&self) {
        self.capture
            .close(self.window().map(|window| window.downgrade()));
        self.stop();
    }

    pub fn play(self: &Rc<Self>) {
        if self.is_playing() {
            return;
        }
        // A failed connection may have left a poll waiting for its next tick.
        if let Some(source) = self.state.borrow_mut().poll_source.take() {
            source.remove();
        }
        {
            let mut state = self.state.borrow_mut();
            state.playing = true;
            state.retry_at = None;
            state.backoff.reset();
            state.paused = false;
        }
        if !self.connect_camera() {
            return;
        }
        let weak = Rc::downgrade(self);
        let source = glib::timeout_add_local(Duration::from_millis(100), move || {
            let Some(playback) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            playback.poll()
        });
        self.state.borrow_mut().poll_source = Some(source);
    }

    pub fn stop(&self) {
        if let Some(source) = self.state.borrow_mut().poll_source.take() {
            source.remove();
        }
        self.clear_playback();
        let mut state = self.state.borrow_mut();
        state.playing = false;
        state.retry_at = None;
        state.paused = false;
        drop(state);
        self.show_status("Stopped", None);
    }

    pub fn is_playing(&self) -> bool {
        self.state.borrow().playing
    }

    /// Tells the tile whether it is out of view. A playing tile that stays
    /// hidden for [`HIDDEN_GRACE`] stops streaming, and reconnects once it is
    /// visible again.
    pub fn set_hidden(&self, hidden: bool) {
        let mut state = self.state.borrow_mut();
        if state.hidden_since.is_some() != hidden {
            state.hidden_since = hidden.then(Instant::now);
        }
    }

    fn pause(&self) {
        self.clear_playback();
        let mut state = self.state.borrow_mut();
        state.paused = true;
        state.retry_at = None;
        drop(state);
        self.show_status("Paused while out of view", None);
    }

    pub fn set_muted(&self, muted: bool) {
        let mut state = self.state.borrow_mut();
        state.muted = muted;
        if let Some(player) = &state.player {
            player.set_property("mute", muted);
        }
    }

    pub fn set_volume(&self, volume: f64) {
        let volume = if volume.is_finite() {
            volume.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let mut state = self.state.borrow_mut();
        state.volume = volume;
        if let Some(player) = &state.player {
            player.set_property("volume", volume);
        }
    }

    pub fn update_source(self: &Rc<Self>, source: Source) {
        let reconnect = {
            let current = self.source.borrow();
            let current_profile = stream::lowest_resolution_profile(&current.profiles)
                .map(|profile| (&profile.token, profile.width, profile.height));
            let updated_profile = stream::lowest_resolution_profile(&source.profiles)
                .map(|profile| (&profile.token, profile.width, profile.height));
            current.address != source.address
                || current.username != source.username
                || current.password != source.password
                || current_profile != updated_profile
        };
        self.capture.set_camera(&source);
        *self.source.borrow_mut() = source;
        if reconnect {
            // The new frames may have another size, so the old crop means nothing.
            self.zoom.reset();
        }
        if reconnect && self.is_playing() {
            self.clear_playback();
            let mut state = self.state.borrow_mut();
            state.retry_at = None;
            state.backoff.reset();
            drop(state);
            self.connect_camera();
        }
    }

    fn clear_playback(&self) {
        let mut state = self.state.borrow_mut();
        state.connecting = None;
        if let Some(player) = state.player.take() {
            stream::stop_player(player);
        }
        drop(state);
        self.picture.set_paintable(gtk::gdk::Paintable::NONE);
        self.capture.set_stream(None);
    }

    /// Shows `text` over the video, with an icon above it for errors.
    fn show_status(&self, text: &str, icon: Option<&str>) {
        self.status.set_icon_name(icon);
        self.status
            .set_description(Some(&glib::markup_escape_text(text)));
        self.status.set_visible(true);
    }

    /// Stops playback for a failure that retrying cannot fix.
    fn fail(&self, message: &str) {
        self.clear_playback();
        let mut state = self.state.borrow_mut();
        state.playing = false;
        state.retry_at = None;
        drop(state);
        self.show_status(message, Some("dialog-error-symbolic"));
        if let Some(on_stopped) = &*self.on_stopped.borrow() {
            on_stopped();
        }
    }

    /// Closes a stream that ended or failed and reconnects it later, as long
    /// as the tile should still play.
    fn retry_later(&self, message: &str) {
        self.clear_playback();
        let now = Instant::now();
        let mut state = self.state.borrow_mut();
        let delay = state.backoff.next_delay(now);
        state.retry_at = Some(now + delay);
        drop(state);
        self.show_status(&reconnect::waiting_message(message, delay), None);
    }

    fn connect_camera(self: &Rc<Self>) -> bool {
        let weak = Rc::downgrade(self);
        let connecting = stream::connect(
            &self.source.borrow(),
            ProfileChoice::Lowest,
            "onvif-grid-camera",
            move |connection| {
                if let Some(playback) = weak.upgrade() {
                    playback.connected(connection);
                }
            },
        );
        let Ok(connecting) = connecting else {
            self.fail("Could not start the camera connection worker.");
            return false;
        };
        let mut state = self.state.borrow_mut();
        state.connecting = Some(connecting);
        state.paused = false;
        drop(state);
        self.show_status("Connecting to camera…", None);
        true
    }

    fn connected(&self, connection: Connection) {
        self.state.borrow_mut().connecting = None;
        match connection {
            Connection::Stream { uri, .. } => match self.start_player(&uri) {
                Ok(()) => self.status.set_visible(false),
                Err(error) if error.retry => self.retry_later(error.message),
                Err(error) => self.fail(error.message),
            },
            Connection::Failed(message) => self.retry_later(&message),
        }
    }

    fn start_player(&self, uri: &str) -> Result<(), StartError> {
        let options = {
            let state = self.state.borrow();
            PlayerOptions {
                volume: state.volume,
                muted: state.muted,
                report_drops: false,
            }
        };
        let player = stream::start_player(uri, &self.source.borrow(), &self.picture, &options)?;
        self.capture
            .set_stream(Some((&player.element, &player.uri)));
        self.state.borrow_mut().player = Some(player.element);
        Ok(())
    }

    /// Watches the stream's bus, and pauses or reconnects the stream when
    /// it is due.
    fn poll(self: &Rc<Self>) -> glib::ControlFlow {
        if !self.is_playing() {
            self.state.borrow_mut().poll_source = None;
            return glib::ControlFlow::Break;
        }
        let player = self.state.borrow().player.clone();
        if let Some(bus) = player.as_ref().and_then(|player| player.bus()) {
            while let Some(message) = bus.pop() {
                match message.view() {
                    gst::MessageView::Error(_) | gst::MessageView::Eos(_) => {
                        self.retry_later("The stream ended or could not be played.");
                        break;
                    }
                    gst::MessageView::StateChanged(change)
                        if change.current() == gst::State::Playing
                            && change.src() == player.as_ref().map(|p| p.upcast_ref()) =>
                    {
                        self.state.borrow_mut().backoff.playing(Instant::now());
                    }
                    _ => {}
                }
            }
        }
        let step = {
            let mut state = self.state.borrow_mut();
            let step = next_step(
                &Activity {
                    playing: state.playing,
                    streaming: state.connecting.is_some() || state.player.is_some(),
                    paused: state.paused,
                    audible: !state.muted && state.volume > 0.0,
                    hidden_since: state.hidden_since,
                    retry_at: state.retry_at,
                },
                Instant::now(),
            );
            if step == Step::Reconnect {
                state.retry_at = None;
            }
            step
        };
        match step {
            Step::Pause => self.pause(),
            Step::Reconnect => {
                self.connect_camera();
            }
            Step::Wait => {}
        }
        if self.is_playing() {
            glib::ControlFlow::Continue
        } else {
            self.state.borrow_mut().poll_source = None;
            glib::ControlFlow::Break
        }
    }
}

impl Drop for GridPlayback {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{Activity, HIDDEN_GRACE, Step, next_step};

    #[test]
    fn reconnects_when_a_failure_delay_has_passed() {
        let now = Instant::now();
        let waiting = Activity {
            playing: true,
            streaming: false,
            paused: false,
            audible: false,
            hidden_since: None,
            retry_at: Some(now + Duration::from_secs(2)),
        };
        assert_eq!(next_step(&waiting, now), Step::Wait);
        assert_eq!(
            next_step(&waiting, now + Duration::from_secs(2)),
            Step::Reconnect
        );
        let stopped = Activity {
            playing: false,
            ..waiting
        };
        assert_eq!(
            next_step(&stopped, now + Duration::from_secs(2)),
            Step::Wait
        );
    }

    #[test]
    fn pauses_a_hidden_tile_and_resumes_it_when_seen() {
        let now = Instant::now();
        let hidden = Activity {
            playing: true,
            streaming: true,
            paused: false,
            audible: false,
            hidden_since: Some(now),
            retry_at: None,
        };
        assert_eq!(next_step(&hidden, now + HIDDEN_GRACE / 2), Step::Wait);
        assert_eq!(next_step(&hidden, now + HIDDEN_GRACE), Step::Pause);
        // A tile waiting to reconnect pauses as well, instead of reconnecting
        // out of view.
        let waiting = Activity {
            streaming: false,
            retry_at: Some(now),
            ..hidden
        };
        assert_eq!(next_step(&waiting, now + HIDDEN_GRACE / 2), Step::Wait);
        assert_eq!(next_step(&waiting, now + HIDDEN_GRACE), Step::Pause);
        let paused = Activity {
            streaming: false,
            paused: true,
            ..hidden
        };
        assert_eq!(next_step(&paused, now + HIDDEN_GRACE * 2), Step::Wait);
        let seen = Activity {
            hidden_since: None,
            ..paused
        };
        assert_eq!(next_step(&seen, now), Step::Reconnect);
        let stopped = Activity {
            playing: false,
            ..hidden
        };
        assert_eq!(next_step(&stopped, now + HIDDEN_GRACE), Step::Wait);
    }

    #[test]
    fn keeps_playing_a_hidden_tile_that_can_be_heard() {
        let now = Instant::now();
        let audible = Activity {
            playing: true,
            streaming: true,
            paused: false,
            audible: true,
            hidden_since: Some(now),
            retry_at: None,
        };
        assert_eq!(next_step(&audible, now + HIDDEN_GRACE * 10), Step::Wait);
        // Muted while out of view, it pauses once the grace period is over.
        let muted = Activity {
            audible: false,
            ..audible
        };
        assert_eq!(next_step(&muted, now + HIDDEN_GRACE), Step::Pause);
    }
}
