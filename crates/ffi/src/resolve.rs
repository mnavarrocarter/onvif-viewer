//! One-shot ONVIF queries: the RTSP stream URI of a profile, and a probe of a
//! camera's device information and profiles.
//!
//! Both talk to the camera over the network, which can take many seconds, so
//! neither blocks the caller. Each starts a [`ViewerRequest`], which owns one
//! thread with its own single-threaded runtime, and reports the outcome once
//! through a callback table, like the PTZ control does.
//!
//! # Threads
//!
//! `on_done` runs once on the request's thread, never on the caller's, so a
//! host that updates a user interface must hand the result to its own UI
//! thread, and without waiting for it. It can run before the function that
//! started the request returns. `on_done` must not call any function on the
//! request, and must not wait for the thread that frees it
//! (`viewer_request_free` waits for the request's thread).
//!
//! Freeing a request that has not finished cancels it: the network operation
//! is dropped and `on_done` never runs.

use std::ffi::{CString, c_char, c_void};
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use tokio::sync::oneshot;
use viewer_core::storage::Source;

use crate::library::{Fail, ViewerCamera, ViewerCameraList, fail, import, optional, required};
use crate::{ViewerStatus, guard};

/// The caller's `user_data` and `destroy`, released after the last callback.
struct Host {
    user_data: *mut c_void,
    destroy: Option<unsafe extern "C" fn(*mut c_void)>,
    /// Set once the request exists. Until then the caller still owns
    /// `user_data`, so a failed start does not call `destroy`.
    accepted: AtomicBool,
}

// SAFETY: `user_data` is the host's pointer, only used to call the host's
// callback, which the host documents as usable from the request's thread.
unsafe impl Send for Host {}
// SAFETY: the other fields are atomics and a function pointer.
unsafe impl Sync for Host {}

impl Drop for Host {
    fn drop(&mut self) {
        if let (true, Some(destroy)) = (self.accepted.load(Ordering::Acquire), self.destroy) {
            // SAFETY: the host supplied `destroy` for this `user_data`, and
            // this runs once, after the thread dropped its reference.
            unsafe { destroy(self.user_data) };
        }
    }
}

/// An opaque handle to a running or finished camera query.
///
/// Release it with `viewer_request_free`, which cancels a query that has not
/// finished. Its functions are not thread safe: use them from one thread at a
/// time.
pub struct ViewerRequest {
    cancel: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
    /// Keeps `user_data` until the handle is freed, when `destroy` runs.
    _host: Arc<Host>,
}

impl Drop for ViewerRequest {
    fn drop(&mut self) {
        // Ignored when the thread has finished and dropped the receiver.
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Runs the future `make` builds on a thread of its own and hands its result
/// to `done`, unless the request is freed first. Returns the handle.
fn start<F, Fut, T>(
    host: Arc<Host>,
    name: &str,
    make: F,
    done: impl FnOnce(Result<T, String>) + Send + 'static,
) -> Result<Box<ViewerRequest>, Fail>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = Result<T, onvif::Error>>,
{
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| fail(ViewerStatus::Failed, "could not start the request runtime"))?;
    let (cancel, mut cancelled) = oneshot::channel();
    let for_thread = Arc::clone(&host);
    let thread = std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                runtime.block_on(async {
                    tokio::select! {
                        result = make() => Some(result),
                        _ = &mut cancelled => None,
                    }
                })
            }));
            // A host name lookup runs on the runtime's blocking pool and cannot
            // be cancelled; dropping the runtime would wait for it, and
            // `viewer_request_free` waits for this thread.
            runtime.shutdown_background();
            // A cancelled query reports nothing. A panic is reported as a failure.
            match outcome {
                Ok(Some(result)) => done(result.map_err(|error| error.to_string())),
                Ok(None) => {}
                Err(_) => done(Err("the camera query panicked".to_owned())),
            }
            // The host's `destroy` runs when the handle drops its reference.
            drop(for_thread);
        })
        .map_err(|_| fail(ViewerStatus::Failed, "could not start the request thread"))?;
    host.accepted.store(true, Ordering::Release);
    Ok(Box::new(ViewerRequest {
        cancel: Some(cancel),
        thread: Some(thread),
        _host: host,
    }))
}

