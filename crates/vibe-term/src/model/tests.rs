use super::*;
use crate::input::{Key, Modifiers, encode_key};

fn rgb(h: u32) -> Rgb {
    Rgb {
        r: (h >> 16) as u8,
        g: (h >> 8) as u8,
        b: h as u8,
    }
}

fn model(cols: u16, rows: u16) -> TermModel {
    TermModel::new(cols, rows, 100)
}

fn fed(cols: u16, rows: u16, bytes: &[u8]) -> TermModel {
    let mut m = model(cols, rows);
    m.feed(bytes);
    m
}

// ---------- basic feed / render ----------

#[test]
fn plain_text_renders() {
    let m = fed(20, 4, b"hello\r\nworld");
    let f = m.render();
    assert_eq!((f.cols, f.rows), (20, 4));
    assert_eq!(f.cells.len(), 80);
    assert_eq!(f.row_text(0), "hello");
    assert_eq!(f.row_text(1), "world");
    assert_eq!(f.row_text(2), "");
    assert_eq!(m.size(), (20, 4));
}

#[test]
fn default_colors() {
    let f = fed(10, 2, b"x").render();
    let c = f.cell(0, 0);
    assert_eq!(c.fg, rgb(0xd4d4d4));
    assert_eq!(c.bg, rgb(0x1e1e1e));
    assert_eq!(f.background, rgb(0x1e1e1e));
    assert_eq!(f.foreground, rgb(0xd4d4d4));
}

#[test]
fn sgr_colors_resolved() {
    let f = fed(
        20,
        2,
        b"\x1b[31mR\x1b[42mG\x1b[0m\x1b[38;5;208mO\x1b[38;2;1;2;3mT\x1b[91mB",
    )
    .render();
    assert_eq!(f.cell(0, 0).fg, rgb(0xcd0000));
    assert_eq!(f.cell(0, 1).bg, rgb(0x00cd00));
    assert_eq!(f.cell(0, 2).fg, rgb(0xff8700));
    assert_eq!(f.cell(0, 2).bg, rgb(0x1e1e1e));
    assert_eq!(f.cell(0, 3).fg, rgb(0x010203));
    assert_eq!(f.cell(0, 4).fg, rgb(0xff0000));
}

#[test]
fn inverse_is_applied() {
    let f = fed(10, 2, b"\x1b[7mI\x1b[27m\x1b[31;7mJ").render();
    let i = f.cell(0, 0);
    assert_eq!((i.fg, i.bg), (rgb(0x1e1e1e), rgb(0xd4d4d4)));
    assert!(i.flags.inverse);
    let j = f.cell(0, 1);
    assert_eq!((j.fg, j.bg), (rgb(0x1e1e1e), rgb(0xcd0000)));
}

#[test]
fn dim_and_hidden_applied() {
    let f = fed(10, 2, b"\x1b[2mD\x1b[0m\x1b[8mH").render();
    let d = f.cell(0, 0);
    assert!(d.flags.dim);
    assert_eq!(d.fg, crate::palette::dim(rgb(0xd4d4d4)));
    let h = f.cell(0, 1);
    assert!(h.flags.hidden);
    assert_eq!(h.fg, h.bg);
}

#[test]
fn attributes() {
    let f = fed(
        20,
        2,
        b"\x1b[1mb\x1b[0;3mi\x1b[0;4mu\x1b[0;4:3mc\x1b[0;4:2md\x1b[0;9ms\x1b[0mn",
    )
    .render();
    assert!(f.cell(0, 0).flags.bold);
    assert!(f.cell(0, 1).flags.italic);
    assert_eq!(f.cell(0, 2).flags.underline, UnderlineKind::Single);
    assert_eq!(f.cell(0, 3).flags.underline, UnderlineKind::Curl);
    assert_eq!(f.cell(0, 4).flags.underline, UnderlineKind::Double);
    assert!(f.cell(0, 5).flags.strikeout);
    assert_eq!(f.cell(0, 6).flags, CellFlags::default());
}

