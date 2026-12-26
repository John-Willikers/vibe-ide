//! [`DiffView`]: one changed file's diff, or every file stacked ("All
//! changes"), GitHub style, in a virtualized list.
//!
//! ```text
//! ┌ [Modified] src/main.rs  +3 −1          [Split|Unified] [Open file] × ┐
//! │  @@ -1,4 +1,4 @@                                                     │
//! │  1  1    fn main() {                                                  │
//! │  2     -     let greeting = "hello";      (red, word emphasis)       │
//! │     2  +     let greeting = "howdy";      (green, word emphasis)     │
//! │  ⋯ 40 unchanged lines                     (click: expand)            │
//! └──────────────────────────────────────────────────────────────────────┘
//! ```
//!
//! Rows come from `GetDiff` in the chosen layout (`DiffMode`); a collapsed
//! block expands in place via `ExpandDiff`, and expanded ranges are
//! re-applied after a refetch. The view refetches (debounced) when the
//! session's file list says a shown file changed (counts, status or
//! content stamp); "All changes" refetches only the files that changed.
//! Refetches and expansions keep the first visible line in place. Line
//! text scrolls horizontally (shift+wheel, a horizontal wheel, ←/→) under
//! fixed gutters; PgUp/PgDn/Home/End/↑/↓ scroll; Escape closes. The paint
//! model is pure: [`super::model`] and [`super::runs`].

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;
use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, EventEmitter, FocusHandle, Focusable, Font, FontFallbacks,
    FontFeatures, FontStyle, FontWeight, HighlightStyle, Hsla, IsZero, KeyDownEvent, MouseButton,
    Pixels, Render, ScrollEvent, ScrollStrategy, SharedString, StyledText, Task,
    UniformListScrollHandle, Window, canvas, div, point, px, relative, rgba, uniform_list,
};
use gpui_component::{
    ActiveTheme, Icon, IconName, Selectable, Sizable,
    button::{Button, ButtonGroup, ButtonVariants},
    h_flex,
    spinner::Spinner,
    v_flex,
};
use vibe_proto::{
    AgentRef, ChangedFile, ClientMsg, DiffMode, DiffRow, ErrorCode, FileDiff, FileStatus, RowKind,
    ServerMsg, SplitRow,
};
use vibe_transport::TransportError;

use crate::backend::{Backend, error_text};
use crate::logic::agents;
use crate::logic::files::{self, FileTone};
use crate::logic::{Debounce, Generation};

use super::model::{self, Expand, LayoutRow, Notice, PaintRow, Range3, Signature};
use super::palette as pal;
use super::runs::{self, Painted};
use crate::settings::DiffLayout;

/// Height of every list row (uniform_list needs one height).
const ROW_H: f32 = 20.0;
const FONT_SIZE: f32 = 12.5;
/// Horizontal padding inside a line-number gutter (each side).
const GUTTER_PAD: f32 = 8.0;
/// Left padding of the code text.
const CODE_PAD: f32 = 6.0;
/// Refetch this long after the file list says a file changed.
const REFETCH_DEBOUNCE: Duration = Duration::from_millis(300);
/// ←/→ scroll this many columns.
const H_STEP_COLS: f32 = 8.0;
/// The paint cache is dropped when it grows past this many rows.
const PAINT_CACHE_MAX: usize = 4_096;
/// Key context of a focused diff or image view.
pub const KEY_CONTEXT: &str = "VibeDiff";

fn c(hex: u32) -> Hsla {
    rgba(hex).into()
}

/// What a diff view shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffTarget {
    File(String),
    All,
}

impl DiffTarget {
    fn path(&self) -> Option<&str> {
        match self {
            DiffTarget::File(p) => Some(p),
            DiffTarget::All => None,
        }
    }
}

#[derive(Debug, Clone)]
pub enum DiffViewEvent {
    Close,
    /// Show the working-tree file (plain file view).
    OpenFile(String),
    /// Switch to this file's own diff tab (from "All changes").
    FocusFile(String),
    /// The user scrolled a followed view up or down (Follow pauses). Only
    /// sent while [`DiffView::set_follow`] is on.
    UserScrolled,
}

enum Load {
    Loading,
    Ready,
    Failed(SharedString),
}

/// Font and cell width, measured once per view.
#[derive(Clone)]
struct Metrics {
    font: Font,
    cw: Pixels,
}

/// Which text of a paint row a cache entry holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Cell3 {
    Unified,
    Left,
    Right,
}

pub struct DiffView {
    backend: Option<Backend>,
    session_id: String,
    target: DiffTarget,
    layout: DiffLayout,
    /// The layout `files` were fetched in (differs from `layout` while a
    /// toggle's refetch is in flight).
    files_mode: DiffMode,
    files: Vec<FileDiff>,
    stats: Vec<(u32, u32)>,
    rows: Vec<PaintRow>,
    /// Folded files in "All changes", by path.
    folded: HashSet<String>,
    digits: usize,
    max_cols: usize,
    load: Load,
    /// Last request failure while rows are shown.
    error: Option<SharedString>,
    fetching: bool,
    /// Bumped per full `GetDiff`: replies (and expands, per-file fetches)
    /// from older fetches are dropped.
    fetch_gen: Generation,
    /// Per-path fetches ("All changes"): only the newest reply per path counts.
    path_seq: HashMap<String, u64>,
    next_path_seq: u64,
    signature: Signature,
    refetch: Debounce,
    refetch_task: Option<Task<()>>,
    /// Expand requests in flight: `(path, old_start, new_start)`.
    expanding: HashSet<(String, u32, u32)>,
    /// Ranges the user expanded, per path, re-applied after a refetch.
    expanded: HashMap<String, Vec<Range3>>,
    scroll: UniformListScrollHandle,
    /// How far the code text is scrolled right.
    h_offset: Pixels,
    /// Width of the list, measured at paint.
    list_w: Rc<Cell<Pixels>>,
    metrics: Option<Metrics>,
    /// Painted text per `(file, row, cell)`; cleared whenever rows change.
    painted: RefCell<HashMap<(usize, usize, Cell3), Rc<Painted>>>,
    focus: FocusHandle,
    focus_pending: bool,
    /// A `scroll_to_row` the list hasn't laid out yet.
    pending_top: Option<usize>,
    /// The session's changed files (with their agents), as last pushed.
    changed: Vec<ChangedFile>,
    /// "All changes" shows only files this agent touched.
    agent_filter: Option<AgentRef>,
    /// Follow mode drives this view: each load scrolls to the most
    /// recently changed hunk.
    follow: bool,
}

