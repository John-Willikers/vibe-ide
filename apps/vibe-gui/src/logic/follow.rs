//! Follow mode: the center pane tracks the file the agent is writing.
//!
//! One [`Follow`] per session, kept by the workspace only while the app
//! runs: every session starts [`FollowState::Off`] and nothing is
//! persisted. Pure and unit tested; the workspace feeds it the session
//! updates and the clock, and opens what it says.

/// Whether a session's center pane follows the agent's edits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FollowState {
    /// Never moves on its own (every session starts here).
    #[default]
    Off,
    /// Jumps to each file the agent writes.
    On,
    /// The user looked elsewhere (another tab, a scroll): waits for the
    /// toggle to resume.
    Paused,
}

impl FollowState {
    /// The toggle's next state: Off → On, On → Off, Paused → On (resume).
    pub fn toggled(self) -> Self {
        match self {
            FollowState::Off | FollowState::Paused => FollowState::On,
            FollowState::On => FollowState::Off,
        }
    }

    /// The toggle's tooltip.
    pub fn tooltip(self) -> &'static str {
        match self {
            FollowState::Off => "Follow the agent's edits",
            FollowState::On => "Following the agent's edits (click to stop)",
            FollowState::Paused => "Follow paused: click to resume",
        }
    }

    /// Text next to the toggle's eye, if any.
    pub fn label(self) -> Option<&'static str> {
        match self {
            FollowState::Paused => Some("Paused"),
            FollowState::Off | FollowState::On => None,
        }
    }
}

/// One session's follow state.
#[derive(Debug, Clone, Default)]
pub struct Follow {
    state: FollowState,
}

impl Follow {
    pub fn state(&self) -> FollowState {
        self.state
    }

    /// The toggle (button or command): see [`FollowState::toggled`].
    pub fn toggle(&mut self) -> FollowState {
        self.state = self.state.toggled();
        self.state
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_off_and_toggles() {
        let mut f = Follow::default();
        assert_eq!(f.state(), FollowState::Off, "every session starts off");
        assert_eq!(f.toggle(), FollowState::On);
        assert_eq!(f.toggle(), FollowState::Off);
        assert_eq!(FollowState::Paused.toggled(), FollowState::On, "resume");
        assert_eq!(FollowState::Paused.label(), Some("Paused"));
        assert_eq!(FollowState::On.label(), None);
    }
}
