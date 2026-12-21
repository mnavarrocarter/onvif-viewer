//! Drives the stream URI and probe calls through the exported C functions,
//! against a fake ONVIF camera on a local socket.

use std::ffi::{CStr, CString, c_char, c_void};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use viewer_ffi::*;

const WAIT: Duration = Duration::from_secs(10);
const SCHEMA: &str = "http://www.onvif.org/ver10/schema";

/// How the fake camera behaves.
#[derive(Clone, Copy, PartialEq)]
enum Fake {
    Working,
    /// Faults every authenticated call.
    Refusing,
    /// Accepts connections and never answers.
    Silent,
    /// Accepts connections and closes them.
    HangUp,
}

/// Starts a camera that answers by SOAP action, with the address to reach it
/// at. The thread ends with the process.
fn fake_camera(fake: Fake) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        let mut held = Vec::new();
        'connections: for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            if fake == Fake::HangUp {
                continue;
            }
            if fake == Fake::Silent {
                held.push(stream);
                continue;
            }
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
                "GetSystemDateAndTime" => String::new(),
                _ if fake == Fake::Refusing => "<s:Fault><s:Code><s:Value>s:Receiver</s:Value><s:Subcode><s:Value>ter:ActionNotSupported</s:Value></s:Subcode></s:Code></s:Fault>".to_owned(),
                "GetDeviceInformation" => "<d:GetDeviceInformationResponse><d:Manufacturer>Acme</d:Manufacturer><d:Model>Cam 9</d:Model><d:FirmwareVersion>1</d:FirmwareVersion><d:SerialNumber>SN-42</d:SerialNumber></d:GetDeviceInformationResponse>".to_owned(),
                "GetServices" => "<d:GetServicesResponse><d:Service><d:Namespace>http://www.onvif.org/ver10/media/wsdl</d:Namespace><d:XAddr>/media</d:XAddr></d:Service></d:GetServicesResponse>".to_owned(),
                "GetProfiles" => "<m:GetProfilesResponse><m:Profiles token='main'><t:Name>Main</t:Name><t:VideoEncoderConfiguration><t:Encoding>H264</t:Encoding><t:Resolution><t:Width>1920</t:Width><t:Height>1080</t:Height></t:Resolution></t:VideoEncoderConfiguration><t:AudioEncoderConfiguration><t:Encoding>AAC</t:Encoding></t:AudioEncoderConfiguration></m:Profiles><m:Profiles token='sub'><t:Name>Sub</t:Name></m:Profiles></m:GetProfilesResponse>".to_owned(),
                "GetStreamUri" => {
                    // The profile token the host asked for comes back in the path.
                    let request = String::from_utf8_lossy(&request[body_start..]).into_owned();
                    let token = request
                        .split("<trt:ProfileToken>")
                        .nth(1)
                        .and_then(|rest| rest.split('<').next())
                        .unwrap_or_default();
                    format!("<m:GetStreamUriResponse><m:MediaUri><t:Uri>rtsp://127.0.0.1:554/{token}</t:Uri></m:MediaUri></m:GetStreamUriResponse>")
                }
                _ => String::new(),
            };
            let status = if body.is_empty() {
                "404 Not Found"
            } else {
                "200 OK"
            };
            let reply = format!(
                "<s:Envelope xmlns:s='http://www.w3.org/2003/05/soap-envelope' xmlns:d='http://www.onvif.org/ver10/device/wsdl' xmlns:m='http://www.onvif.org/ver10/media/wsdl' xmlns:t='{SCHEMA}'><s:Body>{body}</s:Body></s:Envelope>"
            );
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Type: application/soap+xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            );
        }
    });
    address
}

// ---------------------------------------------------------------------------
// The host side of the callbacks
// ---------------------------------------------------------------------------

/// What `on_done` received. The URI and the list are owned by the receiver.
enum Outcome {
    Uri(Result<String, String>),
    Probe(Result<ProbeList, String>),
}

/// A probe result, which the test frees through the C function.
struct ProbeList(*mut ViewerCameraList);
// SAFETY: the list is only used by the test's main thread after it is received.
unsafe impl Send for ProbeList {}

struct Host {
    outcomes: Mutex<Sender<Outcome>>,
    threads: Mutex<Vec<std::thread::ThreadId>>,
    destroyed: AtomicBool,
}

fn message(message: *const c_char) -> String {
    // SAFETY: a non-null message is a NUL-terminated string valid for the call.
    unsafe { CStr::from_ptr(message) }
        .to_str()
        .unwrap()
        .to_owned()
}

