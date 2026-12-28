//! The Connect screen (host picker), shown when `vibe-gui` starts without
//! `--remote`/`--state-dir` and from "Switch host" in the top bar.
//!
//! Lists "This computer", recently used hosts, the installed WSL distros
//! (Windows; listed in the background, `wsl.exe -l -q`) and the `Host`
//! aliases of `~/.ssh/config` (`%USERPROFILE%\.ssh\config` on Windows),
//! plus a field for any host ssh accepts. The last choice is preselected;
//! ↑/↓ move the selection; Enter connects to the typed host, or to the
//! selection when the field is empty.
//!
//! A host connected to before shows the name its machine gives itself
//! ([`Settings::host_label`]), its address beside it; the × on a row takes
//! it off the list (ssh config and WSL entries stay hidden until used again
//! or "Show again").
//!
//! Before connecting to an ssh host it checks that key login works
//! ([`crate::ssh_keys::probe`], "Checking…"); a host that only takes a
//! password gets the Set up key login dialog ([`KeySetupDialog`]) instead,
//! and connects once key login works.
//! Emits [`HostPickerEvent::Connect`].

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gpui::prelude::*;
use gpui::{
    Context, Entity, EventEmitter, FontWeight, KeyDownEvent, Render, SharedString, Subscription,
    Task, Window, div, px,
};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    input::{Input, InputEvent, InputState},
    spinner::Spinner,
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;

use crate::key_setup_dialog::{KeySetupDialog, KeySetupEvent};
use crate::logic::{hosts, key_setup};
use crate::settings::{HostChoice, Settings};
use crate::ssh_keys::{KeySetupError, Probe};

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

/// A key login check in flight ([`HostPicker::start_probe`]).
struct Checking {
    host: String,
    /// Set to stop the probe's ssh.
    cancel: Arc<AtomicBool>,
    _task: Task<()>,
}

impl Drop for Checking {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::SeqCst);
    }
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
    /// Removed from the list ([`Settings::hidden_hosts`]).
    hidden: Vec<String>,
    last: Option<HostChoice>,
    config_hosts: Vec<String>,
    /// Installed WSL distros; `None` until listed (or off Windows).
    wsl: Option<Vec<String>>,
    wsl_task: Option<Task<()>>,
    /// Checking that key login works before connecting.
    checking: Option<Checking>,
    /// The Set up key login dialog, when open.
    key_setup: Option<(Entity<KeySetupDialog>, Subscription)>,
    _sub: Subscription,
}

impl EventEmitter<HostPickerEvent> for HostPicker {}

