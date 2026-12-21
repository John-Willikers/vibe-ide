//! The terminal model: an `alacritty_terminal::Term` fed with PTY output and
//! flattened into a renderable [`Frame`].

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use alacritty_terminal::Term;
use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{Config, TermMode, point_to_viewport, viewport_to_point};
use alacritty_terminal::vte::ansi::{
    Color, CursorShape as AnsiCursorShape, NamedColor, Processor, Rgb,
};

use crate::input::TermModeSnapshot;
use crate::palette::{Palette, dim};

/// Terminal size for `Term::new` / `Term::resize`.
#[derive(Debug, Clone, Copy)]
struct TermSize {
    cols: usize,
    rows: usize,
}

impl Dimensions for TermSize {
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

#[derive(Debug, Default)]
struct ListenerState {
    title: Option<String>,
    bell: bool,
    clipboard: Option<String>,
    dropped_replies: u64,
}

/// Event sink of the client-side `Term`.
///
/// The daemon's own terminal answers every query, so all replies the client
/// terminal would produce (`PtyWrite`, `ColorRequest`, `TextAreaSizeRequest`,
/// `ClipboardLoad`) are dropped here and only counted.
#[derive(Debug, Clone, Default)]
struct Listener(Arc<Mutex<ListenerState>>);

impl Listener {
    fn state(&self) -> MutexGuard<'_, ListenerState> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        let mut s = self.state();
        match event {
            Event::Title(t) => s.title = Some(t),
            Event::ResetTitle => s.title = None,
            Event::Bell => s.bell = true,
            Event::ClipboardStore(_, text) => s.clipboard = Some(text),
            Event::PtyWrite(_)
            | Event::ColorRequest(..)
            | Event::TextAreaSizeRequest(_)
            | Event::ClipboardLoad(..) => s.dropped_replies += 1,
            _ => {}
        }
    }
}

/// How a selection grows from its anchor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionKind {
    /// Character-wise.
    Simple,
    /// Whole words (double click).
    Word,
    /// Whole lines (triple click).
    Line,
    /// Rectangular block.
    Block,
}

/// A position in the visible viewport (row 0 = top of the view). `side` is
/// the half of the cell the pointer is over; it decides whether the cell is
/// included at the ends of a simple selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewportPoint {
    pub row: usize,
    pub col: usize,
    pub side: Side,
}

impl ViewportPoint {
    pub fn new(row: usize, col: usize) -> Self {
        ViewportPoint {
            row,
            col,
            side: Side::Left,
        }
    }
    pub fn with_side(mut self, side: Side) -> Self {
        self.side = side;
        self
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum UnderlineKind {
    #[default]
    None,
    Single,
    Double,
    Curl,
    Dotted,
    Dashed,
}

/// Rendering attributes of a cell. Colors in [`Cell`] already account for
/// inverse, dim and hidden; these flags are for font and decoration choice.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CellFlags {
    pub bold: bool,
    pub italic: bool,
    pub dim: bool,
    pub underline: UnderlineKind,
    pub strikeout: bool,
    /// The cell had SGR 7; fg/bg are already swapped.
    pub inverse: bool,
    /// The cell had SGR 8; fg is already equal to bg.
    pub hidden: bool,
    /// First half of a double-width char (draw it over two cells).
    pub wide: bool,
    /// Second half of a double-width char (draw nothing).
    pub wide_spacer: bool,
    /// Inside the current selection.
    pub selected: bool,
}

/// Index range into [`Frame::zerowidth`] for combining characters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZeroWidth {
    pub start: u32,
    pub len: u32,
}

/// One rendered cell with resolved colors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cell {
    pub ch: char,
    pub zerowidth: Option<ZeroWidth>,
    pub fg: Rgb,
    pub bg: Rgb,
    /// Underline color (defaults to `fg`).
    pub underline_color: Rgb,
    pub flags: CellFlags,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CursorShape {
    #[default]
    Block,
    Beam,
    Underline,
    Hidden,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Cursor {
    /// Viewport position (meaningful only when `visible`).
    pub row: usize,
    pub col: usize,
    pub shape: CursorShape,
    pub blinking: bool,
    /// Shown by the program and inside the viewport (not scrolled away).
    pub visible: bool,
    /// Cursor sits on a double-width char.
    pub wide: bool,
    pub color: Rgb,
}

/// Selection in viewport coordinates, clipped to the viewport. `end` is
/// inclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameSelection {
    pub start: (usize, usize),
    pub end: (usize, usize),
    pub block: bool,
}

