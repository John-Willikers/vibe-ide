//! Goal 3: minimal terminal. bash via portable-pty -> alacritty_terminal::Term -> gpui canvas.
use std::{
    io::{Read, Write},
    sync::{Arc, Mutex},
    time::Duration,
};

use alacritty_terminal::{
    Term,
    event::{Event as TermEvent, EventListener},
    grid::Dimensions,
    index::{Column, Line},
    term::{Config, cell::Flags},
    vte::ansi::{Color as AnsiColor, NamedColor, Processor, Rgb},
};
use futures::{StreamExt, channel::mpsc};
use gpui::{
    App, Bounds, Context, FocusHandle, Font, Hsla, KeyDownEvent, Pixels, Rgba, SharedString,
    TextAlign, TextRun, Window, WindowBounds, WindowOptions, canvas, div, fill, font, point,
    prelude::*, px, size,
};
use gpui_component::{Root, Theme, ThemeMode};
use portable_pty::{CommandBuilder, PtySize, native_pty_system};

const COLS: usize = 120;
const ROWS: usize = 36;
const FONT_FAMILY: &str = "DejaVu Sans Mono";
const FONT_SIZE: f32 = 14.0;
const LINE_HEIGHT: f32 = 18.0;

/// alacritty_terminal wants something implementing `Dimensions` for Term::new / resize.
struct TermDims;
impl Dimensions for TermDims {
    fn total_lines(&self) -> usize { ROWS }
    fn screen_lines(&self) -> usize { ROWS }
    fn columns(&self) -> usize { COLS }
}

/// Term emits events (PtyWrite for DSR/DA replies, Title, Bell...). We queue PtyWrite bytes
/// and flush them to the pty after each `advance`.
#[derive(Clone, Default)]
struct Listener(Arc<Mutex<Vec<u8>>>);
impl EventListener for Listener {
    fn send_event(&self, event: TermEvent) {
        if let TermEvent::PtyWrite(s) = event {
            self.0.lock().unwrap().extend_from_slice(s.as_bytes());
        }
    }
}

struct Terminal {
    term: Term<Listener>,
    parser: Processor,
    listener: Listener,
    writer: Box<dyn Write + Send>,
    focus: FocusHandle,
    _child: Box<dyn portable_pty::Child + Send + Sync>,
}

impl Terminal {
    fn new(cx: &mut Context<Self>) -> Self {
        // ---- PTY + child ----
        let pty = native_pty_system();
        let pair = pty
            .openpty(PtySize { rows: ROWS as u16, cols: COLS as u16, pixel_width: 0, pixel_height: 0 })
            .expect("openpty");
        let mut cmd = CommandBuilder::new("bash");
        cmd.env("TERM", "xterm-256color");
        cmd.env("PS1", "spike$ ");
        cmd.arg("--norc");
        let child = pair.slave.spawn_command(cmd).expect("spawn bash");
        drop(pair.slave); // so reader sees EOF when the child exits
        let mut reader = pair.master.try_clone_reader().expect("reader");
        let writer = pair.master.take_writer().expect("writer");
        // Keep master alive (needed for resize) - leak it into a thread-local-free box for the spike.
        Box::leak(Box::new(pair.master));

        // ---- reader thread (blocking IO, NOT on gpui executor) -> channel ----
        let (tx, mut rx) = mpsc::unbounded::<Vec<u8>>();
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if tx.unbounded_send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                }
            }
        });

        // ---- foreground task: drain channel, feed parser, notify view ----
        cx.spawn(async move |this, cx| {
            while let Some(bytes) = rx.next().await {
                // Batch whatever else is already queued to avoid one repaint per read().
                let mut batch = bytes;
                while let Ok(more) = rx.try_recv() {
                    batch.extend_from_slice(&more);
                }
                let alive = this.update(cx, |t, cx| {
                    t.parser.advance(&mut t.term, &batch);
                    let replies = std::mem::take(&mut *t.listener.0.lock().unwrap());
                    if !replies.is_empty() {
                        let _ = t.writer.write_all(&replies);
                    }
                    cx.notify();
                });
                if alive.is_err() {
                    break; // view dropped
                }
            }
        })
        .detach();

        // ---- send a command after the prompt appears (no typing needed) ----
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(600)).await;
            let _ = this.update(cx, |t, _| {
                let _ = t.writer.write_all(b"ls --color=always /\r");
                let _ = t.writer.write_all(b"printf '\\e[1;31mred \\e[42;30m green-bg \\e[0m \\e[38;5;208morange256\\e[0m\\n'\r");
            });
        })
        .detach();

        let listener = Listener::default();
        let term = Term::new(Config::default(), &TermDims, listener.clone());
        Self {
            term,
            parser: Processor::new(),
            listener,
            writer,
            focus: cx.focus_handle(),
            _child: child,
        }
    }

    fn on_key(&mut self, ev: &KeyDownEvent, _w: &mut Window, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        let bytes: Vec<u8> = match ks.key.as_str() {
            "enter" => b"\r".to_vec(),
            "backspace" => b"\x7f".to_vec(),
            "tab" => b"\t".to_vec(),
            "escape" => b"\x1b".to_vec(),
            "up" => b"\x1b[A".to_vec(),
            "down" => b"\x1b[B".to_vec(),
            "right" => b"\x1b[C".to_vec(),
            "left" => b"\x1b[D".to_vec(),
            k if ks.modifiers.control && k.len() == 1 => {
                vec![(k.as_bytes()[0].to_ascii_lowercase() & 0x1f)]
            }
            _ => match &ks.key_char {
                Some(s) => s.as_bytes().to_vec(),
                None => return,
            },
        };
        let _ = self.writer.write_all(&bytes);
        cx.stop_propagation();
    }
}

