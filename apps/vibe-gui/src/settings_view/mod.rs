//! The Settings screen (gear in the top bar, Ctrl+, / Cmd+,): a section
//! list on the left, the section's settings on the right. Every change is
//! saved right away through [`crate::app_settings::change`] and applies
//! live; Escape or × closes it.
//!
//! Sections: [`Section`]. Keybindings live in [`keys`], the voice form in
//! [`voice`], the agents list in [`agents`], the Claude page in [`claude`]
//! (with [`claude_memory`], [`claude_mcp`] and [`claude_plugins`]), updates
//! and the version in
//! [`updates`], installed plugins and the projects' ones in [`plugins`],
//! the host's notification rules in [`notifications`].

mod agents;
mod claude;
mod claude_copy;
mod claude_marketplaces;
mod claude_mcp;
mod claude_memory;
mod claude_plugins;
mod claude_profile;
mod keys;
mod notifications;
mod notify_phone;
mod plugins;
mod setup;
mod updates;
mod usage;
mod voice;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, EventEmitter, FocusHandle, Focusable, FontWeight,
    Render, SharedString, Subscription, Window, div, px,
};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, IndexPath, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    input::{Input, InputEvent, InputState},
    select::{Select, SelectEvent, SelectState},
    switch::Switch,
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;

use crate::app_settings;
use crate::logic::keymap::Command;
use crate::settings::{CursorStyle, DefaultView, DiffLayout, Settings};
use crate::terminal::{font, settings as term_settings};

pub use voice::VoiceForm;

/// A page of the settings screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Section {
    Appearance,
    Terminal,
    Editor,
    Sessions,
    Notifications,
    Voice,
    Connection,
    Setup,
    Accounts,
    Keybindings,
    Agents,
    Claude,
    Plugins,
    Usage,
    Updates,
}

impl Section {
    pub const ALL: [Section; 15] = [
        Section::Appearance,
        Section::Terminal,
        Section::Editor,
        Section::Sessions,
        Section::Notifications,
        Section::Voice,
        Section::Connection,
        Section::Setup,
        Section::Accounts,
        Section::Keybindings,
        Section::Agents,
        Section::Claude,
        Section::Plugins,
        Section::Usage,
        Section::Updates,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Section::Appearance => "Appearance",
            Section::Terminal => "Terminal",
            Section::Editor => "Editor & Diff",
            Section::Sessions => "Sessions",
            Section::Notifications => "Notifications",
            Section::Voice => "Voice",
            Section::Connection => "Connection",
            Section::Setup => "Server setup",
            Section::Accounts => "Accounts",
            Section::Keybindings => "Keyboard shortcuts",
            Section::Agents => "Agents",
            Section::Claude => "Claude",
            Section::Plugins => "Plugins",
            Section::Usage => "Usage",
            Section::Updates => "Updates & about",
        }
    }

    fn icon(self) -> Lucide {
        match self {
            Section::Appearance => Lucide::Palette,
            Section::Terminal => Lucide::SquareTerminal,
            Section::Editor => Lucide::FileDiff,
            Section::Sessions => Lucide::Layers,
            Section::Notifications => Lucide::Bell,
            Section::Voice => Lucide::Mic,
            Section::Connection => Lucide::Globe,
            Section::Setup => Lucide::Wrench,
            Section::Accounts => Lucide::UserRound,
            Section::Keybindings => Lucide::Keyboard,
            Section::Agents => Lucide::Bot,
            Section::Claude => Lucide::Sparkles,
            Section::Plugins => Lucide::Puzzle,
            Section::Usage => Lucide::ChartColumn,
            Section::Updates => Lucide::CircleArrowUp,
        }
    }

    fn blurb(self) -> &'static str {
        match self {
            Section::Appearance => "Theme and text size of the whole app.",
            Section::Terminal => {
                "The session console. VIBE_TERM_* environment variables still win."
            }
            Section::Editor => "How changes are shown.",
            Section::Sessions => "New sessions and how the window asks for you.",
            Section::Notifications => {
                "What notifies on this host, and where: the desktop, the phone. Saved on the host, for every computer you connect from."
            }
            Section::Voice => "Push-to-talk in the chat composer: where speech becomes text.",
            Section::Connection => "Hosts you connected to recently.",
            Section::Setup => {
                "What this server needs for sessions: Claude Code, its login, git and GitHub."
            }
            Section::Accounts => {
                "Git hosting accounts on this server, for pushes, pull requests and updates."
            }
            Section::Keybindings => "Click a shortcut, then press the new keys.",
            Section::Agents => "The coding agents sessions can run.",
            Section::Claude => {
                "Claude Code on this server: permissions, model, memory, MCP servers and plugins."
            }
            Section::Plugins => {
                "Support for kinds of projects (game engines, frameworks): install, update, enable per project."
            }
            Section::Usage => {
                "Plan limits, and what your agents' tokens would have cost on the API."
            }
            Section::Updates => {
                "New master builds, fetched by the server and installed in one click."
            }
        }
    }
}

