//! The camera library and the credential hand-off.
//!
//! A [`ViewerLibrary`] wraps the same SQLite-backed store the GTK app uses
//! (`viewer_core::storage::PersistentStore`), opened in a directory the host
//! app chooses. The store never writes passwords to disk: it keeps one secret
//! per camera in a [`ViewerSecretStore`], a table of C callbacks the native app
//! backs with its platform store (Keychain on macOS, Credential Manager on
//! Windows).
//!
//! # Threads
//!
//! Every call is synchronous and runs on the calling thread, including the
//! secret store callbacks, which are only ever invoked from inside a
//! `viewer_library_*` call on that handle. A handle is used by one thread at a
//! time (see the crate documentation); the callbacks therefore run on whatever
//! thread that is, and the library starts no threads. The camera library has
//! no change notifications: the host reads the list again after a change.

use std::ffi::{CStr, CString, c_char, c_void};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use viewer_core::secrets::{SecretError, SecretStore};
use viewer_core::storage::{PersistentStore, Source, SourceStore};

use crate::{Failure, ViewerStatus, guard};

pub(crate) type Fail = Failure<String>;

pub(crate) fn fail(status: ViewerStatus, message: impl Into<String>) -> Fail {
    Failure(status, message.into())
}

fn storage(error: impl std::fmt::Display) -> Fail {
    fail(ViewerStatus::Storage, error.to_string())
}

/// Copies `text` into a C string, keeping what precedes an interior NUL.
pub(crate) fn c_string(text: &str) -> CString {
    let text = text.split('\0').next().unwrap_or_default();
    CString::new(text).unwrap_or_default()
}

/// Reads a required NUL-terminated UTF-8 argument.
///
/// # Safety
///
/// A non-null `ptr` must point to a NUL-terminated string that stays valid
/// for `'a`.
pub(crate) unsafe fn required<'a>(ptr: *const c_char, name: &str) -> Result<&'a str, Fail> {
    if ptr.is_null() {
        return Err(fail(ViewerStatus::NullPointer, format!("{name} is NULL")));
    }
    // SAFETY: non-null, and the caller guarantees it is a valid C string.
    unsafe { CStr::from_ptr(ptr) }.to_str().map_err(|_| {
        fail(
            ViewerStatus::InvalidArgument,
            format!("{name} is not UTF-8"),
        )
    })
}

/// Like [`required`], but NULL means "none".
///
/// # Safety
///
/// As for [`required`].
pub(crate) unsafe fn optional<'a>(ptr: *const c_char, name: &str) -> Result<Option<&'a str>, Fail> {
    if ptr.is_null() {
        return Ok(None);
    }
    // SAFETY: forwarded; `ptr` is non-null.
    unsafe { required(ptr, name) }.map(Some)
}

// ---------------------------------------------------------------------------
// Secret store hand-off
// ---------------------------------------------------------------------------

/// What a secret store callback returns: the operation succeeded. For `get_secret`,
/// the value was delivered with `viewer_secret_reply_value`.
pub const VIEWER_SECRET_OK: i32 = 0;
/// What `get_secret` returns when it found no secret under the key. `delete_secret` also
/// accepts it, and treats a missing secret as already removed.
pub const VIEWER_SECRET_NOT_FOUND: i32 = 1;
/// What a callback returns when the platform store failed, for example because
/// it is locked. `viewer_secret_reply_error` can say why. Any value other than
/// the two above is also a failure.
pub const VIEWER_SECRET_FAILED: i32 = 2;

/// Where a secret store callback delivers its answer. It is valid only until
/// the callback returns.
pub struct ViewerSecretReply {
    value: Option<String>,
    error: Option<String>,
}

