//! The command palette (Ctrl+Shift+P / Cmd+Shift+P) and its pickers: the
//! file finder (Ctrl+P), "Open project…", "Go to session…" and "Theme:
//! Switch…" (which previews the highlighted theme, [`PaletteEvent::Highlight`]). One
//! search field over a fuzzy-ranked list ([`crate::logic::fuzzy`]);
//! ↑/↓ move, Enter runs, Escape closes. The app shell fills the items and
//! runs what was picked ([`PaletteEvent::Pick`]).
//!
//! In the file finder, a query starting with `>` switches to commands
//! (as in VS Code).

use std::ops::Range;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Focusable, FontWeight,
    HighlightStyle, Hsla, Render, ScrollStrategy, SharedString, StyledText, Subscription,
    UniformListScrollHandle, Window, div, px, uniform_list,
};
use gpui_component::{
    ActiveTheme, Icon, Sizable, h_flex,
    input::{Escape, Input, InputEvent, InputState, MoveDown, MoveUp},
    spinner::Spinner,
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;

use crate::logic::fuzzy::{self, Match};
use crate::logic::keymap::Command;

/// Results drawn at most (the file finder can index thousands).
const MAX_RESULTS: usize = 300;
const ROW_H: f32 = 34.;

/// What the palette lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Commands,
    Files,
    Projects,
    Sessions,
    Themes,
}

impl Mode {
    fn placeholder(self) -> &'static str {
        match self {
            Mode::Commands => "Type a command…",
            Mode::Files => "Search files by name (type > for commands)",
            Mode::Projects => "Open a project…",
            Mode::Sessions => "Go to a session…",
            Mode::Themes => "Select a theme (↑/↓ to preview)…",
        }
    }

    fn empty(self) -> &'static str {
        match self {
            Mode::Commands => "No matching command",
            Mode::Files => "No matching file",
            Mode::Projects => "No matching project",
            Mode::Sessions => "No matching session",
            Mode::Themes => "No matching theme",
        }
    }
}

/// What an entry does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pick {
    Command(Command),
    /// A path of the current scope.
    File(String),
    /// A project id.
    Project(String),
    /// A session id.
    Session(String),
    /// A theme name; `None`: follow the OS.
    Theme(Option<SharedString>),
}

/// One entry.
#[derive(Debug, Clone)]
pub struct Item {
    /// The text matched against the query (a path in the file finder).
    pub text: SharedString,
    /// Muted text after the label (a category, a branch).
    pub detail: Option<SharedString>,
    /// Key binding shown on the right.
    pub hint: Option<SharedString>,
    pub icon: Lucide,
    pub pick: Pick,
}

/// Emitted to the app shell.
#[derive(Debug, Clone)]
pub enum PaletteEvent {
    Pick(Pick),
    /// Switch to another mode (`>` in the file finder).
    Mode(Mode),
    /// Another entry is highlighted (↑/↓, typing).
    Highlight(Pick),
    Close,
}

pub struct CommandPalette {
    mode: Mode,
    input: Entity<InputState>,
    items: Vec<Item>,
    results: Vec<(usize, Match)>,
    selected: usize,
    scroll: UniformListScrollHandle,
    /// Items are still coming (the file index is being built).
    loading: bool,
    /// A line under the list ("Indexed 20 000 files (limit)").
    note: Option<SharedString>,
    _subs: Vec<Subscription>,
}

impl EventEmitter<PaletteEvent> for CommandPalette {}

impl Focusable for CommandPalette {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.read(cx).focus_handle(cx)
    }
}

