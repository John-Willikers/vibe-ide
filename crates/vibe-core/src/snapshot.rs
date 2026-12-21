//! Serialize the visible screen of a headless terminal into ANSI bytes.
//!
//! Feeding the bytes into a fresh terminal of the same size reproduces the
//! visible text, colors, attributes, cursor and the input-relevant modes
//! (alt screen, application cursor/keypad, bracketed paste, mouse, focus,
//! kitty keyboard flags).
//! The active kitty keyboard flags are restored (as a single stack entry).
//! Scrollback, the scroll region, tab stops and the title are not.

use std::io::Write;

use alacritty_terminal::Term;
use alacritty_terminal::event::EventListener;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::TermMode;
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::vte::ansi::{Color, NamedColor};

/// Terminal dimensions for `Term::new` / `Term::resize`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TermDims {
    pub cols: usize,
    pub rows: usize,
}

impl Dimensions for TermDims {
    fn total_lines(&self) -> usize {
        self.rows
    }
    fn screen_lines(&self) -> usize {
        self.rows
    }
    fn columns(&self) -> usize {
        self.cols
    }
}

/// Cell flags that map to SGR attributes.
const SGR_FLAGS: Flags = Flags::BOLD
    .union(Flags::DIM)
    .union(Flags::ITALIC)
    .union(Flags::ALL_UNDERLINES)
    .union(Flags::INVERSE)
    .union(Flags::HIDDEN)
    .union(Flags::STRIKEOUT);

/// Private modes restored after drawing, as (mode, DEC number).
const PRIVATE_MODES: [(TermMode, u16); 9] = [
    (TermMode::APP_CURSOR, 1),
    (TermMode::LINE_WRAP, 7),
    (TermMode::MOUSE_REPORT_CLICK, 1000),
    (TermMode::MOUSE_DRAG, 1002),
    (TermMode::MOUSE_MOTION, 1003),
    (TermMode::FOCUS_IN_OUT, 1004),
    (TermMode::UTF8_MOUSE, 1005),
    (TermMode::SGR_MOUSE, 1006),
    (TermMode::BRACKETED_PASTE, 2004),
];

/// Kitty keyboard progressive-enhancement flags, as (mode, protocol bit).
const KITTY_FLAGS: [(TermMode, u8); 5] = [
    (TermMode::DISAMBIGUATE_ESC_CODES, 1),
    (TermMode::REPORT_EVENT_TYPES, 2),
    (TermMode::REPORT_ALTERNATE_KEYS, 4),
    (TermMode::REPORT_ALL_KEYS_AS_ESC, 8),
    (TermMode::REPORT_ASSOCIATED_TEXT, 16),
];

fn kitty_flags(mode: TermMode) -> u8 {
    KITTY_FLAGS
        .iter()
        .filter(|(m, _)| mode.contains(*m))
        .map(|(_, bit)| bit)
        .sum()
}

/// SGR-relevant part of a cell.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Pen {
    fg: Color,
    bg: Color,
    flags: Flags,
}

impl Pen {
    const DEFAULT: Pen = Pen {
        fg: Color::Named(NamedColor::Foreground),
        bg: Color::Named(NamedColor::Background),
        flags: Flags::empty(),
    };

    fn of(cell: &Cell) -> Pen {
        Pen {
            fg: cell.fg,
            bg: cell.bg,
            flags: cell.flags & SGR_FLAGS,
        }
    }

    /// Full `CSI 0;...m` for this pen (reset first, so it never depends on
    /// the previous state).
    fn write_sgr(&self, out: &mut Vec<u8>) {
        let mut p: Vec<String> = vec!["0".into()];
        let f = self.flags;
        for (flag, code) in [
            (Flags::BOLD, "1"),
            (Flags::DIM, "2"),
            (Flags::ITALIC, "3"),
            (Flags::INVERSE, "7"),
            (Flags::HIDDEN, "8"),
            (Flags::STRIKEOUT, "9"),
        ] {
            if f.contains(flag) {
                p.push(code.into());
            }
        }
        for (flag, code) in [
            (Flags::UNDERLINE, "4"),
            (Flags::DOUBLE_UNDERLINE, "4:2"),
            (Flags::UNDERCURL, "4:3"),
            (Flags::DOTTED_UNDERLINE, "4:4"),
            (Flags::DASHED_UNDERLINE, "4:5"),
        ] {
            if f.contains(flag) {
                p.push(code.into());
            }
        }
        if let Some(c) = color_param(self.fg, false) {
            p.push(c);
        }
        if let Some(c) = color_param(self.bg, true) {
            p.push(c);
        }
        let _ = write!(out, "\x1b[{}m", p.join(";"));
    }
}

