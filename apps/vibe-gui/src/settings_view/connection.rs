//! Settings → Connection: the ssh key this PC logs in with (copy its
//! public key, or create one when there is none) and the recent hosts
//! (remove them, or the connected host's "Password login is on" tip).
//!
//! **Add host** asks for a host ([`AddHostDialog`]), checks key login and
//! adds it to the recent hosts, through the Set up key login dialog
//! ([`KeySetupDialog`]) when the host only takes a password. Nothing
//! connects from here. Each ssh host's row has **Set up key login…**
//! (the same check, then that dialog) and a small status from the last
//! check ("key login ✓", "password only"): hosts are checked when the
//! section opens, once per run of the app ([`HostProbes`]).
//!
//! The key is looked up with [`crate::ssh_keys::default_key`] (never
//! created by looking) each time the section opens.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, ClipboardItem, Context, Entity, FontWeight, Global, SharedString,
    Subscription, Task, Window, div,
};
use gpui_component::{
    ActiveTheme, Disableable, Icon, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    spinner::Spinner,
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;

use super::SettingsView;
use crate::add_host_dialog::{AddHostDialog, AddHostEvent, Verdict, verdict};
use crate::app_settings;
use crate::key_setup_dialog::tilde;
use crate::key_setup_dialog::{KeySetupDialog, KeySetupEvent};
use crate::logic::ssh_keys::key_summary;
use crate::settings::HostChoice;
use crate::ssh_keys::{KeyInfo, KeySetupError, PlannedKey, Probe};

/// How long "Copied" shows on the copy button.
const COPIED_PAUSE: Duration = Duration::from_millis(1500);

/// The key card's state.
#[derive(Debug, Clone, Default)]
enum KeyState {
    #[default]
    Loading,
    Found(KeyInfo),
    /// No key yet: Create key makes one here.
    Missing(String),
    Failed(String),
}

/// A recent host's key login, from its last check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostStatus {
    KeyWorks,
    /// Key login fails; Set up key login can fix it.
    PasswordOnly,
    /// Key login fails and can't be set up from here (why).
    NoKeyLogin(String),
    /// The host could not be reached (why).
    Unreachable(String),
    /// The check failed otherwise (why).
    Unknown(String),
}

/// A probe's result as a row status (`None`: it was stopped).
pub fn host_status(result: &Result<Probe, KeySetupError>) -> Option<HostStatus> {
    Some(match result {
        Ok(Probe::KeyWorks) => HostStatus::KeyWorks,
        Ok(Probe::NeedsKey {
            unsupported: None, ..
        }) => HostStatus::PasswordOnly,
        Ok(Probe::NeedsKey {
            unsupported: Some(why),
            ..
        }) => HostStatus::NoKeyLogin(why.clone()),
        Err(KeySetupError::Cancelled) => return None,
        Err(e @ KeySetupError::Connect { .. }) => HostStatus::Unreachable(e.to_string()),
        Err(e) => HostStatus::Unknown(e.to_string()),
    })
}

/// The recent hosts' last check, kept in memory for the app's run (so
/// reopening Settings doesn't check them all again).
#[derive(Default)]
pub struct HostProbes(HashMap<String, HostStatus>);

impl Global for HostProbes {}

fn cached_status(host: &str, cx: &App) -> Option<HostStatus> {
    cx.try_global::<HostProbes>()
        .and_then(|p| p.0.get(host).cloned())
}

fn set_status(host: &str, status: Option<HostStatus>, cx: &mut App) {
    let probes = &mut cx.default_global::<HostProbes>().0;
    match status {
        Some(s) => probes.insert(host.to_string(), s),
        None => probes.remove(host),
    };
}

/// A host's check in flight.
struct Probing {
    /// Tells this check's result from a stopped earlier one's.
    id: u64,
    cancel: Arc<AtomicBool>,
    _task: Task<()>,
}

impl Drop for Probing {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::SeqCst);
    }
}

/// The ssh hosts of the recent list (not the WSL distros).
fn ssh_hosts(recent: &[String]) -> Vec<String> {
    recent
        .iter()
        .filter(|h| matches!(HostChoice::from_recent(h), HostChoice::Remote(_)))
        .cloned()
        .collect()
}

