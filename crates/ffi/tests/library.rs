//! Drives the camera library through the exported C functions, with the
//! native app's secret store played by an in-memory table behind the callback
//! struct, as Keychain or Credential Manager would be.

use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char, c_void};
use std::path::Path;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use viewer_ffi::*;

/// The host's side: a secret store and counters for what the library did.
#[derive(Default)]
struct Host {
    secrets: Mutex<HashMap<String, String>>,
    /// Makes every callback fail, as a locked keychain does.
    locked: AtomicBool,
    /// Makes the callbacks break their contract: 1 answers `get` with OK and
    /// no value, 2 returns an unknown code from `get`, 3 answers `set` with
    /// NOT_FOUND.
    misbehave: AtomicUsize,
    destroyed: AtomicUsize,
}

fn text(ptr: *const c_char) -> String {
    assert!(!ptr.is_null());
    // SAFETY: the library returns NUL-terminated UTF-8 that outlives this call.
    unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_owned()
}

fn last_error() -> Option<String> {
    let ptr = viewer_last_error();
    (!ptr.is_null()).then(|| text(ptr))
}

/// # Safety
/// `user_data` is the `Arc<Host>` pointer made by `table`.
unsafe fn host<'a>(user_data: *mut c_void) -> &'a Host {
    unsafe { &*user_data.cast::<Host>() }
}

unsafe extern "C" fn get_secret(
    user_data: *mut c_void,
    key: *const c_char,
    reply: *mut ViewerSecretReply,
) -> i32 {
    let host = unsafe { host(user_data) };
    if host.locked.load(Ordering::SeqCst) {
        let message = c"keychain is locked";
        unsafe { viewer_secret_reply_error(reply, message.as_ptr()) };
        return VIEWER_SECRET_FAILED;
    }
    match host.misbehave.load(Ordering::SeqCst) {
        1 => return VIEWER_SECRET_OK,
        2 => return 7,
        _ => {}
    }
    match host.secrets.lock().unwrap().get(&text(key)) {
        Some(secret) => {
            let secret = CString::new(secret.as_str()).unwrap();
            assert_eq!(
                unsafe { viewer_secret_reply_value(reply, secret.as_ptr()) },
                ViewerStatus::Ok
            );
            VIEWER_SECRET_OK
        }
        None => VIEWER_SECRET_NOT_FOUND,
    }
}

unsafe extern "C" fn set_secret(
    user_data: *mut c_void,
    key: *const c_char,
    secret: *const c_char,
    reply: *mut ViewerSecretReply,
) -> i32 {
    let host = unsafe { host(user_data) };
    if host.locked.load(Ordering::SeqCst) {
        let message = c"keychain is locked";
        unsafe { viewer_secret_reply_error(reply, message.as_ptr()) };
        return VIEWER_SECRET_FAILED;
    }
    if host.misbehave.load(Ordering::SeqCst) == 3 {
        return VIEWER_SECRET_NOT_FOUND;
    }
    host.secrets.lock().unwrap().insert(text(key), text(secret));
    VIEWER_SECRET_OK
}

unsafe extern "C" fn delete_secret(
    user_data: *mut c_void,
    key: *const c_char,
    _reply: *mut ViewerSecretReply,
) -> i32 {
    let host = unsafe { host(user_data) };
    if host.locked.load(Ordering::SeqCst) {
        // No message: the library supplies a generic one.
        return VIEWER_SECRET_FAILED;
    }
    host.secrets.lock().unwrap().remove(&text(key));
    VIEWER_SECRET_OK
}

unsafe extern "C" fn destroy(user_data: *mut c_void) {
    unsafe { host(user_data) }
        .destroyed
        .fetch_add(1, Ordering::SeqCst);
}

/// A table whose `user_data` borrows `host`, which must outlive the handle.
fn table(host: &Arc<Host>) -> ViewerSecretStore {
    ViewerSecretStore {
        user_data: Arc::as_ptr(host).cast_mut().cast(),
        get_secret: Some(get_secret),
        set_secret: Some(set_secret),
        delete_secret: Some(delete_secret),
        destroy: Some(destroy),
    }
}

fn open(dir: &Path, host: &Arc<Host>) -> *mut ViewerLibrary {
    let path = CString::new(dir.to_str().unwrap()).unwrap();
    let mut library = ptr::null_mut();
    // SAFETY: valid path, table and out-pointer; `host` outlives the handle.
    let status = unsafe { viewer_library_open(path.as_ptr(), &table(host), &mut library) };
    assert_eq!(status, ViewerStatus::Ok, "{:?}", last_error());
    assert!(!library.is_null());
    library
}

