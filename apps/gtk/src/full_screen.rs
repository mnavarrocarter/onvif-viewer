//! The rules of the full screen view that need no widgets: which grid page
//! shows, which tiles are out of view, and how the view follows its window.

/// The name of the stack page that holds the full screen view.
pub(crate) const PAGE: &str = "full-screen";

/// The stack page the library shows when no camera is full screen.
pub(crate) fn library_page(empty: bool) -> &'static str {
    if empty { "empty" } else { "sources" }
}

/// Whether a grid tile is out of view. Every tile is while a camera is full
/// screen, since the grid is not on screen.
pub(crate) fn tile_hidden(window_hidden: bool, full_screen: bool, in_view: bool) -> bool {
    window_hidden || full_screen || !in_view
}

/// How the full screen view relates to the state of its window.
#[derive(Debug)]
pub(crate) struct WindowMode {
    /// The window went full screen because of the view, so leaving the view
    /// restores it.
    restore_window: bool,
    /// The window has been full screen since the view opened.
    entered: bool,
}

impl WindowMode {
    /// The mode for a view opened while the window is, or is not, full screen.
    pub(crate) fn new(window_was_full_screen: bool) -> Self {
        Self {
            restore_window: !window_was_full_screen,
            entered: window_was_full_screen,
        }
    }

    /// Whether leaving the view takes the window out of full screen.
    pub(crate) fn restore_window(&self) -> bool {
        self.restore_window
    }

    /// Follows a change of the window's full screen state. Returns whether
    /// the view should close: the user took the window out of full screen
    /// some other way. A window that has not become full screen yet does not
    /// close the view.
    pub(crate) fn window_changed(&mut self, is_full_screen: bool) -> bool {
        if is_full_screen {
            self.entered = true;
            false
        } else {
            self.entered
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{WindowMode, library_page, tile_hidden};

    #[test]
    fn library_page_follows_whether_there_are_cameras() {
        assert_eq!(library_page(true), "empty");
        assert_eq!(library_page(false), "sources");
    }

    #[test]
    fn every_tile_is_hidden_while_a_camera_is_full_screen() {
        assert!(!tile_hidden(false, false, true));
        assert!(tile_hidden(false, false, false));
        assert!(tile_hidden(true, false, true));
        assert!(tile_hidden(false, true, true));
    }

    #[test]
    fn leaving_restores_a_window_the_view_made_full_screen() {
        assert!(WindowMode::new(false).restore_window());
        assert!(!WindowMode::new(true).restore_window());
    }

    #[test]
    fn view_stays_open_until_the_window_becomes_full_screen() {
        let mut mode = WindowMode::new(false);
        assert!(!mode.window_changed(false));
        assert!(!mode.window_changed(true));
    }

    #[test]
    fn view_closes_when_the_window_leaves_full_screen() {
        let mut mode = WindowMode::new(false);
        mode.window_changed(true);
        assert!(mode.window_changed(false));
    }

    #[test]
    fn view_opened_in_a_full_screen_window_closes_when_it_leaves() {
        let mut mode = WindowMode::new(true);
        assert!(mode.window_changed(false));
    }
}
