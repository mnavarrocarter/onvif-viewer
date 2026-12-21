//! The digital zoom model of a video surface: how far the picture is
//! magnified and which part of the frame shows. Everything here is plain
//! arithmetic on normalised frame coordinates, with no GTK types, so it is
//! unit tested without a display. See `docs/ui-spec/ptz-and-digital-zoom.md`.
//!
//! It lives in the GTK app and not in `viewer-core` because only the GTK
//! surface needs it today; the native frontends port the same spec. Move it
//! when a second Rust frontend needs the same code.

use std::time::{Duration, Instant};

/// The most the picture can be magnified.
pub const MAX_ZOOM: f64 = 8.0;
/// One zoom step multiplies or divides the zoom by this much.
pub const STEP: f64 = 1.25;
/// A zoom below this snaps back to 1×.
const SNAP_BELOW: f64 = 1.05;
/// A press that moves this far or less is a click, not a drag.
pub const CLICK_SLOP: f64 = 4.0;
/// Smooth scrolling this long (logical pixels) is one wheel notch.
const PIXELS_PER_NOTCH: f64 = 40.0;
/// Smooth scrolling left over this long after its last event is dropped.
const SCROLL_MEMORY: Duration = Duration::from_millis(500);

/// A rectangle in widget pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// The largest rectangle with `aspect` (width over height) that fits centred
/// in `width` × `height`: where the video shows at 1×. A non-positive or
/// non-finite `aspect` is taken as 16:9.
pub fn fit(width: f64, height: f64, aspect: f64) -> Rect {
    let aspect = if aspect.is_finite() && aspect > 0.0 {
        aspect
    } else {
        16.0 / 9.0
    };
    let (width, height) = (width.max(0.0), height.max(0.0));
    let (fit_width, fit_height) = if width >= height * aspect {
        (height * aspect, height)
    } else {
        (width, width / aspect)
    };
    Rect {
        x: (width - fit_width) / 2.0,
        y: (height - fit_height) / 2.0,
        width: fit_width,
        height: fit_height,
    }
}

/// The zoom factor and view centre of one surface. The visible part of the
/// frame is `1/zoom` of it on each axis, centred on `(cx, cy)`, which are
/// fractions of the whole frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ZoomState {
    zoom: f64,
    cx: f64,
    cy: f64,
}

impl Default for ZoomState {
    fn default() -> Self {
        Self {
            zoom: 1.0,
            cx: 0.5,
            cy: 0.5,
        }
    }
}

impl ZoomState {
    pub fn zoom(&self) -> f64 {
        self.zoom
    }

    pub fn center(&self) -> (f64, f64) {
        (self.cx, self.cy)
    }

