//! Digital zoom of a video picture, shown by the GTK frontends while the PTZ
//! toggle is on. The picture is only cropped and scaled on screen: nothing
//! here talks to the camera or changes what is streamed or recorded. The
//! arithmetic is in [`crate::zoom`]; this is the widget and the input.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Instant;

use adw::prelude::*;
use adw::{glib, gtk};
use gtk::subclass::prelude::*;
use gtk::{gdk, graphene, gsk};

use crate::ptz::PtzControl;
use crate::zoom::{self, Rect, Scroll, ZoomState};

/// Gap between the picture's edge and the badge and the minimap.
const MARGIN: f64 = 8.0;
/// Width of the minimap.
const MINIMAP_WIDTH: f64 = 96.0;

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct ZoomFrame {
        pub picture: RefCell<Option<gtk::Picture>>,
        pub badge: RefCell<Option<gtk::Button>>,
        pub minimap: RefCell<Option<gtk::DrawingArea>>,
        pub state: Cell<ZoomState>,
        /// The picture's ratio while it has no frame, from the camera's
        /// profile; 0 when unknown.
        pub declared_aspect: Cell<f64>,
        /// The paintable whose size changes lay the frame out again.
        pub watched: RefCell<Option<(gdk::Paintable, glib::SignalHandlerId)>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for ZoomFrame {
        const NAME: &'static str = "OnvifViewerZoomFrame";
        type Type = super::ZoomFrame;
        type ParentType = gtk::Widget;
    }

    impl ObjectImpl for ZoomFrame {
        fn dispose(&self) {
            if let Some((paintable, handler)) = self.watched.take() {
                paintable.disconnect(handler);
            }
            for child in [
                self.picture
                    .take()
                    .map(|child| child.upcast::<gtk::Widget>()),
                self.badge.take().map(|child| child.upcast()),
                self.minimap.take().map(|child| child.upcast()),
            ]
            .into_iter()
            .flatten()
            {
                child.unparent();
            }
        }
    }

    impl WidgetImpl for ZoomFrame {
        fn measure(&self, orientation: gtk::Orientation, for_size: i32) -> (i32, i32, i32, i32) {
            // Sized like the picture alone, as before the zoom was added.
            self.picture
                .borrow()
                .as_ref()
                .map_or((0, 0, -1, -1), |picture| {
                    let (minimum, natural, _, _) = picture.measure(orientation, for_size);
                    (minimum, natural, -1, -1)
                })
        }

        fn size_allocate(&self, width: i32, height: i32, _baseline: i32) {
            let obj = self.obj();
            let fit = obj.fit(f64::from(width), f64::from(height));
            let state = self.state.get();
            if let Some(picture) = &*self.picture.borrow() {
                // The picture fills the frame and letterboxes itself. The zoom
                // scales it about the middle of the picture so that the view
                // centre ends up there; the snapshot clips it to the picture.
                let transform = state.is_zoomed().then(|| {
                    let (cx, cy) = state.center();
                    let zoom = state.zoom() as f32;
                    gsk::Transform::new()
                        .translate(&graphene::Point::new(
                            (fit.x + fit.width / 2.0) as f32,
                            (fit.y + fit.height / 2.0) as f32,
                        ))
                        .scale(zoom, zoom)
                        .translate(&graphene::Point::new(
                            -(fit.x + cx * fit.width) as f32,
                            -(fit.y + cy * fit.height) as f32,
                        ))
                });
                picture.allocate(width, height, -1, transform);
            }
            let mut top = fit.y + MARGIN;
            if let Some(badge) = &*self.badge.borrow()
                && badge.is_visible()
            {
                let (_, badge_width, _, _) = badge.measure(gtk::Orientation::Horizontal, -1);
                let (_, badge_height, _, _) =
                    badge.measure(gtk::Orientation::Vertical, badge_width);
                let at = graphene::Point::new(
                    (fit.x + fit.width - MARGIN) as f32 - badge_width as f32,
                    top as f32,
                );
                badge.allocate(
                    badge_width,
                    badge_height,
                    -1,
                    Some(gsk::Transform::new().translate(&at)),
                );
                top += f64::from(badge_height) + MARGIN / 2.0;
            }
            if let Some(minimap) = &*self.minimap.borrow()
                && minimap.is_visible()
            {
                let aspect = obj.aspect();
                let minimap_width = MINIMAP_WIDTH.min(fit.width / 2.0).max(1.0);
                let at = graphene::Point::new(
                    (fit.x + fit.width - MARGIN - minimap_width) as f32,
                    top as f32,
                );
                minimap.allocate(
                    minimap_width.round() as i32,
                    (minimap_width / aspect).round().max(1.0) as i32,
                    -1,
                    Some(gsk::Transform::new().translate(&at)),
                );
            }
        }

        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let obj = self.obj();
            let fit = obj.fit(
                f64::from(WidgetExt::width(&*obj)),
                f64::from(WidgetExt::height(&*obj)),
            );
            if let Some(picture) = &*self.picture.borrow() {
                // The zoomed picture stays inside its own rectangle, so it
                // never spills over the letterbox bars.
                snapshot.push_clip(&graphene::Rect::new(
                    fit.x as f32,
                    fit.y as f32,
                    fit.width as f32,
                    fit.height as f32,
                ));
                obj.snapshot_child(picture, snapshot);
                snapshot.pop();
            }
            if let Some(minimap) = &*self.minimap.borrow() {
                obj.snapshot_child(minimap, snapshot);
            }
            if let Some(badge) = &*self.badge.borrow() {
                obj.snapshot_child(badge, snapshot);
            }
        }
    }
}