impl HostPicker {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("user@host, or a Host alias from ~/.ssh/config")
        });
        let sub = cx.subscribe_in(
            &input,
            window,
            |this, _, ev: &InputEvent, window, cx| match ev {
                InputEvent::PressEnter { .. } => this.submit(window, cx),
                InputEvent::Change if this.error.take().is_some() => cx.notify(),
                _ => {}
            },
        );
        Self {
            input,
            entries: Vec::new(),
            selected: 0,
            moved: false,
            error: None,
            recent: Vec::new(),
            hidden: Vec::new(),
            last: None,
            config_hosts: Vec::new(),
            wsl: None,
            wsl_task: None,
            checking: None,
            key_setup: None,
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
        self.hidden = settings.hidden_hosts.clone();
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
        self.checking = None;
        self.key_setup = None;
        self.input.update(cx, |s, cx| {
            s.set_value("", window, cx);
            s.focus(window, cx);
        });
        cx.notify();
    }

    /// The recent hosts changed elsewhere (Settings → Connection → Add
    /// host) or here (×): rebuild the list, keeping what is typed and the
    /// selection.
    pub fn sync_recent(&mut self, settings: &Settings, cx: &mut Context<Self>) {
        if self.recent == settings.recent_hosts
            && self.hidden == settings.hidden_hosts
            && self.last == settings.last_host
        {
            cx.notify();
            return;
        }
        self.recent = settings.recent_hosts.clone();
        self.hidden = settings.hidden_hosts.clone();
        self.last = settings.last_host.clone();
        self.rebuild();
        cx.notify();
    }

    /// Rebuild the entries from what was last read. The selection stays on
    /// its entry once the user moved it, else on the last choice.
    fn rebuild(&mut self) {
        let wsl = self.wsl.as_deref().unwrap_or_default();
        let list = hosts::picker_entries(
            LOCAL_SUPPORTED,
            &self.recent,
            wsl,
            &self.config_hosts,
            &self.hidden,
        );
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

    /// × on a row: off the list (forgotten; hidden when the ssh config or
    /// WSL would list it again).
    fn remove(&mut self, choice: &HostChoice, cx: &mut Context<Self>) {
        let Some(key) = choice.recent_key() else {
            return;
        };
        let listed = match choice {
            HostChoice::Remote(h) => self.config_hosts.contains(h),
            HostChoice::Wsl(d) => self.wsl.as_ref().is_some_and(|w| w.contains(d)),
            HostChoice::Local => false,
        };
        crate::app_settings::change(cx, |s| s.remove_from_picker(&key, listed));
        let settings = crate::app_settings::get(cx).clone();
        self.sync_recent(&settings, cx);
    }

    /// "Show again": the removed ssh config hosts and WSL distros.
    fn unhide_all(&mut self, cx: &mut Context<Self>) {
        crate::app_settings::change(cx, |s| s.hidden_hosts.clear());
        let settings = crate::app_settings::get(cx).clone();
        self.sync_recent(&settings, cx);
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.checking.is_some() || self.key_setup.is_some() {
            return;
        }
        let typed = self.input.read(cx).value().trim().to_string();
        if !typed.is_empty() {
            match hosts::validate_host(&typed) {
                Ok(h) => self.pick(HostChoice::Remote(h), window, cx),
                Err(e) => {
                    self.error = Some(e.into());
                    cx.notify();
                }
            }
            return;
        }
        match self.entries.get(self.selected) {
            Some((choice, _)) => self.pick(choice.clone(), window, cx),
            None => {
                self.error = Some("Enter a host to connect to.".into());
                cx.notify();
            }
        }
    }

    /// Connect to `choice`: ssh hosts after a key login check, the
    /// others right away.
    fn pick(&mut self, choice: HostChoice, window: &mut Window, cx: &mut Context<Self>) {
        if self.checking.is_some() || self.key_setup.is_some() {
            return;
        }
        match choice {
            HostChoice::Remote(host) => self.start_probe(host, window, cx),
            other => cx.emit(HostPickerEvent::Connect(other)),
        }
    }

    /// Check (off the UI thread) that key login works on `host`.
    fn start_probe(&mut self, host: String, window: &mut Window, cx: &mut Context<Self>) {
        self.error = None;
        let cancel = Arc::new(AtomicBool::new(false));
        let (flag, h) = (cancel.clone(), host.clone());
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { crate::ssh_keys::probe(&h, &flag) })
                .await;
            let _ = this.update_in(cx, |this, window, cx| this.on_probe(result, window, cx));
        });
        self.checking = Some(Checking {
            host,
            cancel,
            _task: task,
        });
        cx.notify();
    }

    /// Stop the key login check (Escape, Cancel).
    fn cancel_probe(&mut self, cx: &mut Context<Self>) {
        if self.checking.take().is_some() {
            cx.notify();
        }
    }

    fn on_probe(
        &mut self,
        result: Result<Probe, KeySetupError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(checking) = self.checking.take() else {
            return;
        };
        let host = checking.host.clone();
        match result {
            Ok(Probe::KeyWorks) => {
                log::info!("key login to {host} works");
                cx.emit(HostPickerEvent::Connect(HostChoice::Remote(host)));
            }
            Ok(Probe::NeedsKey {
                methods,
                unsupported,
            }) => {
                log::info!("key login to {host} fails; the server offers {methods:?}");
                match unsupported {
                    None => self.open_key_setup(host, window, cx),
                    Some(why) => self.error = Some(format!("{host} needs key login: {why}").into()),
                }
            }
            Err(KeySetupError::Cancelled) => {}
            // Unreachable and the like: the normal connect shows why.
            Err(e) => {
                log::info!("key login check for {host} failed ({e}); connecting anyway");
                cx.emit(HostPickerEvent::Connect(HostChoice::Remote(host)));
            }
        }
        cx.notify();
    }

    /// Open the Set up key login dialog for `host` (also from the
    /// Connect failed screen). Once key login works it connects.
    pub fn open_key_setup(&mut self, host: String, window: &mut Window, cx: &mut Context<Self>) {
        self.checking = None;
        self.error = None;
        let dialog = cx.new(|cx| KeySetupDialog::new(host, window, cx));
        let sub = cx.subscribe_in(
            &dialog,
            window,
            |this, _, ev: &KeySetupEvent, window, cx| {
                this.key_setup = None;
                match ev {
                    KeySetupEvent::Done(host) => {
                        cx.emit(HostPickerEvent::Connect(HostChoice::Remote(host.clone())));
                    }
                    KeySetupEvent::Cancelled(host) => {
                        this.error = Some(key_setup::cancelled_note(host).into());
                        this.input.update(cx, |s, cx| s.focus(window, cx));
                    }
                }
                cx.notify();
            },
        );
        self.key_setup = Some((dialog, sub));
        cx.notify();
    }

    fn on_key(&mut self, ev: &KeyDownEvent, cx: &mut Context<Self>) {
        let n = self.entries.len();
        if self.key_setup.is_some() || (n == 0 && self.checking.is_none()) {
            return;
        }
        if self.checking.is_some() {
            // The list is frozen while key login is checked.
            if ev.keystroke.key == "escape" {
                self.cancel_probe(cx);
                cx.stop_propagation();
            }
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
        let settings = crate::app_settings::get(cx);
        let name = settings.host_name(choice).map(str::to_string);
        let label = settings.host_label(choice);
        let theme = cx.theme();
        let selected = ix == self.selected;
        let (icon, source_text) = match (source, choice) {
            (Source::Local, _) => (Icon::new(IconName::HardDrive), "local daemon"),
            (Source::Recent, HostChoice::Wsl(_)) => (Icon::new(Lucide::SquareTerminal), "recent"),
            (Source::Recent, _) => (Icon::new(IconName::Globe), "recent"),
            (Source::Wsl, _) => (Icon::new(Lucide::SquareTerminal), "WSL"),
            (Source::SshConfig, _) => (Icon::new(IconName::Network), "~/.ssh/config"),
        };
        // Known by its machine name: the address goes beside it.
        let detail = match (&name, choice) {
            (Some(_), HostChoice::Local) => "this computer".to_string(),
            (Some(_), _) => format!("{} · {source_text}", choice.label()),
            (None, _) => source_text.to_string(),
        };
        let removable = !matches!(choice, HostChoice::Local);
        let group = SharedString::from(format!("host-row-{ix}"));
        let pick = choice.clone();
        let gone = choice.clone();
        h_flex()
            .id(SharedString::from(format!("host-{ix}")))
            .group(group.clone())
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
            .on_click(cx.listener(move |this, _, window, cx| {
                if this.checking.is_some() {
                    return;
                }
                this.selected = ix;
                this.moved = true;
                this.pick(pick.clone(), window, cx);
            }))
            .child(icon.small().text_color(theme.muted_foreground))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .when(selected, |el| el.font_weight(FontWeight::MEDIUM))
                    .child(label),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .max_w(px(260.))
                    .truncate()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(detail),
            )
            // This computer can't be removed: an empty slot keeps the
            // details lined up.
            .when(!removable, |el| {
                el.child(
                    div()
                        .flex_shrink_0()
                        .p_0p5()
                        .invisible()
                        .child(Icon::new(IconName::Close).xsmall()),
                )
            })
            .when(removable, |el| {
                el.child(
                    div()
                        .id(SharedString::from(format!("host-remove-{ix}")))
                        .flex_shrink_0()
                        .rounded_sm()
                        .p_0p5()
                        .text_color(theme.muted_foreground)
                        .hover(|st| st.bg(theme.secondary_active).text_color(theme.foreground))
                        .when(!selected, |el| {
                            el.invisible().group_hover(group, |st| st.visible())
                        })
                        .tooltip(|window, cx| {
                            gpui_component::tooltip::Tooltip::new("Remove from this list")
                                .build(window, cx)
                        })
                        .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            if this.checking.is_none() {
                                this.remove(&gone, cx);
                            }
                        }))
                        .child(Icon::new(IconName::Close).xsmall()),
                )
            })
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
        // Only the ones that would still be listed.
        let hidden = self
            .hidden
            .iter()
            .filter(|k| match HostChoice::from_recent(k) {
                HostChoice::Remote(h) => self.config_hosts.contains(&h),
                HostChoice::Wsl(d) => self.wsl.as_ref().is_some_and(|w| w.contains(&d)),
                HostChoice::Local => false,
            })
            .count();
        let checking = self.checking.as_ref().map(|c| c.host.clone());
        let dialog = self.key_setup.as_ref().map(|(d, _)| d.clone());
        let picker = v_flex()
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
                                    .loading(checking.is_some())
                                    .disabled(checking.is_some())
                                    .on_click(
                                        cx.listener(|this, _, window, cx| this.submit(window, cx)),
                                    ),
                            ),
                    )
                    .when_some(checking, |el, host| {
                        el.child(
                            h_flex()
                                .gap_2()
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .child(Spinner::new().small())
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .child(format!("Checking key login to {host}…")),
                                )
                                .child(
                                    Button::new("cancel-check")
                                        .ghost()
                                        .xsmall()
                                        .label("Cancel")
                                        .on_click(
                                            cx.listener(|this, _, _, cx| this.cancel_probe(cx)),
                                        ),
                                ),
                        )
                    })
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
                        "↑/↓ to choose, Enter to connect. Vibe logs in with an ssh key; \
                         a host that asks for a password can be set up for key login \
                         from here (you type the password once).",
                    ))
                    .when(hidden > 0, |el| {
                        el.child(
                            h_flex()
                                .gap_2()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(if hidden == 1 {
                                    "1 host removed from this list.".to_string()
                                } else {
                                    format!("{hidden} hosts removed from this list.")
                                })
                                .child(
                                    Button::new("unhide-hosts")
                                        .ghost()
                                        .xsmall()
                                        .label("Show again")
                                        .on_click(
                                            cx.listener(|this, _, _, cx| this.unhide_all(cx)),
                                        ),
                                ),
                        )
                    })
                    .when(no_wsl, |el| {
                        el.child(div().text_xs().text_color(theme.muted_foreground).child(
                            "Linux on this PC: run `wsl --install` in a terminal, \
                                     and its distros show up here.",
                        ))
                    }),
            );
        div().relative().size_full().child(picker).children(dialog)
    }
}
