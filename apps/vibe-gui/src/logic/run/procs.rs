//! The Run view's process panel, GUI-free: when to watch a run's
//! processes ([`watch_id`]), the toolbar's totals chip ([`chip_label`])
//! and the panel's rows, a tree by parent ([`tree_rows`]).
//!
//! Samples come from the daemon ([`RunProcesses`], every couple of
//! seconds while watched); CPU is in basis points of the whole machine.

use vibe_proto::RunPhase;

/// Which run the Run view should watch: the shown run while it's
/// `Running` on the daemon (a client run's build included; once `Ready`
/// its program runs here, not on the daemon), and only while the view is
/// `visible` and `connected`.
pub fn watch_id(run: Option<(&str, &RunPhase)>, visible: bool, connected: bool) -> Option<String> {
    let (id, phase) = run?;
    (visible && connected && *phase == RunPhase::Running).then(|| id.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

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
