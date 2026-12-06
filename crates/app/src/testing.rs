//! Helpers for tests that run the GTK main loop.

use adw::glib;

/// Runs `test` while owning the default main context, on which main-loop
/// tasks and timers run. Only one thread can own it, so tests that need it
/// take turns.
pub(crate) fn with_main_context<R>(test: impl FnOnce(&glib::MainContext) -> R) -> R {
    static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _turn = TURN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let context = glib::MainContext::default();
    let _owner = context.acquire().unwrap();
    test(&context)
}
