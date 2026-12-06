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

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    // Main-loop timers run on the default main context, which only one
    // thread can own; both checks share one test for that reason.
    #[test]
    fn runs_one_timer_at_a_time_and_stops_when_dropped() {
        let context = glib::MainContext::default();
        let _owner = context.acquire().unwrap();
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