// ---------- colors ----------
fn rgb_to_hsla(c: Rgb) -> Hsla {
    Rgba { r: c.r as f32 / 255., g: c.g as f32 / 255., b: c.b as f32 / 255., a: 1. }.into()
}
const ANSI16: [u32; 16] = [
    0x1d1f21, 0xcc6666, 0xb5bd68, 0xf0c674, 0x81a2be, 0xb294bb, 0x8abeb7, 0xc5c8c6, //
    0x666666, 0xd54e53, 0xb9ca4a, 0xe7c547, 0x7aa6da, 0xc397d8, 0x70c0b1, 0xeaeaea,
];
fn idx_color(i: u8) -> Rgb {
    let hex = |h: u32| Rgb { r: (h >> 16) as u8, g: (h >> 8) as u8, b: h as u8 };
    match i {
        0..=15 => hex(ANSI16[i as usize]),
        16..=231 => {
            let i = i - 16;
            let v = |x: u8| if x == 0 { 0 } else { 55 + x * 40 };
            Rgb { r: v(i / 36), g: v((i / 6) % 6), b: v(i % 6) }
        }
        _ => {
            let g = 8 + (i - 232) * 10;
            Rgb { r: g, g, b: g }
        }
    }
}
const DEFAULT_FG: Rgb = Rgb { r: 0xd0, g: 0xd0, b: 0xd0 };
const DEFAULT_BG: Rgb = Rgb { r: 0x12, g: 0x12, b: 0x14 };
fn resolve(c: AnsiColor, colors: &alacritty_terminal::term::color::Colors, bold: bool) -> Rgb {
    match c {
        AnsiColor::Spec(rgb) => rgb,
        AnsiColor::Indexed(i) => colors[i as usize].unwrap_or_else(|| idx_color(i)),
        AnsiColor::Named(n) => {
            if let Some(c) = colors[n] { return c; }
            match n {
                NamedColor::Foreground | NamedColor::BrightForeground => DEFAULT_FG,
                NamedColor::Background => DEFAULT_BG,
                NamedColor::Cursor => DEFAULT_FG,
                n if (n as usize) < 16 => {
                    let i = n as usize;
                    idx_color(if bold && i < 8 { (i + 8) as u8 } else { i as u8 })
                }
                n if (n as usize) >= NamedColor::DimBlack as usize => {
                    let i = n as usize - NamedColor::DimBlack as usize;
                    idx_color(i.min(7) as u8)
                }
                _ => DEFAULT_FG,
            }
        }
    }
}

/// Snapshot of one screen row: text + per-run colors. Built in render(), painted in canvas.
struct RowSnap {
    text: String,
    runs: Vec<TextRun>,
    bgs: Vec<(usize, usize, Hsla)>, // (col_start, col_len, color)
}