#[derive(Default)]
pub struct ConnectionPane {
    key: KeyState,
    key_task: Option<Task<()>>,
    /// ssh-keygen is running.
    creating: bool,
    /// The public key was just copied.
    copied: bool,
    copied_task: Option<Task<()>>,
    add_host: Option<(Entity<AddHostDialog>, Subscription)>,
    key_setup: Option<(Entity<KeySetupDialog>, Subscription)>,
    /// The last add / setup's outcome: (it worked, text).
    note: Option<(bool, SharedString)>,
    /// Hosts being checked.
    probing: HashMap<String, Probing>,
    next_probe: u64,
}

impl SettingsView {
    /// Settings → Connection opened: look the key up again, and check
    /// the ssh hosts not checked yet.
    pub(super) fn connection_opened(&mut self, cx: &mut Context<Self>) {
        self.load_key(cx);
        let recent = app_settings::get(cx).recent_hosts.clone();
        for host in ssh_hosts(&recent) {
            if cached_status(&host, cx).is_none() {
                self.probe_host(host, None, cx);
            }
        }
    }

    /// Check key login on `host` (off the UI thread) and cache the
    /// status; with a window (Set up key login…), act on it after.
    fn probe_host(&mut self, host: String, window: Option<&mut Window>, cx: &mut Context<Self>) {
        if self.connection.probing.contains_key(&host) {
            return;
        }
        self.connection.next_probe += 1;
        let id = self.connection.next_probe;
        let cancel = Arc::new(AtomicBool::new(false));
        let (flag, h) = (cancel.clone(), host.clone());
        let job = cx
            .background_executor()
            .spawn(async move { crate::ssh_keys::probe(&h, &flag) });
        let h = host.clone();
        let task = match window {
            Some(window) => cx.spawn_in(window, async move |this, cx| {
                let result = job.await;
                let _ = this.update_in(cx, |this, window, cx| {
                    this.on_host_probe(&h, id, result, Some(window), cx)
                });
            }),
            None => cx.spawn(async move |this, cx| {
                let result = job.await;
                let _ = this.update(cx, |this, cx| this.on_host_probe(&h, id, result, None, cx));
            }),
        };
        self.connection.probing.insert(
            host,
            Probing {
                id,
                cancel,
                _task: task,
            },
        );
        cx.notify();
    }

    fn on_host_probe(
        &mut self,
        host: &str,
        id: u64,
        result: Result<Probe, KeySetupError>,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if self.connection.probing.get(host).is_none_or(|p| p.id != id) {
            return;
        }
        self.connection.probing.remove(host);
        log::info!("key login check for {host}: {result:?}");
        set_status(host, host_status(&result), cx);
        if let Some(window) = window {
            match verdict(host, &result) {
                Verdict::Add => {
                    self.connection.note =
                        Some((true, format!("Key login to {host} works already.").into()))
                }
                Verdict::SetUpKey => self.open_key_setup(host.to_string(), false, window, cx),
                Verdict::Error(e) => self.connection.note = Some((false, e.into())),
                Verdict::Nothing => {}
            }
        }
        cx.notify();
    }

    /// The row's Set up key login…: check, then the dialog.
    fn set_up_host(&mut self, host: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.connection.add_host.is_some() || self.connection.key_setup.is_some() {
            return;
        }
        self.connection.note = None;
        // A lazy check of this host would not open the dialog: redo it.
        self.connection.probing.remove(&host);
        self.probe_host(host, Some(window), cx);
    }

