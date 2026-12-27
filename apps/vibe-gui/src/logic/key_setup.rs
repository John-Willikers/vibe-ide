//! The Set up key login dialog's steps (`crate::key_setup_dialog`), GUI
//! free: ask for the password, run the install (with its progress), confirm
//! an unknown host key, and end in success or an error.
//!
//! Every run gets a token from [`KeySetupFlow::submit`] /
//! [`KeySetupFlow::confirm_host_key`]; progress and results of a run that
//! is no longer current (cancelled, or replaced) are ignored.

/// One step of the install, as the engine reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SetupStep {
    LoggingIn,
    /// Only when there is no key yet.
    CreatingKey,
    InstallingKey,
    CheckingKey,
}

impl SetupStep {
    pub fn label(self) -> &'static str {
        match self {
            SetupStep::LoggingIn => "Logging in",
            SetupStep::CreatingKey => "Creating key",
            SetupStep::InstallingKey => "Installing key",
            SetupStep::CheckingKey => "Checking key login",
        }
    }

    /// The steps the dialog lists: with "Creating key" when `new_key`.
    pub fn all(new_key: bool) -> Vec<SetupStep> {
        let mut steps = vec![SetupStep::LoggingIn];
        if new_key {
            steps.push(SetupStep::CreatingKey);
        }
        steps.extend([SetupStep::InstallingKey, SetupStep::CheckingKey]);
        steps
    }
}

/// Where a listed step is relative to the running one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepState {
    Done,
    Running,
    Pending,
}

/// How `step` shows while `current` runs.
pub fn step_state(step: SetupStep, current: SetupStep) -> StepState {
    match step.cmp(&current) {
        std::cmp::Ordering::Less => StepState::Done,
        std::cmp::Ordering::Equal => StepState::Running,
        std::cmp::Ordering::Greater => StepState::Pending,
    }
}

/// How a run ended (the engine's result, boiled down).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Installed,
    WrongPassword(String),
    /// The server's host key isn't known: ask the user to confirm it.
    HostKeyUnknown {
        fingerprint: String,
    },
    /// The host key changed: stop, nothing to continue with.
    HostKeyChanged(String),
    Cancelled,
    /// Any other error: shown, and the user may try again.
    Failed(String),
}

/// What the dialog shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stage {
    /// Waiting for the password (with the last error, if any).
    Password,
    /// "First time connecting to this server…": confirm `fingerprint`.
    ConfirmHostKey {
        fingerprint: String,
    },
    Working(SetupStep),
    /// Key login works.
    Done,
    /// The host key changed: an error with no way to continue.
    HostKeyChanged(String),
}

/// A run to start: install with the password, accepting `accept_host_key`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    pub token: u64,
    pub accept_host_key: Option<String>,
}

/// What the dialog does after a result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    None,
    /// Wrong password: empty the field (and focus it).
    ClearPassword,
    /// Key login works: connect.
    Connect,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeySetupFlow {
    pub host: String,
    pub stage: Stage,
    /// Shown inline under the password.
    pub error: Option<String>,
    /// The fingerprint the user confirmed.
    accepted: Option<String>,
    token: u64,
}

impl KeySetupFlow {
    pub fn new(host: impl Into<String>) -> Self {
        Self {
            host: host.into(),
            stage: Stage::Password,
            error: None,
            accepted: None,
            token: 0,
        }
    }

    pub fn running(&self) -> bool {
        matches!(self.stage, Stage::Working(_))
    }

    /// **Set up key** with the password (`password_empty`: the field is
    /// empty). `None` when there's nothing to start.
    pub fn submit(&mut self, password_empty: bool) -> Option<Run> {
        if self.stage != Stage::Password {
            return None;
        }
        if password_empty {
            self.error = Some(format!("Type the password for {}.", self.host));
            return None;
        }
        Some(self.start())
    }

