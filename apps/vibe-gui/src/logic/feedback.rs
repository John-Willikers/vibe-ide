//! The Send feedback view's rules, GUI-free (see [`crate::feedback`]):
//!
//! - what the GUI reports about itself (`StartFeedback`'s version and OS);
//! - which session the view resumes, and which reports are its own;
//! - the preview card: its kind chip, the body as shown (without the
//!   hidden marker) and its state (waiting, draft, sending, sent).

use vibe_proto::{
    BuildInfo, FeedbackKind, FeedbackReport, SessionInfo, SessionKind, SessionStatus,
};

/// Where Send files the report, as the card names it.
pub const TARGET: &str = "John-Willikers/vibe-ide (public)";

/// The GUI's version for the report's Environment block
/// (`0.1.0+build.57.a1b2c3d`, `0.1.0` for a local build).
pub fn client_version(build: &BuildInfo) -> String {
    build.semver()
}

/// The GUI's OS and CPU for the Environment block (`windows x86_64`).
pub fn client_os() -> String {
    format!("{} {}", std::env::consts::OS, std::env::consts::ARCH)
}

/// The kind chip's text.
pub fn kind_label(kind: FeedbackKind) -> &'static str {
    match kind {
        FeedbackKind::Bug => "Bug",
        FeedbackKind::Feature => "Feature request",
        FeedbackKind::Feedback => "Feedback",
    }
}

/// A Feedback session (never a session tab, see [`super::plan`]).
pub fn is_feedback_session(s: &SessionInfo) -> bool {
    s.kind == SessionKind::Feedback
}

/// The Feedback session a freshly opened view picks up: the newest one
/// still alive (the daemon keeps them until they are ended). Whether its
/// report was already sent is asked next (`GetFeedback`).
pub fn resume_candidate(all: &[SessionInfo]) -> Option<&SessionInfo> {
    all.iter()
        .filter(|s| is_feedback_session(s) && s.status != SessionStatus::Ended)
        .max_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.id.cmp(&b.id))
        })
}

/// The issue body as the card shows it: what Send files, minus the hidden
/// `<!-- vibe-feedback: ... -->` marker (an HTML comment GitHub hides
/// too), trailing blank lines trimmed.
pub fn display_body(body: &str) -> String {
    let kept: Vec<&str> = body
        .lines()
        .filter(|l| {
            let t = l.trim();
            !(t.starts_with("<!-- vibe-feedback:") && t.ends_with("-->"))
        })
        .collect();
    kept.join("\n").trim_end().to_string()
}

/// What the preview card shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Card {
    /// No proposal yet: "Claude's draft shows up here".
    Waiting,
    /// A draft issue, ready to send.
    Draft,
    /// `SendFeedback` in flight.
    Sending,
}

/// The card's state for `report` (the latest one received) while a Send
/// is (or isn't) in flight.
pub fn card(report: Option<&FeedbackReport>, sending: bool) -> Card {
    match report.and_then(|r| r.issue.as_ref()) {
        None => Card::Waiting,
        Some(_) if sending => Card::Sending,
        Some(_) => Card::Draft,
    }
}

#[cfg(test)]
mod tests {
    use vibe_proto::{FeedbackEnvironment, FeedbackIssue, FeedbackProposal};

    use super::*;
    use crate::logic::sessions::tests::session;

    fn feedback(id: &str, created_at: i64) -> SessionInfo {
        let mut s = session(id, "", created_at);
        s.kind = SessionKind::Feedback;
        s
    }

    pub(crate) fn report(with_issue: bool) -> FeedbackReport {
        FeedbackReport {
            session_id: "f".into(),
            environment: FeedbackEnvironment {
                client_version: "0.1.0".into(),
                client_os: "linux x86_64".into(),
                vibed_version: "0.1.0".into(),
                protocol: 41,
                server_os: "linux".into(),
                server_arch: "x86_64".into(),
            },
            proposal: with_issue.then(|| FeedbackProposal {
                kind: FeedbackKind::Bug,
                title: "Diff flickers".into(),
                body: "It flickers.".into(),
            }),
            issue: with_issue.then(|| FeedbackIssue {
                title: "[Bug] Diff flickers".into(),
                body:
                    "It flickers.\n\n## Environment\n- GUI 0.1.0\n\n<!-- vibe-feedback: bug -->\n"
                        .into(),
                labels: vec!["bug".into()],
            }),
            sent: None,
        }
    }

    #[test]
    fn the_client_reports_its_build_and_platform() {
        let b = BuildInfo::from_stamp("0.1.0", Some("57"), Some("a1b2c3d4e5"), None);
        assert_eq!(client_version(&b), "0.1.0+build.57.a1b2c3d");
        let local = BuildInfo::from_stamp("0.1.0", None, None, None);
        assert_eq!(client_version(&local), "0.1.0");
        let os = client_os();
        assert!(os.starts_with(std::env::consts::OS), "{os}");
        assert!(os.ends_with(std::env::consts::ARCH), "{os}");
    }

    #[test]
    fn kind_chips() {
        assert_eq!(kind_label(FeedbackKind::Bug), "Bug");
        assert_eq!(kind_label(FeedbackKind::Feature), "Feature request");
        assert_eq!(kind_label(FeedbackKind::Feedback), "Feedback");
    }

    #[test]
    fn resumes_the_newest_live_feedback_session() {
        let mut ended = feedback("e", 9);
        ended.status = SessionStatus::Ended;
        let mut plan = feedback("p", 8);
        plan.kind = SessionKind::Plan;
        let all = vec![
            feedback("a", 1),
            ended,
            plan,
            session("c", "proj", 7),
            feedback("b", 5),
        ];
        assert_eq!(resume_candidate(&all).map(|s| s.id.as_str()), Some("b"));
        assert_eq!(resume_candidate(&[session("c", "proj", 7)]), None);
        assert!(is_feedback_session(&feedback("x", 0)));
        assert!(!is_feedback_session(&session("x", "p", 0)));
    }

    #[test]
    fn the_body_is_shown_without_the_hidden_marker() {
        let r = report(true);
        let shown = display_body(&r.issue.unwrap().body);
        assert_eq!(shown, "It flickers.\n\n## Environment\n- GUI 0.1.0");
        // Only the marker line goes: other comments stay.
        assert_eq!(display_body("a\n<!-- note -->\nb"), "a\n<!-- note -->\nb");
    }

    #[test]
    fn card_states() {
        assert_eq!(card(None, false), Card::Waiting);
        assert_eq!(card(Some(&report(false)), false), Card::Waiting);
        assert_eq!(card(Some(&report(false)), true), Card::Waiting);
        assert_eq!(card(Some(&report(true)), false), Card::Draft);
        assert_eq!(card(Some(&report(true)), true), Card::Sending);
    }
}
