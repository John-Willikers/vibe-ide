//! The sketch pad: a Paint-like overlay over the whole window (pen, line,
//! arrow, box, ellipse, text, eraser; colours, three sizes, fill, undo).
//! Attach renders it to a PNG and hands it to the composer
//! ([`SketchEvent::Attach`]); Cancel hands back the drawing so the next
//! open carries on with it.
//!
//! Keys (outside the text box): P L A R O T E pick a tool, Ctrl+Z / Ctrl+Y
//! (Ctrl+Shift+Z) undo and redo, Ctrl+Enter attaches, Escape cancels.

use std::cell::Cell;
use std::rc::Rc;

use gpui::prelude::*;
use gpui::{
    App, Bounds, Context, Entity, EventEmitter, FocusHandle, Focusable, Hsla, KeyDownEvent,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PathBuilder, Pixels, Point,
    Subscription, Window, canvas, div, point, px,
};
use gpui::{LineCap, LineJoin, PathStyle, StrokeOptions};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, Selectable, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    input::{Input, InputEvent, InputState},
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;

use super::model::{self, Kind, Pt, Scene, Shape, Size, pt};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tool {
    Pen,
    Line,
    Arrow,
    Rect,
    Ellipse,
    Text,
    Eraser,
}

impl Tool {
    const ALL: [Tool; 7] = [
        Tool::Pen,
        Tool::Line,
        Tool::Arrow,
        Tool::Rect,
        Tool::Ellipse,
        Tool::Text,
        Tool::Eraser,
    ];

    fn icon(self) -> Lucide {
        match self {
            Tool::Pen => Lucide::Pencil,
            Tool::Line => Lucide::Minus,
            Tool::Arrow => Lucide::MoveUpRight,
            Tool::Rect => Lucide::Square,
            Tool::Ellipse => Lucide::Circle,
            Tool::Text => Lucide::Type,
            Tool::Eraser => Lucide::Eraser,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Tool::Pen => "Pen (P)",
            Tool::Line => "Line (L)",
            Tool::Arrow => "Arrow (A)",
            Tool::Rect => "Box (R)",
            Tool::Ellipse => "Ellipse (O)",
            Tool::Text => "Text (T)",
            Tool::Eraser => "Eraser: click or drag over a shape (E)",
        }
    }

    fn key(key: &str) -> Option<Tool> {
        Some(match key {
            "p" => Tool::Pen,
            "l" => Tool::Line,
            "a" => Tool::Arrow,
            "r" => Tool::Rect,
            "o" => Tool::Ellipse,
            "t" => Tool::Text,
            "e" => Tool::Eraser,
            _ => return None,
        })
    }
}

/// What the pad tells the composer.
pub enum SketchEvent {
    /// The drawing as a PNG.
    Attach(Vec<u8>),
    /// Closed without attaching: the drawing, to reopen with.
    Cancel(Scene),
    Error(String),
}

/// A text box being typed, at its top-left corner.
struct Typing {
    at: Pt,
    input: Entity<InputState>,
    _sub: Subscription,
}

pub struct SketchPad {
    scene: Scene,
    tool: Tool,
    color: model::Rgb,
    size: Size,
    fill: bool,
    /// The shape being dragged out.
    drawing: Option<Shape>,
    /// The eraser is held down.
    erasing: bool,
    typing: Option<Typing>,
    /// The canvas's bounds as last painted (mouse positions are window
    /// coordinates).
    canvas: Rc<Cell<Bounds<Pixels>>>,
    /// Rendering the PNG.
    exporting: bool,
    focus: FocusHandle,
    focus_pending: bool,
}

impl EventEmitter<SketchEvent> for SketchPad {}

