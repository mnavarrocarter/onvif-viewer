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

/// Connects to the target's camera and asks whether its profile supports
/// pan and tilt.
async fn check_support(target: &PtzTarget) -> Result<(onvif::Camera, bool), onvif::Error> {
    let camera = onvif::connect(
        &target.source.address,
        &target.source.username,
        &target.source.password,
    )
    .await?;
    let supported = camera.ptz_supported(&target.token).await?;
    Ok((camera, supported))
}

/// Checks support once on a short-lived thread, so the button can show it
/// before the worker runs. Dropping the returned sender cancels the check.
fn spawn_support_check(
    target: PtzTarget,
) -> std::io::Result<(Receiver<PtzEvent>, watch::Sender<bool>)> {
    let (event_tx, event_rx) = mpsc::channel();
    let (cancel_tx, mut cancel_rx) = watch::channel(false);
    std::thread::Builder::new()
        .name("camera-ptz-check".into())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    let _ = event_tx.send(PtzEvent::Error(target.generation, error.to_string()));
                    return;
                }
            };
            let event = runtime.block_on(async {
                tokio::select! {
                    _ = cancel_rx.changed() => None,
                    result = check_support(&target) => Some(match result {
                        Ok((_, supported)) => PtzEvent::Supported(target.generation, supported),
                        Err(error) => PtzEvent::Error(target.generation, error.to_string()),
                    }),
                }
            });
            if let Some(event) = event {
                let _ = event_tx.send(event);
            }
        })?;
    Ok((event_rx, cancel_tx))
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
            match check_support(target).await {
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

/// The arrow-key pan/tilt control of one camera view. Support is checked up
/// front by a short-lived thread. The worker thread, which moves the camera
/// and keeps a camera connection, is only started when the control is first
/// turned on, so a grid of cameras nobody steers does not keep one per tile.
pub(crate) struct PtzControl {
    button: gtk::ToggleButton,
    request: RefCell<Option<watch::Sender<PtzRequest>>>,
    events: RefCell<Option<Receiver<PtzEvent>>>,
    /// The result of a running support check, and its cancellation.
    support_check: RefCell<Option<(Receiver<PtzEvent>, watch::Sender<bool>)>>,
    /// Collects the worker's and the support check's events while they run.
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
            support_check: RefCell::new(None),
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
        self.poll_events();
    }

    /// Collects events while the worker or a support check runs.
    fn poll_events(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.events_poll.start(Duration::from_millis(100), move || {
            let Some(control) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            control.poll();
            if control.stopped.get()
                || (control.events.borrow().is_none() && control.support_check.borrow().is_none())
            {
                glib::ControlFlow::Break
            } else {
                glib::ControlFlow::Continue
            }
        });
    }

    pub(crate) fn button(&self) -> gtk::ToggleButton {
        self.button.clone()
    }

    pub(crate) fn configure(self: &Rc<Self>, source: Source, token: Option<String>) {
        self.deactivate();
        let generation = self.generation.get().wrapping_add(1);
        self.generation.set(generation);
        let target = token.map(|token| PtzTarget {
            source,
            token,
            generation,
        });
        *self.target.borrow_mut() = target.clone();
        // A check for the previous target no longer matters.
        self.support_check.borrow_mut().take();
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
        } else if let Some(target) = target {
            self.button.set_sensitive(false);
            match spawn_support_check(target) {
                Ok(check) => {
                    self.button
                        .set_tooltip_text(Some("Checking pan/tilt support…"));
                    *self.support_check.borrow_mut() = Some(check);
                    self.poll_events();
                }
                Err(_) => {
                    self.button
                        .set_tooltip_text(Some("Could not check pan/tilt support"));
                }
            }
        } else {
            self.button.set_sensitive(false);
            self.button
                .set_tooltip_text(Some("Pan and tilt are not available for this camera"));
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
            self.support_check.borrow_mut().take();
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

    fn handle(&self, event: PtzEvent) {
        match event {
            PtzEvent::Supported(generation, supported) => {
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
            PtzEvent::Error(generation, error) => {
                if generation == self.generation.get() || generation == 0 {
                    self.deactivate();
                    self.button.set_sensitive(false);
                    self.button
                        .set_tooltip_text(Some("Pan and tilt are unavailable after an error"));
                }
                (self.on_error)(error);
            }
        }
    }

    fn poll(&self) {
        let checked = self
            .support_check
            .borrow()
            .as_ref()
            .map(|(events, _)| events.try_recv());
        match checked {
            Some(Ok(event)) => {
                self.support_check.borrow_mut().take();
                self.handle(event);
            }
            // The check was cancelled, or its thread ended without a result.
            Some(Err(TryRecvError::Disconnected)) => {
                self.support_check.borrow_mut().take();
            }
            Some(Err(TryRecvError::Empty)) | None => {}
        }
        loop {
            let event = self.events.borrow().as_ref().map(Receiver::try_recv);
            match event {
                Some(Ok(event)) => self.handle(event),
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

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    fn target(address: String) -> PtzTarget {
        PtzTarget {
            source: Source {
                id: 1,
                name: "Camera".into(),
                address,
                username: String::new(),
                password: String::new(),
                model: String::new(),
                serial: String::new(),
                profiles: Vec::new(),
                selected_profile: None,
                needs_credentials: false,
                invalid_address: false,
            },
            token: "profile".into(),
            generation: 7,
        }
    }

    #[test]
    fn support_check_reports_once_and_ends() {
        // Nothing listens on this port, so the connection is refused at once.
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", closed.local_addr().unwrap());
        drop(closed);
        let (events, _cancel) = spawn_support_check(target(address)).unwrap();
        let event = events.recv_timeout(Duration::from_secs(30)).unwrap();
        assert!(matches!(event, PtzEvent::Error(7, _)));
        // The thread ends after reporting.
        assert!(matches!(
            events.recv_timeout(Duration::from_secs(5)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
    }

    #[test]
    fn cancelled_support_check_ends_without_a_result() {
        // A camera that accepts the connection but never answers.
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", silent.local_addr().unwrap());
        let (events, cancel) = spawn_support_check(target(address)).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let cancelled = Instant::now();
        drop(cancel);
        assert!(matches!(
            events.recv_timeout(Duration::from_secs(5)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
        assert!(cancelled.elapsed() < Duration::from_secs(2));
        drop(silent);
    }
}