glib::wrapper! {
    /// A picture that can be magnified, with its zoom badge and minimap.
    pub struct ZoomFrame(ObjectSubclass<imp::ZoomFrame>)
        @extends gtk::Widget,
        @implements gtk::Buildable, gtk::ConstraintTarget;
}

impl ZoomFrame {
    fn new(picture: &gtk::Picture) -> Self {
        let frame: Self = glib::Object::new();
        let imp = frame.imp();
        picture.set_parent(&frame);
        *imp.picture.borrow_mut() = Some(picture.clone());

        let badge = gtk::Button::new();
        badge.add_css_class("zoom-badge");
        badge.set_tooltip_text(Some("Reset Zoom"));
        badge.set_visible(false);
        badge.set_parent(&frame);
        *imp.badge.borrow_mut() = Some(badge);

        let minimap = gtk::DrawingArea::new();
        minimap.set_can_target(false);
        minimap.set_visible(false);
        let weak = frame.downgrade();
        minimap.set_draw_func(move |_, cr, width, height| {
            let Some(frame) = weak.upgrade() else {
                return;
            };
            let view = frame.state().visible();
            let (width, height) = (f64::from(width), f64::from(height));
            cr.set_source_rgba(0.0, 0.0, 0.0, 0.55);
            cr.rectangle(0.0, 0.0, width, height);
            let _ = cr.fill();
            cr.set_source_rgba(1.0, 1.0, 1.0, 0.25);
            cr.rectangle(
                view.x * width,
                view.y * height,
                view.width * width,
                view.height * height,
            );
            let _ = cr.fill_preserve();
            cr.set_source_rgba(1.0, 1.0, 1.0, 0.95);
            cr.set_line_width(1.0);
            let _ = cr.stroke();
            cr.set_source_rgba(1.0, 1.0, 1.0, 0.6);
            cr.rectangle(0.5, 0.5, width - 1.0, height - 1.0);
            let _ = cr.stroke();
        });
        minimap.set_parent(&frame);
        *imp.minimap.borrow_mut() = Some(minimap);

        let weak = frame.downgrade();
        picture.connect_paintable_notify(move |_| {
            if let Some(frame) = weak.upgrade() {
                frame.watch_paintable();
            }
        });
        frame
    }

