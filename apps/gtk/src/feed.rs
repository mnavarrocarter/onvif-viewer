use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use adw::prelude::*;
use adw::{glib, gtk};
use gst::prelude::*;
use gstreamer as gst;

use crate::capture::Capture;
use crate::ptz::PtzControl;
use crate::stream::{self, Connecting, Connection, PlayerOptions, ProfileChoice};
use crate::zoom_view::ZoomView;
use viewer_core::reconnect::{self, Backoff, StartError};
use viewer_core::storage::Source;

const DROP_INDICATOR_DURATION: Duration = Duration::from_secs(5);

#[derive(Default)]
struct State {
    /// The camera connection being made.
    connecting: Option<Connecting>,
    closed: bool,
    player: Option<gst::Element>,
    last_drop: Option<Instant>,
    dropped_packets: u64,
    /// When to reconnect a stream that ended or failed.
    retry_at: Option<Instant>,
    backoff: Backoff,
}

struct Ui {
    source: RefCell<Source>,
    title: adw::WindowTitle,
    status: gtk::Label,
    retry: gtk::Button,
    drop_indicator: gtk::Label,
    picture: gtk::Picture,
    zoom: Rc<ZoomView>,
    /// The window a recording reports a failure over once the view is gone.
    report_to: glib::WeakRef<gtk::Window>,
    capture: Rc<Capture>,
    ptz: Rc<PtzControl>,
    mute: gtk::ToggleButton,
    volume: gtk::Scale,
    choices: gtk::Box,
    profile_popover: gtk::Popover,
    on_select: Rc<dyn Fn(String)>,
    state: RefCell<State>,
}

thread_local! {
    static WINDOWS: RefCell<Vec<(glib::WeakRef<adw::Window>, std::rc::Weak<Ui>)>> =
        const { RefCell::new(Vec::new()) };
}

fn stop_player(state: &mut State) {
    if let Some(player) = state.player.take() {
        state.last_drop = None;
        state.dropped_packets = 0;
        stream::stop_player(player);
    }
}

impl Ui {
    fn update_profiles(&self) {
        while let Some(child) = self.choices.first_child() {
            self.choices.remove(&child);
        }
        let source = self.source.borrow();
        let selected = stream::window_profile(&source.profiles, source.selected_profile.as_deref());
        for profile in &source.profiles {
            let is_selected = selected.is_some_and(|selected| selected.token == profile.token);
            let label = format!(
                "{}  {}",
                if is_selected { "✓" } else { " " },
                Source::profile_label(profile)
            );
            let choice = gtk::Button::with_label(&label);
            choice.add_css_class("flat");
            let token = profile.token.clone();
            let on_select = Rc::clone(&self.on_select);
            let popover = self.profile_popover.downgrade();
            choice.connect_clicked(move |_| {
                if let Some(popover) = popover.upgrade() {
                    popover.popdown();
                }
                if !is_selected {
                    on_select(token.clone());
                }
            });
            self.choices.append(&choice);
        }
        if source.profiles.is_empty() {
            self.choices
                .append(&gtk::Label::new(Some("No profiles available")));
        }
    }

    fn close(&self) {
        self.ptz.shutdown();
        self.zoom.reset();
        // The view is going away, so a recording reports a failure over the
        // window it was opened from.
        self.capture.close(Some(self.report_to.clone()));
        let mut state = self.state.borrow_mut();
        state.closed = true;
        state.connecting = None;
        stop_player(&mut state);
        self.drop_indicator.set_visible(false);
        self.picture.set_paintable(gtk::gdk::Paintable::NONE);
    }

    /// Closes a stream that ended or failed, and reconnects it later.
    fn retry_later(&self, message: &str) {
        self.capture.cancel_snapshot();
        let now = Instant::now();
        let mut state = self.state.borrow_mut();
        if state.closed {
            return;
        }
        state.connecting = None;
        stop_player(&mut state);
        let delay = state.backoff.next_delay(now);
        state.retry_at = Some(now + delay);
        drop(state);
        self.drop_indicator.set_visible(false);
        self.picture.set_paintable(gtk::gdk::Paintable::NONE);
        self.capture.set_stream(None);
        self.status
            .set_text(&reconnect::waiting_message(message, delay));
        self.status.set_visible(true);
        self.retry.set_visible(true);
    }