impl Focusable for SketchPad {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// How far (px) from a stroke the eraser still takes it.
const ERASE_SLOP: f32 = 6.;

fn hsla(c: model::Rgb) -> Hsla {
    gpui::rgb(c).into()
}

impl SketchPad {
    pub fn new(scene: Scene, cx: &mut Context<Self>) -> Self {
        Self {
            scene,
            tool: Tool::Pen,
            color: model::COLORS[0],
            size: Size::Medium,
            fill: false,
            drawing: None,
            erasing: false,
            typing: None,
            canvas: Rc::new(Cell::new(Bounds::default())),
            exporting: false,
            focus: cx.focus_handle(),
            focus_pending: true,
        }
    }

    fn local(&self, p: Point<Pixels>) -> Pt {
        let o = self.canvas.get().origin;
        pt(f32::from(p.x - o.x), f32::from(p.y - o.y))
    }

    fn set_tool(&mut self, tool: Tool, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_text(window, cx);
        self.tool = tool;
        cx.notify();
    }

    fn undo(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_text(window, cx);
        self.scene.undo();
        cx.notify();
    }

    fn redo(&mut self, cx: &mut Context<Self>) {
        self.scene.redo();
        cx.notify();
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        cx.emit(SketchEvent::Cancel(self.scene.clone()));
    }

    /// Render the PNG off the UI thread, then emit it.
    fn attach(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_text(window, cx);
        if self.exporting || self.scene.is_empty() {
            return;
        }
        self.exporting = true;
        cx.notify();
        let scene = self.scene.clone();
        let size = self.canvas.get().size;
        let (w, h) = (f32::from(size.width), f32::from(size.height));
        let job = cx
            .background_executor()
            .spawn(async move { model::render_png(&scene, w, h) });
        cx.spawn(async move |this, cx| {
            let png = job.await;
            let _ = this.update(cx, |this, cx| {
                this.exporting = false;
                match png {
                    Ok(png) => cx.emit(SketchEvent::Attach(png)),
                    Err(e) => cx.emit(SketchEvent::Error(format!("Sketch: {e:#}"))),
                }
                cx.notify();
            });
        })
        .detach();
    }

    // ---- text --------------------------------------------------------------

    fn start_text(&mut self, at: Pt, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_text(window, cx);
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Type, then Enter"));
        let sub = cx.subscribe_in(&input, window, |this, _, ev: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { .. } = ev {
                this.commit_text(window, cx);
                this.focus_pending = true;
            }
        });
        input.update(cx, |i, cx| i.focus(window, cx));
        self.typing = Some(Typing {
            at,
            input,
            _sub: sub,
        });
        cx.notify();
    }