    fn badge(&self) -> gtk::Button {
        self.imp().badge.borrow().clone().expect("badge exists")
    }

    pub fn state(&self) -> ZoomState {
        self.imp().state.get()
    }

    fn set_state(&self, state: ZoomState) {
        let imp = self.imp();
        imp.state.set(state);
        let badge = self.badge();
        badge.set_label(&zoom::badge_text(state.zoom()));
        badge.set_visible(state.is_zoomed());
        if let Some(minimap) = &*imp.minimap.borrow() {
            minimap.set_visible(state.is_zoomed());
            minimap.queue_draw();
        }
        self.queue_allocate();
        self.queue_draw();
    }

    /// Follows the picture's paintable, so a frame of a new size lays the
    /// zoom out again.
    fn watch_paintable(&self) {
        let imp = self.imp();
        if let Some((old, handler)) = imp.watched.take() {
            old.disconnect(handler);
        }
        let paintable = imp
            .picture
            .borrow()
            .as_ref()
            .and_then(|picture| picture.paintable());
        if let Some(paintable) = paintable {
            let weak = self.downgrade();
            let handler = paintable.connect_invalidate_size(move |_| {
                if let Some(frame) = weak.upgrade() {
                    frame.queue_allocate();
                }
            });
            *imp.watched.borrow_mut() = Some((paintable, handler));
        }
        self.queue_allocate();
    }

    /// The picture's width over height: the frame's, or the camera's
    /// declared one while there is no frame, or 16:9.
    fn aspect(&self) -> f64 {
        let imp = self.imp();
        let frame = imp
            .picture
            .borrow()
            .as_ref()
            .and_then(|picture| picture.paintable())
            .map(|paintable| paintable.intrinsic_aspect_ratio())
            .filter(|aspect| *aspect > 0.0);
        frame
            .or_else(|| Some(imp.declared_aspect.get()).filter(|aspect| *aspect > 0.0))
            .unwrap_or(16.0 / 9.0)
    }

    /// Where the picture shows at 1× in a frame of `width` × `height`.
    fn fit(&self, width: f64, height: f64) -> Rect {
        zoom::fit(width, height, self.aspect())
    }

    fn picture_rect(&self) -> Rect {
        self.fit(
            f64::from(WidgetExt::width(self)),
            f64::from(WidgetExt::height(self)),
        )
    }
}

/// The zoom of one video surface and its inputs, which work while the
/// surface's PTZ toggle is on.
pub struct ZoomView {
    frame: ZoomFrame,
    toggle: RefCell<Option<glib::WeakRef<gtk::ToggleButton>>>,
    scroll: RefCell<Scroll>,
    /// Where the pointer is over the frame, for zooming around it.
    pointer: Cell<Option<(f64, f64)>>,
    dragging: Cell<bool>,
}

impl ZoomView {
    /// Wraps `picture`, which should be shown through [`ZoomView::widget`].
    pub fn new(picture: &gtk::Picture) -> Rc<Self> {
        let view = Rc::new(Self {
            frame: ZoomFrame::new(picture),
            toggle: RefCell::new(None),
            scroll: RefCell::new(Scroll::default()),
            pointer: Cell::new(None),
            dragging: Cell::new(false),
        });
        view.connect_inputs();
        view
    }

    pub fn widget(&self) -> gtk::Widget {
        self.frame.clone().upcast()
    }

    /// Makes `toggle` switch the zoom inputs on and off.
    pub fn bind_toggle(self: &Rc<Self>, toggle: &gtk::ToggleButton) {
        *self.toggle.borrow_mut() = Some(toggle.downgrade());
        let weak = Rc::downgrade(self);
        toggle.connect_toggled(move |_| {
            if let Some(view) = weak.upgrade() {
                view.dragging.set(false);
                view.scroll.borrow_mut().clear();
                view.update_cursor();
            }
        });
    }