    /// Reconnects at once, as when the user presses Retry.
    fn retry_now(self: &Rc<Self>) {
        self.capture.cancel_snapshot();
        let mut state = self.state.borrow_mut();
        if state.closed {
            return;
        }
        state.connecting = None;
        stop_player(&mut state);
        state.retry_at = None;
        state.backoff.reset();
        drop(state);
        self.drop_indicator.set_visible(false);
        self.picture.set_paintable(gtk::gdk::Paintable::NONE);
        self.capture.set_stream(None);
        self.status.set_visible(true);
        self.connect_camera();
    }

    fn connect_camera(self: &Rc<Self>) {
        self.retry.set_visible(false);
        let choice = ProfileChoice::Selected(self.source.borrow().selected_profile.clone());
        let weak = Rc::downgrade(self);
        let connecting = stream::connect(
            &self.source.borrow(),
            choice,
            "onvif-camera",
            move |connection| {
                if let Some(ui) = weak.upgrade() {
                    ui.connected(connection);
                }
            },
        );
        let Ok(connecting) = connecting else {
            self.status
                .set_text("Could not start the camera connection worker.");
            self.retry.set_visible(true);
            return;
        };
        self.state.borrow_mut().connecting = Some(connecting);
        self.status.set_text("Connecting to camera…");
    }

    fn connected(&self, connection: Connection) {
        if self.state.borrow().closed {
            return;
        }
        self.state.borrow_mut().connecting = None;
        match connection {
            Connection::Stream { uri, profile } => {
                self.title
                    .set_subtitle(&subtitle(&self.source.borrow().model, &profile));
                match self.start_player(&uri) {
                    Ok(()) => self.status.set_visible(false),
                    Err(error) if error.retry => self.retry_later(error.message),
                    Err(error) => {
                        self.status.set_text(error.message);
                        self.retry.set_visible(true);
                    }
                }
            }
            Connection::Failed(message) => self.retry_later(&message),
        }
    }

    fn start_player(&self, uri: &str) -> Result<(), StartError> {
        let options = PlayerOptions {
            volume: self.volume.value(),
            muted: self.mute.is_active(),
            report_drops: true,
        };
        let player = stream::start_player(uri, &self.source.borrow(), &self.picture, &options)?;
        self.capture
            .set_stream(Some((&player.element, &player.uri)));
        self.state.borrow_mut().player = Some(player.element);
        Ok(())
    }

    /// Watches the stream's bus and the dropped-packet indicator, and
    /// reconnects the stream when it is due.
    fn poll(self: &Rc<Self>) -> glib::ControlFlow {
        if self.state.borrow().closed {
            return glib::ControlFlow::Break;
        }
        let now = Instant::now();
        let mut failed = false;
        let mut dropped = 0_u64;
        let player = self.state.borrow().player.clone();
        if let Some(bus) = player.as_ref().and_then(|player| player.bus()) {
            while let Some(message) = bus.pop() {
                match message.view() {
                    gst::MessageView::Error(_) | gst::MessageView::Eos(_) => {
                        failed = true;
                        break;
                    }
                    gst::MessageView::StateChanged(change)
                        if change.current() == gst::State::Playing
                            && change.src() == player.as_ref().map(|p| p.upcast_ref()) =>
                    {
                        self.state.borrow_mut().backoff.playing(now);
                    }
                    gst::MessageView::Element(element) => {
                        if let Some(details) =
                            element.structure().filter(|s| s.name() == "drop-msg")
                        {
                            dropped += u64::from(details.get::<u32>("num-too-late").unwrap_or(0));
                            dropped +=
                                u64::from(details.get::<u32>("num-drop-on-latency").unwrap_or(0));
                        }
                    }
                    _ => {}
                }
            }
        }
        let mut state = self.state.borrow_mut();
        if state
            .last_drop
            .is_some_and(|last| now.duration_since(last) >= DROP_INDICATOR_DURATION)
        {
            state.last_drop = None;
            state.dropped_packets = 0;
        }
        if dropped > 0 {
            state.last_drop = Some(now);
            state.dropped_packets = state.dropped_packets.saturating_add(dropped);
            self.drop_indicator
                .set_label(&format!("Packets dropped: {}", state.dropped_packets));
        }
        self.drop_indicator
            .set_visible(state.last_drop.is_some() && !failed);
        drop(state);
        if failed {
            self.retry_later("The stream ended or could not be played.");
        }
        let reconnect = {
            let mut state = self.state.borrow_mut();
            let due = state.retry_at.is_some_and(|at| now >= at)
                && state.connecting.is_none()
                && state.player.is_none();
            if due {
                state.retry_at = None;
            }
            due
        };
        if reconnect {
            self.connect_camera();
        }
        glib::ControlFlow::Continue
    }
}