/// A full snapshot of the visible viewport, ready to paint.
#[derive(Debug, Clone, Default)]
pub struct Frame {
    pub cols: usize,
    pub rows: usize,
    /// `rows * cols` cells, row-major.
    pub cells: Vec<Cell>,
    /// Storage for combining characters referenced by [`Cell::zerowidth`].
    pub zerowidth: Vec<char>,
    pub cursor: Cursor,
    pub selection: Option<FrameSelection>,
    /// Lines scrolled back into history (0 = live bottom).
    pub display_offset: usize,
    /// Lines of history available.
    pub history_size: usize,
    /// Effective default background (palette or OSC 11), for clearing.
    pub background: Rgb,
    pub foreground: Rgb,
    pub mode: TermModeSnapshot,
}

impl Frame {
    pub fn row(&self, row: usize) -> &[Cell] {
        &self.cells[row * self.cols..(row + 1) * self.cols]
    }

    pub fn cell(&self, row: usize, col: usize) -> &Cell {
        &self.cells[row * self.cols + col]
    }

    /// Combining characters attached to `cell`.
    pub fn zerowidth_of(&self, cell: &Cell) -> &[char] {
        match cell.zerowidth {
            Some(z) => &self.zerowidth[z.start as usize..(z.start + z.len) as usize],
            None => &[],
        }
    }

    /// Text of a row (wide-char spacers skipped, trailing blanks trimmed).
    pub fn row_text(&self, row: usize) -> String {
        let mut s = String::with_capacity(self.cols);
        for c in self.row(row) {
            if c.flags.wide_spacer {
                continue;
            }
            s.push(c.ch);
            s.extend(self.zerowidth_of(c));
        }
        s.truncate(s.trim_end().len());
        s
    }

