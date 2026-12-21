use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;
use adw::{glib, gtk};
use tokio::sync::{mpsc, oneshot, watch};

use viewer_core::ptz::{self, Arrow, Event, HeldArrows, Request, Target};
use viewer_core::storage::Source;

const UNAVAILABLE_AFTER_ERROR: &str = "Pan and tilt are unavailable after an error";

/// The arrow-key pan/tilt control of one camera view. Support is checked up
/// front by a short-lived thread. The worker thread, which moves the camera
/// and keeps a camera connection, is only started when the control is first
/// turned on, so a grid of cameras nobody steers does not keep one per tile.
pub(crate) struct PtzControl {
    button: gtk::ToggleButton,
    request: RefCell<Option<watch::Sender<Request>>>,
    /// A running support check: the task awaiting its answer, and its
    /// cancellation.
    support_check: RefCell<Option<(glib::JoinHandle<()>, watch::Sender<bool>)>>,
    /// What the worker controls once it starts.
    target: RefCell<Option<Target>>,
    generation: Cell<u64>,
    keys: Cell<HeldArrows>,
    /// Whether the arrow keys steer the camera: pan/tilt is supported and
    /// the link to the camera is up. The toggle also serves digital zoom, so
    /// it stays usable when this is off.
    arrows: Cell<bool>,
    stopped: Cell<bool>,
    on_error: Box<dyn Fn(String)>,
}

impl PtzControl {
    pub(crate) fn new(
        source: Source,
        token: Option<String>,
        on_error: impl Fn(String) + 'static,
    ) -> Rc<Self> {
        let button = gtk::ToggleButton::new();
        button.add_css_class("flat");
        button.add_css_class("circular");
        let icon = gtk::DrawingArea::new();
        icon.set_content_width(16);
        icon.set_content_height(16);
        let button_weak = button.downgrade();
        icon.set_draw_func(move |_, cr, width, height| {
            if button_weak
                .upgrade()
                .is_some_and(|button| button.is_active())
            {
                cr.set_source_rgb(0.2, 0.9, 0.35);
            } else {
                cr.set_source_rgb(1.0, 1.0, 1.0);
            }
            cr.set_line_width(1.7);
            cr.set_line_cap(gtk::cairo::LineCap::Round);
            cr.set_line_join(gtk::cairo::LineJoin::Round);
            let x = f64::from(width) / 2.0;
            let y = f64::from(height) / 2.0;
            cr.move_to(x - 6.0, y);
            cr.line_to(x + 6.0, y);
            cr.move_to(x, y - 6.0);
            cr.line_to(x, y + 6.0);
            for (dx, dy) in [(-1.0, 0.0), (1.0, 0.0), (0.0, -1.0), (0.0, 1.0)] {
                let (tip_x, tip_y) = (x + dx * 6.0, y + dy * 6.0);
                cr.move_to(tip_x - dx * 2.5 - dy * 2.5, tip_y - dy * 2.5 + dx * 2.5);
                cr.line_to(tip_x, tip_y);
                cr.line_to(tip_x - dx * 2.5 + dy * 2.5, tip_y - dy * 2.5 - dx * 2.5);
            }
            let _ = cr.stroke();
        });
        button.set_child(Some(&icon));
        let control = Rc::new(Self {
            button: button.clone(),
            request: RefCell::new(None),
            support_check: RefCell::new(None),
            target: RefCell::new(None),
            generation: Cell::new(0),
            keys: Cell::new(HeldArrows::default()),
            arrows: Cell::new(false),
            stopped: Cell::new(false),
            on_error: Box::new(on_error),
        });
        let weak = Rc::downgrade(&control);
        button.connect_toggled(move |button| {
            icon.queue_draw();
            let Some(control) = weak.upgrade() else {
                return;
            };
            if button.is_active() {
                control.start_worker();
            } else {
                control.clear_keys();
            }
        });
        control.configure(source, token);
        control
    }