/// Emitted to the app shell.
#[derive(Debug, Clone)]
pub enum SettingsEvent {
    Close,
}

/// "Automatic" entry of the font list.
const AUTO_FONT: &str = "Automatic (best installed)";

/// "System" entry of the theme list.
const SYSTEM_THEME: &str = "System (Vibe Dark / Vibe Light)";

pub struct SettingsView {
    section: Section,
    focus: FocusHandle,
    font_select: Entity<SelectState<Vec<SharedString>>>,
    theme_select: Entity<SelectState<Vec<SharedString>>>,
    scrollback: Entity<InputState>,
    key_filter: Entity<InputState>,
    /// The command whose shortcut is being recorded.
    capturing: Option<Command>,
    capture_error: Option<SharedString>,
    capture_sub: Option<Subscription>,
    voice: VoiceForm,
    agents: agents::AgentsPane,
    /// Settings → Claude.
    claude: claude::ClaudePane,
    /// Settings → Plugins.
    plugins: plugins::PluginsPane,
    /// Settings → Notifications.
    notify_pane: notifications::NotifyPane,
    updates: Entity<crate::updates::UpdateCenter>,
    /// Plan limits and token history (Usage).
    usage: Entity<crate::usage::UsageCenter>,
    usage_pane: usage::UsagePane,
    /// Server readiness and accounts (Server setup, Accounts).
    setup: Entity<crate::setup::SetupCenter>,
    setup_form: setup::SetupForm,
    /// The daemon's greeting (for the version shown under Updates).
    welcome: Option<crate::backend::Welcome>,
    /// Last validation error (shown under the section title).
    error: Option<SharedString>,
    _subs: Vec<Subscription>,
}

impl EventEmitter<SettingsEvent> for SettingsView {}

impl Focusable for SettingsView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// Monospace families installed (plus the configured one), "Automatic"
/// first; the index of the current choice.
fn font_items(window: &Window, s: &Settings) -> (Vec<SharedString>, usize) {
    let all = window.text_system().all_font_names();
    let mut fonts = font::monospace_candidates(&all);
    if let Some(f) = &s.terminal.font_family
        && !fonts.iter().any(|x| x.eq_ignore_ascii_case(f))
    {
        fonts.insert(0, f.clone());
    }
    let selected = s
        .terminal
        .font_family
        .as_ref()
        .and_then(|f| fonts.iter().position(|x| x.eq_ignore_ascii_case(f)))
        .map_or(0, |i| i + 1);
    let mut items: Vec<SharedString> = vec![AUTO_FONT.into()];
    items.extend(fonts.into_iter().map(SharedString::from));
    (items, selected)
}

