//! The camera library shown in the main window: its cameras, their grid
//! tiles and camera windows, and the changes saved through its store.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::mpsc;
use std::time::Duration;

use adw::ApplicationWindow;
use adw::prelude::*;
use adw::{glib, gtk};

use crate::grid_layout::{GRID_MARGIN, grid_layout, source_ratio};
use crate::library_store::{
    LibraryStore, StoreRequest, StoreResult, await_store, failed_operation,
};
use crate::storage::Source;
#[cfg(feature = "lan-viewer")]
use crate::web_controller;
use crate::{feed, grid_playback, ptz, settings, timer};

fn same_source(a: &Source, b: &Source) -> bool {
    a.id == b.id
        && a.name == b.name
        && a.address == b.address
        && a.username == b.username
        && a.password == b.password
        && a.needs_credentials == b.needs_credentials
        && a.invalid_address == b.invalid_address
        && a.model == b.model
        && a.serial == b.serial
        && a.selected_profile == b.selected_profile
        && a.profiles.len() == b.profiles.len()
        && a.profiles.iter().zip(&b.profiles).all(|(a, b)| {
            a.token == b.token
                && a.name == b.name
                && a.width == b.width
                && a.height == b.height
                && a.codec == b.codec
                && a.audio_codec == b.audio_codec
        })
}

pub(crate) struct Tile {
    source: RefCell<Source>,
    ptz: Rc<ptz::PtzControl>,
    playback: Rc<grid_playback::GridPlayback>,
    widget: gtk::AspectFrame,
    title: gtk::Label,
    choices: gtk::Box,
    play: gtk::Button,
    open_feeds: Cell<usize>,
    resume: Cell<bool>,
    /// Refreshes the play button while the tile plays.
    play_refresh: timer::SingleTimer,
}

impl Tile {
    fn update_play_button(&self) {
        let playing = self.playback.is_playing();
        self.play.set_icon_name(if playing {
            "media-playback-stop-symbolic"
        } else {
            "media-playback-start-symbolic"
        });
        self.play
            .set_tooltip_text(Some(if playing { "Stop" } else { "Play" }));
    }

    fn watch_playback(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.play_refresh
            .start(Duration::from_millis(250), move || {
                let Some(tile) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                tile.update_play_button();
                if tile.playback.is_playing() {
                    glib::ControlFlow::Continue
                } else {
                    glib::ControlFlow::Break
                }
            });
    }
}

pub(crate) struct Library {
    pub(crate) window: glib::WeakRef<ApplicationWindow>,
    pub(crate) stack: gtk::Stack,
    pub(crate) grid: gtk::FlowBox,
    pub(crate) grid_wrapper: gtk::Box,
    pub(crate) scroll: gtk::ScrolledWindow,
    pub(crate) layout_pending: Cell<bool>,
    pub(crate) layout_size: Cell<(u32, i32)>,
    pub(crate) toasts: adw::ToastOverlay,
    pub(crate) header_add: glib::WeakRef<gtk::Button>,
    #[cfg(feature = "lan-viewer")]
    pub(crate) web: web_controller::Controller,
    pub(crate) store: Rc<LibraryStore>,
    pub(crate) sources: RefCell<Vec<Source>>,
    pub(crate) feeds: RefCell<HashMap<u64, Vec<glib::WeakRef<adw::Window>>>>,
    pub(crate) tiles: RefCell<HashMap<u64, Rc<Tile>>>,
    pub(crate) shutting_down: Cell<bool>,
    pub(crate) next_id: Cell<Option<u64>>,
    pub(crate) load_status: gtk::Label,
    pub(crate) load_retry: gtk::Button,
    pub(crate) empty_add: gtk::Button,
}

impl Library {
    pub(crate) fn deactivate_ptz(&self) {
        for tile in self.tiles.borrow().values() {
            tile.ptz.deactivate();
        }
    }

