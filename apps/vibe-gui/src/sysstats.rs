//! The system-resources pill, the app's side ([`SystemCenter`]): the
//! server's load the daemon pushes ([`ServerMsg::SystemStats`], every few
//! seconds while watched, [`ClientMsg::WatchSystem`]) and the GUI's own
//! footprint, sampled here ([`LocalSampler`]). What it all means is
//! decided in [`crate::logic::sysstats`]; the top-bar pill
//! ([`render_pill`]) and its drop-down ([`render_panel`]) draw it.
//!
//! Nothing is sampled while the pill is hidden (Settings → Usage, "Show
//! system resources in the top bar") or the app is disconnected: the
//! daemon is told to stop, and the local sampler idles.

use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpui::prelude::*;
use gpui::{AnyElement, App, Context, Entity, FontWeight, Hsla, Task, Window, div, px};
use gpui_component::{
    ActiveTheme, Icon, IconName, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    progress::Progress,
    tooltip::Tooltip,
    v_flex,
};
use gpui_kit_assets::IconName as Lucide;
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
use vibe_proto::{ClientMsg, SystemStats};

use crate::app_settings;
use crate::backend::{self, Backend};
use crate::logic::sysstats::{self as logic, LocalStats, ProcRow, Section, SectionKind};
use crate::usage::tone_color;

/// How often the watch is reconciled with the setting and the GUI's own
/// process tree is sampled (the daemon pushes on about the same beat).
const TICK: Duration = Duration::from_secs(2);
/// Server numbers older than this dim the pill (the daemon stopped
/// pushing, e.g. it is busy or the link is stalled).
const STALE_AFTER: Duration = Duration::from_secs(10);

/// Samples this process and its descendants (the ssh transport...) plus
/// the machine's CPU and RAM. Keeps one `System` alive: CPU use is the
/// difference between two refreshes.
pub struct LocalSampler {
    sys: System,
    root: u32,
}

impl Default for LocalSampler {
    fn default() -> Self {
        Self::new()
    }
}

impl LocalSampler {
    pub fn new() -> Self {
        // Don't keep every process's stat file open between refreshes.
        sysinfo::set_open_files_limit(0);
        Self {
            sys: System::new(),
            root: std::process::id(),
        }
    }

    /// Refresh and summarize. `same_host`: a `vibed` the GUI started is
    /// left out (the daemon counts its own tree).
    pub fn sample(&mut self, same_host: bool) -> LocalStats {
        self.sys.refresh_cpu_usage();
        self.sys.refresh_memory();
        self.sys.refresh_processes_specifics(
            ProcessesToUpdate::All,
            ProcessRefreshKind::new().with_cpu().with_memory(),
        );
        let cores = self.sys.cpus().len().max(1) as u32;
        let rows: Vec<ProcRow> = self
            .sys
            .processes()
            .values()
            // Linux lists threads as processes too.
            .filter(|p| p.thread_kind().is_none())
            .map(|p| ProcRow {
                pid: p.pid().as_u32(),
                parent: p.parent().map(Pid::as_u32),
                name: p.name().to_string_lossy().into_owned(),
                // % of one core → basis points of the machine.
                cpu_bp: (p.cpu_usage() * 100.0 / cores as f32).round() as u32,
                rss: p.memory(),
            })
            .collect();
        let app = logic::summarize_tree(self.root, &rows, logic::TOP_N, |r| {
            same_host && is_daemon(&r.name)
        })
        .unwrap_or_default();
        LocalStats {
            app,
            cpu_bp: (self.sys.global_cpu_usage() * 100.0).round() as u32,
            cores,
            mem_total: self.sys.total_memory(),
            mem_used: self.sys.used_memory(),
        }
    }
}

fn is_daemon(name: &str) -> bool {
    name == "vibed" || name.eq_ignore_ascii_case("vibed.exe")
}

pub struct SystemCenter {
    backend: Option<Backend>,
    /// The daemon runs on this machine: one merged section.
    same_host: bool,
    /// The daemon was asked to push (`WatchSystem { on: true }`).
    watching: bool,
    stats: Option<SystemStats>,
    /// When `stats` arrived.
    received: Option<Instant>,
    local: Option<LocalStats>,
    sampler: Arc<Mutex<LocalSampler>>,
    sampling: bool,
    watch_task: Option<Task<()>>,
    sample_task: Option<Task<()>>,
    _timer: Task<()>,
}