impl CommandPalette {
    pub fn new(
        mode: Mode,
        items: Vec<Item>,
        query: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(mode.placeholder())
                .default_value(query.to_string())
        });
        let sub = cx.subscribe_in(
            &input,
            window,
            |this, _, ev: &InputEvent, window, cx| match ev {
                InputEvent::Change => this.on_query(cx),
                InputEvent::PressEnter { .. } => this.confirm(window, cx),
                _ => {}
            },
        );
        input.update(cx, |i, cx| i.focus(window, cx));
        let mut p = Self {
            mode,
            input,
            items,
            results: Vec::new(),
            selected: 0,
            scroll: UniformListScrollHandle::new(),
            loading: false,
            note: None,
            _subs: vec![sub],
        };
        p.rank(query);
        p
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// Highlight the entry that does `pick` (if listed).
    pub fn select(&mut self, pick: &Pick, cx: &mut Context<Self>) {
        if let Some(pos) = self
            .results
            .iter()
            .position(|(ix, _)| self.items[*ix].pick == *pick)
        {
            self.selected = pos;
            self.scroll
                .scroll_to_item(self.selected, ScrollStrategy::Center);
            cx.notify();
        }
    }

    fn highlighted_changed(&self, cx: &mut Context<Self>) {
        if let Some((ix, _)) = self.results.get(self.selected) {
            cx.emit(PaletteEvent::Highlight(self.items[*ix].pick.clone()));
        }
    }

    pub fn query(&self, cx: &App) -> String {
        self.input.read(cx).value().to_string()
    }

    /// Replace the entries (the file index grew); keeps the query and,
    /// when it still matches, the highlighted entry.
    pub fn set_items(
        &mut self,
        items: Vec<Item>,
        loading: bool,
        note: Option<SharedString>,
        cx: &mut Context<Self>,
    ) {
        let keep = self
            .results
            .get(self.selected)
            .and_then(|(ix, _)| self.items.get(*ix))
            .map(|i| i.pick.clone());
        self.items = items;
        self.loading = loading;
        self.note = note;
        self.rerank_with(cx);
        if let Some(keep) = keep
            && let Some(pos) = self
                .results
                .iter()
                .position(|(ix, _)| self.items[*ix].pick == keep)
        {
            self.selected = pos;
        }
        cx.notify();
    }

    /// Progress of the initial items (no re-ranking).
    pub fn set_items_quiet(&mut self, loading: bool, note: Option<SharedString>) {
        self.loading = loading;
        self.note = note;
    }

    pub fn loading(&self) -> bool {
        self.loading
    }

    pub fn item_count(&self) -> usize {
        self.items.len()
    }

    fn rerank_with(&mut self, cx: &App) {
        let q = self.query(cx);
        self.rank(&q);
    }

    fn rank(&mut self, query: &str) {
        let files = self.mode == Mode::Files;
        let mut r = fuzzy::rank(query, self.items.iter().map(|i| i.text.as_ref()), files);
        r.truncate(MAX_RESULTS);
        self.results = r;
        self.selected = 0;
    }

    fn on_query(&mut self, cx: &mut Context<Self>) {
        let q = self.query(cx);
        if self.mode == Mode::Files && q.starts_with('>') {
            cx.emit(PaletteEvent::Mode(Mode::Commands));
            return;
        }
        self.rank(&q);
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
        self.highlighted_changed(cx);
        cx.notify();
    }

    /// Move the highlight by `delta` (wrapping).
    pub fn move_by(&mut self, delta: isize, cx: &mut Context<Self>) {
        let n = self.results.len();
        if n == 0 {
            return;
        }
        self.selected = (self.selected as isize + delta).rem_euclid(n as isize) as usize;
        self.scroll
            .scroll_to_item(self.selected, ScrollStrategy::Nearest);
        self.highlighted_changed(cx);
        cx.notify();
    }

    fn confirm(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if let Some((ix, _)) = self.results.get(self.selected) {
            cx.emit(PaletteEvent::Pick(self.items[*ix].pick.clone()));
        }
    }

    fn pick_row(&mut self, row: usize, cx: &mut Context<Self>) {
        if let Some((ix, _)) = self.results.get(row) {
            cx.emit(PaletteEvent::Pick(self.items[*ix].pick.clone()));
        }
    }
}

/// Byte ranges of the chars at `positions` (ascending char indices) in
/// `text`, offset by `from` chars; merged when adjacent.
pub(crate) fn char_ranges(text: &str, positions: &[usize], from: usize) -> Vec<Range<usize>> {
    let mut out: Vec<Range<usize>> = Vec::new();
    let mut want = positions.iter().copied().filter(|p| *p >= from).peekable();
    for (ci, (bi, ch)) in text.char_indices().enumerate() {
        let Some(&p) = want.peek() else { break };
        if p - from == ci {
            want.next();
            let r = bi..bi + ch.len_utf8();
            match out.last_mut() {
                Some(last) if last.end == r.start => last.end = r.end,
                _ => out.push(r),
            }
        }
    }
    out
}

pub(crate) fn highlighted(text: &str, ranges: Vec<Range<usize>>, color: Hsla) -> StyledText {
    let style = HighlightStyle {
        color: Some(color),
        font_weight: Some(FontWeight::BOLD),
        ..Default::default()
    };
    StyledText::new(text.to_string()).with_highlights(ranges.into_iter().map(|r| (r, style)))
}

#[derive(Clone, Copy)]
struct RowColors {
    fg: Hsla,
    muted: Hsla,
    accent: Hsla,
    selected: Hsla,
    hover: Hsla,
    chip_bg: Hsla,
    border: Hsla,
}