/// SGR parameter for a color; `None` for the default color.
fn color_param(color: Color, bg: bool) -> Option<String> {
    let (base, bright, ext) = if bg { (40, 100, 48) } else { (30, 90, 38) };
    match color {
        Color::Spec(rgb) => Some(format!("{ext};2;{};{};{}", rgb.r, rgb.g, rgb.b)),
        Color::Indexed(i) => Some(format!("{ext};5;{i}")),
        Color::Named(n) => {
            let i = n as usize;
            if i < 8 {
                Some((base + i).to_string())
            } else if i < 16 {
                Some((bright + i - 8).to_string())
            } else if (NamedColor::DimBlack as usize..=NamedColor::DimWhite as usize).contains(&i) {
                Some((base + i - NamedColor::DimBlack as usize).to_string())
            } else {
                None // Foreground / Background / Cursor / Bright|DimForeground
            }
        }
    }
}

fn is_blank(cell: &Cell) -> bool {
    cell.c == ' ' && Pen::of(cell) == Pen::DEFAULT && cell.zerowidth().is_none_or(|z| z.is_empty())
}

fn cup(out: &mut Vec<u8>, line: usize, col: usize) {
    let _ = write!(out, "\x1b[{};{}H", line + 1, col + 1);
}

/// Write one cell's glyph (with SGR if the pen changed). Spacer cells for
/// wide chars are skipped: the receiving terminal recreates them.
fn put_cell(out: &mut Vec<u8>, pen: &mut Pen, cell: &Cell) {
    if cell
        .flags
        .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
    {
        return;
    }
    let next = Pen::of(cell);
    if next != *pen {
        next.write_sgr(out);
        *pen = next;
    }
    let mut buf = [0u8; 4];
    out.extend_from_slice(cell.c.encode_utf8(&mut buf).as_bytes());
    for z in cell.zerowidth().unwrap_or(&[]) {
        out.extend_from_slice(z.encode_utf8(&mut buf).as_bytes());
    }
}

/// ANSI bytes that redraw `term`'s visible screen. See the module docs.
pub fn snapshot<T: EventListener>(term: &Term<T>) -> Vec<u8> {
    let grid = term.grid();
    let mode = *term.mode();
    let (rows, cols) = (grid.screen_lines(), grid.columns());
    let mut out = Vec::with_capacity(rows * (cols + 16));

    // Normalize the receiving terminal: right screen, hidden cursor while
    // drawing, no scroll region / origin / insert mode, ASCII charset,
    // autowrap on, blank screen, cursor home.
    let alt = mode.contains(TermMode::ALT_SCREEN);
    out.extend_from_slice(if alt { b"\x1b[?1049h" } else { b"\x1b[?1049l" });
    out.extend_from_slice(b"\x1b[?25l\x1b[r\x1b[?6l\x1b[4l\x1b(B\x1b[?7h");
    out.extend_from_slice(b"\x1b[0m\x1b[2J\x1b[H");

    let mut pen = Pen::DEFAULT;
    let mut need_cup = true;
    let mut prev_wrapped = false;
    for line in 0..rows {
        let row = &grid[Line(line as i32)];
        // A soft-wrapped row is printed to its full width and the next row
        // continues without a CUP, so the receiver wraps (and marks the
        // row) itself.
        let wraps = line + 1 < rows && row[Column(cols - 1)].flags.contains(Flags::WRAPLINE);
        let mut end = if wraps {
            cols
        } else {
            (0..cols)
                .rev()
                .find(|&c| !is_blank(&row[Column(c)]))
                .map_or(0, |c| c + 1)
        };
        if prev_wrapped {
            end = end.max(1);
        }
        prev_wrapped = wraps;
        if end == 0 {
            need_cup = true;
            continue;
        }
        if need_cup {
            cup(&mut out, line, 0);
        }
        for col in 0..end {
            put_cell(&mut out, &mut pen, &row[Column(col)]);
        }
        need_cup = !wraps;
    }

    // Cursor. If the cursor is in the "pending wrap" state (just printed the
    // last column), reprint that cell so the receiver is in the same state.
    let cursor = &grid.cursor;
    let (line, col) = (cursor.point.line.0 as usize, cursor.point.column.0);
    if cursor.input_needs_wrap {
        let row = &grid[cursor.point.line];
        let col = if col > 0 && row[Column(col)].flags.contains(Flags::WIDE_CHAR_SPACER) {
            col - 1
        } else {
            col
        };
        cup(&mut out, line, col);
        put_cell(&mut out, &mut pen, &row[Column(col)]);
    } else {
        cup(&mut out, line, col);
    }
    // The pen the program is currently printing with.
    Pen::of(&cursor.template).write_sgr(&mut out);

    // Input-relevant modes, then cursor visibility last.
    out.extend_from_slice(if mode.contains(TermMode::APP_KEYPAD) {
        b"\x1b="
    } else {
        b"\x1b>"
    });
    for (m, n) in PRIVATE_MODES {
        let hl = if mode.contains(m) { 'h' } else { 'l' };
        let _ = write!(out, "\x1b[?{n}{hl}");
    }
    // Kitty keyboard protocol: empty the receiver's flag stack, then push
    // the active flags, so both the active mode and what a `CSI ? u` query
    // reports match. Needs `kitty_keyboard` enabled on the receiving Term.
    out.extend_from_slice(b"\x1b[<65535u");
    let kitty = kitty_flags(mode);
    if kitty != 0 {
        let _ = write!(out, "\x1b[>{kitty}u");
    }
    let show = if mode.contains(TermMode::SHOW_CURSOR) {
        'h'
    } else {
        'l'
    };
    let _ = write!(out, "\x1b[?25{show}");
    out
}

