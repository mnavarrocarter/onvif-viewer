//! Pan and tilt control of a camera, without any user interface. A frontend
//! passes the requested movement to [`run`] on a worker thread, and shows the
//! [`Event`]s it reports. Which keys or buttons ask for the movement is up to
//! the frontend.

use std::time::Duration;

use tokio::sync::watch;

use crate::ptz_lease::Lease;
use crate::storage::Source;

const PTZ_RENEW_INTERVAL: Duration = Duration::from_millis(500);
/// How long the worker waits for a stop when it leaves a camera. The camera
/// also stops by itself once the movement's timeout expires.
const PTZ_STOP_TIMEOUT: Duration = Duration::from_secs(3);
const RECONNECT_MIN: Duration = Duration::from_secs(1);
const RECONNECT_MAX: Duration = Duration::from_secs(30);

#[derive(Clone)]
pub struct Target {
    pub source: Source,
    pub token: String,
    /// Tells apart the targets of one control, so a late answer for an earlier
    /// target is ignored.
    pub generation: u64,
}

#[derive(Clone, Default)]
pub struct Request {
    pub target: Option<Target>,
    /// Pan and tilt speeds, each from -1.0 to 1.0.
    pub direction: (f32, f32),
    pub shutdown: bool,
}

#[derive(Debug)]
pub enum Event {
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
async fn check_support(target: &Target) -> Result<(onvif::Camera, bool), onvif::Error> {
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
pub fn spawn_support_check(
    target: Target,
    report: impl FnOnce(Event) + Send + 'static,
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
                    report(Event::Error(target.generation, error.to_string()));
                    return;
                }
            };
            let event = runtime.block_on(async {
                tokio::select! {
                    _ = cancel_rx.changed() => None,
                    result = check_support(&target) => Some(match result {
                        Ok((_, supported)) => Event::Supported(target.generation, supported),
                        Err(error) => Event::Error(target.generation, error.to_string()),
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
    fn record(&mut self, generation: u64, error: onvif::Error, events: &dyn Fn(Event)) {
        if !error.is_network() {
            self.unavailable = Some(generation);
            events(Event::Error(generation, error.to_string()));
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
        events(Event::Reconnecting(generation, message));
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
async fn retargeted(mut requests: watch::Receiver<Request>, generation: u64) {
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
    lease: &mut Option<Lease>,
    events: &dyn Fn(Event),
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
            events(Event::Error(connection.generation, error.to_string()));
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
pub async fn run(mut requests: watch::Receiver<Request>, events: impl Fn(Event)) {
    let mut connection: Option<Connection> = None;
    let mut lease: Option<Lease> = None;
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
                    events(Event::Supported(target.generation, supported));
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
                lease = Lease::acquire(current.camera_id);
                if lease.is_none() {
                    // Another viewer is moving the camera. Keep trying while
                    // the key is held, and say so once.
                    if !busy_reported {
                        busy_reported = true;
                        events(Event::Busy(current.generation));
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

/// An arrow key that steers the camera.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arrow {
    Left,
    Right,
    Up,
    Down,
}

/// Which arrow keys are held down.
#[derive(Clone, Copy, Debug, Default)]
pub struct HeldArrows([bool; 4]);

impl HeldArrows {
    /// Records that `arrow` went down or up. The new direction comes back if
    /// that changed it, and `None` if the key was in that state already.
    pub fn set(&mut self, arrow: Arrow, pressed: bool) -> Option<(f32, f32)> {
        let held = &mut self.0[arrow as usize];
        if *held == pressed {
            return None;
        }
        *held = pressed;
        let keys = self.0;
        Some((
            (i32::from(keys[1]) - i32::from(keys[0])) as f32 * 0.5,
            (i32::from(keys[2]) - i32::from(keys[3])) as f32 * 0.5,
        ))
    }
}

/// Starts the worker on its own thread. It reports to `events` from there,
/// and ends once the request's sender is dropped or asks for shutdown.
pub fn spawn_worker(
    requests: watch::Receiver<Request>,
    events: impl Fn(Event) + Send + 'static,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("camera-ptz".into())
        .spawn(move || {
            match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime.block_on(run(requests, events)),
                Err(error) => events(Event::Error(0, error.to_string())),
            }
        })
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{self, Receiver};
    use std::time::Instant;

    use super::*;

    /// Runs a support check, collecting its answer in a channel.
    fn check(target: Target) -> (Receiver<Event>, watch::Sender<bool>) {
        let (events, answer) = mpsc::channel();
        let cancel = spawn_support_check(target, move |event| {
            let _ = events.send(event);
        })
        .unwrap();
        (answer, cancel)
    }

    fn target(address: String) -> Target {
        Target {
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
        assert!(matches!(event, Event::Error(7, _)));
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
    fn start_worker(
        request: Request,
    ) -> (
        watch::Sender<Request>,
        Receiver<Event>,
        std::thread::JoinHandle<()>,
    ) {
        let (request_tx, request_rx) = watch::channel(request);
        let (event_tx, event_rx) = mpsc::channel();
        let worker = super::spawn_worker(request_rx, move |event| {
            let _ = event_tx.send(event);
        })
        .unwrap();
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
        let (request, _events, worker) = start_worker(Request {
            target: Some(target(address)),
            ..Request::default()
        });
        std::thread::sleep(Duration::from_millis(200));
        request.send_modify(|request| request.shutdown = true);
        join_quickly(worker);
        drop(silent);
    }

    #[test]
    fn network_errors_reconnect_instead_of_disabling() {
        let (address, actions) = mock_camera(1);
        let (request, events, worker) = start_worker(Request {
            target: Some(target(address)),
            ..Request::default()
        });
        let event = events.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(
            matches!(event, Event::Reconnecting(7, Some(_))),
            "{event:?}"
        );
        // The retry after a second succeeds and turns pan and tilt back on.
        let event = events.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(matches!(event, Event::Supported(7, true)), "{event:?}");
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
        let other_viewer = Lease::acquire(target.source.id).unwrap();
        let (request, events, worker) = start_worker(Request {
            target: Some(target),
            direction: (0.0, -0.5),
            ..Request::default()
        });
        let event = events.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(matches!(event, Event::Supported(7, true)), "{event:?}");
        let event = events.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(matches!(event, Event::Busy(7)), "{event:?}");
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
        let (request, events, worker) = start_worker(Request {
            target: Some(first),
            ..Request::default()
        });
        let event = events.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(matches!(event, Event::Supported(7, false)), "{event:?}");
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
        assert!(matches!(event, Event::Supported(8, true)), "{event:?}");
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
        let (request, events, worker) = start_worker(Request {
            target: Some(target.clone()),
            direction: (0.5, 0.5),
            ..Request::default()
        });
        let event = events.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(matches!(event, Event::Supported(7, true)), "{event:?}");
        wait_for_action(&actions, "ContinuousMove");
        // The refused move may still have reached the camera.
        wait_for_action(&actions, "Stop");
        let event = events.recv_timeout(Duration::from_secs(10)).unwrap();
        let Event::Error(7, message) = event else {
            panic!("expected an error, got {event:?}");
        };
        assert_eq!(message, "Camera does not support this ONVIF operation");
        // The camera acknowledged the stop, so other viewers may move it.
        Lease::acquire(camera_id)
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
        assert!(matches!(event, Event::Supported(8, true)), "{event:?}");
        request.send_modify(|request| request.shutdown = true);
        join_quickly(worker);
    }

    #[test]
    fn changing_the_target_stops_the_old_camera_first() {
        let (old_address, old_actions) = mock_camera(0);
        let mut old = target(old_address);
        old.source.id = 0x5054_5a5f_4f4c_4401;
        let old_id = old.source.id;
        let (request, events, worker) = start_worker(Request {
            target: Some(old),
            direction: (0.0, 0.5),
            ..Request::default()
        });
        let event = events.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(matches!(event, Event::Supported(7, true)), "{event:?}");
        wait_for_action(&old_actions, "ContinuousMove");

        let (new_address, new_actions) = mock_camera(0);
        let mut new = target(new_address);
        new.source.id = 0x5054_5a5f_4f4c_4402;
        new.generation = 8;
        request.send_modify(|request| request.target = Some(new));
        wait_for_action(&old_actions, "Stop");
        let event = events.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(matches!(event, Event::Supported(8, true)), "{event:?}");
        // The old camera was released, and the held key moves the new one.
        Lease::acquire(old_id)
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
        let (request, events, worker) = start_worker(Request {
            target: Some(target),
            direction: (-0.5, 0.0),
            ..Request::default()
        });
        let event = events.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(matches!(event, Event::Supported(7, true)), "{event:?}");
        wait_for_action(&actions, "ContinuousMove");
        // Moving renews the movement before the camera's timeout ends it.
        wait_for_action(&actions, "ContinuousMove");
        drop(request);
        wait_for_action(&actions, "Stop");
        join_quickly(worker);
        Lease::acquire(camera_id)
            .expect("the lease was kept after the worker ended")
            .stopped();
    }

    #[test]
    fn held_arrows_give_the_direction_and_report_changes_only() {
        let mut keys = HeldArrows::default();
        assert_eq!(keys.set(Arrow::Left, true), Some((-0.5, 0.0)));
        assert_eq!(keys.set(Arrow::Left, true), None);
        assert_eq!(keys.set(Arrow::Up, true), Some((-0.5, 0.5)));
        assert_eq!(keys.set(Arrow::Right, true), Some((0.0, 0.5)));
        assert_eq!(keys.set(Arrow::Down, true), Some((0.0, 0.0)));
        assert_eq!(keys.set(Arrow::Left, false), Some((0.5, 0.0)));
        assert_eq!(keys.set(Arrow::Left, false), None);
    }
}