    fn load_key(&mut self, cx: &mut Context<Self>) {
        if self.connection.creating {
            return;
        }
        self.connection.key_task = Some(cx.spawn(async move |this, cx| {
            let found = cx
                .background_executor()
                .spawn(async move {
                    match crate::ssh_keys::default_key() {
                        Ok(PlannedKey::Existing(k)) => KeyState::Found(k),
                        Ok(PlannedKey::New(p)) => KeyState::Missing(tilde(&p)),
                        Err(e) => KeyState::Failed(e.to_string()),
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.connection.key = found;
                cx.notify();
            });
        }));
    }

    /// Create key: ssh-keygen, only when there is no key (an existing one
    /// is never touched, see [`crate::ssh_keys::KeySetup::ensure_key`]).
    fn create_key(&mut self, cx: &mut Context<Self>) {
        if self.connection.creating || !matches!(self.connection.key, KeyState::Missing(_)) {
            return;
        }
        self.connection.creating = true;
        self.connection.key_task = Some(cx.spawn(async move |this, cx| {
            let made = cx
                .background_executor()
                .spawn(async move {
                    let never = AtomicBool::new(false);
                    crate::ssh_keys::ensure_key(&never)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.connection.creating = false;
                this.connection.key = match made {
                    Ok(k) => {
                        log::info!("ssh key: using {}", k.path.display());
                        KeyState::Found(k)
                    }
                    Err(e) => {
                        log::warn!("ssh key: could not create one: {e}");
                        KeyState::Failed(e.to_string())
                    }
                };
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn copy_public_key(&mut self, cx: &mut Context<Self>) {
        let KeyState::Found(k) = &self.connection.key else {
            return;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(k.public.clone()));
        self.connection.copied = true;
        self.connection.copied_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(COPIED_PAUSE).await;
            let _ = this.update(cx, |this, cx| {
                this.connection.copied = false;
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn open_add_host(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.connection.add_host.is_some() || self.connection.key_setup.is_some() {
            return;
        }
        self.connection.note = None;
        let dialog = cx.new(|cx| AddHostDialog::new(None, window, cx));
        let sub = cx.subscribe_in(&dialog, window, |this, _, ev: &AddHostEvent, window, cx| {
            this.connection.add_host = None;
            match ev {
                AddHostEvent::Added(host) => {
                    this.add_recent_host(host, cx);
                    set_status(host, Some(HostStatus::KeyWorks), cx);
                    this.connection.note =
                        Some((true, format!("Added {host}: key login works.").into()));
                }
                AddHostEvent::SetUpKey(host) => {
                    this.open_key_setup(host.clone(), true, window, cx);
                    return;
                }
                AddHostEvent::Cancelled => {}
            }
            window.focus(&this.focus, cx);
            cx.notify();
        });
        self.connection.add_host = Some((dialog, sub));
        cx.notify();
    }

    /// Put `host` in the recent hosts (it shows here and on the Connect
    /// screen), without connecting.
    fn add_recent_host(&mut self, host: &str, cx: &mut Context<Self>) {
        let h = host.to_string();
        app_settings::change(cx, move |s| {
            s.add_host(&h);
        });
        log::info!("added {host} to the recent hosts");
    }

    /// The Set up key login dialog for `host`; `add`: then add it to the
    /// recent hosts (from Add host).
    fn open_key_setup(
        &mut self,
        host: String,
        add: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.connection.key_setup.is_some() {
            return;
        }
        self.connection.note = None;
        let dialog = cx.new(|cx| KeySetupDialog::new(host, window, cx).without_connect());
        let sub = cx.subscribe_in(
            &dialog,
            window,
            move |this, _, ev: &KeySetupEvent, window, cx| {
                this.connection.key_setup = None;
                match ev {
                    KeySetupEvent::Done(host) => {
                        set_status(host, Some(HostStatus::KeyWorks), cx);
                        if add {
                            this.add_recent_host(host, cx);
                        }
                        let text = if add {
                            format!("Added {host}: key login works now.")
                        } else {
                            format!("Key login to {host} works now.")
                        };
                        this.connection.note = Some((true, text.into()));
                        // The key may have been made just now.
                        this.load_key(cx);
                    }
                    KeySetupEvent::Cancelled(host) => {
                        if add {
                            this.connection.note = Some((
                                false,
                                format!("{host} was not added: key login isn't set up.").into(),
                            ));
                        }
                    }
                }
                window.focus(&this.focus, cx);
                cx.notify();
            },
        );
        self.connection.key_setup = Some((dialog, sub));
        cx.notify();
    }

    /// The open Add host or Set up key login dialog, drawn over the whole
    /// settings screen.
    pub(super) fn connection_dialog(&self) -> Option<AnyElement> {
        let c = &self.connection;
        c.key_setup
            .as_ref()
            .map(|(d, _)| d.clone().into_any_element())
            .or_else(|| {
                c.add_host
                    .as_ref()
                    .map(|(d, _)| d.clone().into_any_element())
            })
    }

    fn render_key_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let p = &self.connection;
        let muted = theme.muted_foreground;
        let line = |label: &'static str, value: SharedString, mono: bool| {
            h_flex()
                .gap_2()
                .text_sm()
                .child(div().w_24().flex_shrink_0().text_color(muted).child(label))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .when(mono, |el| el.font_family(crate::workspace::mono()))
                        .child(value),
                )
        };
        let mut body = v_flex().gap_1();
        let mut actions = h_flex().gap_1p5();
        match &p.key {
            KeyState::Loading => {
                body = body.child(
                    h_flex()
                        .gap_2()
                        .text_sm()
                        .text_color(muted)
                        .child(Spinner::new().small())
                        .child("Looking for your ssh key…"),
                );
            }
            KeyState::Found(k) => {
                let (kind, comment) = key_summary(&k.public);
                body = body.child(line("Type", kind.into(), false)).child(line(
                    "File",
                    tilde(&k.path).into(),
                    true,
                ));
                if !k.fingerprint.is_empty() {
                    body = body.child(line("Fingerprint", k.fingerprint.clone().into(), true));
                }
                if !comment.is_empty() {
                    body = body.child(line("Comment", comment.into(), false));
                }
                actions = actions.child(
                    Button::new("copy-public-key")
                        .outline()
                        .xsmall()
                        .icon(if p.copied {
                            Lucide::Check
                        } else {
                            Lucide::Copy
                        })
                        .label(if p.copied {
                            "Copied"
                        } else {
                            "Copy public key"
                        })
                        .tooltip("Copy the public key line, for a server's ~/.ssh/authorized_keys")
                        .on_click(cx.listener(|this, _, _, cx| this.copy_public_key(cx))),
                );
            }
            KeyState::Missing(path) => {
                body = body.child(div().text_sm().child(format!(
                    "No ssh key on this PC yet. Create key makes one at {path}."
                )));
                actions = actions.child(
                    Button::new("create-key")
                        .primary()
                        .xsmall()
                        .icon(Lucide::Plus)
                        .label("Create key")
                        .loading(p.creating)
                        .disabled(p.creating)
                        .tooltip("A new ed25519 key with no passphrase (ssh-keygen)")
                        .on_click(cx.listener(|this, _, _, cx| this.create_key(cx))),
                );
            }
            KeyState::Failed(e) => {
                body = body.child(
                    div()
                        .text_sm()
                        .text_color(theme.danger)
                        .child(format!("Could not look up your ssh key: {e}")),
                );
            }
        }
        let refresh = Button::new("reload-key")
            .ghost()
            .xsmall()
            .icon(Lucide::RefreshCw)
            .tooltip("Look again")
            .disabled(p.creating)
            .on_click(cx.listener(|this, _, _, cx| this.load_key(cx)));
        v_flex()
            .p_3()
            .gap_2()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .gap_2()
                    .child(Icon::new(Lucide::KeyRound).small().text_color(muted))
                    .child(
                        div()
                            .flex_1()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .child("SSH key"),
                    )
                    .child(actions)
                    .child(refresh),
            )
            .child(body)
            .child(div().text_xs().text_color(muted).child(
                "Vibe logs in to servers with this key. Keep the private key file to yourself.",
            ))
            .into_any_element()
    }

    /// The row's "key login ✓" / "password only" / … chip.
    fn render_host_status(&self, ix: usize, host: &str, checking: bool, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let chip = h_flex()
            .id(("host-status", ix))
            .flex_shrink_0()
            .gap_1()
            .text_xs();
        if checking {
            return chip
                .text_color(theme.muted_foreground)
                .child(Spinner::new().xsmall())
                .child("checking…")
                .into_any_element();
        }
        let (text, color, why): (&str, _, Option<String>) = match cached_status(host, cx) {
            None => return div().into_any_element(),
            Some(HostStatus::KeyWorks) => ("key login ✓", theme.success, None),
            Some(HostStatus::PasswordOnly) => (
                "password only",
                theme.warning,
                Some(
                    "Key login fails; the server takes a password. Set up key login to fix it."
                        .into(),
                ),
            ),
            Some(HostStatus::NoKeyLogin(why)) => ("no key login", theme.warning, Some(why)),
            Some(HostStatus::Unreachable(why)) => {
                ("unreachable", theme.muted_foreground, Some(why))
            }
            Some(HostStatus::Unknown(why)) => ("not checked", theme.muted_foreground, Some(why)),
        };
        chip.text_color(color)
            .child(text)
            .when_some(why, |el, why| {
                el.tooltip(move |window, cx| {
                    gpui_component::tooltip::Tooltip::new(why.clone()).build(window, cx)
                })
            })
            .into_any_element()
    }

    pub(super) fn render_connection(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = app_settings::get(cx).clone();
        let this = cx.entity().downgrade();
        let key_card = self.render_key_card(cx);
        let note = self.connection.note.clone();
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
        // The connected ssh host's "Password login is on" tip.
        let (tip_host, tip_item) = {
            let c = self.setup.read(cx);
            (c.ssh_host().map(str::to_string), c.password_item(cx))
        };
        let ssh = ssh_hosts(&s.recent_hosts);
        let dialog_open = self.connection.add_host.is_some() || self.connection.key_setup.is_some();
        let theme = cx.theme();
        for (ix, host) in s.recent_hosts.iter().enumerate() {
            let h = host.clone();
            let tip = tip_item
                .as_ref()
                .filter(|_| tip_host.as_deref() == Some(host.as_str()))
                .map(|item| self.render_password_tip(host, item, this.clone(), cx));
            let is_ssh = ssh.contains(host);
            let checking = self.connection.probing.contains_key(host);
            let status = is_ssh.then(|| self.render_host_status(ix, host, checking, cx));
            let setup = is_ssh.then(|| {
                let h = host.clone();
                Button::new(("setup-host-key", ix))
                    .ghost()
                    .xsmall()
                    .icon(Lucide::KeyRound)
                    .tooltip("Set up key login…")
                    .disabled(checking || dialog_open)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.set_up_host(h.clone(), window, cx)
                    }))
            });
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
                    .child({
                        let choice = crate::settings::HostChoice::from_recent(host);
                        let name = s.host_name(&choice).map(str::to_string);
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_2()
                            .text_sm()
                            .child(
                                div()
                                    .truncate()
                                    .when(name.is_none(), |el| {
                                        el.font_family(crate::workspace::mono())
                                    })
                                    .child(s.host_label(&choice)),
                            )
                            .when(name.is_some(), |el| {
                                el.child(
                                    div()
                                        .truncate()
                                        .text_xs()
                                        .font_family(crate::workspace::mono())
                                        .text_color(theme.muted_foreground)
                                        .child(choice.label()),
                                )
                            })
                    })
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
                    .children(tip)
                    .children(status)
                    .children(setup)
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
            .gap_6()
            .child(key_card)
            .child(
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
                            .child(
                                h_flex()
                                    .gap_1()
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
                                    })
                                    .child(
                                        Button::new("add-host")
                                            .outline()
                                            .xsmall()
                                            .icon(Lucide::Plus)
                                            .label("Add host")
                                            .tooltip("Add an ssh host, and set up key login on it")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.open_add_host(window, cx)
                                            })),
                                    ),
                            ),
                    )
                    .when_some(note, |el, (ok, text)| {
                        el.child(
                            h_flex()
                                .mt_2()
                                .gap_1p5()
                                .text_sm()
                                .text_color(if ok {
                                    theme.success
                                } else {
                                    theme.muted_foreground
                                })
                                .child(
                                    Icon::new(if ok {
                                        Lucide::CircleCheck
                                    } else {
                                        Lucide::Info
                                    })
                                    .small(),
                                )
                                .child(text),
                        )
                    })
                    .child(list),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logic::ssh_keys::AuthMethods;

