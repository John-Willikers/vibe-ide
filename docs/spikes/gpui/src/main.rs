//! Goal 1: gpui + gpui-component shell: sidebar Tree, two TabBar rows, body text, dark theme.
use gpui::prelude::*;
use gpui::{
    App, AppContext, Bounds, Context, Entity, IntoElement, ParentElement, Render, Styled, Window,
    WindowBounds, WindowOptions, div, px, size,
};
use gpui_component::{
    ActiveTheme, Root, Theme, ThemeMode, h_flex,
    input::{Editor, EditorState},
    list::ListItem,
    tab::{Tab, TabBar},
    tree::{TreeItem, TreeState, tree},
    v_flex,
};

struct Shell {
    tree: Entity<TreeState>,
    editor: Entity<EditorState>,
    session_ix: usize,
    file_ix: usize,
}

impl Shell {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let items = vec![
            TreeItem::new("src", "src")
                .expanded(true)
                .child(TreeItem::new("src/main.rs", "main.rs"))
                .child(TreeItem::new("src/file1.rs", "file1.rs"))
                .child(TreeItem::new("src/file2.rs", "file2.rs")),
            TreeItem::new("Cargo.toml", "Cargo.toml"),
            TreeItem::new("README.md", "README.md"),
        ];
        let tree = cx.new(|cx| TreeState::new(cx).items(items));
        // gpui-component's code editor (rope buffer, line numbers, tree-sitter when the
        // `tree-sitter-rust` feature is enabled). Needs &mut Window at construction.
        let editor = cx.new(|cx| {
            EditorState::new(window, cx)
                .line_number(true)
                .default_value("// file1.rs (gpui-component Editor)\nfn main() {\n    println!(\"hello from gpui spike\");\n}\n")
        });
        Self { tree, editor, session_ix: 0, file_ix: 0 }
    }
}

impl Render for Shell {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let view2 = cx.entity();
        h_flex()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            // ---- sidebar ----
            .child(
                v_flex()
                    .w(px(240.))
                    .h_full()
                    .bg(theme.sidebar)
                    .border_r_1()
                    .border_color(theme.border)
                    .child(div().p_2().text_sm().text_color(theme.muted_foreground).child("EXPLORER"))
                    .child(
                        tree(&self.tree, |ix, entry, selected, _window, _cx| {
                            let indent = px(12. * entry.depth() as f32);
                            let icon = if entry.is_folder() {
                                if entry.is_expanded() { "▾ " } else { "▸ " }
                            } else {
                                "  "
                            };
                            ListItem::new(ix)
                                .selected(selected)
                                .pl(indent + px(8.))
                                .child(format!("{icon}{}", entry.item().label))
                        })
                        .flex_1(),
                    ),
            )
            // ---- main area ----
            .child(
                v_flex()
                    .flex_1()
                    .h_full()
                    .child(
                        TabBar::new("sessions")
                            .selected_index(self.session_ix)
                            // cx.listener(..) also fits TabBar::on_click's Fn(&usize, &mut Window, &mut App)
                            .on_click(cx.listener(|this, ix: &usize, _window, cx| {
                                this.session_ix = *ix;
                                cx.notify();
                            }))
                            .child(Tab::new().label("Session 1"))
                            .child(Tab::new().label("Session 2")),
                    )
                    .child(
                        TabBar::new("files")
                            .underline()
                            .selected_index(self.file_ix)
                            .on_click(move |ix, _window, cx| {
                                view2.update(cx, |this, cx| {
                                    this.file_ix = *ix;
                                    cx.notify();
                                })
                            })
                            .child(Tab::new().label("file1.rs"))
                            .child(Tab::new().label("file2.rs")),
                    )
                    .child(
                        div()
                            .px_4()
                            .py_1()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .font_family("DejaVu Sans Mono")
                            .child(format!("Session {} / file{}.rs", self.session_ix + 1, self.file_ix + 1)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .font_family("DejaVu Sans Mono")
                            .child(Editor::new(&self.editor).bordered(false).h_full()),
                    ),
            )
    }
}

fn main() {
    env_logger::init();
    gpui_platform::application().run(|cx: &mut App| {
        gpui_component::init(cx);
        Theme::change(ThemeMode::Dark, None, cx);

        let bounds = Bounds::centered(None, size(px(1400.), px(900.)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            |window, cx| {
                let shell = cx.new(|cx| Shell::new(window, cx));
                // gpui-component requires Root as the window's root view.
                cx.new(|cx| Root::new(shell, window, cx))
            },
        )
        .detach_and_log_err(cx);
        cx.activate(true);
    });
}