/// The native app's secret store, as a table of callbacks.
///
/// `get_secret`, `set_secret` and `delete_secret` are required; `destroy` may be NULL. Keys and
/// secrets are NUL-terminated UTF-8 strings that are valid only during the
/// callback; copy what must be kept. Callbacks run synchronously on the thread
/// that called the `viewer_library_*` function and must not call back into the
/// same library handle. They may be called from any `viewer_library_*`
/// function that touches cameras, and also while the library is opened.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ViewerSecretStore {
    /// Passed back to every callback.
    pub user_data: *mut c_void,
    /// Looks up the secret saved under `key`. On success call
    /// `viewer_secret_reply_value` with it and return `VIEWER_SECRET_OK`; if
    /// there is none, return `VIEWER_SECRET_NOT_FOUND`.
    pub get_secret: Option<
        unsafe extern "C" fn(
            user_data: *mut c_void,
            key: *const c_char,
            reply: *mut ViewerSecretReply,
        ) -> i32,
    >,
    /// Saves `secret` under `key`, replacing any previous secret.
    pub set_secret: Option<
        unsafe extern "C" fn(
            user_data: *mut c_void,
            key: *const c_char,
            secret: *const c_char,
            reply: *mut ViewerSecretReply,
        ) -> i32,
    >,
    /// Removes the secret saved under `key`. Removing a missing secret
    /// succeeds.
    pub delete_secret: Option<
        unsafe extern "C" fn(
            user_data: *mut c_void,
            key: *const c_char,
            reply: *mut ViewerSecretReply,
        ) -> i32,
    >,
    /// Called once, when the library handle is freed, to release `user_data`.
    pub destroy: Option<unsafe extern "C" fn(user_data: *mut c_void)>,
}

/// Delivers the secret a `get_secret` callback found. The library copies `value`.
///
/// # Safety
///
/// `reply` must be NULL or the reply passed to the running callback, and
/// `value` NULL or a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn viewer_secret_reply_value(
    reply: *mut ViewerSecretReply,
    value: *const c_char,
) -> ViewerStatus {
    guard(|| {
        // SAFETY: the caller guarantees a non-null `reply` is live.
        let reply = unsafe { reply.as_mut() }
            .ok_or_else(|| fail(ViewerStatus::NullPointer, "reply is NULL"))?;
        // SAFETY: the caller guarantees a valid C string.
        reply.value = Some(unsafe { required(value, "value") }?.to_owned());
        Ok(())
    })
}

/// Describes why a callback failed, for `viewer_last_error`. The library
/// copies `message`. Never put a secret in it.
///
/// # Safety
///
/// As for `viewer_secret_reply_value`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn viewer_secret_reply_error(
    reply: *mut ViewerSecretReply,
    message: *const c_char,
) -> ViewerStatus {
    guard(|| {
        // SAFETY: the caller guarantees a non-null `reply` is live.
        let reply = unsafe { reply.as_mut() }
            .ok_or_else(|| fail(ViewerStatus::NullPointer, "reply is NULL"))?;
        // SAFETY: the caller guarantees a valid C string.
        reply.error = Some(unsafe { required(message, "message") }?.to_owned());
        Ok(())
    })
}

type SecretGet = unsafe extern "C" fn(*mut c_void, *const c_char, *mut ViewerSecretReply) -> i32;
type SecretSet =
    unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char, *mut ViewerSecretReply) -> i32;
type SecretDelete = SecretGet;

/// A [`SecretStore`] that calls the host's callbacks.
struct CallbackSecretStore {
    table: ViewerSecretStore,
    get: SecretGet,
    set: SecretSet,
    delete: SecretDelete,
    /// Set once the library handle exists. Until then the caller still owns
    /// `user_data`, so a failed open does not call `destroy`.
    accepted: Arc<AtomicBool>,
}

// SAFETY: `user_data` is the host's pointer, only used to call the host's
// callbacks. The library calls them from the thread using the handle, and the
// handle is used by one thread at a time (moving it between threads is the
// host's decision, and its callbacks must tolerate it).
unsafe impl Send for CallbackSecretStore {}

impl Drop for CallbackSecretStore {
    fn drop(&mut self) {
        if let (true, Some(destroy)) = (self.accepted.load(Ordering::Acquire), self.table.destroy) {
            // SAFETY: the host supplied `destroy` for this `user_data`, and
            // this runs once.
            unsafe { destroy(self.table.user_data) };
        }
    }
}

