//! The Connect screen (host picker), shown when `vibe-gui` starts without
//! `--remote`/`--state-dir` and from "Switch host" in the top bar.
//!
//! Lists "This computer", recently used hosts, the installed WSL distros
//! (Windows; listed in the background, `wsl.exe -l -q`) and the `Host`
//! aliases of `~/.ssh/config` (`%USERPROFILE%\.ssh\config` on Windows),
//! plus a field for any host ssh accepts. The last choice is preselected;
//! ↑/↓ move the selection; Enter connects to the typed host, or to the
//! selection when the field is empty.
//! Emits [`HostPickerEvent::Connect`].

use std::path::PathBuf;

use gpui::prelude::*;
use gpui::{
    Context, Entity, EventEmitter, FontWeight, KeyDownEvent, Render, SharedString, Subscription,
    Task, Window, div, px,
};
use gpui_component::{
    ActiveTheme, Icon, IconName, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    input::{Input, InputEvent, InputState},
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;

use crate::logic::hosts;
use crate::settings::{HostChoice, Settings};

/// Emitted to the app shell.
#[derive(Debug, Clone)]
pub enum HostPickerEvent {
    Connect(HostChoice),
}

/// Whether "This computer" is offered: the daemon runs on unix and
/// Windows.
pub const LOCAL_SUPPORTED: bool = cfg!(any(unix, windows));

/// Whether WSL distros are listed (Windows only).
pub const WSL_SUPPORTED: bool = cfg!(windows);

/// `~/.ssh/config` (on Windows `%USERPROFILE%\.ssh\config`).
pub fn ssh_config_path() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".ssh").join("config"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    Local,
    Recent,
    Wsl,
    SshConfig,
}

pub struct HostPicker {
    input: Entity<InputState>,
    entries: Vec<(HostChoice, Source)>,
    selected: usize,
    /// The user moved the selection since the last reload.
    moved: bool,
    error: Option<SharedString>,
    /// What the entries are built from (see [`Self::rebuild`]).
    recent: Vec<String>,
    last: Option<HostChoice>,
    config_hosts: Vec<String>,
    /// Installed WSL distros; `None` until listed (or off Windows).
    wsl: Option<Vec<String>>,
    wsl_task: Option<Task<()>>,
    _sub: Subscription,
}

impl EventEmitter<HostPickerEvent> for HostPicker {}

impl HostPicker {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("user@host, or a Host alias from ~/.ssh/config")
        });
        let sub = cx.subscribe_in(&input, window, |this, _, ev: &InputEvent, _, cx| match ev {
            InputEvent::PressEnter { .. } => this.submit(cx),
            InputEvent::Change if this.error.take().is_some() => cx.notify(),
            _ => {}
        });
        Self {
            input,
            entries: Vec::new(),
            selected: 0,
            moved: false,
            error: None,
            recent: Vec::new(),
            last: None,
            config_hosts: Vec::new(),
            wsl: None,
            wsl_task: None,
            _sub: sub,
        }
    }

    /// Re-read the settings and the ssh config (and list the WSL distros
    /// in the background), preselect the last choice and focus the host
    /// field.
    pub fn reload(&mut self, settings: &Settings, window: &mut Window, cx: &mut Context<Self>) {
        self.config_hosts = ssh_config_path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map(|t| hosts::ssh_config_hosts(&t))
            .unwrap_or_default();
        self.recent = settings.recent_hosts.clone();
        self.last = settings.last_host.clone();
        self.moved = false;
        self.rebuild();
        if WSL_SUPPORTED {
            // A process spawn (and WSL may have to start): off the UI thread.
            self.wsl_task = Some(cx.spawn(async move |this, cx| {
                let distros = cx
                    .background_executor()
                    .spawn(async { crate::bootstrap::wsl_distros() })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    this.wsl = Some(distros);
                    this.rebuild();
                    cx.notify();
                });
            }));
        }
        self.error = None;
        self.input.update(cx, |s, cx| {
            s.set_value("", window, cx);
            s.focus(window, cx);
        });
        cx.notify();
    }

    /// Rebuild the entries from what was last read. The selection stays on
    /// its entry once the user moved it, else on the last choice.
    fn rebuild(&mut self) {
        let wsl = self.wsl.as_deref().unwrap_or_default();
        let list = hosts::picker_entries(LOCAL_SUPPORTED, &self.recent, wsl, &self.config_hosts);
        let current = self
            .moved
            .then(|| self.entries.get(self.selected).map(|(c, _)| c.clone()))
            .flatten();
        self.selected = hosts::preselect(&list, current.as_ref().or(self.last.as_ref()));
        self.entries = list
            .into_iter()
            .map(|c| {
                let recent = c.recent_key().is_some_and(|k| self.recent.contains(&k));
                let src = match &c {
                    HostChoice::Local => Source::Local,
                    _ if recent => Source::Recent,
                    HostChoice::Wsl(_) => Source::Wsl,
                    HostChoice::Remote(_) => Source::SshConfig,
                };
                (c, src)
            })
            .collect();
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        let typed = self.input.read(cx).value().trim().to_string();
        if !typed.is_empty() {
            match hosts::validate_host(&typed) {
                Ok(h) => cx.emit(HostPickerEvent::Connect(HostChoice::Remote(h))),
                Err(e) => {
                    self.error = Some(e.into());
                    cx.notify();
                }
            }
            return;
        }
        match self.entries.get(self.selected) {
            Some((choice, _)) => cx.emit(HostPickerEvent::Connect(choice.clone())),
            None => {
                self.error = Some("Enter a host to connect to.".into());
                cx.notify();
            }
        }
    }

    fn on_key(&mut self, ev: &KeyDownEvent, cx: &mut Context<Self>) {
        let n = self.entries.len();
        if n == 0 {
            return;
        }
        match ev.keystroke.key.as_str() {
            "down" => self.selected = (self.selected + 1) % n,
            "up" => self.selected = (self.selected + n - 1) % n,
            _ => return,
        }
        self.moved = true;
        cx.stop_propagation();
        cx.notify();
    }

    fn render_entry(
        &self,
        ix: usize,
        choice: &HostChoice,
        source: Source,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let selected = ix == self.selected;
        let (icon, detail) = match (source, choice) {
            (Source::Local, _) => (Icon::new(IconName::HardDrive), "local daemon"),
            (Source::Recent, HostChoice::Wsl(_)) => (Icon::new(Lucide::SquareTerminal), "recent"),
            (Source::Recent, _) => (Icon::new(IconName::Globe), "recent"),
            (Source::Wsl, _) => (Icon::new(Lucide::SquareTerminal), "WSL"),
            (Source::SshConfig, _) => (Icon::new(IconName::Network), "~/.ssh/config"),
        };
        let pick = choice.clone();
        h_flex()
            .id(SharedString::from(format!("host-{ix}")))
            .w_full()
            .px_3()
            .py_2()
            .gap_3()
            .rounded_md()
            .cursor_pointer()
            .border_1()
            .border_color(gpui::transparent_black())
            .hover(|s| s.bg(theme.secondary_hover))
            .when(selected, |el| {
                el.bg(theme.list_active)
                    .border_color(theme.list_active_border)
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                this.selected = ix;
                this.moved = true;
                cx.emit(HostPickerEvent::Connect(pick.clone()));
            }))
            .child(icon.small().text_color(theme.muted_foreground))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .when(selected, |el| el.font_weight(FontWeight::MEDIUM))
                    .child(choice.label().to_string()),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(detail),
            )
    }
}

