//! The Run view's process panel, GUI-free: when to watch a run's
//! processes ([`watch_id`]), the toolbar's totals chip ([`chip_label`])
//! and the panel's rows, a tree by parent ([`tree_rows`]).
//!
//! Samples come from the daemon ([`RunProcesses`], every couple of
//! seconds while watched); CPU is in basis points of the whole machine.

use vibe_proto::{RunPhase, RunProcesses};

use crate::logic::sysstats::{fmt_bytes, percent};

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