impl CallbackSecretStore {
    fn run(
        &self,
        what: &str,
        key: &str,
        call: impl FnOnce(*const c_char, *mut ViewerSecretReply) -> i32,
    ) -> Result<(i32, Option<String>), SecretError> {
        let key = CString::new(key).map_err(|_| "secret key contains a NUL byte")?;
        let mut reply = ViewerSecretReply {
            value: None,
            error: None,
        };
        let result = call(key.as_ptr(), &mut reply);
        match result {
            VIEWER_SECRET_OK | VIEWER_SECRET_NOT_FOUND => Ok((result, reply.value)),
            _ => Err(reply
                .error
                .unwrap_or_else(|| format!("the secret store failed to {what} a secret"))
                .into()),
        }
    }
}

impl SecretStore for CallbackSecretStore {
    fn get(&self, key: &str) -> Result<Option<String>, SecretError> {
        let (user_data, get) = (self.table.user_data, self.get);
        // SAFETY: the host's callback, called with its `user_data`, a valid
        // key and a reply that lives through the call.
        match self.run("read", key, |key, reply| unsafe {
            get(user_data, key, reply)
        })? {
            (VIEWER_SECRET_NOT_FOUND, _) => Ok(None),
            (_, Some(value)) => Ok(Some(value)),
            (_, None) => Err("the secret store reported a secret but gave no value".into()),
        }
    }

    fn set(&self, key: &str, secret: &str) -> Result<(), SecretError> {
        let secret = CString::new(secret).map_err(|_| "a password cannot contain a NUL byte")?;
        let (user_data, set) = (self.table.user_data, self.set);
        // SAFETY: as for `get`, with a valid secret string.
        match self.run("save", key, |key, reply| unsafe {
            set(user_data, key, secret.as_ptr(), reply)
        })? {
            (VIEWER_SECRET_OK, _) => Ok(()),
            _ => Err("the secret store did not save the secret".into()),
        }
    }

    fn delete(&self, key: &str) -> Result<(), SecretError> {
        let (user_data, delete) = (self.table.user_data, self.delete);
        // SAFETY: as for `get`.
        self.run("remove", key, |key, reply| unsafe {
            delete(user_data, key, reply)
        })
        .map(|_| ())
    }
}

// ---------------------------------------------------------------------------
// Camera data
// ---------------------------------------------------------------------------

/// One media profile of a camera.
///
/// As returned by the library, every string stays valid until the list that
/// holds it is freed. As passed in, strings are copied during the call.
#[repr(C)]
pub struct ViewerProfile {
    /// The ONVIF profile token. Never NULL.
    pub token: *const c_char,
    /// A display name. Never NULL.
    pub name: *const c_char,
    /// Frame size in pixels, 0 when unknown.
    pub width: u32,
    pub height: u32,
    /// Video codec such as `"H264"`, or NULL when unknown.
    pub codec: *const c_char,
    /// Audio codec, or NULL when the profile has no audio.
    pub audio_codec: *const c_char,
}

/// One camera of the library.
///
/// It is both what the library returns (borrowed from a `ViewerCameraList`,
/// valid until that list is freed) and what the host passes to
/// `viewer_library_add` and `viewer_library_update` (copied during the call).
/// The password is a secret: the host should not log or keep it longer than
/// it needs.
///
/// Required strings are never NULL when returned and must not be NULL when
/// passed in; use `""` for an empty value.
#[repr(C)]
pub struct ViewerCamera {
    /// The camera's identifier. Ignored by `viewer_library_add`, which assigns
    /// one.
    pub id: u64,
    pub name: *const c_char,
    /// A host name or HTTP(S) URL, without credentials, query or fragment.
    pub address: *const c_char,
    pub username: *const c_char,
    /// The password from the secret store; `""` when `needs_credentials`.
    pub password: *const c_char,
    pub model: *const c_char,
    pub serial: *const c_char,
    /// The token of the selected profile, or NULL for none.
    pub selected_profile: *const c_char,
    /// `profile_count` profiles. May be NULL when the count is 0.
    pub profiles: *const ViewerProfile,
    pub profile_count: usize,
    /// A flag, 0 or 1, stored in one byte so that every language lays the
    /// struct out the same way (a C# caller must not marshal it as a 4-byte
    /// BOOL). On input, any non-zero value means set.
    ///
    /// The secret store has no password for this camera, so `password` is
    /// empty. Pass the value back unchanged when saving other changes, and
    /// `false` together with the new password once the user supplies one.
    pub needs_credentials: u8,
    /// A flag like `needs_credentials`. The saved address no longer validates. The camera can still be edited
    /// or removed; saving it fails until the address is valid. Ignored when
    /// passed in.
    pub invalid_address: u8,
}