    /// The user trusts the shown host key: run again, accepting it.
    pub fn confirm_host_key(&mut self) -> Option<Run> {
        let Stage::ConfirmHostKey { fingerprint } = &self.stage else {
            return None;
        };
        self.accepted = Some(fingerprint.clone());
        Some(self.start())
    }

    fn start(&mut self) -> Run {
        self.token += 1;
        self.error = None;
        self.stage = Stage::Working(SetupStep::LoggingIn);
        Run {
            token: self.token,
            accept_host_key: self.accepted.clone(),
        }
    }

    fn current(&self, token: u64) -> bool {
        token == self.token && self.running()
    }

    /// The run `token` started `step`.
    pub fn progress(&mut self, token: u64, step: SetupStep) {
        if self.current(token) {
            self.stage = Stage::Working(step);
        }
    }

    /// The run `token` ended with `outcome`.
    pub fn finish(&mut self, token: u64, outcome: Outcome) -> Effect {
        if !self.current(token) {
            return Effect::None;
        }
        match outcome {
            Outcome::Installed => {
                self.stage = Stage::Done;
                return Effect::Connect;
            }
            Outcome::WrongPassword(msg) => {
                self.stage = Stage::Password;
                self.error = Some(msg);
                return Effect::ClearPassword;
            }
            Outcome::HostKeyUnknown { fingerprint } => {
                self.stage = Stage::ConfirmHostKey { fingerprint };
            }
            Outcome::HostKeyChanged(msg) => self.stage = Stage::HostKeyChanged(msg),
            Outcome::Cancelled => self.stage = Stage::Password,
            Outcome::Failed(msg) => {
                self.stage = Stage::Password;
                self.error = Some(msg);
            }
        }
        Effect::None
    }

    /// Stop the running install (its result is then ignored) and go back
    /// to the password. True when one was running.
    pub fn stop(&mut self) -> bool {
        if !self.running() {
            return false;
        }
        self.token += 1;
        self.stage = Stage::Password;
        true
    }
}

/// Whether a connect error is ssh refusing our key (`Permission denied
/// (publickey,password).`), so the Connect failed screen offers key setup.
pub fn offers_key_setup(connect_error: &str) -> bool {
    crate::logic::ssh_keys::parse_denied_methods(connect_error).is_some()
}