#[test]
fn osc_color_overrides_honoured() {
    // OSC 4 sets palette entry 1; OSC 11 the default background.
    let f = fed(
        10,
        2,
        b"\x1b]4;1;rgb:12/34/56\x07\x1b]11;rgb:00/00/80\x07\x1b[31mR\x1b[0m.",
    )
    .render();
    assert_eq!(f.cell(0, 0).fg, rgb(0x123456));
    assert_eq!(f.cell(0, 1).bg, rgb(0x000080));
    assert_eq!(f.background, rgb(0x000080));
}

#[test]
fn custom_palette() {
    let mut m = fed(10, 2, b"\x1b[32mG");
    let mut p = Palette::default();
    p.ansi[2] = rgb(0x00aa00);
    m.set_palette(p);
    assert_eq!(m.render().cell(0, 0).fg, rgb(0x00aa00));
}

#[test]
fn wide_chars() {
    let f = fed(10, 2, "你a".as_bytes()).render();
    assert_eq!(f.cell(0, 0).ch, '你');
    assert!(f.cell(0, 0).flags.wide);
    assert!(f.cell(0, 1).flags.wide_spacer);
    assert_eq!(f.cell(0, 1).ch, ' ');
    assert_eq!(f.cell(0, 2).ch, 'a');
    assert_eq!(f.row_text(0), "你a");
}

#[test]
fn combining_chars() {
    let f = fed(10, 2, "e\u{301}x".as_bytes()).render();
    let c = f.cell(0, 0);
    assert_eq!(c.ch, 'e');
    assert_eq!(f.zerowidth_of(c), &['\u{301}']);
    assert_eq!(f.cell(0, 1).ch, 'x');
    assert_eq!(f.row_text(0), "e\u{301}x");
}

// ---------- cursor ----------

#[test]
fn cursor_position() {
    let f = fed(20, 10, b"ab\x1b[5;10H").render();
    assert_eq!((f.cursor.row, f.cursor.col), (4, 9));
    assert!(f.cursor.visible);
    assert_eq!(f.cursor.shape, CursorShape::Block);
    assert_eq!(f.cursor.color, rgb(0xd4d4d4));
}

#[test]
fn cursor_shapes_decscusr() {
    let mut m = model(10, 3);
    m.feed(b"\x1b[6 q");
    assert_eq!(m.render().cursor.shape, CursorShape::Beam);
    assert!(!m.render().cursor.blinking);
    m.feed(b"\x1b[3 q");
    let c = m.render().cursor;
    assert_eq!(c.shape, CursorShape::Underline);
    assert!(c.blinking);
    m.feed(b"\x1b[2 q");
    assert_eq!(m.render().cursor.shape, CursorShape::Block);
    m.feed(b"\x1b[?25l");
    let c = m.render().cursor;
    assert_eq!(c.shape, CursorShape::Hidden);
    assert!(!c.visible);
    m.feed(b"\x1b[?25h");
    assert!(m.render().cursor.visible);
}

#[test]
fn cursor_on_wide_char() {
    let f = fed(10, 2, "你\x1b[1;2H".as_bytes()).render();
    assert_eq!(f.cursor.col, 0);
    assert!(f.cursor.wide);
}

// ---------- resize ----------

#[test]
fn resize_changes_size_and_keeps_text() {
    let mut m = fed(20, 5, b"hello\r\nworld");
    m.resize(30, 8);
    assert_eq!(m.size(), (30, 8));
    let f = m.render();
    assert_eq!((f.cols, f.rows), (30, 8));
    assert_eq!(f.cells.len(), 240);
    assert!(f.text().contains("hello"));
    assert!(f.text().contains("world"));
    m.resize(0, 0);
    assert_eq!(m.size(), (2, 1));
}

#[test]
fn resize_shrinking_pushes_into_scrollback() {
    let mut m = model(10, 5);
    m.feed(b"1\r\n2\r\n3\r\n4\r\n5");
    m.resize(10, 2);
    let f = m.render();
    assert_eq!(f.row_text(0), "4");
    assert_eq!(f.row_text(1), "5");
    assert_eq!(f.history_size, 3);
}

// ---------- scrollback ----------

fn numbered(m: &mut TermModel, n: usize) {
    let s: Vec<String> = (0..n).map(|i| format!("line {i}")).collect();
    m.feed(s.join("\r\n").as_bytes());
}