impl SystemCenter {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let timer = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(TICK).await;
                let alive = this.update(cx, |this, cx| {
                    this.reconcile(cx);
                    // Staleness moves with the clock.
                    cx.notify();
                });
                if alive.is_err() {
                    return;
                }
            }
        });
        Self {
            backend: None,
            same_host: false,
            watching: false,
            stats: None,
            received: None,
            local: None,
            sampler: Arc::new(Mutex::new(LocalSampler::new())),
            sampling: false,
            watch_task: None,
            sample_task: None,
            _timer: timer,
        }
    }

    /// Connected (or not). `same_host`: the daemon is on this machine
    /// (a local target; ssh and WSL hosts are elsewhere). A new
    /// connection starts unwatched: the watch is sent again.
    pub fn set_backend(
        &mut self,
        backend: Option<Backend>,
        same_host: bool,
        cx: &mut Context<Self>,
    ) {
        self.backend = backend;
        self.same_host = same_host;
        self.watching = false;
        self.watch_task = None;
        self.stats = None;
        self.received = None;
        self.reconcile(cx);
        cx.notify();
    }

    fn enabled(cx: &App) -> bool {
        app_settings::get(cx).system.show_pill
    }

    /// Tell the daemon to push (or stop) per the setting, and sample the
    /// GUI's tree while the pill shows.
    fn reconcile(&mut self, cx: &mut Context<Self>) {
        let enabled = Self::enabled(cx);
        let want = enabled && self.backend.is_some();
        if want != self.watching
            && let Some(backend) = self.backend.clone()
        {
            self.watching = want;
            let reply = backend.request(ClientMsg::WatchSystem { on: want });
            self.watch_task = Some(cx.spawn(async move |this, cx| {
                if let Err(e) = reply.await {
                    log::warn!("system stats: watch: {}", backend::error_text(&e));
                    // Try again on the next tick.
                    let _ = this.update(cx, |this, _| this.watching = !want);
                }
            }));
        }
        if !want {
            // Hidden or disconnected: nothing to show, nothing to sample.
            self.stats = None;
            self.received = None;
            self.local = None;
            return;
        }
        if self.sampling {
            return;
        }
        self.sampling = true;
        let sampler = Arc::clone(&self.sampler);
        let same_host = self.same_host;
        let job = cx.background_executor().spawn(async move {
            let mut s = sampler.lock().unwrap_or_else(|e| e.into_inner());
            s.sample(same_host)
        });
        self.sample_task = Some(cx.spawn(async move |this, cx| {
            let local = job.await;
            let _ = this.update(cx, |this, cx| {
                this.sampling = false;
                if Self::enabled(cx) {
                    this.local = Some(local);
                    cx.notify();
                }
            });
        }));
    }

    /// The daemon pushed a sample.
    pub fn on_stats(&mut self, stats: SystemStats, cx: &mut Context<Self>) {
        if !self.watching {
            return;
        }
        self.stats = Some(stats);
        self.received = Some(Instant::now());
        cx.notify();
    }

    fn stale(&self) -> bool {
        self.received.is_none_or(|t| t.elapsed() > STALE_AFTER)
    }

    /// Whether the top bar shows the pill.
    pub fn show_pill(&self, cx: &App) -> bool {
        Self::enabled(cx) && self.stats.is_some()
    }

    /// Screenshots and tests: show `stats` and `local` as if sampled.
    pub fn preview(
        &mut self,
        stats: Option<SystemStats>,
        local: Option<LocalStats>,
        same_host: bool,
        cx: &mut Context<Self>,
    ) {
        self.watching = true;
        self.received = stats.as_ref().map(|_| Instant::now());
        self.stats = stats;
        self.local = local;
        self.same_host = same_host;
        cx.notify();
    }
}

// ---- drawing ----------------------------------------------------------------

