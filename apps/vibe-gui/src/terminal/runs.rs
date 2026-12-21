//! Turning one row of [`vibe_term::Cell`]s into paint runs: the row's text,
//! text style runs (byte lengths, as gpui's `TextRun` wants them) and
//! merged background runs. Pure and allocation-free once the buffers have
//! grown, so the element can reuse them every frame.

use vibe_term::{Cell, Rgb, UnderlineKind};

/// Text style of a byte range of the row text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StyleRun {
    /// Length in UTF-8 bytes.
    pub len: usize,
    pub fg: Rgb,
    pub bold: bool,
    pub italic: bool,
    pub underline: UnderlineKind,
    pub underline_color: Rgb,
    pub strikeout: bool,
}

impl StyleRun {
    fn same_style(&self, o: &StyleRun) -> bool {
        self.fg == o.fg
            && self.bold == o.bold
            && self.italic == o.italic
            && self.underline == o.underline
            && (self.underline == UnderlineKind::None || self.underline_color == o.underline_color)
            && self.strikeout == o.strikeout
    }
}

/// A run of cells with the same non-default background.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BgRun {
    pub col: usize,
    pub len: usize,
    pub color: Rgb,
}

/// Overrides for the cursor cell (a focused block cursor inverts it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorCell {
    pub col: usize,
    /// Cells covered (2 on a wide char).
    pub width: usize,
    pub fg: Rgb,
    pub bg: Rgb,
}

/// A cell drawn with rectangles instead of a glyph (see `glyphs`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CustomCell {
    pub col: usize,
    pub ch: char,
    pub fg: Rgb,
}

/// Reusable output buffers for [`build_row`].
#[derive(Debug, Default, Clone)]
pub struct RowRuns {
    pub text: String,
    pub styles: Vec<StyleRun>,
    pub bgs: Vec<BgRun>,
    /// Cells whose char `custom` claimed; their text slot is a space.
    pub customs: Vec<CustomCell>,
}

impl RowRuns {
    pub fn clear(&mut self) {
        self.text.clear();
        self.styles.clear();
        self.bgs.clear();
        self.customs.clear();
    }

    /// True when the row paints no glyphs.
    pub fn is_blank(&self) -> bool {
        self.text.is_empty()
    }
}

/// Fill `out` from `cells`.
///
/// - One char per cell (plus its combining chars from `zerowidth`), so the
///   text's glyphs line up with cells when shaped with a forced cell width;
///   the second half of a wide char is a space.
/// - A blank cell (space, no underline/strike) takes the previous run's
///   style, so `"a b"` in one color with a default-colored space is one run.
/// - Trailing blank cells are trimmed from the text.
/// - Backgrounds equal to `default_bg` are not emitted.
/// - Chars for which `custom` is true become [`CustomCell`]s (drawn by the
///   caller) and a blank in the text.
pub fn build_row<'z>(
    cells: &[Cell],
    zerowidth: impl Fn(&Cell) -> &'z [char],
    custom: impl Fn(char) -> bool,
    default_bg: Rgb,
    selection_bg: Rgb,
    cursor: Option<CursorCell>,
    out: &mut RowRuns,
) {
    out.clear();
    // Byte length of text / number of style runs up to the last non-blank.
    let mut keep_text = 0;
    let mut keep_styles = 0;
    for (col, cell) in cells.iter().enumerate() {
        let in_cursor = cursor.filter(|c| col >= c.col && col < c.col + c.width.max(1));
        let mut fg = cell.fg;
        let mut bg = if cell.flags.selected {
            selection_bg
        } else {
            cell.bg
        };
        if let Some(c) = in_cursor {
            fg = c.fg;
            bg = c.bg;
        }

        // Background.
        if bg != default_bg {
            match out.bgs.last_mut() {
                Some(r) if r.color == bg && r.col + r.len == col => r.len += 1,
                _ => out.bgs.push(BgRun {
                    col,
                    len: 1,
                    color: bg,
                }),
            }
        }

        // Text.
        let zw = zerowidth(cell);
        let is_custom = custom(cell.ch);
        if is_custom {
            out.customs.push(CustomCell {
                col,
                ch: cell.ch,
                fg,
            });
        }
        let ch = if is_custom { ' ' } else { cell.ch };
        let zw = if is_custom { &[][..] } else { zw };
        let start = out.text.len();
        out.text.push(ch);
        out.text.extend(zw.iter().copied());
        let len = out.text.len() - start;
        let f = cell.flags;
        let blank = ch == ' '
            && zw.is_empty()
            && f.underline == UnderlineKind::None
            && !f.strikeout
            && in_cursor.is_none();
        let run = StyleRun {
            len,
            fg,
            bold: f.bold,
            italic: f.italic,
            underline: f.underline,
            underline_color: cell.underline_color,
            strikeout: f.strikeout,
        };
        match out.styles.last_mut() {
            // A blank may join any run that draws no decoration over it.
            Some(last)
                if last.same_style(&run)
                    || (blank && last.underline == UnderlineKind::None && !last.strikeout) =>
            {
                last.len += len
            }
            _ => out.styles.push(run),
        }
        if !blank {
            keep_text = out.text.len();
            keep_styles = out.styles.len();
        }
    }
    // Trim trailing blanks.
    out.text.truncate(keep_text);
    out.styles.truncate(keep_styles);
    let total: usize = out.styles.iter().map(|r| r.len).sum();
    if let Some(last) = out.styles.last_mut()
        && total > keep_text
    {
        last.len -= total - keep_text;
    }
}

