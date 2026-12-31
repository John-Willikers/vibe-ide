//! App commands as gpui actions, and the key bindings built from the
//! default keymap plus the user's overrides ([`crate::logic::keymap`]).
//!
//! The handlers live on the app shell's root ([`crate::app::VibeApp`]), so
//! a binding works wherever focus is in the window; the command palette
//! runs the same handlers directly.
//!
//! [`apply`] rebuilds the keymap: our bindings are removed and re-added
//! after everyone else's (gpui-component's text inputs, the terminal's
//! unbinds), so a change in the settings applies right away.
//!
//! Reserved keys: inside a focused terminal only [`Scope::Global`]
//! bindings fire (by default Ctrl+Shift+P, Ctrl+Shift+O and Ctrl+Shift+J;
//! Cmd chords on macOS); every other key, Ctrl+P and Ctrl+, included,
//! goes to the program. See [`crate::logic::keymap`].

use std::collections::BTreeMap;
use std::rc::Rc;

use gpui::{Action, App, KeyBinding, KeyBindingContextPredicate, actions};

use crate::logic::keymap::{self, Chord, Command, Os};

actions!(
    vibe,
    [
        /// Show the command palette.
        CommandPalette,
        /// Fuzzy-find a file of the current scope.
        OpenFile,
        /// The file finder, also from a focused terminal.
        OpenFileAnywhere,
        OpenSettings,
        /// Settings, also from a focused terminal (macOS: Cmd+,).
        OpenSettingsAnywhere,
        /// Show or hide the explorer sidebar.
        ToggleExplorer,
        NewSession,
        NewSessionWithOptions,
        SwitchToConsole,
        SwitchToChat,
        GoToSession,
        OpenProject,
        BackToProjects,
        FocusTerminal,
        ToggleDiffLayout,
        Merge,
        RestartSession,
        StopSession,
        StartRun,
        StopRun,
        ToggleRunView,
        EndSession,
        SwitchHost,
        Reconnect,
        VoiceSettings,
        /// Ask the server for a newer build of the app now.
        CheckForUpdates,
        /// Write the open file.
        SaveFile,
        /// The editor's selection to the session's chat (or its agent's console).
        SendToChat,
        /// The editor's selection pasted into the session's console.
        SendToConsole,
        NewFile,
        NewFolder,
        ExplorerShowMaster,
        ExplorerFollowSession,
        /// Follow mode on / off (or resume) for the selected session.
        ToggleFollow,
        /// Pick a theme, previewed while moving through the list.
        SwitchTheme,
        /// The project's Plan tab (issue planner).
        ShowPlan,
        /// The Plan tab's New idea dialog.
        NewIdea,
        /// The project's open GitHub issues.
        ShowIssues,
        /// The project's GitHub Actions runs.
        ShowActions,
        /// A GitHub repository for a project without one.
        CreateGitHubRepo,
        /// Move the open project to another folder or drive.
        MoveProject,
        /// Check the open project's repo for crash damage and repair it.
        RepairRepo,
        /// Bring back the open project's lost sessions.
        RecoverSessions,
        /// The Send feedback view (an issue on the Vibe IDE repository).
        SendFeedback,
        /// The Dev Drive wizard ([`crate::dev_drive_dialog`]): dispatch it
        /// from anywhere to open it (native Windows hosts only).
        SetUpDevDrive
    ]
);