/// The strings behind a `ViewerCamera` the test passes in.
struct CameraInput {
    _strings: Vec<CString>,
    profiles: Vec<ViewerProfile>,
    camera: ViewerCamera,
}

impl CameraInput {
    fn new(id: u64, name: &str, address: &str, password: &str) -> Self {
        let mut strings = Vec::new();
        let mut keep = |value: &str| {
            let value = CString::new(value).unwrap();
            let ptr = value.as_ptr();
            strings.push(value);
            ptr
        };
        let profile = ViewerProfile {
            token: keep("main"),
            name: keep("Main stream"),
            width: 1920,
            height: 1080,
            codec: keep("H264"),
            audio_codec: ptr::null(),
        };
        let second = ViewerProfile {
            token: keep("sub"),
            name: keep("Sub stream"),
            width: 0,
            height: 0,
            codec: ptr::null(),
            audio_codec: keep("AAC"),
        };
        let camera = ViewerCamera {
            id,
            name: keep(name),
            address: keep(address),
            username: keep("admin"),
            password: keep(password),
            model: keep("Model X"),
            serial: keep("SN-1"),
            selected_profile: keep("main"),
            profiles: ptr::null(),
            profile_count: 0,
            needs_credentials: 0,
            invalid_address: 0,
        };
        let mut input = Self {
            _strings: strings,
            profiles: vec![profile, second],
            camera,
        };
        input.camera.profiles = input.profiles.as_ptr();
        input.camera.profile_count = input.profiles.len();
        input
    }
}

fn add(library: *mut ViewerLibrary, camera: &CameraInput) -> Result<u64, ViewerStatus> {
    let mut id = 0;
    // SAFETY: live handle, valid camera and out-pointer.
    match unsafe { viewer_library_add(library, &camera.camera, &mut id) } {
        ViewerStatus::Ok => Ok(id),
        status => Err(status),
    }
}

/// A list read from the library, freed on drop.
struct List(*mut ViewerCameraList);

impl List {
    fn read(library: *mut ViewerLibrary) -> Self {
        let mut list = ptr::null_mut();
        // SAFETY: live handle and valid out-pointer.
        let status = unsafe { viewer_library_list(library, &mut list) };
        assert_eq!(status, ViewerStatus::Ok, "{:?}", last_error());
        Self(list)
    }

    fn len(&self) -> usize {
        // SAFETY: the list is live.
        unsafe { viewer_camera_list_len(self.0) }
    }

    fn camera(&self, index: usize) -> &ViewerCamera {
        // SAFETY: the list is live, and the camera lives as long as it.
        unsafe { viewer_camera_list_get(self.0, index).as_ref() }.expect("camera in range")
    }
}

impl Drop for List {
    fn drop(&mut self) {
        // SAFETY: freed once.
        unsafe { viewer_camera_list_free(self.0) };
    }
}

fn free(library: *mut ViewerLibrary) {
    // SAFETY: the handle is live and freed once.
    unsafe { viewer_library_free(library) };
}