    /// Tells every tile whether it can be seen: it is out of view while the
    /// window is minimized or suspended, or while the tile is scrolled away.
    /// A tile that cannot be measured counts as seen.
    pub(crate) fn update_visibility(&self) {
        let window_hidden = self.window.upgrade().is_some_and(|window| {
            let minimized = window
                .surface()
                .and_downcast::<gtk::gdk::Toplevel>()
                .is_some_and(|toplevel| {
                    toplevel
                        .state()
                        .contains(gtk::gdk::ToplevelState::MINIMIZED)
                });
            // GTK 4.12 and later report windows the compositor hides, such
            // as minimized ones on Wayland, as suspended.
            let suspended =
                window.find_property("suspended").is_some() && window.property::<bool>("suspended");
            minimized || suspended
        });
        let (width, height) = (self.scroll.width() as f32, self.scroll.height() as f32);
        for tile in self.tiles.borrow().values() {
            let in_view = !tile.widget.is_mapped()
                || tile
                    .widget
                    .compute_bounds(&self.scroll)
                    .is_none_or(|bounds| {
                        bounds.x() < width
                            && bounds.y() < height
                            && bounds.x() + bounds.width() > 0.0
                            && bounds.y() + bounds.height() > 0.0
                    });
            tile.playback.set_hidden(window_hidden || !in_view);
        }
    }

    /// Arrow keys steer the tile whose pan/tilt control is on, while the
    /// grid has the keyboard focus. Returns whether a tile took the key.
    pub(crate) fn handle_key_press(&self, key: gtk::gdk::Key) -> bool {
        let Some(window) = self.window.upgrade() else {
            return false;
        };
        window.is_active()
            && self.grid_has_key_focus(&window)
            && self
                .tiles
                .borrow()
                .values()
                .any(|tile| tile.ptz.handle_key(key, true))
    }

    pub(crate) fn handle_key_release(&self, key: gtk::gdk::Key) {
        for tile in self.tiles.borrow().values() {
            tile.ptz.handle_key(key, false);
        }
    }

