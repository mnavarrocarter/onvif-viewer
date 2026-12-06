//! The Add Camera dialog: it connects to the camera to read its details and
//! profiles before saving it to the library.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::mpsc;
use std::time::Duration;

use adw::prelude::*;
use adw::{glib, gtk};
use tokio::sync::watch;

use crate::library::Library;
use crate::library_store::await_store;
use crate::settings;
use crate::storage::Source;

struct AddState {
    window: adw::Window,
    name: adw::EntryRow,
    address: adw::EntryRow,
    username: adw::EntryRow,
    password: adw::PasswordEntryRow,
    add: gtk::Button,
    status: gtk::Label,
    spinner: gtk::Spinner,
    cancel: RefCell<Option<watch::Sender<bool>>>,
    reserved_id: Cell<Option<u64>>,
    closed: Cell<bool>,
}

impl AddState {
    fn show_error(&self, message: &str) {
        self.cancel.borrow_mut().take();
        self.add.set_sensitive(true);
        self.address.set_sensitive(true);
        self.username.set_sensitive(true);
        self.password.set_sensitive(true);
        self.name.set_sensitive(true);
        self.spinner.stop();
        self.status.add_css_class("error");
        self.status.set_text(message);
    }
}

pub(crate) fn add_camera(library: &Rc<Library>) {
    let Some(parent) = library.window.upgrade() else {
        return;
    };
    let name = adw::EntryRow::builder().title("Name (Optional)").build();
    let address = adw::EntryRow::builder()
        .title("Device Service Address")
        .build();
    let username = adw::EntryRow::builder().title("Username").build();
    let password = adw::PasswordEntryRow::builder().title("Password").build();
    let group = adw::PreferencesGroup::new();
    group.set_description(Some(
        "Enter the camera’s ONVIF device service address, including its port.",
    ));
    group.add(&name);
    group.add(&address);
    group.add(&username);
    group.add(&password);
    let status = gtk::Label::new(None);
    status.set_wrap(true);
    status.set_xalign(0.0);
    status.add_css_class("error");
    let spinner = gtk::Spinner::new();
    let status_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    status_row.append(&spinner);
    status_row.append(&status);
    let body = gtk::Box::new(gtk::Orientation::Vertical, 18);
    body.set_margin_top(18);
    body.set_margin_bottom(18);
    body.set_margin_start(18);
    body.set_margin_end(18);
    body.append(&group);
    body.append(&status_row);
    let add = gtk::Button::with_label("Add");
    add.add_css_class("suggested-action");
    let header = adw::HeaderBar::new();
    header.pack_end(&add);
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&header);
    toolbar.set_content(Some(&body));
    let window = adw::Window::builder()
        .title("Add Camera")
        .transient_for(&parent)
        .destroy_with_parent(true)
        .modal(true)
        .default_width(440)
        .content(&toolbar)
        .build();
    let ui = Rc::new(AddState {
        window,
        name,
        address,
        username,
        password,
        add,
        status,
        spinner,
        cancel: RefCell::new(None),
        reserved_id: Cell::new(None),
        closed: Cell::new(false),
    });
    let weak = Rc::downgrade(&ui);
    ui.window.connect_destroy(move |_| {
        if let Some(ui) = weak.upgrade() {
            ui.closed.set(true);
            if let Some(cancel) = ui.cancel.borrow_mut().take() {
                let _ = cancel.send(true);
            }
        }
    });
    let weak = Rc::downgrade(&ui);
    let library = Rc::clone(library);
    ui.add.connect_clicked(move |_| {
        let Some(ui) = weak.upgrade() else { return };
        let address = ui.address.text().trim().to_owned();
        if address.is_empty() {
            ui.status.set_text("Enter the camera’s device service address.");
            return;
        }
        let name = ui.name.text().trim().to_owned();
        let username = ui.username.text().to_string();
        let password = ui.password.text().to_string();
        let (cancel, mut cancel_rx) = watch::channel(false);
        let (tx, rx) = mpsc::channel();
        let worker_address = address.clone();
        let worker_username = username.clone();
        let worker_password = password.clone();
        if std::thread::Builder::new().name("onvif-add-camera".into()).spawn(move || {
            let result = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(runtime) => runtime.block_on(async {
                    tokio::select! {
                        _ = cancel_rx.changed() => Err("Camera connection cancelled.".to_owned()),
                        result = onvif::connect(&worker_address, &worker_username, &worker_password) => {
                            result.map(|camera| {
                                let information = camera.information;
                                let device_name = format!("{} {}", information.manufacturer, information.model).trim().to_owned();
                                (device_name, information.model, information.serial_number, camera.profiles)
                            }).map_err(|error| settings::connection_error(&error).to_owned())
                        }
                    }
                }),
                Err(_) => Err("Could not initialize the camera connection.".to_owned()),
            };
            let _ = tx.send(result);
        }).is_err() {
            ui.status.set_text("Could not start the camera connection worker.");
            return;
        }
        *ui.cancel.borrow_mut() = Some(cancel);
        ui.add.set_sensitive(false);
        ui.address.set_sensitive(false);
        ui.username.set_sensitive(false);
        ui.password.set_sensitive(false);
        ui.name.set_sensitive(false);
        ui.status.remove_css_class("error");
        ui.status.set_text("Connecting to camera…");
        ui.spinner.start();
        let weak_ui = Rc::downgrade(&ui);
        let library = Rc::clone(&library);
        glib::timeout_add_local(Duration::from_millis(100), move || {
            let Some(ui) = weak_ui.upgrade() else { return glib::ControlFlow::Break };
            if ui.closed.get() { return glib::ControlFlow::Break; }
            match rx.try_recv() {
                Ok(Ok((device_name, model, serial, profiles))) => {
                    let id = if let Some(id) = ui.reserved_id.get() {
                        id
                    } else if let Some(id) = library.next_id.get() {
                        library.next_id.set(id.checked_add(1));
                        ui.reserved_id.set(Some(id));
                        id
                    } else {
                        ui.show_error("No more camera IDs are available.");
                        return glib::ControlFlow::Break;
                    };
                    ui.cancel.borrow_mut().take();
                    ui.status.set_text("Saving camera library…");
                    let source = Source {
                        id,
                        name: if name.is_empty() {
                            if device_name.is_empty() { "Camera".to_owned() } else { device_name }
                        } else { name.clone() },
                        address: address.clone(),
                        username: username.clone(),
                        password: password.clone(),
                        model: model.clone(),
                        serial: serial.clone(),
                        selected_profile: Source::default_profile(&profiles),
                        profiles: profiles.clone(),
                        needs_credentials: false,
                        invalid_address: false,
                    };
                    let exists = library.sources.borrow().iter().any(|item| item.id == id);
                    let result = if exists {
                        library.save_source(source)
                    } else {
                        library.insert_source(source)
                    };
                    let weak_ui = Rc::downgrade(&ui);
                    await_store(result, move |outcome| {
                        let Some(ui) = weak_ui.upgrade() else { return };
                        if ui.closed.get() { return; }
                        match outcome {
                            Ok(()) => ui.window.close(),
                            Err(error) => ui.show_error(&error),
                        }
                    });
                    glib::ControlFlow::Break
                }
                Ok(Err(error)) => {
                    ui.show_error(&error);
                    glib::ControlFlow::Break
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    ui.show_error("Camera connection ended unexpectedly. Try again.");
                    glib::ControlFlow::Break
                }
                Err(mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
            }
        });
    });
    // The timeout owns the dialog while it is open; closing always stops it.
    let keep_alive = Rc::clone(&ui);
    glib::timeout_add_local(Duration::from_millis(100), move || {
        if keep_alive.closed.get() {
            glib::ControlFlow::Break
        } else {
            glib::ControlFlow::Continue
        }
    });
    ui.window.present();
}