#[test]
fn scrollback_and_display_offset() {
    let mut m = model(20, 5);
    numbered(&mut m, 20);
    let f = m.render();
    assert_eq!(f.row_text(0), "line 15");
    assert_eq!(f.display_offset, 0);
    assert_eq!(f.history_size, 15);

    m.scroll(3);
    let f = m.render();
    assert_eq!(f.display_offset, 3);
    assert_eq!(f.row_text(0), "line 12");
    assert_eq!(f.row_text(4), "line 16");
    // The cursor (on "line 19") is scrolled out of the 5 visible rows.
    assert!(!f.cursor.visible);

    m.scroll(100);
    assert_eq!(m.display_offset(), 15);
    assert_eq!(m.render().row_text(0), "line 0");
    m.scroll(-5);
    assert_eq!(m.display_offset(), 10);

    m.on_user_input();
    assert_eq!(m.display_offset(), 0);
    assert!(m.render().cursor.visible);
}

#[test]
fn scrollback_limit() {
    let mut m = TermModel::new(20, 5, 10);
    numbered(&mut m, 50);
    m.scroll(1000);
    let f = m.render();
    assert_eq!(f.history_size, 10);
    assert_eq!(f.row_text(0), "line 35");
}

#[test]
fn view_stays_put_while_output_arrives() {
    let mut m = model(20, 5);
    numbered(&mut m, 20);
    m.scroll(5);
    assert_eq!(m.render().row_text(0), "line 10");
    m.feed(b"\r\nmore\r\nmore");
    // alacritty keeps the viewport anchored to the same content.
    assert_eq!(m.render().row_text(0), "line 10");
    m.scroll_to_bottom();
    assert_eq!(m.render().row_text(4), "more");
}

// ---------- selection ----------

#[test]
fn simple_selection_across_lines() {
    let mut m = fed(20, 4, b"hello world\r\nsecond line");
    m.start_selection(ViewportPoint::new(0, 6), SelectionKind::Simple);
    m.update_selection(ViewportPoint::new(1, 5).with_side(Side::Right));
    assert_eq!(m.selection_text().as_deref(), Some("world\nsecond"));
    let f = m.render();
    assert!(f.cell(0, 6).flags.selected);
    assert!(!f.cell(0, 5).flags.selected);
    assert!(f.cell(1, 5).flags.selected);
    assert!(!f.cell(1, 6).flags.selected);
    assert_eq!(
        f.selection,
        Some(FrameSelection {
            start: (0, 6),
            end: (1, 5),
            block: false
        })
    );
    m.clear_selection();
    assert_eq!(m.selection_text(), None);
    assert!(!m.has_selection());
    assert_eq!(m.render().selection, None);
}

#[test]
fn word_selection() {
    let mut m = fed(30, 2, b"foo bar_baz qux");
    m.start_selection(ViewportPoint::new(0, 6), SelectionKind::Word);
    assert_eq!(m.selection_text().as_deref(), Some("bar_baz"));
    // Extending a word selection snaps to word boundaries.
    m.update_selection(ViewportPoint::new(0, 13));
    assert_eq!(m.selection_text().as_deref(), Some("bar_baz qux"));
}

#[test]
fn line_selection() {
    let mut m = fed(20, 3, b"one\r\ntwo\r\nthree");
    m.start_selection(ViewportPoint::new(1, 1), SelectionKind::Line);
    assert_eq!(m.selection_text().as_deref(), Some("two\n"));
    m.update_selection(ViewportPoint::new(2, 0));
    assert_eq!(m.selection_text().as_deref(), Some("two\nthree\n"));
}

#[test]
fn selection_in_scrollback_uses_display_offset() {
    let mut m = model(20, 5);
    numbered(&mut m, 20);
    m.scroll(10);
    // Viewport row 0 is now "line 5".
    m.start_selection(ViewportPoint::new(0, 0), SelectionKind::Line);
    assert_eq!(m.selection_text().as_deref(), Some("line 5\n"));
    // Selection follows content when scrolling back down.
    m.scroll_to_bottom();
    assert_eq!(m.selection_text().as_deref(), Some("line 5\n"));
    assert_eq!(
        m.render().selection,
        None,
        "selection is above the viewport"
    );
}