/// "System" then every installed theme; the index of the current choice
/// (a theme that isn't installed shows as the Vibe Dark it falls back to).
fn theme_items(cx: &App) -> (Vec<SharedString>, usize) {
    let themes = crate::themes::get(cx);
    let s = &app_settings::get(cx).appearance;
    let mut items: Vec<SharedString> = vec![SYSTEM_THEME.into()];
    items.extend(themes.entries().iter().map(|t| t.name.clone()));
    let selected = if s.follows_system() {
        0
    } else {
        let name = &themes.resolve(s.theme_name(true)).name;
        items.iter().position(|i| i == name).unwrap_or(0)
    };
    (items, selected)
}

impl SettingsView {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        section: Section,
        backend: Option<crate::backend::Backend>,
        updates: Entity<crate::updates::UpdateCenter>,
        usage: Entity<crate::usage::UsageCenter>,
        setup: Entity<crate::setup::SetupCenter>,
        welcome: Option<crate::backend::Welcome>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let s = app_settings::get(cx).clone();
        let (fonts, selected) = font_items(window, &s);
        let font_select = cx.new(|cx| {
            SelectState::new(fonts, Some(IndexPath::new(selected)), window, cx).searchable(true)
        });
        let (themes, selected) = theme_items(cx);
        let theme_select = cx.new(|cx| {
            SelectState::new(themes, Some(IndexPath::new(selected)), window, cx).searchable(true)
        });
        let scrollback = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("5000")
                .default_value(s.terminal.scrollback.to_string())
        });
        let key_filter = cx.new(|cx| InputState::new(window, cx).placeholder("Filter shortcuts…"));
        let mut subs = vec![
            cx.observe(&updates, |_, _, cx| cx.notify()),
            cx.observe(&usage, |_, _, cx| cx.notify()),
            cx.observe(&setup, |_, _, cx| cx.notify()),
            cx.subscribe(
                &theme_select,
                |_, _, ev: &SelectEvent<Vec<SharedString>>, cx| {
                    let SelectEvent::Confirm(Some(choice)) = ev else {
                        return;
                    };
                    let name = (choice.as_ref() != SYSTEM_THEME).then_some(choice.as_ref());
                    let dark = name.is_none_or(|n| crate::themes::get(cx).resolve(n).dark);
                    app_settings::change(cx, |s| s.appearance.set_theme(name, dark));
                },
            ),
            // Themes added or removed in the themes folder, or the theme
            // changed elsewhere (the palette): keep the list in step.
            cx.observe_global_in::<crate::themes::Themes>(window, |this, window, cx| {
                this.sync_theme_select(window, cx)
            }),
            cx.observe_global_in::<gpui_component::Theme>(window, |this, window, cx| {
                this.sync_theme_select(window, cx)
            }),
            cx.subscribe(
                &font_select,
                |_, _, ev: &SelectEvent<Vec<SharedString>>, cx| {
                    let SelectEvent::Confirm(choice) = ev;
                    let family = choice
                        .as_ref()
                        .filter(|f| f.as_ref() != AUTO_FONT)
                        .map(|f| f.to_string());
                    app_settings::change(cx, |s| s.terminal.font_family = family);
                },
            ),
            cx.subscribe(&scrollback, |this, input, ev: &InputEvent, cx| match ev {
                InputEvent::PressEnter { .. } | InputEvent::Blur => {
                    let text = input.read(cx).value().trim().to_string();
                    match text.parse::<usize>() {
                        Ok(n) => {
                            let n = n.min(term_settings::MAX_SCROLLBACK);
                            this.error = None;
                            app_settings::change(cx, |s| s.terminal.scrollback = n);
                        }
                        Err(_) => {
                            this.error = Some("Scrollback: enter a number of lines.".into());
                        }
                    }
                    cx.notify();
                }
                _ => {}
            }),
            cx.subscribe(&key_filter, |_, _, ev: &InputEvent, cx| {
                if let InputEvent::Change = ev {
                    cx.notify();
                }
            }),
        ];
        let voice = VoiceForm::new(&s.voice, window, cx);
        let setup_form = setup::SetupForm::new(window, cx);
        let usage_pane = usage::UsagePane::new(window, cx);
        subs.extend(usage_pane.subscribe(cx));
        let (notify_pane, notify_subs) = notifications::NotifyPane::new(window, cx);
        subs.extend(notify_subs);
        // Settings → Usage keeps the history fresh only while it shows.
        subs.push(cx.on_release(|this: &mut Self, cx| {
            this.usage
                .update(cx, |u, cx| u.set_settings_open(false, cx));
        }));
        if section == Section::Usage {
            usage.update(cx, |u, cx| u.set_settings_open(true, cx));
        }
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        Self {
            section,
            focus,
            font_select,
            theme_select,
            scrollback,
            key_filter,
            capturing: None,
            capture_error: None,
            capture_sub: None,
            voice,
            error: None,
            agents: agents::AgentsPane::new(backend),
            claude: Default::default(),
            plugins: Default::default(),
            notify_pane,
            updates,
            usage,
            usage_pane,
            setup,
            setup_form,
            welcome,
            _subs: subs,
        }
    }

    pub fn section(&self) -> Section {
        self.section
    }

    fn sync_theme_select(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (items, selected) = theme_items(cx);
        self.theme_select.update(cx, |sel, cx| {
            if sel.selected_value() != items.get(selected) {
                sel.set_items(items, window, cx);
                sel.set_selected_index(Some(IndexPath::new(selected)), window, cx);
            }
        });
    }

    pub fn show(&mut self, section: Section, cx: &mut Context<Self>) {
        if section != self.section {
            let open = section == Section::Usage;
            self.usage.update(cx, |u, cx| u.set_settings_open(open, cx));
        }
        self.section = section;
        self.stop_capture(cx);
        self.error = None;
        cx.notify();
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        self.stop_capture(cx);
        cx.emit(SettingsEvent::Close);
    }

    // ---- rendering helpers ------------------------------------------------

    /// One setting: title and description on the left, the control right.
    fn row(
        title: impl Into<SharedString>,
        description: Option<SharedString>,
        control: impl IntoElement,
        cx: &App,
    ) -> AnyElement {
        let theme = cx.theme();
        h_flex()
            .w_full()
            .py_3()
            .gap_6()
            .justify_between()
            .border_b_1()
            .border_color(theme.border.opacity(0.6))
            .child(
                v_flex()
                    .min_w_0()
                    .flex_1()
                    .gap_0p5()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .child(title.into()),
                    )
                    .when_some(description, |el, d| {
                        el.child(div().text_xs().text_color(theme.muted_foreground).child(d))
                    }),
            )
            .child(div().flex_shrink_0().child(control))
            .into_any_element()
    }

    /// A segmented choice: one button per option.
    fn segmented<T: Copy + PartialEq + 'static>(
        id: &'static str,
        options: &[(T, &'static str, Option<Lucide>)],
        current: T,
        apply: fn(&mut Settings, T),
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let mut row = h_flex()
            .p(px(2.))
            .gap(px(2.))
            .rounded_lg()
            .bg(theme.secondary)
            .border_1()
            .border_color(theme.border);
        for (ix, (value, label, icon)) in options.iter().copied().enumerate() {
            let active = value == current;
            row = row.child(
                h_flex()
                    .id((id, ix))
                    .h(px(26.))
                    .px_3()
                    .gap_1p5()
                    .rounded_md()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .cursor_pointer()
                    .when(active, |el| {
                        el.bg(theme.background)
                            .text_color(theme.foreground)
                            .shadow_xs()
                    })
                    .when(!active, |el| {
                        el.text_color(theme.muted_foreground)
                            .hover(|st| st.text_color(theme.foreground))
                    })
                    .on_click(cx.listener(move |_, _, _, cx| {
                        app_settings::change(cx, |s| apply(s, value));
                    }))
                    .when_some(icon, |el, i| el.child(Icon::new(i).xsmall()))
                    .child(label),
            );
        }
        row.into_any_element()
    }

    /// − value +, clamped to `min..=max`.
    #[allow(clippy::too_many_arguments)]
    fn stepper(
        id: &'static str,
        value: f32,
        step: f32,
        min: f32,
        max: f32,
        label: String,
        apply: fn(&mut Settings, f32),
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let set = move |v: f32, cx: &mut App| {
            let v = ((v / step).round() * step).clamp(min, max);
            app_settings::change(cx, |s| apply(s, v));
        };
        h_flex()
            .gap_1()
            .child(
                Button::new((id, 0usize))
                    .outline()
                    .small()
                    .icon(Lucide::Minus)
                    .disabled(value <= min)
                    .on_click(move |_, _, cx| set(value - step, cx)),
            )
            .child(
                div()
                    .w(px(64.))
                    .text_center()
                    .text_sm()
                    .font_family(crate::workspace::mono())
                    .text_color(theme.foreground)
                    .child(label),
            )
            .child(
                Button::new((id, 1usize))
                    .outline()
                    .small()
                    .icon(Lucide::Plus)
                    .disabled(value >= max)
                    .on_click(move |_, _, cx| set(value + step, cx)),
            )
            .into_any_element()
    }

    fn switch(id: &'static str, on: bool, apply: fn(&mut Settings, bool)) -> impl IntoElement {
        Switch::new(id)
            .checked(on)
            .on_click(move |checked: &bool, _, cx| {
                let v = *checked;
                app_settings::change(cx, |s| apply(s, v));
            })
    }

    // ---- sections -----------------------------------------------------------

    fn render_appearance(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = app_settings::get(cx).clone();
        let theme = Select::new(&self.theme_select)
            .w(px(260.))
            .small()
            .search_placeholder("Search themes…");
        let dir = crate::settings::themes_dir();
        let open_dir = Button::new("open-themes-dir")
            .outline()
            .small()
            .icon(Lucide::FolderOpen)
            .label("Open folder")
            .disabled(dir.is_none())
            .on_click(move |_, _, cx| {
                if let Some(d) = &dir {
                    if let Err(e) = std::fs::create_dir_all(d) {
                        log::warn!("cannot create {}: {e}", d.display());
                    }
                    cx.open_with_system(d);
                }
            });
        let failed = crate::themes::get(cx).failed().to_vec();
        let ui_theme = cx.theme();
        let failed_note = (!failed.is_empty()).then(|| {
            v_flex()
                .mt_2()
                .px_3()
                .py_2()
                .gap_1()
                .rounded_md()
                .bg(ui_theme.warning.opacity(0.12))
                .border_1()
                .border_color(ui_theme.warning.opacity(0.4))
                .text_xs()
                .children(failed.into_iter().map(|(file, why)| {
                    h_flex()
                        .gap_2()
                        .child(
                            Icon::new(IconName::TriangleAlert)
                                .xsmall()
                                .text_color(ui_theme.warning),
                        )
                        .child(format!("{file} didn't load: {why}"))
                }))
        });
        let size = s.appearance.ui_font_size();
        let ui_size = Self::stepper(
            "ui-font-size",
            size,
            1.0,
            *crate::settings::UI_FONT_SIZES.start(),
            *crate::settings::UI_FONT_SIZES.end(),
            format!("{size:.0} px"),
            |s, v| s.appearance.ui_font_size = v,
            cx,
        );
        v_flex()
            .children(failed_note)
            .child(Self::row(
                "Theme",
                Some(format!(
                    "Colors the whole app: the UI, the editor, diffs and the terminal. System follows your OS light / dark setting. Also \"Theme: Switch…\" in the command palette{}.",
                    crate::commands::hint(Command::SwitchTheme, cx)
                )
                .into()),
                theme,
                cx,
            ))
            .child(Self::row(
                "Custom themes",
                Some(match crate::settings::themes_dir() {
                    Some(d) => format!(
                        "Drop theme files (.json, gpui-component / Zed format) into {}. They show up right away.",
                        d.display()
                    )
                    .into(),
                    None => "No config folder on this computer.".into(),
                }),
                open_dir,
                cx,
            ))
            .child(Self::row(
                "UI text size",
                Some("Base size of labels, buttons and menus (default 16 px).".into()),
                ui_size,
                cx,
            ))
            .into_any_element()
    }

    fn render_terminal(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = app_settings::get(cx).clone();
        let t = &s.terminal;
        let env = term_settings::env_overrides(|k| std::env::var(k).ok());
        let font_select = Select::new(&self.font_select)
            .w(px(260.))
            .small()
            .search_placeholder("Search fonts…");
        let font_size = Self::stepper(
            "term-font-size",
            t.font_size,
            1.0,
            8.0,
            32.0,
            format!("{:.0} px", t.font_size),
            |s, v| s.terminal.font_size = v,
            cx,
        );
        let line_height = Self::stepper(
            "term-line-height",
            t.line_height,
            0.1,
            *term_settings::LINE_HEIGHTS.start(),
            *term_settings::LINE_HEIGHTS.end(),
            format!("{:.1}×", t.line_height),
            |s, v| s.terminal.line_height = v,
            cx,
        );
        let cursor = Self::segmented(
            "cursor-style",
            &[
                (CursorStyle::Block, "Block", None),
                (CursorStyle::Bar, "Bar", None),
                (CursorStyle::Underline, "Underline", None),
            ],
            t.cursor_style,
            |s, v| s.terminal.cursor_style = v,
            cx,
        );
        let theme = cx.theme();
        let env_note = (!env.is_empty()).then(|| {
            h_flex()
                .mt_2()
                .px_3()
                .py_2()
                .gap_2()
                .rounded_md()
                .bg(theme.warning.opacity(0.12))
                .border_1()
                .border_color(theme.warning.opacity(0.4))
                .text_xs()
                .child(
                    Icon::new(IconName::TriangleAlert)
                        .xsmall()
                        .text_color(theme.warning),
                )
                .child(format!(
                    "Overridden by the environment: {}",
                    env.iter()
                        .map(|(k, v)| format!("{k}={v}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ))
        });
        v_flex()
            .children(env_note)
            .child(Self::row(
                "Font family",
                Some("Monospace fonts installed on this computer.".into()),
                font_select,
                cx,
            ))
            .child(Self::row("Font size", None, font_size, cx))
            .child(Self::row(
                "Line height",
                Some("Space between rows, relative to the font's own.".into()),
                line_height,
                cx,
            ))
            .child(Self::row(
                "Scrollback",
                Some("Lines kept above the screen (0 to 100 000); saved on Enter or when you leave the field. Applies to new sessions.".into()),
                div().w(px(120.)).child(Input::new(&self.scrollback).small()),
                cx,
            ))
            .child(Self::row(
                "Cursor",
                Some("Programs may still ask for their own shape.".into()),
                cursor,
                cx,
            ))
            .child(Self::row(
                "Blinking cursor",
                None,
                Self::switch("cursor-blink", t.cursor_blink, |s, v| s.terminal.cursor_blink = v),
                cx,
            ))
            .child(Self::row(
                "Copy on select",
                Some("Copy a mouse selection to the clipboard as soon as you release the button.".into()),
                Self::switch("copy-on-select", t.copy_on_select, |s, v| {
                    s.terminal.copy_on_select = v
                }),
                cx,
            ))
            .into_any_element()
    }

    fn render_editor(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = app_settings::get(cx).clone();
        let layout = Self::segmented(
            "diff-layout",
            &[
                (DiffLayout::Split, "Split", Some(Lucide::Columns2)),
                (DiffLayout::Unified, "Unified", Some(Lucide::Rows2)),
            ],
            s.diff_layout,
            |s, v| s.diff_layout = v,
            cx,
        );
        v_flex()
            .child(Self::row(
                "Diff layout",
                Some(format!(
                    "Side by side or one column. Also in the diff toolbar and the command palette{}.",
                    crate::commands::hint(Command::ToggleDiffLayout, cx)
                )
                .into()),
                layout,
                cx,
            ))
            .into_any_element()
    }

    fn render_sessions(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = app_settings::get(cx).clone();
        let view = Self::segmented(
            "default-view",
            &[
                (
                    DefaultView::Console,
                    "Console",
                    Some(Lucide::SquareTerminal),
                ),
                (DefaultView::Chat, "Chat", Some(Lucide::MessageSquare)),
            ],
            s.sessions.default_view,
            |s, v| s.sessions.default_view = v,
            cx,
        );
        v_flex()
            .child(Self::row(
                "Open new sessions in",
                Some(format!(
                    "Switch any time with the header toggle{}.",
                    crate::commands::hint(Command::ToggleChatView, cx)
                )
                .into()),
                view,
                cx,
            ))
            .child(Self::row(
                "Notifications",
                Some("Which ones show (finished turns, input requests, Actions runs), per host and project.".into()),
                Button::new("open-notify-settings")
                    .outline()
                    .small()
                    .icon(Lucide::Bell)
                    .label("Notification settings")
                    .on_click(cx.listener(|this, _, _, cx| this.show(Section::Notifications, cx))),
                cx,
            ))
            .child(Self::row(
                "Request window attention",
                Some("Flash the taskbar (Windows, Linux) or bounce the dock (macOS) with a system notification. This computer only.".into()),
                Self::switch("request-attention", s.sessions.request_attention, |s, v| {
                    s.sessions.request_attention = v
                }),
                cx,
            ))
            .into_any_element()
    }

    fn render_connection(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = app_settings::get(cx).clone();
        let theme = cx.theme();
        let mut list = v_flex()
            .mt_2()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .overflow_hidden();
        if s.recent_hosts.is_empty() {
            list = list.child(
                div()
                    .px_3()
                    .py_3()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(
                        "No recent hosts yet. Hosts you connect to over ssh (or WSL) show up here.",
                    ),
            );
        }
        for (ix, host) in s.recent_hosts.iter().enumerate() {
            let h = host.clone();
            list = list.child(
                h_flex()
                    .px_3()
                    .py_2()
                    .gap_3()
                    .when(ix > 0, |el| el.border_t_1().border_color(theme.border))
                    .child(
                        Icon::new(Lucide::Server)
                            .small()
                            .text_color(theme.muted_foreground),
                    )
                    .child(
                        div()
                            .flex_1()
                            .text_sm()
                            .font_family(crate::workspace::mono())
                            .child(crate::settings::HostChoice::from_recent(host).label()),
                    )
                    .when(
                        s.last_host == Some(crate::settings::HostChoice::from_recent(host)),
                        |el| {
                            el.child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child("last used"),
                            )
                        },
                    )
                    .child(
                        Button::new(("forget-host", ix))
                            .ghost()
                            .xsmall()
                            .icon(Lucide::Trash)
                            .tooltip("Remove from recent hosts")
                            .on_click(move |_, _, cx| {
                                let h = h.clone();
                                app_settings::change(cx, move |s| s.forget_host(&h));
                            }),
                    ),
            );
        }
        v_flex()
            .child(
                h_flex()
                    .justify_between()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .child("Recent hosts"),
                    )
                    .when(!s.recent_hosts.is_empty(), |el| {
                        el.child(
                            Button::new("forget-all-hosts")
                                .ghost()
                                .xsmall()
                                .label("Clear all")
                                .on_click(|_, _, cx| {
                                    app_settings::change(cx, |s| {
                                        for h in s.recent_hosts.clone() {
                                            s.forget_host(&h);
                                        }
                                    })
                                }),
                        )
                    }),
            )
            .child(list)
            .into_any_element()
    }

    fn render_nav(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let mut nav = v_flex().gap_0p5();
        for (ix, sec) in Section::ALL.into_iter().enumerate() {
            let active = sec == self.section;
            nav = nav.child(
                h_flex()
                    .id(("settings-nav", ix))
                    .h(px(32.))
                    .px_3()
                    .gap_2p5()
                    .rounded_md()
                    .text_sm()
                    .cursor_pointer()
                    .when(active, |el| {
                        el.bg(theme.secondary_active)
                            .text_color(theme.foreground)
                            .font_weight(FontWeight::MEDIUM)
                    })
                    .when(!active, |el| {
                        el.text_color(theme.muted_foreground)
                            .hover(|st| st.bg(theme.secondary_hover).text_color(theme.foreground))
                    })
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.show(sec, cx)))
                    .child(Icon::new(sec.icon()).small())
                    .child(sec.title()),
            );
        }
        let path = crate::settings::default_path()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        v_flex()
            .w(px(232.))
            .flex_shrink_0()
            .h_full()
            .p_3()
            .gap_3()
            .bg(theme.sidebar)
            .border_r_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .px_2()
                    .pt_1()
                    .gap_2()
                    .child(Icon::new(Lucide::Settings).small())
                    .child(
                        div()
                            .text_base()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Settings"),
                    ),
            )
            .child(nav)
            .child(div().flex_1())
            .child(
                v_flex()
                    .px_2()
                    .gap_1()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(format!("Vibe IDE {}", crate::vibe_build_info().display()))
                    .child(format!("Saved to {path}")),
            )
            .into_any_element()
    }
}