impl EventEmitter<DiffViewEvent> for DiffView {}

impl Focusable for DiffView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

fn mode_of(layout: DiffLayout) -> DiffMode {
    match layout {
        DiffLayout::Split => DiffMode::SideBySide,
        DiffLayout::Unified => DiffMode::Unified,
    }
}

impl DiffView {
    pub fn new(
        backend: Option<Backend>,
        session_id: String,
        target: DiffTarget,
        changed: &[ChangedFile],
        cx: &mut Context<Self>,
    ) -> Self {
        let layout = crate::app_settings::get(cx).diff_layout;
        let mut v = Self {
            backend,
            signature: model::signature(changed, target.path()),
            session_id,
            target,
            layout,
            files_mode: mode_of(layout),
            files: Vec::new(),
            stats: Vec::new(),
            rows: Vec::new(),
            folded: HashSet::new(),
            digits: model::MIN_GUTTER_DIGITS,
            max_cols: 0,
            load: Load::Loading,
            error: None,
            fetching: false,
            fetch_gen: Generation::default(),
            path_seq: HashMap::new(),
            next_path_seq: 0,
            refetch: Debounce::default(),
            refetch_task: None,
            expanding: HashSet::new(),
            expanded: HashMap::new(),
            scroll: UniformListScrollHandle::new(),
            h_offset: px(0.),
            list_w: Rc::new(Cell::new(px(0.))),
            metrics: None,
            painted: RefCell::new(HashMap::new()),
            focus: cx.focus_handle(),
            focus_pending: true,
            pending_top: None,
            changed: changed.to_vec(),
            agent_filter: None,
            follow: false,
        };
        v.fetch(cx);
        v
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn target(&self) -> &DiffTarget {
        &self.target
    }

    /// Take keyboard focus the next time the view is drawn.
    pub fn request_focus(&mut self, cx: &mut Context<Self>) {
        self.focus_pending = true;
        cx.notify();
    }

    /// Follow mode on / off for this view: while on, every load scrolls to
    /// the hunk that changed (see [`model::newest_hunk`]).
    pub fn set_follow(&mut self, on: bool) {
        self.follow = on;
    }

    /// Don't take keyboard focus when first drawn (Follow mode opens views
    /// without moving focus off the terminal or the chat composer).
    pub fn skip_focus(&mut self) {
        self.focus_pending = false;
    }

    /// New connection (or none). Refetches when connected.
    pub fn set_backend(&mut self, backend: Option<Backend>, cx: &mut Context<Self>) {
        self.backend = backend;
        self.fetch_gen.bump();
        self.fetching = false;
        self.expanding.clear();
        if self.backend.is_some() {
            self.fetch(cx);
        }
        cx.notify();
    }

    /// The session's changed files moved: refetch (debounced) what
    /// changed, by counts, status or content stamp.
    pub fn on_files(&mut self, changed: &[ChangedFile], cx: &mut Context<Self>) {
        if self.changed != changed {
            self.changed = changed.to_vec();
            if self.agent_filter.is_some() {
                self.rebuild_rows();
            }
            cx.notify();
        }
        let sig = model::signature(changed, self.target.path());
        if sig == self.signature {
            return;
        }
        let old = std::mem::replace(&mut self.signature, sig);
        let (refetch, removed) = model::changed_paths(&old, &self.signature);
        if self.target == DiffTarget::All && matches!(self.load, Load::Ready) {
            // Gone files go now; changed ones are fetched one by one.
            if !removed.is_empty() {
                self.mutate_keeping_top(|this| {
                    for p in &removed {
                        model::merge_file(&mut this.files, p, None);
                        this.expanded.remove(p);
                    }
                });
                cx.notify();
            }
            if refetch.is_empty() {
                return;
            }
        }
        if !self.refetch.request() {
            return;
        }
        self.refetch_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(REFETCH_DEBOUNCE).await;
            let _ = this.update(cx, |this, cx| {
                this.refetch.fire();
                this.refresh(old, cx);
            });
        }));
    }

    /// After the debounce: everything for one file (or while nothing is
    /// loaded yet), else only the paths that changed since `since`.
    fn refresh(&mut self, since: Signature, cx: &mut Context<Self>) {
        if self.target != DiffTarget::All || !matches!(self.load, Load::Ready) {
            self.fetch(cx);
            return;
        }
        let (refetch, _) = model::changed_paths(&since, &self.signature);
        match model::plan_refresh(refetch) {
            model::Refresh::Nothing => {}
            model::Refresh::Everything => self.fetch(cx),
            model::Refresh::Paths(paths) => self.fetch_paths(paths, cx),
        }
    }

    fn fetch(&mut self, cx: &mut Context<Self>) {
        let Some(b) = &self.backend else {
            if matches!(self.load, Load::Loading) {
                self.load = Load::Failed("Not connected to vibed.".into());
            }
            return;
        };
        let mode = mode_of(self.layout);
        let token = self.fetch_gen.bump();
        self.fetching = true;
        self.expanding.clear();
        let fut = b.request(ClientMsg::GetDiff {
            session_id: self.session_id.clone(),
            path: self.target.path().map(str::to_owned),
            mode,
        });
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.fetch_gen.is_current(token) {
                    return;
                }
                this.fetching = false;
                match reply {
                    Ok(ServerMsg::DiffResult(r)) => {
                        // Follow compares with what was shown (moved out:
                        // the rows are rebuilt and scrolled anyway).
                        let old = (this.follow && matches!(this.load, Load::Ready))
                            .then(|| std::mem::take(&mut this.files));
                        this.set_files(r.files, mode);
                        this.reapply_expansions(None, cx);
                        if this.follow {
                            this.scroll_to_newest_hunk(old.as_deref());
                        }
                    }
                    Ok(other) => this.fail(format!("unexpected reply: {other:?}")),
                    Err(e) => this.fail(error_text(&e)),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// "All changes": refetch one file and merge it in.
    fn fetch_paths(&mut self, paths: Vec<String>, cx: &mut Context<Self>) {
        let Some(b) = &self.backend else { return };
        let mode = self.files_mode;
        let token = self.fetch_gen.current();
        self.next_path_seq += 1;
        let seq = self.next_path_seq;
        for p in &paths {
            self.path_seq.insert(p.clone(), seq);
        }
        // `GetDiffFiles`, not `GetDiff` per path: it doesn't warm the
        // daemon's expand cache (only an opened single-file diff should).
        let fut = b.request(ClientMsg::GetDiffFiles {
            session_id: self.session_id.clone(),
            paths: paths.clone(),
            mode,
        });
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                if !this.fetch_gen.is_current(token) || this.files_mode != mode {
                    return;
                }
                // Only paths no newer fetch has taken over.
                let mine: Vec<String> = paths
                    .into_iter()
                    .filter(|p| this.path_seq.get(p) == Some(&seq))
                    .collect();
                for p in &mine {
                    this.path_seq.remove(p);
                }
                let mut fresh = match reply {
                    Ok(ServerMsg::DiffResult(r)) => r.files,
                    // The files were reverted (no changes left): drop them.
                    Err(TransportError::Server {
                        code: ErrorCode::NotFound,
                        ..
                    }) => Vec::new(),
                    Ok(other) => {
                        this.error = Some(format!("unexpected reply: {other:?}").into());
                        cx.notify();
                        return;
                    }
                    Err(e) => {
                        this.error = Some(error_text(&e).into());
                        cx.notify();
                        return;
                    }
                };
                this.mutate_keeping_top(|this| {
                    for p in &mine {
                        let f = fresh
                            .iter()
                            .position(|f| &f.path == p)
                            .map(|i| fresh.swap_remove(i));
                        if f.is_none() {
                            this.expanded.remove(p);
                        }
                        model::merge_file(&mut this.files, p, f);
                    }
                });
                for p in &mine {
                    this.reapply_expansions(Some(p), cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn fail(&mut self, msg: String) {
        match self.load {
            Load::Ready => self.error = Some(msg.into()),
            _ => self.load = Load::Failed(msg.into()),
        }
    }

    fn set_files(&mut self, mut files: Vec<FileDiff>, mode: DiffMode) {
        if let DiffTarget::File(p) = &self.target {
            files.retain(|f| &f.path == p);
        } else {
            model::sort_files(&mut files);
        }
        if mode != self.files_mode {
            self.h_offset = px(0.);
        }
        self.mutate_keeping_top(|this| {
            this.files = files;
            this.files_mode = mode;
        });
        self.load = Load::Ready;
        self.error = None;
    }

    /// Apply `f` to the files, rebuild the rows, and scroll so the line
    /// that was at the top stays there (by line numbers, not pixels).
    fn mutate_keeping_top(&mut self, f: impl FnOnce(&mut Self)) {
        let top = self.top_row();
        let anchor = model::anchor_at(&self.files, self.files_mode, &self.rows, top);
        f(self);
        self.recompute();
        if let Some(a) = anchor
            && let Some(i) = model::find_anchor(&self.files, self.files_mode, &self.rows, &a)
            && i != top
        {
            self.scroll_to_row(i);
        }
    }

    /// Follow mode: scroll a one-file diff to the hunk that changed since
    /// `old` (the file as shown before this load), else its first hunk.
    fn scroll_to_newest_hunk(&mut self, old: Option<&[FileDiff]>) {
        if self.target == DiffTarget::All {
            return;
        }
        let Some(new) = self.files.first() else {
            return;
        };
        let old = old.and_then(|o| o.iter().find(|f| f.path == new.path));
        let row = model::newest_hunk(old, new, self.files_mode)
            .and_then(|ix| {
                self.rows
                    .iter()
                    .position(|r| *r == PaintRow::Row { file: 0, ix })
            })
            .unwrap_or(0);
        self.scroll_to_row(row);
    }

    /// Index of the first visible row (a scroll requested but not laid out
    /// yet counts).
    fn top_row(&self) -> usize {
        self.pending_top.unwrap_or_else(|| {
            let y = -self.scroll.0.borrow().base_handle.offset().y;
            (f32::from(y.max(px(0.))) / ROW_H) as usize
        })
    }

    fn scroll_to_row(&mut self, i: usize) {
        self.pending_top = Some(i);
        self.scroll.scroll_to_item(i, ScrollStrategy::Top);
    }

    /// Stats, gutter width, line widths and paint rows from `files`.
    fn recompute(&mut self) {
        self.stats = self.files.iter().map(model::file_stats).collect();
        self.digits = model::gutter_digits(model::max_line_number(&self.files));
        self.max_cols = model::max_columns(&self.files);
        self.rebuild_rows();
    }

    fn rebuild_rows(&mut self) {
        let files = &self.files;
        let folded = &self.folded;
        self.rows = model::flatten_visible(
            files,
            self.files_mode,
            self.target == DiffTarget::All,
            |i| folded.contains(&files[i].path),
            |i| self.is_hidden(&files[i].path),
        );
        self.painted.borrow_mut().clear();
    }

    /// Left out by the agent filter ("All changes" only).
    fn is_hidden(&self, path: &str) -> bool {
        match (&self.target, &self.agent_filter) {
            (DiffTarget::All, Some(a)) => !agents::touched_by(&self.changed, path, &a.id),
            _ => false,
        }
    }

    /// Show only `agent`'s files, or everything again if it was the filter.
    fn toggle_agent_filter(&mut self, agent: AgentRef, cx: &mut Context<Self>) {
        self.agent_filter = if self.agent_filter.as_ref() == Some(&agent) {
            None
        } else {
            Some(agent)
        };
        self.rebuild_rows();
        self.scroll_to_row(0);
        cx.notify();
    }

    /// Split or unified; becomes the default for new diffs too.
    pub fn set_layout(&mut self, layout: DiffLayout, cx: &mut Context<Self>) {
        if layout == self.layout {
            return;
        }
        self.layout = layout;
        crate::app_settings::change(cx, |s| s.diff_layout = layout);
        self.fetch(cx);
        cx.notify();
    }

    fn toggle_fold(&mut self, file: usize, cx: &mut Context<Self>) {
        let Some(path) = self.files.get(file).map(|f| f.path.clone()) else {
            return;
        };
        if !self.folded.remove(&path) {
            self.folded.insert(path);
        }
        self.rebuild_rows();
        cx.notify();
    }

    fn set_all_folded(&mut self, fold: bool, cx: &mut Context<Self>) {
        if fold {
            self.folded = self.files.iter().map(|f| f.path.clone()).collect();
        } else {
            self.folded.clear();
        }
        self.rebuild_rows();
        self.scroll_to_row(0);
        cx.notify();
    }

    fn collapsed_at(&self, file: usize, ix: usize) -> Option<(u32, u32, u32)> {
        let f = self.files.get(file)?;
        match self.files_mode {
            DiffMode::Unified => f.rows.get(ix)?.collapsed(),
            DiffMode::SideBySide => f.split.get(ix)?.collapsed(),
        }
    }

    /// Reveal `which` part of the collapsed row `files[file]`'s `ix`.
    fn expand(&mut self, file: usize, ix: usize, which: Expand, cx: &mut Context<Self>) {
        let Some((o, n, c)) = self.collapsed_at(file, ix) else {
            return;
        };
        let path = self.files[file].path.clone();
        self.request_expand(path, model::expand_range(o, n, c, which), cx);
    }

    /// Re-expand what the user had expanded, after fresh rows arrived for
    /// `path` (or every file). Ranges that no longer fit are forgotten.
    fn reapply_expansions(&mut self, path: Option<&str>, cx: &mut Context<Self>) {
        let mut plans = Vec::new();
        for f in &self.files {
            if path.is_some_and(|p| p != f.path) {
                continue;
            }
            let Some(ranges) = self.expanded.get(&f.path) else {
                continue;
            };
            let plan = match self.files_mode {
                DiffMode::Unified => model::reapply_plan(&f.rows, ranges),
                DiffMode::SideBySide => model::reapply_plan(&f.split, ranges),
            };
            plans.push((f.path.clone(), plan));
        }
        for (p, plan) in plans {
            self.expanded.remove(&p);
            for r in plan {
                self.request_expand(p.clone(), r, cx);
            }
        }
    }

    /// `ExpandDiff` for `range` of `path`; a duplicate of one in flight
    /// is ignored. On success the range is remembered for refetches.
    fn request_expand(&mut self, path: String, range: Range3, cx: &mut Context<Self>) {
        let Some(b) = &self.backend else { return };
        let (old_start, new_start, count) = range;
        let key = (path.clone(), old_start, new_start);
        if count == 0 || !self.expanding.insert(key.clone()) {
            return;
        }
        let mode = self.files_mode;
        let token = self.fetch_gen.current();
        let fut = b.request(ClientMsg::ExpandDiff {
            session_id: self.session_id.clone(),
            path: path.clone(),
            old_start,
            new_start,
            count,
            mode,
        });
        cx.notify();
        cx.spawn(async move |this, cx| {
            let reply = fut.await;
            let _ = this.update(cx, |this, cx| {
                // A refetch or layout change since: these rows are stale
                // (and `expanding` was reset).
                if !this.fetch_gen.is_current(token) || this.files_mode != mode {
                    return;
                }
                this.expanding.remove(&key);
                match reply {
                    Ok(ServerMsg::DiffRows { rows, split, .. }) => {
                        let mut spliced = false;
                        this.mutate_keeping_top(|this| {
                            if let Some(f) = this.files.iter_mut().find(|f| f.path == path) {
                                spliced = match mode {
                                    DiffMode::Unified => model::splice_expanded(
                                        &mut f.rows,
                                        old_start,
                                        new_start,
                                        rows,
                                    ),
                                    DiffMode::SideBySide => model::splice_expanded(
                                        &mut f.split,
                                        old_start,
                                        new_start,
                                        split,
                                    ),
                                };
                            }
                        });
                        if spliced {
                            this.expanded.entry(path).or_default().push(range);
                        }
                    }
                    Ok(other) => this.error = Some(format!("unexpected reply: {other:?}").into()),
                    Err(e) => this.error = Some(error_text(&e).into()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    // ---- geometry and scrolling ------------------------------------------------

    fn metrics(&mut self, window: &Window, cx: &gpui::App) -> Metrics {
        let (family, fallbacks) = crate::terminal::font_choice(window, cx);
        if let Some(m) = &self.metrics
            && m.font.family.as_ref() == family
        {
            return m.clone();
        }
        let font = Font {
            family: family.clone().into(),
            features: FontFeatures(std::sync::Arc::new(vec![
                ("calt".into(), 0),
                ("liga".into(), 0),
            ])),
            fallbacks: Some(FontFallbacks::from_fonts(fallbacks.clone())),
            weight: FontWeight::NORMAL,
            style: FontStyle::Normal,
        };
        let ts = window.text_system();
        let id = ts.resolve_font(&font);
        let cw = ts
            .advance(id, px(FONT_SIZE), 'm')
            .map(|s| s.width)
            .unwrap_or(px(FONT_SIZE * 0.6));
        let m = Metrics { font, cw };
        self.metrics = Some(m.clone());
        m
    }

    fn gutter_w(&self, cw: Pixels) -> Pixels {
        cw * self.digits as f32 + px(GUTTER_PAD * 2.)
    }

    fn sign_w(cw: Pixels) -> Pixels {
        cw + px(CODE_PAD)
    }

    /// Width of one code viewport (the text area right of the gutters).
    fn code_viewport(&self, cw: Pixels) -> Pixels {
        let w = self.list_w.get();
        let fixed = self.gutter_w(cw) + Self::sign_w(cw);
        match self.files_mode {
            DiffMode::Unified => w - fixed - self.gutter_w(cw),
            DiffMode::SideBySide => w / 2. - fixed,
        }
    }

    fn max_h_offset(&self, cw: Pixels) -> Pixels {
        let content = cw * self.max_cols as f32 + px(CODE_PAD * 2.);
        (content - self.code_viewport(cw)).max(px(0.))
    }

    fn scroll_h(&mut self, dx: Pixels, cx: &mut Context<Self>) -> bool {
        let Some(m) = &self.metrics else { return false };
        let next = (self.h_offset + dx).clamp(px(0.), self.max_h_offset(m.cw));
        if next == self.h_offset {
            return false;
        }
        self.h_offset = next;
        cx.notify();
        true
    }

    fn on_scroll(&mut self, ev: &ScrollEvent, cx: &mut Context<Self>) {
        let d = ev.delta.pixel_delta(px(ROW_H));
        // shift+wheel arrives as a horizontal delta on Linux; map a plain
        // vertical one with shift held too (other platforms).
        let dx = if !d.x.is_zero() {
            d.x
        } else if ev.modifiers.shift {
            d.y
        } else {
            // A vertical wheel: the list scrolls it (not stopped here).
            if self.follow && !d.y.is_zero() {
                cx.emit(DiffViewEvent::UserScrolled);
            }
            return;
        };
        self.scroll_h(-dx, cx);
        cx.stop_propagation();
    }

    /// Scroll the list to `y` (0 = top, more = further down), clamped.
    fn scroll_v_to(
        &mut self,
        y: impl FnOnce(Pixels, Pixels, Pixels) -> Pixels,
        cx: &mut Context<Self>,
    ) {
        let h = self.scroll.0.borrow().base_handle.clone();
        let off = h.offset();
        let max = h.max_offset().y.max(px(0.));
        let page = (h.bounds().size.height - px(ROW_H)).max(px(ROW_H));
        let next = y(-off.y, page, max).clamp(px(0.), max);
        h.set_offset(point(off.x, -next));
        self.pending_top = None;
        if self.follow {
            cx.emit(DiffViewEvent::UserScrolled);
        }
        cx.notify();
    }

    fn on_key(&mut self, ev: &KeyDownEvent, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        if ks.modifiers.control || ks.modifiers.alt || ks.modifiers.platform {
            return;
        }
        let row = px(ROW_H);
        let cw = self.metrics.as_ref().map_or(px(8.), |m| m.cw);
        match ks.key.as_str() {
            "escape" => cx.emit(DiffViewEvent::Close),
            "pagedown" | "space" => self.scroll_v_to(|y, page, _| y + page, cx),
            "pageup" => self.scroll_v_to(|y, page, _| y - page, cx),
            "home" => self.scroll_v_to(|_, _, _| px(0.), cx),
            "end" => self.scroll_v_to(|_, _, max| max, cx),
            "down" => self.scroll_v_to(|y, _, _| y + row, cx),
            "up" => self.scroll_v_to(|y, _, _| y - row, cx),
            "right" => {
                self.scroll_h(cw * H_STEP_COLS, cx);
            }
            "left" => {
                self.scroll_h(-cw * H_STEP_COLS, cx);
            }
            _ => return,
        }
        cx.stop_propagation();
    }

    /// Painted text of one cell, cached until the rows change.
    fn painted(&self, file: usize, ix: usize, cell: Cell3, r: &DiffRow) -> Rc<Painted> {
        let mut cache = self.painted.borrow_mut();
        if cache.len() > PAINT_CACHE_MAX {
            cache.clear();
        }
        cache
            .entry((file, ix, cell))
            .or_insert_with(|| Rc::new(runs::paint(&r.text, &r.highlights)))
            .clone()
    }

    // ---- rendering -----------------------------------------------------------

    fn render_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let agent_filter = (self.target == DiffTarget::All).then(|| self.render_agent_filter(cx));
        let theme = cx.theme();
        let mut left = h_flex().gap_2().min_w_0().flex_1();
        match &self.target {
            DiffTarget::File(path) => {
                let f = self.files.first();
                if let Some(f) = f {
                    left = left.child(status_badge(&f.status, cx));
                }
                let label = f.map_or_else(|| path.clone(), model::path_label);
                left = left.child(
                    div()
                        .text_sm()
                        .font_family(crate::workspace::mono())
                        .truncate()
                        .child(label),
                );
                if let (Some(&(a, d)), Some(f)) = (self.stats.first(), f)
                    && !f.binary
                    && !f.too_large
                {
                    left = left.child(churn(a, d, cx));
                }
            }
            DiffTarget::All => {
                let visible: Vec<usize> = (0..self.files.len())
                    .filter(|&i| !self.is_hidden(&self.files[i].path))
                    .collect();
                let (a, d) = visible
                    .iter()
                    .filter_map(|&i| self.stats.get(i))
                    .fold((0, 0), |(a, d), (x, y)| (a + x, d + y));
                let n = visible.len();
                left = left
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("All changes"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!("{n} file{}", if n == 1 { "" } else { "s" })),
                    )
                    .child(churn(a, d, cx));
                left = left.children(agent_filter);
            }
        }
        if (self.fetching || !self.expanding.is_empty()) && matches!(self.load, Load::Ready) {
            left = left.child(Spinner::new().xsmall());
        }
        if let Some(e) = &self.error {
            left = left.child(
                div()
                    .text_xs()
                    .text_color(theme.danger)
                    .truncate()
                    .child(e.clone()),
            );
        }
        let split = self.layout == DiffLayout::Split;
        let mut right = h_flex().gap_1().flex_shrink_0();
        if self.target == DiffTarget::All && !self.files.is_empty() {
            let all_folded = self.folded.len() >= self.files.len();
            right = right.child(
                Button::new("diff-fold-all")
                    .ghost()
                    .xsmall()
                    .icon(IconName::ChevronsUpDown)
                    .label(if all_folded {
                        "Expand all"
                    } else {
                        "Collapse all"
                    })
                    .on_click(
                        cx.listener(move |this, _, _, cx| this.set_all_folded(!all_folded, cx)),
                    ),
            );
        }
        right = right.child(
            ButtonGroup::new("diff-layout")
                .outline()
                .xsmall()
                .child(Button::new("diff-split").label("Split").selected(split))
                .child(
                    Button::new("diff-unified")
                        .label("Unified")
                        .selected(!split),
                )
                .on_click(cx.listener(|this, clicks: &Vec<usize>, _, cx| {
                    let layout = if clicks.contains(&0) {
                        DiffLayout::Split
                    } else {
                        DiffLayout::Unified
                    };
                    this.set_layout(layout, cx);
                })),
        );
        if let DiffTarget::File(path) = &self.target {
            let deleted = self
                .files
                .first()
                .is_some_and(|f| f.status == FileStatus::Deleted);
            if !deleted {
                let path = path.clone();
                right = right.child(
                    Button::new("diff-open-file")
                        .ghost()
                        .xsmall()
                        .icon(IconName::FileText)
                        .label("Open file")
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(DiffViewEvent::OpenFile(path.clone()))
                        })),
                );
            }
        }
        right = right.child(
            Button::new("diff-close")
                .ghost()
                .xsmall()
                .icon(IconName::Close)
                .tooltip("Close diff (Esc)")
                .on_click(cx.listener(|_, _, _, cx| cx.emit(DiffViewEvent::Close))),
        );
        h_flex()
            .flex_shrink_0()
            .h(px(36.))
            .px_3()
            .gap_3()
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.secondary.opacity(0.4))
            .child(left)
            .child(right)
            .into_any_element()
    }

    /// "All changes": one badge per agent that touched a file; clicking
    /// one shows only that agent's files (clicking it again, all files).
    fn render_agent_filter(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let list = agents::session_agents(&self.changed);
        let mut row = h_flex().gap_1().flex_shrink_0();
        if list.is_empty() {
            return row.into_any_element();
        }
        row = row.child(div().text_xs().text_color(theme.muted_foreground).child(
            if self.agent_filter.is_some() {
                "Only:"
            } else {
                "Agents:"
            },
        ));
        for (i, a) in list.into_iter().enumerate() {
            let on = self.agent_filter.as_ref() == Some(&a);
            let dim = self.agent_filter.is_some() && !on;
            let agent = a.clone();
            row = row.child(
                div()
                    .id(("diff-agent-filter", i))
                    .p(px(2.))
                    .rounded_full()
                    .cursor_pointer()
                    .when(on, |el| el.border_1().border_color(theme.foreground))
                    .when(dim, |el| el.opacity(0.4))
                    .hover(|st| st.bg(theme.secondary_hover))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_agent_filter(agent.clone(), cx)
                    }))
                    .child(crate::badges::agent_badge(
                        ("diff-agent-badge", i),
                        &a,
                        false,
                    )),
            );
        }
        row.into_any_element()
    }

    /// Centered placeholder for a single file that has no rows.
    fn render_placeholder(&self, notice: Notice, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (icon, text) = match notice {
            Notice::Binary => (IconName::File, "Binary file changed"),
            Notice::TooLarge => (IconName::FileText, "File too large to diff"),
            Notice::NoChanges => (IconName::FileText, "No line changes"),
        };
        let path = self.target.path().map(str::to_owned);
        let deleted = self
            .files
            .first()
            .is_some_and(|f| f.status == FileStatus::Deleted);
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_3()
            .text_color(theme.muted_foreground)
            .child(Icon::new(icon).size(px(36.)))
            .child(div().text_sm().child(text))
            .when_some(path.filter(|_| !deleted), |el, path| {
                el.child(
                    Button::new("placeholder-open")
                        .outline()
                        .small()
                        .icon(IconName::FileText)
                        .label("Open file")
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(DiffViewEvent::OpenFile(path.clone()))
                        })),
                )
            })
            .into_any_element()
    }

    fn render_rows(&mut self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        // The list is laying out: any requested scroll has been applied.
        self.pending_top = None;
        let Some(m) = self.metrics.clone() else {
            return Vec::new();
        };
        let g = Geo {
            gutter: self.gutter_w(m.cw),
            sign: Self::sign_w(m.cw),
            h_offset: self.h_offset,
        };
        range
            .filter_map(|i| {
                let row = *self.rows.get(i)?;
                Some(self.render_row(i, row, &g, cx))
            })
            .collect()
    }

    fn render_row(&self, i: usize, row: PaintRow, g: &Geo, cx: &mut Context<Self>) -> AnyElement {
        let base = h_flex()
            .id(("diff-row", i))
            .h(px(ROW_H))
            .w_full()
            .flex_shrink_0();
        match row {
            PaintRow::Gap => base.into_any_element(),
            PaintRow::FileHeader { file } => self.render_file_header(i, file, cx),
            PaintRow::Notice { file, notice } => self.render_notice(base, i, file, notice, g, cx),
            PaintRow::NoNewline { file: _, old, new } => {
                let marker = || {
                    div()
                        .italic()
                        .text_color(c(pal::current().muted))
                        .child("\\ No newline at end of file")
                };
                match self.files_mode {
                    DiffMode::Unified => base
                        .child(div().w(g.gutter * 2. + g.sign).flex_shrink_0())
                        .child(marker())
                        .into_any_element(),
                    DiffMode::SideBySide => {
                        let half = |show: bool| {
                            h_flex()
                                .h_full()
                                .child(div().w(g.gutter + g.sign).flex_shrink_0())
                                .when(show, |el| el.child(marker()))
                        };
                        base.child(half(old).w(relative(0.5)))
                            .child(
                                half(new)
                                    .flex_1()
                                    .border_l_1()
                                    .border_color(c(pal::current().filler_bg)),
                            )
                            .into_any_element()
                    }
                }
            }
            PaintRow::Row { file, ix } => {
                let f = &self.files[file];
                match self.files_mode {
                    DiffMode::Unified => {
                        let Some(r) = f.rows.get(ix) else {
                            return base.into_any_element();
                        };
                        match r.kind {
                            RowKind::HunkHeader => hunk_row(base, r, g.gutter * 2. + g.sign),
                            RowKind::Collapsed { count } => {
                                self.collapsed_row(base, i, file, ix, count, g.gutter * 2., cx)
                            }
                            _ => {
                                let p = self.painted(file, ix, Cell3::Unified, r);
                                base.bg(line_bg(&r.kind))
                                    .child(gutter_cell(r.old_line, &r.kind, g.gutter))
                                    .child(gutter_cell(r.new_line, &r.kind, g.gutter))
                                    .child(code_cell(r, &p, g))
                                    .into_any_element()
                            }
                        }
                    }
                    DiffMode::SideBySide => match f.split.get(ix) {
                        None => base.into_any_element(),
                        Some(SplitRow::Full(r)) => match r.kind {
                            RowKind::Collapsed { count } => {
                                self.collapsed_row(base, i, file, ix, count, g.gutter, cx)
                            }
                            _ => hunk_row(base, r, g.gutter + g.sign),
                        },
                        Some(SplitRow::Pair { left, right }) => {
                            let l = left
                                .as_ref()
                                .map(|r| (r, self.painted(file, ix, Cell3::Left, r)));
                            let rt = right
                                .as_ref()
                                .map(|r| (r, self.painted(file, ix, Cell3::Right, r)));
                            base.child(split_half(l, true, g).w(relative(0.5)))
                                .child(
                                    split_half(rt, false, g)
                                        .flex_1()
                                        .border_l_1()
                                        .border_color(c(pal::current().filler_bg)),
                                )
                                .into_any_element()
                        }
                    },
                }
            }
        }
    }

    /// "Binary file changed" / "File too large to diff" in "All changes",
    /// with a link: images open their before/after tab ("View image"),
    /// other files the plain file view ("Open file"); none when deleted.
    fn render_notice(
        &self,
        base: gpui::Stateful<gpui::Div>,
        i: usize,
        file: usize,
        notice: Notice,
        g: &Geo,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let f = &self.files[file];
        let text = match notice {
            Notice::Binary => "Binary file changed",
            Notice::TooLarge => "File too large to diff",
            Notice::NoChanges => "No line changes",
        };
        let image = super::image::image_kind(&f.path).is_some();
        let link = match notice {
            Notice::NoChanges => None,
            _ if image => Some(("View image", DiffViewEvent::FocusFile(f.path.clone()))),
            _ if f.status == FileStatus::Deleted => None,
            _ => Some(("Open file", DiffViewEvent::OpenFile(f.path.clone()))),
        };
        base.pl(g.gutter + g.gutter)
            .gap_2()
            .text_color(c(pal::current().muted))
            .child(div().italic().child(text))
            .when_some(link, |el, (label, ev)| {
                el.child(
                    div()
                        .id(("notice-open", i))
                        .cursor_pointer()
                        .text_color(c(pal::current().link))
                        .hover(|s| s.underline())
                        .child(label)
                        .on_click(cx.listener(move |_, _, _, cx| cx.emit(ev.clone()))),
                )
            })
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn collapsed_row(
        &self,
        base: gpui::Stateful<gpui::Div>,
        i: usize,
        file: usize,
        ix: usize,
        count: u32,
        gutter_w: Pixels,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let f = &self.files[file];
        let len = match self.files_mode {
            DiffMode::Unified => f.rows.len(),
            DiffMode::SideBySide => f.split.len(),
        };
        let at_start = ix == 0;
        let at_end = ix + 1 == len;
        let big = count > model::EXPAND_STEP;
        let pending = self.collapsed_at(file, ix).is_some_and(|(o, n, c)| {
            self.expanding.iter().any(|(p, so, sn)| {
                p == &f.path && (o..o + c).contains(so) && so.checked_sub(o) == sn.checked_sub(n)
            })
        });
        let button = |id: &'static str, icon: IconName, which: Expand, tip: &'static str| {
            div()
                .id((id, i))
                .h_full()
                .px_1()
                .flex()
                .items_center()
                .cursor_pointer()
                .text_color(c(pal::current().hunk_fg))
                .hover(|s| {
                    s.bg(c(pal::current().hunk_hover_bg))
                        .text_color(c(pal::current().fg))
                })
                .tooltip(move |window, cx| {
                    gpui_component::tooltip::Tooltip::new(tip).build(window, cx)
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.expand(file, ix, which, cx)
                }))
                .child(Icon::new(icon).xsmall())
        };
        let mut buttons = h_flex()
            .w(gutter_w)
            .h_full()
            .flex_shrink_0()
            .justify_center();
        if big {
            // ↓ continues the hunk above; ↑ grows the hunk below.
            if !at_start {
                buttons = buttons.child(button(
                    "expand-top",
                    IconName::ChevronDown,
                    Expand::Top(model::EXPAND_STEP),
                    "Show 20 more lines below",
                ));
            }
            if !at_end {
                buttons = buttons.child(button(
                    "expand-bottom",
                    IconName::ChevronUp,
                    Expand::Bottom(model::EXPAND_STEP),
                    "Show 20 more lines above",
                ));
            }
        } else {
            buttons = buttons.child(button(
                "expand-all-icon",
                IconName::ChevronsUpDown,
                Expand::All,
                "Show all lines",
            ));
        }
        let label = format!(
            "⋯ {count} unchanged line{}",
            if count == 1 { "" } else { "s" }
        );
        base.bg(c(pal::current().hunk_bg))
            .cursor_pointer()
            .hover(|s| s.bg(c(pal::current().hunk_hover_bg)))
            .text_color(c(pal::current().hunk_fg))
            .on_click(cx.listener(move |this, _, _, cx| this.expand(file, ix, Expand::All, cx)))
            .child(buttons)
            .child(
                h_flex()
                    .pl(px(CODE_PAD))
                    .gap_2()
                    .child(label)
                    .when(pending, |el| el.child(Spinner::new().xsmall())),
            )
            .into_any_element()
    }

    fn render_file_header(&self, i: usize, file: usize, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let f = &self.files[file];
        let folded = self.folded.contains(&f.path);
        let (letter, tone) = files::file_status(&f.status);
        let (a, d) = self.stats.get(file).copied().unwrap_or((0, 0));
        let path = f.path.clone();
        h_flex()
            .id(("diff-file-header", i))
            .h(px(ROW_H))
            .w_full()
            .flex_shrink_0()
            .px_2()
            .gap_2()
            .bg(theme.secondary)
            .border_y_1()
            .border_color(theme.border)
            .cursor_pointer()
            .hover(|s| s.bg(theme.secondary_hover))
            .on_click(cx.listener(move |this, _, _, cx| this.toggle_fold(file, cx)))
            .child(
                Icon::new(if folded {
                    IconName::ChevronRight
                } else {
                    IconName::ChevronDown
                })
                .xsmall()
                .text_color(theme.muted_foreground),
            )
            .child(
                div()
                    .font_weight(FontWeight::BOLD)
                    .text_color(tone_color(tone, cx))
                    .child(letter.to_string()),
            )
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_color(theme.foreground)
                    .child(model::path_label(f)),
            )
            .when(!f.binary && !f.too_large, |el| el.child(churn(a, d, cx)))
            .child(div().flex_1())
            .child(
                div()
                    .id(("diff-file-open", i))
                    .flex()
                    .items_center()
                    .gap_1()
                    .px_1p5()
                    .rounded_sm()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .hover(|s| s.bg(theme.secondary_active).text_color(theme.foreground))
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.stop_propagation();
                        cx.emit(DiffViewEvent::FocusFile(path.clone()))
                    }))
                    .child(Icon::new(IconName::ExternalLink).xsmall())
                    .child("Open"),
            )
            .into_any_element()
    }
}

