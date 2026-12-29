//! The Run view's process panel, GUI-free: when to watch a run's
//! processes ([`watch_id`]), the toolbar's totals chip ([`chip_label`])
//! and the panel's rows, a tree by parent ([`tree_rows`]).
//!
//! Samples come from the daemon ([`RunProcesses`], every couple of
//! seconds while watched); CPU is in basis points of the whole machine.

use std::collections::HashMap;

use vibe_proto::{RunContainer, RunPhase, RunProc, RunProcesses};

use crate::logic::sysstats::{fmt_bytes, percent, used_of};

/// Which run the Run view should watch: the shown run while it's
/// `Running` on the daemon (a client run's build included; once `Ready`
/// its program runs here, not on the daemon), and only while the view is
/// `visible` and `connected`.
pub fn watch_id(run: Option<(&str, &RunPhase)>, visible: bool, connected: bool) -> Option<String> {
    let (id, phase) = run?;
    (visible && connected && *phase == RunPhase::Running).then(|| id.to_string())
}

/// "1 proc" / "5 procs".
pub fn procs_label(n: u32) -> String {
    if n == 1 {
        "1 proc".into()
    } else {
        format!("{n} procs")
    }
}

/// The toolbar's chip: "CPU 12% · 1.4 GB · 5 procs" (the run's totals,
/// its container's included).
pub fn chip_label(s: &RunProcesses) -> String {
    format!(
        "CPU {} \u{b7} {} \u{b7} {}",
        percent(s.cpu_bp),
        fmt_bytes(s.rss),
        procs_label(s.count)
    )
}

/// One row of the process panel: a process at its depth in the tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TreeRow<'a> {
    /// 0 for a top-level process (the run's root, an orphan).
    pub depth: usize,
    pub proc: &'a RunProc,
    /// The process using the most memory (of two or more).
    pub heaviest: bool,
}

/// `procs` as a tree by parent, in tree order: each process followed by
/// its children (by start time, then pid). A process whose parent isn't
/// listed (the run's root, an orphan whose parent exited) is top level.
/// Pid reuse loops can't hang it or drop rows: each pid shows once.
pub fn tree_rows(procs: &[RunProc]) -> Vec<TreeRow<'_>> {
    let order = |&a: &usize, &b: &usize| {
        let (pa, pb) = (&procs[a], &procs[b]);
        (pa.started_at, pa.pid).cmp(&(pb.started_at, pb.pid))
    };
    let by_pid: HashMap<u32, usize> = procs.iter().enumerate().map(|(i, p)| (p.pid, i)).collect();
    let mut children: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut roots = Vec::new();
    for (i, p) in procs.iter().enumerate() {
        match p.parent.and_then(|pp| by_pid.get(&pp)) {
            Some(&parent) if parent != i => children.entry(parent).or_default().push(i),
            _ => roots.push(i),
        }
    }
    for c in children.values_mut() {
        c.sort_by(order);
    }
    roots.sort_by(order);
    // A cycle has no root: its processes come last, each loop from its
    // first process.
    let mut rest: Vec<usize> = (0..procs.len()).collect();
    rest.sort_by(order);
    let heaviest = (procs.len() > 1)
        .then(|| {
            procs
                .iter()
                .enumerate()
                .filter(|(_, p)| p.rss > 0)
                .max_by_key(|(i, p)| (p.rss, std::cmp::Reverse(*i)))
                .map(|(i, _)| i)
        })
        .flatten();
    let mut seen = vec![false; procs.len()];
    let mut rows = Vec::with_capacity(procs.len());
    for start in roots.into_iter().chain(rest) {
        let mut stack = vec![(start, 0usize)];
        while let Some((i, depth)) = stack.pop() {
            if std::mem::replace(&mut seen[i], true) {
                continue;
            }
            rows.push(TreeRow {
                depth,
                proc: &procs[i],
                heaviest: heaviest == Some(i),
            });
            if let Some(c) = children.get(&i) {
                stack.extend(c.iter().rev().map(|&c| (c, depth + 1)));
            }
        }
    }
    rows
}

/// A process's CPU: "12%", "0.4%".
pub fn cpu_label(p: &RunProc) -> String {
    percent(p.cpu_bp)
}

/// A process's memory: "46 MB".
pub fn mem_label(p: &RunProc) -> String {
    fmt_bytes(p.rss)
}

/// A row's tooltip: the command line (the name when it has none).
pub fn command_tip(p: &RunProc) -> String {
    if p.command.trim().is_empty() {
        p.name.clone()
    } else {
        p.command.clone()
    }
}

/// The container line: "Container web-1 · CPU 3.5% · 120 MB / 2.0 GB".
pub fn container_label(c: &RunContainer) -> String {
    format!(
        "Container {} \u{b7} CPU {} \u{b7} {}",
        c.name,
        percent(c.cpu_bp),
        used_of(c.mem, c.mem_limit)
    )
}

/// Under the container line: its processes' CPU isn't live.
pub const CONTAINER_CPU_NOTE: &str =
    "Container processes (docker top): their CPU is the average over each process's life, not live";

/// When `docker top` listed nothing.
pub const CONTAINER_NO_PROCS: &str = "Its processes couldn't be listed";

