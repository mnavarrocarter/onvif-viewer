//! Pan and tilt control of one camera profile.
//!
//! A [`ViewerPtz`] wraps the worker of `viewer_core::ptz`, the same one the
//! GTK app runs. Creating the handle starts the worker, which connects to the
//! camera and checks whether the profile supports pan and tilt. Movement
//! requests only change what the worker should be doing, so they return at
//! once; what the camera answers comes back through a [`ViewerPtzCallbacks`]
//! table.
//!
//! # Threads
//!
//! The handle owns one thread (`camera-ptz`) with its own single-threaded
//! tokio runtime, so the host needs no runtime and the library starts nothing
//! else. `on_event` runs on that thread, never on the caller's, so a host that
//! updates a user interface must hand the event over to its own UI thread, and
//! without waiting for it. Events can arrive from the moment `viewer_ptz_new`
//! starts, even before it returns, and until `viewer_ptz_free` returns, never
//! after. `on_event` must not call any function on the handle, and must not
//! wait for the thread that frees it (`viewer_ptz_free` waits for the worker).
//!
//! # Several viewers
//!
//! Movement is arbitrated per camera ID by `viewer_core::ptz_lease`, which is
//! shared by every viewer in the process, such as the LAN web viewer. While
//! another viewer moves the camera, a held movement waits, `Busy` is reported
//! once, and the movement starts when the other viewer stops or its movement
//! times out. The camera ID the host passes is therefore what decides who
//! competes: use the library's ID for the camera, always.

use std::ffi::{c_char, c_void};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::thread::JoinHandle;

use tokio::sync::watch;
use viewer_core::ptz::{Arrow, Event, HeldArrows, Request, Target, spawn_worker};

use crate::library::{Fail, ViewerCamera, fail, import, optional};
use crate::{ViewerStatus, guard};

/// The profile supports pan and tilt. Sent once the camera answers, and again
/// after every reconnect. Movement requests work from now on.
pub const VIEWER_PTZ_EVENT_PAN_TILT_SUPPORTED: i32 = 0;
/// The profile does not support pan and tilt. Movement requests have no
/// effect.
pub const VIEWER_PTZ_EVENT_PAN_TILT_UNSUPPORTED: i32 = 1;
/// Pan and tilt failed for good, for example because the camera refused the
/// credentials or the movement. They stay off for this handle. `message`
/// says why.
pub const VIEWER_PTZ_EVENT_ERROR: i32 = 2;
/// The camera stopped answering and the library reconnects by itself, with
/// a growing delay. `message` carries the reason with the first event of a
/// series and is NULL after that.
pub const VIEWER_PTZ_EVENT_RECONNECTING: i32 = 3;
/// Another viewer is moving the camera. The held movement starts once it
/// stops. Reported once per movement.
pub const VIEWER_PTZ_EVENT_BUSY: i32 = 4;

/// What `viewer_ptz_support` returns before the camera has answered.
pub const VIEWER_PTZ_SUPPORT_UNKNOWN: i32 = 0;
/// What `viewer_ptz_support` returns when the profile supports pan and tilt.
pub const VIEWER_PTZ_SUPPORT_YES: i32 = 1;
/// What `viewer_ptz_support` returns when it does not.
pub const VIEWER_PTZ_SUPPORT_NO: i32 = 2;

/// Arrow keys for `viewer_ptz_set_arrow`.
pub const VIEWER_PTZ_ARROW_LEFT: i32 = 0;
pub const VIEWER_PTZ_ARROW_RIGHT: i32 = 1;
pub const VIEWER_PTZ_ARROW_UP: i32 = 2;
pub const VIEWER_PTZ_ARROW_DOWN: i32 = 3;

type OnEvent = unsafe extern "C" fn(*mut c_void, i32, *const c_char);

