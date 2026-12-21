//! Drives the PTZ control through the exported C functions, against a fake
//! ONVIF camera on a local socket.

use std::ffi::{CStr, CString, c_char, c_void};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use viewer_core::ptz_lease::Lease;
use viewer_ffi::*;

const WAIT: Duration = Duration::from_secs(10);

// ---------------------------------------------------------------------------
// A fake camera
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Fake {
    /// Whether the profile has a pan/tilt configuration.
    pan_tilt: bool,
    /// Whether movement requests get a fault.
    refuse_moves: bool,
}

const WORKING: Fake = Fake {
    pan_tilt: true,
    refuse_moves: false,
};

/// Starts a camera that answers by SOAP action and reports each action it
/// answers, with the address to reach it at.
fn fake_camera(fake: Fake) -> (String, Receiver<String>) {
    const SCHEMA: &str = "http://www.onvif.org/ver10/schema";
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let (actions_tx, actions_rx) = mpsc::channel();
    std::thread::spawn(move || {
        'connections: for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            let mut buffer = [0; 4096];
            let body_start = loop {
                let Ok(n @ 1..) = stream.read(&mut buffer) else {
                    continue 'connections;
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
                    continue 'connections;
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
                    if fake.pan_tilt { "<t:PTZConfiguration token='ptz'/>" } else { "" }
                ),
                "GetConfigurationOptions" => "<p:GetConfigurationOptionsResponse><p:PTZConfigurationOptions><t:Spaces><t:ContinuousPanTiltVelocitySpace><t:URI>urn:space</t:URI><t:XRange><t:Min>-1</t:Min><t:Max>1</t:Max></t:XRange><t:YRange><t:Min>-1</t:Min><t:Max>1</t:Max></t:YRange></t:ContinuousPanTiltVelocitySpace></t:Spaces><t:PTZTimeout><t:Min>PT1S</t:Min><t:Max>PT10S</t:Max></t:PTZTimeout></p:PTZConfigurationOptions></p:GetConfigurationOptionsResponse>".to_owned(),
                "ContinuousMove" if fake.refuse_moves => "<s:Fault><s:Code><s:Value>s:Receiver</s:Value><s:Subcode><s:Value>ter:ActionNotSupported</s:Value></s:Subcode></s:Code></s:Fault>".to_owned(),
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

/// Waits for the camera to answer `wanted`, skipping other requests.
fn wait_for_action(actions: &Receiver<String>, wanted: &str) {
    let deadline = Instant::now() + WAIT;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match actions.recv_timeout(left) {
            Ok(action) if action == wanted => return,
            Ok(_) => {}
            Err(error) => panic!("no {wanted} request: {error}"),
        }
    }
}

/// Asserts that the camera receives no request that moves it for a while.
fn expect_no_movement(actions: &Receiver<String>) {
    while let Ok(action) = actions.recv_timeout(Duration::from_millis(700)) {
        assert_ne!(action, "ContinuousMove", "the camera moved");
    }
}

// ---------------------------------------------------------------------------
// The host side of the callbacks
// ---------------------------------------------------------------------------

struct Host {
    events: Mutex<Sender<(i32, Option<String>)>>,
    /// The thread each event arrived on.
    threads: Mutex<Vec<std::thread::ThreadId>>,
    destroyed: AtomicBool,
}

unsafe extern "C" fn on_event(user_data: *mut c_void, kind: i32, message: *const c_char) {
    // SAFETY: `user_data` is the `Arc<Host>` pointer given to `viewer_ptz_new`.
    let host = unsafe { &*(user_data as *const Host) };
    let message = (!message.is_null())
        // SAFETY: a non-null message is a NUL-terminated string valid for the call.
        .then(|| {
            unsafe { CStr::from_ptr(message) }
                .to_str()
                .unwrap()
                .to_owned()
        });
    host.threads
        .lock()
        .unwrap()
        .push(std::thread::current().id());
    let _ = host.events.lock().unwrap().send((kind, message));
}

unsafe extern "C" fn destroy(user_data: *mut c_void) {
    // SAFETY: `user_data` came from `Arc::into_raw`, and this runs once.
    let host = unsafe { Arc::from_raw(user_data as *const Host) };
    host.destroyed.store(true, Ordering::SeqCst);
}

fn host() -> (Arc<Host>, Receiver<(i32, Option<String>)>) {
    let (events, receiver) = mpsc::channel();
    let host = Arc::new(Host {
        events: Mutex::new(events),
        threads: Mutex::new(Vec::new()),
        destroyed: AtomicBool::new(false),
    });
    (host, receiver)
}

fn callbacks(host: &Arc<Host>) -> ViewerPtzCallbacks {
    ViewerPtzCallbacks {
        user_data: Arc::into_raw(Arc::clone(host)) as *mut c_void,
        on_event: Some(on_event),
        destroy: Some(destroy),
    }
}

fn last_error() -> Option<String> {
    let ptr = viewer_last_error();
    // SAFETY: a non-null pointer is a NUL-terminated string valid until the next call.
    (!ptr.is_null()).then(|| unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_owned())
}

/// The strings a `ViewerCamera` points to.
struct Camera {
    id: u64,
    address: CString,
    strings: Vec<CString>,
}

impl Camera {
    fn new(id: u64, address: &str) -> Self {
        Self {
            id,
            address: CString::new(address).unwrap(),
            strings: ["Camera", "user", "secret", "", "", "profile"]
                .map(|text| CString::new(text).unwrap())
                .into(),
        }
    }

    fn raw(&self, with_profile: bool) -> ViewerCamera {
        ViewerCamera {
            id: self.id,
            name: self.strings[0].as_ptr(),
            address: self.address.as_ptr(),
            username: self.strings[1].as_ptr(),
            password: self.strings[2].as_ptr(),
            model: self.strings[3].as_ptr(),
            serial: self.strings[4].as_ptr(),
            selected_profile: if with_profile {
                self.strings[5].as_ptr()
            } else {
                ptr::null()
            },
            profiles: ptr::null(),
            profile_count: 0,
            needs_credentials: 0,
            invalid_address: 0,
        }
    }
}

fn new_ptz(camera: &Camera, host: &Arc<Host>) -> *mut ViewerPtz {
    let table = callbacks(host);
    let mut ptz = ptr::null_mut();
    // SAFETY: every pointer is valid for the call.
    let status = unsafe { viewer_ptz_new(&camera.raw(true), ptr::null(), &table, &mut ptz) };
    assert_eq!(status, ViewerStatus::Ok, "{:?}", last_error());
    assert!(!ptz.is_null());
    ptz
}

fn next(events: &Receiver<(i32, Option<String>)>) -> (i32, Option<String>) {
    events.recv_timeout(WAIT).expect("no event")
}

fn support(ptz: *mut ViewerPtz) -> i32 {
    let mut state = -1;
    // SAFETY: `ptz` is live and `state` is writable.
    assert_eq!(
        unsafe { viewer_ptz_support(ptz, &mut state) },
        ViewerStatus::Ok
    );
    state
}

fn move_to(ptz: *mut ViewerPtz, pan: f32, tilt: f32) {
    // SAFETY: `ptz` is live.
    assert_eq!(unsafe { viewer_ptz_move(ptz, pan, tilt) }, ViewerStatus::Ok);
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn support_is_reported_and_movement_reaches_the_camera() {
    let (address, actions) = fake_camera(WORKING);
    let (host, events) = host();
    let ptz = new_ptz(&Camera::new(0x5446_4601, &address), &host);

    assert_eq!(next(&events), (VIEWER_PTZ_EVENT_PAN_TILT_SUPPORTED, None));
    assert_eq!(support(ptz), VIEWER_PTZ_SUPPORT_YES);

    move_to(ptz, 0.5, -0.5);
    wait_for_action(&actions, "ContinuousMove");
    // The movement is renewed before the camera's timeout ends it.
    wait_for_action(&actions, "ContinuousMove");
    // SAFETY: `ptz` is live.
    assert_eq!(unsafe { viewer_ptz_stop(ptz) }, ViewerStatus::Ok);
    wait_for_action(&actions, "Stop");

    // Events arrive on the library's thread, never on the caller's.
    let threads = host.threads.lock().unwrap().clone();
    assert!(!threads.is_empty());
    assert!(threads.iter().all(|id| *id != std::thread::current().id()));

    // SAFETY: `ptz` is live and freed once.
    unsafe { viewer_ptz_free(ptz) };
    assert!(host.destroyed.load(Ordering::SeqCst));
    assert!(events.try_recv().is_err());
}

#[test]
fn a_profile_without_pan_tilt_is_unsupported_and_never_moves() {
    let (address, actions) = fake_camera(Fake {
        pan_tilt: false,
        ..WORKING
    });
    let (host, events) = host();
    let ptz = new_ptz(&Camera::new(0x5446_4602, &address), &host);
    assert_eq!(next(&events), (VIEWER_PTZ_EVENT_PAN_TILT_UNSUPPORTED, None));
    assert_eq!(support(ptz), VIEWER_PTZ_SUPPORT_NO);
    move_to(ptz, 0.5, 0.0);
    expect_no_movement(&actions);
    assert!(events.try_recv().is_err());
    // SAFETY: `ptz` is live and freed once.
    unsafe { viewer_ptz_free(ptz) };
}

#[test]
fn a_refused_move_is_reported_as_an_error_and_the_camera_is_stopped() {
    let (address, actions) = fake_camera(Fake {
        refuse_moves: true,
        ..WORKING
    });
    let (host, events) = host();
    let camera = Camera::new(0x5446_4603, &address);
    let ptz = new_ptz(&camera, &host);
    assert_eq!(next(&events).0, VIEWER_PTZ_EVENT_PAN_TILT_SUPPORTED);

    move_to(ptz, 0.5, 0.5);
    wait_for_action(&actions, "ContinuousMove");
    wait_for_action(&actions, "Stop");
    assert_eq!(
        next(&events),
        (
            VIEWER_PTZ_EVENT_ERROR,
            Some("Camera does not support this ONVIF operation".to_owned())
        )
    );
    // The camera acknowledged the stop, so other viewers may move it.
    Lease::acquire(camera.id)
        .expect("the lease was kept")
        .stopped();
    // SAFETY: `ptz` is live and freed once.
    unsafe { viewer_ptz_free(ptz) };
}

#[test]
fn a_camera_another_viewer_moves_is_busy_until_it_stops() {
    let (address, actions) = fake_camera(WORKING);
    let (host, events) = host();
    let camera = Camera::new(0x5446_4604, &address);
    // The LAN viewer of the same process holds the camera.
    let other_viewer = Lease::acquire(camera.id).unwrap();
    let ptz = new_ptz(&camera, &host);
    assert_eq!(next(&events).0, VIEWER_PTZ_EVENT_PAN_TILT_SUPPORTED);

    move_to(ptz, 0.0, -0.5);
    assert_eq!(next(&events), (VIEWER_PTZ_EVENT_BUSY, None));
    expect_no_movement(&actions);

    // The other viewer stops, and the held movement now reaches the camera.
    other_viewer.stopped();
    wait_for_action(&actions, "ContinuousMove");
    // Busy was reported once, and nothing failed.
    assert!(events.try_recv().is_err());

    // Freeing the handle stops the camera and releases it to others.
    // SAFETY: `ptz` is live and freed once.
    unsafe { viewer_ptz_free(ptz) };
    wait_for_action(&actions, "Stop");
    Lease::acquire(camera.id)
        .expect("the lease was released")
        .stopped();
}

#[test]
fn arrows_steer_like_the_gtk_app() {
    let (address, actions) = fake_camera(WORKING);
    let (host, events) = host();
    let ptz = new_ptz(&Camera::new(0x5446_4605, &address), &host);
    assert_eq!(next(&events).0, VIEWER_PTZ_EVENT_PAN_TILT_SUPPORTED);

    let arrow = |which: i32, pressed: u8| {
        // SAFETY: `ptz` is live.
        assert_eq!(
            unsafe { viewer_ptz_set_arrow(ptz, which, pressed) },
            ViewerStatus::Ok
        );
    };
    arrow(VIEWER_PTZ_ARROW_LEFT, 1);
    wait_for_action(&actions, "ContinuousMove");
    // Releasing the only held arrow stops the camera; a repeat does nothing.
    arrow(VIEWER_PTZ_ARROW_LEFT, 0);
    wait_for_action(&actions, "Stop");
    arrow(VIEWER_PTZ_ARROW_LEFT, 0);
    expect_no_movement(&actions);

    // An unknown arrow is rejected.
    // SAFETY: `ptz` is live.
    assert_eq!(
        unsafe { viewer_ptz_set_arrow(ptz, 9, 1) },
        ViewerStatus::InvalidArgument
    );
    assert_eq!(last_error().as_deref(), Some("unknown arrow"));
    // SAFETY: `ptz` is live and freed once.
    unsafe { viewer_ptz_free(ptz) };
}

#[test]
fn an_unreachable_camera_is_reported_as_reconnecting() {
    // A camera that accepts connections and drops them at once, so the
    // failure is a network error whatever other tests do with ports.
    let broken = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", broken.local_addr().unwrap());
    std::thread::spawn(move || for _ in broken.incoming() {});
    let (host, events) = host();
    let ptz = new_ptz(&Camera::new(0x5446_4606, &address), &host);
    let (kind, message) = next(&events);
    assert_eq!(kind, VIEWER_PTZ_EVENT_RECONNECTING);
    assert!(message.is_some_and(|message| !message.is_empty()));
    assert_eq!(support(ptz), VIEWER_PTZ_SUPPORT_UNKNOWN);

    // Freeing ends the worker even though the camera never answered.
    let started = Instant::now();
    // SAFETY: `ptz` is live and freed once.
    unsafe { viewer_ptz_free(ptz) };
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(host.destroyed.load(Ordering::SeqCst));
}

#[test]
fn bad_arguments_are_reported_not_dereferenced() {
    let (host, _events) = host();
    let camera = Camera::new(0x5446_4607, "http://127.0.0.1:9");
    let raw = camera.raw(true);
    let no_profile = camera.raw(false);
    let table = callbacks(&host);
    let mut out: *mut ViewerPtz = std::ptr::dangling_mut::<ViewerPtz>();

    // SAFETY (all calls below): each pointer is NULL or valid, as documented.
    unsafe {
        assert_eq!(
            viewer_ptz_new(&raw, ptr::null(), &table, ptr::null_mut()),
            ViewerStatus::NullPointer
        );
        assert_eq!(
            viewer_ptz_new(ptr::null(), ptr::null(), &table, &mut out),
            ViewerStatus::NullPointer
        );
        assert!(out.is_null(), "out is cleared on failure");
        assert_eq!(
            viewer_ptz_new(&raw, ptr::null(), ptr::null(), &mut out),
            ViewerStatus::NullPointer
        );
        let silent = ViewerPtzCallbacks {
            on_event: None,
            ..table
        };
        assert_eq!(
            viewer_ptz_new(&raw, ptr::null(), &silent, &mut out),
            ViewerStatus::InvalidArgument
        );
        assert_eq!(
            viewer_ptz_new(&no_profile, ptr::null(), &table, &mut out),
            ViewerStatus::InvalidArgument
        );
        assert!(last_error().unwrap().contains("profile_token"));
        let bad_token = CString::new([0xff_u8]).unwrap();
        assert_eq!(
            viewer_ptz_new(&raw, bad_token.as_ptr(), &table, &mut out),
            ViewerStatus::InvalidArgument
        );
    }
    // None of the failures took ownership of `user_data`.
    assert!(!host.destroyed.load(Ordering::SeqCst));
    // SAFETY: the table's pointer came from `Arc::into_raw` and was never used.
    drop(unsafe { Arc::from_raw(table.user_data as *const Host) });

    // SAFETY: NULL handles and out-pointers are accepted as documented.
    unsafe {
        viewer_ptz_free(ptr::null_mut());
        assert_eq!(viewer_ptz_stop(ptr::null_mut()), ViewerStatus::NullPointer);
        assert_eq!(
            viewer_ptz_set_arrow(ptr::null_mut(), 0, 1),
            ViewerStatus::NullPointer
        );
        assert_eq!(
            viewer_ptz_support(ptr::null_mut(), &mut 0),
            ViewerStatus::NullPointer
        );
    }
}

#[test]
fn speeds_outside_the_range_are_rejected() {
    let (address, actions) = fake_camera(WORKING);
    let (host, events) = host();
    let ptz = new_ptz(&Camera::new(0x5446_4608, &address), &host);
    assert_eq!(next(&events).0, VIEWER_PTZ_EVENT_PAN_TILT_SUPPORTED);
    for (pan, tilt) in [
        (1.5, 0.0),
        (0.0, -1.5),
        (f32::NAN, 0.0),
        (0.0, f32::INFINITY),
    ] {
        // SAFETY: `ptz` is live.
        assert_eq!(
            unsafe { viewer_ptz_move(ptz, pan, tilt) },
            ViewerStatus::InvalidArgument,
            "{pan} {tilt}"
        );
    }
    expect_no_movement(&actions);
    // SAFETY: `ptz` is live and freed once.
    unsafe { viewer_ptz_free(ptz) };
}
