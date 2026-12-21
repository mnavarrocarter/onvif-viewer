//! Calls the exported functions the way a C caller does: through raw
//! pointers and status codes, never through Rust types.

use std::ffi::{CStr, c_char};
use std::ptr;

use viewer_ffi::*;

fn text(ptr: *const c_char) -> String {
    assert!(!ptr.is_null());
    // SAFETY: the library returns NUL-terminated UTF-8 that outlives this call.
    unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_owned()
}

#[test]
fn reports_the_abi_and_library_versions() {
    assert_eq!(viewer_abi_version(), VIEWER_ABI_VERSION);
    assert_eq!(text(viewer_version()), env!("CARGO_PKG_VERSION"));
}

#[test]
fn a_handle_can_be_created_used_and_freed() {
    let mut core: *mut ViewerCore = ptr::null_mut();
    // SAFETY: `core` is a valid out-pointer.
    assert_eq!(unsafe { viewer_core_new(&mut core) }, ViewerStatus::Ok);
    assert!(!core.is_null());
    assert!(viewer_last_error().is_null());

    let (mut first, mut second) = (0_u64, 0_u64);
    // SAFETY: `core` is live and the out-pointers are valid.
    unsafe {
        assert_eq!(
            viewer_core_next_reconnect_delay_ms(core, &mut first),
            ViewerStatus::Ok
        );
        assert_eq!(
            viewer_core_next_reconnect_delay_ms(core, &mut second),
            ViewerStatus::Ok
        );
    }
    // Core owns the exact schedule; the boundary only has to deliver a
    // delay that grows with each failure.
    assert!(first > 0, "first delay was {first}");
    assert!(second > first, "delays were {first} then {second}");

    // SAFETY: `core` is live and freed once.
    unsafe { viewer_core_free(core) };
}

#[test]
fn null_arguments_are_reported_not_dereferenced() {
    // SAFETY: NULL is an accepted argument for all of these.
    unsafe {
        assert_eq!(viewer_core_new(ptr::null_mut()), ViewerStatus::NullPointer);
        assert_eq!(text(viewer_last_error()), "out is NULL");

        let mut millis = 7_u64;
        assert_eq!(
            viewer_core_next_reconnect_delay_ms(ptr::null_mut(), &mut millis),
            ViewerStatus::NullPointer
        );
        assert_eq!(text(viewer_last_error()), "core is NULL");
        assert_eq!(millis, 7, "a failed call must not write its result");

        let mut core = ptr::null_mut();
        assert_eq!(viewer_core_new(&mut core), ViewerStatus::Ok);
        assert_eq!(
            viewer_core_next_reconnect_delay_ms(core, ptr::null_mut()),
            ViewerStatus::NullPointer
        );
        assert_eq!(text(viewer_last_error()), "out_millis is NULL");
        viewer_core_free(core);

        // Freeing NULL is a no-op.
        viewer_core_free(ptr::null_mut());
    }
}

#[test]
fn a_success_clears_the_previous_error() {
    let mut core = ptr::null_mut();
    // SAFETY: NULL is accepted, and `core` is a valid out-pointer.
    unsafe {
        assert_eq!(viewer_core_new(ptr::null_mut()), ViewerStatus::NullPointer);
        assert!(!viewer_last_error().is_null());
        assert_eq!(viewer_core_new(&mut core), ViewerStatus::Ok);
        assert!(viewer_last_error().is_null());
        viewer_core_free(core);
    }
}

#[test]
fn errors_are_per_thread() {
    // SAFETY: NULL is accepted.
    unsafe { viewer_core_new(ptr::null_mut()) };
    assert!(!viewer_last_error().is_null());
    std::thread::spawn(|| assert!(viewer_last_error().is_null()))
        .join()
        .unwrap();
}