#[test]
fn selection_points_are_clamped() {
    let mut m = fed(10, 2, b"abc");
    m.start_selection(ViewportPoint::new(50, 50), SelectionKind::Simple);
    m.update_selection(ViewportPoint::new(0, 0));
    assert!(m.selection_text().is_some());
}

// ---------- replies, title, bell, modes ----------

#[test]
fn replies_are_dropped() {
    let mut m = model(20, 5);
    // DSR/CPR, DA1, DA2, OSC 11 query, CSI 14t, kitty query, DECRQM.
    m.feed(b"\x1b[6n\x1b[c\x1b[>c\x1b]11;?\x07\x1b[14t\x1b[?u\x1b[?2004$p");
    assert_eq!(m.dropped_replies(), 7);
    // Nothing is drawn by the queries.
    assert_eq!(m.render().text().trim(), "");
}

#[test]
fn title_tracking() {
    let mut m = model(20, 5);
    assert_eq!(m.title(), None);
    m.feed(b"\x1b]0;first\x07");
    assert_eq!(m.title().as_deref(), Some("first"));
    m.feed(b"\x1b]2;second\x1b\\");
    assert_eq!(m.title().as_deref(), Some("second"));
    // Push / pop title stack.
    m.feed(b"\x1b[22;0t\x1b]2;third\x07\x1b[23;0t");
    assert_eq!(m.title().as_deref(), Some("second"));
}

#[test]
fn bell_flag() {
    let mut m = model(20, 5);
    assert!(!m.take_bell());
    m.feed(b"\x07");
    assert!(m.take_bell());
    assert!(!m.take_bell());
}

#[test]
fn osc52_clipboard_store() {
    let mut m = model(20, 5);
    m.feed(b"\x1b]52;c;aGVsbG8=\x07");
    assert_eq!(m.take_clipboard_store().as_deref(), Some("hello"));
    assert_eq!(m.take_clipboard_store(), None);
}

#[test]
fn modes_tracked_for_input() {
    let mut m = model(20, 5);
    assert_eq!(
        encode_key(Key::Up, Modifiers::NONE, m.mode()).unwrap(),
        b"\x1b[A"
    );
    m.feed(b"\x1b[?1h\x1b[?2004h\x1b[?1000h\x1b[?1006h");
    let mode = m.mode();
    assert!(mode.contains(TermMode::APP_CURSOR));
    assert!(mode.contains(TermMode::BRACKETED_PASTE));
    assert!(mode.contains(TermMode::MOUSE_REPORT_CLICK | TermMode::SGR_MOUSE));
    assert_eq!(
        encode_key(Key::Up, Modifiers::NONE, mode).unwrap(),
        b"\x1bOA"
    );
}

#[test]
fn kitty_flags_tracked() {
    let mut m = model(20, 5);
    // What Claude Code pushes: disambiguate | report alternate keys.
    m.feed(b"\x1b[>5u");
    let mode = m.mode();
    assert!(mode.contains(TermMode::DISAMBIGUATE_ESC_CODES));
    assert!(mode.contains(TermMode::REPORT_ALTERNATE_KEYS));
    assert_eq!(
        encode_key(Key::Enter, Modifiers::SHIFT, mode).unwrap(),
        b"\x1b[13;2u"
    );
    m.feed(b"\x1b[<u");
    assert!(!m.mode().contains(TermMode::DISAMBIGUATE_ESC_CODES));
}

// ---------- synchronized updates ----------

#[test]
fn synchronized_update_buffers_until_end() {
    let mut m = model(20, 3);
    m.feed(b"\x1b[?2026hpartial");
    assert_eq!(m.render().row_text(0), "");
    assert!(m.sync_deadline().is_some());
    m.feed(b" done\x1b[?2026l");
    assert_eq!(m.render().row_text(0), "partial done");
    assert!(m.sync_deadline().is_none());
}