    /// Put the text being typed into the drawing.
    fn commit_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(t) = self.typing.take() else { return };
        let text = t.input.read(cx).value().to_string();
        self.scene.add(Shape {
            kind: Kind::Text(t.at, text),
            color: self.color,
            size: self.size,
        });
        cx.notify();
    }

    fn drop_text(&mut self, cx: &mut Context<Self>) {
        if self.typing.take().is_some() {
            self.focus_pending = true;
            cx.notify();
        }
    }

    // ---- mouse -------------------------------------------------------------

    fn on_down(&mut self, ev: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let p = self.local(ev.position);
        if self.tool == Tool::Text {
            self.start_text(p, window, cx);
            return;
        }
        self.commit_text(window, cx);
        window.focus(&self.focus, cx);
        let kind = match self.tool {
            Tool::Pen => Kind::Pen(vec![p]),
            Tool::Line => Kind::Line(p, p),
            Tool::Arrow => Kind::Arrow(p, p),
            Tool::Rect => Kind::Rect(p, p, self.fill),
            Tool::Ellipse => Kind::Ellipse(p, p, self.fill),
            Tool::Eraser => {
                self.erasing = true;
                self.scene.erase_at(p, ERASE_SLOP);
                cx.notify();
                return;
            }
            Tool::Text => unreachable!(),
        };
        self.drawing = Some(Shape {
            kind,
            color: self.color,
            size: self.size,
        });
        cx.notify();
    }

    fn on_move(&mut self, ev: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if ev.pressed_button != Some(MouseButton::Left) {
            return;
        }
        let p = self.local(ev.position);
        if self.erasing {
            if self.scene.erase_at(p, ERASE_SLOP) {
                cx.notify();
            }
            return;
        }
        let Some(s) = &mut self.drawing else { return };
        match &mut s.kind {
            Kind::Pen(pts) => {
                // Skip sub-pixel jitter.
                if pts
                    .last()
                    .is_none_or(|l| (l.x - p.x).abs() + (l.y - p.y).abs() >= 1.5)
                {
                    pts.push(p);
                }
            }
            Kind::Line(_, b) | Kind::Arrow(_, b) | Kind::Rect(_, b, _) | Kind::Ellipse(_, b, _) => {
                *b = p
            }
            Kind::Text(..) => {}
        }
        cx.notify();
    }

    fn on_up(&mut self, _: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.erasing = false;
        if let Some(s) = self.drawing.take() {
            // A click with a shape tool (no drag) leaves nothing, but a pen
            // click is a dot.
            let empty = match &s.kind {
                Kind::Line(a, b) | Kind::Arrow(a, b) => a == b,
                Kind::Rect(a, b, _) | Kind::Ellipse(a, b, _) => {
                    (a.x - b.x).abs() < 2. || (a.y - b.y).abs() < 2.
                }
                _ => false,
            };
            if !empty {
                self.scene.add(s);
            }
        }
        cx.notify();
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let k = &ev.keystroke;
        let ctrl = k.modifiers.control || k.modifiers.platform;
        if self.typing.is_some() {
            if k.key == "escape" {
                self.drop_text(cx);
                cx.stop_propagation();
            }
            // Everything else is typing.
            return;
        }
        match k.key.as_str() {
            "escape" => self.cancel(cx),
            "enter" if ctrl => self.attach(window, cx),
            "z" if ctrl && k.modifiers.shift => self.redo(cx),
            "z" if ctrl => self.undo(window, cx),
            "y" if ctrl => self.redo(cx),
            key if !ctrl && !k.modifiers.alt => match Tool::key(key) {
                Some(t) => self.set_tool(t, window, cx),
                None => return,
            },
            _ => return,
        }
        cx.stop_propagation();
    }

    // ---- drawing -----------------------------------------------------------

    fn render_toolbar(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let theme = cx.theme();
        let sep = || div().w(px(1.)).h(px(20.)).mx_1().bg(cx.theme().border);
        let tools = Tool::ALL.map(|t| {
            Button::new(("sketch-tool", t as usize))
                .ghost()
                .small()
                .icon(t.icon())
                .selected(self.tool == t)
                .tooltip(t.label())
                .on_click(cx.listener(move |this, _, window, cx| this.set_tool(t, window, cx)))
        });
        let swatches = model::COLORS.iter().enumerate().map(|(i, &c)| {
            let on = self.color == c;
            div()
                .id(("sketch-color", i))
                .size(px(20.))
                .rounded_full()
                .cursor_pointer()
                .bg(hsla(c))
                .border_2()
                .border_color(if on { theme.primary } else { theme.border })
                .when(on, |el| el.shadow_sm())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.color = c;
                    // Retint the text being typed.
                    cx.notify();
                }))
        });
        let sizes = Size::ALL.map(|s| {
            let dot = s.width() + 2.;
            div()
                .id(("sketch-size", s as usize))
                .size(px(26.))
                .rounded_md()
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .when(self.size == s, |el| el.bg(theme.accent))
                .hover(|el| el.bg(theme.accent.opacity(0.6)))
                .tooltip(move |window, cx| {
                    gpui_component::tooltip::Tooltip::new(match s {
                        Size::Small => "Thin",
                        Size::Medium => "Medium",
                        Size::Large => "Thick",
                    })
                    .build(window, cx)
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.size = s;
                    cx.notify();
                }))
                .child(div().size(px(dot)).rounded_full().bg(theme.foreground))
        });
        h_flex()
            .w_full()
            .gap_1()
            .flex_wrap()
            .children(tools)
            .child(sep())
            .child(h_flex().gap_1p5().children(swatches))
            .child(sep())
            .children(sizes)
            .child(
                Button::new("sketch-fill")
                    .ghost()
                    .small()
                    .icon(Lucide::PaintBucket)
                    .selected(self.fill)
                    .tooltip("Fill boxes and ellipses")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.fill = !this.fill;
                        cx.notify();
                    })),
            )
            .child(div().flex_1())
            .child(
                Button::new("sketch-undo")
                    .ghost()
                    .small()
                    .icon(Lucide::Undo2)
                    .tooltip("Undo (Ctrl+Z)")
                    .disabled(!self.scene.can_undo() && self.typing.is_none())
                    .on_click(cx.listener(|this, _, window, cx| this.undo(window, cx))),
            )
            .child(
                Button::new("sketch-redo")
                    .ghost()
                    .small()
                    .icon(Lucide::Redo2)
                    .tooltip("Redo (Ctrl+Y)")
                    .disabled(!self.scene.can_redo())
                    .on_click(cx.listener(|this, _, _, cx| this.redo(cx))),
            )
            .child(
                Button::new("sketch-clear")
                    .ghost()
                    .small()
                    .icon(IconName::Delete)
                    .tooltip("Clear everything (undo brings it back)")
                    .disabled(self.scene.is_empty())
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.commit_text(window, cx);
                        this.scene.clear();
                        cx.notify();
                    })),
            )
            .into_any_element()
    }

    fn render_canvas(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let mut shapes: Vec<Shape> = self.scene.shapes().to_vec();
        shapes.extend(self.drawing.clone());
        let texts: Vec<Shape> = shapes
            .iter()
            .filter(|s| matches!(s.kind, Kind::Text(..)))
            .cloned()
            .collect();
        let bounds_out = self.canvas.clone();
        let paint = canvas(
            move |bounds, _, _| bounds_out.set(bounds),
            move |bounds, _, window, _| {
                for s in &shapes {
                    paint_shape(s, bounds.origin, window);
                }
            },
        )
        .absolute()
        .inset_0()
        .size_full();
        let typing = self.typing.as_ref().map(|t| {
            div()
                .absolute()
                .left(px(t.at.x - 4.))
                .top(px(t.at.y - 2.))
                .min_w(px(160.))
                .text_size(px(self.size.text()))
                .text_color(hsla(self.color))
                .child(
                    Input::new(&t.input)
                        .appearance(false)
                        .text_size(px(self.size.text())),
                )
        });
        let cursor = match self.tool {
            Tool::Text => gpui::CursorStyle::IBeam,
            Tool::Eraser => gpui::CursorStyle::PointingHand,
            _ => gpui::CursorStyle::Crosshair,
        };
        div()
            .id("sketch-canvas")
            .relative()
            .flex_1()
            .w_full()
            .min_h(px(120.))
            .rounded_lg()
            .overflow_hidden()
            .bg(gpui::white())
            .border_1()
            .border_color(cx.theme().border)
            .cursor(cursor)
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_down))
            .on_mouse_move(cx.listener(Self::on_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_up))
            .child(paint)
            .children(texts.into_iter().map(|s| {
                let Kind::Text(at, text) = &s.kind else {
                    unreachable!()
                };
                let size = s.size.text();
                div()
                    .absolute()
                    .left(px(at.x))
                    .top(px(at.y))
                    .whitespace_nowrap()
                    .text_size(px(size))
                    .line_height(px(size * 1.25))
                    .text_color(hsla(s.color))
                    .child(text.clone())
            }))
            .children(typing)
            .into_any_element()
    }
}