unsafe extern "C" fn on_uri(
    user_data: *mut c_void,
    status: ViewerStatus,
    uri: *mut c_char,
    text: *const c_char,
) {
    // SAFETY: `user_data` is the `Arc<Host>` pointer given at the start.
    let host = unsafe { &*(user_data as *const Host) };
    host.threads
        .lock()
        .unwrap()
        .push(std::thread::current().id());
    let outcome = if status == ViewerStatus::Ok {
        assert!(text.is_null());
        // SAFETY: on success `uri` is an owned NUL-terminated string.
        let copy = unsafe { CStr::from_ptr(uri) }.to_str().unwrap().to_owned();
        // SAFETY: owned by this callback, freed once.
        unsafe { viewer_string_free(uri) };
        Ok(copy)
    } else {
        assert!(uri.is_null());
        Err(message(text))
    };
    let _ = host.outcomes.lock().unwrap().send(Outcome::Uri(outcome));
}

unsafe extern "C" fn on_probe(
    user_data: *mut c_void,
    status: ViewerStatus,
    list: *mut ViewerCameraList,
    text: *const c_char,
) {
    // SAFETY: `user_data` is the `Arc<Host>` pointer given at the start.
    let host = unsafe { &*(user_data as *const Host) };
    let outcome = if status == ViewerStatus::Ok {
        assert!(text.is_null());
        Ok(ProbeList(list))
    } else {
        assert!(list.is_null());
        Err(message(text))
    };
    let _ = host.outcomes.lock().unwrap().send(Outcome::Probe(outcome));
}

unsafe extern "C" fn destroy(user_data: *mut c_void) {
    // SAFETY: `user_data` came from `Arc::into_raw`, and this runs once.
    let host = unsafe { Arc::from_raw(user_data as *const Host) };
    host.destroyed.store(true, Ordering::SeqCst);
}

fn host() -> (Arc<Host>, Receiver<Outcome>) {
    let (outcomes, receiver) = mpsc::channel();
    let host = Arc::new(Host {
        outcomes: Mutex::new(outcomes),
        threads: Mutex::new(Vec::new()),
        destroyed: AtomicBool::new(false),
    });
    (host, receiver)
}

fn user_data(host: &Arc<Host>) -> *mut c_void {
    Arc::into_raw(Arc::clone(host)) as *mut c_void
}

fn last_error() -> Option<String> {
    let ptr = viewer_last_error();
    // SAFETY: a non-null pointer is a NUL-terminated string valid until the next call.
    (!ptr.is_null()).then(|| unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_owned())
}

/// The strings a `ViewerCamera` points to.
struct Camera {
    address: CString,
    strings: Vec<CString>,
}

impl Camera {
    fn new(address: &str) -> Self {
        Self {
            address: CString::new(address).unwrap(),
            strings: ["Camera", "user", "secret", "", "", "main"]
                .map(|text| CString::new(text).unwrap())
                .into(),
        }
    }