#[test]
fn cameras_round_trip_through_the_library() {
    let dir = tempfile::tempdir().unwrap();
    let host = Arc::new(Host::default());
    let library = open(dir.path(), &host);

    assert_eq!(List::read(library).len(), 0);
    let first = add(
        library,
        &CameraInput::new(0, "Front door", "192.168.1.10", "hunter2"),
    )
    .unwrap();
    let second = add(
        library,
        &CameraInput::new(99, "Garage", "https://cam.local:8443", "pw2"),
    )
    .unwrap();
    assert_eq!(
        (first, second),
        (1, 2),
        "the library assigns IDs and ignores the input's"
    );

    let list = List::read(library);
    assert_eq!(list.len(), 2);
    let camera = list.camera(0);
    assert_eq!(camera.id, 1);
    assert_eq!(text(camera.name), "Front door");
    assert_eq!(text(camera.address), "192.168.1.10");
    assert_eq!(text(camera.username), "admin");
    assert_eq!(text(camera.password), "hunter2");
    assert_eq!(text(camera.model), "Model X");
    assert_eq!(text(camera.serial), "SN-1");
    assert_eq!(text(camera.selected_profile), "main");
    assert!(camera.needs_credentials == 0 && camera.invalid_address == 0);
    assert_eq!(camera.profile_count, 2);
    // SAFETY: `profiles` points at `profile_count` profiles owned by the list.
    let profiles = unsafe { std::slice::from_raw_parts(camera.profiles, camera.profile_count) };
    assert_eq!(text(profiles[0].token), "main");
    assert_eq!(text(profiles[0].name), "Main stream");
    assert_eq!((profiles[0].width, profiles[0].height), (1920, 1080));
    assert_eq!(text(profiles[0].codec), "H264");
    assert!(profiles[0].audio_codec.is_null());
    assert_eq!(text(profiles[1].token), "sub");
    assert_eq!((profiles[1].width, profiles[1].height), (0, 0));
    assert!(profiles[1].codec.is_null());
    assert_eq!(text(profiles[1].audio_codec), "AAC");
    assert_eq!(list.camera(1).id, 2);
    assert_eq!(text(list.camera(1).address), "https://cam.local:8443");
    // SAFETY: the list is live.
    assert!(unsafe { viewer_camera_list_get(list.0, 2) }.is_null());
    drop(list);

    // Update: rename and change the password.
    let renamed = CameraInput::new(first, "Porch", "192.168.1.11", "new-password");
    // SAFETY: live handle and valid camera.
    assert_eq!(
        unsafe { viewer_library_update(library, &renamed.camera) },
        ViewerStatus::Ok
    );
    let list = List::read(library);
    assert_eq!(text(list.camera(0).name), "Porch");
    assert_eq!(text(list.camera(0).password), "new-password");
    drop(list);

    // Remove one camera; its password leaves the host's secret store.
    assert_eq!(host.secrets.lock().unwrap().len(), 2);
    // SAFETY: live handle.
    assert_eq!(
        unsafe { viewer_library_remove(library, second) },
        ViewerStatus::Ok
    );
    assert_eq!(
        unsafe { viewer_library_remove(library, second) },
        ViewerStatus::Ok
    );
    assert_eq!(host.secrets.lock().unwrap().len(), 1);
    assert_eq!(List::read(library).len(), 1);

    // The library survives a restart, and IDs are not reused within a handle.
    free(library);
    let library = open(dir.path(), &host);
    let list = List::read(library);
    assert_eq!(list.len(), 1);
    assert_eq!(text(list.camera(0).password), "new-password");
    drop(list);
    let third = add(library, &CameraInput::new(0, "Yard", "192.168.1.12", "pw3")).unwrap();
    assert_eq!(third, 2);
    free(library);
}

#[test]
fn passwords_stay_in_the_host_secret_store_and_off_the_disk() {
    let dir = tempfile::tempdir().unwrap();
    let host = Arc::new(Host::default());
    let library = open(dir.path(), &host);
    add(
        library,
        &CameraInput::new(0, "Cam", "10.0.0.2", "very-secret-password"),
    )
    .unwrap();
    free(library);

    assert!(
        host.secrets
            .lock()
            .unwrap()
            .values()
            .any(|v| v == "very-secret-password")
    );
    let mut files = 0;
    for entry in std::fs::read_dir(dir.path()).unwrap() {
        let bytes = std::fs::read(entry.unwrap().path()).unwrap();
        files += 1;
        assert!(
            !bytes.windows(20).any(|w| w == b"very-secret-password"),
            "a password reached the disk"
        );
    }
    assert!(files > 0);
}

#[test]
fn a_missing_secret_is_flagged_and_kept_missing_by_an_update() {
    let dir = tempfile::tempdir().unwrap();
    let host = Arc::new(Host::default());
    let library = open(dir.path(), &host);
    let id = add(library, &CameraInput::new(0, "Cam", "10.0.0.2", "pw")).unwrap();
    host.secrets.lock().unwrap().clear();

    let list = List::read(library);
    let camera = list.camera(0);
    assert_eq!(camera.needs_credentials, 1);
    assert_eq!(text(camera.password), "");

    // Saving other changes as read keeps the secret missing.
    let mut edit = CameraInput::new(id, "Renamed", "10.0.0.2", "");
    edit.camera.needs_credentials = 1;
    // SAFETY: live handle and valid camera.
    assert_eq!(
        unsafe { viewer_library_update(library, &edit.camera) },
        ViewerStatus::Ok
    );
    assert!(host.secrets.lock().unwrap().is_empty());
    assert_eq!(List::read(library).camera(0).needs_credentials, 1);

    // Supplying a password repairs it.
    let repaired = CameraInput::new(id, "Renamed", "10.0.0.2", "fresh");
    // SAFETY: as above.
    assert_eq!(
        unsafe { viewer_library_update(library, &repaired.camera) },
        ViewerStatus::Ok
    );
    let list = List::read(library);
    assert_eq!(list.camera(0).needs_credentials, 0);
    assert_eq!(text(list.camera(0).password), "fresh");
    drop(list);
    free(library);
}