    #[test]
    fn probe_results_map_to_row_statuses() {
        assert_eq!(
            host_status(&Ok(Probe::KeyWorks)),
            Some(HostStatus::KeyWorks)
        );
        let needs = |unsupported: Option<String>| {
            Ok(Probe::NeedsKey {
                methods: AuthMethods::default(),
                unsupported,
            })
        };
        assert_eq!(host_status(&needs(None)), Some(HostStatus::PasswordOnly));
        assert_eq!(
            host_status(&needs(Some("proxy".into()))),
            Some(HostStatus::NoKeyLogin("proxy".into()))
        );
        assert_eq!(host_status(&Err(KeySetupError::Cancelled)), None);
        assert!(matches!(
            host_status(&Err(KeySetupError::Connect {
                host: "box".into(),
                reason: "refused".into()
            })),
            Some(HostStatus::Unreachable(_))
        ));
        assert!(matches!(
            host_status(&Err(KeySetupError::Key("no home".into()))),
            Some(HostStatus::Unknown(_))
        ));
    }

    #[test]
    fn only_ssh_hosts_are_checked() {
        let recent = [
            "devbox".to_string(),
            "wsl:Ubuntu".to_string(),
            "me@gpu".to_string(),
        ];
        assert_eq!(ssh_hosts(&recent), ["devbox", "me@gpu"]);
    }
}
