//! The camera sidebar: an "All Cameras" row and one row per camera beside the
//! grid, which a header button and `F9` show and hide.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use adw::gtk;
use adw::prelude::*;
use viewer_core::storage::Source;

/// The window width below which the sidebar floats over the grid instead of
/// pushing it aside.
pub(crate) const OVERLAY_BELOW: i32 = 640;

/// How long after the window first shows its width still counts as its first.
const SETTLE: Duration = Duration::from_millis(500);

/// The width of the sidebar when it is open.
const WIDTH: i32 = 240;

/// The stack page on which the sidebar can show: the camera grid.
const GRID_PAGE: &str = "sources";

/// One camera in the sidebar.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Row {
    id: u64,
    title: String,
}

/// What the sidebar calls a camera: its name, or its address when the name is
/// blank.
fn row_title(name: &str, address: &str) -> String {
    let name = name.trim();
    if name.is_empty() {
        address.trim().to_owned()
    } else {
        name.to_owned()
    }
}

fn rows(sources: &[Source]) -> Vec<Row> {
    sources
        .iter()
        .map(|source| Row {
            id: source.id,
            title: row_title(&source.name, &source.address),
        })
        .collect()
}

/// The list row that stands for a click on `index`: `None` for All Cameras,
/// which is first, and the camera for the rows after it.
fn camera_at(rows: &[Row], index: usize) -> Option<u64> {
    rows.get(index.checked_sub(1)?).map(|row| row.id)
}

/// Whether the sidebar is on screen.
///
/// `open` is whether it is expanded. It changes when the user toggles the
/// sidebar and when a floating sidebar closes itself, but not when the sidebar
/// cannot show: only the grid page has a sidebar, and its absence is not a
/// choice, so the sidebar comes back as it was.
#[derive(Debug)]
struct Visibility {
    open: bool,
    /// The page on screen has a sidebar.
    available: bool,
    /// The window is narrow, so the sidebar floats over the grid.
    overlay: bool,
}

impl Visibility {
    fn new(open: bool) -> Self {
        Self {
            open,
            available: false,
            overlay: false,
        }
    }

    fn shown(&self) -> bool {
        self.open && self.available
    }

    /// The user toggles the sidebar. Returns whether it is now open, which is
    /// the user's choice to remember, or `None` when there is no sidebar to
    /// toggle.
    fn toggle(&mut self) -> Option<bool> {
        if !self.available {
            return None;
        }
        self.open = !self.open;
        Some(self.open)
    }

    /// The sidebar widget opened or closed by itself, as a floating sidebar
    /// does for Esc or a click outside it. It is not the user's choice.
    fn widget_changed(&mut self, shown: bool) {
        if self.available {
            self.open = shown;
        }
    }

    /// A camera was picked: a floating sidebar gets out of the way.
    fn picked(&mut self) {
        if self.overlay {
            self.open = false;
        }
    }

    fn set_available(&mut self, available: bool) {
        self.available = available;
    }

    /// The window got narrow or wide. A window that starts narrow starts with
    /// the sidebar closed; one that is resized keeps the sidebar as it is.
    fn set_overlay(&mut self, overlay: bool, starting: bool) {
        self.overlay = overlay;
        if overlay && starting {
            self.open = false;
        }
    }
}

/// The file that remembers whether the sidebar is expanded, in the user's
/// configuration folder.
fn preference_file() -> PathBuf {
    adw::glib::user_config_dir()
        .join("onvif-viewer")
        .join("sidebar")
}

fn parse_preference(text: &str) -> bool {
    text.trim() != "collapsed"
}

fn format_preference(open: bool) -> &'static str {
    if open { "expanded\n" } else { "collapsed\n" }
}

fn load_preference() -> bool {
    std::fs::read_to_string(preference_file()).map_or(true, |text| parse_preference(&text))
}

/// Remembers the choice. A failure only loses the choice, so it is ignored.
fn save_preference(open: bool) {
    let file = preference_file();
    if let Some(folder) = file.parent() {
        let _ = std::fs::create_dir_all(folder);
    }
    let _ = std::fs::write(file, format_preference(open));
}

pub(crate) struct Sidebar {
    /// Holds the sidebar and the page beside it.
    pub(crate) split: adw::OverlaySplitView,
    /// Shows and hides the sidebar; goes in the header bar.
    pub(crate) toggle: gtk::ToggleButton,
    list: gtk::ListBox,
    all_cameras: gtk::ListBoxRow,
    rows: RefCell<Vec<Row>>,
    visibility: RefCell<Visibility>,
    /// The window has been on screen long enough that a change of its width
    /// is the user resizing it, not its first size.
    settled: Cell<bool>,
    /// The window just crossed the width at which the sidebar starts or stops
    /// floating.
    resizing: Cell<bool>,
}

