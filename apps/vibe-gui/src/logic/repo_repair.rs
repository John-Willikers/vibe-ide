//! The "Check & repair" dialog's steps for a project repo a crash damaged
//! (`CheckRepo`, then `RepairRepo`), without any UI, so they can be tested.

use vibe_proto::{ErrorCode, RepoHealth, RepoProblem, RepoProblemKind, RepoRepair};
use vibe_transport::TransportError;

/// The line the New session dialog shows next to a [`is_damaged`] error.
pub const DAMAGED_HINT: &str = "This repo looks damaged \u{2014}";
/// Its button, the palette's and the project menu's label.
pub const ACTION_LABEL: &str = "Check & repair\u{2026}";

/// The daemon said git failed because the repo looks damaged.
pub fn is_damaged(e: &TransportError) -> bool {
    e.code() == Some(ErrorCode::RepoDamaged)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// `CheckRepo` sent.
    Checking,
    /// Its answer.
    Checked(Vec<RepoProblem>),
    /// `RepairRepo` sent, for these problems.
    Repairing(Vec<RepoProblem>),
    /// Its answer.
    Repaired(RepoRepair),
}

/// One dialog's flow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepairFlow {
    pub project_id: String,
    pub name: String,
    pub step: Step,
    /// The last request failed (shown under the step).
    pub error: Option<String>,
}

impl RepairFlow {
    /// Opened: the check is sent at once.
    pub fn new(project_id: &str, name: &str) -> Self {
        Self {
            project_id: project_id.to_string(),
            name: name.to_string(),
            step: Step::Checking,
            error: None,
        }
    }

    pub fn busy(&self) -> bool {
        matches!(self.step, Step::Checking | Step::Repairing(_))
    }

    /// The problems on screen (found, being repaired, or left over).
    pub fn problems(&self) -> &[RepoProblem] {
        match &self.step {
            Step::Checking => &[],
            Step::Checked(p) | Step::Repairing(p) => p,
            Step::Repaired(r) => &r.remaining,
        }
    }

    /// "Repair" makes sense: a problem it can fix is listed.
    pub fn can_repair(&self) -> bool {
        !self.busy() && self.problems().iter().any(|p| p.fixable)
    }

    /// A `CheckRepo` reply.
    pub fn checked(&mut self, reply: Result<RepoHealth, String>) {
        match reply {
            Ok(h) => {
                self.error = None;
                self.step = Step::Checked(h.problems);
            }
            Err(e) => {
                self.error = Some(e);
                self.step = Step::Checked(Vec::new());
            }
        }
    }

    /// Start a check again (after a repair, or "Check again").
    pub fn recheck(&mut self) -> bool {
        if self.busy() {
            return false;
        }
        self.error = None;
        self.step = Step::Checking;
        true
    }

    /// "Repair" pressed: true when `RepairRepo` should be sent.
    pub fn start_repair(&mut self) -> bool {
        if !self.can_repair() {
            return false;
        }
        self.error = None;
        self.step = Step::Repairing(self.problems().to_vec());
        true
    }

    /// A `RepairRepo` reply.
    pub fn repaired(&mut self, reply: Result<RepoRepair, String>) {
        match reply {
            Ok(r) => {
                self.error = None;
                self.step = Step::Repaired(r);
            }
            Err(e) => {
                let before = match std::mem::replace(&mut self.step, Step::Checking) {
                    Step::Repairing(p) => p,
                    _ => Vec::new(),
                };
                self.error = Some(e);
                self.step = Step::Checked(before);
            }
        }
    }

    /// The line under the title for the step.
    pub fn summary(&self) -> String {
        match &self.step {
            Step::Checking => "Checking the repo\u{2026}".into(),
            Step::Checked(p) if p.is_empty() && self.error.is_none() => {
                "No damage found: the repo's files read fine and git fsck passes.".into()
            }
            Step::Checked(p) if p.is_empty() => String::new(),
            Step::Checked(p) => format!(
                "Found {}. Repair moves each damaged file into .git/vibe-repair-<time>/ \
                 before replacing it; nothing is deleted.",
                count(p.len(), "problem")
            ),
            Step::Repairing(_) => "Repairing\u{2026}".into(),
            Step::Repaired(r) if r.remaining.is_empty() => {
                "Repaired: the repo checks out healthy now.".into()
            }
            Step::Repaired(r) => format!(
                "Repaired what it could; {} left.",
                count(r.remaining.len(), "problem")
            ),
        }
    }
}

fn count(n: usize, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

/// What a problem is about, for its row.
pub fn kind_label(kind: RepoProblemKind) -> &'static str {
    match kind {
        RepoProblemKind::Config => "Config",
        RepoProblemKind::Head => "HEAD",
        RepoProblemKind::Index => "Index",
        RepoProblemKind::Ref => "Branch",
        RepoProblemKind::PackedRefs => "Refs",
        RepoProblemKind::Worktree => "Worktree",
        RepoProblemKind::Lock => "Lock",
        RepoProblemKind::Objects => "Objects",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn problem(kind: RepoProblemKind, fixable: bool) -> RepoProblem {
        RepoProblem {
            kind,
            path: ".git/config".into(),
            reason: "is filled with zero bytes".into(),
            fixable,
        }
    }

    fn health(problems: Vec<RepoProblem>) -> RepoHealth {
        RepoHealth {
            project_id: "p".into(),
            problems,
        }
    }

    #[test]
    fn damaged_errors_are_told_apart() {
        let err = |code| TransportError::Server {
            code,
            message: "git symbolic-ref failed".into(),
        };
        assert!(is_damaged(&err(ErrorCode::RepoDamaged)));
        assert!(!is_damaged(&err(ErrorCode::Io)));
    }

    #[test]
    fn check_then_repair_then_healthy() {
        let mut f = RepairFlow::new("p", "My app");
        assert!(f.busy());
        assert!(!f.start_repair());
        f.checked(Ok(health(vec![problem(RepoProblemKind::Config, true)])));
        assert!(
            f.summary().starts_with("Found 1 problem."),
            "{}",
            f.summary()
        );
        assert!(f.can_repair());
        assert!(f.start_repair());
        assert!(f.busy() && !f.start_repair());
        assert_eq!(f.problems().len(), 1);
        f.repaired(Ok(RepoRepair {
            project_id: "p".into(),
            log: vec!["Restored .git/config.".into()],
            backup_dir: Some(".git/vibe-repair-x".into()),
            remaining: vec![],
        }));
        assert!(!f.can_repair());
        assert!(f.summary().contains("healthy"));
        assert!(f.recheck());
        assert_eq!(f.step, Step::Checking);
    }

    #[test]
    fn only_unfixable_problems_offer_no_repair() {
        let mut f = RepairFlow::new("p", "x");
        f.checked(Ok(health(vec![problem(RepoProblemKind::Objects, false)])));
        assert!(!f.can_repair());
        f.checked(Ok(health(vec![])));
        assert!(f.summary().starts_with("No damage"));
    }

    #[test]
    fn a_failed_repair_keeps_the_problems_and_the_error() {
        let mut f = RepairFlow::new("p", "x");
        f.checked(Ok(health(vec![problem(RepoProblemKind::Head, true)])));
        f.start_repair();
        f.repaired(Err("disk full".into()));
        assert_eq!(f.error.as_deref(), Some("disk full"));
        assert_eq!(f.problems().len(), 1);
        assert!(f.can_repair());
    }
}