    /// The ratio the picture has while there is no frame to measure.
    pub fn set_declared_aspect(&self, aspect: f64) {
        self.frame.imp().declared_aspect.set(aspect);
        self.frame.queue_allocate();
    }

    pub fn reset(&self) {
        self.scroll.borrow_mut().clear();
        self.dragging.set(false);
        self.apply(ZoomState::default());
    }

    fn active(&self) -> bool {
        self.toggle
            .borrow()
            .as_ref()
            .and_then(|toggle| toggle.upgrade())
            .is_some_and(|toggle| toggle.is_active())
    }

    fn apply(&self, state: ZoomState) {
        self.frame.set_state(state);
        self.update_cursor();
    }

    fn update_cursor(&self) {
        let name = if !self.active() || !self.frame.state().is_zoomed() {
            None
        } else if self.dragging.get() {
            Some("grabbing")
        } else {
            Some("grab")
        };
        self.frame.set_cursor_from_name(name);
    }

    /// The pointer's place in the picture, or its middle when unknown.
    fn pointer_anchor(&self) -> (f64, f64) {
        self.pointer.get().map_or((0.5, 0.5), |(x, y)| {
            zoom::anchor_in(self.frame.picture_rect(), x, y)
        })
    }

    fn zoom_steps(&self, steps: i32, anchor: (f64, f64)) {
        let mut state = self.frame.state();
        state.zoom_steps(steps, anchor);
        self.apply(state);
    }

    /// Zooms with `+`, `=`, `-` and `0` while the toggle is on. Returns
    /// whether the key was used. Only presses count; each repeat is a step.
    pub fn handle_key(&self, key: gdk::Key, modifiers: gdk::ModifierType) -> bool {
        if !self.active() {
            return false;
        }
        match key_action(key, modifiers) {
            Some(KeyAction::In) => self.zoom_steps(1, (0.5, 0.5)),
            Some(KeyAction::Out) => self.zoom_steps(-1, (0.5, 0.5)),
            Some(KeyAction::Reset) => self.reset(),
            None => return false,
        }
        true
    }

    /// Whether the focus is in a slider, a text field or a popover, which
    /// keep the keys for themselves.
    fn focus_keeps_keys(&self) -> bool {
        let mut focus = self
            .frame
            .root()
            .and_then(|root| gtk::prelude::RootExt::focus(&root));
        while let Some(widget) = focus {
            if widget.is::<gtk::Range>()
                || widget.is::<gtk::Editable>()
                || widget.is::<gtk::Popover>()
            {
                return true;
            }
            focus = widget.parent();
        }
        false
    }

    /// Sends a key to the surface: zoom keys, then the arrow keys of its
    /// pan/tilt. Returns whether the key was used. A focused slider or text
    /// field keeps the keys it uses itself, but a release always reaches
    /// pan/tilt so that a held direction stops.
    pub fn handle_surface_key(
        &self,
        ptz: &PtzControl,
        key: gdk::Key,
        modifiers: gdk::ModifierType,
        pressed: bool,
    ) -> bool {
        if pressed {
            if self.focus_keeps_keys() {
                return false;
            }
            if self.handle_key(key, modifiers) {
                return true;
            }
        }
        ptz.handle_key(key, pressed)
    }