#[cfg(test)]
mod tests {
    use vibe_term::{CellFlags, ZeroWidth};

    use super::*;

    const BG: Rgb = Rgb { r: 0, g: 0, b: 0 };
    const FG: Rgb = Rgb {
        r: 200,
        g: 200,
        b: 200,
    };
    const RED: Rgb = Rgb { r: 255, g: 0, b: 0 };
    const GREEN: Rgb = Rgb { r: 0, g: 255, b: 0 };
    const SEL: Rgb = Rgb {
        r: 50,
        g: 50,
        b: 120,
    };

    fn cell(ch: char) -> Cell {
        Cell {
            ch,
            zerowidth: None,
            fg: FG,
            bg: BG,
            underline_color: FG,
            flags: CellFlags::default(),
        }
    }

    fn row(s: &str) -> Vec<Cell> {
        s.chars().map(cell).collect()
    }

    fn build(cells: &[Cell], cursor: Option<CursorCell>) -> RowRuns {
        let mut out = RowRuns::default();
        build_row(cells, |_| &[], |_| false, BG, SEL, cursor, &mut out);
        out
    }

    #[test]
    fn plain_row_is_one_run_trimmed() {
        let out = build(&row("hello world   "), None);
        assert_eq!(out.text, "hello world");
        assert_eq!(out.styles.len(), 1);
        assert_eq!(out.styles[0].len, 11);
        assert!(out.bgs.is_empty());
    }

    #[test]
    fn blank_row_paints_nothing() {
        let out = build(&row("     "), None);
        assert!(out.is_blank());
        assert!(out.styles.is_empty());
    }

    #[test]
    fn colors_split_runs_but_spaces_merge() {
        let mut cells = row("ab cd ef");
        for c in &mut cells[0..2] {
            c.fg = RED;
        }
        // The space at 2 keeps FG but is blank: joins the red run.
        for c in &mut cells[3..5] {
            c.fg = RED;
        }
        for c in &mut cells[6..8] {
            c.fg = GREEN;
            c.flags.bold = true;
        }
        let out = build(&cells, None);
        assert_eq!(out.text, "ab cd ef");
        let lens: Vec<_> = out.styles.iter().map(|r| (r.len, r.fg, r.bold)).collect();
        assert_eq!(lens, [(6, RED, false), (2, GREEN, true)]);
    }

    #[test]
    fn backgrounds_merge_adjacent_equal_runs() {
        let mut cells = row("xxxxxxxx");
        for c in &mut cells[1..3] {
            c.bg = GREEN;
        }
        for c in &mut cells[3..4] {
            c.bg = RED;
        }
        for c in &mut cells[5..7] {
            c.bg = GREEN;
        }
        let out = build(&cells, None);
        assert_eq!(
            out.bgs,
            [
                BgRun {
                    col: 1,
                    len: 2,
                    color: GREEN
                },
                BgRun {
                    col: 3,
                    len: 1,
                    color: RED
                },
                BgRun {
                    col: 5,
                    len: 2,
                    color: GREEN
                },
            ]
        );
    }