/// How the library reports what a camera answered.
///
/// `on_event` is required; `destroy` may be NULL. `on_event` runs on a thread
/// the library owns, never on the caller's. Events can arrive before
/// `viewer_ptz_new` returns and until `viewer_ptz_free` returns, so `user_data`
/// must be usable from the start. `on_event` must not call any function on the
/// handle, and must not wait for the thread that calls `viewer_ptz_free`, which
/// waits for the thread `on_event` runs on.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ViewerPtzCallbacks {
    /// Passed back to every callback. It is used from the worker thread, so
    /// what it points to must tolerate that.
    pub user_data: *mut c_void,
    /// Reports an event, one of the `VIEWER_PTZ_EVENT_*` values (an unknown
    /// value is a kind added later; ignore it). `message` is a NUL-terminated
    /// UTF-8 string, or NULL, valid only during the call.
    pub on_event:
        Option<unsafe extern "C" fn(user_data: *mut c_void, kind: i32, message: *const c_char)>,
    /// Called once, after the last event, when the handle is freed, to
    /// release `user_data`. It runs on the thread that called
    /// `viewer_ptz_free`.
    pub destroy: Option<unsafe extern "C" fn(user_data: *mut c_void)>,
}

/// What the worker thread and the handle share.
struct Shared {
    table: ViewerPtzCallbacks,
    on_event: OnEvent,
    /// Set once the handle exists. Until then the caller still owns
    /// `user_data`, so a failed creation does not call `destroy`.
    accepted: AtomicBool,
    support: AtomicI32,
}

// SAFETY: `user_data` is the host's pointer, only used to call the host's
// callbacks, which the host documents as usable from the worker thread.
unsafe impl Send for Shared {}
// SAFETY: the other fields are atomics and function pointers.
unsafe impl Sync for Shared {}

impl Drop for Shared {
    fn drop(&mut self) {
        if let (true, Some(destroy)) = (self.accepted.load(Ordering::Acquire), self.table.destroy) {
            // SAFETY: the host supplied `destroy` for this `user_data`, and
            // this runs once, after the worker dropped its reference.
            unsafe { destroy(self.table.user_data) };
        }
    }
}

impl Shared {
    fn deliver(&self, event: Event) {
        let (kind, message) = match event {
            Event::Supported(_, true) => {
                self.support
                    .store(VIEWER_PTZ_SUPPORT_YES, Ordering::Release);
                (VIEWER_PTZ_EVENT_PAN_TILT_SUPPORTED, None)
            }
            Event::Supported(_, false) => {
                self.support.store(VIEWER_PTZ_SUPPORT_NO, Ordering::Release);
                (VIEWER_PTZ_EVENT_PAN_TILT_UNSUPPORTED, None)
            }
            Event::Error(_, message) => (VIEWER_PTZ_EVENT_ERROR, Some(message)),
            Event::Reconnecting(_, message) => (VIEWER_PTZ_EVENT_RECONNECTING, message),
            Event::Busy(_) => (VIEWER_PTZ_EVENT_BUSY, None),
        };
        let message = message.map(|text| crate::library::c_string(&text));
        let pointer = message
            .as_ref()
            .map_or(std::ptr::null(), |text| text.as_ptr());
        // SAFETY: the host supplied `on_event` with this `user_data`; `pointer`
        // is NULL or a C string that lives until after the call.
        unsafe { (self.on_event)(self.table.user_data, kind, pointer) };
    }
}

/// An opaque handle to the pan and tilt control of one camera profile.
///
/// Create it with `viewer_ptz_new` and release it with `viewer_ptz_free`. Its
/// functions are not thread safe: use them from one thread at a time.
pub struct ViewerPtz {
    requests: watch::Sender<Request>,
    worker: Option<JoinHandle<()>>,
    arrows: HeldArrows,
    shared: Arc<Shared>,
}

impl ViewerPtz {
    fn steer(&self, direction: (f32, f32)) {
        self.requests
            .send_modify(|request| request.direction = direction);
    }
}