    fn connect_inputs(self: &Rc<Self>) {
        let frame = &self.frame;
        let weak = Rc::downgrade(self);
        frame.badge().connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.reset();
            }
        });

        let motion = gtk::EventControllerMotion::new();
        let weak = Rc::downgrade(self);
        motion.connect_motion(move |_, x, y| {
            if let Some(view) = weak.upgrade() {
                view.pointer.set(Some((x, y)));
            }
        });
        let weak = Rc::downgrade(self);
        motion.connect_leave(move |_| {
            if let Some(view) = weak.upgrade() {
                view.pointer.set(None);
            }
        });
        frame.add_controller(motion);

        let wheel = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
        let weak = Rc::downgrade(self);
        wheel.connect_scroll(move |controller, _, dy| {
            let Some(view) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if !view.active() || has_wheel_modifier(controller.current_event_state()) {
                return glib::Propagation::Proceed;
            }
            let unit = scroll_unit(controller);
            let steps = view.scroll.borrow_mut().push(dy, unit, Instant::now());
            if steps != 0 {
                view.zoom_steps(steps, view.pointer_anchor());
            }
            // The toggle owns the wheel, even where the zoom cannot move.
            glib::Propagation::Stop
        });
        frame.add_controller(wheel);

        let drag = gtk::GestureDrag::new();
        drag.set_button(gdk::BUTTON_PRIMARY);
        let weak = Rc::downgrade(self);
        drag.connect_drag_begin(move |_, _, _| {
            if let Some(view) = weak.upgrade() {
                view.dragging.set(false);
            }
        });
        let applied = Rc::new(Cell::new((0.0, 0.0)));
        let weak = Rc::downgrade(self);
        let moved = Rc::clone(&applied);
        drag.connect_drag_update(move |gesture, dx, dy| {
            let Some(view) = weak.upgrade() else {
                return;
            };
            if !view.active() {
                return;
            }
            if !view.dragging.get() {
                if zoom::is_click(dx, dy) {
                    return;
                }
                view.dragging.set(true);
                moved.set((0.0, 0.0));
                gesture.set_state(gtk::EventSequenceState::Claimed);
            }
            let (done_x, done_y) = moved.replace((dx, dy));
            let fit = view.frame.picture_rect();
            let mut state = view.frame.state();
            state.pan_pixels(dx - done_x, dy - done_y, fit.width, fit.height);
            view.apply(state);
        });
        let weak = Rc::downgrade(self);
        drag.connect_drag_end(move |_, _, _| {
            if let Some(view) = weak.upgrade() {
                view.dragging.set(false);
                view.update_cursor();
            }
        });
        let weak = Rc::downgrade(self);
        drag.connect_cancel(move |_, _| {
            if let Some(view) = weak.upgrade() {
                view.dragging.set(false);
                view.update_cursor();
            }
        });
        frame.add_controller(drag);

        let pinch = gtk::GestureZoom::new();
        let start = Rc::new(Cell::new(ZoomState::default()));
        let started = Rc::clone(&start);
        let weak = Rc::downgrade(self);
        pinch.connect_begin(move |_, _| {
            if let Some(view) = weak.upgrade() {
                started.set(view.frame.state());
            }
        });
        let weak = Rc::downgrade(self);
        pinch.connect_scale_changed(move |gesture, scale| {
            let Some(view) = weak.upgrade() else {
                return;
            };
            if !view.active() {
                return;
            }
            // Each event scales the picture from where the pinch began, so
            // small steps add up instead of each snapping back to 1×.
            let anchor = gesture.bounding_box_center().map_or((0.5, 0.5), |(x, y)| {
                zoom::anchor_in(view.frame.picture_rect(), x, y)
            });
            let mut state = start.get();
            state.zoom_by(scale, anchor);
            view.apply(state);
        });
        frame.add_controller(pinch);
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum KeyAction {
    In,
    Out,
    Reset,
}

/// What a key does to the zoom. Keys that are used with Ctrl, Alt or Super
/// belong to shortcuts and pass through. AltGr is a different modifier on
/// Linux, so it does not get in the way.
fn key_action(key: gdk::Key, modifiers: gdk::ModifierType) -> Option<KeyAction> {
    use gdk::ModifierType as Mod;
    let ctrl = modifiers.contains(Mod::CONTROL_MASK);
    let alt = modifiers.contains(Mod::ALT_MASK);
    let others = modifiers.intersects(Mod::META_MASK | Mod::SUPER_MASK);
    if others || ctrl || alt {
        return None;
    }
    match key {
        gdk::Key::plus | gdk::Key::equal | gdk::Key::KP_Add => Some(KeyAction::In),
        gdk::Key::minus | gdk::Key::KP_Subtract => Some(KeyAction::Out),
        gdk::Key::_0 | gdk::Key::KP_0 => Some(KeyAction::Reset),
        _ => None,
    }
}

