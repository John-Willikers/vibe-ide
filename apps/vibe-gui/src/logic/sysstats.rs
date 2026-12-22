//! The system-resources pill: what the daemon's [`SystemStats`] and the
//! GUI's own sample ([`LocalStats`]) mean on screen. Thresholds and tones,
//! byte and percent labels, the GUI's process-tree summary
//! ([`summarize_tree`]) and the drop-down's sections ([`sections`]),
//! which fold server and PC into one when both are the same machine.
//!
//! CPU figures are basis points of the whole machine (10000 = every core
//! busy), like the wire's.

use std::collections::{HashMap, HashSet};

use vibe_proto::{ContainerStat, HostStats, ProcGroup, ProcStat, SystemStats};

use super::usage::Tone;

/// CPU or RAM at or past this many basis points is "warm" (yellow).
pub const WARN_BP: u32 = 7000;
/// At or past this it is "hot" (red).
pub const HOT_BP: u32 = 9000;
/// Processes listed under "Top processes".
pub const TOP_N: usize = 5;
/// The GUI's line among the Vibe groups when server and PC are one.
pub const APP_LABEL: &str = "Vibe IDE app";

/// The tone of a load in basis points: [`Tone::Ok`], `Warn` or `Hot`.
pub fn tone(bp: u32) -> Tone {
    match bp {
        bp if bp >= HOT_BP => Tone::Hot,
        bp if bp >= WARN_BP => Tone::Warn,
        _ => Tone::Ok,
    }
}

/// `used` of `total` in basis points (0 when `total` is 0).
pub fn share_bp(used: u64, total: u64) -> u32 {
    if total == 0 {
        return 0;
    }
    let bp = (used as u128 * 10_000 / total as u128).min(u32::MAX as u128);
    bp as u32
}

/// The host's RAM in use, in basis points.
pub fn mem_bp(h: &HostStats) -> u32 {
    share_bp(h.mem_used, h.mem_total)
}

/// The pill's tone: the worse of CPU and RAM.
pub fn host_tone(h: &HostStats) -> Tone {
    let worst = h.cpu_bp.max(mem_bp(h));
    tone(worst)
}

/// "23%"; under 10% with one decimal ("0.4%", "2.5%"); "0%" for nothing.
pub fn percent(bp: u32) -> String {
    if bp == 0 {
        "0%".into()
    } else if bp < 995 {
        format!("{:.1}%", bp as f64 / 100.0)
    } else {
        format!("{}%", (bp + 50) / 100)
    }
}

/// The pill: "CPU 23% · RAM 61%" (whole percents).
pub fn pill_label(h: &HostStats) -> String {
    format!(
        "CPU {}% \u{b7} RAM {}%",
        (h.cpu_bp + 50) / 100,
        (mem_bp(h) + 50) / 100
    )
}

/// Bytes for people, binary units: "512 B", "4.5 KB", "46 MB",
/// "319 MB", "1.2 GB", "15 GB", "1.5 TB". One decimal under 10, none
/// from there.
pub fn fmt_bytes(b: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if b < 1024 {
        return format!("{b} B");
    }
    let mut v = b as f64;
    let mut unit = 0;
    while v >= 1024.0 && unit < UNITS.len() - 1 {
        v /= 1024.0;
        unit += 1;
    }
    // 9.96 rounds to "10.0": show it as "10".
    if v < 9.95 {
        format!("{v:.1} {}", UNITS[unit])
    } else {
        format!("{:.0} {}", v, UNITS[unit])
    }
}

/// "9.0 GB / 16 GB".
pub fn used_of(used: u64, total: u64) -> String {
    format!("{} / {}", fmt_bytes(used), fmt_bytes(total))
}

/// "load 1.52 0.98 0.40", or `None` without load averages (Windows).
pub fn load_label(load: Option<[u32; 3]>) -> Option<String> {
    load.map(|[a, b, c]| {
        let f = |v: u32| format!("{}.{:02}", v / 100, v % 100);
        format!("load {} {} {}", f(a), f(b), f(c))
    })
}