/// The note the picker shows after Cancel.
pub fn cancelled_note(host: &str) -> String {
    format!(
        "Vibe can't connect to {host} without key login. Connect again to set it up, \
         or add your public key to ~/.ssh/authorized_keys there yourself."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_denied_errors_offer_key_setup() {
        assert!(offers_key_setup(
            "ssh me@box failed (exit 255):\nme@box: Permission denied (publickey,password)."
        ));
        assert!(!offers_key_setup("ssh: Could not resolve hostname box"));
        assert!(!offers_key_setup("Permission denied")); // a remote file error
        assert!(!offers_key_setup(
            "could not start vibed: Permission denied (os error 13)"
        ));
    }

    #[test]
    fn steps_and_their_states() {
        assert_eq!(
            SetupStep::all(true),
            [
                SetupStep::LoggingIn,
                SetupStep::CreatingKey,
                SetupStep::InstallingKey,
                SetupStep::CheckingKey
            ]
        );
        assert_eq!(SetupStep::all(false).len(), 3);
        let cur = SetupStep::InstallingKey;
        assert_eq!(step_state(SetupStep::LoggingIn, cur), StepState::Done);
        assert_eq!(
            step_state(SetupStep::InstallingKey, cur),
            StepState::Running
        );
        assert_eq!(step_state(SetupStep::CheckingKey, cur), StepState::Pending);
    }

    #[test]
    fn an_empty_password_is_not_submitted() {
        let mut f = KeySetupFlow::new("me@box");
        assert_eq!(f.submit(true), None);
        assert_eq!(f.stage, Stage::Password);
        assert_eq!(f.error.as_deref(), Some("Type the password for me@box."));
    }

    #[test]
    fn happy_path_reports_progress_then_connects() {
        let mut f = KeySetupFlow::new("me@box");
        let run = f.submit(false).unwrap();
        assert_eq!(run.accept_host_key, None);
        assert_eq!(f.stage, Stage::Working(SetupStep::LoggingIn));
        assert_eq!(f.submit(false), None, "one run at a time");
        f.progress(run.token, SetupStep::CreatingKey);
        f.progress(run.token, SetupStep::CheckingKey);
        assert_eq!(f.stage, Stage::Working(SetupStep::CheckingKey));
        assert_eq!(f.finish(run.token, Outcome::Installed), Effect::Connect);
        assert_eq!(f.stage, Stage::Done);
    }

    #[test]
    fn a_wrong_password_keeps_the_dialog_open_with_an_error() {
        let mut f = KeySetupFlow::new("me@box");
        let run = f.submit(false).unwrap();
        let effect = f.finish(run.token, Outcome::WrongPassword("refused".into()));
        assert_eq!(effect, Effect::ClearPassword);
        assert_eq!(f.stage, Stage::Password);
        assert_eq!(f.error.as_deref(), Some("refused"));
        // Trying again clears the error.
        let again = f.submit(false).unwrap();
        assert!(again.token > run.token);
        assert_eq!(f.error, None);
    }

    #[test]
    fn an_unknown_host_key_is_confirmed_then_accepted() {
        let mut f = KeySetupFlow::new("me@box");
        let run = f.submit(false).unwrap();
        let fp = "SHA256:abc".to_string();
        f.finish(
            run.token,
            Outcome::HostKeyUnknown {
                fingerprint: fp.clone(),
            },
        );
        assert_eq!(
            f.stage,
            Stage::ConfirmHostKey {
                fingerprint: fp.clone()
            }
        );
        assert_eq!(f.submit(false), None, "confirm first");
        let run = f.confirm_host_key().unwrap();
        assert_eq!(run.accept_host_key.as_deref(), Some(fp.as_str()));
        assert_eq!(f.confirm_host_key(), None);
        // A later wrong password keeps the accepted key for the retry.
        f.finish(run.token, Outcome::WrongPassword("no".into()));
        let retry = f.submit(false).unwrap();
        assert_eq!(retry.accept_host_key.as_deref(), Some(fp.as_str()));
    }

    #[test]
    fn a_changed_host_key_is_final() {
        let mut f = KeySetupFlow::new("me@box");
        let run = f.submit(false).unwrap();
        assert_eq!(
            f.finish(run.token, Outcome::HostKeyChanged("changed".into())),
            Effect::None
        );
        assert_eq!(f.stage, Stage::HostKeyChanged("changed".into()));
        assert_eq!(f.submit(false), None);
        assert_eq!(f.confirm_host_key(), None);
    }

    #[test]
    fn other_errors_show_and_allow_a_retry() {
        let mut f = KeySetupFlow::new("me@box");
        let run = f.submit(false).unwrap();
        f.finish(run.token, Outcome::Failed("timed out".into()));
        assert_eq!(f.stage, Stage::Password);
        assert_eq!(f.error.as_deref(), Some("timed out"));
        assert!(f.submit(false).is_some());
    }

    #[test]
    fn stopped_and_stale_runs_are_ignored() {
        let mut f = KeySetupFlow::new("me@box");
        let run = f.submit(false).unwrap();
        assert!(f.stop());
        assert!(!f.stop());
        assert_eq!(f.stage, Stage::Password);
        f.progress(run.token, SetupStep::InstallingKey);
        assert_eq!(f.finish(run.token, Outcome::Installed), Effect::None);
        assert_eq!(f.stage, Stage::Password);

        let next = f.submit(false).unwrap();
        assert_eq!(f.finish(run.token, Outcome::Installed), Effect::None);
        assert_eq!(f.stage, Stage::Working(SetupStep::LoggingIn));
        assert_eq!(f.finish(next.token, Outcome::Cancelled), Effect::None);
        assert_eq!(f.stage, Stage::Password);
        assert_eq!(f.error, None);
    }
}