/// Draw one shape (text is drawn by elements, not here).
fn paint_shape(s: &Shape, origin: Point<Pixels>, window: &mut Window) {
    let at = |p: Pt| point(origin.x + px(p.x), origin.y + px(p.y));
    let color = hsla(s.color);
    let w = s.width();
    let stroke = || {
        PathBuilder::stroke(px(w)).with_style(PathStyle::Stroke(StrokeOptions {
            line_width: w,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Default::default()
        }))
    };
    let polyline = |pts: &[Pt], close: bool, mut b: PathBuilder| {
        if let Some((first, rest)) = pts.split_first() {
            b.move_to(at(*first));
            for p in rest {
                b.line_to(at(*p));
            }
            if close {
                b.close();
            }
        }
        b
    };
    let mut paths = Vec::new();
    match &s.kind {
        Kind::Pen(pts) if pts.len() == 1 => {
            paths.push(polyline(
                &model::ellipse_points(
                    pt(pts[0].x - w / 2., pts[0].y - w / 2.),
                    pt(pts[0].x + w / 2., pts[0].y + w / 2.),
                ),
                true,
                PathBuilder::fill(),
            ));
        }
        Kind::Pen(pts) => paths.push(polyline(pts, false, stroke())),
        Kind::Line(a, b) => paths.push(polyline(&[*a, *b], false, stroke())),
        Kind::Arrow(a, b) => {
            let [h1, h2] = model::arrow_head(*a, *b, w);
            let mut p = polyline(&[*a, *b], false, stroke());
            p.move_to(at(h1));
            p.line_to(at(*b));
            p.line_to(at(h2));
            paths.push(p);
        }
        Kind::Rect(a, b, fill) => {
            let (l, t, r, btm) = model::norm(*a, *b);
            let pts = [pt(l, t), pt(r, t), pt(r, btm), pt(l, btm)];
            if *fill {
                paths.push(polyline(&pts, true, PathBuilder::fill()));
            }
            paths.push(polyline(&pts, true, stroke()));
        }
        Kind::Ellipse(a, b, fill) => {
            let pts = model::ellipse_points(*a, *b);
            if *fill {
                paths.push(polyline(&pts, true, PathBuilder::fill()));
            }
            paths.push(polyline(&pts, true, stroke()));
        }
        Kind::Text(..) => {}
    }
    for p in paths {
        if let Ok(path) = p.build() {
            window.paint_path(path, color);
        }
    }
}