    /// Starts the worker for the configured target, unless it runs already.
    fn start_worker(self: &Rc<Self>) {
        if self.stopped.get() || self.request.borrow().is_some() {
            return;
        }
        let request = Request {
            target: self.target.borrow().clone(),
            ..Request::default()
        };
        if request.target.is_none() {
            return;
        }
        let (request_tx, request_rx) = watch::channel(request);
        let (event_tx, mut events) = mpsc::unbounded_channel();
        let worker = ptz::spawn_worker(request_rx, move |event| {
            let _ = event_tx.send(event);
        });
        if worker.is_err() {
            self.disable_arrows();
            self.button
                .set_tooltip_text(Some("Could not start the pan/tilt worker"));
            (self.on_error)("Could not start the pan/tilt worker.".into());
            return;
        }
        *self.request.borrow_mut() = Some(request_tx);
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while let Some(event) = events.recv().await {
                // After shutdown, the worker's last events are not shown.
                let Some(control) = weak.upgrade().filter(|control| !control.stopped.get()) else {
                    return;
                };
                control.handle(event);
            }
            // The worker ends once the control shuts down.
            if let Some(control) = weak.upgrade()
                && !control.stopped.get()
            {
                control.disable_arrows();
                control
                    .button
                    .set_tooltip_text(Some(UNAVAILABLE_AFTER_ERROR));
                (control.on_error)("The pan/tilt worker ended unexpectedly.".into());
            }
        });
    }

    /// Abandons a running support check, whose answer no longer matters.
    fn cancel_support_check(&self) {
        let check = self.support_check.borrow_mut().take();
        if let Some((task, _cancel)) = check {
            task.abort();
        }
    }

    pub(crate) fn button(&self) -> gtk::ToggleButton {
        self.button.clone()
    }

    pub(crate) fn configure(self: &Rc<Self>, source: Source, token: Option<String>) {
        self.deactivate();
        self.arrows.set(false);
        let generation = self.generation.get().wrapping_add(1);
        self.generation.set(generation);
        let target = token.map(|token| Target {
            source,
            token,
            generation,
        });
        *self.target.borrow_mut() = target.clone();
        // A check for the previous target no longer matters.
        self.cancel_support_check();
        if self.stopped.get() {
            return;
        }
        if let Some(sender) = &*self.request.borrow() {
            let has_target = target.is_some();
            self.button.set_sensitive(has_target);
            self.button.set_tooltip_text(Some(if has_target {
                "Checking pan/tilt support…"
            } else {
                "Pan and tilt are not available for this camera"
            }));
            sender.send_modify(|request| {
                request.direction = (0.0, 0.0);
                request.target = target;
            });
        } else if let Some(target) = target {
            self.button.set_sensitive(true);
            let (report, answer) = oneshot::channel();
            let check = ptz::spawn_support_check(target, move |event| {
                let _ = report.send(event);
            });
            match check {
                Ok(cancel) => {
                    self.button
                        .set_tooltip_text(Some("Checking pan/tilt support…"));
                    let weak = Rc::downgrade(self);
                    let task = glib::spawn_future_local(async move {
                        let answer = answer.await;
                        let Some(control) = weak.upgrade() else {
                            return;
                        };
                        control.support_check.borrow_mut().take();
                        // Without an answer, the check's thread ended early.
                        if let Ok(event) = answer {
                            control.handle(event);
                        }
                    });
                    *self.support_check.borrow_mut() = Some((task, cancel));
                }
                Err(_) => {
                    self.button
                        .set_tooltip_text(Some("Could not check pan/tilt support"));
                }
            }
        } else {
            self.button.set_sensitive(false);
            self.button
                .set_tooltip_text(Some("Pan and tilt are not available for this camera"));
        }
    }

    /// Stops steering the camera, for a problem with pan/tilt. The toggle
    /// stays as the user left it, because digital zoom does not need the
    /// camera.
    fn disable_arrows(&self) {
        self.arrows.set(false);
        self.clear_keys();
    }

    fn clear_keys(&self) {
        self.keys.set(HeldArrows::default());
        if let Some(sender) = &*self.request.borrow() {
            sender.send_modify(|request| request.direction = (0.0, 0.0));
        }
    }

    pub(crate) fn deactivate(&self) {
        self.button.set_active(false);
        self.clear_keys();
    }

    pub(crate) fn shutdown(&self) {
        if !self.stopped.replace(true) {
            self.cancel_support_check();
            self.deactivate();
            self.button.set_sensitive(false);
            if let Some(sender) = &*self.request.borrow() {
                sender.send_modify(|request| request.shutdown = true);
            }
        }
    }

    pub(crate) fn handle_key(&self, key: gtk::gdk::Key, pressed: bool) -> bool {
        let arrow = match key {
            gtk::gdk::Key::Left => Arrow::Left,
            gtk::gdk::Key::Right => Arrow::Right,
            gtk::gdk::Key::Up => Arrow::Up,
            gtk::gdk::Key::Down => Arrow::Down,
            _ => return false,
        };
        if !self.button.is_active() || !self.arrows.get() {
            return false;
        }
        let mut keys = self.keys.get();
        if let Some(direction) = keys.set(arrow, pressed) {
            self.keys.set(keys);
            if let Some(sender) = &*self.request.borrow() {
                sender.send_modify(|request| request.direction = direction);
            }
        }
        true
    }

    fn handle(&self, event: Event) {
        match event {
            Event::Supported(generation, supported) => {
                if generation == self.generation.get() {
                    if supported {
                        self.arrows.set(true);
                    } else {
                        self.disable_arrows();
                    }
                    self.button.set_sensitive(true);
                    self.button.set_tooltip_text(Some(if supported {
                        "Enable arrow-key pan and tilt"
                    } else {
                        "Digital zoom (pan and tilt are not supported for this profile)"
                    }));
                }
            }
            Event::Reconnecting(generation, error) => {
                if generation == self.generation.get() {
                    self.disable_arrows();
                    self.button.set_tooltip_text(Some(
                        "Lost the connection to the camera; reconnecting pan and tilt…",
                    ));
                    if let Some(error) = error {
                        (self.on_error)(error);
                    }
                }
            }
            Event::Busy(generation) => {
                if generation == self.generation.get() {
                    (self.on_error)(
                        "Another viewer controls this camera. Pan and tilt start once it stops."
                            .into(),
                    );
                }
            }
            Event::Error(generation, error) => {
                if generation == self.generation.get() || generation == 0 {
                    self.disable_arrows();
                    self.button.set_tooltip_text(Some(UNAVAILABLE_AFTER_ERROR));
                }
                (self.on_error)(error);
            }
        }
    }
}

impl Drop for PtzControl {
    fn drop(&mut self) {
        self.shutdown();
    }
}
