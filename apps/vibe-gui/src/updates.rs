//! App updates, the app's side ([`UpdateCenter`]): asks the daemon whether
//! a newer build is out (on connect, every 30 minutes, on demand, and
//! whenever the daemon pushes news), downloads the installer through the
//! connection, and on Windows runs it silently and quits (the installer
//! relaunches the app). Elsewhere the installer is saved to the Downloads
//! folder. What it all looks like is decided in [`crate::logic::updates`];
//! the top-bar pill, its panel ([`render_panel`]) and Settings → Updates
//! ([`render_status`]) draw it.

use std::path::{Path, PathBuf};
use std::time::Instant;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FontWeight, SharedString, Task, div, px,
};
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    progress::Progress,
    spinner::Spinner,
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;
use vibe_proto::{BuildInfo, ClientMsg, ServerMsg, UpdateInfo};

use crate::app_settings;
use crate::backend::{self, Backend};
use crate::logic::updates::{self as logic, Action, Phase, Request, Status, Tone};
use crate::model_downloads::RateMeter;

/// Tell the app shell what happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateEvent {
    /// The installer is running: save what needs saving and quit.
    Installing,
}

pub struct UpdateCenter {
    backend: Option<Backend>,
    info: Option<UpdateInfo>,
    phase: Phase,
    request: Request,
    /// Why the last check request itself failed (not connected...).
    request_error: Option<String>,
    /// "Later" was clicked for this build (until the next launch).
    dismissed: Option<u64>,
    platform: String,
    build: BuildInfo,
    check_task: Option<Task<()>>,
    download_task: Option<Task<()>>,
    progress_task: Option<Task<()>>,
    _timer: Task<()>,
}

impl EventEmitter<UpdateEvent> for UpdateCenter {}