impl Ui {
    /// Reconnects to the camera with a changed source, such as a new profile.
    fn change_source(self: &Rc<Self>, source: Source) {
        self.ptz.deactivate();
        // The new stream may have another size, so the old crop means nothing.
        self.zoom.reset();
        self.capture.cancel_snapshot();
        {
            let mut state = self.state.borrow_mut();
            if state.closed {
                return;
            }
            state.connecting = None;
            stop_player(&mut state);
            state.retry_at = None;
            state.backoff.reset();
        }
        self.drop_indicator.set_visible(false);
        self.picture.set_paintable(gtk::gdk::Paintable::NONE);
        self.capture.set_stream(None);
        self.capture.set_camera(&source);
        let profile = stream::window_profile(&source.profiles, source.selected_profile.as_deref());
        self.zoom.set_declared_aspect(declared_aspect(profile));
        self.title.set_title(&source.name);
        self.title.set_subtitle(&subtitle(
            &source.model,
            profile.map_or("", |profile| &profile.name),
        ));
        let token = profile.map(|profile| profile.token.clone());
        *self.source.borrow_mut() = source.clone();
        self.ptz.configure(source, token);
        self.update_profiles();
        self.status.set_visible(true);
        self.connect_camera();
    }
}

/// The width over height a profile declares, or 0 when it does not.
fn declared_aspect(profile: Option<&onvif::Profile>) -> f64 {
    profile
        .and_then(|profile| profile.width.zip(profile.height))
        .filter(|(width, height)| *width > 0 && *height > 0)
        .map_or(0.0, |(width, height)| f64::from(width) / f64::from(height))
}

fn subtitle(model: &str, profile: &str) -> String {
    [model, profile]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" • ")
}
// Fit the initial video area within a sensible desktop-sized bounding box.
// GTK includes the header bar in the window's default height.
fn initial_video_size(width: Option<u32>, height: Option<u32>) -> (i32, i32) {
    const MAX_WIDTH: u64 = 900;
    const MAX_HEIGHT: u64 = 560;
    let (Some(width), Some(height)) = (width, height) else {
        return (896, 504);
    };
    if width == 0 || height == 0 {
        return (896, 504);
    }
    let (width, height) = (u64::from(width), u64::from(height));
    let (mut a, mut b) = (width, height);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    let (ratio_width, ratio_height) = (width / a, height / a);
    let scale = (MAX_WIDTH / ratio_width).min(MAX_HEIGHT / ratio_height);
    if scale > 0 {
        return ((ratio_width * scale) as i32, (ratio_height * scale) as i32);
    }
    if width * MAX_HEIGHT >= height * MAX_WIDTH {
        (
            MAX_WIDTH as i32,
            ((height * MAX_WIDTH + width / 2) / width).max(1) as i32,
        )
    } else {
        (
            ((width * MAX_HEIGHT + height / 2) / height).max(1) as i32,
            MAX_HEIGHT as i32,
        )
    }
}

/// A camera's stream and its controls, not yet in a window.
struct Parts {
    ui: Rc<Ui>,
    /// The video with its status and overlay controls.
    content: gtk::Overlay,
    title: adw::WindowTitle,
    drop_indicator: gtk::Label,
    /// The width and height of the profile the view opens with.
    size: Option<(Option<u32>, Option<u32>)>,
}