/// The chip's tooltip.
pub fn chip_tooltip(open: bool) -> &'static str {
    if open {
        "Hide the run's processes"
    } else {
        "Show every process of the run: CPU and memory, updated every couple of seconds"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(pid: u32, parent: Option<u32>, started_at: u64, rss: u64) -> RunProc {
        RunProc {
            pid,
            parent,
            name: format!("p{pid}"),
            command: String::new(),
            cpu_bp: 0,
            rss,
            started_at,
        }
    }

    /// (pid, depth, heaviest) of each row.
    fn shape(procs: &[RunProc]) -> Vec<(u32, usize, bool)> {
        tree_rows(procs)
            .iter()
            .map(|r| (r.proc.pid, r.depth, r.heaviest))
            .collect()
    }

    #[test]
    fn tree_nests_children_under_parents_in_start_order() {
        // dx (10, parent: the daemon) → cargo (12) → rustc (14, 13);
        // dx → game (20); an orphan (30) whose parent exited.
        let procs = vec![
            p(14, Some(12), 105, 300),
            p(30, Some(99), 50, 10),
            p(10, Some(1), 100, 50),
            p(20, Some(10), 200, 40),
            p(13, Some(12), 105, 20),
            p(12, Some(10), 101, 30),
        ];
        assert_eq!(
            shape(&procs),
            vec![
                (30, 0, false), // started first: the top-level order
                (10, 0, false),
                (12, 1, false),
                (13, 2, false), // same start: by pid
                (14, 2, true),  // the most memory
                (20, 1, false),
            ]
        );
    }

    #[test]
    fn tree_survives_cycles_and_self_parents() {
        // 1 ↔ 2 (pid reuse) and 3 its own parent: every pid once.
        let procs = vec![
            p(1, Some(2), 0, 0),
            p(2, Some(1), 0, 0),
            p(3, Some(3), 0, 0),
        ];
        let rows = shape(&procs);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0], (3, 0, false), "a self-parent is top level");
        let mut pids: Vec<u32> = rows.iter().map(|r| r.0).collect();
        pids.sort();
        assert_eq!(pids, vec![1, 2, 3]);
        assert_eq!(rows[1], (1, 0, false), "a loop starts at its first");
        assert_eq!(rows[2], (2, 1, false));
    }

    #[test]
    fn heaviest_needs_two_processes_and_some_memory() {
        assert_eq!(shape(&[p(1, None, 0, 500)]), vec![(1, 0, false)]);
        assert!(
            shape(&[p(1, None, 0, 0), p(2, None, 0, 0)])
                .iter()
                .all(|r| !r.2)
        );
        // A tie: the first listed.
        assert_eq!(
            shape(&[p(1, None, 0, 7), p(2, None, 0, 7)]),
            vec![(1, 0, true), (2, 0, false)]
        );
        assert!(tree_rows(&[]).is_empty());
    }

    #[test]
    fn row_and_container_labels() {
        let mut rustc = p(14, Some(12), 0, 48 * 1024 * 1024);
        rustc.cpu_bp = 2345;
        assert_eq!(cpu_label(&rustc), "23%");
        assert_eq!(mem_label(&rustc), "48 MB");
        assert_eq!(command_tip(&rustc), "p14", "no command: the name");
        rustc.command = "rustc --crate-name game src/main.rs".into();
        assert_eq!(command_tip(&rustc), "rustc --crate-name game src/main.rs");
        let c = RunContainer {
            name: "vibe-run-web".into(),
            cpu_bp: 350,
            mem: 120 * 1024 * 1024,
            mem_limit: 2 * 1024 * 1024 * 1024,
            procs: Vec::new(),
        };
        assert_eq!(
            container_label(&c),
            "Container vibe-run-web \u{b7} CPU 3.5% \u{b7} 120 MB / 2.0 GB"
        );
    }

    #[test]
    fn chip_shows_the_totals() {
        let s = RunProcesses {
            cpu_bp: 1200,
            rss: 1_503_238_554, // 1.4 GiB
            count: 5,
            ..Default::default()
        };
        assert_eq!(chip_label(&s), "CPU 12% \u{b7} 1.4 GB \u{b7} 5 procs");
        let one = RunProcesses {
            cpu_bp: 40,
            rss: 3 * 1024 * 1024,
            count: 1,
            ..Default::default()
        };
        assert_eq!(chip_label(&one), "CPU 0.4% \u{b7} 3.0 MB \u{b7} 1 proc");
        assert_eq!(procs_label(0), "0 procs");
    }

    #[test]
    fn watches_a_shown_live_run_only() {
        let live = Some(("run-1", &RunPhase::Running));
        assert_eq!(watch_id(live, true, true).as_deref(), Some("run-1"));
        assert_eq!(watch_id(live, false, true), None, "hidden");
        assert_eq!(watch_id(live, true, false), None, "disconnected");
        assert_eq!(watch_id(None, true, true), None, "no run");
        for p in [
            RunPhase::Ready,
            RunPhase::Stopped,
            RunPhase::Succeeded,
            RunPhase::Failed { code: Some(1) },
        ] {
            assert_eq!(watch_id(Some(("run-1", &p)), true, true), None, "{p:?}");
        }
    }
}