#[test]
fn a_failing_secret_store_is_reported_with_the_hosts_message() {
    let dir = tempfile::tempdir().unwrap();
    let host = Arc::new(Host::default());
    let library = open(dir.path(), &host);
    let id = add(library, &CameraInput::new(0, "Cam", "10.0.0.2", "pw")).unwrap();

    host.locked.store(true, Ordering::SeqCst);
    let mut list = ptr::null_mut();
    // SAFETY: live handle and valid out-pointer.
    assert_eq!(
        unsafe { viewer_library_list(library, &mut list) },
        ViewerStatus::Storage
    );
    assert!(list.is_null());
    assert_eq!(last_error().as_deref(), Some("keychain is locked"));

    // A failed save leaves the camera as it was.
    let change = CameraInput::new(id, "Changed", "10.0.0.2", "other");
    // SAFETY: live handle and valid camera.
    assert_eq!(
        unsafe { viewer_library_update(library, &change.camera) },
        ViewerStatus::Storage
    );

    host.locked.store(false, Ordering::SeqCst);
    let list = List::read(library);
    assert_eq!(list.len(), 1);
    assert_eq!(text(list.camera(0).name), "Cam");
    assert_eq!(text(list.camera(0).password), "pw");
    drop(list);

    // The camera is removed even when its password cannot be deleted, and the
    // library deletes the password once the secret store works again.
    host.locked.store(true, Ordering::SeqCst);
    // SAFETY: live handle.
    assert_eq!(
        unsafe { viewer_library_remove(library, id) },
        ViewerStatus::Storage
    );
    assert!(last_error().unwrap().contains("could not be removed"));
    host.locked.store(false, Ordering::SeqCst);
    assert_eq!(List::read(library).len(), 0);
    assert!(host.secrets.lock().unwrap().is_empty());
    free(library);
}

#[test]
fn the_secret_store_is_destroyed_with_the_handle_and_not_after_a_failed_open() {
    let dir = tempfile::tempdir().unwrap();
    let host = Arc::new(Host::default());
    let library = open(dir.path(), &host);
    assert_eq!(host.destroyed.load(Ordering::SeqCst), 0);
    free(library);
    assert_eq!(host.destroyed.load(Ordering::SeqCst), 1);

    // A path below a regular file cannot be a library directory.
    let file = dir.path().join("file");
    std::fs::write(&file, b"x").unwrap();
    let path = CString::new(file.join("library").to_str().unwrap()).unwrap();
    let mut library = ptr::NonNull::<ViewerLibrary>::dangling().as_ptr();
    // SAFETY: valid arguments.
    let status = unsafe { viewer_library_open(path.as_ptr(), &table(&host), &mut library) };
    assert_eq!(status, ViewerStatus::Storage);
    assert!(library.is_null());
    assert!(last_error().is_some());
    assert_eq!(
        host.destroyed.load(Ordering::SeqCst),
        1,
        "the caller still owns user_data"
    );
}