/// Row geometry shared by every row of one frame.
struct Geo {
    gutter: Pixels,
    sign: Pixels,
    h_offset: Pixels,
}

fn line_bg(kind: &RowKind) -> Hsla {
    match kind {
        RowKind::Added => c(pal::current().added_bg),
        RowKind::Removed => c(pal::current().removed_bg),
        _ => gpui::transparent_black(),
    }
}

fn gutter_bg(kind: &RowKind) -> Hsla {
    match kind {
        RowKind::Added => c(pal::current().added_gutter),
        RowKind::Removed => c(pal::current().removed_gutter),
        _ => gpui::transparent_black(),
    }
}

fn gutter_cell(line: Option<u32>, kind: &RowKind, w: Pixels) -> impl IntoElement {
    div()
        .w(w)
        .h_full()
        .flex_shrink_0()
        .px(px(GUTTER_PAD))
        .bg(gutter_bg(kind))
        .text_right()
        .text_color(c(pal::current().muted))
        .children(line.map(|n| n.to_string()))
}

/// Sign column + horizontally scrolled code text.
fn code_cell(r: &DiffRow, p: &Painted, g: &Geo) -> impl IntoElement {
    let (sign, sign_color, emph_bg) = match r.kind {
        RowKind::Added => (
            "+",
            pal::current().added_sign,
            pal::current().added_emphasis,
        ),
        RowKind::Removed => (
            "-",
            pal::current().removed_sign,
            pal::current().removed_emphasis,
        ),
        _ => (" ", pal::current().muted, 0),
    };
    let highlights: Vec<_> = p
        .runs
        .iter()
        .filter(|run| run.style != 0 || run.emphasis)
        .map(|run| {
            let style = HighlightStyle {
                color: (run.style != 0).then(|| c(pal::current().syntax(run.style))),
                background_color: (run.emphasis && emph_bg != 0).then(|| c(emph_bg)),
                font_style: pal::is_italic(run.style).then_some(FontStyle::Italic),
                ..Default::default()
            };
            (run.start..run.end, style)
        })
        .collect();
    h_flex()
        .flex_1()
        .min_w_0()
        .h_full()
        .child(
            div()
                .w(g.sign)
                .flex_shrink_0()
                .pl(px(CODE_PAD / 2.))
                .text_color(c(sign_color))
                .child(sign),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .h_full()
                .relative()
                .overflow_hidden()
                .child(
                    div()
                        .absolute()
                        .top_0()
                        .left(px(CODE_PAD) - g.h_offset)
                        .h_full()
                        .flex()
                        .items_center()
                        .whitespace_nowrap()
                        .text_color(c(pal::current().fg))
                        .child(StyledText::new(p.text.clone()).with_highlights(highlights)),
                ),
        )
}

