use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use adw::{glib, gtk};
use tokio::sync::{mpsc, oneshot, watch};

use viewer_core::storage::Source;

const PTZ_RENEW_INTERVAL: Duration = Duration::from_millis(500);
/// How long the worker waits for a stop when it leaves a camera. The camera
/// also stops by itself once the movement's timeout expires.
const PTZ_STOP_TIMEOUT: Duration = Duration::from_secs(3);
const RECONNECT_MIN: Duration = Duration::from_secs(1);
const RECONNECT_MAX: Duration = Duration::from_secs(30);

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

#[derive(Debug)]
enum PtzEvent {
    Supported(u64, bool),
    /// Pan and tilt failed, and stay off until the target changes.
    Error(u64, String),
    /// The camera stopped answering, and the worker reconnects by itself. The
    /// message comes with the first failure of a series only.
    Reconnecting(u64, Option<String>),
    /// Another viewer controls the camera. Movement starts once it stops.
    Busy(u64),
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
/// before the worker runs. The thread passes its answer to `report`, or
/// drops it without one if the check is cancelled by dropping the returned
/// sender.
fn spawn_support_check(
    target: PtzTarget,
    report: impl FnOnce(PtzEvent) + Send + 'static,
) -> std::io::Result<watch::Sender<bool>> {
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
                    report(PtzEvent::Error(target.generation, error.to_string()));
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
                report(event);
            }
        })?;
    Ok(cancel_tx)
}

/// The camera the worker is connected to.
struct Connection {
    camera: onvif::Camera,
    token: String,
    generation: u64,
    camera_id: u64,
}

/// When the worker next connects to a camera that stopped answering.
struct Retry {
    generation: u64,
    at: tokio::time::Instant,
    /// The wait after the next failure.
    next_delay: Duration,
}

/// What the worker knows about failures of the current target.
#[derive(Default)]
struct Failures {
    /// A target whose pan and tilt are unsupported or failed for good.
    unavailable: Option<u64>,
    retry: Option<Retry>,
}

impl Failures {
    /// Records a failure. Network errors are retried with a growing delay;
    /// any other error turns pan and tilt off until the target changes.
    fn record(&mut self, generation: u64, error: onvif::Error, events: &dyn Fn(PtzEvent)) {
        if !error.is_network() {
            self.unavailable = Some(generation);
            events(PtzEvent::Error(generation, error.to_string()));
            return;
        }
        let previous = self
            .retry
            .take()
            .filter(|retry| retry.generation == generation);
        let delay = previous
            .as_ref()
            .map_or(RECONNECT_MIN, |retry| retry.next_delay);
        self.retry = Some(Retry {
            generation,
            at: tokio::time::Instant::now() + delay,
            next_delay: (delay * 2).min(RECONNECT_MAX),
        });
        let message = previous.is_none().then(|| error.to_string());
        events(PtzEvent::Reconnecting(generation, message));
    }

    /// When the next connection attempt to this target may start.
    fn retry_at(&self, generation: u64) -> Option<tokio::time::Instant> {
        self.retry
            .as_ref()
            .filter(|retry| retry.generation == generation)
            .map(|retry| retry.at)
    }
}

/// Returns once the target changes or the control shuts down. It watches a
/// copy of the receiver, so the worker still sees every change itself.
async fn retargeted(mut requests: watch::Receiver<PtzRequest>, generation: u64) {
    while requests.changed().await.is_ok() {
        let request = requests.borrow();
        if request.shutdown
            || request.target.as_ref().map(|target| target.generation) != Some(generation)
        {
            return;
        }
    }
}

/// Stops a camera the worker is leaving, without waiting long for it.
async fn stop_before_leaving(
    connection: &Connection,
    lease: &mut Option<viewer_core::ptz_lease::Lease>,
    events: &dyn Fn(PtzEvent),
) {
    let stop = connection.camera.ptz_stop(&connection.token);
    match tokio::time::timeout(PTZ_STOP_TIMEOUT, stop).await {
        Ok(Ok(())) => {
            if let Some(lease) = lease.take() {
                lease.stopped();
            }
        }
        Ok(Err(error)) => {
            lease.take();
            events(PtzEvent::Error(connection.generation, error.to_string()));
        }
        // The lease is released once the movement's timeout has passed.
        Err(_) => {
            lease.take();
        }
    }
}