/// Strings and profile arrays one returned camera points into.
struct CameraMemory {
    strings: Vec<CString>,
    profiles: Vec<ViewerProfile>,
}

impl CameraMemory {
    /// Copies `text` and returns a pointer that lives as long as `self`. A
    /// `CString` keeps its bytes on the heap, so the pointer survives moves.
    fn text(&mut self, text: &str) -> *const c_char {
        self.strings.push(c_string(text));
        self.strings
            .last()
            .map_or(std::ptr::null(), |text| text.as_ptr())
    }

    fn optional_text(&mut self, text: Option<&str>) -> *const c_char {
        text.map_or(std::ptr::null(), |text| self.text(text))
    }
}

fn export(source: &Source) -> (ViewerCamera, CameraMemory) {
    let mut memory = CameraMemory {
        strings: Vec::new(),
        profiles: Vec::new(),
    };
    for profile in &source.profiles {
        let exported = ViewerProfile {
            token: memory.text(&profile.token),
            name: memory.text(&profile.name),
            width: profile.width.unwrap_or(0),
            height: profile.height.unwrap_or(0),
            codec: memory.optional_text(profile.codec.as_deref()),
            audio_codec: memory.optional_text(profile.audio_codec.as_deref()),
        };
        memory.profiles.push(exported);
    }
    let camera = ViewerCamera {
        id: source.id,
        name: memory.text(&source.name),
        address: memory.text(&source.address),
        username: memory.text(&source.username),
        password: memory.text(&source.password),
        model: memory.text(&source.model),
        serial: memory.text(&source.serial),
        selected_profile: memory.optional_text(source.selected_profile.as_deref()),
        profiles: if memory.profiles.is_empty() {
            std::ptr::null()
        } else {
            memory.profiles.as_ptr()
        },
        profile_count: memory.profiles.len(),
        needs_credentials: u8::from(source.needs_credentials),
        invalid_address: u8::from(source.invalid_address),
    };
    (camera, memory)
}

/// The most profiles a camera may carry in. Real cameras have a handful; the
/// bound keeps a garbage `profile_count` from becoming an enormous slice.
const MAX_PROFILES: usize = 1024;

/// Copies a host-supplied camera into the core's type.
///
/// # Safety
///
/// `camera` must be valid as documented on `ViewerCamera`.
pub(crate) unsafe fn import(camera: &ViewerCamera) -> Result<Source, Fail> {
    // SAFETY: the caller guarantees the strings are valid.
    unsafe {
        let profiles = if camera.profile_count == 0 {
            &[]
        } else if camera.profiles.is_null() {
            return Err(fail(ViewerStatus::NullPointer, "profiles is NULL"));
        } else if camera.profile_count > MAX_PROFILES {
            return Err(fail(
                ViewerStatus::InvalidArgument,
                "profile_count is too large",
            ));
        } else {
            std::slice::from_raw_parts(camera.profiles, camera.profile_count)
        };
        let profiles = profiles
            .iter()
            .map(|profile| {
                Ok(onvif::Profile {
                    token: required(profile.token, "profile token")?.to_owned(),
                    name: required(profile.name, "profile name")?.to_owned(),
                    width: (profile.width != 0).then_some(profile.width),
                    height: (profile.height != 0).then_some(profile.height),
                    codec: optional(profile.codec, "profile codec")?.map(str::to_owned),
                    audio_codec: optional(profile.audio_codec, "profile audio codec")?
                        .map(str::to_owned),
                })
            })
            .collect::<Result<Vec<_>, Fail>>()?;
        Ok(Source {
            id: camera.id,
            name: required(camera.name, "name")?.to_owned(),
            address: required(camera.address, "address")?.to_owned(),
            username: required(camera.username, "username")?.to_owned(),
            password: required(camera.password, "password")?.to_owned(),
            model: required(camera.model, "model")?.to_owned(),
            serial: required(camera.serial, "serial")?.to_owned(),
            profiles,
            selected_profile: optional(camera.selected_profile, "selected_profile")?
                .map(str::to_owned),
            needs_credentials: camera.needs_credentials != 0,
            invalid_address: false,
        })
    }
}

