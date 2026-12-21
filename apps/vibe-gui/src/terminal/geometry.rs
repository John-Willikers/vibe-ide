//! Pure grid geometry: grid size from the element's size and the cell
//! size, and pointer position → cell. All values are logical pixels.

/// Smallest grid we ever ask the PTY for.
pub const MIN_COLS: u16 = 2;
pub const MIN_ROWS: u16 = 1;
/// Largest grid (the daemon rejects absurd sizes; keep well inside u16).
pub const MAX_DIM: u16 = 1000;

/// `(cols, rows)` that fit in `width` × `height` with cells of
/// `cell_w` × `cell_h`. Partial cells don't count.
pub fn grid_size(width: f32, height: f32, cell_w: f32, cell_h: f32) -> (u16, u16) {
    let fit = |len: f32, cell: f32, min: u16| -> u16 {
        if cell.is_nan() || cell <= 0.0 || !len.is_finite() {
            return min;
        }
        // A hair of tolerance so 800.0 / 8.0 isn't 99.99999 → 99.
        let n = ((len / cell) + 1e-3).floor();
        (n.clamp(min as f32, MAX_DIM as f32)) as u16
    };
    (fit(width, cell_w, MIN_COLS), fit(height, cell_h, MIN_ROWS))
}

/// Which half of a cell the pointer is over (decides whether the cell is
/// part of a selection's end).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Half {
    Left,
    Right,
}

/// A pointer position resolved to a grid cell, clamped into the grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CellPos {
    pub row: usize,
    pub col: usize,
    pub half: Half,
    /// The position was inside the grid (not clamped).
    pub inside: bool,
}

/// Map `(x, y)` relative to the grid's top-left to a cell of a
/// `cols` × `rows` grid.
pub fn cell_at(x: f32, y: f32, cell_w: f32, cell_h: f32, cols: usize, rows: usize) -> CellPos {
    let cols = cols.max(1);
    let rows = rows.max(1);
    let (cw, ch) = (cell_w.max(1.0), cell_h.max(1.0));
    let fx = x / cw;
    let fy = y / ch;
    let inside = x >= 0.0 && y >= 0.0 && fx < cols as f32 && fy < rows as f32;
    let col = (fx.max(0.0).floor() as usize).min(cols - 1);
    let row = (fy.max(0.0).floor() as usize).min(rows - 1);
    let half = if x < 0.0 {
        Half::Left
    } else if fx >= cols as f32 {
        Half::Right
    } else if fx - fx.floor() < 0.5 {
        Half::Left
    } else {
        Half::Right
    };
    CellPos {
        row,
        col,
        half,
        inside,
    }
}

/// Whole lines to scroll for a wheel/trackpad delta of `dy` pixels,
/// carrying the fractional remainder in `acc` between events.
pub fn scroll_lines(acc: &mut f32, dy: f32, cell_h: f32) -> i32 {
    if cell_h.is_nan() || cell_h <= 0.0 {
        return 0;
    }
    *acc += dy / cell_h;
    let whole = acc.trunc();
    *acc -= whole;
    whole as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_size_floors_and_clamps() {
        assert_eq!(grid_size(800.0, 600.0, 8.0, 17.0), (100, 35));
        assert_eq!(grid_size(803.9, 16.9, 8.0, 17.0), (100, 1));
        assert_eq!(grid_size(0.0, 0.0, 8.0, 17.0), (MIN_COLS, MIN_ROWS));
        assert_eq!(grid_size(100.0, 100.0, 0.0, 17.0), (MIN_COLS, 5));
        assert_eq!(grid_size(1e9, 1e9, 1.0, 1.0), (MAX_DIM, MAX_DIM));
        // Fractional cell widths (8.43 px advance).
        assert_eq!(grid_size(1686.0, 1020.0, 8.43, 17.0), (200, 60));
    }

    #[test]
    fn cell_at_maps_and_clamps() {
        let c = cell_at(17.0, 20.0, 8.0, 17.0, 80, 24);
        assert_eq!((c.row, c.col, c.half, c.inside), (1, 2, Half::Left, true));
        let c = cell_at(22.0, 0.0, 8.0, 17.0, 80, 24);
        assert_eq!((c.col, c.half), (2, Half::Right));
        // Outside: clamped, flagged.
        let c = cell_at(-5.0, -5.0, 8.0, 17.0, 80, 24);
        assert_eq!((c.row, c.col, c.half, c.inside), (0, 0, Half::Left, false));
        let c = cell_at(10_000.0, 10_000.0, 8.0, 17.0, 80, 24);
        assert_eq!(
            (c.row, c.col, c.half, c.inside),
            (23, 79, Half::Right, false)
        );
        // Exactly on the right edge of the grid is outside.
        assert!(!cell_at(640.0, 0.0, 8.0, 17.0, 80, 24).inside);
        assert!(cell_at(639.9, 0.0, 8.0, 17.0, 80, 24).inside);
    }

    #[test]
    fn scroll_lines_carries_fractions() {
        let mut acc = 0.0;
        assert_eq!(scroll_lines(&mut acc, 10.0, 20.0), 0);
        assert_eq!(scroll_lines(&mut acc, 10.0, 20.0), 1);
        assert_eq!(scroll_lines(&mut acc, -45.0, 20.0), -2);
        assert!((acc - -0.25).abs() < 1e-5);
        assert_eq!(scroll_lines(&mut acc, 3.0, 0.0), 0);
    }
}