fn split_half(cell: Option<(&DiffRow, Rc<Painted>)>, left: bool, g: &Geo) -> gpui::Div {
    let Some((r, p)) = cell else {
        return h_flex().h_full().bg(c(pal::current().filler_bg));
    };
    let line = if left { r.old_line } else { r.new_line };
    h_flex()
        .h_full()
        .min_w_0()
        .bg(line_bg(&r.kind))
        .child(gutter_cell(line, &r.kind, g.gutter))
        .child(code_cell(r, &p, g))
}

fn hunk_row(base: gpui::Stateful<gpui::Div>, r: &DiffRow, indent: Pixels) -> AnyElement {
    base.bg(c(pal::current().hunk_bg))
        .text_color(c(pal::current().hunk_fg))
        .child(div().w(indent).flex_shrink_0())
        .child(
            div()
                .whitespace_nowrap()
                .overflow_hidden()
                .child(r.text.clone()),
        )
        .into_any_element()
}

/// The color of a file status letter / badge (file tabs, diff headers).
pub fn tone_color(tone: FileTone, cx: &App) -> Hsla {
    let t = cx.theme();
    match tone {
        FileTone::Added | FileTone::Untracked => t.success,
        FileTone::Modified => t.warning,
        FileTone::Deleted => t.danger,
        FileTone::Renamed => t.info,
    }
}