unsafe extern "C" {
    /// GTK 4.8 and later; libadwaita 1.4, which this app requires, needs 4.12.
    fn gtk_event_controller_scroll_get_unit(
        controller: *mut gtk::ffi::GtkEventControllerScroll,
    ) -> std::ffi::c_int;
}

/// How the scroll the controller reports is measured. The bindings have the
/// unit only behind a feature that would also switch on unrelated
/// deprecation warnings, so this calls GTK directly. `GDK_SCROLL_UNIT_WHEEL`
/// is 0 and `GDK_SCROLL_UNIT_SURFACE` is 1.
fn scroll_unit(controller: &gtk::EventControllerScroll) -> zoom::ScrollUnit {
    // SAFETY: the pointer is of a live controller, and the function only
    // reads the unit of its last event.
    let unit = unsafe { gtk_event_controller_scroll_get_unit(controller.as_ptr()) };
    if unit == 0 {
        zoom::ScrollUnit::Clicks
    } else {
        zoom::ScrollUnit::Pixels
    }
}

/// Whether the wheel is used with a key that means something else.
fn has_wheel_modifier(modifiers: gdk::ModifierType) -> bool {
    use gdk::ModifierType as Mod;
    modifiers.intersects(Mod::CONTROL_MASK | Mod::ALT_MASK | Mod::META_MASK | Mod::SUPER_MASK)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gdk::ModifierType as Mod;

    #[test]
    fn zoom_keys_follow_the_spec() {
        let none = Mod::empty();
        assert_eq!(
            key_action(gdk::Key::plus, Mod::SHIFT_MASK),
            Some(KeyAction::In)
        );
        assert_eq!(key_action(gdk::Key::equal, none), Some(KeyAction::In));
        assert_eq!(key_action(gdk::Key::KP_Add, none), Some(KeyAction::In));
        assert_eq!(key_action(gdk::Key::minus, none), Some(KeyAction::Out));
        assert_eq!(
            key_action(gdk::Key::KP_Subtract, none),
            Some(KeyAction::Out)
        );
        assert_eq!(key_action(gdk::Key::_0, none), Some(KeyAction::Reset));
        assert_eq!(key_action(gdk::Key::KP_0, none), Some(KeyAction::Reset));
        assert_eq!(key_action(gdk::Key::Left, none), None);
        assert_eq!(key_action(gdk::Key::a, none), None);
    }

    #[test]
    fn shortcuts_with_a_modifier_pass_through() {
        assert_eq!(key_action(gdk::Key::equal, Mod::CONTROL_MASK), None);
        assert_eq!(key_action(gdk::Key::minus, Mod::ALT_MASK), None);
        assert_eq!(key_action(gdk::Key::_0, Mod::SUPER_MASK), None);
        assert_eq!(key_action(gdk::Key::_0, Mod::META_MASK), None);
        assert_eq!(
            key_action(gdk::Key::plus, Mod::CONTROL_MASK | Mod::ALT_MASK),
            None
        );
    }

    #[test]
    fn the_wheel_with_a_modifier_passes_through() {
        assert!(!has_wheel_modifier(Mod::empty()));
        assert!(!has_wheel_modifier(Mod::SHIFT_MASK));
        assert!(has_wheel_modifier(Mod::CONTROL_MASK));
        assert!(has_wheel_modifier(Mod::ALT_MASK | Mod::BUTTON1_MASK));
        assert!(has_wheel_modifier(Mod::SUPER_MASK));
    }
}