#[test]
fn synchronized_update_flush() {
    let mut m = model(20, 3);
    m.feed(b"\x1b[?2026hstuck");
    assert!(!m.poll_sync_timeout(Instant::now()));
    let deadline = m.sync_deadline().unwrap();
    assert!(m.poll_sync_timeout(deadline));
    assert_eq!(m.render().row_text(0), "stuck");
    m.feed(b"\x1b[?2026hagain");
    m.flush_sync();
    assert_eq!(m.render().row_text(0), "stuckagain");
}

// ---------- snapshot reset ----------

#[cfg(unix)] // vibe-core (the daemon) is unix-only
#[test]
fn reset_with_snapshot_reproduces_screen() {
    use alacritty_terminal::event::VoidListener;
    use vibe_core::snapshot::{TermDims, snapshot};

    let content: &[u8] = b"\x1b]2;kept\x07plain\r\n\x1b[1;31mbold red\x1b[0m \x1b[7minv\x1b[0m\r\n\
        \xe4\xbd\xa0\xe5\xa5\xbd wide\r\n\x1b[?1h\x1b[?2004h\x1b[4;3H";
    let dims = TermDims { cols: 30, rows: 6 };
    let mut daemon = Term::new(Config::default(), &dims, VoidListener);
    Processor::<alacritty_terminal::vte::ansi::StdSyncHandler>::new().advance(&mut daemon, content);
    let snap = snapshot(&daemon);

    let mut reference = model(30, 6);
    reference.feed(content);

    let mut m = model(30, 6);
    m.feed(content);
    m.feed(b"\x1b[2J\x1b[Hgarbage\x1b[?1l\x1b[?2004l\x1b[42m");
    m.feed(b"\x1b[?2026h"); // a dangling sync update must not survive
    m.reset_with_snapshot(&snap);

    let (a, b) = (reference.render(), m.render());
    assert_eq!(a.text(), b.text());
    assert_eq!(a.cells, b.cells);
    assert_eq!(a.cursor, b.cursor);
    assert!(
        m.mode()
            .contains(TermMode::APP_CURSOR | TermMode::BRACKETED_PASTE)
    );
    assert_eq!(m.title().as_deref(), Some("kept"));
    assert_eq!(m.size(), (30, 6));
}

#[test]
fn reset_with_snapshot_clears_scrollback_and_selection() {
    let mut m = model(20, 5);
    numbered(&mut m, 20);
    m.scroll(3);
    m.start_selection(ViewportPoint::new(0, 0), SelectionKind::Line);
    m.reset_with_snapshot(b"\x1b[2J\x1b[Hfresh");
    let f = m.render();
    assert_eq!(f.display_offset, 0);
    assert_eq!(f.history_size, 0);
    assert_eq!(f.row_text(0), "fresh");
    assert_eq!(m.selection_text(), None);
}

#[test]
fn render_into_reuses_frame() {
    let mut m = fed(10, 2, "e\u{301}".as_bytes());
    let mut f = Frame::default();
    m.render_into(&mut f);
    m.feed(b"\x1b[2J\x1b[Hx");
    m.render_into(&mut f);
    assert_eq!(f.row_text(0), "x");
    assert!(f.zerowidth.is_empty());
    assert_eq!(f.cells.len(), 20);
}

#[test]
fn frame_selection_is_clipped_to_viewport() {
    let mut m = model(20, 5);
    numbered(&mut m, 20);
    m.scroll(2);
    // Viewport rows 0..5 show "line 13".."line 17"; select from row 1 up
    // into history, then scroll so the start is above the view.
    m.start_selection(ViewportPoint::new(1, 2), SelectionKind::Simple);
    m.update_selection(ViewportPoint::new(3, 3).with_side(Side::Right));
    m.scroll(-2);
    let f = m.render();
    assert_eq!(
        f.selection,
        Some(FrameSelection {
            start: (0, 0),
            end: (1, 3),
            block: false
        })
    );
    assert_eq!(m.selection_text().as_deref(), Some("ne 14\nline 15\nline"));
}

#[test]
fn hidden_cells_hide_underline_too() {
    // Colored underline (SGR 58) + underline + hidden.
    let f = fed(10, 2, b"\x1b[4;58;2;255;0;0;8mH").render();
    let h = f.cell(0, 0);
    assert!(h.flags.hidden);
    assert_eq!(h.fg, h.bg);
    assert_eq!(h.underline_color, h.bg);
}