pub(super) fn status_badge(status: &FileStatus, cx: &App) -> impl IntoElement {
    let (_, tone) = files::file_status(status);
    let color = tone_color(tone, cx);
    div()
        .flex_shrink_0()
        .px_1p5()
        .rounded_md()
        .border_1()
        .border_color(color.opacity(0.6))
        .bg(color.opacity(0.12))
        .text_xs()
        .text_color(color)
        .child(model::status_label(status))
}

fn churn(adds: u32, dels: u32, cx: &App) -> impl IntoElement {
    let t = cx.theme();
    h_flex()
        .flex_shrink_0()
        .gap_1p5()
        .text_xs()
        .font_family(crate::workspace::mono())
        .child(div().text_color(t.success).child(format!("+{adds}")))
        .child(div().text_color(t.danger).child(format!("\u{2212}{dels}")))
}

impl Render for DiffView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.focus_pending) {
            window.focus(&self.focus, cx);
        }
        let m = self.metrics(window, cx);
        // The list width may have changed: keep the offset in range.
        let max = self.max_h_offset(m.cw);
        if self.h_offset > max {
            self.h_offset = max;
        }
        let header = self.render_header(cx);
        let theme = cx.theme().clone();
        let body: AnyElement = match &self.load {
            Load::Loading => h_flex()
                .p_4()
                .gap_2()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(Spinner::new().small())
                .child("Loading diff…")
                .into_any_element(),
            Load::Failed(e) => v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .child(
                    Icon::new(IconName::CircleX)
                        .size(px(32.))
                        .text_color(theme.danger),
                )
                .child(div().text_sm().text_color(theme.danger).child(e.clone()))
                .into_any_element(),
            Load::Ready => {
                let single_notice = match (&self.target, self.rows.as_slice()) {
                    (DiffTarget::File(_), []) => Some(Notice::NoChanges),
                    (DiffTarget::File(_), [PaintRow::Notice { notice, .. }]) => Some(*notice),
                    (DiffTarget::All, []) => Some(Notice::NoChanges),
                    _ => None,
                };
                if let Some(n) = single_notice {
                    self.render_placeholder(n, cx)
                } else {
                    let list_w = self.list_w.clone();
                    let mut list = uniform_list(
                        "diff-rows",
                        self.rows.len(),
                        cx.processor(|this, range, _window, cx| this.render_rows(range, cx)),
                    );
                    // Horizontal wheel deltas scroll the code (see
                    // `on_scroll`), not the list (UniformList has no
                    // builder for this).
                    list.interactivity().base_style.restrict_scroll_to_axis = Some(true);
                    div()
                        .id("diff-body")
                        .size_full()
                        .relative()
                        .font(m.font.clone())
                        .text_size(px(FONT_SIZE))
                        .line_height(px(ROW_H))
                        .on_scroll(
                            cx.listener(|this, ev: &ScrollEvent, _, cx| this.on_scroll(ev, cx)),
                        )
                        .child(
                            canvas(
                                move |bounds, _, _| list_w.set(bounds.size.width),
                                |_, _, _, _| {},
                            )
                            .absolute()
                            .size_full(),
                        )
                        .child(list.track_scroll(&self.scroll).size_full())
                        .into_any_element()
                }
            }
        };
        v_flex()
            .id("diff-view")
            .key_context(KEY_CONTEXT)
            .track_focus(&self.focus)
            .size_full()
            .bg(theme.background)
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| this.on_key(ev, cx)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| window.focus(&this.focus, cx)),
            )
            .child(header)
            .child(div().flex_1().min_h_0().child(body))
    }
}