    fn raw(&self, with_profile: bool) -> ViewerCamera {
        ViewerCamera {
            id: 1,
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

fn resolve(
    camera: &Camera,
    with_profile: bool,
    token: Option<&str>,
    host: &Arc<Host>,
) -> *mut ViewerRequest {
    let token = token.map(|token| CString::new(token).unwrap());
    let table = ViewerStreamUriCallbacks {
        user_data: user_data(host),
        on_done: Some(on_uri),
        destroy: Some(destroy),
    };
    let mut request = ptr::null_mut();
    // SAFETY: every pointer is valid for the call.
    let status = unsafe {
        viewer_stream_uri_resolve(
            &camera.raw(with_profile),
            token.as_ref().map_or(ptr::null(), |token| token.as_ptr()),
            &table,
            &mut request,
        )
    };
    assert_eq!(status, ViewerStatus::Ok, "{:?}", last_error());
    assert!(!request.is_null());
    request
}

fn uri_outcome(outcomes: &Receiver<Outcome>) -> Result<String, String> {
    match outcomes.recv_timeout(WAIT).expect("no outcome") {
        Outcome::Uri(result) => result,
        Outcome::Probe(_) => panic!("a probe outcome"),
    }
}

fn probe(address: &str, host: &Arc<Host>) -> *mut ViewerRequest {
    let (address, user, pass) = (
        CString::new(address).unwrap(),
        CString::new("user").unwrap(),
        CString::new("secret").unwrap(),
    );
    let table = ViewerProbeCallbacks {
        user_data: user_data(host),
        on_done: Some(on_probe),
        destroy: Some(destroy),
    };
    let mut request = ptr::null_mut();
    // SAFETY: every pointer is valid for the call.
    let status = unsafe {
        viewer_camera_probe(
            address.as_ptr(),
            user.as_ptr(),
            pass.as_ptr(),
            &table,
            &mut request,
        )
    };
    assert_eq!(status, ViewerStatus::Ok, "{:?}", last_error());
    request
}

fn text(ptr: *const c_char) -> String {
    message(ptr)
}

// ---------------------------------------------------------------------------
// Stream URI
// ---------------------------------------------------------------------------

#[test]
fn resolves_the_uri_of_the_selected_profile() {
    let address = fake_camera(Fake::Working);
    let (host, outcomes) = host();
    let camera = Camera::new(&address);
    let request = resolve(&camera, true, None, &host);
    assert_eq!(
        uri_outcome(&outcomes).as_deref(),
        Ok("rtsp://127.0.0.1:554/main")
    );
    // The callback ran on the request's thread, not this one.
    assert_ne!(host.threads.lock().unwrap()[0], std::thread::current().id());
    assert!(!host.destroyed.load(Ordering::SeqCst));
    // SAFETY: the request is live and freed once.
    unsafe { viewer_request_free(request) };
    assert!(host.destroyed.load(Ordering::SeqCst));
}

#[test]
fn an_explicit_token_wins_over_the_selected_profile() {
    let address = fake_camera(Fake::Working);
    let (host, outcomes) = host();
    let camera = Camera::new(&address);
    // No selected profile is needed when a token is given.
    let request = resolve(&camera, false, Some("sub"), &host);
    assert_eq!(
        uri_outcome(&outcomes).as_deref(),
        Ok("rtsp://127.0.0.1:554/sub")
    );
    // SAFETY: the request is live and freed once.
    unsafe { viewer_request_free(request) };
}

#[test]
fn a_camera_failure_is_reported_through_the_callback() {
    let address = fake_camera(Fake::Refusing);
    let (host, outcomes) = host();
    let camera = Camera::new(&address);
    let request = resolve(&camera, true, None, &host);
    let error = uri_outcome(&outcomes).unwrap_err();
    assert!(!error.is_empty());
    // SAFETY: the request is live and freed once.
    unsafe { viewer_request_free(request) };
}

#[test]
fn an_unreachable_camera_is_reported_through_the_callback() {
    let address = fake_camera(Fake::HangUp);
    let (host, outcomes) = host();
    let camera = Camera::new(&address);
    let request = resolve(&camera, true, None, &host);
    assert!(uri_outcome(&outcomes).is_err());
    // SAFETY: the request is live and freed once.
    unsafe { viewer_request_free(request) };
}

#[test]
fn freeing_a_pending_request_cancels_it() {
    let address = fake_camera(Fake::Silent);
    let (host, outcomes) = host();
    let camera = Camera::new(&address);
    let request = resolve(&camera, true, None, &host);
    let started = std::time::Instant::now();
    // SAFETY: the request is live and freed once.
    unsafe { viewer_request_free(request) };
    // Far less than the camera client's own timeouts.
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(host.destroyed.load(Ordering::SeqCst));
    assert!(outcomes.try_recv().is_err(), "a cancelled request reported");
}

#[test]
fn bad_arguments_are_rejected_and_keep_user_data_with_the_caller() {
    let (host, _outcomes) = host();
    let camera = Camera::new("http://127.0.0.1:1");
    let table = ViewerStreamUriCallbacks {
        user_data: ptr::null_mut(),
        on_done: Some(on_uri),
        destroy: Some(destroy),
    };
    let mut request = ptr::dangling_mut::<ViewerRequest>();
    // SAFETY: every pointer is NULL or valid for the call.
    unsafe {
        // No token and no selected profile.
        let status =
            viewer_stream_uri_resolve(&camera.raw(false), ptr::null(), &table, &mut request);
        assert_eq!(status, ViewerStatus::InvalidArgument);
        assert!(request.is_null());
        assert!(last_error().unwrap().contains("selected profile"));

        let status = viewer_stream_uri_resolve(ptr::null(), ptr::null(), &table, &mut request);
        assert_eq!(status, ViewerStatus::NullPointer);
        let status =
            viewer_stream_uri_resolve(&camera.raw(true), ptr::null(), ptr::null(), &mut request);
        assert_eq!(status, ViewerStatus::NullPointer);
        let status =
            viewer_stream_uri_resolve(&camera.raw(true), ptr::null(), &table, ptr::null_mut());
        assert_eq!(status, ViewerStatus::NullPointer);

        let no_callback = ViewerStreamUriCallbacks {
            on_done: None,
            ..table
        };
        let status =
            viewer_stream_uri_resolve(&camera.raw(true), ptr::null(), &no_callback, &mut request);
        assert_eq!(status, ViewerStatus::InvalidArgument);
    }
    // `destroy` never ran for a failed start.
    assert!(!host.destroyed.load(Ordering::SeqCst));
}

#[test]
fn freeing_null_is_accepted() {
    // SAFETY: NULL is accepted by both.
    unsafe {
        viewer_request_free(ptr::null_mut());
        viewer_string_free(ptr::null_mut());
    }
}

// ---------------------------------------------------------------------------
// Probe
// ---------------------------------------------------------------------------

#[test]
fn a_probe_returns_the_device_information_and_profiles() {
    let address = fake_camera(Fake::Working);
    let (host, outcomes) = host();
    let request = probe(&address, &host);
    let Outcome::Probe(result) = outcomes.recv_timeout(WAIT).expect("no outcome") else {
        panic!("a URI outcome");
    };
    let list = result.unwrap().0;
    // SAFETY: `list` is a live list from the callback, freed once below.
    unsafe {
        assert_eq!(viewer_camera_list_len(list), 1);
        let camera = &*viewer_camera_list_get(list, 0);
        assert_eq!(camera.id, 0);
        assert_eq!(text(camera.name), "Acme Cam 9");
        assert_eq!(text(camera.address), address);
        assert_eq!(text(camera.username), "user");
        assert_eq!(text(camera.password), "secret");
        assert_eq!(text(camera.model), "Cam 9");
        assert_eq!(text(camera.serial), "SN-42");
        assert_eq!(text(camera.selected_profile), "main");
        assert_eq!((camera.needs_credentials, camera.invalid_address), (0, 0));
        assert_eq!(camera.profile_count, 2);
        let profiles = std::slice::from_raw_parts(camera.profiles, camera.profile_count);
        assert_eq!(text(profiles[0].token), "main");
        assert_eq!(text(profiles[0].name), "Main");
        assert_eq!((profiles[0].width, profiles[0].height), (1920, 1080));
        assert_eq!(text(profiles[0].codec), "H264");
        assert_eq!(text(profiles[0].audio_codec), "AAC");
        assert_eq!(text(profiles[1].token), "sub");
        assert_eq!((profiles[1].width, profiles[1].height), (0, 0));
        assert!(profiles[1].codec.is_null());
        assert!(profiles[1].audio_codec.is_null());
        viewer_camera_list_free(list);
        viewer_request_free(request);
    }
    assert!(host.destroyed.load(Ordering::SeqCst));
}

#[test]
fn a_failed_probe_reports_the_reason() {
    let address = fake_camera(Fake::Refusing);
    let (host, outcomes) = host();
    let request = probe(&address, &host);
    let Outcome::Probe(result) = outcomes.recv_timeout(WAIT).expect("no outcome") else {
        panic!("a URI outcome");
    };
    assert!(!result.err().unwrap().is_empty());
    // SAFETY: the request is live and freed once.
    unsafe { viewer_request_free(request) };
}

#[test]
fn probe_rejects_bad_arguments() {
    let (host, _outcomes) = host();
    let value = CString::new("x").unwrap();
    let table = ViewerProbeCallbacks {
        user_data: ptr::null_mut(),
        on_done: Some(on_probe),
        destroy: Some(destroy),
    };
    let mut request = ptr::dangling_mut::<ViewerRequest>();
    // SAFETY: every pointer is NULL or valid for the call.
    unsafe {
        for missing in 0..3 {
            let pick = |index: usize| {
                if index == missing {
                    ptr::null()
                } else {
                    value.as_ptr()
                }
            };
            let status = viewer_camera_probe(pick(0), pick(1), pick(2), &table, &mut request);
            assert_eq!(status, ViewerStatus::NullPointer);
            assert!(request.is_null());
        }
        let status = viewer_camera_probe(
            value.as_ptr(),
            value.as_ptr(),
            value.as_ptr(),
            ptr::null(),
            &mut request,
        );
        assert_eq!(status, ViewerStatus::NullPointer);
    }
    assert!(!host.destroyed.load(Ordering::SeqCst));
}