/// Builds the stream view for `source`. Dialogs open over the window `dialogs`
/// holds, which the caller sets once it has one; a recording that outlives
/// the view reports a failure over `report_to`.
fn build(
    dialogs: &Rc<glib::WeakRef<gtk::Window>>,
    report_to: glib::WeakRef<gtk::Window>,
    source: Source,
    on_select: impl Fn(String) + 'static,
) -> Parts {
    let profile = stream::window_profile(&source.profiles, source.selected_profile.as_deref());
    let size = profile.map(|profile| (profile.width, profile.height));
    let title = adw::WindowTitle::new(
        &source.name,
        &subtitle(&source.model, profile.map_or("", |profile| &profile.name)),
    );
    let drop_indicator = gtk::Label::new(None);
    drop_indicator.set_visible(false);
    drop_indicator.set_tooltip_text(Some(
        "RTP packets reported dropped by the jitter buffer; this does not measure camera delay.",
    ));
    let picture = gtk::Picture::new();
    picture.set_can_shrink(true);
    picture.set_keep_aspect_ratio(true);
    picture.set_vexpand(true);
    picture.set_hexpand(true);
    let status = gtk::Label::new(None);
    status.set_wrap(true);
    status.set_halign(gtk::Align::Center);
    status.set_valign(gtk::Align::Center);
    status.add_css_class("dim-label");
    // Wheel and drag over the text still reach the zoomed picture.
    status.set_can_target(false);
    let retry = gtk::Button::with_label("Retry");
    retry.set_halign(gtk::Align::Center);
    retry.add_css_class("pill");
    retry.set_visible(false);
    let status_box = gtk::Box::new(gtk::Orientation::Vertical, 12);
    status_box.set_halign(gtk::Align::Center);
    status_box.set_valign(gtk::Align::Center);
    status_box.append(&status);
    status_box.append(&retry);
    let overlay = gtk::Overlay::new();
    let zoom = ZoomView::new(&picture);
    zoom.set_declared_aspect(declared_aspect(profile));
    overlay.set_child(Some(&zoom.widget()));
    overlay.add_overlay(&status_box);
    let toolbar = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    toolbar.add_css_class("grid-controls");
    toolbar.set_halign(gtk::Align::Fill);
    toolbar.set_valign(gtk::Align::End);
    toolbar.set_margin_bottom(8);
    toolbar.set_margin_start(8);
    toolbar.set_margin_end(8);
    let mute = gtk::ToggleButton::new();
    mute.set_icon_name("audio-volume-high-symbolic");
    mute.set_tooltip_text(Some("Mute"));
    mute.add_css_class("flat");
    mute.add_css_class("circular");
    toolbar.append(&mute);
    let volume = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 1.0, 0.01);
    volume.set_value(1.0);
    volume.set_draw_value(false);
    volume.set_size_request(70, -1);
    volume.set_hexpand(true);
    volume.set_tooltip_text(Some("Volume"));
    toolbar.append(&volume);
    let choices = gtk::Box::new(gtk::Orientation::Vertical, 3);
    choices.set_margin_top(6);
    choices.set_margin_bottom(6);
    choices.set_margin_start(6);
    choices.set_margin_end(6);
    let profile_popover = gtk::Popover::new();
    profile_popover.set_child(Some(&choices));
    let profiles = gtk::MenuButton::builder()
        .icon_name("view-more-symbolic")
        .popover(&profile_popover)
        .tooltip_text("Select Profile")
        .build();
    profiles.add_css_class("flat");
    profiles.add_css_class("circular");
    toolbar.append(&profiles);
    overlay.add_overlay(&toolbar);
    let token = profile.map(|profile| profile.token.clone());
    let capture = Capture::new(&source, {
        let dialogs = Rc::clone(dialogs);
        move || dialogs.upgrade()
    });
    toolbar.append(capture.snapshot_button());
    toolbar.append(capture.record_button());
    let ptz = PtzControl::new(source.clone(), token, {
        let dialogs = Rc::clone(dialogs);
        move |error| {
            if let Some(window) = dialogs.upgrade() {
                let dialog = adw::MessageDialog::new(
                    Some(&window),
                    Some("Could not control camera"),
                    Some(&error),
                );
                dialog.add_response("close", "Close");
                dialog.present();
            }
        }
    });
    toolbar.insert_child_after(&ptz.button(), Some(&volume));
    zoom.bind_toggle(&ptz.button());
    let ui = Rc::new(Ui {
        source: RefCell::new(source),
        title: title.clone(),
        status,
        retry: retry.clone(),
        drop_indicator: drop_indicator.clone(),
        picture,
        zoom,
        report_to,
        capture,
        ptz,
        mute: mute.clone(),
        volume: volume.clone(),
        choices,
        profile_popover,
        on_select: Rc::new(on_select),
        state: RefCell::new(State::default()),
    });
    ui.update_profiles();
    let weak = Rc::downgrade(&ui);
    mute.connect_toggled(move |button| {
        let muted = button.is_active();
        let label = if muted { "Unmute" } else { "Mute" };
        button.set_icon_name(if muted {
            "audio-volume-muted-symbolic"
        } else {
            "audio-volume-high-symbolic"
        });
        button.set_tooltip_text(Some(label));
        if let Some(ui) = weak.upgrade()
            && let Some(player) = &ui.state.borrow().player
        {
            player.set_property("mute", muted);
        }
    });
    let weak = Rc::downgrade(&ui);
    volume.connect_value_changed(move |volume| {
        if let Some(ui) = weak.upgrade()
            && let Some(player) = &ui.state.borrow().player
        {
            player.set_property("volume", volume.value());
        }
    });
    let weak = Rc::downgrade(&ui);
    retry.connect_clicked(move |_| {
        if let Some(ui) = weak.upgrade() {
            ui.retry_now();
        }
    });
    Parts {
        ui,
        content: overlay,
        title,
        drop_indicator,
        size,
    }
}