    /// All rows joined with `\n`.
    pub fn text(&self) -> String {
        (0..self.rows)
            .map(|r| self.row_text(r))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Client-side terminal model. See the crate docs.
pub struct TermModel {
    term: Term<Listener>,
    parser: Processor,
    listener: Listener,
    palette: Palette,
    config: Config,
}

fn clamp_size(cols: u16, rows: u16) -> TermSize {
    TermSize {
        cols: (cols as usize).max(2),
        rows: (rows as usize).max(1),
    }
}

impl TermModel {
    pub fn new(cols: u16, rows: u16, scrollback_lines: usize) -> Self {
        let config = Config {
            scrolling_history: scrollback_lines,
            // Track kitty keyboard flags so input can be encoded for them.
            // Replies to kitty queries are dropped like every other reply.
            kitty_keyboard: true,
            ..Config::default()
        };
        let listener = Listener::default();
        let term = Term::new(config.clone(), &clamp_size(cols, rows), listener.clone());
        TermModel {
            term,
            parser: Processor::new(),
            listener,
            palette: Palette::default(),
            config,
        }
    }

    /// Feed raw PTY output.
    pub fn feed(&mut self, bytes: &[u8]) {
        self.poll_sync_timeout(Instant::now());
        self.parser.advance(&mut self.term, bytes);
    }

    /// When a synchronized update (DEC mode 2026) is buffering output, the
    /// instant at which it must be flushed even without its end marker.
    /// The GUI should call [`poll_sync_timeout`](Self::poll_sync_timeout)
    /// at that time.
    pub fn sync_deadline(&self) -> Option<Instant> {
        self.parser.sync_timeout().sync_timeout()
    }

    /// Flush a synchronized update whose deadline passed. Returns `true` if
    /// anything was flushed.
    pub fn poll_sync_timeout(&mut self, now: Instant) -> bool {
        match self.sync_deadline() {
            Some(d) if now >= d => {
                self.parser.stop_sync(&mut self.term);
                true
            }
            _ => false,
        }
    }

    /// Flush any pending synchronized update immediately.
    pub fn flush_sync(&mut self) {
        if self.sync_deadline().is_some() {
            self.parser.stop_sync(&mut self.term);
        }
    }

    pub fn resize(&mut self, cols: u16, rows: u16) {
        self.term.resize(clamp_size(cols, rows));
    }

    /// `(cols, rows)`.
    pub fn size(&self) -> (u16, u16) {
        (self.term.columns() as u16, self.term.screen_lines() as u16)
    }

    /// Replace all state with a fresh terminal of the current size, then
    /// feed `snapshot` (ANSI bytes from the daemon that redraw the screen).
    /// The title is kept; scrollback and selection are lost.
    ///
    /// The daemon's snapshot also restores the kitty keyboard flags
    /// (`CSI < 65535 u` then `CSI > flags u`), so key encoding stays in
    /// kitty mode across reconnects.
    pub fn reset_with_snapshot(&mut self, snapshot: &[u8]) {
        let size = TermSize {
            cols: self.term.columns(),
            rows: self.term.screen_lines(),
        };
        self.term = Term::new(self.config.clone(), &size, self.listener.clone());
        self.parser = Processor::new();
        self.parser.advance(&mut self.term, snapshot);
        // The snapshot's leading ED 2 makes alacritty push the (blank)
        // screen into history; a reset view starts with none.
        self.term.grid_mut().clear_history();
    }

    pub fn palette(&self) -> &Palette {
        &self.palette
    }

    pub fn set_palette(&mut self, palette: Palette) {
        self.palette = palette;
    }

    /// Current modes, for the input encoders.
    pub fn mode(&self) -> TermModeSnapshot {
        TermModeSnapshot(*self.term.mode())
    }

    /// Window title set by the program (OSC 0/2), if any.
    pub fn title(&self) -> Option<String> {
        self.listener.state().title.clone()
    }

    /// Whether the bell rang since the last call.
    pub fn take_bell(&mut self) -> bool {
        std::mem::take(&mut self.listener.state().bell)
    }

    /// Text the program asked to copy (OSC 52), since the last call.
    ///
    /// This is untrusted program output: the GUI must apply a policy (or ask
    /// the user to confirm) before writing it to the system clipboard.
    pub fn take_clipboard_store(&mut self) -> Option<String> {
        self.listener.state().clipboard.take()
    }

    /// Number of terminal replies dropped (DSR, DA, color queries, ...).
    pub fn dropped_replies(&self) -> u64 {
        self.listener.state().dropped_replies
    }

    // ---------- scrollback ----------

    /// Scroll the view; positive `lines` moves up into history.
    pub fn scroll(&mut self, lines: i32) {
        self.term.scroll_display(Scroll::Delta(lines));
    }

    pub fn scroll_to_bottom(&mut self) {
        self.term.scroll_display(Scroll::Bottom);
    }

    pub fn display_offset(&self) -> usize {
        self.term.grid().display_offset()
    }

    /// Call before sending user input: snaps the view back to the bottom.
    pub fn on_user_input(&mut self) {
        if self.display_offset() != 0 {
            self.scroll_to_bottom();
        }
    }

    // ---------- selection ----------

    fn grid_point(&self, p: ViewportPoint) -> Point {
        let row = p.row.min(self.term.screen_lines() - 1);
        let col = p.col.min(self.term.columns() - 1);
        viewport_to_point(self.display_offset(), Point::new(row, Column(col)))
    }

    pub fn start_selection(&mut self, point: ViewportPoint, kind: SelectionKind) {
        let ty = match kind {
            SelectionKind::Simple => SelectionType::Simple,
            SelectionKind::Word => SelectionType::Semantic,
            SelectionKind::Line => SelectionType::Lines,
            SelectionKind::Block => SelectionType::Block,
        };
        let gp = self.grid_point(point);
        self.term.selection = Some(Selection::new(ty, gp, point.side));
    }

    pub fn update_selection(&mut self, point: ViewportPoint) {
        let gp = self.grid_point(point);
        if let Some(sel) = self.term.selection.as_mut() {
            sel.update(gp, point.side);
        }
    }

    pub fn clear_selection(&mut self) {
        self.term.selection = None;
    }

    pub fn has_selection(&self) -> bool {
        self.term.selection.as_ref().is_some_and(|s| !s.is_empty())
    }

    pub fn selection_text(&self) -> Option<String> {
        self.term.selection_to_string().filter(|s| !s.is_empty())
    }

    // ---------- rendering ----------

    /// Render the visible viewport into a new [`Frame`].
    pub fn render(&self) -> Frame {
        let mut f = Frame::default();
        self.render_into(&mut f);
        f
    }

    /// Render into an existing frame, reusing its allocations.
    pub fn render_into(&self, f: &mut Frame) {
        let term = &self.term;
        let grid = term.grid();
        let colors = term.colors();
        let pal = &self.palette;
        let (rows, cols) = (grid.screen_lines(), grid.columns());
        let offset = grid.display_offset();
        let selection = term.selection.as_ref().and_then(|s| s.to_range(term));

        f.cols = cols;
        f.rows = rows;
        f.cells.clear();
        f.cells.reserve(rows * cols);
        f.zerowidth.clear();
        f.display_offset = offset;
        f.history_size = grid.history_size();
        f.background = pal.resolve(Color::Named(NamedColor::Background), colors);
        f.foreground = pal.resolve(Color::Named(NamedColor::Foreground), colors);
        f.mode = self.mode();

        for row in 0..rows {
            let line = Line(row as i32 - offset as i32);
            let grow = &grid[line];
            for col in 0..cols {
                let c = &grow[Column(col)];
                let fl = c.flags;
                let mut fg = pal.resolve(c.fg, colors);
                let mut bg = pal.resolve(c.bg, colors);
                if fl.contains(Flags::DIM) {
                    fg = dim(fg);
                }
                if fl.contains(Flags::INVERSE) {
                    std::mem::swap(&mut fg, &mut bg);
                }
                let underline_color = c.underline_color().map_or(fg, |u| pal.resolve(u, colors));
                let underline_color = if fl.contains(Flags::HIDDEN) {
                    bg
                } else {
                    underline_color
                };
                if fl.contains(Flags::HIDDEN) {
                    fg = bg;
                }
                let underline = if fl.contains(Flags::DOUBLE_UNDERLINE) {
                    UnderlineKind::Double
                } else if fl.contains(Flags::UNDERCURL) {
                    UnderlineKind::Curl
                } else if fl.contains(Flags::DOTTED_UNDERLINE) {
                    UnderlineKind::Dotted
                } else if fl.contains(Flags::DASHED_UNDERLINE) {
                    UnderlineKind::Dashed
                } else if fl.contains(Flags::UNDERLINE) {
                    UnderlineKind::Single
                } else {
                    UnderlineKind::None
                };
                let spacer = fl.contains(Flags::WIDE_CHAR_SPACER);
                let ch = if spacer
                    || fl.contains(Flags::LEADING_WIDE_CHAR_SPACER)
                    || c.c == '\0'
                    || c.c.is_control()
                {
                    ' '
                } else {
                    c.c
                };
                let zerowidth = match c.zerowidth() {
                    Some(z) if !z.is_empty() => {
                        let start = f.zerowidth.len() as u32;
                        f.zerowidth.extend_from_slice(z);
                        Some(ZeroWidth {
                            start,
                            len: z.len() as u32,
                        })
                    }
                    _ => None,
                };
                let selected = selection
                    .as_ref()
                    .is_some_and(|s| s.contains(Point::new(line, Column(col))));
                f.cells.push(Cell {
                    ch,
                    zerowidth,
                    fg,
                    bg,
                    underline_color,
                    flags: CellFlags {
                        bold: fl.contains(Flags::BOLD),
                        italic: fl.contains(Flags::ITALIC),
                        dim: fl.contains(Flags::DIM),
                        underline,
                        strikeout: fl.contains(Flags::STRIKEOUT),
                        inverse: fl.contains(Flags::INVERSE),
                        hidden: fl.contains(Flags::HIDDEN),
                        wide: fl.contains(Flags::WIDE_CHAR),
                        wide_spacer: spacer,
                        selected,
                    },
                });
            }
        }

        // Cursor.
        let mut cpoint = grid.cursor.point;
        if grid[cpoint].flags.contains(Flags::WIDE_CHAR_SPACER) && cpoint.column.0 > 0 {
            cpoint.column -= 1;
        }
        let style = term.cursor_style();
        let shown = term.mode().contains(TermMode::SHOW_CURSOR);
        let shape = match style.shape {
            _ if !shown => CursorShape::Hidden,
            AnsiCursorShape::Block | AnsiCursorShape::HollowBlock => CursorShape::Block,
            AnsiCursorShape::Beam => CursorShape::Beam,
            AnsiCursorShape::Underline => CursorShape::Underline,
            AnsiCursorShape::Hidden => CursorShape::Hidden,
        };
        let vp = point_to_viewport(offset, cpoint);
        f.cursor = Cursor {
            row: vp.map_or(0, |p| p.line),
            col: vp.map_or(0, |p| p.column.0),
            shape,
            blinking: style.blinking,
            visible: shape != CursorShape::Hidden && vp.is_some_and(|p| p.line < rows),
            wide: grid[cpoint].flags.contains(Flags::WIDE_CHAR),
            color: pal.resolve(Color::Named(NamedColor::Cursor), colors),
        };

        // Selection in viewport coordinates, clipped.
        f.selection = selection.and_then(|s| {
            let top = Line(-(offset as i32));
            let bottom = top + (rows as i32 - 1);
            if s.end.line < top || s.start.line > bottom {
                return None;
            }
            // Clip to the viewport (block selections keep their columns).
            let start = if s.start.line < top {
                Point::new(
                    top,
                    if s.is_block {
                        s.start.column
                    } else {
                        Column(0)
                    },
                )
            } else {
                s.start
            };
            let end = if s.end.line > bottom {
                let col = if s.is_block {
                    s.end.column
                } else {
                    Column(cols - 1)
                };
                Point::new(bottom, col)
            } else {
                s.end
            };
            let a = point_to_viewport(offset, start)?;
            let b = point_to_viewport(offset, end)?;
            Some(FrameSelection {
                start: (a.line, a.column.0),
                end: (b.line, b.column.0),
                block: s.is_block,
            })
        });
    }
}

#[cfg(test)]
mod tests;