/// The cameras `viewer_library_list` read, in ascending ID order, or the one
/// camera a `viewer_camera_probe` found.
///
/// Release it with `viewer_camera_list_free`. It holds passwords, so free it
/// as soon as it is not needed. The library does not overwrite the memory when
/// it frees it.
pub struct ViewerCameraList {
    cameras: Vec<ViewerCamera>,
    /// Owns what `cameras` points into.
    _memory: Vec<CameraMemory>,
}

impl ViewerCameraList {
    /// A list of one camera, such as the result of a probe.
    pub(crate) fn single(source: &Source) -> Self {
        let (camera, memory) = export(source);
        Self {
            cameras: vec![camera],
            _memory: vec![memory],
        }
    }
}

/// Returns how many cameras the list holds; 0 for NULL.
///
/// # Safety
///
/// `list` must be NULL or a live list from `viewer_library_list`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn viewer_camera_list_len(list: *const ViewerCameraList) -> usize {
    // SAFETY: the caller guarantees a non-null `list` is live.
    unsafe { list.as_ref() }.map_or(0, |list| list.cameras.len())
}

/// Returns the camera at `index`, or NULL for NULL or an index out of range.
///
/// The camera is borrowed from the list: do not free it, and do not use it
/// after the list is freed.
///
/// # Safety
///
/// `list` must be NULL or a live list from `viewer_library_list`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn viewer_camera_list_get(
    list: *const ViewerCameraList,
    index: usize,
) -> *const ViewerCamera {
    // SAFETY: the caller guarantees a non-null `list` is live.
    unsafe { list.as_ref() }
        .and_then(|list| list.cameras.get(index))
        .map_or(std::ptr::null(), std::ptr::from_ref)
}

/// Releases a list from `viewer_library_list` or a probe result and every camera borrowed from
/// it. NULL is accepted and ignored.
///
/// # Safety
///
/// `list` must be NULL or a list from this library that has not been freed, and neither it nor
/// anything borrowed from it may be used afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn viewer_camera_list_free(list: *mut ViewerCameraList) {
    if list.is_null() {
        return;
    }
    // SAFETY: the caller guarantees `list` came from `viewer_library_list`
    // and is freed once.
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        drop(unsafe { Box::from_raw(list) })
    }));
}

// ---------------------------------------------------------------------------
// The library handle
// ---------------------------------------------------------------------------

/// An opaque handle to an open camera library.
///
/// Create it with `viewer_library_open` and release it with
/// `viewer_library_free`. It is not thread safe.
pub struct ViewerLibrary {
    store: PersistentStore,
    /// The ID the next added camera gets, once known.
    next_id: Option<u64>,
}