/// Steers the camera with the arrow keys while `widget` has the keyboard
/// focus, once pan/tilt is on.
fn steer_with_keys(ui: &Rc<Ui>, widget: &impl IsA<gtk::Widget>) {
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let weak = Rc::downgrade(ui);
    keys.connect_key_pressed(move |_, key, _, modifiers| {
        if weak
            .upgrade()
            .is_some_and(|ui| ui.zoom.handle_surface_key(&ui.ptz, key, modifiers, true))
        {
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    let weak = Rc::downgrade(ui);
    keys.connect_key_released(move |_, key, _, _| {
        if let Some(ui) = weak.upgrade() {
            ui.ptz.handle_key(key, false);
        }
    });
    widget.add_controller(keys);
}

/// Starts the connection and the loop that watches the stream.
fn start(ui: &Rc<Ui>) {
    ui.connect_camera();
    let ui = Rc::clone(ui);
    glib::timeout_add_local(Duration::from_millis(100), move || ui.poll());
}

pub fn open(
    parent: &adw::ApplicationWindow,
    source: Source,
    on_select: impl Fn(String) + 'static,
) -> adw::Window {
    let name = source.name.clone();
    let dialogs = Rc::new(glib::WeakRef::new());
    let parts = build(
        &dialogs,
        parent.upcast_ref::<gtk::Window>().downgrade(),
        source,
        on_select,
    );
    let (video_width, video_height) = initial_video_size(
        parts.size.and_then(|(width, _)| width),
        parts.size.and_then(|(_, height)| height),
    );
    let header = adw::HeaderBar::new();
    header.set_title_widget(Some(&parts.title));
    header.pack_end(&parts.drop_indicator);
    let layout = adw::ToolbarView::new();
    layout.add_top_bar(&header);
    layout.set_content(Some(&parts.content));
    let window = adw::Window::builder()
        .transient_for(parent)
        .destroy_with_parent(true)
        .modal(false)
        .title(&name)
        .default_width(video_width)
        .default_height(video_height)
        .content(&layout)
        .build();
    let (_, header_height, _, _) = header.measure(gtk::Orientation::Vertical, video_width);
    window.set_default_size(video_width, video_height + header_height);
    dialogs.set(Some(window.upcast_ref::<gtk::Window>()));
    let ui = parts.ui;
    steer_with_keys(&ui, &window);
    let weak = Rc::downgrade(&ui);
    window.connect_is_active_notify(move |window| {
        if !window.is_active()
            && let Some(ui) = weak.upgrade()
        {
            ui.ptz.deactivate();
        }
    });
    WINDOWS.with(|windows| {
        let mut windows = windows.borrow_mut();
        windows.retain(|(window, ui)| window.upgrade().is_some() && ui.upgrade().is_some());
        windows.push((window.downgrade(), Rc::downgrade(&ui)));
    });
    let weak = Rc::downgrade(&ui);
    window.connect_close_request(move |_| {
        if let Some(ui) = weak.upgrade() {
            ui.close();
        }
        glib::Propagation::Proceed
    });
    let weak = Rc::downgrade(&ui);
    window.connect_hide(move |_| {
        if let Some(ui) = weak.upgrade() {
            ui.close();
        }
    });
    start(&ui);
    window.present();
    window
}

/// A camera shown inside an existing window instead of a window of its own.
pub struct View {
    ui: Rc<Ui>,
    root: adw::ToolbarView,
}

impl View {
    /// The widget to put in the host window.
    pub fn widget(&self) -> &adw::ToolbarView {
        &self.root
    }

    pub fn change_source(&self, source: Source) {
        self.ui.change_source(source);
    }

    /// Zooms the picture or steers the camera with a key once the PTZ toggle
    /// is on. Returns whether the key was used.
    pub fn handle_key(
        &self,
        key: gtk::gdk::Key,
        modifiers: gtk::gdk::ModifierType,
        pressed: bool,
    ) -> bool {
        self.ui
            .zoom
            .handle_surface_key(&self.ui.ptz, key, modifiers, pressed)
    }

    pub fn deactivate_ptz(&self) {
        self.ui.ptz.deactivate();
    }

    /// Stops the stream, pan/tilt and any recording. Recordings finish in
    /// the background.
    pub fn close(&self) {
        self.ui.close();
    }
}

/// Builds the full screen view of a camera for `host`: the stream with its
/// overlay controls under a bar with a Leave Full Screen button. It starts
/// connecting at once. `on_leave` runs for the button.
pub fn embed(
    host: &adw::ApplicationWindow,
    source: Source,
    on_select: impl Fn(String) + 'static,
    on_leave: impl Fn() + 'static,
) -> View {
    let host: &gtk::Window = host.upcast_ref();
    let dialogs = Rc::new(host.downgrade());
    let parts = build(&dialogs, host.downgrade(), source, on_select);
    let leave = gtk::Button::new();
    leave.set_child(Some(
        &adw::ButtonContent::builder()
            .icon_name("view-restore-symbolic")
            .label("Leave Full Screen")
            .build(),
    ));
    leave.set_tooltip_text(Some("Leave Full Screen (Esc)"));
    leave.connect_clicked(move |_| on_leave());
    let header = adw::HeaderBar::new();
    header.set_show_start_title_buttons(false);
    header.set_show_end_title_buttons(false);
    header.pack_start(&leave);
    header.set_title_widget(Some(&parts.title));
    header.pack_end(&parts.drop_indicator);
    let root = adw::ToolbarView::new();
    root.add_top_bar(&header);
    root.set_content(Some(&parts.content));
    start(&parts.ui);
    View { ui: parts.ui, root }
}

pub fn change_profile(window: &adw::Window, source: Source) {
    WINDOWS.with(|windows| {
        let mut windows = windows.borrow_mut();
        windows.retain(|(window, ui)| window.upgrade().is_some() && ui.upgrade().is_some());
        if let Some(ui) = windows.iter().find_map(|(candidate, ui)| {
            (candidate.upgrade().as_ref() == Some(window))
                .then(|| ui.upgrade())
                .flatten()
        }) {
            ui.change_source(source);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::initial_video_size;

    #[test]
    fn initial_video_size_fits_portrait_and_landscape_profiles() {
        assert_eq!(initial_video_size(Some(2304), Some(1296)), (896, 504));
        assert_eq!(initial_video_size(Some(720), Some(1280)), (315, 560));
        assert_eq!(initial_video_size(Some(1000), Some(1000)), (560, 560));
        assert_eq!(initial_video_size(Some(u32::MAX), Some(1)), (900, 1));
        assert_eq!(initial_video_size(Some(0), Some(720)), (896, 504));
        assert_eq!(initial_video_size(None, None), (896, 504));
    }
}
