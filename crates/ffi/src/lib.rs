//! C ABI over the shared viewer core, for the native macOS and Windows apps.
//!
//! The GTK app links `viewer-core` directly and does not use this crate. The
//! public surface is the set of `extern "C"` items below; `include/viewer.h`
//! is generated from them with cbindgen and checked in.
//!
//! # Conventions
//!
//! * **Versioning.** [`viewer_abi_version`] returns [`VIEWER_ABI_VERSION`].
//!   It increases on every change that breaks existing callers, such as
//!   removing or reshaping a function or struct. Adding functions does not
//!   change it. Callers compare it with the version of the header they
//!   compiled against before calling anything else.
//! * **Status codes.** Fallible functions return a [`ViewerStatus`]. Results
//!   come back through out-parameters, which are written only on success,
//!   except that a handle out-parameter is set to NULL on failure.
//! * **Errors.** Every fallible function sets or clears the calling thread's
//!   error. After one returns anything but `VIEWER_STATUS_OK`,
//!   [`viewer_last_error`] describes it; after `VIEWER_STATUS_OK` it is NULL.
//!   Other functions (`viewer_version`, `viewer_core_free`, ...) leave it
//!   alone.
//! * **Panics.** No panic unwinds across the boundary. Every function that
//!   runs non-trivial code does so under `catch_unwind` and reports a panic as
//!   `VIEWER_STATUS_PANIC`. This relies on the default `panic = "unwind"`: a
//!   build with `panic = "abort"` aborts the process on a panic instead.
//! * **Strings.** Text is NUL-terminated UTF-8. A `const char *` returned by
//!   this library is *borrowed*: the caller must not free or modify it, and
//!   its lifetime is stated on the function that returns it. Strings the
//!   caller passes in are only read during the call; the library copies what
//!   it keeps. A function that hands out an owned string or buffer will name
//!   its matching `viewer_*_free` function in its documentation, and memory
//!   from this library must only be released by that function, never with the
//!   caller's `free`.
//! * **Camera library.** The `library` module holds the camera library and the
//!   credential hand-off to the host's secret store.
//! * **PTZ.** The `ptz` module controls a camera's pan and tilt and reports
//!   asynchronous results through a callback table.
//! * **Camera queries.** The `resolve` module asks a camera over ONVIF for its
//!   RTSP stream URI or for its device information and profiles. Each runs
//!   in the background and reports through a callback.
//! * **Handles.** Opaque pointers are created by a `viewer_*_new` function
//!   and released exactly once by the matching `viewer_*_free`, which accepts
//!   NULL. A handle is not thread safe: use it from one thread at a time.

use std::cell::RefCell;
use std::ffi::{CStr, CString, c_char};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::Instant;

use viewer_core::reconnect::Backoff;

mod library;
pub use library::*;
mod frames;
pub use frames::*;
mod ptz;
pub use ptz::*;
mod recorder;
pub use recorder::*;
mod resolve;
pub use resolve::*;

/// The version of this C ABI. See crates/ffi/README.md for when it changes.
pub const VIEWER_ABI_VERSION: u32 = 1;

/// The library version, NUL-terminated, from the workspace version.
const VERSION: &CStr = {
    match CStr::from_bytes_with_nul(concat!(env!("CARGO_PKG_VERSION"), "\0").as_bytes()) {
        Ok(version) => version,
        Err(_) => panic!("package version contains a NUL byte"),
    }
};

/// The outcome of a call that can fail.
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewerStatus {
    /// The call succeeded.
    Ok = 0,
    /// A required pointer argument was NULL.
    NullPointer = 1,
    /// An argument had a value the function does not accept.
    InvalidArgument = 2,
    /// Rust code panicked. The panic was contained; the handle involved
    /// should be freed and not used again.
    Panic = 3,
    /// The camera library or the host's secret store failed; the message from
    /// `viewer_last_error` says why.
    Storage = 4,
    /// The call was valid but the library could not carry it out, such as
    /// when the operating system refused to start a thread.
    Failed = 5,
}

thread_local! {
    /// The message for the last failure on this thread, kept NUL-terminated
    /// so `viewer_last_error` can lend it out.
    static LAST_ERROR: RefCell<Option<CString>> = const { RefCell::new(None) };
}

fn set_last_error(message: &str) {
    // A message with an interior NUL cannot be a C string; keep what precedes.
    let text = message.split('\0').next().unwrap_or_default();
    let message = CString::new(text).unwrap_or_default();
    // `try_with` fails only while the thread is shutting down; the message is
    // then dropped rather than panicking.
    let _ = LAST_ERROR.try_with(|slot| *slot.borrow_mut() = Some(message));
}

fn clear_last_error() {
    let _ = LAST_ERROR.try_with(|slot| *slot.borrow_mut() = None);
}

/// A failure to report to the caller. The message is a literal unless the
/// failure comes from a lower layer, which supplies its own text.
struct Failure<M = &'static str>(ViewerStatus, M);