#[test]
fn bad_arguments_are_reported_not_dereferenced() {
    let dir = tempfile::tempdir().unwrap();
    let host = Arc::new(Host::default());
    let path = CString::new(dir.path().to_str().unwrap()).unwrap();
    let secrets = table(&host);
    let mut library = ptr::null_mut();

    // SAFETY: NULL is accepted for every pointer below, and the rest is valid.
    unsafe {
        assert_eq!(
            viewer_library_open(path.as_ptr(), &secrets, ptr::null_mut()),
            ViewerStatus::NullPointer
        );
        assert_eq!(
            viewer_library_open(ptr::null(), &secrets, &mut library),
            ViewerStatus::NullPointer
        );
        assert_eq!(text(viewer_last_error()), "path is NULL");
        assert_eq!(
            viewer_library_open(path.as_ptr(), ptr::null(), &mut library),
            ViewerStatus::NullPointer
        );
        assert!(library.is_null());

        let incomplete = ViewerSecretStore {
            delete_secret: None,
            ..secrets
        };
        assert_eq!(
            viewer_library_open(path.as_ptr(), &incomplete, &mut library),
            ViewerStatus::InvalidArgument
        );
        let not_utf8 = c"\xff\xfe";
        assert_eq!(
            viewer_library_open(not_utf8.as_ptr(), &secrets, &mut library),
            ViewerStatus::InvalidArgument
        );
        assert!(library.is_null());
    }
    assert_eq!(host.destroyed.load(Ordering::SeqCst), 0);

    let library = open(dir.path(), &host);
    let camera = CameraInput::new(0, "Cam", "10.0.0.2", "pw");
    let mut id = 0_u64;
    let mut list = ptr::null_mut();
    // SAFETY: NULL is accepted for every pointer below, and the rest is valid.
    unsafe {
        assert_eq!(
            viewer_library_list(ptr::null_mut(), &mut list),
            ViewerStatus::NullPointer
        );
        assert_eq!(
            viewer_library_list(library, ptr::null_mut()),
            ViewerStatus::NullPointer
        );
        assert_eq!(
            viewer_library_add(ptr::null_mut(), &camera.camera, &mut id),
            ViewerStatus::NullPointer
        );
        assert_eq!(
            viewer_library_add(library, ptr::null(), &mut id),
            ViewerStatus::NullPointer
        );
        assert_eq!(
            viewer_library_add(library, &camera.camera, ptr::null_mut()),
            ViewerStatus::NullPointer
        );
        assert_eq!(
            viewer_library_update(library, ptr::null()),
            ViewerStatus::NullPointer
        );
        assert_eq!(
            viewer_library_remove(ptr::null_mut(), 1),
            ViewerStatus::NullPointer
        );
        assert_eq!(viewer_camera_list_len(ptr::null()), 0);
        assert!(viewer_camera_list_get(ptr::null(), 0).is_null());
        viewer_camera_list_free(ptr::null_mut());
        viewer_library_free(ptr::null_mut());
        assert_eq!(
            viewer_secret_reply_value(ptr::null_mut(), c"x".as_ptr()),
            ViewerStatus::NullPointer
        );
        assert_eq!(
            viewer_secret_reply_error(ptr::null_mut(), c"x".as_ptr()),
            ViewerStatus::NullPointer
        );
    }

    // A required string that is NULL, or profiles that are missing.
    let mut no_name = CameraInput::new(0, "Cam", "10.0.0.2", "pw");
    no_name.camera.name = ptr::null();
    assert_eq!(add(library, &no_name), Err(ViewerStatus::NullPointer));
    assert_eq!(last_error().as_deref(), Some("name is NULL"));
    let mut no_profiles = CameraInput::new(0, "Cam", "10.0.0.2", "pw");
    no_profiles.camera.profiles = ptr::null();
    assert_eq!(add(library, &no_profiles), Err(ViewerStatus::NullPointer));
    assert_eq!(List::read(library).len(), 0);

    // Invalid addresses and unknown cameras come from the store.
    let bad = CameraInput::new(0, "Cam", "http://user:pw@host", "pw");
    assert_eq!(add(library, &bad), Err(ViewerStatus::Storage));
    assert!(last_error().unwrap().contains("credentials"));
    let missing = CameraInput::new(42, "Cam", "10.0.0.2", "pw");
    // SAFETY: live handle and valid camera.
    assert_eq!(
        unsafe { viewer_library_update(library, &missing.camera) },
        ViewerStatus::Storage
    );
    assert_eq!(List::read(library).len(), 0);
    assert!(host.secrets.lock().unwrap().is_empty());
    free(library);
}

#[test]
fn a_camera_added_by_another_handle_does_not_break_adding() {
    let dir = tempfile::tempdir().unwrap();
    let host = Arc::new(Host::default());
    let first = open(dir.path(), &host);
    let second = open(dir.path(), &host);
    assert_eq!(
        add(first, &CameraInput::new(0, "A", "10.0.0.1", "a")).unwrap(),
        1
    );
    // `second` has not looked yet, so it works out the next ID itself.
    assert_eq!(
        add(second, &CameraInput::new(0, "B", "10.0.0.2", "b")).unwrap(),
        2
    );
    // `first` still expects 2: the add fails once, and a retry succeeds.
    assert_eq!(
        add(first, &CameraInput::new(0, "C", "10.0.0.3", "c")),
        Err(ViewerStatus::Storage)
    );
    assert_eq!(
        add(first, &CameraInput::new(0, "C", "10.0.0.3", "c")).unwrap(),
        3
    );
    assert_eq!(List::read(first).len(), 3);
    free(first);
    free(second);
}