/// "8 cores" / "1 core".
pub fn cores_label(cores: u32) -> String {
    if cores == 1 {
        "1 core".into()
    } else {
        format!("{cores} cores")
    }
}

/// One process of a sampled process list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcRow {
    pub pid: u32,
    pub parent: Option<u32>,
    pub name: String,
    pub cpu_bp: u32,
    pub rss: u64,
}

/// A process tree, summed: what the GUI uses on its machine.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TreeSummary {
    pub cpu_bp: u32,
    pub rss: u64,
    pub procs: u32,
    /// The tree's largest processes by RSS, at most `top_n`.
    pub top: Vec<ProcStat>,
}

/// `root` and all its descendants in `rows`, summed, with its `top_n`
/// largest processes. Descendants for which `prune` says yes are left
/// out with their whole subtree (e.g. a local daemon the GUI started:
/// the daemon counts it already). `None` when `root` isn't listed. Pid
/// reuse loops can't hang it: each pid is visited once.
pub fn summarize_tree(
    root: u32,
    rows: &[ProcRow],
    top_n: usize,
    prune: impl Fn(&ProcRow) -> bool,
) -> Option<TreeSummary> {
    let by_pid: HashMap<u32, &ProcRow> = rows.iter().map(|r| (r.pid, r)).collect();
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for r in rows {
        if let Some(p) = r.parent.filter(|&p| p != r.pid) {
            children.entry(p).or_default().push(r.pid);
        }
    }
    let first = by_pid.get(&root)?;
    let mut seen = HashSet::from([root]);
    let mut stack = vec![root];
    let mut members: Vec<&ProcRow> = vec![first];
    while let Some(pid) = stack.pop() {
        for &c in children.get(&pid).map_or(&[][..], Vec::as_slice) {
            let row = by_pid[&c];
            if seen.insert(c) && !prune(row) {
                members.push(row);
                stack.push(c);
            }
        }
    }
    let mut s = TreeSummary {
        cpu_bp: members.iter().map(|r| r.cpu_bp).sum(),
        rss: members.iter().map(|r| r.rss).sum(),
        procs: members.len() as u32,
        top: Vec::new(),
    };
    members.sort_by(|a, b| b.rss.cmp(&a.rss).then(a.pid.cmp(&b.pid)));
    s.top = members
        .into_iter()
        .take(top_n)
        .map(|r| ProcStat {
            pid: r.pid,
            name: r.name.clone(),
            cpu_bp: r.cpu_bp,
            rss: r.rss,
        })
        .collect();
    Some(s)
}

/// The GUI's sample of its own machine.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalStats {
    /// The GUI process and its children (the ssh transport...).
    pub app: TreeSummary,
    /// The machine's CPU and RAM.
    pub cpu_bp: u32,
    pub cores: u32,
    pub mem_total: u64,
    pub mem_used: u64,
}

/// One line of a section: a group of processes or a container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub label: String,
    pub cpu_bp: u32,
    /// RSS, or a container's memory.
    pub mem: u64,
    /// "3 processes", or a container's "4% of RAM".
    pub detail: String,
}

/// What a [`Section`] covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SectionKind {
    /// The daemon's machine (an ssh host or WSL).
    Server,
    /// The GUI's machine, when the daemon is elsewhere.
    ThisPc,
    /// Daemon and GUI on one machine: everything at once.
    ThisComputer,
}

impl SectionKind {
    pub fn title(self) -> &'static str {
        match self {
            SectionKind::Server => "Server",
            SectionKind::ThisPc => "This PC",
            SectionKind::ThisComputer => "This computer",
        }
    }

    /// The heading over Vibe's share.
    pub fn vibe_title(self) -> &'static str {
        match self {
            SectionKind::Server => "Vibe on the server",
            SectionKind::ThisPc => "Vibe IDE app",
            SectionKind::ThisComputer => "Vibe on this computer",
        }
    }
}