    #[test]
    fn colored_background_spaces_are_kept_as_bg_only() {
        let mut cells = row("a    ");
        for c in &mut cells[2..5] {
            c.bg = GREEN;
        }
        let out = build(&cells, None);
        assert_eq!(out.text, "a");
        assert_eq!(
            out.bgs,
            [BgRun {
                col: 2,
                len: 3,
                color: GREEN
            }]
        );
    }

    #[test]
    fn selection_overrides_background() {
        let mut cells = row("abcd");
        cells[1].flags.selected = true;
        cells[2].flags.selected = true;
        let out = build(&cells, None);
        assert_eq!(
            out.bgs,
            [BgRun {
                col: 1,
                len: 2,
                color: SEL
            }]
        );
    }

    #[test]
    fn underline_spaces_are_not_blank() {
        let mut cells = row("a  ");
        cells[1].flags.underline = UnderlineKind::Single;
        let out = build(&cells, None);
        assert_eq!(out.text, "a ");
        assert_eq!(out.styles.len(), 2);
        assert_eq!(out.styles[1].underline, UnderlineKind::Single);
    }

    #[test]
    fn blanks_do_not_extend_decorations() {
        let mut cells = row("ab cd");
        cells[0].flags.underline = UnderlineKind::Single;
        cells[1].flags.underline = UnderlineKind::Single;
        cells[3].flags.strikeout = true;
        cells[4].flags.strikeout = true;
        let out = build(&cells, None);
        let runs: Vec<_> = out
            .styles
            .iter()
            .map(|r| (r.len, r.underline, r.strikeout))
            .collect();
        assert_eq!(
            runs,
            [
                (2, UnderlineKind::Single, false),
                (1, UnderlineKind::None, false),
                (2, UnderlineKind::None, true)
            ]
        );
    }

    #[test]
    fn custom_cells_are_split_out() {
        let mut cells = row("a██b");
        cells[1].fg = RED;
        let mut out = RowRuns::default();
        build_row(&cells, |_| &[], |c| c == '█', BG, SEL, None, &mut out);
        assert_eq!(out.text, "a  b");
        assert_eq!(
            out.customs,
            [
                CustomCell {
                    col: 1,
                    ch: '█',
                    fg: RED
                },
                CustomCell {
                    col: 2,
                    ch: '█',
                    fg: FG
                }
            ]
        );
        // Blank slots join the surrounding run.
        assert_eq!(out.styles.len(), 1);
        // A row of only custom cells paints no text.
        build_row(&row("██"), |_| &[], |c| c == '█', BG, SEL, None, &mut out);
        assert!(out.is_blank());
        assert_eq!(out.customs.len(), 2);
    }

    #[test]
    fn wide_chars_keep_one_char_per_cell() {
        let mut cells = row("a界 b");
        cells[1].flags.wide = true;
        cells[2].flags.wide_spacer = true; // model renders the spacer as ' '
        let out = build(&cells, None);
        assert_eq!(out.text, "a界 b");
        assert_eq!(out.text.chars().count(), cells.len());
        let total: usize = out.styles.iter().map(|r| r.len).sum();
        assert_eq!(total, out.text.len());
    }

    #[test]
    fn combining_chars_follow_their_base() {
        let mut cells = row("e!");
        cells[0].zerowidth = Some(ZeroWidth { start: 0, len: 1 });
        let zw = ['\u{301}'];
        let mut out = RowRuns::default();
        build_row(
            &cells,
            |c| if c.zerowidth.is_some() { &zw[..] } else { &[] },
            |_| false,
            BG,
            SEL,
            None,
            &mut out,
        );
        assert_eq!(out.text, "e\u{301}!");
        assert_eq!(out.styles[0].len, out.text.len());
    }

    #[test]
    fn cursor_cell_is_inverted_even_on_a_blank() {
        let cells = row("ab   ");
        let cur = CursorCell {
            col: 3,
            width: 1,
            fg: BG,
            bg: FG,
        };
        let out = build(&cells, Some(cur));
        assert_eq!(out.text, "ab  ", "text extends to the cursor cell");
        assert_eq!(
            out.bgs,
            [BgRun {
                col: 3,
                len: 1,
                color: FG
            }]
        );
        assert_eq!(out.styles.last().unwrap().fg, BG);
        let total: usize = out.styles.iter().map(|r| r.len).sum();
        assert_eq!(total, out.text.len());
    }
}