impl UpdateCenter {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let timer = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(logic::CHECK_EVERY).await;
                let alive = this.update(cx, |this, cx| {
                    if app_settings::get(cx).updates.auto_check {
                        this.check(false, cx);
                    }
                });
                if alive.is_err() {
                    return;
                }
            }
        });
        Self {
            backend: None,
            info: None,
            phase: Phase::Idle,
            request: Request::None,
            request_error: None,
            dismissed: None,
            platform: logic::platform(),
            build: crate::vibe_build_info(),
            check_task: None,
            download_task: None,
            progress_task: None,
            _timer: timer,
        }
    }

    /// Connected (or not): check right away when checking automatically.
    pub fn set_backend(&mut self, backend: Option<Backend>, cx: &mut Context<Self>) {
        let connected = backend.is_some();
        self.backend = backend;
        if !connected {
            self.request = Request::None;
            self.check_task = None;
        } else if app_settings::get(cx).updates.auto_check {
            self.check(false, cx);
        }
        cx.notify();
    }

    pub fn connected(&self) -> bool {
        self.backend.is_some()
    }

    /// The daemon pushed (or answered with) its update state.
    pub fn on_info(&mut self, info: UpdateInfo, cx: &mut Context<Self>) {
        if info.available
            && self.info.as_ref().is_none_or(|old| {
                old.latest.as_ref().map(|l| l.build) != info.latest.as_ref().map(|l| l.build)
            })
            && let Some(l) = &info.latest
        {
            log::info!(
                "update: build {} is available ({} notes)",
                l.build,
                info.notes.len()
            );
        }
        self.info = Some(info);
        self.request_error = None;
        cx.notify();
    }

    /// Ask the daemon; `force` makes it ask GitHub now. The status says
    /// "Checking…" at once.
    pub fn check(&mut self, force: bool, cx: &mut Context<Self>) {
        if crate::cli::is_dev_remote() {
            // A development build: installing an update would replace the
            // real app with master's build.
            self.request_error = Some("This is a development build: no updates.".into());
            cx.notify();
            return;
        }
        let Some(backend) = self.backend.clone() else {
            self.request_error = Some("Not connected to the server.".into());
            cx.notify();
            return;
        };
        self.request = if force {
            Request::Checking
        } else {
            Request::Asking
        };
        self.request_error = None;
        let msg = ClientMsg::CheckUpdate {
            platform: self.platform.clone(),
            current_build: self.build.build,
            current_commit: self.build.commit.clone(),
            force,
        };
        let reply = backend.request(msg);
        self.check_task = Some(cx.spawn(async move |this, cx| {
            let reply = reply.await;
            let _ = this.update(cx, |this, cx| {
                this.request = Request::None;
                match reply {
                    Ok(ServerMsg::UpdateInfo(info)) => this.on_info(*info, cx),
                    Ok(other) => {
                        this.request_error = Some(format!("unexpected reply: {other:?}"));
                    }
                    Err(e) => this.request_error = Some(backend::error_text(&e)),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// "Later": hide the pill for the current build until the next launch.
    pub fn later(&mut self, cx: &mut Context<Self>) {
        self.dismissed = self
            .info
            .as_ref()
            .and_then(|i| i.latest.as_ref())
            .map(|l| l.build);
        cx.notify();
    }

    /// Download the latest build and install it (Windows) or save it.
    pub fn update_now(&mut self, cx: &mut Context<Self>) {
        if self.phase.busy() {
            return;
        }
        let Some(latest) = self.info.as_ref().and_then(|i| i.latest.clone()) else {
            return;
        };
        let build = latest.build;
        let Some(backend) = self.backend.clone() else {
            self.phase = Phase::Failed {
                build,
                error: "not connected to the server".into(),
            };
            cx.notify();
            return;
        };
        let dest = logic::download_path(&std::env::temp_dir(), build);
        log::info!("update: downloading build {build} to {}", dest.display());
        self.phase = Phase::Downloading {
            build,
            done: 0,
            total: latest.size,
            rate: None,
        };
        let (tx, rx) = async_channel::unbounded::<(u64, u64)>();
        self.progress_task = Some(cx.spawn(async move |this, cx| {
            let mut meter = RateMeter::default();
            while let Ok((done, total)) = rx.recv().await {
                meter.push(Instant::now(), done);
                let alive = this.update(cx, |this, cx| {
                    if let Phase::Downloading { build: b, .. } = this.phase
                        && b == build
                    {
                        this.phase = if done >= total {
                            Phase::Verifying { build }
                        } else {
                            Phase::Downloading {
                                build,
                                done,
                                total,
                                rate: meter.rate(),
                            }
                        };
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    return;
                }
            }
        }));
        let download = backend.download_update(build, latest.sha256.clone(), dest.clone(), tx);
        let install = logic::installs_itself(&self.platform);
        let file_name = latest.file_name.clone();
        self.download_task = Some(cx.spawn(async move |this, cx| {
            let result = download.await;
            let _ = this.update(cx, |this, cx| {
                this.progress_task = None;
                this.phase = match result {
                    Err(error) => {
                        log::warn!("update: download of build {build} failed: {error}");
                        Phase::Failed { build, error }
                    }
                    Ok(_) if install => match launch_installer(&dest) {
                        Ok(()) => {
                            log::info!("update: installer for build {build} started; quitting");
                            cx.emit(UpdateEvent::Installing);
                            Phase::Installing { build }
                        }
                        Err(e) => Phase::Failed {
                            build,
                            error: format!("could not start the installer: {e}"),
                        },
                    },
                    Ok(_) => match save_for_manual_install(&dest, &file_name) {
                        Ok(path) => Phase::Saved { build, path },
                        Err(e) => Phase::Failed {
                            build,
                            error: format!("could not save the installer: {e}"),
                        },
                    },
                };
                cx.notify();
            });
        }));
        cx.notify();
    }

    pub fn info(&self) -> Option<&UpdateInfo> {
        self.info.as_ref()
    }

    pub fn phase(&self) -> &Phase {
        &self.phase
    }

    pub fn build(&self) -> &BuildInfo {
        &self.build
    }

    pub fn show_pill(&self) -> bool {
        logic::show_pill(self.info.as_ref(), self.dismissed, &self.phase)
    }

    pub fn pill_label(&self) -> String {
        logic::pill_label(&self.phase)
    }

    /// The status line for the panel and Settings.
    pub fn status(&self) -> Status {
        if self.backend.is_none() && !self.phase.busy() {
            return Status {
                text: "Not connected: updates come through the server.".into(),
                tone: Tone::Muted,
                progress: None,
                action: None,
            };
        }
        if let (Some(e), Request::None, Phase::Idle) =
            (&self.request_error, self.request, &self.phase)
        {
            return Status {
                text: format!("Couldn't check for updates: {e}"),
                tone: Tone::Error,
                progress: None,
                action: None,
            };
        }
        logic::status(
            self.info.as_ref(),
            &self.phase,
            self.request,
            self.build.build,
            &self.platform,
        )
    }

    /// A check is running (here or on the server).
    pub fn checking(&self) -> bool {
        self.request != Request::None
            || self
                .info
                .as_ref()
                .is_some_and(|i| !matches!(i.progress, vibe_proto::UpdateProgress::Idle))
    }

    /// Screenshots: show `info` and `phase` as if they had happened.
    pub fn preview(&mut self, info: Option<UpdateInfo>, phase: Phase, cx: &mut Context<Self>) {
        self.info = info;
        self.phase = phase;
        cx.notify();
    }
}

/// Run the installer silently and detached; it closes this app, installs
/// and relaunches it (`packaging/windows/vibe-ide.iss`).
#[cfg(windows)]
fn launch_installer(path: &Path) -> std::io::Result<()> {
    use std::os::windows::process::CommandExt as _;
    use std::process::Stdio;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    let log = std::env::temp_dir().join("VibeIDE-Update.log");
    std::process::Command::new(path)
        .args(logic::installer_args(&log))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
        .spawn()
        .map(|_| ())
}

#[cfg(not(windows))]
fn launch_installer(_path: &Path) -> std::io::Result<()> {
    Err(std::io::Error::other("self-install is Windows-only"))
}

/// Move the downloaded installer to the Downloads folder (home if there is
/// none) under its own name.
fn save_for_manual_install(downloaded: &Path, file_name: &str) -> std::io::Result<PathBuf> {
    let dir = dirs::download_dir()
        .or_else(dirs::home_dir)
        .ok_or_else(|| std::io::Error::other("no Downloads folder"))?;
    std::fs::create_dir_all(&dir)?;
    let dest = dir.join(file_name);
    if std::fs::rename(downloaded, &dest).is_err() {
        std::fs::copy(downloaded, &dest)?;
        let _ = std::fs::remove_file(downloaded);
    }
    Ok(dest)
}

// ---- drawing ----------------------------------------------------------------

/// The color of everything about updates (pill, ready icon, progress).
pub fn accent(cx: &App) -> gpui::Hsla {
    cx.theme().info
}

/// What changed, as a bulleted list (`max` lines, then "…and N more").
pub fn render_notes(notes: &[String], max: usize, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let mut list = v_flex().gap_1();
    for n in notes.iter().take(max) {
        list = list.child(
            h_flex()
                .gap_2()
                .items_start()
                .text_sm()
                .child(div().text_color(accent(cx)).child("\u{2022}"))
                .child(div().flex_1().min_w_0().child(n.clone())),
        );
    }
    if notes.len() > max {
        list = list.child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(format!("…and {} more", notes.len() - max)),
        );
    }
    list.into_any_element()
}

/// The status line with its progress bar and buttons: `Update now` when an
/// update is ready, then a check button (`check_label`; with `prominent` a
/// primary one while there is nothing to install), then `extra`.
pub fn render_status(
    center: &Entity<UpdateCenter>,
    id: &'static str,
    check_label: &'static str,
    prominent: bool,
    extra: Option<AnyElement>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let accent = accent(cx);
    let c = center.read(cx);
    let st = c.status();
    let checking = c.checking();
    let busy = checking || c.phase().busy();
    let connected = c.connected();
    let color = match st.tone {
        Tone::Ready => accent,
        Tone::Ok => theme.success,
        Tone::Error => theme.danger,
        Tone::Busy | Tone::Muted => theme.muted_foreground,
    };
    let icon: AnyElement = match st.tone {
        Tone::Busy => Spinner::new().xsmall().color(color).into_any_element(),
        Tone::Ready => Icon::new(Lucide::CircleArrowUp)
            .xsmall()
            .text_color(color)
            .into_any_element(),
        Tone::Ok => Icon::new(IconName::CircleCheck)
            .xsmall()
            .text_color(color)
            .into_any_element(),
        Tone::Error => Icon::new(IconName::TriangleAlert)
            .xsmall()
            .text_color(color)
            .into_any_element(),
        Tone::Muted => Icon::new(IconName::Info)
            .xsmall()
            .text_color(color)
            .into_any_element(),
    };
    let update_button = st.action.map(|Action::UpdateNow(_)| {
        let center = center.clone();
        Button::new((id, 0usize))
            .primary()
            .small()
            .icon(Lucide::Download)
            .label("Update now")
            .on_click(move |_, _, cx| center.update(cx, |c, cx| c.update_now(cx)))
    });
    let primary_check = prominent && update_button.is_none() && !c.phase().busy();
    let check_button = {
        let center = center.clone();
        Button::new((id, 1usize))
            .when(primary_check, |b| b.primary())
            .when(!primary_check, |b| b.outline())
            .small()
            .icon(Lucide::RefreshCw)
            .label(if checking { "Checking…" } else { check_label })
            .disabled(busy || !connected)
            .on_click(move |_, _, cx| center.update(cx, |c, cx| c.check(true, cx)))
    };
    v_flex()
        .gap_2()
        .w_full()
        .child(
            h_flex()
                .gap_2()
                .items_start()
                .child(div().pt(px(3.)).flex_shrink_0().child(icon))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_sm()
                        .text_color(if st.tone == Tone::Muted {
                            theme.muted_foreground
                        } else {
                            theme.foreground
                        })
                        .child(st.text.clone()),
                ),
        )
        .when_some(st.progress, |el, p| {
            el.child(
                Progress::new(SharedString::from(format!("{id}-progress")))
                    .w_full()
                    .color(accent)
                    .value(p),
            )
        })
        .child(
            h_flex()
                .gap_2()
                .children(update_button)
                .child(check_button)
                .children(extra),
        )
        .into_any_element()
}

/// The panel under the top-bar pill: the build, what changed, the status
/// and `Update now` / `Later`. `close` closes the panel.
pub fn render_panel(
    center: &Entity<UpdateCenter>,
    close: impl Fn(&mut gpui::Window, &mut App) + 'static,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let c = center.read(cx);
    let latest = c
        .info()
        .filter(|i| i.available)
        .and_then(|i| i.latest.clone());
    let notes = c.info().map(|i| i.notes.clone()).unwrap_or_default();
    let busy = c.phase().busy();
    let title = match &latest {
        Some(_) => "Update available",
        None => "Updates",
    };
    let close = std::rc::Rc::new(close);
    let header = h_flex()
        .justify_between()
        .child(
            h_flex()
                .gap_2()
                .child(
                    Icon::new(Lucide::CircleArrowUp)
                        .small()
                        .text_color(accent(cx)),
                )
                .child(
                    div()
                        .text_base()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(title),
                ),
        )
        .child({
            let close = close.clone();
            Button::new("update-panel-close")
                .ghost()
                .xsmall()
                .icon(IconName::Close)
                .on_click(move |_, window, cx| close(window, cx))
        });
    let summary = latest.as_ref().map(|l| {
        v_flex()
            .gap_0p5()
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .child(format!(
                        "{} \u{2014} {}",
                        logic::build_label(l),
                        logic::changes_label(notes.len())
                    )),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(format!("You have {}.", c.build().display())),
            )
    });
    let note_list = (latest.is_some() && !notes.is_empty()).then(|| {
        div()
            .px_3()
            .py_2()
            .rounded_md()
            .bg(theme.secondary)
            .border_1()
            .border_color(theme.border)
            .child(render_notes(&notes, 8, cx))
    });
    let later = (latest.is_some() && !busy).then(|| {
        let center = center.clone();
        let close = close.clone();
        Button::new("update-later")
            .ghost()
            .small()
            .label("Later")
            .on_click(move |_, window, cx| {
                center.update(cx, |c, cx| c.later(cx));
                close(window, cx);
            })
            .into_any_element()
    });
    v_flex()
        .id("update-panel")
        .w(px(400.))
        .p_4()
        .gap_3()
        .rounded_lg()
        .border_1()
        .border_color(theme.border)
        .bg(theme.popover)
        .text_color(theme.popover_foreground)
        .shadow_lg()
        .occlude()
        .child(header)
        .children(summary)
        .children(note_list)
        .child(render_status(
            center,
            "update-panel-status",
            "Check again",
            latest.is_none(),
            later,
            cx,
        ))
        .into_any_element()
}