impl Render for Terminal {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let grid = self.term.grid();
        let colors = self.term.colors();
        let base_font: Font = font(FONT_FAMILY);
        let mut rows = Vec::with_capacity(ROWS);
        for l in 0..grid.screen_lines() {
            let row = &grid[Line(l as i32)];
            let mut snap = RowSnap { text: String::new(), runs: vec![], bgs: vec![] };
            for c in 0..grid.columns() {
                let cell = &row[Column(c)];
                if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                    continue;
                }
                let bold = cell.flags.contains(Flags::BOLD);
                let (mut fg, mut bg) = (resolve(cell.fg, colors, bold), resolve(cell.bg, colors, false));
                if cell.flags.contains(Flags::INVERSE) {
                    std::mem::swap(&mut fg, &mut bg);
                }
                let ch = if cell.c == '\0' { ' ' } else { cell.c };
                let start = snap.text.len();
                snap.text.push(ch);
                let len = snap.text.len() - start;
                let mut f = base_font.clone();
                if bold { f.weight = gpui::FontWeight::BOLD; }
                let color = rgb_to_hsla(fg);
                match snap.runs.last_mut() {
                    Some(r) if r.color == color && r.font == f => r.len += len,
                    _ => snap.runs.push(TextRun { len, font: f, color, background_color: None, underline: None, strikethrough: None }),
                }
                if bg != DEFAULT_BG {
                    let bgc = rgb_to_hsla(bg);
                    match snap.bgs.last_mut() {
                        Some((s, n, col)) if *col == bgc && *s + *n == c => *n += 1,
                        _ => snap.bgs.push((c, 1, bgc)),
                    }
                }
            }
            rows.push(snap);
        }
        let cursor = grid.cursor.point;

        div()
            .track_focus(&self.focus)
            .on_key_down(_cx.listener(Self::on_key))
            .size_full()
            .bg(rgb_to_hsla(DEFAULT_BG))
            .p_2()
            .child(
                canvas(
                    |_bounds, _window, _cx| (),
                    move |bounds: Bounds<Pixels>, (), window: &mut Window, cx: &mut App| {
                        let lh = px(LINE_HEIGHT);
                        let fs = px(FONT_SIZE);
                        // cell width = advance of one glyph in the mono font
                        let cw = window
                            .text_system()
                            .shape_line("M".into(), fs, &[TextRun { len: 1, font: font(FONT_FAMILY), color: gpui::white(), background_color: None, underline: None, strikethrough: None }], None)
                            .width;
                        for (i, row) in rows.into_iter().enumerate() {
                            let y = bounds.origin.y + lh * i as f32;
                            for (c0, n, col) in &row.bgs {
                                window.paint_quad(fill(
                                    Bounds::new(point(bounds.origin.x + cw * *c0 as f32, y), size(cw * *n as f32, lh)),
                                    *col,
                                ));
                            }
                            let shaped = window.text_system().shape_line(SharedString::from(row.text), fs, &row.runs, None);
                            let _ = shaped.paint(point(bounds.origin.x, y), lh, TextAlign::Left, None, window, cx);
                        }
                        // block cursor (outline)
                        let cur = Bounds::new(
                            point(bounds.origin.x + cw * cursor.column.0 as f32, bounds.origin.y + lh * cursor.line.0 as f32),
                            size(cw, lh),
                        );
                        window.paint_quad(fill(cur, gpui::hsla(0., 0., 0.85, 0.5)));
                    },
                )
                .size_full(),
            )
    }
}

fn main() {
    env_logger::init();
    gpui_platform::application().run(|cx: &mut App| {
        gpui_component::init(cx);
        Theme::change(ThemeMode::Dark, None, cx);
        let bounds = Bounds::centered(None, size(px(1200.), px(700.)), cx);
        cx.open_window(
            WindowOptions { window_bounds: Some(WindowBounds::Windowed(bounds)), ..Default::default() },
            |window, cx| {
                let term = cx.new(Terminal::new);
                let fh = term.read(cx).focus.clone();
                window.focus(&fh, cx);
                cx.new(|cx| Root::new(term, window, cx))
            },
        )
        .detach_and_log_err(cx);
    });
}
