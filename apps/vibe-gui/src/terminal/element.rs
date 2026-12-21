//! The gpui element that lays out and paints a [`TerminalView`]'s grid.
//!
//! Prepaint sizes the grid to the element's bounds (resizing the model and,
//! debounced, the PTY) and shapes one line per row with a forced cell
//! width, so glyphs from fallback fonts stay on the grid. Paint draws the
//! background runs, the text, the cursor, registers the IME input handler
//! and the window-level mouse listeners (so drags keep working outside).

use gpui::{
    App, Bounds, CursorStyle, DispatchPhase, Element, ElementId, ElementInputHandler, Entity,
    FocusHandle, GlobalElementId, Hitbox, HitboxBehavior, InspectorElementId, LayoutId,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, ScrollEvent, Style, TextAlign, Window,
    fill, relative,
};

use super::view::{PaintState, TerminalView};

pub struct TerminalElement {
    view: Entity<TerminalView>,
    focus: FocusHandle,
}

impl TerminalElement {
    pub fn new(view: Entity<TerminalView>, focus: FocusHandle) -> Self {
        Self { view, focus }
    }
}

pub struct Prepainted {
    hitbox: Hitbox,
    state: PaintState,
}

impl Element for TerminalElement {
    type RequestLayoutState = ();
    type PrepaintState = Prepainted;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = relative(1.).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        let focused = self.focus.is_focused(window);
        let state = self
            .view
            .update(cx, |view, cx| view.layout(bounds, focused, window, cx));
        Prepainted { hitbox, state }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        pre: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let state = &mut pre.state;
        window.paint_quad(fill(bounds, state.background));
        for q in state.quads.drain(..) {
            window.paint_quad(q);
        }
        for (origin, line) in &state.lines {
            let _ = line.paint(*origin, state.cell_h, TextAlign::Left, None, window, cx);
        }
        for q in state.overlays.drain(..) {
            window.paint_quad(q);
        }

        window.set_cursor_style(CursorStyle::IBeam, &pre.hitbox);
        window.handle_input(
            &self.focus,
            ElementInputHandler::new(bounds, self.view.clone()),
            cx,
        );

        let (view, hitbox) = (self.view.clone(), pre.hitbox.clone());
        window.on_mouse_event(move |e: &MouseDownEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble && hitbox.is_hovered(window) {
                view.update(cx, |v, cx| v.mouse_down(e, window, cx));
                cx.stop_propagation();
            }
        });
        let (view, hitbox) = (self.view.clone(), pre.hitbox.clone());
        window.on_mouse_event(move |e: &MouseMoveEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble {
                let hovered = hitbox.is_hovered(window);
                view.update(cx, |v, cx| v.mouse_move(e, hovered, cx));
            }
        });
        let view = self.view.clone();
        window.on_mouse_event(move |e: &MouseUpEvent, phase, _window, cx| {
            if phase == DispatchPhase::Bubble {
                view.update(cx, |v, cx| v.mouse_up(e, cx));
            }
        });
        let (view, hitbox) = (self.view.clone(), pre.hitbox.clone());
        window.on_mouse_event(move |e: &ScrollEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble && hitbox.is_hovered(window) {
                view.update(cx, |v, cx| v.scroll(e, cx));
                cx.stop_propagation();
            }
        });
    }
}