impl Render for SketchPad {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.focus_pending) && self.typing.is_none() {
            window.focus(&self.focus, cx);
        }
        let vp = window.viewport_size();
        let card_w = (vp.width - px(64.)).min(px(1280.)).max(px(320.));
        let card_h = (vp.height - px(64.)).min(px(860.)).max(px(280.));
        let toolbar = self.render_toolbar(cx);
        let canvas = self.render_canvas(cx);
        let card = v_flex()
            .w(card_w)
            .h(card_h)
            .p_4()
            .gap_3()
            .rounded_xl()
            .bg(cx.theme().background)
            .border_1()
            .border_color(cx.theme().border)
            .shadow_lg()
            .child(
                h_flex()
                    .gap_2()
                    .child(Icon::new(Lucide::Palette).text_color(cx.theme().primary))
                    .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child("Sketch"))
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child("Draw it out, then attach it to your message"),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("sketch-close")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Close)
                            .tooltip("Close (Esc) \u{2014} the sketch is kept for next time")
                            .on_click(cx.listener(|this, _, _, cx| this.cancel(cx))),
                    ),
            )
            .child(toolbar)
            .child(canvas)
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child("P L A R O T E pick tools \u{00b7} Ctrl+Z undo \u{00b7} Ctrl+Enter attach"),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("sketch-cancel")
                            .ghost()
                            .small()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| this.cancel(cx))),
                    )
                    .child(
                        Button::new("sketch-attach")
                            .primary()
                            .small()
                            .icon(Lucide::ImagePlus)
                            .label("Attach sketch")
                            .loading(self.exporting)
                            .disabled(self.scene.is_empty() && self.typing.is_none())
                            .on_click(cx.listener(|this, _, window, cx| this.attach(window, cx))),
                    ),
            );
        div()
            .id("sketch-scrim")
            .key_context("SketchPad")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            .w(vp.width)
            .h(vp.height)
            .flex()
            .items_center()
            .justify_center()
            .bg(gpui::black().opacity(0.55))
            .occlude()
            // Clicks on the scrim must not reach what is underneath.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .child(card)
    }
}