impl Drop for ViewerPtz {
    fn drop(&mut self) {
        // The worker stops a moving camera, waiting up to three seconds for
        // the answer, and then ends.
        self.requests.send_modify(|request| request.shutdown = true);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Starts controlling pan and tilt of `profile_token` on `camera`, and stores
/// the handle in `*out`.
///
/// The worker connects to the camera with the camera's address, username and
/// password straight away, and reports whether the profile supports pan and
/// tilt through `callbacks`. `camera` is typically one read from
/// `viewer_camera_list_get`, and is filled in as for `viewer_library_add`
/// (every string non-NULL, `""` when empty). Only its `id`, `address`,
/// `username` and `password` are used; they are copied during the call, as is
/// the `callbacks` table. `profile_token` NULL means the camera's
/// `selected_profile`, which then must not be NULL. To control another camera
/// or profile, free the handle and create a new one.
///
/// `user_data` must stay valid until the handle is freed, when `destroy` (if
/// set) is called. On failure `*out` is set to NULL, `destroy` is not called
/// and the caller still owns `user_data`.
///
/// # Safety
///
/// `out` must be NULL or point to memory valid for writing one pointer.
/// `camera` must be NULL or a valid `ViewerCamera`, `profile_token` NULL or a
/// NUL-terminated string, and `callbacks` NULL or a valid
/// `ViewerPtzCallbacks`, all for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn viewer_ptz_new(
    camera: *const ViewerCamera,
    profile_token: *const c_char,
    callbacks: *const ViewerPtzCallbacks,
    out: *mut *mut ViewerPtz,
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
        let on_event = table
            .on_event
            .ok_or_else(|| fail(ViewerStatus::InvalidArgument, "callbacks needs on_event"))?;
        let shared = Arc::new(Shared {
            table,
            on_event,
            accepted: AtomicBool::new(false),
            support: AtomicI32::new(VIEWER_PTZ_SUPPORT_UNKNOWN),
        });
        let (requests, receiver) = watch::channel(Request {
            target: Some(Target {
                source,
                token,
                // One target per handle, so one generation.
                generation: 1,
            }),
            ..Request::default()
        });
        let for_worker = Arc::clone(&shared);
        let worker = spawn_worker(receiver, move |event| for_worker.deliver(event))
            .map_err(|error| fail(ViewerStatus::Failed, error.to_string()))?;
        shared.accepted.store(true, Ordering::Release);
        let ptz = Box::new(ViewerPtz {
            requests,
            worker: Some(worker),
            arrows: HeldArrows::default(),
            shared,
        });
        // SAFETY: as above.
        unsafe { out.write(Box::into_raw(ptz)) };
        Ok::<(), Fail>(())
    })
}

/// Asks a moving camera to stop, ends the worker thread and calls `destroy`.
/// NULL is accepted and ignored.
///
/// It waits for the worker, which waits up to three seconds for a moving
/// camera to acknowledge the stop; call `viewer_ptz_stop` earlier, or free the
/// handle off the UI thread, if that matters. Events can still arrive while it
/// runs, but none once it returns. If the camera does not acknowledge the
/// stop, it stops by itself when its movement times out, and other viewers
/// wait for that. It must not be called from a callback.
///
/// # Safety
///
/// `ptz` must be NULL or a handle from `viewer_ptz_new` that has not been
/// freed, and it must not be used afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn viewer_ptz_free(ptz: *mut ViewerPtz) {
    if ptz.is_null() {
        return;
    }
    // A panic while dropping must not unwind into the caller.
    // SAFETY: the caller guarantees `ptz` is live and freed once.
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        drop(unsafe { Box::from_raw(ptz) })
    }));
}

