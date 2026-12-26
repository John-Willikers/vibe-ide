//! [`ImageView`]: before/after of a changed image (side by side, or a
//! swipe with a draggable divider), or a single image opened from the
//! explorer. Bytes come from `ReadFileAt` (base / working tree) or
//! `ReadFile`; [`super::image::prepare`] checks them (and rasterizes SVGs)
//! on the background executor, then gpui's `img` decodes and fits them
//! (scale down only).

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Bounds, Context, EventEmitter, FocusHandle, Focusable, FontWeight, Hsla,
    Image, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, ObjectFit, Pixels, Render,
    SharedString, Task, Window, canvas, div, img, px, relative,
};
use gpui_component::{
    ActiveTheme, Icon, IconName, Selectable, Sizable,
    button::{Button, ButtonGroup, ButtonVariants},
    h_flex,
    spinner::Spinner,
    v_flex,
};
use vibe_proto::{ChangedFile, ClientMsg, DiffSide, ErrorCode, FileScope, FileStatus, ServerMsg};
use vibe_transport::TransportError;

use crate::backend::{Backend, error_text};
use crate::logic::{Debounce, Generation};

use super::image::{self, ImageKind, Probed};
use super::model::{self, Signature};

const REFETCH_DEBOUNCE: Duration = Duration::from_millis(300);

/// Where the image(s) come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageSource {
    /// A changed file of a session: before (diff base) and after (working tree).
    Session {
        session_id: String,
        path: String,
        status: FileStatus,
    },
    /// A single file (explorer).
    File { scope: FileScope, path: String },
}

impl ImageSource {
    pub fn path(&self) -> &str {
        match self {
            ImageSource::Session { path, .. } | ImageSource::File { path, .. } => path,
        }
    }
}

#[derive(Debug, Clone)]
pub enum ImageViewEvent {
    Close,
}

enum Side {
    /// This side doesn't exist (added / deleted file).
    Absent,
    Loading,
    Ready {
        image: Arc<Image>,
        probed: Probed,
        bytes: u64,
    },
    Failed(SharedString),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    SideBySide,
    Swipe,
}

pub struct ImageView {
    backend: Option<Backend>,
    source: ImageSource,
    kind: ImageKind,
    before: Side,
    after: Side,
    mode: Mode,
    /// Swipe divider position (0 = all "after", 1 = all "before").
    fraction: f32,
    dragging: bool,
    /// The swipe area, measured at paint (for pointer → fraction).
    area: Rc<Cell<Bounds<Pixels>>>,
    generation: Generation,
    signature: Signature,
    refetch: Debounce,
    refetch_task: Option<Task<()>>,
    focus: FocusHandle,
    focus_pending: bool,
}

impl EventEmitter<ImageViewEvent> for ImageView {}

impl Focusable for ImageView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// ←/→ move the swipe divider by this fraction.
const SWIPE_STEP: f32 = 0.05;

impl ImageView {
    /// A viewer for `source` (an image of `kind`, see [`image::image_kind`]).
    pub fn new(
        backend: Option<Backend>,
        source: ImageSource,
        kind: ImageKind,
        changed: &[ChangedFile],
        cx: &mut Context<Self>,
    ) -> Self {
        let mut v = Self {
            backend,
            signature: model::signature(changed, Some(source.path())),
            source,
            kind,
            before: Side::Absent,
            after: Side::Loading,
            mode: Mode::SideBySide,
            fraction: 0.5,
            dragging: false,
            area: Rc::new(Cell::new(Bounds::default())),
            generation: Generation::default(),
            refetch: Debounce::default(),
            refetch_task: None,
            focus: cx.focus_handle(),
            focus_pending: true,
        };
        v.fetch(cx);
        v
    }

    pub fn source(&self) -> &ImageSource {
        &self.source
    }

    /// Take keyboard focus the next time the view is drawn.
    pub fn request_focus(&mut self, cx: &mut Context<Self>) {
        self.focus_pending = true;
        cx.notify();
    }