#[cfg(test)]
mod tests {
    use alacritty_terminal::event::VoidListener;
    use alacritty_terminal::term::Config;
    use alacritty_terminal::vte::ansi::{Processor, Rgb};

    use super::*;

    const COLS: usize = 40;
    const ROWS: usize = 10;

    fn term() -> Term<VoidListener> {
        let config = Config {
            scrolling_history: 0,
            kitty_keyboard: true,
            ..Config::default()
        };
        Term::new(
            config,
            &TermDims {
                cols: COLS,
                rows: ROWS,
            },
            VoidListener,
        )
    }

    fn feed(term: &mut Term<VoidListener>, bytes: &[u8]) {
        Processor::<alacritty_terminal::vte::ansi::StdSyncHandler>::new().advance(term, bytes);
    }

    fn text(term: &Term<VoidListener>) -> Vec<String> {
        let grid = term.grid();
        (0..grid.screen_lines())
            .map(|l| {
                (0..grid.columns())
                    .map(|c| grid[Line(l as i32)][Column(c)].c)
                    .collect()
            })
            .collect()
    }

    fn cell(term: &Term<VoidListener>, line: i32, col: usize) -> Cell {
        term.grid()[Line(line)][Column(col)].clone()
    }

    /// Snapshot `a` into a fresh terminal and return it.
    fn roundtrip(a: &Term<VoidListener>) -> Term<VoidListener> {
        let snap = snapshot(a);
        let mut b = term();
        feed(&mut b, &snap);
        b
    }

    fn assert_same_screen(a: &Term<VoidListener>, b: &Term<VoidListener>) {
        assert_eq!(text(a), text(b));
        assert_eq!(a.grid().cursor.point, b.grid().cursor.point);
        for l in 0..ROWS as i32 {
            for c in 0..COLS {
                let (x, y) = (cell(a, l, c), cell(b, l, c));
                assert_eq!((x.fg, x.bg, x.flags), (y.fg, y.bg, y.flags), "cell {l},{c}");
            }
        }
    }

    #[test]
    fn colored_text_and_cursor_roundtrip() {
        let mut a = term();
        feed(
            &mut a,
            b"plain line\r\n\
              \x1b[1;31mbold red\x1b[0m \x1b[42;30mgreen bg\x1b[0m\r\n\
              \x1b[38;5;208morange256\x1b[0m \x1b[48;2;10;20;30;38;2;200;100;50mtruecolor\x1b[0m\r\n\
              \x1b[3mitalic\x1b[0m \x1b[4munder\x1b[0m \x1b[7minverse\x1b[0m \x1b[95mbright\x1b[0m\r\n\
              \x1b[8;5Hmoved\x1b[3;30H",
        );
        let b = roundtrip(&a);
        assert_same_screen(&a, &b);
        assert!(text(&b)[1].starts_with("bold red green bg"));
        assert_eq!(b.grid().cursor.point.line, Line(2));
        assert_eq!(b.grid().cursor.point.column, Column(29));

        let red = cell(&b, 1, 0);
        assert_eq!(red.fg, Color::Named(NamedColor::Red));
        assert!(red.flags.contains(Flags::BOLD));
        assert_eq!(cell(&b, 1, 9).bg, Color::Named(NamedColor::Green));
        assert_eq!(cell(&b, 2, 0).fg, Color::Indexed(208));
        assert_eq!(
            cell(&b, 2, 10).bg,
            Color::Spec(Rgb {
                r: 10,
                g: 20,
                b: 30
            })
        );
        assert_eq!(
            cell(&b, 2, 10).fg,
            Color::Spec(Rgb {
                r: 200,
                g: 100,
                b: 50
            })
        );
        assert_eq!(cell(&b, 7, 4).c, 'm');
    }