/// Stores in `*out_support` whether the profile supports pan and tilt, as one
/// of `VIEWER_PTZ_SUPPORT_UNKNOWN` (the camera has not answered yet),
/// `VIEWER_PTZ_SUPPORT_YES` and `VIEWER_PTZ_SUPPORT_NO`. It is the state the
/// last `PAN_TILT_SUPPORTED` or `PAN_TILT_UNSUPPORTED` event reported.
///
/// Zoom is not part of the control: the viewer core drives pan and tilt only.
///
/// # Safety
///
/// `ptz` must be NULL or a live handle, and `out_support` NULL or point to
/// memory valid for writing an `int32_t`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn viewer_ptz_support(
    ptz: *mut ViewerPtz,
    out_support: *mut i32,
) -> ViewerStatus {
    guard(|| {
        // SAFETY: the caller guarantees a non-null `ptz` is a live handle.
        let ptz = unsafe { ptz.as_ref() }
            .ok_or_else(|| fail(ViewerStatus::NullPointer, "ptz is NULL"))?;
        if out_support.is_null() {
            return Err(fail(ViewerStatus::NullPointer, "out_support is NULL"));
        }
        // SAFETY: `out_support` is non-null and the caller guarantees it is writable.
        unsafe { out_support.write(ptz.shared.support.load(Ordering::Acquire)) };
        Ok::<(), Fail>(())
    })
}

/// Starts moving the camera continuously. `pan` (negative is left) and `tilt`
/// (negative is down) are speeds from -1.0 to 1.0; `0, 0` stops. The camera
/// keeps moving until `viewer_ptz_stop`, a new direction or `viewer_ptz_free`:
/// the library renews the movement before the camera's own timeout ends it.
///
/// The call returns at once. A profile without pan and tilt, a camera that
/// refuses, or another viewer holding the camera is reported through the
/// callbacks, not here. Directions set here and by `viewer_ptz_set_arrow` replace each
/// other; the latest wins.
///
/// # Safety
///
/// `ptz` must be NULL or a live handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn viewer_ptz_move(ptz: *mut ViewerPtz, pan: f32, tilt: f32) -> ViewerStatus {
    guard(|| {
        // SAFETY: the caller guarantees a non-null `ptz` is a live handle.
        let ptz = unsafe { ptz.as_mut() }
            .ok_or_else(|| fail(ViewerStatus::NullPointer, "ptz is NULL"))?;
        if ![pan, tilt].iter().all(|speed| (-1.0..=1.0).contains(speed)) {
            return Err(fail(
                ViewerStatus::InvalidArgument,
                "pan and tilt must be between -1 and 1",
            ));
        }
        ptz.arrows = HeldArrows::default();
        ptz.steer((pan, tilt));
        Ok::<(), Fail>(())
    })
}

/// Stops the camera, and forgets any held arrows. The call returns at once.
/// Other viewers may move the camera once it acknowledges the stop; if it does
/// not, it stops by itself when its movement times out, and they wait for that.
///
/// # Safety
///
/// `ptz` must be NULL or a live handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn viewer_ptz_stop(ptz: *mut ViewerPtz) -> ViewerStatus {
    // SAFETY: forwarded.
    unsafe { viewer_ptz_move(ptz, 0.0, 0.0) }
}

/// Records that an arrow key went down (`pressed` non-zero) or up, and steers
/// the camera at half speed the way the GTK app does: opposite arrows cancel
/// and diagonals combine. `arrow` is one of `VIEWER_PTZ_ARROW_*`. Repeating a
/// state, such as key auto-repeat, does nothing.
///
/// # Safety
///
/// `ptz` must be NULL or a live handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn viewer_ptz_set_arrow(
    ptz: *mut ViewerPtz,
    arrow: i32,
    pressed: u8,
) -> ViewerStatus {
    guard(|| {
        // SAFETY: the caller guarantees a non-null `ptz` is a live handle.
        let ptz = unsafe { ptz.as_mut() }
            .ok_or_else(|| fail(ViewerStatus::NullPointer, "ptz is NULL"))?;
        let arrow = match arrow {
            VIEWER_PTZ_ARROW_LEFT => Arrow::Left,
            VIEWER_PTZ_ARROW_RIGHT => Arrow::Right,
            VIEWER_PTZ_ARROW_UP => Arrow::Up,
            VIEWER_PTZ_ARROW_DOWN => Arrow::Down,
            _ => return Err(fail(ViewerStatus::InvalidArgument, "unknown arrow")),
        };
        if let Some(direction) = ptz.arrows.set(arrow, pressed != 0) {
            ptz.steer(direction);
        }
        Ok::<(), Fail>(())
    })
}