impl Sidebar {
    pub(crate) fn new() -> Rc<Self> {
        let list = gtk::ListBox::new();
        list.add_css_class("navigation-sidebar");
        list.set_selection_mode(gtk::SelectionMode::Single);
        let all_cameras = gtk::ListBoxRow::new();
        all_cameras.set_child(Some(&row_label("All Cameras")));
        list.append(&all_cameras);
        list.select_row(Some(&all_cameras));
        let scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&list)
            .build();
        let split = adw::OverlaySplitView::new();
        split.set_min_sidebar_width(f64::from(WIDTH));
        split.set_max_sidebar_width(f64::from(WIDTH));
        split.set_enable_show_gesture(false);
        split.set_enable_hide_gesture(false);
        split.set_sidebar(Some(&scroll));
        let toggle = gtk::ToggleButton::builder()
            .icon_name("sidebar-show-symbolic")
            .build();
        let open = load_preference();
        let sidebar = Rc::new(Self {
            split,
            toggle,
            list,
            all_cameras,
            rows: RefCell::new(Vec::new()),
            visibility: RefCell::new(Visibility::new(open)),
            settled: Cell::new(false),
            resizing: Cell::new(false),
        });
        let weak = Rc::downgrade(&sidebar);
        sidebar.split.connect_map(move |_| {
            if let Some(sidebar) = weak.upgrade() {
                sidebar.apply();
                let weak = Rc::downgrade(&sidebar);
                adw::glib::timeout_add_local_once(SETTLE, move || {
                    if let Some(sidebar) = weak.upgrade() {
                        sidebar.settled.set(true);
                    }
                });
            }
        });
        let weak = Rc::downgrade(&sidebar);
        sidebar.toggle.connect_clicked(move |_| {
            if let Some(sidebar) = weak.upgrade() {
                sidebar.toggle();
            }
        });
        let weak = Rc::downgrade(&sidebar);
        sidebar.split.connect_show_sidebar_notify(move |split| {
            if let Some(sidebar) = weak.upgrade()
                && !sidebar.resizing.get()
                && split.shows_sidebar() != sidebar.visibility.borrow().shown()
            {
                sidebar
                    .visibility
                    .borrow_mut()
                    .widget_changed(split.shows_sidebar());
                sidebar.apply();
            }
        });
        let weak = Rc::downgrade(&sidebar);
        sidebar.split.connect_collapsed_notify(move |split| {
            if let Some(sidebar) = weak.upgrade() {
                sidebar
                    .visibility
                    .borrow_mut()
                    .set_overlay(split.is_collapsed(), !sidebar.settled.get());
                // The split view opens or closes the sidebar itself as the
                // window crosses the width, and not always before this
                // runs. That is not the user's doing, so put the sidebar
                // back as it was once it is done.
                sidebar.resizing.set(true);
                sidebar.apply();
                let weak = Rc::downgrade(&sidebar);
                adw::glib::idle_add_local_once(move || {
                    if let Some(sidebar) = weak.upgrade() {
                        sidebar.resizing.set(false);
                        sidebar.apply();
                    }
                });
            }
        });
        sidebar
    }

    /// Shows or hides the sidebar for the user, and remembers the choice.
    /// Does nothing on a page without a sidebar.
    pub(crate) fn toggle(&self) {
        let choice = self.visibility.borrow_mut().toggle();
        if let Some(open) = choice {
            save_preference(open);
        }
        self.apply();
    }

    /// Calls `select` with a camera's id when the user picks it in the list.
    pub(crate) fn connect_select(self: &Rc<Self>, select: impl Fn(u64) + 'static) {
        let weak = Rc::downgrade(self);
        self.list.connect_row_activated(move |_, row| {
            let Some(sidebar) = weak.upgrade() else {
                return;
            };
            // Only All Cameras is highlighted: no camera is expanded while
            // the sidebar is on screen.
            sidebar.list.select_row(Some(&sidebar.all_cameras));
            let camera = usize::try_from(row.index())
                .ok()
                .and_then(|index| camera_at(&sidebar.rows.borrow(), index));
            sidebar.visibility.borrow_mut().picked();
            sidebar.apply();
            if let Some(id) = camera {
                select(id);
            }
        });
    }

    /// Lists the library's cameras, in order, after All Cameras.
    pub(crate) fn set_cameras(&self, sources: &[Source]) {
        let rows = rows(sources);
        if *self.rows.borrow() == rows {
            return;
        }
        while let Some(row) = self.all_cameras.next_sibling() {
            self.list.remove(&row);
        }
        for row in &rows {
            let label = row_label(&row.title);
            label.set_tooltip_text(Some(&row.title));
            self.list.append(&label);
        }
        *self.rows.borrow_mut() = rows;
    }

    /// Tells the sidebar which page is on screen: it shows on the grid only.
    pub(crate) fn set_page(&self, page: Option<&str>) {
        self.visibility
            .borrow_mut()
            .set_available(page == Some(GRID_PAGE));
        self.apply();
    }

    /// Puts the widgets in the state the sidebar is in.
    fn apply(&self) {
        let (shown, available) = {
            let visibility = self.visibility.borrow();
            (visibility.shown(), visibility.available)
        };
        let focus_inside = self
            .split
            .root()
            .and_then(|root| root.focus())
            .is_some_and(|focus| {
                self.split
                    .sidebar()
                    .is_some_and(|sidebar| focus == sidebar || focus.is_ancestor(&sidebar))
            });
        // Before the window has a size the split view cannot lay out the
        // sidebar, so it is brought up to date once the window is on screen.
        if self.split.is_mapped() && self.split.shows_sidebar() != shown {
            self.split.set_show_sidebar(shown);
        }
        self.toggle.set_active(shown);
        self.toggle.set_sensitive(available);
        self.toggle.set_tooltip_text(Some(if shown {
            "Hide Sidebar"
        } else {
            "Show Sidebar"
        }));
        // A hidden sidebar must not keep the keyboard.
        if !shown
            && focus_inside
            && let Some(content) = self.split.content()
        {
            content.child_focus(gtk::DirectionType::TabForward);
        }
    }
}