/// "CPU 23% · RAM 61%", coloured by the worse of the two; `None` when the
/// pill is hidden or nothing arrived yet. `on_click` toggles the
/// drop-down.
pub fn render_pill(
    center: &Entity<SystemCenter>,
    open: bool,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
    cx: &App,
) -> Option<AnyElement> {
    let c = center.read(cx);
    if !c.show_pill(cx) {
        return None;
    }
    let h = &c.stats.as_ref()?.host;
    let theme = cx.theme();
    let color = tone_color(logic::host_tone(h), cx);
    let stale = c.stale();
    let tip = if c.same_host {
        "This computer's load; click for Vibe's share"
    } else {
        "Server load; click for Vibe's share here and on the server"
    };
    Some(
        h_flex()
            .id("system-pill")
            .gap_1p5()
            .px_2p5()
            .py_0p5()
            .rounded_full()
            .border_1()
            .border_color(color.opacity(if open { 0.9 } else { 0.55 }))
            .bg(color.opacity(if open { 0.24 } else { 0.12 }))
            .text_color(theme.foreground)
            .font_weight(FontWeight::MEDIUM)
            .cursor_pointer()
            .when(stale, |el| el.opacity(0.6))
            .hover(move |s| s.bg(color.opacity(0.22)))
            .tooltip(move |window, cx| Tooltip::new(tip).build(window, cx))
            .on_click(move |_, window, cx| on_click(window, cx))
            .child(Icon::new(Lucide::Cpu).xsmall().text_color(color))
            .child(logic::pill_label(h))
            .into_any_element(),
    )
}

/// A muted caption over a block.
fn caption(text: &'static str, cx: &App) -> AnyElement {
    div()
        .text_xs()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(cx.theme().muted_foreground)
        .child(text)
        .into_any_element()
}

/// "RAM   9.0 GB / 16 GB   56%" over a bar coloured by its tone.
fn meter(
    id: (&'static str, usize),
    title: &'static str,
    value: String,
    bp: u32,
    cx: &App,
) -> AnyElement {
    let color = tone_color(logic::tone(bp), cx);
    v_flex()
        .gap_1()
        .child(
            h_flex()
                .justify_between()
                .text_sm()
                .child(div().font_weight(FontWeight::MEDIUM).child(title))
                .child(
                    h_flex()
                        .gap_2()
                        .child(div().text_color(cx.theme().muted_foreground).child(value))
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(logic::percent(bp)),
                        ),
                ),
        )
        .child(
            Progress::new(id)
                .w_full()
                .color(color)
                .value(bp.min(10_000) as f32 / 100.0),
        )
        .into_any_element()
}

/// One row: label (with detail under it), CPU, memory.
fn line_row(label: String, detail: Option<String>, cpu_bp: u32, mem: u64, cx: &App) -> AnyElement {
    let theme = cx.theme();
    h_flex()
        .gap_3()
        .text_sm()
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .child(div().truncate().child(label))
                .when_some(detail, |el, d| {
                    el.child(div().text_xs().text_color(theme.muted_foreground).child(d))
                }),
        )
        .child(
            div()
                .w(px(52.))
                .flex_shrink_0()
                .text_right()
                .text_color(theme.muted_foreground)
                .child(logic::percent(cpu_bp)),
        )
        .child(
            div()
                .w(px(64.))
                .flex_shrink_0()
                .text_right()
                .font_weight(FontWeight::MEDIUM)
                .child(logic::fmt_bytes(mem)),
        )
        .into_any_element()
}

fn section_icon(kind: SectionKind) -> Lucide {
    match kind {
        SectionKind::Server => Lucide::Server,
        SectionKind::ThisPc => Lucide::Laptop,
        SectionKind::ThisComputer => Lucide::Monitor,
    }
}

