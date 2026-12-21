//! Replays a real Claude Code session recorded with `fixtures/record.py`
//! (120x40, TERM=xterm-256color: folder-trust dialog accepted, then `/help`).

use vibe_term::{Frame, TermMode, TermModel};

const FIXTURE: &[u8] = include_bytes!("fixtures/claude_startup.pty");

fn replay(chunk: usize) -> (TermModel, Frame) {
    let mut m = TermModel::new(120, 40, 1000);
    for c in FIXTURE.chunks(chunk) {
        m.feed(c);
    }
    m.flush_sync();
    let f = m.render();
    (m, f)
}

fn assert_no_garbage(text: &str) {
    for bad in ["\x1b", "[?", "[<", "\u{fffd}", "2026", ";2;"] {
        assert!(!text.contains(bad), "garbage {bad:?} in screen:\n{text}");
    }
    assert!(
        !text.chars().any(|c| c.is_control() && c != '\n'),
        "control char in screen:\n{text}"
    );
}

#[test]
fn fixture_is_small_and_real() {
    assert!(FIXTURE.len() < 200 * 1024);
    assert!(FIXTURE.starts_with(b"\x1b"));
}

#[test]
fn claude_startup_renders_cleanly() {
    let (m, f) = replay(FIXTURE.len());
    let text = f.text();
    for want in [
        "Claude Code v",
        "Shortcuts",
        "! for shell mode",
        "/ for commands",
        "@ for file paths",
        "shift + tab to auto-accept edits",
        "For more help: https://code.claude.com/docs",
        "Esc to cancel",
    ] {
        assert!(text.contains(want), "missing {want:?} in screen:\n{text}");
    }
    assert_no_garbage(&text);
    // Claude Code runs on the alternate screen with SGR mouse reporting
    // and bracketed paste.
    let mode = m.mode();
    assert!(mode.contains(TermMode::ALT_SCREEN));
    assert!(mode.contains(TermMode::BRACKETED_PASTE));
    assert!(mode.contains(TermMode::SGR_MOUSE));
    assert!(mode.contains(TermMode::FOCUS_IN_OUT));
    // Its startup queries (DA1, kitty keyboard query, ...) were dropped.
    assert!(m.dropped_replies() >= 2);
    // Truecolor UI text is resolved to the program's RGB, not the palette.
    let row = (0..f.rows)
        .find(|&r| f.row_text(r).contains("Claude Code v"))
        .unwrap();
    let col = f
        .row(row)
        .iter()
        .position(|c| c.ch == 'C')
        .expect("title cell");
    assert!(f.cell(row, col).flags.bold || f.cell(row, col).fg != f.foreground);
}

#[test]
fn chunked_feed_matches_whole_feed() {
    let (_, whole) = replay(FIXTURE.len());
    for chunk in [1, 7, 64, 4096] {
        let (_, f) = replay(chunk);
        assert_eq!(f.cells, whole.cells, "chunk size {chunk}");
        assert_eq!(f.cursor, whole.cursor, "chunk size {chunk}");
    }
}

#[cfg(unix)] // vibe-core (the daemon) is unix-only
#[test]
fn daemon_snapshot_restores_claude_screen() {
    use alacritty_terminal::Term;
    use alacritty_terminal::event::VoidListener;
    use alacritty_terminal::term::Config;
    use alacritty_terminal::vte::ansi::{Processor, StdSyncHandler};

    // Daemon side: vibed's headless term + snapshot of the same stream.
    let dims = vibe_core::snapshot::TermDims {
        cols: 120,
        rows: 40,
    };
    let mut daemon = Term::new(Config::default(), &dims, VoidListener);
    let mut parser = Processor::<StdSyncHandler>::new();
    parser.advance(&mut daemon, FIXTURE);
    parser.stop_sync(&mut daemon);
    let snap = vibe_core::snapshot::snapshot(&daemon);

    let (_, reference) = replay(FIXTURE.len());
    let mut m = TermModel::new(120, 40, 1000);
    m.feed(b"stale content that must disappear");
    m.reset_with_snapshot(&snap);
    let f = m.render();
    assert_eq!(f.text(), reference.text());
    assert!(
        m.mode()
            .contains(TermMode::ALT_SCREEN | TermMode::BRACKETED_PASTE)
    );
}