/// Opens the camera library in the directory `path`, creating it when it does
/// not exist, and stores the handle in `*out`.
///
/// Camera details are kept in a database inside `path`. Passwords never touch
/// the disk: they are read from and written to `secrets`. The library copies
/// the table, so it need not outlive the call; `user_data` must stay valid
/// until the handle is freed, when `destroy` (if set) is called.
///
/// On success `*out` owns the handle and must be released with
/// `viewer_library_free`. On failure `*out` is set to NULL, `destroy` is not
/// called and the caller still owns `user_data`.
///
/// `path` is a NUL-terminated UTF-8 path to a directory dedicated to this
/// library, such as `Application Support/<app>/library`, never a shared
/// folder: the library creates its database and lock files there and, if the
/// directory is readable by other users, restricts it to the current user.
/// Two processes may open the same directory; they take turns using it through
/// a lock file, so a secret store callback must not wait for another thread or
/// process that is using the same directory.
///
/// # Safety
///
/// `out` must be NULL or point to memory valid for writing one pointer. `path`
/// must be NULL or a NUL-terminated string, and `secrets` NULL or point to a
/// valid `ViewerSecretStore` for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn viewer_library_open(
    path: *const c_char,
    secrets: *const ViewerSecretStore,
    out: *mut *mut ViewerLibrary,
) -> ViewerStatus {
    guard(|| {
        if out.is_null() {
            return Err(fail(ViewerStatus::NullPointer, "out is NULL"));
        }
        // SAFETY: `out` is non-null and the caller guarantees it is writable.
        unsafe { out.write(std::ptr::null_mut()) };
        // SAFETY: the caller guarantees a valid string.
        let path = unsafe { required(path, "path") }?;
        // SAFETY: the caller guarantees a non-null `secrets` is valid.
        let table = *unsafe { secrets.as_ref() }
            .ok_or_else(|| fail(ViewerStatus::NullPointer, "secrets is NULL"))?;
        let (Some(get), Some(set), Some(delete)) =
            (table.get_secret, table.set_secret, table.delete_secret)
        else {
            return Err(fail(
                ViewerStatus::InvalidArgument,
                "secrets needs get_secret, set_secret and delete_secret callbacks",
            ));
        };
        let accepted = Arc::new(AtomicBool::new(false));
        let secret_store = CallbackSecretStore {
            table,
            get,
            set,
            delete,
            accepted: Arc::clone(&accepted),
        };
        let store =
            PersistentStore::open_at(Path::new(path), Box::new(secret_store)).map_err(storage)?;
        accepted.store(true, Ordering::Release);
        let library = Box::new(ViewerLibrary {
            store,
            next_id: None,
        });
        // SAFETY: as above.
        unsafe { out.write(Box::into_raw(library)) };
        Ok(())
    })
}

/// Releases a handle from `viewer_library_open` and calls the secret store's
/// `destroy`. NULL is accepted and ignored.
///
/// # Safety
///
/// `library` must be NULL or a handle that has not been freed, and it must
/// not be used afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn viewer_library_free(library: *mut ViewerLibrary) {
    if library.is_null() {
        return;
    }
    // A panic while dropping must not unwind into the caller.
    // SAFETY: the caller guarantees `library` is live and freed once.
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        drop(unsafe { Box::from_raw(library) })
    }));
}

/// Reads every camera, with its password from the secret store, into a list
/// stored in `*out`, ordered by ID.
///
/// A camera whose password is missing from the secret store is still listed,
/// with `needs_credentials` set. If the secret store itself fails, the call
/// fails and returns no cameras, so a retry can recover every password.
///
/// On success `*out` owns the list and must be released with
/// `viewer_camera_list_free`. On failure `*out` is set to NULL.
///
/// # Safety
///
/// `library` must be NULL or a live handle, and `out` NULL or point to memory
/// valid for writing one pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn viewer_library_list(
    library: *mut ViewerLibrary,
    out: *mut *mut ViewerCameraList,
) -> ViewerStatus {
    guard(|| {
        if out.is_null() {
            return Err(fail(ViewerStatus::NullPointer, "out is NULL"));
        }
        // SAFETY: `out` is non-null and the caller guarantees it is writable.
        unsafe { out.write(std::ptr::null_mut()) };
        // SAFETY: the caller guarantees a non-null `library` is live.
        let library = unsafe { library.as_mut() }
            .ok_or_else(|| fail(ViewerStatus::NullPointer, "library is NULL"))?;
        let sources = library.store.list().map_err(storage)?;
        library.next_id = sources
            .iter()
            .map(|source| source.id)
            .max()
            .map_or(Some(1), |id| id.checked_add(1));
        let (cameras, memory) = sources.iter().map(export).unzip();
        let list = Box::new(ViewerCameraList {
            cameras,
            _memory: memory,
        });
        // SAFETY: as above.
        unsafe { out.write(Box::into_raw(list)) };
        Ok(())
    })
}