/// Releases a request from `viewer_stream_uri_resolve` or
/// `viewer_camera_probe`, and calls the callbacks' `destroy`. NULL is accepted
/// and ignored.
///
/// A request that has not finished is cancelled: `on_done` then never runs. If
/// `on_done` is running, this waits for it to return. When this returns, no
/// callback runs again. It must not be called from a callback.
///
/// # Safety
///
/// `request` must be NULL or a handle that has not been freed, and it must not
/// be used afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn viewer_request_free(request: *mut ViewerRequest) {
    if request.is_null() {
        return;
    }
    // A panic while dropping must not unwind into the caller.
    // SAFETY: the caller guarantees `request` is live and freed once.
    let _ = catch_unwind(AssertUnwindSafe(|| drop(unsafe { Box::from_raw(request) })));
}

/// Releases a string this library returned as owned, such as the stream URI
/// `viewer_stream_uri_resolve` delivers. NULL is accepted and ignored.
///
/// The string may hold credentials: it is not overwritten when freed.
///
/// # Safety
///
/// `string` must be NULL or an owned string from this library that has not
/// been freed, and it must not be used afterwards. Never pass anything else,
/// and never free such a string with the caller's `free`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn viewer_string_free(string: *mut c_char) {
    if string.is_null() {
        return;
    }
    // SAFETY: the caller guarantees `string` came from `CString::into_raw`
    // here and is freed once.
    let _ = catch_unwind(AssertUnwindSafe(|| {
        drop(unsafe { CString::from_raw(string) })
    }));
}

/// Passes a failure to a callback as a status and a message.
fn report_failure(message: &str) -> (ViewerStatus, CString) {
    (ViewerStatus::Failed, crate::library::c_string(message))
}

// ---------------------------------------------------------------------------
// Stream URI
// ---------------------------------------------------------------------------

/// How the library reports the outcome of `viewer_stream_uri_resolve`.
///
/// `on_done` is required; `destroy` may be NULL. `on_done` runs once, on a
/// thread the library owns, never on the caller's, and it can run before
/// `viewer_stream_uri_resolve` returns, so `user_data` must be usable from the
/// start. It must not call any function on the request, and must not wait for
/// the thread that calls `viewer_request_free`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ViewerStreamUriCallbacks {
    /// Passed back to the callbacks. It is used from the request's thread, so
    /// what it points to must tolerate that.
    pub user_data: *mut c_void,
    /// Reports the outcome. `status` is `VIEWER_STATUS_OK` or
    /// `VIEWER_STATUS_FAILED`. On success `uri` is an owned RTSP URI, which
    /// the callback must release with `viewer_string_free` (on any thread) and
    /// `message` is NULL. On failure `uri` is NULL and `message`, valid only
    /// during the call, says why.
    pub on_done: Option<
        unsafe extern "C" fn(
            user_data: *mut c_void,
            status: ViewerStatus,
            uri: *mut c_char,
            message: *const c_char,
        ),
    >,
    /// Called once, after `on_done` or after a cancelled request is freed, to
    /// release `user_data`. It runs on the thread that called
    /// `viewer_request_free`.
    pub destroy: Option<unsafe extern "C" fn(user_data: *mut c_void)>,
}

