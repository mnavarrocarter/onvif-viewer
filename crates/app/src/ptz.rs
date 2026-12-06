use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Duration;

use adw::prelude::*;
use adw::{glib, gtk};
use tokio::sync::watch;

use crate::storage::Source;
use crate::timer::SingleTimer;

const PTZ_RENEW_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Clone)]
struct PtzTarget {
    source: Source,
    token: String,
    generation: u64,
}

#[derive(Clone, Default)]
struct PtzRequest {
    target: Option<PtzTarget>,
    direction: (f32, f32),
    shutdown: bool,
}

enum PtzEvent {
    Supported(u64, bool),
    Error(u64, String),
}

// One worker serializes movement and stop requests across profile changes.
async fn run_ptz(mut requests: watch::Receiver<PtzRequest>, events: mpsc::Sender<PtzEvent>) {
    let mut current: Option<(onvif::Camera, String, u64, u64)> = None;
    let mut lease: Option<crate::ptz_lease::Lease> = None;
    let mut moving = false;
    let mut failed_generation = None;
    loop {
        let request = requests.borrow_and_update().clone();
        let generation = request.target.as_ref().map(|target| target.generation);
        if current.as_ref().map(|(_, _, generation, _)| *generation) != generation
            || request.shutdown
        {
            if let Some((camera, token, old_generation, _)) = current.take()
                && moving
            {
                match camera.ptz_stop(&token).await {
                    Ok(()) => {
                        if let Some(lease) = lease.take() {
                            lease.stopped();
                        }
                    }
                    Err(error) => {
                        lease.take();
                        let _ = events.send(PtzEvent::Error(old_generation, error.to_string()));
                    }
                }
                moving = false;
            }
            if request.shutdown {
                break;
            }
        }
        if current.is_none()
            && failed_generation != generation
            && let Some(target) = &request.target
        {
            let result = async {
                let camera = onvif::connect(
                    &target.source.address,
                    &target.source.username,
                    &target.source.password,
                )
                .await?;
                let supported = camera.ptz_supported(&target.token).await?;
                Ok::<_, onvif::Error>((camera, supported))
            }
            .await;
            match result {
                Ok((camera, supported)) => {
                    let _ = events.send(PtzEvent::Supported(target.generation, supported));
                    if supported {
                        current = Some((
                            camera,
                            target.token.clone(),
                            target.generation,
                            target.source.id,
                        ));
                    } else {
                        failed_generation = generation;
                    }
                }
                Err(error) => {
                    failed_generation = generation;
                    let _ = events.send(PtzEvent::Error(target.generation, error.to_string()));
                }
            }
            continue;
        }
        if let Some((camera, token, generation, camera_id)) = &current {
            let result = if request.direction != (0.0, 0.0) {
                if lease.is_none() {
                    lease = crate::ptz_lease::Lease::acquire(*camera_id);
                    if lease.is_none() {
                        failed_generation = Some(*generation);
                        let _ = events.send(PtzEvent::Error(
                            *generation,
                            "Another viewer controls this camera.".into(),
                        ));
                        current = None;
                        continue;
                    }
                }
                moving = true;
                camera
                    .ptz_move(token, request.direction.0, request.direction.1)
                    .await
            } else if moving {
                moving = false;
                let result = camera.ptz_stop(token).await;
                if result.is_ok() {
                    if let Some(lease) = lease.take() {
                        lease.stopped();
                    }
                } else {
                    lease.take();
                }
                result
            } else {
                if requests.changed().await.is_err() {
                    break;
                }
                continue;
            };
            if let Err(error) = result {
                // A failed move may still have reached the camera.
                if moving {
                    if let Err(stop_error) = camera.ptz_stop(token).await {
                        lease.take();
                        let _ = events.send(PtzEvent::Error(*generation, stop_error.to_string()));
                    } else if let Some(lease) = lease.take() {
                        lease.stopped();
                    }
                    moving = false;
                }
                failed_generation = Some(*generation);
                let _ = events.send(PtzEvent::Error(*generation, error.to_string()));
                current = None;
                continue;
            }
        }
        if moving {
            tokio::select! {
                _ = tokio::time::sleep(PTZ_RENEW_INTERVAL) => {},
                changed = requests.changed() => if changed.is_err() { break; },
            }
        } else if requests.changed().await.is_err() {
            break;
        }
    }
}

