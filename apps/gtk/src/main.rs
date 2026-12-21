mod add_camera;
mod capture;
mod feed;
mod full_screen;
mod grid_layout;
mod grid_playback;
mod keyring_secrets;
mod library;
mod library_store;
mod ptz;
mod recorder;
mod settings;
mod sidebar;
mod stream;
#[cfg(test)]
mod testing;
#[cfg(feature = "lan-viewer")]
mod web_settings;
mod zoom;
mod zoom_view;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use add_camera::add_camera;
use adw::glib;
use adw::gtk;
use adw::prelude::*;
use adw::{Application, ApplicationWindow};
use grid_layout::{GRID_MARGIN, GRID_SPACING};
use keyring_secrets::KeyringSecrets;
use library::Library;
use library_store::{LibraryStore, start_store_worker};
use sidebar::Sidebar;
use viewer_core::storage::PersistentStore;

const APP_ID: &str = "io.github.onvif_viewer.OnvifViewer";

fn main() -> glib::ExitCode {
    let app = Application::builder().application_id(APP_ID).build();
    app.connect_activate(build_ui);
    app.run()
}

fn build_ui(app: &Application) {
    let css = gtk::CssProvider::new();
    css.load_from_data(include_str!("style.css"));
    if let Some(display) = gtk::gdk::Display::default() {
        gtk::style_context_add_provider_for_display(
            &display,
            &css,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
    let empty = adw::StatusPage::builder()
        .icon_name("camera-web-symbolic")
        .title("No Cameras")
        .description("Add a camera to start viewing its video.")
        .build();
    let empty_add = gtk::Button::with_label("Add Camera");
    empty_add.add_css_class("suggested-action");
    empty_add.add_css_class("pill");
    empty_add.set_halign(gtk::Align::Center);
    empty.set_child(Some(&empty_add));
    empty_add.set_sensitive(false);

    let load_status = gtk::Label::new(Some("Loading camera library…"));
    load_status.set_wrap(true);
    load_status.set_max_width_chars(65);
    let load_retry = gtk::Button::with_label("Retry");
    load_retry.set_halign(gtk::Align::Center);
    let load_body = gtk::Box::new(gtk::Orientation::Vertical, 12);
    load_body.set_valign(gtk::Align::Center);
    load_body.set_halign(gtk::Align::Center);
    load_body.set_margin_start(24);
    load_body.set_margin_end(24);
    load_body.append(&load_status);
    load_body.append(&load_retry);

    let grid = gtk::FlowBox::new();
    grid.set_selection_mode(gtk::SelectionMode::None);
    grid.set_homogeneous(true);
    grid.set_max_children_per_line(4);
    grid.set_column_spacing(GRID_SPACING as u32);
    grid.set_row_spacing(GRID_SPACING as u32);
    grid.set_margin_top(GRID_MARGIN);
    grid.set_margin_bottom(GRID_MARGIN);
    grid.set_margin_start(GRID_MARGIN);
    grid.set_margin_end(GRID_MARGIN);
    grid.set_hexpand(true);
    grid.set_valign(gtk::Align::Start);
    let grid_wrapper = gtk::Box::new(gtk::Orientation::Vertical, 0);
    grid_wrapper.set_halign(gtk::Align::Center);
    grid_wrapper.set_valign(gtk::Align::Start);
    grid_wrapper.append(&grid);
    let scroll = gtk::ScrolledWindow::builder().child(&grid_wrapper).build();
    let stack = gtk::Stack::new();
    stack.add_named(&load_body, Some("loading"));
    stack.set_visible_child_name("loading");
    stack.add_named(&empty, Some("empty"));
    stack.add_named(&scroll, Some("sources"));
    let add = gtk::Button::with_label("Add Camera");
    add.set_visible(false);
    add.set_sensitive(false);
    let sidebar = Sidebar::new();
    let weak = Rc::downgrade(&sidebar);
    stack.connect_visible_child_name_notify(move |stack| {
        if let Some(sidebar) = weak.upgrade() {
            sidebar.set_page(stack.visible_child_name().as_deref());
        }
    });
    sidebar.set_page(stack.visible_child_name().as_deref());
    let header = adw::HeaderBar::new();
    header.pack_start(&sidebar.toggle);
    header.pack_start(&add);
    let menu = gtk::gio::Menu::new();
    #[cfg(feature = "lan-viewer")]
    menu.append(Some("LAN Web Viewer"), Some("win.web-viewer"));
    menu.append(Some("About ONVIF Viewer"), Some("win.about"));
    let menu_button = gtk::MenuButton::builder()
        .icon_name("open-menu-symbolic")
        .menu_model(&menu)
        .tooltip_text("Main Menu")
        .build();
    header.pack_end(&menu_button);
    let layout = adw::ToolbarView::new();
    layout.add_top_bar(&header);
    let toasts = adw::ToastOverlay::new();
    toasts.set_child(Some(&stack));
    sidebar.split.set_content(Some(&toasts));
    layout.set_content(Some(&sidebar.split));
    let window = ApplicationWindow::builder()
        .application(app)
        .title("ONVIF Viewer")
        .default_width(900)
        .default_height(600)
        .content(&layout)
        .build();
    // A narrow window floats the sidebar over the grid.
    let narrow = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
        adw::BreakpointConditionLengthType::MaxWidth,
        f64::from(sidebar::OVERLAY_BELOW - 1),
        adw::LengthUnit::Px,
    ));
    narrow.add_setter(&sidebar.split, "collapsed", Some(&true.to_value()));
    window.add_breakpoint(narrow);
    let about = gtk::gio::SimpleAction::new("about", None);
    let parent = window.downgrade();
    about.connect_activate(move |_, _| {
        if let Some(parent) = parent.upgrade() {
            let dialog = adw::AboutWindow::builder()
                .transient_for(&parent)
                .application_name("ONVIF Viewer")
                .application_icon("camera-web-symbolic")
                .version(env!("CARGO_PKG_VERSION"))
                .comments("View ONVIF camera streams.")
                .build();
            dialog.present();
        }
    });
    window.add_action(&about);
    let toggle_sidebar = gtk::gio::SimpleAction::new("toggle-sidebar", None);
    let weak = Rc::downgrade(&sidebar);
    toggle_sidebar.connect_activate(move |_, _| {
        if let Some(sidebar) = weak.upgrade() {
            sidebar.toggle();
        }
    });
    window.add_action(&toggle_sidebar);
    app.set_accels_for_action("win.toggle-sidebar", &["F9"]);
    #[cfg(feature = "lan-viewer")]
    let (web, web_startup) = web_server::controller::Controller::start(Box::new(KeyringSecrets));
    let library = Rc::new(Library {
        window: window.downgrade(),
        layout: layout.clone(),
        stack,
        grid,
        grid_wrapper,
        scroll: scroll.clone(),
        layout_pending: Cell::new(false),
        layout_size: Cell::new((0, 0)),
        toasts,
        sidebar: Rc::clone(&sidebar),
        header_add: add.downgrade(),
        #[cfg(feature = "lan-viewer")]
        web,
        store: LibraryStore::new(
            start_store_worker(|| PersistentStore::open(Box::new(KeyringSecrets))),
            library_store::spawner(),
        ),
        sources: RefCell::new(Vec::new()),
        feeds: RefCell::new(HashMap::new()),
        tiles: RefCell::new(HashMap::new()),
        full_screen: RefCell::new(None),
        unfullscreen_pending: Cell::new(false),
        shutting_down: Cell::new(false),
        next_id: Cell::new(Some(1)),
        load_status,
        load_retry: load_retry.clone(),
        empty_add: empty_add.clone(),
    });
    let weak = Rc::downgrade(&library);
    sidebar.connect_select(move |id| {
        if let Some(library) = weak.upgrade() {
            library.open_camera(id);
        }
    });
    #[cfg(feature = "lan-viewer")]
    {
        let weak = Rc::downgrade(&library);
        glib::spawn_future_local(async move {
            let result = web_startup
                .await
                .unwrap_or_else(|_| Err("Could not start LAN configuration worker.".into()));
            if let Err(error) = result
                && let Some(library) = weak.upgrade()
            {
                library
                    .toasts
                    .add_toast(adw::Toast::new(&format!("LAN viewer: {error}")));
            }
        });
        let web_action = gtk::gio::SimpleAction::new("web-viewer", None);
        let weak = Rc::downgrade(&library);
        web_action.connect_activate(move |_, _| {
            if let Some(library) = weak.upgrade()
                && let Some(parent) = library.window.upgrade()
            {
                let web = library.web.clone();
                web_settings::open(&parent, move |config| web.apply(config));
            }
        });
        window.add_action(&web_action);
    }
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let weak = Rc::downgrade(&library);
    keys.connect_key_pressed(move |_, key, _, modifiers| {
        if weak
            .upgrade()
            .is_some_and(|library| library.handle_key_press(key, modifiers))
        {
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    let weak = Rc::downgrade(&library);
    keys.connect_key_released(move |_, key, _, _| {
        if let Some(library) = weak.upgrade() {
            library.handle_key_release(key);
        }
    });
    window.add_controller(keys);
    let weak = Rc::downgrade(&library);
    window.connect_is_active_notify(move |window| {
        if !window.is_active()
            && let Some(library) = weak.upgrade()
        {
            library.deactivate_ptz();
        }
    });
    let weak = Rc::downgrade(&library);
    window.connect_focus_widget_notify(move |window| {
        if let Some(library) = weak.upgrade()
            && !library.in_full_screen()
            && !library.grid_has_key_focus(window)
        {
            library.deactivate_ptz();
        }
    });
    for adjustment in [scroll.hadjustment(), scroll.vadjustment()] {
        let weak = Rc::downgrade(&library);
        adjustment.connect_changed(move |_| {
            if let Some(library) = weak.upgrade() {
                library.queue_grid_layout();
            }
        });
        let weak = Rc::downgrade(&library);
        adjustment.connect_value_changed(move |_| {
            if let Some(library) = weak.upgrade() {
                library.update_visibility();
            }
        });
    }
    let weak = Rc::downgrade(&library);
    window.connect_fullscreened_notify(move |_| {
        if let Some(library) = weak.upgrade() {
            library.window_full_screen_changed();
        }
    });
    let weak = Rc::downgrade(&library);
    window.connect_realize(move |window| {
        let Some(toplevel) = window.surface().and_downcast::<gtk::gdk::Toplevel>() else {
            return;
        };
        let weak = weak.clone();
        toplevel.connect_state_notify(move |_| {
            if let Some(library) = weak.upgrade() {
                library.update_visibility();
            }
        });
    });
    let weak = Rc::downgrade(&library);
    window.connect_close_request(move |_| {
        if let Some(library) = weak.upgrade() {
            library.shutdown();
        }
        glib::Propagation::Proceed
    });
    let strong = Rc::clone(&library);
    add.connect_clicked(move |_| add_camera(&strong));
    let weak = Rc::downgrade(&library);
    empty_add.connect_clicked(move |_| {
        if let Some(library) = weak.upgrade() {
            add_camera(&library);
        }
    });
    let weak = Rc::downgrade(&library);
    load_retry.connect_clicked(move |_| {
        if let Some(library) = weak.upgrade() {
            library.load(|_| {});
        }
    });
    library.load(|_| {});
    window.present();
}