/// Asks `camera` over ONVIF for the RTSP URI of `profile_token`, and stores
/// the request handle in `*out`.
///
/// The call returns at once. The library connects to the camera with its
/// address, username and password (filled in as for `viewer_library_add`,
/// typically a `ViewerCamera` borrowed from a list, like `viewer_ptz_new`) and
/// delivers the URI, or the reason it could not, through `callbacks`. Only
/// the camera's `address`, `username`, `password` and `selected_profile` are
/// used; they are copied during the call, as is the `callbacks` table.
/// `profile_token` NULL means the camera's `selected_profile`, which then must
/// not be NULL.
///
/// The URI is the one the camera reports, with its host replaced by the
/// camera's address when they differ. The library does not add the username
/// and password to it: pass them to `viewer_stream_start` in its config. A
/// camera may still put credentials in the URI, so do not log it.
///
/// `user_data` must stay valid until the request is freed, when `destroy` (if
/// set) is called. On failure `*out` is set to NULL, `destroy` is not called
/// and the caller still owns `user_data`. Free the request with
/// `viewer_request_free` once done, also after `on_done` has run.
///
/// # Safety
///
/// `out` must be NULL or point to memory valid for writing one pointer.
/// `camera` must be NULL or a valid `ViewerCamera`, `profile_token` NULL or a
/// NUL-terminated string, and `callbacks` NULL or a valid
/// `ViewerStreamUriCallbacks`, all for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn viewer_stream_uri_resolve(
    camera: *const ViewerCamera,
    profile_token: *const c_char,
    callbacks: *const ViewerStreamUriCallbacks,
    out: *mut *mut ViewerRequest,
) -> ViewerStatus {
    guard(|| {
        if out.is_null() {
            return Err(fail(ViewerStatus::NullPointer, "out is NULL"));
        }
        // SAFETY: `out` is non-null and the caller guarantees it is writable.
        unsafe { out.write(std::ptr::null_mut()) };
        // SAFETY: the caller guarantees a non-null `camera` is valid.
        let camera = unsafe { camera.as_ref() }
            .ok_or_else(|| fail(ViewerStatus::NullPointer, "camera is NULL"))?;
        // SAFETY: as above.
        let source = unsafe { import(camera) }?;
        // SAFETY: the caller guarantees a valid string or NULL.
        let token = unsafe { optional(profile_token, "profile_token") }?
            .map(str::to_owned)
            .or_else(|| source.selected_profile.clone())
            .ok_or_else(|| {
                fail(
                    ViewerStatus::InvalidArgument,
                    "profile_token is NULL and the camera has no selected profile",
                )
            })?;
        // SAFETY: the caller guarantees a non-null `callbacks` is valid.
        let table = *unsafe { callbacks.as_ref() }
            .ok_or_else(|| fail(ViewerStatus::NullPointer, "callbacks is NULL"))?;
        let on_done = table
            .on_done
            .ok_or_else(|| fail(ViewerStatus::InvalidArgument, "callbacks needs on_done"))?;
        let host = Arc::new(Host {
            user_data: table.user_data,
            destroy: table.destroy,
            accepted: AtomicBool::new(false),
        });
        let for_done = Arc::clone(&host);
        let Source {
            address,
            username,
            password,
            ..
        } = source;
        let request = start(
            host,
            "camera-stream-uri",
            move || async move {
                let camera = onvif::connect(&address, &username, &password).await?;
                camera.stream_uri(&token).await
            },
            move |result| {
                let user_data = for_done.user_data;
                match result {
                    // A URI with an interior NUL cannot be a C string.
                    Ok(uri) => match CString::new(uri) {
                        // SAFETY: the host's callback, with its `user_data`;
                        // ownership of `uri` passes to it.
                        Ok(uri) => unsafe {
                            on_done(
                                user_data,
                                ViewerStatus::Ok,
                                uri.into_raw(),
                                std::ptr::null(),
                            )
                        },
                        Err(_) => {
                            let (status, message) = report_failure("the camera returned a bad URI");
                            // SAFETY: as above, with no string handed over.
                            unsafe {
                                on_done(user_data, status, std::ptr::null_mut(), message.as_ptr())
                            }
                        }
                    },
                    Err(error) => {
                        let (status, message) = report_failure(&error);
                        // SAFETY: as above.
                        unsafe {
                            on_done(user_data, status, std::ptr::null_mut(), message.as_ptr())
                        }
                    }
                }
            },
        )?;
        // SAFETY: `out` is non-null and writable, as above.
        unsafe { out.write(Box::into_raw(request)) };
        Ok::<(), Fail>(())
    })
}

// ---------------------------------------------------------------------------
// Probe
// ---------------------------------------------------------------------------

/// How the library reports the outcome of `viewer_camera_probe`.
///
/// The rules of `ViewerStreamUriCallbacks` apply, with `list` in place of
/// `uri`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ViewerProbeCallbacks {
    /// Passed back to the callbacks. It is used from the request's thread.
    pub user_data: *mut c_void,
    /// Reports the outcome. `status` is `VIEWER_STATUS_OK` or
    /// `VIEWER_STATUS_FAILED`. On success `list` is an owned list of exactly
    /// one camera, which the callback must release with
    /// `viewer_camera_list_free` (on any thread) and `message` is NULL. On
    /// failure `list` is NULL and `message`, valid only during the call, says
    /// why.
    pub on_done: Option<
        unsafe extern "C" fn(
            user_data: *mut c_void,
            status: ViewerStatus,
            list: *mut ViewerCameraList,
            message: *const c_char,
        ),
    >,
    /// Called once, after `on_done` or after a cancelled request is freed, to
    /// release `user_data`. It runs on the thread that called
    /// `viewer_request_free`.
    pub destroy: Option<unsafe extern "C" fn(user_data: *mut c_void)>,
}