/// The arrow-key pan/tilt control of one camera view. Its worker thread,
/// which checks support, moves the camera and keeps a camera connection, is
/// only started when the control is first turned on, so a grid of cameras
/// nobody steers does not keep one per tile.
pub(crate) struct PtzControl {
    button: gtk::ToggleButton,
    request: RefCell<Option<watch::Sender<PtzRequest>>>,
    events: RefCell<Option<Receiver<PtzEvent>>>,
    /// Collects the worker's events while it runs.
    events_poll: SingleTimer,
    /// What the worker controls once it starts.
    target: RefCell<Option<PtzTarget>>,
    generation: Cell<u64>,
    keys: Cell<[bool; 4]>,
    stopped: Cell<bool>,
    on_error: Box<dyn Fn(String)>,
}

impl PtzControl {
    pub(crate) fn new(
        source: Source,
        token: Option<String>,
        on_error: impl Fn(String) + 'static,
    ) -> Rc<Self> {
        let button = gtk::ToggleButton::new();
        button.add_css_class("flat");
        button.add_css_class("circular");
        button.set_sensitive(false);
        let icon = gtk::DrawingArea::new();
        icon.set_content_width(16);
        icon.set_content_height(16);
        let button_weak = button.downgrade();
        icon.set_draw_func(move |_, cr, width, height| {
            if button_weak
                .upgrade()
                .is_some_and(|button| button.is_active())
            {
                cr.set_source_rgb(0.2, 0.9, 0.35);
            } else {
                cr.set_source_rgb(1.0, 1.0, 1.0);
            }
            cr.set_line_width(1.7);
            cr.set_line_cap(gtk::cairo::LineCap::Round);
            cr.set_line_join(gtk::cairo::LineJoin::Round);
            let x = f64::from(width) / 2.0;
            let y = f64::from(height) / 2.0;
            cr.move_to(x - 6.0, y);
            cr.line_to(x + 6.0, y);
            cr.move_to(x, y - 6.0);
            cr.line_to(x, y + 6.0);
            for (dx, dy) in [(-1.0, 0.0), (1.0, 0.0), (0.0, -1.0), (0.0, 1.0)] {
                let (tip_x, tip_y) = (x + dx * 6.0, y + dy * 6.0);
                cr.move_to(tip_x - dx * 2.5 - dy * 2.5, tip_y - dy * 2.5 + dx * 2.5);
                cr.line_to(tip_x, tip_y);
                cr.line_to(tip_x - dx * 2.5 + dy * 2.5, tip_y - dy * 2.5 - dx * 2.5);
            }
            let _ = cr.stroke();
        });
        button.set_child(Some(&icon));
        let control = Rc::new(Self {
            button: button.clone(),
            request: RefCell::new(None),
            events: RefCell::new(None),
            events_poll: SingleTimer::default(),
            target: RefCell::new(None),
            generation: Cell::new(0),
            keys: Cell::new([false; 4]),
            stopped: Cell::new(false),
            on_error: Box::new(on_error),
        });
        let weak = Rc::downgrade(&control);
        button.connect_toggled(move |button| {
            icon.queue_draw();
            let Some(control) = weak.upgrade() else {
                return;
            };
            if button.is_active() {
                control.start_worker();
            } else {
                control.clear_keys();
            }
        });
        control.configure(source, token);
        control
    }