/// One section of the drop-down.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    pub kind: SectionKind,
    /// The machine's totals: the daemon's (with swap, disk, load), or for
    /// [`SectionKind::ThisPc`] the GUI's CPU and RAM only.
    pub host: HostStats,
    /// Vibe's processes, summed (containers excluded: they're a share of
    /// the RAM, see [`Section::containers`]).
    pub vibe_cpu_bp: u32,
    pub vibe_mem: u64,
    /// Per group: the daemon, each session, the app, other.
    pub groups: Vec<Line>,
    /// Run containers, under their session's name.
    pub containers: Vec<Line>,
    pub top: Vec<ProcStat>,
}

fn procs_label(n: u32) -> String {
    if n == 1 {
        "1 process".into()
    } else {
        format!("{n} processes")
    }
}

fn group_line(g: &ProcGroup) -> Line {
    Line {
        label: g.label.clone(),
        cpu_bp: g.cpu_bp,
        mem: g.rss,
        detail: procs_label(g.procs),
    }
}

fn container_line(c: &ContainerStat, host_mem: u64) -> Line {
    let total = if host_mem > 0 { host_mem } else { c.mem_limit };
    Line {
        label: format!("\u{25b6} Run \u{b7} {}", c.label),
        cpu_bp: c.cpu_bp,
        mem: c.mem,
        detail: format!("{} of RAM", percent(share_bp(c.mem, total))),
    }
}

fn app_line(app: &TreeSummary) -> Line {
    Line {
        label: APP_LABEL.into(),
        cpu_bp: app.cpu_bp,
        mem: app.rss,
        detail: procs_label(app.procs),
    }
}

fn local_host(l: &LocalStats) -> HostStats {
    HostStats {
        cpu_bp: l.cpu_bp,
        cores: l.cores,
        mem_total: l.mem_total,
        mem_used: l.mem_used,
        ..HostStats::default()
    }
}