    /// Don't take keyboard focus when first drawn (Follow mode opens views
    /// without moving focus off the terminal or the chat composer).
    pub fn skip_focus(&mut self) {
        self.focus_pending = false;
    }

    /// Escape closes; in swipe mode ←/→ (and Home/End) move the divider.
    fn on_key(&mut self, ev: &KeyDownEvent, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        if ks.modifiers.control || ks.modifiers.alt || ks.modifiers.platform {
            return;
        }
        let swipe = self.mode == Mode::Swipe;
        let f = match ks.key.as_str() {
            "escape" => {
                cx.emit(ImageViewEvent::Close);
                cx.stop_propagation();
                return;
            }
            "left" if swipe => self.fraction - SWIPE_STEP,
            "right" if swipe => self.fraction + SWIPE_STEP,
            "home" if swipe => 0.0,
            "end" if swipe => 1.0,
            _ => return,
        };
        self.fraction = f.clamp(0.0, 1.0);
        cx.stop_propagation();
        cx.notify();
    }

    pub fn set_backend(&mut self, backend: Option<Backend>, cx: &mut Context<Self>) {
        self.backend = backend;
        if self.backend.is_some() {
            self.fetch(cx);
        } else {
            self.generation.bump();
        }
        cx.notify();
    }

    /// Refetch (debounced) when the session's file list says this image
    /// changed; picks up a new status (e.g. now deleted) too.
    pub fn on_files(&mut self, changed: &[ChangedFile], cx: &mut Context<Self>) {
        let ImageSource::Session { path, status, .. } = &mut self.source else {
            return;
        };
        let sig = model::signature(changed, Some(path));
        if sig == self.signature {
            return;
        }
        self.signature = sig;
        if let Some(s) = model::status_of(changed, path) {
            *status = s.clone();
        }
        if !self.refetch.request() {
            return;
        }
        self.refetch_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(REFETCH_DEBOUNCE).await;
            let _ = this.update(cx, |this, cx| {
                this.refetch.fire();
                this.fetch(cx);
            });
        }));
    }

    fn fetch(&mut self, cx: &mut Context<Self>) {
        let token = self.generation.bump();
        let requests: Vec<(bool, ClientMsg)> = match &self.source {
            ImageSource::Session {
                session_id,
                path,
                status,
            } => {
                let (before, after) = image::sides(status);
                let read = |side| ClientMsg::ReadFileAt {
                    session_id: session_id.clone(),
                    path: path.clone(),
                    side,
                };
                if !before {
                    self.before = Side::Absent;
                }
                if !after {
                    self.after = Side::Absent;
                }
                let mut v = Vec::new();
                if before {
                    v.push((true, read(DiffSide::Base)));
                }
                if after {
                    v.push((false, read(DiffSide::Working)));
                }
                v
            }
            ImageSource::File { scope, path } => {
                self.before = Side::Absent;
                vec![(
                    false,
                    ClientMsg::ReadFile {
                        scope: scope.clone(),
                        path: path.clone(),
                    },
                )]
            }
        };
        if self.mode == Mode::Swipe && !(self.has_before() && self.has_after()) {
            self.mode = Mode::SideBySide;
        }
        let Some(b) = self.backend.clone() else {
            for (is_before, _) in &requests {
                *self.side_mut(*is_before) = Side::Failed("Not connected to vibed.".into());
            }
            return;
        };
        for (is_before, msg) in requests {
            // Keep showing the old image while a refetch is in flight.
            if !matches!(self.side(is_before), Side::Ready { .. }) {
                *self.side_mut(is_before) = Side::Loading;
            }
            let fut = b.request(msg);
            let kind = self.kind;
            cx.spawn(async move |this, cx| {
                let reply = fut.await;
                let side = match reply {
                    Ok(ServerMsg::FileContent { bytes, .. }) => {
                        let len = bytes.len() as u64;
                        let probed = cx
                            .background_executor()
                            .spawn(async move { image::prepare(bytes, kind) })
                            .await;
                        match probed {
                            Ok((probed, bytes)) => Side::Ready {
                                image: Arc::new(Image::from_bytes(probed.format, bytes)),
                                probed,
                                bytes: len,
                            },
                            Err(e) => Side::Failed(format!("{e:#}").into()),
                        }
                    }
                    Err(TransportError::Server {
                        code: ErrorCode::NotFound,
                        ..
                    }) => Side::Absent,
                    Ok(other) => Side::Failed(format!("unexpected reply: {other:?}").into()),
                    Err(e) => Side::Failed(error_text(&e).into()),
                };
                let _ = this.update(cx, |this, cx| {
                    if this.generation.is_current(token) {
                        *this.side_mut(is_before) = side;
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        cx.notify();
    }

    fn side(&self, before: bool) -> &Side {
        if before { &self.before } else { &self.after }
    }

    fn side_mut(&mut self, before: bool) -> &mut Side {
        if before {
            &mut self.before
        } else {
            &mut self.after
        }
    }

    fn has_before(&self) -> bool {
        !matches!(self.before, Side::Absent)
    }

    fn has_after(&self) -> bool {
        !matches!(self.after, Side::Absent)
    }

    fn set_fraction_at(&mut self, x: Pixels, cx: &mut Context<Self>) {
        let b = self.area.get();
        let f = image::swipe_fraction(f32::from(x), f32::from(b.origin.x), f32::from(b.size.width));
        if f != self.fraction {
            self.fraction = f;
            cx.notify();
        }
    }

    // ---- rendering -----------------------------------------------------------

    fn render_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let status = match &self.source {
            ImageSource::Session { status, .. } => Some(status.clone()),
            ImageSource::File { .. } => None,
        };
        let both = self.has_before() && self.has_after();
        let swipe = self.mode == Mode::Swipe;
        h_flex()
            .flex_shrink_0()
            .h(px(36.))
            .px_3()
            .gap_3()
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.secondary.opacity(0.4))
            .child(
                h_flex()
                    .gap_2()
                    .min_w_0()
                    .flex_1()
                    .child(
                        Icon::new(IconName::Frame)
                            .small()
                            .text_color(theme.muted_foreground),
                    )
                    .when_some(status, |el, s| el.child(super::view::status_badge(&s, cx)))
                    .child(
                        div()
                            .text_sm()
                            .font_family(crate::workspace::mono())
                            .truncate()
                            .child(self.source.path().to_string()),
                    ),
            )
            .when(both, |el| {
                el.child(
                    ButtonGroup::new("image-mode")
                        .outline()
                        .xsmall()
                        .child(
                            Button::new("image-side-by-side")
                                .label("Side by side")
                                .selected(!swipe),
                        )
                        .child(Button::new("image-swipe").label("Swipe").selected(swipe))
                        .on_click(cx.listener(|this, clicks: &Vec<usize>, _, cx| {
                            this.mode = if clicks.contains(&1) {
                                Mode::Swipe
                            } else {
                                Mode::SideBySide
                            };
                            cx.notify();
                        })),
                )
            })
            .child(
                Button::new("image-close")
                    .ghost()
                    .xsmall()
                    .icon(IconName::Close)
                    .tooltip("Close (Esc)")
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(ImageViewEvent::Close))),
            )
            .into_any_element()
    }

    /// Label row of one panel: "Before" / "After" + size info.
    fn label(&self, before: bool, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let single = !(self.has_before() && self.has_after());
        let (title, color): (&str, Hsla) = match (&self.source, before, single) {
            (ImageSource::File { .. }, ..) => ("Working tree", theme.muted_foreground),
            (_, true, true) => ("Deleted", theme.danger),
            (_, false, true) => ("Added", theme.success),
            (_, true, false) => ("Before", theme.danger),
            (_, false, false) => ("After", theme.success),
        };
        let info = match self.side(before) {
            Side::Ready { probed, bytes, .. } => {
                image::info_label(probed.width, probed.height, *bytes)
            }
            _ => String::new(),
        };
        h_flex()
            .gap_2()
            .text_xs()
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(color)
                    .child(title),
            )
            .child(div().text_color(theme.muted_foreground).child(info))
            .into_any_element()
    }

    /// The image (or its loading / error state) filling its box.
    fn picture(&self, before: bool, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        match self.side(before) {
            Side::Ready { image, .. } => img(image.clone())
                .size_full()
                .object_fit(ObjectFit::ScaleDown)
                .into_any_element(),
            Side::Loading => h_flex()
                .size_full()
                .justify_center()
                .child(Spinner::new())
                .into_any_element(),
            Side::Failed(e) => v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .text_sm()
                .text_color(theme.danger)
                .child(Icon::new(IconName::CircleX).size(px(28.)))
                .child(e.clone())
                .into_any_element(),
            Side::Absent => div().into_any_element(),
        }
    }

    fn frame(&self, cx: &Context<Self>) -> gpui::Div {
        let theme = cx.theme();
        div()
            .flex_1()
            .min_h_0()
            .w_full()
            .rounded_md()
            .border_1()
            .border_color(theme.border)
            .bg(theme.secondary.opacity(0.35))
            .p_2()
    }

    fn render_side_by_side(&self, cx: &Context<Self>) -> AnyElement {
        let mut row = h_flex().size_full().gap_4().p_4().items_start();
        for before in [true, false] {
            if matches!(self.side(before), Side::Absent) {
                continue;
            }
            row = row.child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .gap_2()
                    .child(self.label(before, cx))
                    .child(self.frame(cx).child(self.picture(before, cx))),
            );
        }
        row.into_any_element()
    }

    fn render_swipe(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        // Keep the inner box's maths finite at the right edge.
        let f = self.fraction.clamp(0.0, 0.999);
        let area = self.area.clone();
        let stage = div()
            .id("swipe-area")
            .relative()
            .size_full()
            .overflow_hidden()
            .cursor_col_resize()
            .child(
                canvas(move |bounds, _, _| area.set(bounds), |_, _, _, _| {})
                    .absolute()
                    .size_full(),
            )
            // Before: the whole area; after: clipped to the right of the
            // divider, laid out over the same full-width box.
            .child(div().absolute().inset_0().child(self.picture(true, cx)))
            .child(
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left(relative(f))
                    .right_0()
                    .overflow_hidden()
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .bottom_0()
                            .left(relative(-f / (1.0 - f)))
                            .w(relative(1.0 / (1.0 - f)))
                            .child(self.picture(false, cx)),
                    ),
            )
            .child(
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left(relative(f))
                    .w(px(2.))
                    .ml(px(-1.))
                    .bg(theme.foreground.opacity(0.85))
                    .child(
                        div()
                            .absolute()
                            .top(relative(0.5))
                            .mt(px(-12.))
                            .ml(px(-11.))
                            .size(px(24.))
                            .rounded_full()
                            .border_2()
                            .border_color(theme.foreground)
                            .bg(theme.background)
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_xs()
                            .text_color(theme.foreground)
                            .child("⇔"),
                    ),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                    this.dragging = true;
                    this.set_fraction_at(ev.position.x, cx);
                }),
            )
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
                if this.dragging && ev.dragging() {
                    this.set_fraction_at(ev.position.x, cx);
                } else {
                    this.dragging = false;
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.dragging = false),
            );
        v_flex()
            .size_full()
            .gap_2()
            .p_4()
            .child(
                h_flex()
                    .justify_between()
                    .child(self.label(true, cx))
                    .child(self.label(false, cx)),
            )
            .child(self.frame(cx).p_0().child(stage))
            .into_any_element()
    }
}

impl Render for ImageView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.focus_pending) {
            window.focus(&self.focus, cx);
        }
        let header = self.render_header(cx);
        let body = match self.mode {
            Mode::Swipe => self.render_swipe(cx),
            Mode::SideBySide => self.render_side_by_side(cx),
        };
        v_flex()
            .id("image-view")
            .key_context(super::view::KEY_CONTEXT)
            .track_focus(&self.focus)
            .size_full()
            .bg(cx.theme().background)
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| this.on_key(ev, cx)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| window.focus(&this.focus, cx)),
            )
            .child(header)
            .child(div().flex_1().min_h_0().child(body))
    }
}