    /// Starts the worker for the configured target, unless it runs already.
    fn start_worker(self: &Rc<Self>) {
        if self.stopped.get() || self.request.borrow().is_some() {
            return;
        }
        let request = PtzRequest {
            target: self.target.borrow().clone(),
            ..PtzRequest::default()
        };
        if request.target.is_none() {
            return;
        }
        self.button.set_sensitive(false);
        self.button
            .set_tooltip_text(Some("Checking pan/tilt support…"));
        let (request_tx, request_rx) = watch::channel(request);
        let (event_tx, event_rx) = mpsc::channel();
        let worker = std::thread::Builder::new()
            .name("camera-ptz".into())
            .spawn(move || {
                match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime.block_on(run_ptz(request_rx, event_tx)),
                    Err(error) => {
                        let _ = event_tx.send(PtzEvent::Error(0, error.to_string()));
                    }
                }
            });
        if worker.is_err() {
            self.deactivate();
            self.button.set_sensitive(false);
            self.button
                .set_tooltip_text(Some("Could not start the pan/tilt worker"));
            (self.on_error)("Could not start the pan/tilt worker.".into());
            return;
        }
        *self.request.borrow_mut() = Some(request_tx);
        *self.events.borrow_mut() = Some(event_rx);
        let weak = Rc::downgrade(self);
        self.events_poll.start(Duration::from_millis(100), move || {
            let Some(control) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            control.poll();
            if control.stopped.get() || control.events.borrow().is_none() {
                glib::ControlFlow::Break
            } else {
                glib::ControlFlow::Continue
            }
        });
    }

    pub(crate) fn button(&self) -> gtk::ToggleButton {
        self.button.clone()
    }

    pub(crate) fn configure(&self, source: Source, token: Option<String>) {
        self.deactivate();
        let generation = self.generation.get().wrapping_add(1);
        self.generation.set(generation);
        let target = token.map(|token| PtzTarget {
            source,
            token,
            generation,
        });
        let available = target.is_some();
        *self.target.borrow_mut() = target.clone();
        if self.stopped.get() {
            return;
        }
        if let Some(sender) = &*self.request.borrow() {
            self.button.set_sensitive(false);
            self.button
                .set_tooltip_text(Some("Checking pan/tilt support…"));
            sender.send_modify(|request| {
                request.direction = (0.0, 0.0);
                request.target = target;
            });
        } else {
            // Support is checked once the control is first turned on.
            self.button.set_sensitive(available);
            self.button.set_tooltip_text(Some(if available {
                "Enable arrow-key pan and tilt"
            } else {
                "Pan and tilt are not available for this camera"
            }));
        }
    }

    fn clear_keys(&self) {
        self.keys.set([false; 4]);
        if let Some(sender) = &*self.request.borrow() {
            sender.send_modify(|request| request.direction = (0.0, 0.0));
        }
    }

    pub(crate) fn deactivate(&self) {
        self.button.set_active(false);
        self.clear_keys();
    }

    pub(crate) fn shutdown(&self) {
        if !self.stopped.replace(true) {
            self.deactivate();
            self.button.set_sensitive(false);
            if let Some(sender) = &*self.request.borrow() {
                sender.send_modify(|request| request.shutdown = true);
            }
        }
    }

    pub(crate) fn handle_key(&self, key: gtk::gdk::Key, pressed: bool) -> bool {
        let index = match key {
            gtk::gdk::Key::Left => 0,
            gtk::gdk::Key::Right => 1,
            gtk::gdk::Key::Up => 2,
            gtk::gdk::Key::Down => 3,
            _ => return false,
        };
        if !self.button.is_active() {
            return false;
        }
        let mut keys = self.keys.get();
        if keys[index] != pressed {
            keys[index] = pressed;
            self.keys.set(keys);
            let direction = (
                (i32::from(keys[1]) - i32::from(keys[0])) as f32 * 0.5,
                (i32::from(keys[2]) - i32::from(keys[3])) as f32 * 0.5,
            );
            if let Some(sender) = &*self.request.borrow() {
                sender.send_modify(|request| request.direction = direction);
            }
        }
        true
    }

    fn poll(&self) {
        loop {
            let event = self.events.borrow().as_ref().map(Receiver::try_recv);
            match event {
                Some(Ok(PtzEvent::Supported(generation, supported))) => {
                    if generation == self.generation.get() {
                        if !supported {
                            self.deactivate();
                        }
                        self.button.set_sensitive(supported);
                        self.button.set_tooltip_text(Some(if supported {
                            "Enable arrow-key pan and tilt"
                        } else {
                            "Pan and tilt are not supported for this profile"
                        }));
                    }
                }
                Some(Ok(PtzEvent::Error(generation, error))) => {
                    if generation == self.generation.get() || generation == 0 {
                        self.deactivate();
                        self.button.set_sensitive(false);
                    }
                    (self.on_error)(error);
                }
                Some(Err(TryRecvError::Disconnected)) => {
                    *self.events.borrow_mut() = None;
                    self.deactivate();
                    self.button.set_sensitive(false);
                    (self.on_error)("The pan/tilt worker ended unexpectedly.".into());
                    break;
                }
                _ => break,
            }
        }
    }
}

impl Drop for PtzControl {
    fn drop(&mut self) {
        self.shutdown();
    }
}
