//! The GTK side of the camera library's store, which lives in `viewer-core`:
//! it lends the store the main loop to answer on.

use std::rc::Rc;

use adw::glib;
use viewer_core::library_store::Spawner;
pub(crate) use viewer_core::library_store::{
    Answer, LibraryStore, Reply, StoreRequest, StoreResult, failed_operation, start_store_worker,
};

/// Runs the store's answers on the GTK main loop.
pub(crate) fn spawner() -> Spawner {
    Rc::new(|future| {
        glib::spawn_future_local(future);
    })
}

/// Calls `callback` on the main loop once the worker answers.
pub(crate) fn await_store<T: 'static>(
    answer: Answer<T>,
    callback: impl FnOnce(StoreResult<T>) + 'static,
) {
    viewer_core::library_store::await_store(&spawner(), answer, callback);
}