/// Runs `body` so that no panic escapes, and turns its result into a status
/// with the last-error message set to match.
fn guard<M: AsRef<str>>(body: impl FnOnce() -> Result<(), Failure<M>>) -> ViewerStatus {
    match catch_unwind(AssertUnwindSafe(body)) {
        Ok(Ok(())) => {
            clear_last_error();
            ViewerStatus::Ok
        }
        Ok(Err(Failure(status, message))) => {
            set_last_error(message.as_ref());
            status
        }
        Err(payload) => {
            let detail = payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("non-string panic payload");
            set_last_error(&format!("panic in viewer-ffi: {detail}"));
            ViewerStatus::Panic
        }
    }
}

/// An opaque handle to the viewer core.
///
/// Create it with `viewer_core_new` and release it with
/// `viewer_core_free`. It is not thread safe.
pub struct ViewerCore {
    backoff: Backoff,
}

/// Returns the ABI version this library was built with.
///
/// Compare it with `VIEWER_ABI_VERSION` from the header before using any
/// other function.
#[unsafe(no_mangle)]
pub extern "C" fn viewer_abi_version() -> u32 {
    VIEWER_ABI_VERSION
}

/// Returns the library version as a NUL-terminated string such as `"0.2.0"`.
///
/// The string is borrowed and valid for the life of the process; do not free
/// it.
#[unsafe(no_mangle)]
pub extern "C" fn viewer_version() -> *const c_char {
    VERSION.as_ptr()
}

/// Returns a description of the last failure on the calling thread, or NULL
/// if the last fallible call on this thread succeeded or none has been made.
///
/// The string is borrowed: do not free it. It stays valid until the next call
/// into this library on the same thread. Copy it if it must live longer.
#[unsafe(no_mangle)]
pub extern "C" fn viewer_last_error() -> *const c_char {
    LAST_ERROR
        .try_with(|slot| match slot.borrow().as_ref() {
            Some(message) => message.as_ptr(),
            None => std::ptr::null(),
        })
        .unwrap_or(std::ptr::null())
}

/// Creates a core handle and stores it in `*out`.
///
/// On success `*out` owns the handle and must be released with
/// `viewer_core_free`. On failure `*out` is set to NULL (when `out` itself is
/// not NULL), so it is always safe to pass to `viewer_core_free`.
///
/// # Safety
///
/// `out` must be NULL or point to memory valid for writing one pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn viewer_core_new(out: *mut *mut ViewerCore) -> ViewerStatus {
    guard(|| {
        if out.is_null() {
            return Err(Failure(ViewerStatus::NullPointer, "out is NULL"));
        }
        // SAFETY: `out` is non-null and the caller guarantees it is writable.
        unsafe { out.write(std::ptr::null_mut()) };
        let core = Box::new(ViewerCore {
            backoff: Backoff::default(),
        });
        // SAFETY: as above.
        unsafe { out.write(Box::into_raw(core)) };
        Ok(())
    })
}

/// Releases a handle from `viewer_core_new`. NULL is accepted and ignored.
///
/// # Safety
///
/// `core` must be NULL or a handle from `viewer_core_new` that has not been
/// freed, and it must not be used afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn viewer_core_free(core: *mut ViewerCore) {
    if core.is_null() {
        return;
    }
    // A panic while dropping must not unwind into the caller.
    // SAFETY: the caller guarantees `core` came from `viewer_core_new` and is
    // freed only once.
    let _ = catch_unwind(AssertUnwindSafe(|| drop(unsafe { Box::from_raw(core) })));
}

/// Stores in `*out_millis` how long to wait before reconnecting a camera
/// stream that just failed, and counts the failure so the next delay grows.
///
/// # Safety
///
/// `core` must be NULL or a live handle from `viewer_core_new`, and
/// `out_millis` must be NULL or point to memory valid for writing a `uint64_t`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn viewer_core_next_reconnect_delay_ms(
    core: *mut ViewerCore,
    out_millis: *mut u64,
) -> ViewerStatus {
    guard(|| {
        // SAFETY: the caller guarantees a non-null `core` is a live handle.
        let core =
            unsafe { core.as_mut() }.ok_or(Failure(ViewerStatus::NullPointer, "core is NULL"))?;
        if out_millis.is_null() {
            return Err(Failure(ViewerStatus::NullPointer, "out_millis is NULL"));
        }
        let delay = core.backoff.next_delay(Instant::now());
        let millis = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX);
        // SAFETY: `out_millis` is non-null and the caller guarantees it is writable.
        unsafe { out_millis.write(millis) };
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn last_error() -> Option<String> {
        let ptr = viewer_last_error();
        // SAFETY: a non-null pointer is a NUL-terminated string kept alive by
        // the thread-local until the next call.
        (!ptr.is_null()).then(|| unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_owned())
    }

    #[test]
    fn panics_become_a_status_and_an_error_message() {
        let status = guard::<&str>(|| panic!("boom"));
        assert_eq!(status, ViewerStatus::Panic);
        assert_eq!(last_error().as_deref(), Some("panic in viewer-ffi: boom"));
    }

    #[test]
    fn formatted_panics_keep_their_message() {
        let status = guard::<&str>(|| panic!("{}", String::from("formatted")));
        assert_eq!(status, ViewerStatus::Panic);
        assert_eq!(
            last_error().as_deref(),
            Some("panic in viewer-ffi: formatted")
        );
    }

    #[test]
    fn interior_nul_keeps_the_text_before_it() {
        set_last_error("before\0after");
        assert_eq!(last_error().as_deref(), Some("before"));
    }
}