/// The gpui action of `cmd`.
pub fn action(cmd: Command) -> Box<dyn Action> {
    match cmd {
        Command::CommandPalette => Box::new(CommandPalette),
        Command::OpenFile => Box::new(OpenFile),
        Command::OpenFileAnywhere => Box::new(OpenFileAnywhere),
        Command::OpenSettings => Box::new(OpenSettings),
        Command::OpenSettingsAnywhere => Box::new(OpenSettingsAnywhere),
        Command::ToggleChatView => Box::new(crate::chat::ToggleChatView),
        Command::ToggleExplorer => Box::new(ToggleExplorer),
        Command::NewSession => Box::new(NewSession),
        Command::NewSessionWithOptions => Box::new(NewSessionWithOptions),
        Command::SwitchToConsole => Box::new(SwitchToConsole),
        Command::SwitchToChat => Box::new(SwitchToChat),
        Command::GoToSession => Box::new(GoToSession),
        Command::OpenProject => Box::new(OpenProject),
        Command::BackToProjects => Box::new(BackToProjects),
        Command::FocusTerminal => Box::new(FocusTerminal),
        Command::ToggleDiffLayout => Box::new(ToggleDiffLayout),
        Command::Merge => Box::new(Merge),
        Command::RestartSession => Box::new(RestartSession),
        Command::StopSession => Box::new(StopSession),
        Command::StartRun => Box::new(StartRun),
        Command::StopRun => Box::new(StopRun),
        Command::ToggleRunView => Box::new(ToggleRunView),
        Command::EndSession => Box::new(EndSession),
        Command::SwitchHost => Box::new(SwitchHost),
        Command::Reconnect => Box::new(Reconnect),
        Command::VoiceSettings => Box::new(VoiceSettings),
        Command::CheckForUpdates => Box::new(CheckForUpdates),
        Command::SaveFile => Box::new(SaveFile),
        Command::SendToChat => Box::new(SendToChat),
        Command::SendToConsole => Box::new(SendToConsole),
        Command::NewFile => Box::new(NewFile),
        Command::NewFolder => Box::new(NewFolder),
        Command::ExplorerShowMaster => Box::new(ExplorerShowMaster),
        Command::ExplorerFollowSession => Box::new(ExplorerFollowSession),
        Command::ToggleFollow => Box::new(ToggleFollow),
        Command::ToggleVoice => Box::new(crate::chat::ToggleVoice),
        Command::SwitchTheme => Box::new(SwitchTheme),
        Command::ShowPlan => Box::new(ShowPlan),
        Command::NewIdea => Box::new(NewIdea),
        Command::ShowIssues => Box::new(ShowIssues),
        Command::ShowActions => Box::new(ShowActions),
        Command::CreateGitHubRepo => Box::new(CreateGitHubRepo),
        Command::MoveProject => Box::new(MoveProject),
        Command::RepairRepo => Box::new(RepairRepo),
        Command::RecoverSessions => Box::new(RecoverSessions),
        Command::SendFeedback => Box::new(SendFeedback),
        Command::SetUpDevDrive => Box::new(SetUpDevDrive),
    }
}

/// The command an action stands for.
pub fn command_of(a: &dyn Action) -> Option<Command> {
    Command::ALL
        .iter()
        .copied()
        .find(|c| action(*c).name() == a.name())
}

/// gpui key bindings for the effective keymap.
fn bindings(overrides: &BTreeMap<String, String>, cx: &App) -> Vec<KeyBinding> {
    keymap::effective(Os::current(), overrides)
        .into_iter()
        .filter_map(|(cmd, chord)| {
            let chord = chord?;
            let predicate = cmd
                .scope()
                .context()
                .and_then(|c| KeyBindingContextPredicate::parse(c).ok())
                .map(Rc::new);
            KeyBinding::load(&chord.to_gpui(), action(cmd), predicate, false, None, cx)
                .inspect_err(|e| log::warn!("key binding {chord} for {}: {e}", cmd.id()))
                .ok()
        })
        .collect()
}

/// Rebuild our key bindings from `overrides` (the settings'
/// `keybindings`), keeping every other binding as it was.
pub fn apply(overrides: &BTreeMap<String, String>, cx: &mut App) {
    let ours = bindings(overrides, cx);
    let keymap = cx.key_bindings();
    let others: Vec<KeyBinding> = keymap
        .borrow()
        .bindings()
        .filter(|b| command_of(b.action()).is_none())
        .cloned()
        .collect();
    cx.clear_key_bindings();
    cx.bind_keys(others);
    cx.bind_keys(ours);
}

/// The chord bound to `cmd` per the current settings.
pub fn chord(cmd: Command, cx: &App) -> Option<Chord> {
    keymap::chord_for(
        cmd,
        Os::current(),
        &crate::app_settings::get(cx).keybindings,
    )
}

/// "Ctrl+Shift+P" (or "⇧⌘P") for `cmd`, if bound (else its twin's).
pub fn chord_label(cmd: Command, cx: &App) -> Option<String> {
    chord(cmd, cx)
        .or_else(|| cmd.twin().and_then(|t| chord(t, cx)))
        .map(|c| c.display(Os::current()))
}

/// Every chord that runs `cmd` (its own, then its twin's), for the palette:
/// "Ctrl+P · Ctrl+Shift+O".
pub fn all_chords_label(cmd: Command, cx: &App) -> Option<String> {
    let keys: Vec<String> = std::iter::once(cmd)
        .chain(cmd.twin())
        .filter_map(|c| chord(c, cx))
        .map(|c| c.display(Os::current()))
        .collect();
    (!keys.is_empty()).then(|| keys.join(" · "))
}

/// "Ctrl+Shift+J" style suffix for tooltips: " (Ctrl+Shift+J)" or "".
pub fn hint(cmd: Command, cx: &App) -> String {
    chord_label(cmd, cx).map_or_else(String::new, |k| format!(" ({k})"))
}