fn render_row(
    row: usize,
    item: &Item,
    m: &Match,
    selected: bool,
    files: bool,
    c: RowColors,
    weak: gpui::WeakEntity<CommandPalette>,
) -> AnyElement {
    let (label, label_hl, detail, detail_hl) = if files {
        let path = item.text.as_ref();
        let (dir, name) = match path.rfind('/') {
            Some(i) => (&path[..i], &path[i + 1..]),
            None => ("", path),
        };
        let name_from = path.chars().count() - name.chars().count();
        (
            name.to_string(),
            char_ranges(name, &m.positions, name_from),
            (!dir.is_empty()).then(|| dir.to_string()),
            char_ranges(dir, &m.positions, 0),
        )
    } else {
        (
            item.text.to_string(),
            char_ranges(&item.text, &m.positions, 0),
            item.detail.as_ref().map(|d| d.to_string()),
            Vec::new(),
        )
    };
    h_flex()
        .id(("palette-row", row))
        .w_full()
        .h(px(ROW_H))
        .mx_1p5()
        .px_2p5()
        .gap_2p5()
        .rounded_md()
        .cursor_pointer()
        .when(selected, |el| el.bg(c.selected))
        .when(!selected, |el| el.hover(|st| st.bg(c.hover)))
        .on_click(move |_, _, cx| {
            let _ = weak.update(cx, |p, cx| p.pick_row(row, cx));
        })
        .child(Icon::new(item.icon).small().text_color(c.muted))
        .child(
            h_flex()
                .flex_1()
                .min_w_0()
                .gap_2()
                .child(
                    div()
                        .flex_shrink_0()
                        .text_sm()
                        .text_color(c.fg)
                        .child(highlighted(&label, label_hl, c.accent)),
                )
                .when_some(detail, |el, d| {
                    el.child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .text_color(c.muted)
                            .child(if files {
                                highlighted(&d, detail_hl, c.accent)
                            } else {
                                StyledText::new(d)
                            }),
                    )
                }),
        )
        .when_some(item.hint.clone(), |el, k| {
            el.child(
                div()
                    .flex_shrink_0()
                    .px_1p5()
                    .py_0p5()
                    .rounded_sm()
                    .border_1()
                    .border_color(c.border)
                    .bg(c.chip_bg)
                    .text_xs()
                    .font_family(crate::workspace::mono())
                    .text_color(c.muted)
                    .child(k),
            )
        })
        .into_any_element()
}

impl Render for CommandPalette {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let colors = RowColors {
            fg: theme.foreground,
            muted: theme.muted_foreground,
            accent: theme.link,
            selected: theme.list_active,
            hover: theme.list_hover,
            chip_bg: theme.secondary,
            border: theme.border,
        };
        let n = self.results.len();
        let list: AnyElement = if n == 0 {
            h_flex()
                .h(px(ROW_H + 8.))
                .px_4()
                .gap_2()
                .text_sm()
                .text_color(theme.muted_foreground)
                .when(self.loading, |el| el.child(Spinner::new().small()))
                .child(if self.loading {
                    "Indexing files…"
                } else {
                    self.mode.empty()
                })
                .into_any_element()
        } else {
            let results = self.results.clone();
            let items = self.items.clone();
            let selected = self.selected;
            let files = self.mode == Mode::Files;
            let weak = cx.entity().downgrade();
            let h = (n.min(11) as f32) * ROW_H;
            uniform_list("palette-rows", n, move |range, _window, _cx| {
                range
                    .map(|row| {
                        let (ix, m) = &results[row];
                        render_row(
                            row,
                            &items[*ix],
                            m,
                            row == selected,
                            files,
                            colors,
                            weak.clone(),
                        )
                    })
                    .collect()
            })
            .track_scroll(&self.scroll)
            .h(px(h))
            .into_any_element()
        };
        let footer = match (&self.note, self.loading) {
            (Some(note), _) => Some(note.clone()),
            (None, true) => Some(format!("Indexing… {} files so far", self.items.len()).into()),
            _ => None,
        };
        v_flex()
            .id("command-palette")
            .key_context("VibePalette")
            .occlude()
            .w(px(640.))
            .max_w_full()
            .rounded_xl()
            .bg(theme.popover)
            .border_1()
            .border_color(theme.border)
            .shadow_2xl()
            .overflow_hidden()
            .capture_action(cx.listener(|this, _: &MoveUp, _, cx| {
                this.move_by(-1, cx);
                cx.stop_propagation();
            }))
            .capture_action(cx.listener(|this, _: &MoveDown, _, cx| {
                this.move_by(1, cx);
                cx.stop_propagation();
            }))
            .capture_action(cx.listener(|_, _: &Escape, _, cx| {
                cx.emit(PaletteEvent::Close);
                cx.stop_propagation();
            }))
            .child(
                h_flex()
                    .px_3()
                    .py_2()
                    .gap_2()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        Icon::new(match self.mode {
                            Mode::Commands => Lucide::Command,
                            Mode::Files => Lucide::Search,
                            Mode::Projects => Lucide::Folder,
                            Mode::Sessions => Lucide::Layers,
                            Mode::Themes => Lucide::Palette,
                        })
                        .small()
                        .text_color(theme.muted_foreground),
                    )
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&self.input).appearance(false).cleanable(false)),
                    )
                    .when(self.loading, |el| el.child(Spinner::new().small())),
            )
            .child(div().py_1p5().child(list))
            .when_some(footer, |el, f| {
                el.child(
                    div()
                        .px_4()
                        .py_1p5()
                        .border_t_1()
                        .border_color(theme.border)
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(f),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn char_ranges_map_chars_to_bytes() {
        assert_eq!(
            char_ranges("main.rs", &[0, 1, 2, 3], 0),
            std::iter::once(0..4).collect::<Vec<_>>()
        );
        assert_eq!(char_ranges("a…b", &[0, 2], 0), [0..1, 4..5]);
        // Positions in a longer string; this part starts at char 4.
        assert_eq!(char_ranges("main.rs", &[0, 4, 6], 4), [0..1, 2..3]);
        assert_eq!(char_ranges("x", &[], 0), Vec::<Range<usize>>::new());
    }
}