fn row_label(title: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(title));
    label.set_xalign(0.0);
    label.set_ellipsize(adw::gtk::pango::EllipsizeMode::End);
    label.set_margin_top(6);
    label.set_margin_bottom(6);
    label
}

#[cfg(test)]
mod tests {
    use super::{Row, Visibility, camera_at, format_preference, parse_preference, row_title};

    fn available(open: bool) -> Visibility {
        let mut visibility = Visibility::new(open);
        visibility.set_available(true);
        visibility
    }

    #[test]
    fn a_camera_is_listed_by_its_name() {
        assert_eq!(row_title("  Front door ", "192.168.1.10"), "Front door");
    }

    #[test]
    fn a_camera_without_a_name_is_listed_by_its_address() {
        assert_eq!(row_title("  ", " 192.168.1.10 "), "192.168.1.10");
    }

    #[test]
    fn the_first_row_is_all_cameras_and_the_rest_are_cameras_in_order() {
        let rows = [
            Row {
                id: 7,
                title: "A".into(),
            },
            Row {
                id: 3,
                title: "B".into(),
            },
        ];
        assert_eq!(camera_at(&rows, 0), None);
        assert_eq!(camera_at(&rows, 1), Some(7));
        assert_eq!(camera_at(&rows, 2), Some(3));
        assert_eq!(camera_at(&rows, 3), None);
    }

    #[test]
    fn the_preference_is_expanded_unless_it_says_collapsed() {
        assert!(parse_preference(""));
        assert!(parse_preference("expanded\n"));
        assert!(parse_preference("anything"));
        assert!(!parse_preference("collapsed\n"));
        for open in [true, false] {
            assert_eq!(parse_preference(format_preference(open)), open);
        }
    }

    #[test]
    fn there_is_no_sidebar_off_the_grid_page() {
        let mut visibility = Visibility::new(true);
        assert!(!visibility.shown());
        assert_eq!(visibility.toggle(), None);
        visibility.set_available(true);
        assert!(visibility.shown());
    }

    #[test]
    fn toggling_returns_the_choice_to_remember() {
        let mut visibility = available(true);
        assert_eq!(visibility.toggle(), Some(false));
        assert!(!visibility.shown());
        assert_eq!(visibility.toggle(), Some(true));
        assert!(visibility.shown());
    }

    #[test]
    fn leaving_the_grid_page_brings_the_sidebar_back_as_it_was() {
        let mut visibility = available(true);
        visibility.set_available(false);
        visibility.widget_changed(false);
        visibility.set_available(true);
        assert!(visibility.shown());

        let mut visibility = available(false);
        visibility.set_available(false);
        visibility.set_available(true);
        assert!(!visibility.shown());
    }

    #[test]
    fn a_floating_sidebar_closes_when_a_camera_is_picked() {
        let mut visibility = available(true);
        visibility.set_overlay(true, false);
        visibility.picked();
        assert!(!visibility.shown());
    }

    #[test]
    fn a_pushing_sidebar_stays_when_a_camera_is_picked() {
        let mut visibility = available(true);
        visibility.picked();
        assert!(visibility.shown());
    }

    #[test]
    fn a_floating_sidebar_closing_itself_follows_the_widget() {
        let mut visibility = available(true);
        visibility.set_overlay(true, false);
        visibility.widget_changed(false);
        assert!(!visibility.shown());
    }

    #[test]
    fn a_window_that_starts_narrow_starts_with_the_sidebar_closed() {
        let mut visibility = available(true);
        visibility.set_overlay(true, true);
        assert!(!visibility.shown());
    }

    #[test]
    fn resizing_across_the_threshold_keeps_the_sidebar_as_it_is() {
        let mut visibility = available(true);
        visibility.set_overlay(true, false);
        assert!(visibility.shown());
        visibility.set_overlay(false, false);
        assert!(visibility.shown());
    }
}