    pub fn is_zoomed(&self) -> bool {
        self.zoom > 1.0
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// The visible part of the frame as fractions of it.
    pub fn visible(&self) -> Rect {
        let size = 1.0 / self.zoom;
        Rect {
            x: self.cx - size / 2.0,
            y: self.cy - size / 2.0,
            width: size,
            height: size,
        }
    }

    /// Keeps the zoom in range, snaps a barely zoomed picture back to 1× and
    /// keeps the visible part inside the frame.
    fn settle(&mut self) {
        self.zoom = if self.zoom.is_nan() {
            1.0
        } else {
            self.zoom.clamp(1.0, MAX_ZOOM)
        };
        if self.zoom < SNAP_BELOW {
            self.reset();
            return;
        }
        let half = 0.5 / self.zoom;
        self.cx = if self.cx.is_nan() {
            0.5
        } else {
            self.cx.clamp(half, 1.0 - half)
        };
        self.cy = if self.cy.is_nan() {
            0.5
        } else {
            self.cy.clamp(half, 1.0 - half)
        };
    }

    /// The frame point under `anchor`, which is a position in the picture
    /// from 0 to 1 on each axis. It is clamped to the picture.
    fn frame_point(&self, anchor: (f64, f64)) -> (f64, f64) {
        (
            self.cx + (anchor.0.clamp(0.0, 1.0) - 0.5) / self.zoom,
            self.cy + (anchor.1.clamp(0.0, 1.0) - 0.5) / self.zoom,
        )
    }

    /// Multiplies the zoom by `factor` while the picture point under `anchor`
    /// stays under it. `anchor` is a position in the picture from 0 to 1 on
    /// each axis, `(0.5, 0.5)` for the centre of what shows.
    pub fn zoom_by(&mut self, factor: f64, anchor: (f64, f64)) {
        if !factor.is_finite() || factor <= 0.0 {
            return;
        }
        let (px, py) = self.frame_point(anchor);
        let old = self.zoom;
        self.zoom = (old * factor).clamp(1.0, MAX_ZOOM);
        let ratio = old / self.zoom;
        self.cx = px - (px - self.cx) * ratio;
        self.cy = py - (py - self.cy) * ratio;
        self.settle();
    }

    /// Zooms by whole steps: in for positive, out for negative.
    pub fn zoom_steps(&mut self, steps: i32, anchor: (f64, f64)) {
        if steps != 0 {
            self.zoom_by(STEP.powi(steps), anchor);
        }
    }

    /// Drags the picture by `(dx, dy)` pixels so that it follows the pointer.
    /// `fit_width` and `fit_height` are the size of the picture at 1×.
    pub fn pan_pixels(&mut self, dx: f64, dy: f64, fit_width: f64, fit_height: f64) {
        if !self.is_zoomed() || fit_width <= 0.0 || fit_height <= 0.0 {
            return;
        }
        self.cx -= dx / (fit_width * self.zoom);
        self.cy -= dy / (fit_height * self.zoom);
        self.settle();
    }
}

/// The text of the zoom badge: the zoom rounded half up to one decimal, with
/// no trailing `.0`.
pub fn badge_text(zoom: f64) -> String {
    let tenths = (zoom * 10.0 + 0.5 + 1e-9).floor() as i64;
    if tenths % 10 == 0 {
        format!("{}×", tenths / 10)
    } else {
        format!("{}.{}×", tenths / 10, tenths % 10)
    }
}

/// Whether a press that moved by `(dx, dy)` before its release is a click.
pub fn is_click(dx: f64, dy: f64) -> bool {
    dx.hypot(dy) <= CLICK_SLOP
}

/// The position of the pointer inside the picture at `fit` as a fraction of
/// it on each axis, nearest point when it is over the letterbox bars.
pub fn anchor_in(fit: Rect, x: f64, y: f64) -> (f64, f64) {
    if fit.width <= 0.0 || fit.height <= 0.0 {
        return (0.5, 0.5);
    }
    (
        ((x - fit.x) / fit.width).clamp(0.0, 1.0),
        ((y - fit.y) / fit.height).clamp(0.0, 1.0),
    )
}

/// What the number of a scroll event counts.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ScrollUnit {
    /// Wheel clicks: a click is one notch, a high-resolution wheel reports
    /// fractions of one.
    Clicks,
    /// Logical pixels, from a touchpad or other smooth scrolling.
    Pixels,
}

/// Turns scroll events into whole wheel notches, which are zoom steps.
#[derive(Debug, Default)]
pub struct Scroll {
    remainder: f64,
    last: Option<Instant>,
}