impl Render for HostPicker {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let rows: Vec<_> = self
            .entries
            .clone()
            .into_iter()
            .enumerate()
            .map(|(ix, (c, src))| self.render_entry(ix, &c, src, cx).into_any_element())
            .collect();
        let theme = cx.theme();
        let empty = rows.is_empty();
        // Listed, and none there: say how to get one.
        let no_wsl = self.wsl.as_ref().is_some_and(Vec::is_empty);
        v_flex()
            .id("host-picker")
            .size_full()
            .items_center()
            .overflow_y_scroll()
            .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| this.on_key(ev, cx)))
            .child(
                v_flex()
                    .w(px(560.))
                    .mt(px(72.))
                    .mb_8()
                    .gap_4()
                    .child(
                        v_flex()
                            .gap_1()
                            .child(
                                div()
                                    .text_2xl()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child("Connect"),
                            )
                            .child(div().text_sm().text_color(theme.muted_foreground).child(
                                "Pick the machine that holds your code. Over ssh, \
                                         vibe-gui installs or upgrades vibed there for you.",
                            )),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().flex_1().child(Input::new(&self.input)))
                            .child(
                                Button::new("connect")
                                    .primary()
                                    .label("Connect")
                                    .on_click(cx.listener(|this, _, _, cx| this.submit(cx))),
                            ),
                    )
                    .when_some(self.error.clone(), |el, e| {
                        el.child(div().text_sm().text_color(theme.danger).child(e))
                    })
                    .child(
                        v_flex()
                            .p_1()
                            .gap_0p5()
                            .rounded_lg()
                            .border_1()
                            .border_color(theme.border)
                            .bg(theme.secondary)
                            .when(empty, |el| {
                                el.child(
                                    div()
                                        .p_3()
                                        .text_sm()
                                        .text_color(theme.muted_foreground)
                                        .child("No hosts in ~/.ssh/config yet: type one above."),
                                )
                            })
                            .children(rows),
                    )
                    .child(div().text_xs().text_color(theme.muted_foreground).child(
                        "↑/↓ to choose, Enter to connect. Key-based ssh login is \
                                 required (no password prompts).",
                    ))
                    .when(no_wsl, |el| {
                        el.child(div().text_xs().text_color(theme.muted_foreground).child(
                            "Linux on this PC: run `wsl --install` in a terminal, \
                                     and its distros show up here.",
                        ))
                    }),
            )
    }
}