#[test]
fn a_secret_store_that_breaks_its_contract_fails_the_call() {
    let dir = tempfile::tempdir().unwrap();
    let host = Arc::new(Host::default());
    let library = open(dir.path(), &host);
    let id = add(library, &CameraInput::new(0, "Cam", "10.0.0.2", "pw")).unwrap();

    for (mode, expected) in [(1, "gave no value"), (2, "failed to read")] {
        host.misbehave.store(mode, Ordering::SeqCst);
        let mut list = ptr::null_mut();
        // SAFETY: live handle and valid out-pointer.
        assert_eq!(
            unsafe { viewer_library_list(library, &mut list) },
            ViewerStatus::Storage
        );
        assert!(list.is_null());
        let message = last_error().unwrap();
        assert!(message.contains(expected), "{message}");
    }

    // `set` may not answer NOT_FOUND, so the new password is not saved.
    host.misbehave.store(3, Ordering::SeqCst);
    let change = CameraInput::new(id, "Cam", "10.0.0.2", "other");
    // SAFETY: live handle and valid camera.
    assert_eq!(
        unsafe { viewer_library_update(library, &change.camera) },
        ViewerStatus::Storage
    );

    host.misbehave.store(0, Ordering::SeqCst);
    let list = List::read(library);
    assert_eq!(text(list.camera(0).password), "pw");
    drop(list);
    free(library);
}

#[test]
fn bad_profile_data_is_rejected_before_the_store_is_touched() {
    let dir = tempfile::tempdir().unwrap();
    let host = Arc::new(Host::default());
    let library = open(dir.path(), &host);

    let mut huge = CameraInput::new(0, "Cam", "10.0.0.2", "pw");
    huge.camera.profile_count = usize::MAX;
    assert_eq!(add(library, &huge), Err(ViewerStatus::InvalidArgument));

    let mut no_token = CameraInput::new(0, "Cam", "10.0.0.2", "pw");
    no_token.profiles[0].token = ptr::null();
    assert_eq!(add(library, &no_token), Err(ViewerStatus::NullPointer));

    let mut not_utf8 = CameraInput::new(0, "Cam", "10.0.0.2", "pw");
    not_utf8.profiles[1].codec = c"\xff".as_ptr();
    assert_eq!(add(library, &not_utf8), Err(ViewerStatus::InvalidArgument));

    assert_eq!(List::read(library).len(), 0);
    assert!(host.secrets.lock().unwrap().is_empty());
    free(library);
}

#[test]
fn a_secret_store_without_destroy_is_accepted() {
    let dir = tempfile::tempdir().unwrap();
    let host = Arc::new(Host::default());
    let secrets = ViewerSecretStore {
        destroy: None,
        ..table(&host)
    };
    let path = CString::new(dir.path().to_str().unwrap()).unwrap();
    let mut library = ptr::null_mut();
    // SAFETY: valid arguments; `host` outlives the handle.
    assert_eq!(
        unsafe { viewer_library_open(path.as_ptr(), &secrets, &mut library) },
        ViewerStatus::Ok
    );
    add(library, &CameraInput::new(0, "Cam", "10.0.0.2", "pw")).unwrap();
    free(library);
    assert_eq!(host.destroyed.load(Ordering::SeqCst), 0);
}

#[test]
fn a_handle_can_move_to_another_thread() {
    struct Handle(*mut ViewerLibrary);
    // SAFETY: the test uses the handle from one thread at a time.
    unsafe impl Send for Handle {}

    let dir = tempfile::tempdir().unwrap();
    let host = Arc::new(Host::default());
    let handle = Handle(open(dir.path(), &host));
    let handle = std::thread::spawn(move || {
        let handle = handle;
        add(handle.0, &CameraInput::new(0, "Cam", "10.0.0.2", "pw")).unwrap();
        handle
    })
    .join()
    .unwrap();
    assert_eq!(List::read(handle.0).len(), 1);
    free(handle.0);
}