impl Scroll {
    /// Adds a scroll of `dy` (positive scrolls down, as GTK reports it) and
    /// returns the zoom steps it completes: positive zooms in. A wheel click
    /// is one notch; smooth scrolling accumulates 40 logical pixels per
    /// notch. What is left over carries to the next event, unless the
    /// direction reverses or half a second passes.
    pub fn push(&mut self, dy: f64, unit: ScrollUnit, now: Instant) -> i32 {
        if dy == 0.0 || !dy.is_finite() {
            return 0;
        }
        let stale = self
            .last
            .is_some_and(|last| now.saturating_duration_since(last) > SCROLL_MEMORY);
        // The remainder counts steps (up is positive), `dy` counts down.
        if stale || self.remainder * dy > 0.0 {
            self.remainder = 0.0;
        }
        self.last = Some(now);
        let notches = match unit {
            ScrollUnit::Clicks => dy,
            ScrollUnit::Pixels => dy / PIXELS_PER_NOTCH,
        };
        // Up (negative) zooms in.
        self.remainder -= notches;
        let whole = self.remainder.trunc();
        self.remainder -= whole;
        whole as i32
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CENTER: (f64, f64) = (0.5, 0.5);

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn fit_letterboxes_the_picture() {
        let wide = fit(1000.0, 500.0, 16.0 / 9.0);
        assert!(close(wide.width, 888.8888888888889) && close(wide.height, 500.0));
        assert!(close(wide.x, 55.55555555555555) && close(wide.y, 0.0));
        let tall = fit(400.0, 800.0, 1.0);
        assert_eq!(
            tall,
            Rect {
                x: 0.0,
                y: 200.0,
                width: 400.0,
                height: 400.0
            }
        );
        // An unknown ratio is 16:9.
        assert_eq!(fit(160.0, 90.0, 0.0), fit(160.0, 90.0, 16.0 / 9.0));
        assert_eq!(fit(0.0, 0.0, 1.0).width, 0.0);
    }

    #[test]
    fn starts_fit_and_ignores_zoom_out() {
        let mut state = ZoomState::default();
        assert!(!state.is_zoomed());
        state.zoom_steps(-3, CENTER);
        assert_eq!(state, ZoomState::default());
    }

    #[test]
    fn a_step_is_a_quarter_and_ten_notches_reach_the_limit() {
        let mut state = ZoomState::default();
        state.zoom_steps(1, CENTER);
        assert!(close(state.zoom(), 1.25));
        state.zoom_steps(1, CENTER);
        assert!(close(state.zoom(), 1.5625));
        state.reset();
        state.zoom_steps(9, CENTER);
        assert!(state.zoom() < MAX_ZOOM);
        state.zoom_steps(1, CENTER);
        assert!(close(state.zoom(), MAX_ZOOM));
        state.zoom_steps(5, CENTER);
        assert!(close(state.zoom(), MAX_ZOOM));
    }

    #[test]
    fn zooming_back_out_snaps_to_fit_and_recentres() {
        let mut state = ZoomState::default();
        state.zoom_steps(1, (0.0, 0.0));
        assert_ne!(state.center(), (0.5, 0.5));
        state.zoom_steps(-1, (0.0, 0.0));
        assert_eq!(state, ZoomState::default());
        // 1.25 / 1.2 stays above the snap, 1.25 / 1.25 does not.
        let mut state = ZoomState::default();
        state.zoom_by(1.04, CENTER);
        assert_eq!(state, ZoomState::default());
        state.zoom_by(1.06, CENTER);
        assert!(close(state.zoom(), 1.06));
    }

    #[test]
    fn the_point_under_the_anchor_stays_put() {
        let mut state = ZoomState::default();
        state.zoom_by(2.0, (0.75, 0.25));
        // Frame point (0.75, 0.25) was under the anchor and still is.
        assert_eq!(state.frame_point((0.75, 0.25)), (0.75, 0.25));
        assert!(close(state.center().0, 0.625) && close(state.center().1, 0.375));
        let before = state.frame_point((0.2, 0.9));
        state.zoom_by(1.5, (0.2, 0.9));
        let after = state.frame_point((0.2, 0.9));
        assert!(close(before.0, after.0) && close(before.1, after.1));
    }

    #[test]
    fn the_view_stays_inside_the_frame() {
        let mut state = ZoomState::default();
        state.zoom_by(4.0, (0.0, 0.0));
        let visible = state.visible();
        assert!(close(visible.x, 0.0) && close(visible.y, 0.0));
        assert!(close(visible.width, 0.25));
        state.zoom_by(1.0, CENTER);
        state.pan_pixels(-10_000.0, -10_000.0, 100.0, 100.0);
        let visible = state.visible();
        assert!(close(visible.x + visible.width, 1.0));
        assert!(close(visible.y + visible.height, 1.0));
        state.pan_pixels(10_000.0, 10_000.0, 100.0, 100.0);
        assert!(close(state.visible().x, 0.0) && close(state.visible().y, 0.0));
    }

    #[test]
    fn an_anchor_outside_the_picture_is_clamped() {
        let mut inside = ZoomState::default();
        inside.zoom_by(2.0, (1.0, 0.0));
        let mut outside = ZoomState::default();
        outside.zoom_by(2.0, (7.0, -3.0));
        assert_eq!(inside, outside);
        let picture = Rect {
            x: 10.0,
            y: 0.0,
            width: 80.0,
            height: 45.0,
        };
        assert_eq!(anchor_in(picture, 0.0, 100.0), (0.0, 1.0));
        assert_eq!(anchor_in(picture, 50.0, 22.5), (0.5, 0.5));
    }

    #[test]
    fn dragging_moves_the_picture_with_the_pointer() {
        let mut state = ZoomState::default();
        // Nothing to pan at 1×.
        state.pan_pixels(30.0, 30.0, 400.0, 300.0);
        assert_eq!(state, ZoomState::default());
        state.zoom_by(2.0, CENTER);
        // Dragging right by 100 px of a 400 px picture at 2× shows the
        // part of the frame 1/8 to the left.
        state.pan_pixels(100.0, -60.0, 400.0, 300.0);
        assert!(close(state.center().0, 0.5 - 0.125));
        assert!(close(state.center().1, 0.5 + 0.1));
        state.pan_pixels(10.0, 10.0, 0.0, 0.0);
        assert!(close(state.center().0, 0.375));
    }

    #[test]
    fn bad_numbers_leave_the_state_valid() {
        let mut state = ZoomState::default();
        state.zoom_by(f64::NAN, CENTER);
        state.zoom_by(-2.0, CENTER);
        state.zoom_by(f64::INFINITY, CENTER);
        assert_eq!(state, ZoomState::default());
        state.zoom_by(2.0, (f64::NAN, 0.5));
        assert!(state.center().0.is_finite() && state.center().1.is_finite());
    }

    #[test]
    fn the_badge_rounds_half_up_without_a_trailing_zero() {
        assert_eq!(badge_text(1.25), "1.3×");
        assert_eq!(badge_text(1.5625), "1.6×");
        assert_eq!(badge_text(2.0), "2×");
        assert_eq!(badge_text(2.5), "2.5×");
        assert_eq!(badge_text(1.96), "2×");
        assert_eq!(badge_text(8.0), "8×");
        assert_eq!(badge_text(1.05), "1.1×");
    }

    #[test]
    fn small_steps_from_the_start_add_up_for_a_pinch() {
        let start = ZoomState::default();
        // Applying each scale to the state the pinch began with works,
        // although applying 1.02 over and over would snap back every time.
        let mut state = start;
        for scale in [1.02, 1.04, 1.06, 1.5, 2.0] {
            state = start;
            state.zoom_by(scale, (0.25, 0.75));
        }
        assert!(close(state.zoom(), 2.0));
        let mut stuck = ZoomState::default();
        stuck.zoom_by(1.02, CENTER);
        assert_eq!(stuck, ZoomState::default());
    }

    #[test]
    fn exactly_the_snap_limit_stays_zoomed() {
        let mut state = ZoomState::default();
        state.zoom_by(1.05, (0.0, 0.0));
        assert!(close(state.zoom(), 1.05));
        assert!(state.center().0 < 0.5);
    }

    #[test]
    fn zooming_out_around_a_corner_unwinds_the_centre() {
        let mut state = ZoomState::default();
        state.zoom_by(4.0, (1.0, 1.0));
        let visible = state.visible();
        assert!(close(visible.x + visible.width, 1.0));
        state.zoom_by(0.5, (1.0, 1.0));
        assert!(close(state.zoom(), 2.0));
        let visible = state.visible();
        assert!(close(visible.x + visible.width, 1.0));
        assert!(close(visible.y + visible.height, 1.0));
    }

    #[test]
    fn the_anchor_is_found_in_a_letterboxed_picture() {
        let picture = fit(1000.0, 500.0, 16.0 / 9.0);
        let anchor = anchor_in(picture, picture.x + picture.width / 4.0, 125.0);
        assert!(close(anchor.0, 0.25) && close(anchor.1, 0.25));
        // The bar to the left of the picture is its nearest edge.
        assert_eq!(anchor_in(picture, 1.0, 250.0).0, 0.0);
    }

    #[test]
    fn wheel_clicks_above_one_and_their_memory() {
        let start = Instant::now();
        let mut scroll = Scroll::default();
        assert_eq!(scroll.push(-2.5, ScrollUnit::Clicks, start), 2);
        // Half a click is left; it is dropped after a pause.
        let later = start + Duration::from_millis(600);
        assert_eq!(scroll.push(-0.5, ScrollUnit::Clicks, later), 0);
        assert_eq!(scroll.push(-0.5, ScrollUnit::Clicks, later), 1);
    }

    #[test]
    fn a_short_press_is_a_click() {
        assert!(is_click(0.0, 0.0));
        assert!(is_click(4.0, 0.0));
        assert!(is_click(2.0, 2.0));
        assert!(!is_click(3.0, 3.0));
        assert!(!is_click(0.0, 4.5));
    }

    #[test]
    fn a_discrete_wheel_click_is_one_step() {
        let now = Instant::now();
        let mut scroll = Scroll::default();
        assert_eq!(scroll.push(-1.0, ScrollUnit::Clicks, now), 1);
        assert_eq!(scroll.push(1.0, ScrollUnit::Clicks, now), -1);
        assert_eq!(scroll.push(0.0, ScrollUnit::Clicks, now), 0);
    }

    #[test]
    fn a_high_resolution_wheel_adds_up_to_a_click() {
        let now = Instant::now();
        let mut scroll = Scroll::default();
        for _ in 0..7 {
            assert_eq!(scroll.push(-0.125, ScrollUnit::Clicks, now), 0);
        }
        assert_eq!(scroll.push(-0.125, ScrollUnit::Clicks, now), 1);
    }

    #[test]
    fn smooth_scrolling_accumulates_forty_pixels_a_notch() {
        let start = Instant::now();
        let mut scroll = Scroll::default();
        assert_eq!(scroll.push(-15.0, ScrollUnit::Pixels, start), 0);
        assert_eq!(scroll.push(-15.0, ScrollUnit::Pixels, start), 0);
        // 45 pixels: one notch, 5 left over.
        assert_eq!(scroll.push(-15.0, ScrollUnit::Pixels, start), 1);
        assert_eq!(scroll.push(-35.0, ScrollUnit::Pixels, start), 1);
        assert_eq!(scroll.push(-100.0, ScrollUnit::Pixels, start), 2);
    }

    #[test]
    fn leftover_scroll_is_dropped_on_reversal_and_after_a_pause() {
        let start = Instant::now();
        let mut scroll = Scroll::default();
        assert_eq!(scroll.push(-30.0, ScrollUnit::Pixels, start), 0);
        // Reversing drops the 30 pixels up: 30 down is not yet a notch.
        assert_eq!(scroll.push(30.0, ScrollUnit::Pixels, start), 0);
        assert_eq!(scroll.push(30.0, ScrollUnit::Pixels, start), -1);
        let mut scroll = Scroll::default();
        assert_eq!(scroll.push(-30.0, ScrollUnit::Pixels, start), 0);
        let later = start + Duration::from_millis(600);
        assert_eq!(scroll.push(-30.0, ScrollUnit::Pixels, later), 0);
        assert_eq!(scroll.push(-30.0, ScrollUnit::Pixels, later), 1);
        scroll.clear();
        assert_eq!(scroll.push(-30.0, ScrollUnit::Pixels, later), 0);
    }
}