/// Connects to the camera at `address` over ONVIF and reads its device
/// information and media profiles, so that an add-camera screen can fill in
/// the model, serial number and profiles before saving. The request handle is
/// stored in `*out`.
///
/// The call returns at once. The outcome arrives through `callbacks`: a
/// `ViewerCameraList` holding one camera, to pass to `viewer_library_add`
/// (after choosing a `name`, which starts as the manufacturer and model, and
/// a `selected_profile`, which starts as the first profile). Its `id` is 0,
/// `address`, `username` and `password` are the ones passed in, `model` and
/// `serial` come from the camera, and `profiles` carry the token, name,
/// resolution and codecs of every profile the camera reports.
///
/// `address` is a host name or HTTP(S) URL, as for `viewer_library_add`;
/// nothing is saved. `user_data` must stay valid until the request is freed,
/// when `destroy` (if set) is called. On failure `*out` is set to NULL,
/// `destroy` is not called and the caller still owns `user_data`.
///
/// # Safety
///
/// `out` must be NULL or point to memory valid for writing one pointer.
/// `address`, `username` and `password` must be NULL or NUL-terminated
/// strings, and `callbacks` NULL or a valid `ViewerProbeCallbacks`, all for
/// the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn viewer_camera_probe(
    address: *const c_char,
    username: *const c_char,
    password: *const c_char,
    callbacks: *const ViewerProbeCallbacks,
    out: *mut *mut ViewerRequest,
) -> ViewerStatus {
    guard(|| {
        if out.is_null() {
            return Err(fail(ViewerStatus::NullPointer, "out is NULL"));
        }
        // SAFETY: `out` is non-null and the caller guarantees it is writable.
        unsafe { out.write(std::ptr::null_mut()) };
        // SAFETY: the caller guarantees valid strings or NULL.
        let (address, username, password) = unsafe {
            (
                required(address, "address")?.to_owned(),
                required(username, "username")?.to_owned(),
                required(password, "password")?.to_owned(),
            )
        };
        // SAFETY: the caller guarantees a non-null `callbacks` is valid.
        let table = *unsafe { callbacks.as_ref() }
            .ok_or_else(|| fail(ViewerStatus::NullPointer, "callbacks is NULL"))?;
        let on_done = table
            .on_done
            .ok_or_else(|| fail(ViewerStatus::InvalidArgument, "callbacks needs on_done"))?;
        let host = Arc::new(Host {
            user_data: table.user_data,
            destroy: table.destroy,
            accepted: AtomicBool::new(false),
        });
        let for_done = Arc::clone(&host);
        let probed = (address.clone(), username.clone(), password.clone());
        let request = start(
            host,
            "camera-probe",
            move || async move {
                let (address, username, password) = probed;
                let camera = onvif::connect(&address, &username, &password).await?;
                let name = format!(
                    "{} {}",
                    camera.information.manufacturer, camera.information.model
                );
                Ok(Source {
                    id: 0,
                    name: name.trim().to_owned(),
                    address,
                    username,
                    password,
                    model: camera.information.model.clone(),
                    serial: camera.information.serial_number.clone(),
                    selected_profile: camera.profiles.first().map(|profile| profile.token.clone()),
                    profiles: camera.profiles.clone(),
                    needs_credentials: false,
                    invalid_address: false,
                })
            },
            move |result| {
                let user_data = for_done.user_data;
                match result {
                    Ok(source) => {
                        let list = Box::into_raw(Box::new(ViewerCameraList::single(&source)));
                        // SAFETY: the host's callback, with its `user_data`;
                        // ownership of `list` passes to it.
                        unsafe { on_done(user_data, ViewerStatus::Ok, list, std::ptr::null()) }
                    }
                    Err(error) => {
                        let (status, message) = report_failure(&error);
                        // SAFETY: as above, with no list handed over.
                        unsafe {
                            on_done(user_data, status, std::ptr::null_mut(), message.as_ptr())
                        }
                    }
                }
            },
        )?;
        // SAFETY: `out` is non-null and writable, as above.
        unsafe { out.write(Box::into_raw(request)) };
        Ok::<(), Fail>(())
    })
}