    #[test]
    fn full_width_rows_do_not_scroll() {
        let mut a = term();
        for i in 0..ROWS {
            let ch = (b'a' + i as u8) as char;
            let row: String = std::iter::repeat_n(ch, COLS).collect();
            feed(&mut a, row.as_bytes());
        }
        let mut b = roundtrip(&a);
        assert_same_screen(&a, &b);
        assert!(text(&b)[0].starts_with("aaaa"));
        assert!(text(&b)[ROWS - 1].starts_with("jjjj"));
        // Both are in the pending-wrap state: the next char wraps and scrolls.
        feed(&mut a, b"Z");
        feed(&mut b, b"Z");
        assert_same_screen(&a, &b);
        assert!(text(&b)[ROWS - 1].starts_with('Z'));
    }

    #[test]
    fn wide_chars_roundtrip() {
        let mut a = term();
        feed(&mut a, "日本語 ok\r\nnext".as_bytes());
        let b = roundtrip(&a);
        assert_same_screen(&a, &b);
    }

    #[test]
    fn alt_screen_hidden_cursor_and_modes() {
        let mut a = term();
        feed(&mut a, b"main screen text\r\n");
        feed(
            &mut a,
            b"\x1b[?1049h\x1b[?25l\x1b[?1h\x1b[?2004h\x1b[2;3Htui",
        );
        let b = roundtrip(&a);
        assert!(b.mode().contains(TermMode::ALT_SCREEN));
        assert!(!b.mode().contains(TermMode::SHOW_CURSOR));
        assert!(b.mode().contains(TermMode::APP_CURSOR));
        assert!(b.mode().contains(TermMode::BRACKETED_PASTE));
        assert_same_screen(&a, &b);
    }

    fn kitty_flags(t: &Term<VoidListener>) -> TermMode {
        *t.mode() & TermMode::KITTY_KEYBOARD_PROTOCOL
    }

    #[test]
    fn kitty_keyboard_flags_roundtrip() {
        let mut a = term();
        // Disambiguate (1) + report alternate keys (4), as Claude Code does.
        feed(&mut a, b"prompt> \x1b[>5u");
        let b = roundtrip(&a);
        assert_eq!(
            kitty_flags(&b),
            TermMode::DISAMBIGUATE_ESC_CODES | TermMode::REPORT_ALTERNATE_KEYS
        );
        assert_eq!(kitty_flags(&a), kitty_flags(&b));
        assert_same_screen(&a, &b);

        // In the alt screen too.
        let mut a = term();
        feed(&mut a, b"\x1b[?1049h\x1b[>1u");
        let b = roundtrip(&a);
        assert!(b.mode().contains(TermMode::ALT_SCREEN));
        assert_eq!(kitty_flags(&b), TermMode::DISAMBIGUATE_ESC_CODES);
    }

    #[test]
    fn snapshot_clears_stale_kitty_flags() {
        let a = term(); // legacy key mode
        let mut b = term();
        feed(&mut b, b"\x1b[>31u\x1b[>3u");
        feed(&mut b, &snapshot(&a));
        assert_eq!(kitty_flags(&b), TermMode::empty());
        // Nothing left on the stack to pop back to.
        feed(&mut b, b"\x1b[<1u");
        assert_eq!(kitty_flags(&b), TermMode::empty());
    }

    #[test]
    fn snapshot_resets_a_dirty_terminal() {
        let mut a = term();
        feed(&mut a, b"fresh");
        // A reused client terminal: stuck in alt screen with junk on it.
        let mut b = term();
        feed(&mut b, b"\x1b[?1049h\x1b[41mjunk junk junk\x1b[?2004h");
        feed(&mut b, &snapshot(&a));
        assert!(!b.mode().contains(TermMode::ALT_SCREEN));
        assert!(!b.mode().contains(TermMode::BRACKETED_PASTE));
        assert_same_screen(&a, &b);
    }

    #[test]
    fn snapshot_restores_pen_colors() {
        let mut a = term();
        // A program sets a color and keeps printing after the snapshot.
        feed(&mut a, b"x\x1b[33m");
        let mut b = roundtrip(&a);
        feed(&mut a, b"y");
        feed(&mut b, b"y");
        assert_eq!(cell(&b, 0, 1).fg, Color::Named(NamedColor::Yellow));
        assert_same_screen(&a, &b);
    }
}
