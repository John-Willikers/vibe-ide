//! The **Set up a Dev Drive** wizard (Windows hosts only): a growable
//! VHDX on a drive the PC already has, formatted as a ReFS Dev Drive, so
//! session worktrees on it are block-cloned instead of copied.
//!
//! One dialog: pick where the VHDX goes, its maximum size, the drive
//! letter and the label (all suggested by the first `DevDrivePreflight`),
//! see the preflight's checks, then Create: one UAC prompt, the script's
//! log as it runs, and the next steps once the drive is there (use
//! `X:\vibed` for new projects, move a project onto it). The state is
//! [`crate::logic::dev_drive`].
//!
//! Opened by the app shell on [`crate::commands::SetUpDevDrive`]: dispatch
//! that action from anywhere (Settings → Server setup, the NTFS warning,
//! the palette). It emits [`DevDriveEvent`]s; render the entity as the
//! last child of a `relative()` container that fills the view (it draws
//! its own scrim).

use gpui::prelude::*;
use gpui::{
    AnyElement, Context, Entity, EventEmitter, FontWeight, Render, SharedString, Subscription,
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
use vibe_proto::{
    ClientMsg, DEV_DRIVE_DEFAULT_LABEL, DevDriveAction, DevDriveHealth, DevDriveSpec, ServerMsg,
};

use crate::backend::{Backend, error_text};
use crate::logic::dev_drive::{
    self as logic, DevDriveWizard, RootChange, Stage, form_spec, gb, projects_folder, size_hint,
    vhdx_on,
};
use crate::logic::dev_drive_status::{DriveStatus, Health, log_time, summary};
use crate::modal;

/// Task log lines shown per drive (the newest).
const SHOWN_TASK_LOG: usize = 4;

/// Log lines shown in the dialog (the newest).
const SHOWN_LOG: usize = 14;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DevDriveEvent {
    /// Closed (Cancel, Escape, Done).
    Closed,
    /// "Move a project here…": the owner opens Move to… with this folder
    /// (an existing one: `X:\vibed` once made, else `X:\`) to move into.
    MoveProjectHere(String),
}

pub struct DevDriveDialog {
    backend: Option<Backend>,
    wizard: DevDriveWizard,
    path: Entity<InputState>,
    size: Entity<InputState>,
    label: Entity<InputState>,
    letter: Option<char>,
    /// The first preflight filled the form.
    filled: bool,
    task: Option<Task<()>>,
    root_task: Option<Task<()>>,
    /// The Dev Drives Vibe made and how they are doing.
    status: DriveStatus,
    /// Showing the drives' status (else the wizard's form).
    status_view: bool,
    status_task: Option<Task<()>>,
    action_task: Option<Task<()>>,
    _subs: Vec<Subscription>,
}

impl EventEmitter<DevDriveEvent> for DevDriveDialog {}

impl DevDriveDialog {
    /// The wizard, asking the daemon for a suggestion and the drives'
    /// status right away. With `focus` (a notice about that drive) it
    /// opens on the status, that drive first.
    pub fn new(
        backend: Option<Backend>,
        focus: Option<char>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let path = cx.new(|cx| InputState::new(window, cx).placeholder("E:\\VibeDevDrive.vhdx"));
        let size = cx.new(|cx| InputState::new(window, cx).placeholder("100"));
        let label = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(DEV_DRIVE_DEFAULT_LABEL)
                .default_value(DEV_DRIVE_DEFAULT_LABEL)
        });
        // Focus inside the dialog, so Escape reaches it.
        path.update(cx, |s, cx| s.focus(window, cx));
        let mut subs = Vec::new();
        for input in [&path, &size, &label] {
            subs.push(cx.subscribe_in(
                input,
                window,
                |this, _, ev: &InputEvent, window, cx| match ev {
                    InputEvent::PressEnter { .. } => this.check(false, window, cx),
                    InputEvent::Change => cx.notify(),
                    _ => {}
                },
            ));
        }
        let mut this = Self {
            backend,
            wizard: DevDriveWizard::opening(),
            path,
            size,
            label,
            letter: None,
            filled: false,
            task: None,
            root_task: None,
            status: DriveStatus::loading(focus),
            status_view: focus.is_some(),
            status_task: None,
            action_task: None,
            _subs: subs,
        };
        this.send_preflight(None, window, cx);
        this.send_status(cx);
        this
    }

    /// Show the drives' status, `letter` first (a notice was clicked
    /// while the dialog was open), and check them again.
    pub fn show_status(&mut self, letter: char, cx: &mut Context<Self>) {
        self.status.focus = Some(letter.to_ascii_uppercase());
        if self.wizard.stage == Stage::Form {
            self.status_view = true;
        }
        if self.status.running.is_none() {
            self.send_status(cx);
        }
        cx.notify();
    }

    fn send_status(&mut self, cx: &mut Context<Self>) {
        let Some(b) = &self.backend else {
            self.status.on_report(Err("Not connected to vibed.".into()));
            return;
        };
        self.status.start_load();
        let fut = b.request(ClientMsg::DevDriveStatus);
        self.status_task = Some(cx.spawn(async move |this, cx| {
            let result = match fut.await {
                Ok(ServerMsg::DevDriveStatus(r)) => Ok(*r),
                Ok(other) => Err(format!("unexpected reply: {other:?}")),
                Err(e) => Err(error_text(&e)),
            };
            let _ = this.update(cx, |this, cx| {
                this.status.on_report(result);
                cx.notify();
            });
        }));
    }

    fn send_action(&mut self, vhdx: String, action: DevDriveAction, cx: &mut Context<Self>) {
        let Some(b) = &self.backend else {
            self.status.error = Some("Not connected to vibed.".into());
            cx.notify();
            return;
        };
        if !self.status.start_action(&vhdx, action) {
            return;
        }
        let fut = b.request(ClientMsg::DevDriveAction {
            vhdx_path: vhdx,
            action,
        });
        self.action_task = Some(cx.spawn(async move |this, cx| {
            let result = match fut.await {
                Ok(ServerMsg::DevDriveActionDone(d)) => Ok(*d),
                Ok(other) => Err(format!("unexpected reply: {other:?}")),
                Err(e) => Err(error_text(&e)),
            };
            let _ = this.update(cx, |this, cx| {
                this.status.on_action_done(result);
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// The connection went away or came back.
    pub fn set_backend(&mut self, backend: Option<Backend>, cx: &mut Context<Self>) {
        self.backend = backend;
        cx.notify();
    }

    /// A pushed `DevDriveProgress` line.
    pub fn on_progress(&mut self, line: &str, cx: &mut Context<Self>) {
        // One Dev Drive script runs at a time: the wizard's or an action's.
        if self.wizard.on_progress(line) | self.status.on_progress(line) {
            cx.notify();
        }
    }

    fn form(&self, cx: &Context<Self>) -> Result<DevDriveSpec, String> {
        form_spec(
            &self.path.read(cx).value(),
            &self.size.read(cx).value(),
            self.letter,
            &self.label.read(cx).value(),
        )
    }

    fn send_preflight(
        &mut self,
        spec: Option<DevDriveSpec>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(b) = &self.backend else {
            self.wizard
                .on_preflight(Err("Not connected to vibed.".into()));
            return;
        };
        let fut = b.request(ClientMsg::DevDrivePreflight { spec });
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = match fut.await {
                Ok(ServerMsg::DevDrivePreflight(p)) => Ok(*p),
                Ok(other) => Err(format!("unexpected reply: {other:?}")),
                Err(e) => Err(error_text(&e)),
            };
            let _ = this.update_in(cx, |this, window, cx| this.on_preflight(result, window, cx));
        }));
    }

    fn on_preflight(
        &mut self,
        result: Result<vibe_proto::DevDrivePreflight, String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let go = self.wizard.on_preflight(result);
        if !self.filled
            && let Some(spec) = self.wizard.checked().cloned()
        {
            self.filled = true;
            self.fill(&spec, window, cx);
        }
        if go && let Some(spec) = self.wizard.checked().cloned() {
            self.send_create(spec, cx);
        }
        cx.notify();
    }

    /// Put `spec` in the form (the first suggestion).
    fn fill(&mut self, spec: &DevDriveSpec, window: &mut Window, cx: &mut Context<Self>) {
        self.letter = Some(spec.letter);
        let (path, size, label) = (
            spec.vhdx_path.clone(),
            spec.size_gb.to_string(),
            spec.label.clone(),
        );
        self.path.update(cx, |i, cx| i.set_value(path, window, cx));
        self.size.update(cx, |i, cx| i.set_value(size, window, cx));
        self.label
            .update(cx, |i, cx| i.set_value(label, window, cx));
    }

    /// Check (and with `create`, then make) the form's spec.
    fn check(&mut self, create: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.wizard.checking || self.wizard.stage != Stage::Form {
            return;
        }
        let spec = match self.form(cx) {
            Ok(s) => s,
            Err(e) => {
                self.wizard.error = Some(e);
                cx.notify();
                return;
            }
        };
        if create && self.wizard.ready_for(&spec) {
            self.send_create(spec, cx);
        } else {
            self.wizard.start_check(create);
            self.send_preflight(Some(spec), window, cx);
        }
        cx.notify();
    }

    fn send_create(&mut self, spec: DevDriveSpec, cx: &mut Context<Self>) {
        let Some(b) = &self.backend else {
            self.wizard.error = Some("Not connected to vibed.".into());
            return;
        };
        self.wizard.start_create();
        let fut = b.request(ClientMsg::CreateDevDrive { spec });
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = match fut.await {
                Ok(ServerMsg::DevDriveCreated(made)) => Ok(*made),
                Ok(other) => Err(format!("unexpected reply: {other:?}")),
                Err(e) => Err(error_text(&e)),
            };
            let _ = this.update(cx, |this, cx| {
                this.wizard.on_created(result);
                cx.notify();
            });
        }));
    }

    fn use_for_new_projects(&mut self, cx: &mut Context<Self>) {
        let (Some(root), Some(b)) = (self.wizard.made_root(), &self.backend) else {
            return;
        };
        let path = projects_folder(root);
        self.wizard.root_change = Some(RootChange::Sending);
        let fut = b.request(ClientMsg::SetProjectsRoot { path });
        self.root_task = Some(cx.spawn(async move |this, cx| {
            let change = match fut.await {
                Ok(ServerMsg::ProjectsRootSet { path, kept }) => RootChange::Set {
                    path,
                    kept: kept.len(),
                },
                Ok(other) => RootChange::Failed(format!("unexpected reply: {other:?}")),
                Err(e) => RootChange::Failed(error_text(&e)),
            };
            let _ = this.update(cx, |this, cx| {
                this.wizard.root_change = Some(change);
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn close(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.wizard.closable() && self.status.closable() {
            cx.emit(DevDriveEvent::Closed);
        }
    }

    // ---- the drives' status ----------------------------------------------------

    /// One drive: its state, what's wrong, its task and log, the actions.
    fn render_drive(&self, ix: usize, d: &DevDriveHealth, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let (health, line) = summary(d);
        let (icon, color) = match health {
            Health::Good => (IconName::CircleCheck, theme.success),
            Health::Warn => (IconName::TriangleAlert, theme.warning),
            Health::Bad => (IconName::CircleX, theme.danger),
        };
        let now = chrono::Utc::now().timestamp();
        let mut body = v_flex()
            .flex_1()
            .min_w_0()
            .gap_1()
            .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(line));
        let mut where_ = d.spec.vhdx_path.clone();
        if d.discovered {
            where_.push_str(" · found from its startup task");
        }
        body = body.child(Self::hint(where_, cx));
        for p in &d.problems {
            body = body.child(
                div()
                    .text_xs()
                    .text_color(if p.fix.is_some() {
                        theme.foreground
                    } else {
                        theme.muted_foreground
                    })
                    .child(p.text.clone()),
            );
        }
        if let Some(t) = &d.task {
            let ran = match (&t.last_run, t.last_result) {
                (Some(at), Some(0)) => {
                    format!(", last ran {} (ok)", log_time(at, now, &chrono::Local))
                }
                (Some(at), _) => format!(", last ran {}", log_time(at, now, &chrono::Local)),
                _ => String::new(),
            };
            body = body.child(Self::hint(format!("Startup task {}{ran}", t.path), cx));
        }
        if !d.log.is_empty() {
            let start = d.log.len().saturating_sub(SHOWN_TASK_LOG);
            let mut lines = v_flex()
                .p_1p5()
                .gap_0p5()
                .rounded_md()
                .bg(theme.secondary)
                .text_xs()
                .font_family(crate::fonts::mono());
            for l in &d.log[start..] {
                let when = log_time(&l.at, now, &chrono::Local);
                let text = if when.is_empty() {
                    l.text.clone()
                } else {
                    format!("{when}  {}  {}", l.kind, l.text)
                };
                lines = lines.child(
                    div()
                        .min_w_0()
                        .when(l.kind == "failed", |el| el.text_color(theme.danger))
                        .child(text),
                );
            }
            body = body.child(lines);
        }
        let fixes = d.fixes();
        let busy = self.status.running.is_some();
        let mut buttons = h_flex().flex_wrap().gap_1p5().pt_1();
        for (n, action) in [
            DevDriveAction::Reattach,
            DevDriveAction::ScanFix,
            DevDriveAction::UpdateTask,
        ]
        .into_iter()
        .enumerate()
        {
            let label = match action {
                DevDriveAction::UpdateTask if d.task.is_some() && !d.task_outdated() => {
                    "Recreate startup task"
                }
                a => a.label(),
            };
            let vhdx = d.spec.vhdx_path.clone();
            let button = Button::new(("dev-drive-action", ix * 3 + n))
                .small()
                .label(label)
                .loading(self.status.is_running(&vhdx, action))
                .disabled(
                    busy || self.backend.is_none()
                        || (action == DevDriveAction::ScanFix && !d.mounted),
                )
                .on_click(
                    cx.listener(move |this, _, _, cx| this.send_action(vhdx.clone(), action, cx)),
                );
            buttons = buttons.child(if fixes.contains(&action) {
                button.primary()
            } else {
                button.outline()
            });
        }
        body = body.child(buttons);
        h_flex()
            .items_start()
            .gap_2()
            .p_3()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .child(
                div()
                    .flex_shrink_0()
                    .pt(px(2.))
                    .child(Icon::new(icon).small().text_color(color)),
            )
            .child(body)
            .into_any_element()
    }

    /// Every drive, the running action's log, its outcome.
    fn render_drives(&self, cx: &mut Context<Self>) -> gpui::Div {
        let mut list = v_flex().gap_2();
        let drives: Vec<DevDriveHealth> = self.status.drives().into_iter().cloned().collect();
        if self.status.loading && self.status.report.is_none() {
            list = list.child(
                h_flex()
                    .gap_2()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(Spinner::new().small())
                    .child("Checking the Dev Drives…"),
            );
        } else if drives.is_empty() && self.status.error.is_none() {
            list = list.child(Self::hint(
                "Vibe hasn't made a Dev Drive on this PC yet.",
                cx,
            ));
        }
        for (ix, d) in drives.iter().enumerate() {
            list = list.child(self.render_drive(ix, d, cx));
        }
        if !self.status.log.is_empty() {
            let theme = cx.theme();
            let start = self.status.log.len().saturating_sub(SHOWN_LOG);
            let mut lines = v_flex()
                .p_2()
                .gap_0p5()
                .rounded_md()
                .bg(theme.secondary)
                .text_xs()
                .font_family(crate::fonts::mono());
            for l in &self.status.log[start..] {
                lines = lines.child(div().min_w_0().child(l.clone()));
            }
            list = list.child(lines);
        }
        if let Some((_, action)) = &self.status.running {
            list = list.child(Self::hint(
                format!(
                    "{}: accept the administrator prompt Windows shows.",
                    action.label()
                ),
                cx,
            ));
        }
        if let Some(done) = self.status.done.clone() {
            list = list.child(Self::hint(done, cx));
        }
        if let Some(e) = self.status.error.clone() {
            list = list.child(modal::error_line(e.into(), cx));
        }
        list
    }

    fn render_status(&self, cx: &mut Context<Self>) -> gpui::Div {
        let description: SharedString = "The Dev Drives Vibe made on this PC. A drive that \
            isn't attached hides its projects and sessions until it is; each action asks once \
            for administrator rights."
            .into();
        let busy = self.status.running.is_some();
        modal::card(640., "Dev Drives", Some(description), cx)
            .child(self.render_drives(cx))
            .child(
                modal::footer()
                    .child(
                        Button::new("dev-drive-new")
                            .ghost()
                            .label("Set up a new Dev Drive…")
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.status_view = false;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("dev-drive-recheck")
                            .outline()
                            .label("Check again")
                            .loading(self.status.loading)
                            .disabled(busy || self.status.loading)
                            .on_click(cx.listener(|this, _, _, cx| this.send_status(cx))),
                    )
                    .child(
                        Button::new("dev-drive-status-close")
                            .primary()
                            .label("Close")
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, w, cx| this.close(w, cx))),
                    ),
            )
    }

    /// The wizard form's line about the drives Vibe already made, with a
    /// way to their status.
    fn render_drives_line(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.status.has_drives() {
            return None;
        }
        let theme = cx.theme().clone();
        let mut row = h_flex().flex_wrap().items_center().gap_2().text_xs();
        let mut any_bad = false;
        for d in self.status.drives() {
            let (health, line) = summary(d);
            any_bad |= health != Health::Good;
            let color = match health {
                Health::Good => theme.muted_foreground,
                Health::Warn => theme.warning,
                Health::Bad => theme.danger,
            };
            row = row.child(div().text_color(color).child(line));
        }
        Some(
            h_flex()
                .gap_2()
                .items_center()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .child("Your Dev Drives"),
                )
                .child(div().flex_1().min_w_0().child(row))
                .child(
                    Button::new("dev-drive-open-status")
                        .small()
                        .label(if any_bad { "Fix…" } else { "Status…" })
                        .map(|b| if any_bad { b.primary() } else { b.outline() })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.status_view = true;
                            cx.notify();
                        })),
                )
                .into_any_element(),
        )
    }

    // ---- rendering ------------------------------------------------------------

    fn hint(text: impl Into<SharedString>, cx: &Context<Self>) -> AnyElement {
        div()
            .text_xs()
            .text_color(cx.theme().muted_foreground)
            .child(text.into())
            .into_any_element()
    }

    fn render_volumes(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let vols = self
            .wizard
            .preflight
            .as_ref()
            .map(|p| p.volumes.clone())
            .unwrap_or_default();
        let current = logic::drive_root(&self.path.read(cx).value());
        let mut row = h_flex().flex_wrap().gap_1p5();
        for (ix, v) in vols.into_iter().enumerate() {
            let active = current.as_deref() == Some(v.root.as_str());
            let name = if v.label.is_empty() {
                v.root.clone()
            } else {
                format!("{} {}", v.root, v.label)
            };
            let text = format!("{name} · {} · {} free", v.filesystem, gb(v.free_bytes));
            let root = v.root.clone();
            row = row.child(
                div()
                    .id(("dev-drive-volume", ix))
                    .px_2()
                    .py_0p5()
                    .rounded_md()
                    .border_1()
                    .text_xs()
                    .cursor_pointer()
                    .border_color(if active { theme.primary } else { theme.border })
                    .when(active, |el| el.bg(theme.primary.opacity(0.12)))
                    .hover(|st| st.bg(theme.secondary))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let p = vhdx_on(&root);
                        this.path.update(cx, |i, cx| i.set_value(p, window, cx));
                        cx.notify();
                    }))
                    .child(text),
            );
        }
        row.into_any_element()
    }

    fn render_letters(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let letters = self
            .wizard
            .preflight
            .as_ref()
            .map(|p| p.free_letters.clone())
            .unwrap_or_default();
        let mut row = h_flex().flex_wrap().gap_1();
        for l in letters {
            let active = self.letter == Some(l);
            row = row.child(
                div()
                    .id(SharedString::from(format!("dev-drive-letter-{l}")))
                    .w(px(30.))
                    .h(px(24.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_md()
                    .border_1()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .cursor_pointer()
                    .border_color(if active { theme.primary } else { theme.border })
                    .when(active, |el| el.bg(theme.primary.opacity(0.15)))
                    .hover(|st| st.bg(theme.secondary))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.letter = Some(l);
                        cx.notify();
                    }))
                    .child(format!("{l}:")),
            );
        }
        row.into_any_element()
    }

    fn render_checks(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let theme = cx.theme().clone();
        let p = self.wizard.preflight.as_ref()?;
        let mut list = v_flex().gap_1();
        for c in &p.checks {
            let icon = if c.ok {
                Icon::new(IconName::CircleCheck)
                    .small()
                    .text_color(theme.success)
            } else {
                Icon::new(IconName::CircleX)
                    .small()
                    .text_color(theme.danger)
            };
            list = list.child(
                h_flex()
                    .items_start()
                    .gap_1p5()
                    .text_xs()
                    .child(div().flex_shrink_0().pt(px(1.)).child(icon))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(div().font_weight(FontWeight::MEDIUM).child(c.title.clone()))
                            .child(
                                div()
                                    .text_color(if c.ok {
                                        theme.muted_foreground
                                    } else {
                                        theme.danger
                                    })
                                    .child(c.detail.clone()),
                            ),
                    ),
            );
        }
        Some(list.into_any_element())
    }

    fn render_log(&self, cx: &Context<Self>) -> Option<AnyElement> {
        if self.wizard.log.is_empty() {
            return None;
        }
        let theme = cx.theme();
        let start = self.wizard.log.len().saturating_sub(SHOWN_LOG);
        let mut lines = v_flex()
            .p_2()
            .gap_0p5()
            .rounded_md()
            .bg(theme.secondary)
            .text_xs()
            .font_family(crate::fonts::mono());
        for l in &self.wizard.log[start..] {
            lines = lines.child(div().min_w_0().child(l.clone()));
        }
        Some(lines.into_any_element())
    }

    fn render_form(&self, cx: &mut Context<Self>) -> gpui::Div {
        let busy = self.wizard.checking;
        let creating_soon = busy && self.wizard.create_after_check;
        let size_text = self
            .wizard
            .preflight
            .as_ref()
            .map_or_else(String::new, size_hint);
        let description: SharedString = "A Dev Drive is a ReFS volume Windows can clone files \
            on, so new session worktrees are made in moments instead of copied. Vibe makes it \
            as a growable VHDX file on a drive you already have: nothing is repartitioned."
            .into();
        let loading_first = busy && !self.filled;
        modal::card(600., "Set up a Dev Drive", Some(description), cx)
            .children(self.render_drives_line(cx))
            .when(loading_first, |el| {
                el.child(
                    h_flex()
                        .gap_2()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(Spinner::new().small())
                        .child("Checking this PC (Windows build, drives, your projects' size)…"),
                )
            })
            .child(modal::field(
                "Where the VHDX file goes",
                v_flex()
                    .gap_1p5()
                    .child(Input::new(&self.path))
                    .child(self.render_volumes(cx)),
                cx,
            ))
            .child(
                h_flex()
                    .gap_4()
                    .items_start()
                    .child(
                        div().flex_1().child(modal::field(
                            "Maximum size (GB)",
                            v_flex()
                                .gap_1()
                                .child(Input::new(&self.size))
                                .child(Self::hint(size_text, cx)),
                            cx,
                        )),
                    )
                    .child(div().w(px(180.)).child(modal::field(
                        "Label",
                        Input::new(&self.label),
                        cx,
                    ))),
            )
            .child(modal::field("Drive letter", self.render_letters(cx), cx))
            .children(self.render_checks(cx))
            .child(Self::hint(
                "Windows asks once for administrator rights (UAC). The drive is re-attached by a \
                 startup task after each reboot. Microsoft Defender scans Dev Drives in its \
                 lighter performance mode.",
                cx,
            ))
            .children(self.render_log(cx))
            .when_some(self.wizard.error.clone(), |el, e| {
                el.child(modal::error_line(e.into(), cx))
            })
            .child(
                modal::footer()
                    .child(
                        Button::new("dev-drive-cancel")
                            .ghost()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, w, cx| this.close(w, cx))),
                    )
                    .child(
                        Button::new("dev-drive-check")
                            .outline()
                            .label("Check again")
                            .loading(busy && !creating_soon && self.filled)
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, w, cx| this.check(false, w, cx))),
                    )
                    .child(
                        Button::new("dev-drive-create")
                            .primary()
                            .label("Create Dev Drive")
                            .loading(creating_soon)
                            .disabled(busy || self.backend.is_none())
                            .on_click(cx.listener(|this, _, w, cx| this.check(true, w, cx))),
                    ),
            )
    }

    fn render_creating(&self, cx: &mut Context<Self>) -> gpui::Div {
        let description: SharedString =
            "Accept the administrator prompt Windows shows. Making the drive takes a minute or \
             two; it can't be stopped half way."
                .into();
        modal::card(600., "Making the Dev Drive…", Some(description), cx)
            .child(
                h_flex()
                    .gap_2()
                    .text_sm()
                    .child(Spinner::new().small())
                    .child(
                        self.wizard
                            .log
                            .last()
                            .cloned()
                            .unwrap_or_else(|| "Waiting for the administrator prompt…".into()),
                    ),
            )
            .children(self.render_log(cx))
    }

    fn render_done(&self, cx: &mut Context<Self>) -> gpui::Div {
        let theme = cx.theme().clone();
        let Stage::Done(made) = &self.wizard.stage else {
            return div();
        };
        let root = made.root.clone();
        let folder = projects_folder(&root);
        let mut text = format!(
            "{root} is a ReFS Dev Drive labelled \"{}\", up to {} GB, stored in {}.",
            made.spec.label, made.spec.size_gb, made.spec.vhdx_path
        );
        if !made.reattach_task.is_empty() {
            text.push_str(&format!(
                " The startup task {} attaches it again after a reboot.",
                made.reattach_task
            ));
        }
        let root_line = match &self.wizard.root_change {
            None => None,
            Some(RootChange::Sending) => Some((false, format!("Setting {folder}…"))),
            Some(RootChange::Set { path, kept }) => Some((
                false,
                format!(
                    "New projects go in {path} from the next start of Vibe's server.{}",
                    match kept {
                        0 => String::new(),
                        1 => " Your project stays where it is and stays listed.".into(),
                        n => format!(" Your {n} projects stay where they are and stay listed."),
                    }
                ),
            )),
            Some(RootChange::Failed(e)) => Some((true, e.clone())),
        };
        let root_busy = matches!(self.wizard.root_change, Some(RootChange::Sending));
        let root_done = matches!(self.wizard.root_change, Some(RootChange::Set { .. }));
        modal::card(600., format!("{root} is ready"), None, cx)
            .child(
                h_flex()
                    .items_start()
                    .gap_2()
                    .text_sm()
                    .child(
                        div().flex_shrink_0().pt(px(2.)).child(
                            Icon::new(IconName::CircleCheck)
                                .small()
                                .text_color(theme.success),
                        ),
                    )
                    .child(div().flex_1().min_w_0().child(text)),
            )
            .child(
                v_flex()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .child("Next"),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new("dev-drive-use-root")
                                    .outline()
                                    .label(format!("Use {folder} for new projects"))
                                    .loading(root_busy)
                                    .disabled(root_busy || root_done || self.backend.is_none())
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.use_for_new_projects(cx)),
                                    ),
                            )
                            .child(
                                Button::new("dev-drive-move-project")
                                    .outline()
                                    .label("Move a project here…")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Some(to) = this.wizard.move_target() {
                                            cx.emit(DevDriveEvent::MoveProjectHere(to))
                                        }
                                    })),
                            ),
                    )
                    .when_some(root_line, |el, (bad, line)| {
                        if bad {
                            el.child(modal::error_line(line.into(), cx))
                        } else {
                            el.child(Self::hint(line, cx))
                        }
                    }),
            )
            .child(
                modal::footer().child(
                    Button::new("dev-drive-done")
                        .primary()
                        .label("Done")
                        .on_click(cx.listener(|this, _, w, cx| this.close(w, cx))),
                ),
            )
    }
}

impl Render for DevDriveDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let card = match self.wizard.stage {
            Stage::Form if self.status_view => self.render_status(cx),
            Stage::Form => self.render_form(cx),
            Stage::Creating => self.render_creating(cx),
            Stage::Done(_) => self.render_done(cx),
        };
        modal::modal("dev-drive-scrim", card, Self::close, cx)
    }
}