// One worker serializes movement and stop requests across profile changes.
// Every camera request is abandoned when the request changes, so a new
// direction, a new target or shutdown never waits for a slow camera.
async fn run_ptz(mut requests: watch::Receiver<PtzRequest>, events: impl Fn(PtzEvent)) {
    let mut connection: Option<Connection> = None;
    let mut lease: Option<viewer_core::ptz_lease::Lease> = None;
    let mut moving = false;
    let mut busy_reported = false;
    let mut failures = Failures::default();
    loop {
        let request = requests.borrow_and_update().clone();
        // The control is gone once its sender is dropped.
        let shutdown = request.shutdown || requests.has_changed().is_err();
        let generation = request.target.as_ref().map(|target| target.generation);
        if shutdown || connection.as_ref().map(|c| c.generation) != generation {
            if let Some(old) = connection.take()
                && moving
            {
                stop_before_leaving(&old, &mut lease, &events).await;
            }
            moving = false;
            lease.take();
            busy_reported = false;
            if shutdown {
                break;
            }
        }
        let Some(target) = &request.target else {
            let _ = requests.changed().await;
            continue;
        };
        let Some(current) = &connection else {
            if failures.unavailable == Some(target.generation) {
                let _ = requests.changed().await;
                continue;
            }
            if let Some(at) = failures.retry_at(target.generation)
                && tokio::time::Instant::now() < at
            {
                tokio::select! {
                    _ = tokio::time::sleep_until(at) => {}
                    _ = requests.changed() => {}
                }
                continue;
            }
            // Key presses do not abandon a connection attempt; a new target does.
            let result = tokio::select! {
                result = check_support(target) => result,
                () = retargeted(requests.clone(), target.generation) => continue,
            };
            match result {
                Ok((camera, supported)) => {
                    failures.retry = None;
                    events(PtzEvent::Supported(target.generation, supported));
                    if supported {
                        connection = Some(Connection {
                            camera,
                            token: target.token.clone(),
                            generation: target.generation,
                            camera_id: target.source.id,
                        });
                    } else {
                        failures.unavailable = Some(target.generation);
                    }
                }
                Err(error) => failures.record(target.generation, error, &events),
            }
            continue;
        };
        let result = if request.direction != (0.0, 0.0) {
            if lease.is_none() {
                lease = viewer_core::ptz_lease::Lease::acquire(current.camera_id);
                if lease.is_none() {
                    // Another viewer is moving the camera. Keep trying while
                    // the key is held, and say so once.
                    if !busy_reported {
                        busy_reported = true;
                        events(PtzEvent::Busy(current.generation));
                    }
                    tokio::select! {
                        _ = tokio::time::sleep(PTZ_RENEW_INTERVAL) => {}
                        _ = requests.changed() => {}
                    }
                    continue;
                }
            }
            busy_reported = false;
            moving = true;
            let (x, y) = request.direction;
            tokio::select! {
                result = current.camera.ptz_move(&current.token, x, y) => result,
                _ = requests.changed() => continue,
            }
        } else if moving {
            let result = tokio::select! {
                result = current.camera.ptz_stop(&current.token) => result,
                // Still moving, so the stop is sent again.
                _ = requests.changed() => continue,
            };
            moving = false;
            match result {
                Ok(()) => {
                    if let Some(lease) = lease.take() {
                        lease.stopped();
                    }
                }
                Err(_) => {
                    lease.take();
                }
            }
            result
        } else {
            busy_reported = false;
            let _ = requests.changed().await;
            continue;
        };
        if let Err(error) = result {
            // A failed move may still have reached the camera.
            if moving {
                stop_before_leaving(current, &mut lease, &events).await;
                moving = false;
            }
            let generation = current.generation;
            connection = None;
            failures.record(generation, error, &events);
            continue;
        }
        if moving {
            tokio::select! {
                _ = tokio::time::sleep(PTZ_RENEW_INTERVAL) => {}
                _ = requests.changed() => {}
            }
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
    /// A running support check: the task awaiting its answer, and its
    /// cancellation.
    support_check: RefCell<Option<(glib::JoinHandle<()>, watch::Sender<bool>)>>,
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
            support_check: RefCell::new(None),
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
        let (event_tx, mut events) = mpsc::unbounded_channel();
        let worker = std::thread::Builder::new()
            .name("camera-ptz".into())
            .spawn(move || {
                match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime.block_on(run_ptz(request_rx, move |event| {
                        let _ = event_tx.send(event);
                    })),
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
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while let Some(event) = events.recv().await {
                // After shutdown, the worker's last events are not shown.
                let Some(control) = weak.upgrade().filter(|control| !control.stopped.get()) else {
                    return;
                };
                control.handle(event);
            }
            // The worker ends once the control shuts down.
            if let Some(control) = weak.upgrade()
                && !control.stopped.get()
            {
                control.deactivate();
                control.button.set_sensitive(false);
                (control.on_error)("The pan/tilt worker ended unexpectedly.".into());
            }
        });
    }

    /// Abandons a running support check, whose answer no longer matters.
    fn cancel_support_check(&self) {
        let check = self.support_check.borrow_mut().take();
        if let Some((task, _cancel)) = check {
            task.abort();
        }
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
        self.cancel_support_check();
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
            let (report, answer) = oneshot::channel();
            let check = spawn_support_check(target, move |event| {
                let _ = report.send(event);
            });
            match check {
                Ok(cancel) => {
                    self.button
                        .set_tooltip_text(Some("Checking pan/tilt support…"));
                    let weak = Rc::downgrade(self);
                    let task = glib::spawn_future_local(async move {
                        let answer = answer.await;
                        let Some(control) = weak.upgrade() else {
                            return;
                        };
                        control.support_check.borrow_mut().take();
                        // Without an answer, the check's thread ended early.
                        if let Ok(event) = answer {
                            control.handle(event);
                        }
                    });
                    *self.support_check.borrow_mut() = Some((task, cancel));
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
            self.cancel_support_check();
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
            PtzEvent::Reconnecting(generation, error) => {
                if generation == self.generation.get() {
                    self.deactivate();
                    self.button.set_sensitive(false);
                    self.button.set_tooltip_text(Some(
                        "Lost the connection to the camera; reconnecting pan and tilt…",
                    ));
                    if let Some(error) = error {
                        (self.on_error)(error);
                    }
                }
            }
            PtzEvent::Busy(generation) => {
                if generation == self.generation.get() {
                    (self.on_error)(
                        "Another viewer controls this camera. Pan and tilt start once it stops."
                            .into(),
                    );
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
}

impl Drop for PtzControl {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{self, Receiver};
    use std::time::Instant;

    use super::*;

    /// Runs a support check, collecting its answer in a channel.
    fn check(target: PtzTarget) -> (Receiver<PtzEvent>, watch::Sender<bool>) {
        let (events, answer) = mpsc::channel();
        let cancel = spawn_support_check(target, move |event| {
            let _ = events.send(event);
        })
        .unwrap();
        (answer, cancel)
    }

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
        let (events, _cancel) = check(target(address));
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
        let (events, cancel) = check(target(address));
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

    /// A camera with continuous pan and tilt that answers by SOAP action and
    /// reports each action it answers. It drops the first `refuse`
    /// connections without answering, like a camera that is restarting.
    fn mock_camera(refuse: usize) -> (String, Receiver<String>) {
        mock_camera_with(MockCamera {
            refuse,
            ..MockCamera::default()
        })
    }

    struct MockCamera {
        /// Connections dropped without an answer before the camera answers.
        refuse: usize,
        /// Whether the profile has a pan/tilt configuration.
        pan_tilt: bool,
        /// Whether movement requests get a fault instead of moving.
        refuse_moves: bool,
    }

    impl Default for MockCamera {
        fn default() -> Self {
            Self {
                refuse: 0,
                pan_tilt: true,
                refuse_moves: false,
            }
        }
    }

    fn mock_camera_with(camera: MockCamera) -> (String, Receiver<String>) {
        use std::io::{Read, Write};

        let MockCamera {
            refuse,
            pan_tilt,
            refuse_moves,
        } = camera;

        const SCHEMA: &str = "http://www.onvif.org/ver10/schema";
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let (actions_tx, actions_rx) = mpsc::channel();
        std::thread::spawn(move || {
            for (index, stream) in listener.incoming().enumerate() {
                let Ok(mut stream) = stream else { return };
                if index < refuse {
                    continue;
                }
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut request = Vec::new();
                let mut buffer = [0; 4096];
                let body_start = loop {
                    let Ok(n @ 1..) = stream.read(&mut buffer) else {
                        return;
                    };
                    request.extend_from_slice(&buffer[..n]);
                    if let Some(i) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        break i + 4;
                    }
                };
                let headers = String::from_utf8_lossy(&request[..body_start]).into_owned();
                let length: usize = headers
                    .lines()
                    .find_map(|line| {
                        let (key, value) = line.split_once(':')?;
                        key.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse().unwrap())
                    })
                    .unwrap_or(0);
                while request.len() < body_start + length {
                    let Ok(n @ 1..) = stream.read(&mut buffer) else {
                        return;
                    };
                    request.extend_from_slice(&buffer[..n]);
                }
                let action = headers
                    .split("action=\"")
                    .nth(1)
                    .and_then(|rest| rest.split('"').next())
                    .and_then(|action| action.rsplit('/').next())
                    .unwrap_or_default()
                    .to_owned();
                let body = match action.as_str() {
                    "GetDeviceInformation" => "<d:GetDeviceInformationResponse><d:Manufacturer>M</d:Manufacturer><d:Model>M</d:Model><d:FirmwareVersion>1</d:FirmwareVersion><d:SerialNumber>1</d:SerialNumber></d:GetDeviceInformationResponse>".to_owned(),
                    "GetServices" => "<d:GetServicesResponse><d:Service><d:Namespace>http://www.onvif.org/ver10/media/wsdl</d:Namespace><d:XAddr>/media</d:XAddr></d:Service><d:Service><d:Namespace>http://www.onvif.org/ver20/ptz/wsdl</d:Namespace><d:XAddr>/ptz</d:XAddr></d:Service></d:GetServicesResponse>".to_owned(),
                    "GetProfiles" => format!(
                        "<m:GetProfilesResponse><m:Profiles token='profile'><t:Name>Main</t:Name>{}</m:Profiles></m:GetProfilesResponse>",
                        if pan_tilt { "<t:PTZConfiguration token='ptz'/>" } else { "" }
                    ),
                    "GetConfigurationOptions" => "<p:GetConfigurationOptionsResponse><p:PTZConfigurationOptions><t:Spaces><t:ContinuousPanTiltVelocitySpace><t:URI>urn:space</t:URI><t:XRange><t:Min>-1</t:Min><t:Max>1</t:Max></t:XRange><t:YRange><t:Min>-1</t:Min><t:Max>1</t:Max></t:YRange></t:ContinuousPanTiltVelocitySpace></t:Spaces><t:PTZTimeout><t:Min>PT1S</t:Min><t:Max>PT10S</t:Max></t:PTZTimeout></p:PTZConfigurationOptions></p:GetConfigurationOptionsResponse>".to_owned(),
                    "ContinuousMove" if refuse_moves => "<s:Fault><s:Code><s:Value>s:Receiver</s:Value><s:Subcode><s:Value>ter:ActionNotSupported</s:Value></s:Subcode></s:Code></s:Fault>".to_owned(),
                    "ContinuousMove" => "<p:ContinuousMoveResponse/>".to_owned(),
                    "Stop" => "<p:StopResponse/>".to_owned(),
                    // No clock: the client then uses its own.
                    _ => String::new(),
                };
                let status = if body.is_empty() {
                    "404 Not Found"
                } else {
                    "200 OK"
                };
                let reply = format!(
                    "<s:Envelope xmlns:s='http://www.w3.org/2003/05/soap-envelope' xmlns:d='http://www.onvif.org/ver10/device/wsdl' xmlns:m='http://www.onvif.org/ver10/media/wsdl' xmlns:p='http://www.onvif.org/ver20/ptz/wsdl' xmlns:t='{SCHEMA}'><s:Body>{body}</s:Body></s:Envelope>"
                );
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Type: application/soap+xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
                if actions_tx.send(action).is_err() {
                    return;
                }
            }
        });
        (address, actions_rx)
    }

    /// Runs the worker on its own thread, as the control does.
    fn spawn_worker(
        request: PtzRequest,
    ) -> (
        watch::Sender<PtzRequest>,
        Receiver<PtzEvent>,
        std::thread::JoinHandle<()>,
    ) {
        let (request_tx, request_rx) = watch::channel(request);
        let (event_tx, event_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(run_ptz(request_rx, move |event| {
                    let _ = event_tx.send(event);
                }));
        });
        (request_tx, event_rx, worker)
    }

    fn wait_for_action(actions: &Receiver<String>, wanted: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match actions.recv_timeout(left) {
                Ok(action) if action == wanted => return,
                Ok(_) => {}
                Err(error) => panic!("no {wanted} request: {error}"),
            }
        }
    }

    fn join_quickly(worker: std::thread::JoinHandle<()>) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !worker.is_finished() {
            assert!(Instant::now() < deadline, "the worker did not stop");
            std::thread::sleep(Duration::from_millis(20));
        }
        worker.join().unwrap();
    }

    #[test]
    fn shutdown_interrupts_a_connection_attempt() {
        // A camera that accepts the connection but never answers.
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", silent.local_addr().unwrap());
        let (request, _events, worker) = spawn_worker(PtzRequest {
            target: Some(target(address)),
            ..PtzRequest::default()
        });
        std::thread::sleep(Duration::from_millis(200));
        request.send_modify(|request| request.shutdown = true);
        join_quickly(worker);
        drop(silent);
    }

    #[test]
    fn network_errors_reconnect_instead_of_disabling() {
        let (address, actions) = mock_camera(1);
        let (request, events, worker) = spawn_worker(PtzRequest {
            target: Some(target(address)),
            ..PtzRequest::default()
        });
        let event = events.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(
            matches!(event, PtzEvent::Reconnecting(7, Some(_))),
            "{event:?}"
        );
        // The retry after a second succeeds and turns pan and tilt back on.
        let event = events.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(matches!(event, PtzEvent::Supported(7, true)), "{event:?}");
        request.send_modify(|request| request.direction = (0.5, 0.0));
        wait_for_action(&actions, "ContinuousMove");
        request.send_modify(|request| request.shutdown = true);
        wait_for_action(&actions, "Stop");
        join_quickly(worker);
    }

    #[test]
    fn a_busy_camera_waits_for_the_other_viewer() {
        let (address, actions) = mock_camera(0);
        let mut target = target(address);
        target.source.id = 0x5054_5a5f_4255_5359;
        let other_viewer = viewer_core::ptz_lease::Lease::acquire(target.source.id).unwrap();
        let (request, events, worker) = spawn_worker(PtzRequest {
            target: Some(target),
            direction: (0.0, -0.5),
            ..PtzRequest::default()
        });
        let event = events.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(matches!(event, PtzEvent::Supported(7, true)), "{event:?}");
        let event = events.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(matches!(event, PtzEvent::Busy(7)), "{event:?}");
        // The other viewer stops, and the held key now moves the camera.
        other_viewer.stopped();
        wait_for_action(&actions, "ContinuousMove");
        request.send_modify(|request| request.direction = (0.0, 0.0));
        wait_for_action(&actions, "Stop");
        // Busy was reported once, and nothing failed.
        assert!(events.try_recv().is_err());
        request.send_modify(|request| request.shutdown = true);
        join_quickly(worker);
    }

    /// Asserts that the camera receives no request for a while.
    fn expect_no_action(actions: &Receiver<String>) {
        if let Ok(action) = actions.recv_timeout(Duration::from_millis(700)) {
            panic!("unexpected {action} request");
        }
    }

    #[test]
    fn a_profile_without_pan_tilt_stays_off_until_the_target_changes() {
        let (fixed, fixed_actions) = mock_camera_with(MockCamera {
            pan_tilt: false,
            ..MockCamera::default()
        });
        let mut first = target(fixed);
        first.source.id = 0x5054_5a5f_4f46_4601;
        let (request, events, worker) = spawn_worker(PtzRequest {
            target: Some(first),
            ..PtzRequest::default()
        });
        let event = events.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(matches!(event, PtzEvent::Supported(7, false)), "{event:?}");
        wait_for_action(&fixed_actions, "GetProfiles");
        // A held key does not reach the camera, nor reconnect to it.
        request.send_modify(|request| request.direction = (0.5, 0.0));
        expect_no_action(&fixed_actions);
        assert!(events.try_recv().is_err());

        // Another profile is checked again, and the held key moves it.
        let (address, actions) = mock_camera(0);
        let mut second = target(address);
        second.source.id = 0x5054_5a5f_4f46_4602;
        second.generation = 8;
        request.send_modify(|request| request.target = Some(second));
        let event = events.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(matches!(event, PtzEvent::Supported(8, true)), "{event:?}");
        wait_for_action(&actions, "ContinuousMove");
        request.send_modify(|request| request.shutdown = true);
        wait_for_action(&actions, "Stop");
        join_quickly(worker);
    }

    #[test]
    fn a_refused_move_stops_the_camera_and_turns_pan_tilt_off() {
        let (address, actions) = mock_camera_with(MockCamera {
            refuse_moves: true,
            ..MockCamera::default()
        });
        let mut target = target(address);
        target.source.id = 0x5054_5a5f_5245_4655;
        let camera_id = target.source.id;
        let (request, events, worker) = spawn_worker(PtzRequest {
            target: Some(target.clone()),
            direction: (0.5, 0.5),
            ..PtzRequest::default()
        });
        let event = events.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(matches!(event, PtzEvent::Supported(7, true)), "{event:?}");
        wait_for_action(&actions, "ContinuousMove");
        // The refused move may still have reached the camera.
        wait_for_action(&actions, "Stop");
        let event = events.recv_timeout(Duration::from_secs(10)).unwrap();
        let PtzEvent::Error(7, message) = event else {
            panic!("expected an error, got {event:?}");
        };
        assert_eq!(message, "Camera does not support this ONVIF operation");
        // The camera acknowledged the stop, so other viewers may move it.
        viewer_core::ptz_lease::Lease::acquire(camera_id)
            .expect("the lease was kept")
            .stopped();
        // Pan and tilt stay off for this target, whatever the keys do.
        request.send_modify(|request| request.direction = (-0.5, 0.0));
        expect_no_action(&actions);
        assert!(events.try_recv().is_err());

        // Choosing the profile again checks it again.
        target.generation = 8;
        request.send_modify(|request| request.target = Some(target));
        let event = events.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(matches!(event, PtzEvent::Supported(8, true)), "{event:?}");
        request.send_modify(|request| request.shutdown = true);
        join_quickly(worker);
    }

    #[test]
    fn changing_the_target_stops_the_old_camera_first() {
        let (old_address, old_actions) = mock_camera(0);
        let mut old = target(old_address);
        old.source.id = 0x5054_5a5f_4f4c_4401;
        let old_id = old.source.id;
        let (request, events, worker) = spawn_worker(PtzRequest {
            target: Some(old),
            direction: (0.0, 0.5),
            ..PtzRequest::default()
        });
        let event = events.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(matches!(event, PtzEvent::Supported(7, true)), "{event:?}");
        wait_for_action(&old_actions, "ContinuousMove");

        let (new_address, new_actions) = mock_camera(0);
        let mut new = target(new_address);
        new.source.id = 0x5054_5a5f_4f4c_4402;
        new.generation = 8;
        request.send_modify(|request| request.target = Some(new));
        wait_for_action(&old_actions, "Stop");
        let event = events.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(matches!(event, PtzEvent::Supported(8, true)), "{event:?}");
        // The old camera was released, and the held key moves the new one.
        viewer_core::ptz_lease::Lease::acquire(old_id)
            .expect("the old camera's lease was kept")
            .stopped();
        wait_for_action(&new_actions, "ContinuousMove");
        expect_no_more_movement(&old_actions);
        request.send_modify(|request| request.shutdown = true);
        wait_for_action(&new_actions, "Stop");
        join_quickly(worker);
    }

    /// Asserts that a camera the worker left gets no further movement.
    fn expect_no_more_movement(actions: &Receiver<String>) {
        while let Ok(action) = actions.recv_timeout(Duration::from_millis(700)) {
            assert_ne!(action, "ContinuousMove", "the old camera kept moving");
        }
    }

    #[test]
    fn dropping_the_control_stops_the_camera_and_ends_the_worker() {
        let (address, actions) = mock_camera(0);
        let mut target = target(address);
        target.source.id = 0x5054_5a5f_4452_4f50;
        let camera_id = target.source.id;
        let (request, events, worker) = spawn_worker(PtzRequest {
            target: Some(target),
            direction: (-0.5, 0.0),
            ..PtzRequest::default()
        });
        let event = events.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(matches!(event, PtzEvent::Supported(7, true)), "{event:?}");
        wait_for_action(&actions, "ContinuousMove");
        // Moving renews the movement before the camera's timeout ends it.
        wait_for_action(&actions, "ContinuousMove");
        drop(request);
        wait_for_action(&actions, "Stop");
        join_quickly(worker);
        viewer_core::ptz_lease::Lease::acquire(camera_id)
            .expect("the lease was kept after the worker ended")
            .stopped();
    }
}