impl Render for SettingsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let nav = self.render_nav(cx);
        let body = match self.section {
            Section::Appearance => self.render_appearance(cx),
            Section::Terminal => self.render_terminal(cx),
            Section::Editor => self.render_editor(cx),
            Section::Sessions => self.render_sessions(cx),
            Section::Notifications => self.render_notifications(window, cx),
            Section::Voice => self.render_voice(cx),
            Section::Connection => self.render_connection(cx),
            Section::Setup => self.render_setup(window, cx),
            Section::Accounts => self.render_accounts(cx),
            Section::Keybindings => self.render_keybindings(window, cx),
            Section::Agents => self.render_agents(cx),
            Section::Claude => self.render_claude(window, cx),
            Section::Plugins => self.render_plugins(window, cx),
            Section::Usage => self.render_usage(cx),
            Section::Updates => self.render_updates(cx),
        };
        let theme = cx.theme();
        let section = self.section;
        h_flex()
            .id("settings")
            .key_context("VibeSettings")
            .track_focus(&self.focus)
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .on_key_down(cx.listener(|this, ev: &gpui::KeyDownEvent, _, cx| {
                if ev.keystroke.key == "escape" && this.capturing.is_none() {
                    this.close(cx);
                    cx.stop_propagation();
                }
            }))
            .child(nav)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .px_8()
                            .pt_6()
                            .pb_2()
                            .justify_between()
                            .child(
                                v_flex()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_xl()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .child(section.title()),
                                    )
                                    .child(
                                        div()
                                            .text_sm()
                                            .text_color(theme.muted_foreground)
                                            .child(section.blurb()),
                                    ),
                            )
                            .child(
                                Button::new("settings-close")
                                    .ghost()
                                    .icon(IconName::Close)
                                    .tooltip("Close (Esc)")
                                    .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
                            ),
                    )
                    .when_some(self.error.clone(), |el, e| {
                        el.child(div().mx_8().text_sm().text_color(theme.danger).child(e))
                    })
                    .child(
                        div()
                            .id("settings-body")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .px_8()
                            .pb_8()
                            .child(div().max_w(px(820.)).child(body)),
                    ),
            )
    }
}