    /// Stops everything as the main window closes: the LAN viewer, the
    /// tiles' streams and pan/tilt, and the camera windows, whose recordings
    /// are finalized before the application quits.
    pub(crate) fn shutdown(&self) {
        self.shutting_down.set(true);
        // Keep the application alive until the LAN viewer has stopped its
        // browsers' pan/tilt movements.
        #[cfg(feature = "lan-viewer")]
        {
            let web_stopped = self.web.shutdown();
            let hold = gtk::gio::Application::default().map(|app| app.hold());
            glib::timeout_add_local(Duration::from_millis(100), move || {
                let _hold = &hold;
                match web_stopped.try_recv() {
                    Err(mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
                    _ => glib::ControlFlow::Break,
                }
            });
        }
        for tile in self.tiles.borrow().values() {
            tile.ptz.shutdown();
            tile.resume.set(false);
            tile.playback.close();
        }
        // Close camera windows explicitly instead of relying on
        // destroy-with-parent, so each one hands its recording over to be
        // finalized before the application can quit.
        let feeds: Vec<_> = self
            .feeds
            .borrow_mut()
            .drain()
            .flat_map(|(_, windows)| windows)
            .filter_map(|window| window.upgrade())
            .collect();
        for feed in feeds {
            feed.close();
        }
    }

    pub(crate) fn grid_has_key_focus(&self, window: &ApplicationWindow) -> bool {
        let mut focus = gtk::prelude::RootExt::focus(window);
        while let Some(widget) = focus {
            if widget.is::<gtk::Popover>() {
                return false;
            }
            if widget == *self.grid.upcast_ref::<gtk::Widget>() {
                return true;
            }
            focus = widget.parent();
        }
        false
    }

    pub(crate) fn queue_grid_layout(self: &Rc<Self>) {
        if self.layout_pending.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            let Some(library) = weak.upgrade() else {
                return;
            };
            library.layout_pending.set(false);
            let (width, height) = (library.scroll.width(), library.scroll.height());
            if width <= 1 || height <= 1 {
                return;
            }
            let sources = library.sources.borrow();
            let ratio = sources
                .iter()
                .map(|source| source_ratio(source) as f64)
                .fold(f64::INFINITY, f64::min);
            let layout = grid_layout(width, height, sources.len(), ratio);
            if library.layout_size.replace(layout) != layout {
                library.grid.set_max_children_per_line(layout.0);
                library
                    .grid_wrapper
                    .set_size_request(layout.1 + 2 * GRID_MARGIN, -1);
            }
            drop(sources);
            library.update_visibility();
        });
    }

    pub(crate) fn refresh(self: &Rc<Self>) {
        let sources = self.sources.borrow().clone();
        #[cfg(feature = "lan-viewer")]
        {
            *self.web.sources.write().unwrap() = sources.clone();
        }
        self.queue_grid_layout();
        let mut removed = Vec::new();
        self.tiles.borrow_mut().retain(|id, tile| {
            if sources.iter().any(|source| source.id == *id) {
                true
            } else {
                removed.push(Rc::clone(tile));
                false
            }
        });
        for tile in removed {
            self.close_tile(&tile);
        }
        if let Some(button) = self.header_add.upgrade() {
            button.set_visible(!sources.is_empty());
        }
        self.stack.set_visible_child_name(if sources.is_empty() {
            "empty"
        } else {
            "sources"
        });
        for source in sources {
            let existing = self.tiles.borrow().get(&source.id).cloned();
            let tile = if let Some(tile) = existing {
                if !same_source(&tile.source.borrow(), &source) {
                    tile.ptz.configure(
                        source.clone(),
                        grid_playback::lowest_resolution_profile(&source.profiles)
                            .map(|profile| profile.token.clone()),
                    );
                    tile.playback.update_source(source.clone());
                    *tile.source.borrow_mut() = source.clone();
                    self.update_tile(&tile, &source);
                }
                tile
            } else {
                let tile = self.create_tile(&source);
                self.update_tile(&tile, &source);
                self.grid.insert(&tile.widget, -1);
                self.tiles.borrow_mut().insert(source.id, Rc::clone(&tile));
                tile
            };
            tile.update_play_button();
        }
    }

    /// Stops a tile's stream, PTZ, and recording (finalizing it) and removes it
    /// from the grid.
    fn close_tile(&self, tile: &Tile) {
        tile.ptz.shutdown();
        tile.resume.set(false);
        tile.playback.close();
        if let Some(child) = tile.widget.parent() {
            self.grid.remove(&child);
        }
    }

    fn create_tile(self: &Rc<Self>, source: &Source) -> Rc<Tile> {
        let playback = grid_playback::GridPlayback::new(source.clone());
        playback.set_muted(true);
        playback.set_volume(1.0);
        let weak = Rc::downgrade(self);
        let ptz = ptz::PtzControl::new(
            source.clone(),
            grid_playback::lowest_resolution_profile(&source.profiles)
                .map(|profile| profile.token.clone()),
            move |error| {
                if let Some(library) = weak.upgrade() {
                    library.toasts.add_toast(adw::Toast::new(&error));
                }
            },
        );
        let ptz_button = ptz.button();
        let weak = Rc::downgrade(self);
        let weak_ptz = Rc::downgrade(&ptz);
        ptz_button.connect_toggled(move |button| {
            if !button.is_active() {
                return;
            }
            if let (Some(library), Some(current)) = (weak.upgrade(), weak_ptz.upgrade()) {
                for tile in library.tiles.borrow().values() {
                    if !Rc::ptr_eq(&tile.ptz, &current) {
                        tile.ptz.deactivate();
                    }
                }
            }
        });
        let video = playback.widget();
        video.set_hexpand(true);
        video.set_vexpand(true);
        let card = gtk::Overlay::new();
        card.set_child(Some(&video));
        let title = gtk::Label::new(Some(&source.name));
        title.set_ellipsize(gtk::pango::EllipsizeMode::End);
        title.set_halign(gtk::Align::Start);
        title.set_valign(gtk::Align::Start);
        title.set_margin_top(8);
        title.set_margin_start(8);
        title.add_css_class("grid-video-label");
        card.add_overlay(&title);

        let controls = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        controls.add_css_class("grid-controls");
        controls.set_halign(gtk::Align::Fill);
        controls.set_valign(gtk::Align::End);
        controls.set_margin_start(8);
        controls.set_margin_end(8);
        controls.set_margin_bottom(8);
        let configure = gtk::Button::from_icon_name("emblem-system-symbolic");
        configure.set_tooltip_text(Some("Camera Settings"));
        configure.add_css_class("flat");
        configure.add_css_class("circular");
        controls.append(&configure);
        let play = gtk::Button::from_icon_name("media-playback-start-symbolic");
        play.add_css_class("flat");
        play.add_css_class("circular");
        controls.append(&play);
        controls.append(&ptz_button);
        let mute = gtk::ToggleButton::new();
        mute.set_icon_name("audio-volume-muted-symbolic");
        mute.set_tooltip_text(Some("Unmute"));
        mute.set_active(true);
        mute.add_css_class("flat");
        mute.add_css_class("circular");
        controls.append(&mute);
        let volume = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 1.0, 0.01);
        volume.set_value(1.0);
        volume.set_draw_value(false);
        volume.set_size_request(70, -1);
        volume.set_hexpand(true);
        volume.set_tooltip_text(Some("Volume"));
        controls.append(&volume);
        controls.append(playback.snapshot_button());
        controls.append(playback.record_button());
        let choices = gtk::Box::new(gtk::Orientation::Vertical, 3);
        choices.set_margin_bottom(6);
        // Tiles always play the lowest-resolution profile to keep the grid
        // light; this choice is the profile the camera window opens with.
        let heading = gtk::Label::new(Some("Camera Window Profile"));
        heading.add_css_class("heading");
        heading.set_xalign(0.0);
        let explanation = gtk::Label::new(Some(
            "Opening the camera shows this profile. Grid tiles always play the lowest resolution.",
        ));
        explanation.add_css_class("dim-label");
        explanation.set_wrap(true);
        explanation.set_max_width_chars(32);
        explanation.set_xalign(0.0);
        let menu = gtk::Box::new(gtk::Orientation::Vertical, 6);
        menu.set_margin_top(6);
        menu.set_margin_start(6);
        menu.set_margin_end(6);
        menu.append(&heading);
        menu.append(&explanation);
        menu.append(&choices);
        let popover = gtk::Popover::new();
        popover.set_child(Some(&menu));
        let profiles = gtk::MenuButton::builder()
            .icon_name("view-more-symbolic")
            .popover(&popover)
            .tooltip_text("Camera Window Profile")
            .build();
        profiles.add_css_class("flat");
        profiles.add_css_class("circular");
        controls.append(&profiles);
        card.add_overlay(&controls);
        let aspect = gtk::AspectFrame::new(0.5, 0.5, 16.0 / 9.0, false);
        aspect.set_size_request(320, 180);
        aspect.set_child(Some(&card));
        let tile = Rc::new(Tile {
            source: RefCell::new(source.clone()),
            playback,
            ptz,
            widget: aspect,
            title,
            choices,
            play: play.clone(),
            open_feeds: Cell::new(0),
            resume: Cell::new(false),
            play_refresh: timer::SingleTimer::default(),
        });

        let weak_tile = Rc::downgrade(&tile);
        play.connect_clicked(move |_| {
            if let Some(tile) = weak_tile.upgrade() {
                if tile.playback.is_playing() {
                    tile.playback.stop();
                } else {
                    tile.playback.play();
                    tile.watch_playback();
                }
                tile.update_play_button();
            }
        });
        let playback = Rc::clone(&tile.playback);
        mute.connect_toggled(move |button| {
            let muted = button.is_active();
            playback.set_muted(muted);
            button.set_icon_name(if muted {
                "audio-volume-muted-symbolic"
            } else {
                "audio-volume-high-symbolic"
            });
            button.set_tooltip_text(Some(if muted { "Unmute" } else { "Mute" }));
        });
        let playback = Rc::clone(&tile.playback);
        volume.connect_value_changed(move |volume| playback.set_volume(volume.value()));
        let weak = Rc::downgrade(self);
        let weak_tile = Rc::downgrade(&tile);
        configure.connect_clicked(move |_| {
            let (Some(library), Some(tile)) = (weak.upgrade(), weak_tile.upgrade()) else {
                return;
            };
            let Some(parent) = library.window.upgrade() else {
                return;
            };
            if !library.store.can_change() {
                library
                    .toasts
                    .add_toast(adw::Toast::new("Wait for the camera change to finish."));
                return;
            }
            let save_library = Rc::clone(&library);
            let remove_library = Rc::clone(&library);
            settings::open(
                &parent,
                tile.source.borrow().clone(),
                move |source| save_library.save_source(source),
                move |id| remove_library.remove_source(id),
            );
        });
        let gesture = gtk::GestureClick::new();
        let weak = Rc::downgrade(self);
        let weak_tile = Rc::downgrade(&tile);
        gesture.connect_released(move |_, _, _, _| {
            let (Some(library), Some(tile)) = (weak.upgrade(), weak_tile.upgrade()) else {
                return;
            };
            library.open_feed(&tile);
        });
        video.add_controller(gesture);
        tile
    }

    fn update_tile(self: &Rc<Self>, tile: &Rc<Tile>, source: &Source) {
        tile.widget.set_ratio(source_ratio(source));
        if source.invalid_address {
            tile.title
                .set_text(&format!("{} — Invalid address", source.name));
            tile.title.set_tooltip_text(Some(
                "The saved camera address is not valid. Open Camera Settings to correct it or remove the camera.",
            ));
        } else if source.needs_credentials {
            tile.title
                .set_text(&format!("{} — Password needed", source.name));
            tile.title.set_tooltip_text(Some(
                "The saved password is missing from GNOME Keyring. Open Camera Settings to enter it or remove the camera.",
            ));
        } else {
            tile.title.set_text(&source.name);
            tile.title.set_tooltip_text(None);
        }
        while let Some(child) = tile.choices.first_child() {
            tile.choices.remove(&child);
        }
        for available in &source.profiles {
            let selected = source.selected_profile.as_deref() == Some(available.token.as_str());
            let label = format!(
                "{}  {}",
                if selected { "✓" } else { " " },
                Source::profile_label(available)
            );
            let choice = gtk::Button::with_label(&label);
            choice.add_css_class("flat");
            let weak = Rc::downgrade(self);
            let weak_tile = Rc::downgrade(tile);
            let token = available.token.clone();
            choice.connect_clicked(move |_| {
                if selected {
                    return;
                }
                let (Some(library), Some(tile)) = (weak.upgrade(), weak_tile.upgrade()) else {
                    return;
                };
                let mut camera = tile.source.borrow().clone();
                camera.selected_profile = Some(token.clone());
                let rx = library.save_source(camera);
                let weak = Rc::downgrade(&library);
                await_store(rx, move |result| {
                    if let (Err(error), Some(library)) = (result, weak.upgrade()) {
                        library.toasts.add_toast(adw::Toast::new(&error));
                    }
                });
            });
            tile.choices.append(&choice);
        }
        if source.profiles.is_empty() {
            tile.choices
                .append(&gtk::Label::new(Some("No profiles available")));
        }
    }

    fn open_feed(self: &Rc<Self>, tile: &Rc<Tile>) {
        let Some(parent) = self.window.upgrade() else {
            return;
        };
        if self.shutting_down.get() {
            return;
        }
        self.deactivate_ptz();
        if tile.open_feeds.get() == 0 {
            tile.resume.set(tile.playback.is_playing());
            tile.playback.stop();
            tile.update_play_button();
            tile.play.set_sensitive(false);
        }
        tile.open_feeds.set(tile.open_feeds.get() + 1);
        let camera = tile.source.borrow().clone();
        let weak = Rc::downgrade(self);
        let id = camera.id;
        let feed = feed::open(&parent, camera.clone(), move |token: String| {
            let Some(library) = weak.upgrade() else {
                return;
            };
            let Some(mut source) = library
                .sources
                .borrow()
                .iter()
                .find(|source| source.id == id)
                .cloned()
            else {
                library
                    .toasts
                    .add_toast(adw::Toast::new("This camera is no longer in the library."));
                return;
            };
            source.selected_profile = Some(token);
            let rx = library.save_source(source);
            let weak = Rc::downgrade(&library);
            await_store(rx, move |result| {
                if let (Err(error), Some(library)) = (result, weak.upgrade()) {
                    library.toasts.add_toast(adw::Toast::new(&error));
                }
            });
        });
        let id = camera.id;
        let weak = Rc::downgrade(self);
        let weak_tile = Rc::downgrade(tile);
        let closed = Cell::new(false);
        let restore = Rc::new(move || {
            if closed.replace(true) {
                return;
            }
            if let (Some(library), Some(tile)) = (weak.upgrade(), weak_tile.upgrade()) {
                let remaining = tile.open_feeds.get().saturating_sub(1);
                tile.open_feeds.set(remaining);
                if remaining == 0 {
                    tile.play.set_sensitive(true);
                    let present = library
                        .tiles
                        .borrow()
                        .get(&id)
                        .is_some_and(|current| Rc::ptr_eq(current, &tile));
                    if tile.resume.replace(false) && present && !library.shutting_down.get() {
                        tile.playback.play();
                        tile.watch_playback();
                    }
                    tile.update_play_button();
                }
            }
        });
        let on_close = Rc::clone(&restore);
        feed.connect_close_request(move |_| {
            on_close();
            glib::Propagation::Proceed
        });
        feed.connect_hide(move |_| restore());
        let mut feeds = self.feeds.borrow_mut();
        let windows = feeds.entry(camera.id).or_default();
        windows.retain(|window| window.upgrade().is_some());
        windows.push(feed.downgrade());
    }

    fn apply_loaded(self: &Rc<Self>, sources: Vec<Source>) {
        let loaded_next = sources
            .iter()
            .map(|source| source.id)
            .max()
            .unwrap_or(0)
            .checked_add(1);
        self.next_id.set(match (self.next_id.get(), loaded_next) {
            (Some(current), Some(loaded)) => Some(current.max(loaded)),
            _ => None,
        });
        {
            let previous = self.sources.borrow();
            self.feeds.borrow_mut().retain(|id, windows| {
                let Some(source) = sources.iter().find(|source| source.id == *id) else {
                    if let Some(tile) = self.tiles.borrow().get(id) {
                        tile.resume.set(false);
                    }
                    for window in windows.iter().filter_map(|window| window.upgrade()) {
                        window.close();
                    }
                    return false;
                };
                if previous
                    .iter()
                    .find(|old| old.id == *id)
                    .is_none_or(|old| !same_source(old, source))
                {
                    windows.retain(|window| {
                        if let Some(window) = window.upgrade() {
                            feed::change_profile(&window, source.clone());
                            true
                        } else {
                            false
                        }
                    });
                }
                true
            });
        }
        *self.sources.borrow_mut() = sources;
        self.empty_add.set_sensitive(true);
        if let Some(button) = self.header_add.upgrade() {
            button.set_sensitive(true);
        }
        self.refresh();
    }

    /// Shows the loading page while the library loads. Used only while the grid
    /// is not usable; a failed change reloads through the store instead.
    pub(crate) fn load(self: &Rc<Self>, done: impl FnOnce(StoreResult<()>) + 'static) {
        if self.store.is_loading() {
            done(Err(
                "Camera library is already loading. Try again.".to_owned()
            ));
            return;
        }
        // Nothing may keep streaming or recording behind the loading page.
        let tiles: Vec<_> = self
            .tiles
            .borrow_mut()
            .drain()
            .map(|(_, tile)| tile)
            .collect();
        for tile in tiles {
            self.close_tile(&tile);
        }
        self.stack.set_visible_child_name("loading");
        self.empty_add.set_sensitive(false);
        if let Some(button) = self.header_add.upgrade() {
            button.set_sensitive(false);
            button.set_visible(false);
        }
        self.load_retry.set_sensitive(false);
        self.load_status.set_text("Loading camera library…");
        let library = Rc::clone(self);
        self.store.load(move |result| match result {
            Ok(sources) => {
                library.apply_loaded(sources);
                done(Ok(()));
            }
            Err(error) => {
                library.load_status.set_text(&error);
                library.load_retry.set_sensitive(true);
                done(Err(error));
            }
        });
    }

    /// Saves a change through the store. If it fails, the library reloads
    /// without leaving the grid, in case the store committed part of it.
    fn mutate(
        self: &Rc<Self>,
        make_request: impl FnOnce(mpsc::Sender<StoreResult<()>>) -> StoreRequest,
        success: impl FnOnce(&Rc<Self>) + 'static,
    ) -> mpsc::Receiver<StoreResult<()>> {
        let saved = Rc::clone(self);
        let reloaded = Rc::clone(self);
        self.store.change(
            make_request,
            move || success(&saved),
            move |sources| reloaded.apply_loaded(sources),
        )
    }

    pub(crate) fn insert_source(
        self: &Rc<Self>,
        source: Source,
    ) -> mpsc::Receiver<StoreResult<()>> {
        let saved = source.clone();
        self.mutate(
            move |tx| StoreRequest::Insert(source, tx),
            move |library| {
                library.sources.borrow_mut().push(saved);
                library.refresh();
            },
        )
    }

    pub(crate) fn save_source(self: &Rc<Self>, source: Source) -> mpsc::Receiver<StoreResult<()>> {
        if !self
            .sources
            .borrow()
            .iter()
            .any(|item| item.id == source.id)
        {
            return failed_operation(
                "This camera is no longer in the library. Close settings and check the library.",
            );
        }
        let mut saved = source.clone();
        // The store validates the address before saving, so a saved source has
        // a valid one.
        saved.invalid_address = false;
        self.mutate(
            move |tx| StoreRequest::Update(source, tx),
            move |library| {
                if let Some(current) = library
                    .sources
                    .borrow_mut()
                    .iter_mut()
                    .find(|item| item.id == saved.id)
                {
                    *current = saved.clone();
                }
                if let Some(windows) = library.feeds.borrow_mut().get_mut(&saved.id) {
                    windows.retain(|window| {
                        if let Some(window) = window.upgrade() {
                            feed::change_profile(&window, saved.clone());
                            true
                        } else {
                            false
                        }
                    });
                }
                library.refresh();
            },
        )
    }

    pub(crate) fn remove_source(self: &Rc<Self>, id: u64) -> mpsc::Receiver<StoreResult<()>> {
        if !self.sources.borrow().iter().any(|item| item.id == id) {
            return failed_operation(
                "This camera is no longer in the library. Close settings and check the library.",
            );
        }
        self.mutate(
            move |tx| StoreRequest::Remove(id, tx),
            move |library| {
                library
                    .sources
                    .borrow_mut()
                    .retain(|source| source.id != id);
                if let Some(tile) = library.tiles.borrow().get(&id) {
                    tile.resume.set(false);
                }
                if let Some(windows) = library.feeds.borrow_mut().remove(&id) {
                    for window in windows {
                        if let Some(window) = window.upgrade() {
                            window.close();
                        }
                    }
                }
                library.refresh();
            },
        )
    }
}
