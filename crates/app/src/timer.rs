use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use adw::glib;

/// A repeating main-loop timer of which at most one runs at a time.
#[derive(Default)]
pub(crate) struct SingleTimer(Rc<RefCell<Option<glib::SourceId>>>);

impl SingleTimer {
    /// Calls `tick` every `interval` until it returns `Break`. Does nothing
    /// while the timer is already running, so repeated starts never stack
    /// up several timers.
    pub(crate) fn start(
        &self,
        interval: Duration,
        mut tick: impl FnMut() -> glib::ControlFlow + 'static,
    ) {
        if self.is_running() {
            return;
        }
        let slot = Rc::downgrade(&self.0);
        let source = glib::timeout_add_local(interval, move || {
            let flow = tick();
            if flow.is_break()
                && let Some(slot) = slot.upgrade()
            {
                // The source ends by returning Break; it must not be removed.
                slot.borrow_mut().take();
            }
            flow
        });
        *self.0.borrow_mut() = Some(source);
    }

    pub(crate) fn is_running(&self) -> bool {
        self.0.borrow().is_some()
    }
}

impl Drop for SingleTimer {
    fn drop(&mut self) {
        if let Some(source) = self.0.borrow_mut().take() {
            source.remove();
        }
    }
}

/// Runs `test` while owning the default main context, which main-loop timers
/// use. Only one thread can own it, so tests that need it take turns.
#[cfg(test)]
pub(crate) fn with_main_context<R>(test: impl FnOnce(&glib::MainContext) -> R) -> R {
    static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _turn = TURN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let context = glib::MainContext::default();
    let _owner = context.acquire().unwrap();
    test(&context)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    // Both checks share one test, as they share the main context.
    #[test]
    fn runs_one_timer_at_a_time_and_stops_when_dropped() {
        with_main_context(runs_one_timer_at_a_time);
    }

    fn runs_one_timer_at_a_time(context: &glib::MainContext) {
        let counter = |count: &Rc<Cell<u32>>| {
            let count = Rc::clone(count);
            move || {
                count.set(count.get() + 1);
                if count.get() < 3 {
                    glib::ControlFlow::Continue
                } else {
                    glib::ControlFlow::Break
                }
            }
        };

        let timer = SingleTimer::default();
        let first = Rc::new(Cell::new(0));
        let second = Rc::new(Cell::new(0));
        timer.start(Duration::from_millis(1), counter(&first));
        timer.start(Duration::from_millis(1), counter(&second));
        while timer.is_running() {
            context.iteration(true);
        }
        assert_eq!((first.get(), second.get()), (3, 0));

        // Once it has stopped, it can be started again.
        timer.start(Duration::from_millis(1), counter(&second));
        while timer.is_running() {
            context.iteration(true);
        }
        assert_eq!(second.get(), 3);

        let dropped = Rc::new(Cell::new(0));
        timer.start(Duration::from_millis(1), counter(&dropped));
        drop(timer);
        std::thread::sleep(Duration::from_millis(5));
        while context.iteration(false) {}
        assert_eq!(dropped.get(), 0);
    }
}