/// The drop-down's sections. With the daemon on this machine
/// (`same_host`) one [`SectionKind::ThisComputer`] section: the daemon's
/// totals once, and the app as one more Vibe group (the daemon doesn't
/// count the GUI, the GUI doesn't count the daemon). Otherwise
/// [`SectionKind::Server`] then [`SectionKind::ThisPc`], each when sampled.
pub fn sections(
    server: Option<&SystemStats>,
    local: Option<&LocalStats>,
    same_host: bool,
) -> Vec<Section> {
    let mut out = Vec::new();
    if let Some(s) = server {
        let mut groups: Vec<Line> = s.groups.iter().map(group_line).collect();
        let mut top = s.top.clone();
        let mut kind = SectionKind::Server;
        if same_host && let Some(l) = local {
            kind = SectionKind::ThisComputer;
            groups.push(app_line(&l.app));
            top.extend(l.app.top.iter().cloned());
            top.sort_by(|a, b| b.rss.cmp(&a.rss).then(a.pid.cmp(&b.pid)));
            top.dedup_by_key(|p| p.pid);
            top.truncate(TOP_N);
        }
        out.push(Section {
            kind,
            host: s.host.clone(),
            vibe_cpu_bp: groups.iter().map(|g| g.cpu_bp).sum(),
            vibe_mem: groups.iter().map(|g| g.mem).sum(),
            containers: s
                .containers
                .iter()
                .map(|c| container_line(c, s.host.mem_total))
                .collect(),
            groups,
            top,
        });
        if same_host {
            return out;
        }
    }
    if let Some(l) = local {
        let kind = if same_host && server.is_none() {
            SectionKind::ThisComputer
        } else {
            SectionKind::ThisPc
        };
        out.push(Section {
            kind,
            host: local_host(l),
            vibe_cpu_bp: l.app.cpu_bp,
            vibe_mem: l.app.rss,
            groups: vec![app_line(&l.app)],
            containers: Vec::new(),
            top: l.app.top.clone(),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibe_proto::ProcGroupKind;

    const MB: u64 = 1 << 20;
    const GB: u64 = 1 << 30;

    fn row(pid: u32, parent: Option<u32>, name: &str, cpu_bp: u32, rss: u64) -> ProcRow {
        ProcRow {
            pid,
            parent,
            name: name.into(),
            cpu_bp,
            rss,
        }
    }

    fn host(cpu_bp: u32, used: u64, total: u64) -> HostStats {
        HostStats {
            cpu_bp,
            cores: 8,
            load_avg: Some([152, 98, 40]),
            mem_total: total,
            mem_used: used,
            swap_total: 2 * GB,
            swap_used: 0,
            disk: None,
        }
    }

    #[test]
    fn tones_follow_thresholds() {
        assert_eq!(tone(0), Tone::Ok);
        assert_eq!(tone(WARN_BP - 1), Tone::Ok);
        assert_eq!(tone(WARN_BP), Tone::Warn);
        assert_eq!(tone(HOT_BP), Tone::Hot);
        assert_eq!(tone(12_000), Tone::Hot);
        // RAM can make the pill hot while CPU idles.
        assert_eq!(host_tone(&host(100, 15 * GB, 16 * GB)), Tone::Hot);
        assert_eq!(host_tone(&host(7500, GB, 16 * GB)), Tone::Warn);
        assert_eq!(host_tone(&host(100, GB, 16 * GB)), Tone::Ok);
        assert_eq!(host_tone(&host(100, 0, 0)), Tone::Ok);
    }

    #[test]
    fn byte_labels() {
        assert_eq!(fmt_bytes(0), "0 B");
        assert_eq!(fmt_bytes(1023), "1023 B");
        assert_eq!(fmt_bytes(4608), "4.5 KB");
        assert_eq!(fmt_bytes(46 * MB), "46 MB");
        assert_eq!(fmt_bytes(319 * MB), "319 MB");
        assert_eq!(fmt_bytes(1229 * MB), "1.2 GB");
        assert_eq!(fmt_bytes(15 * GB), "15 GB");
        assert_eq!(fmt_bytes(10 * MB - 1), "10 MB");
        assert_eq!(fmt_bytes(1536 * GB), "1.5 TB");
        assert_eq!(used_of(9 * GB, 16 * GB), "9.0 GB / 16 GB");
    }

    #[test]
    fn percent_and_pill_labels() {
        assert_eq!(percent(0), "0%");
        assert_eq!(percent(40), "0.4%");
        assert_eq!(percent(250), "2.5%");
        assert_eq!(percent(996), "10%");
        assert_eq!(percent(2300), "23%");
        assert_eq!(percent(2350), "24%");
        assert_eq!(percent(10_000), "100%");
        assert_eq!(
            pill_label(&host(2300, 61 * GB, 100 * GB)),
            "CPU 23% · RAM 61%"
        );
        assert_eq!(pill_label(&host(0, 0, 0)), "CPU 0% · RAM 0%");
        assert_eq!(
            load_label(Some([152, 98, 40])).as_deref(),
            Some("load 1.52 0.98 0.40")
        );
        assert_eq!(load_label(None), None);
        assert_eq!(cores_label(1), "1 core");
        assert_eq!(cores_label(16), "16 cores");
    }

    #[test]
    fn tree_sums_root_and_descendants_only() {
        let rows = vec![
            row(1, None, "init", 0, 10 * MB),
            row(100, Some(1), "vibe-gui", 300, 300 * MB),
            row(101, Some(100), "ssh", 20, 8 * MB),
            row(102, Some(101), "ssh-helper", 5, 2 * MB),
            row(200, Some(1), "firefox", 5000, 2 * GB),
        ];
        let s = summarize_tree(100, &rows, 2, |_| false).unwrap();
        assert_eq!(s.procs, 3);
        assert_eq!(s.cpu_bp, 325);
        assert_eq!(s.rss, 310 * MB);
        let names: Vec<_> = s.top.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["vibe-gui", "ssh"]);
        assert!(summarize_tree(999, &rows, 5, |_| false).is_none());
    }

    #[test]
    fn tree_prunes_subtrees_and_survives_cycles() {
        let rows = vec![
            row(100, Some(102), "vibe-gui", 100, 100 * MB),
            row(101, Some(100), "vibed", 50, 40 * MB),
            row(103, Some(101), "claude", 900, 400 * MB),
            // A reused pid making a loop back to the root.
            row(102, Some(100), "sh", 1, MB),
            row(104, Some(104), "self-parent", 1, MB),
        ];
        let s = summarize_tree(100, &rows, 5, |r| r.name == "vibed").unwrap();
        assert_eq!(s.procs, 2, "{s:?}");
        assert_eq!(s.rss, 101 * MB);
    }

    fn server() -> SystemStats {
        SystemStats {
            sampled_at: 1,
            host: host(2300, 9 * GB, 16 * GB),
            groups: vec![
                ProcGroup {
                    kind: ProcGroupKind::Daemon,
                    label: "vibed".into(),
                    cpu_bp: 10,
                    rss: 40 * MB,
                    procs: 1,
                },
                ProcGroup {
                    kind: ProcGroupKind::Session {
                        session_id: "s1".into(),
                    },
                    label: "fix-login".into(),
                    cpu_bp: 800,
                    rss: 300 * MB,
                    procs: 4,
                },
            ],
            top: vec![ProcStat {
                pid: 7,
                name: "claude".into(),
                cpu_bp: 700,
                rss: 250 * MB,
            }],
            containers: vec![ContainerStat {
                name: "vibe-run-s1".into(),
                session_id: Some("s1".into()),
                label: "fix-login".into(),
                cpu_bp: 150,
                mem: 1640 * MB,
                mem_limit: 0,
            }],
        }
    }

    fn local() -> LocalStats {
        LocalStats {
            app: TreeSummary {
                cpu_bp: 50,
                rss: 319 * MB,
                procs: 2,
                top: vec![ProcStat {
                    pid: 9,
                    name: "vibe-gui".into(),
                    cpu_bp: 50,
                    rss: 311 * MB,
                }],
            },
            cpu_bp: 1200,
            cores: 12,
            mem_total: 32 * GB,
            mem_used: 20 * GB,
        }
    }

    #[test]
    fn separate_hosts_get_two_sections() {
        let s = server();
        let l = local();
        let out = sections(Some(&s), Some(&l), false);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].kind, SectionKind::Server);
        assert_eq!(out[0].host, s.host);
        assert_eq!(out[0].groups.len(), 2);
        assert_eq!(out[0].vibe_mem, 340 * MB, "containers not added");
        assert_eq!(out[0].vibe_cpu_bp, 810);
        assert_eq!(out[0].containers[0].label, "▶ Run · fix-login");
        assert_eq!(out[0].containers[0].detail, "10% of RAM");
        assert_eq!(out[1].kind, SectionKind::ThisPc);
        assert_eq!(out[1].host.mem_total, 32 * GB);
        assert_eq!(out[1].vibe_mem, 319 * MB);
        assert_eq!(out[1].groups[0].label, APP_LABEL);
    }

    #[test]
    fn same_host_merges_into_one_section() {
        let s = server();
        let l = local();
        let out = sections(Some(&s), Some(&l), true);
        assert_eq!(out.len(), 1);
        let sec = &out[0];
        assert_eq!(sec.kind, SectionKind::ThisComputer);
        // Host totals once (the daemon's), the app as one more group.
        assert_eq!(sec.host, s.host);
        assert_eq!(sec.groups.len(), 3);
        assert_eq!(sec.groups[2].label, APP_LABEL);
        assert_eq!(sec.vibe_mem, 340 * MB + 319 * MB);
        assert_eq!(sec.vibe_cpu_bp, 860);
        let tops: Vec<_> = sec.top.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(tops, ["vibe-gui", "claude"]);
    }

    #[test]
    fn partial_samples() {
        assert!(sections(None, None, false).is_empty());
        let l = local();
        let only_pc = sections(None, Some(&l), false);
        assert_eq!(only_pc.len(), 1);
        assert_eq!(only_pc[0].kind, SectionKind::ThisPc);
        let only_pc = sections(None, Some(&l), true);
        assert_eq!(only_pc[0].kind, SectionKind::ThisComputer);
        let s = server();
        let only_server = sections(Some(&s), None, true);
        assert_eq!(only_server.len(), 1);
        assert_eq!(only_server[0].groups.len(), 2);
    }
}
