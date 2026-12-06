//! How the main window arranges its camera tiles: as many columns as make
//! the tiles largest, given the window's width and height.

use crate::storage::Source;

pub(crate) const GRID_MARGIN: i32 = 24;
pub(crate) const GRID_SPACING: i32 = 18;
// FlowBoxChild adds padding around each aspect frame.
const GRID_CHILD_PADDING: f64 = 12.0;
const MIN_TILE_WIDTH: f64 = 320.0;

pub(crate) fn grid_layout(width: i32, height: i32, count: usize, min_ratio: f64) -> (u32, i32) {
    let width = (width - 2 * GRID_MARGIN).max(1) as f64;
    let height = (height - 2 * GRID_MARGIN).max(1) as f64;
    let max_columns = count.clamp(1, 4);
    let ratio = min_ratio.clamp(0.0001, 10000.0);
    let mut best = None;
    for columns in 1..=max_columns {
        let rows = count.max(1).div_ceil(columns);
        let horizontal_gaps = (columns - 1) as f64 * GRID_SPACING as f64;
        let vertical_gaps = (rows - 1) as f64 * GRID_SPACING as f64;
        let cell_width = (width - horizontal_gaps) / columns as f64 - GRID_CHILD_PADDING;
        let cell_height = (height - vertical_gaps) / rows as f64 - GRID_CHILD_PADDING;
        let tile_width = cell_width.min(cell_height * ratio);
        if tile_width >= MIN_TILE_WIDTH && best.is_none_or(|(_, _, size)| tile_width > size) {
            let grid_width = ((tile_width + GRID_CHILD_PADDING) * columns as f64 + horizontal_gaps)
                .ceil() as i32;
            best = Some((columns as u32, grid_width, tile_width));
        }
    }
    if let Some((columns, grid_width, _)) = best {
        (columns, grid_width)
    } else {
        // Keep controls usable and allow scrolling when no arrangement fits.
        let columns = ((width + GRID_SPACING as f64)
            / (MIN_TILE_WIDTH + GRID_CHILD_PADDING + GRID_SPACING as f64))
            .floor()
            .max(1.0) as usize;
        (columns.min(max_columns) as u32, width as i32)
    }
}

pub(crate) fn source_ratio(source: &Source) -> f32 {
    crate::grid_playback::lowest_resolution_profile(&source.profiles)
        .and_then(|profile| profile.width.zip(profile.height))
        .filter(|(width, height)| *width > 0 && *height > 0)
        .map_or(16.0 / 9.0, |(width, height)| {
            (width as f32 / height as f32).clamp(0.0001, 10000.0)
        })
}

#[cfg(test)]
mod tests {
    use super::grid_layout;

    #[test]
    fn uses_height_to_choose_larger_tiles() {
        let ratio = 16.0 / 9.0;
        assert_eq!(grid_layout(750, 1000, 2, ratio).0, 1);
        assert_eq!(grid_layout(1500, 600, 2, ratio).0, 2);
        assert_eq!(grid_layout(900, 500, 2, ratio).0, 2);
        assert_eq!(grid_layout(900, 1100, 2, ratio).0, 1);
    }

    #[test]
    fn reserves_height_for_portrait_feeds() {
        let landscape = grid_layout(1100, 1000, 2, 16.0 / 9.0);
        let portrait = grid_layout(1100, 1000, 2, 9.0 / 16.0);
        assert_eq!(landscape.0, 1);
        assert_eq!(portrait.0, 2);
    }

    #[test]
    fn an_empty_library_gets_one_full_width_column() {
        assert_eq!(grid_layout(1000, 800, 0, 16.0 / 9.0), (1, 952));
        // Even a window with no room left gives a usable layout.
        assert_eq!(grid_layout(0, 0, 0, 16.0 / 9.0), (1, 1));
    }

    #[test]
    fn a_single_camera_fills_the_width_or_the_height() {
        let ratio = 16.0 / 9.0;
        assert_eq!(grid_layout(1000, 800, 1, ratio), (1, 952));
        // A wide, short window narrows the tile to keep its whole picture
        // in view.
        assert_eq!(grid_layout(1600, 400, 1, ratio), (1, 617));
        // Too narrow for a usable tile: one column, scrolled if need be.
        assert_eq!(grid_layout(300, 800, 1, ratio), (1, 252));
        // Any ratio is clamped rather than dividing by zero.
        assert_eq!(grid_layout(1000, 800, 1, 0.0).0, 1);
    }

    #[test]
    fn keeps_tiles_usable_when_scrolling_is_necessary() {
        let (columns, width) = grid_layout(750, 200, 8, 16.0 / 9.0);
        assert_eq!(columns, 2);
        assert_eq!(width, 702);
    }
}