/// Adds a camera and stores its new ID in `*out_id`. The library assigns the
/// ID; `camera->id` is ignored.
///
/// The address must be a host or an HTTP(S) URL without credentials, query or
/// fragment. If another process added a camera meanwhile and the ID was
/// taken, the call fails and a retry picks a fresh one. `*out_id` is written
/// only on success.
///
/// # Safety
///
/// `library` must be NULL or a live handle, `camera` NULL or a valid
/// `ViewerCamera` (strings, profiles) and `out_id` NULL or point to memory
/// valid for writing a `uint64_t`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn viewer_library_add(
    library: *mut ViewerLibrary,
    camera: *const ViewerCamera,
    out_id: *mut u64,
) -> ViewerStatus {
    guard(|| {
        // SAFETY: the caller guarantees a non-null `library` is live.
        let library = unsafe { library.as_mut() }
            .ok_or_else(|| fail(ViewerStatus::NullPointer, "library is NULL"))?;
        // SAFETY: the caller guarantees a non-null `camera` is valid.
        let camera = unsafe { camera.as_ref() }
            .ok_or_else(|| fail(ViewerStatus::NullPointer, "camera is NULL"))?;
        if out_id.is_null() {
            return Err(fail(ViewerStatus::NullPointer, "out_id is NULL"));
        }
        // SAFETY: as above.
        let mut source = unsafe { import(camera) }?;
        let id = match library.next_id {
            Some(id) => id,
            None => library
                .store
                .list()
                .map_err(storage)?
                .iter()
                .map(|source| source.id)
                .max()
                .map_or(Some(1), |id| id.checked_add(1))
                .ok_or_else(|| fail(ViewerStatus::Storage, "camera IDs are exhausted"))?,
        };
        source.id = id;
        match library.store.insert(source) {
            Ok(()) => {
                library.next_id = id.checked_add(1);
                // SAFETY: `out_id` is non-null and the caller guarantees it is writable.
                unsafe { out_id.write(id) };
                Ok(())
            }
            Err(error) => {
                // The store may have changed under us; look again next time.
                library.next_id = None;
                Err(storage(error))
            }
        }
    })
}

/// Replaces the camera whose ID is `camera->id` with `camera`. Fails if there
/// is no such camera.
///
/// To change details but keep the password, pass the password and
/// `needs_credentials` exactly as `viewer_library_list` returned them.
///
/// # Safety
///
/// `library` must be NULL or a live handle, and `camera` NULL or a valid
/// `ViewerCamera` (strings, profiles).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn viewer_library_update(
    library: *mut ViewerLibrary,
    camera: *const ViewerCamera,
) -> ViewerStatus {
    guard(|| {
        // SAFETY: the caller guarantees a non-null `library` is live.
        let library = unsafe { library.as_mut() }
            .ok_or_else(|| fail(ViewerStatus::NullPointer, "library is NULL"))?;
        // SAFETY: the caller guarantees a non-null `camera` is valid.
        let camera = unsafe { camera.as_ref() }
            .ok_or_else(|| fail(ViewerStatus::NullPointer, "camera is NULL"))?;
        // SAFETY: as above.
        let source = unsafe { import(camera) }?;
        library.store.update(source).map_err(storage)
    })
}

/// Removes the camera with `id`, and its password from the secret store.
/// Removing a camera that does not exist succeeds.
///
/// # Safety
///
/// `library` must be NULL or a live handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn viewer_library_remove(
    library: *mut ViewerLibrary,
    id: u64,
) -> ViewerStatus {
    guard(|| {
        // SAFETY: the caller guarantees a non-null `library` is live.
        let library = unsafe { library.as_mut() }
            .ok_or_else(|| fail(ViewerStatus::NullPointer, "library is NULL"))?;
        library.store.remove(id).map_err(storage)
    })
}