fn render_section(ix: usize, s: &Section, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let h = &s.host;
    let mut facts = vec![logic::cores_label(h.cores)];
    facts.extend(logic::load_label(h.load_avg));
    let mut col = v_flex().gap_3().child(
        h_flex()
            .justify_between()
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Icon::new(section_icon(s.kind))
                            .small()
                            .text_color(theme.muted_foreground),
                    )
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(s.kind.title()),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(facts.join(" \u{b7} ")),
            ),
    );
    col = col
        .child(meter(
            ("system-cpu", ix),
            "CPU",
            String::new(),
            h.cpu_bp,
            cx,
        ))
        .child(meter(
            ("system-ram", ix),
            "RAM",
            logic::used_of(h.mem_used, h.mem_total),
            logic::mem_bp(h),
            cx,
        ));
    if h.swap_total > 0 {
        col = col.child(meter(
            ("system-swap", ix),
            "Swap",
            logic::used_of(h.swap_used, h.swap_total),
            logic::share_bp(h.swap_used, h.swap_total),
            cx,
        ));
    }
    if let Some(d) = &h.disk {
        col = col.child(meter(
            ("system-disk", ix),
            "Disk",
            format!("{} on {}", logic::used_of(d.used, d.total), d.mount),
            logic::share_bp(d.used, d.total),
            cx,
        ));
    }
    let mut vibe = v_flex().gap_1p5().child(
        h_flex()
            .justify_between()
            .child(caption(s.kind.vibe_title(), cx))
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(format!(
                        "{} \u{b7} {}",
                        logic::percent(s.vibe_cpu_bp),
                        logic::fmt_bytes(s.vibe_mem)
                    )),
            ),
    );
    if s.kind != SectionKind::ThisPc {
        for g in &s.groups {
            vibe = vibe.child(line_row(
                g.label.clone(),
                Some(g.detail.clone()),
                g.cpu_bp,
                g.mem,
                cx,
            ));
        }
    }
    for c in &s.containers {
        vibe = vibe.child(line_row(
            c.label.clone(),
            Some(format!("container, {}", c.detail)),
            c.cpu_bp,
            c.mem,
            cx,
        ));
    }
    col = col.child(vibe);
    if !s.top.is_empty() {
        let mut top = v_flex().gap_1().child(caption("Top processes", cx));
        for p in &s.top {
            top = top.child(line_row(
                format!("{} ({})", p.name, p.pid),
                None,
                p.cpu_bp,
                p.rss,
                cx,
            ));
        }
        col = col.child(top);
    }
    col.into_any_element()
}

/// The drop-down under the pill: the server's totals and Vibe's share of
/// them, then the PC's (one section when they're the same machine).
/// `close` closes it.
pub fn render_panel(
    center: &Entity<SystemCenter>,
    close: impl Fn(&mut Window, &mut App) + 'static,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let c = center.read(cx);
    let sections = logic::sections(c.stats.as_ref(), c.local.as_ref(), c.same_host);
    let close = Rc::new(close);
    let header = h_flex()
        .justify_between()
        .child(
            h_flex()
                .gap_2()
                .child(
                    Icon::new(Lucide::Activity)
                        .small()
                        .text_color(theme.primary),
                )
                .child(
                    div()
                        .text_base()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child("System resources"),
                ),
        )
        .child({
            let close = close.clone();
            Button::new("system-panel-close")
                .ghost()
                .xsmall()
                .icon(IconName::Close)
                .on_click(move |_, window, cx| close(window, cx))
        });
    let mut body = v_flex().gap_4();
    for (ix, s) in sections.iter().enumerate() {
        let sep: Hsla = theme.border;
        body = body.child(
            div()
                .when(ix > 0, |el| el.pt_4().border_t_1().border_color(sep))
                .child(render_section(ix, s, cx)),
        );
    }
    if sections.is_empty() {
        body = body.child(
            div()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child("Waiting for the first sample…"),
        );
    }
    v_flex()
        .id("system-panel")
        .w(px(380.))
        .max_h(px(640.))
        .overflow_y_scroll()
        .p_4()
        .gap_4()
        .rounded_lg()
        .border_1()
        .border_color(theme.border)
        .bg(theme.popover)
        .text_color(theme.popover_foreground)
        .shadow_lg()
        .occlude()
        .child(header)
        .child(body)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The real sampler finds this test process, with some memory.
    #[test]
    fn samples_own_process() {
        let mut s = LocalSampler::new();
        let first = s.sample(false);
        assert!(first.app.procs >= 1, "{first:?}");
        assert!(first.app.rss > 0);
        assert!(first.mem_total > 0);
        assert!(first.cores >= 1);
    }
}
