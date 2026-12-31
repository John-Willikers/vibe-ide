//! The app's commands and their key bindings, GUI-free.
//!
//! - [`Command`]: every app-level command (palette entries and shortcuts),
//!   with its label, category, where its binding applies ([`Scope`]) and
//!   its default chord per platform (Ctrl on Windows/Linux, Cmd on macOS).
//! - [`Chord`]: one keystroke ("ctrl-shift-p"), parsed from gpui's syntax
//!   (or "Ctrl+Shift+P") and shown per platform ("Ctrl+Shift+P", "⇧⌘P").
//! - [`effective`]: defaults plus the user's overrides from the settings
//!   (`keybindings`: command id → chord, `""` = unbound); [`conflicts`].
//!
//! Terminal keys: a focused terminal sends every key to the program,
//! except the bindings of [`Scope::Global`] commands, which the app keeps.
//! Their defaults are keys programs don't use (Ctrl+Shift+P, Ctrl+Shift+O,
//! Ctrl+Shift+J; Cmd chords on macOS): no default takes a readline key
//! such as Ctrl+P (history). [`Scope::App`] bindings (Ctrl+P, Ctrl+B,
//! Ctrl+,) don't apply inside a terminal. A user may still bind a global
//! command to a terminal key; [`terminal_lost`] lists those.

use std::collections::BTreeMap;
use std::fmt;

/// Platform flavor for default bindings and key labels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    Mac,
    /// Windows and Linux.
    Other,
}

impl Os {
    pub fn current() -> Self {
        if cfg!(target_os = "macos") {
            Os::Mac
        } else {
            Os::Other
        }
    }
}

/// Where a command's binding is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// Everywhere, including a focused terminal (the reserved keys).
    Global,
    /// Everywhere except a focused terminal (whose keys go to the program).
    App,
    /// In a composer (or the chat view around one).
    Chat,
    /// In the file editor only.
    Editor,
}

impl Scope {
    /// The gpui key context predicate of bindings in this scope.
    pub fn context(self) -> Option<&'static str> {
        match self {
            Scope::Global => None,
            Scope::App => Some("!VibeTerminal"),
            Scope::Chat => Some("ChatView || Composer"),
            Scope::Editor => Some("VibeEditor"),
        }
    }
}

macro_rules! commands {
    ($( $(#[$doc:meta])* $v:ident = $label:literal, $cat:literal, $scope:ident, $other:literal, $mac:literal, $palette:literal; )*) => {
        /// An app command: a palette entry and/or a key binding.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum Command { $( $(#[$doc])* $v, )* }

        impl Command {
            /// Every command, in display order.
            pub const ALL: &'static [Command] = &[ $( Command::$v, )* ];

            /// Stable id: the settings key and the gpui action name.
            pub fn id(self) -> &'static str {
                match self { $( Command::$v => stringify!($v), )* }
            }

            pub fn label(self) -> &'static str {
                match self { $( Command::$v => $label, )* }
            }

            /// Settings and palette grouping.
            pub fn category(self) -> &'static str {
                match self { $( Command::$v => $cat, )* }
            }

            pub fn scope(self) -> Scope {
                match self { $( Command::$v => Scope::$scope, )* }
            }

            /// Default chord in gpui syntax; `""`: unbound by default.
            pub fn default_keys(self, os: Os) -> &'static str {
                match (self, os) {
                    $( (Command::$v, Os::Mac) => $mac, (Command::$v, Os::Other) => $other, )*
                }
            }

            /// Listed in the command palette.
            pub fn in_palette(self) -> bool {
                match self { $( Command::$v => $palette, )* }
            }
        }
    };
}

commands! {
    CommandPalette = "Show all commands", "General", Global, "ctrl-shift-p", "cmd-shift-p", false;
    OpenFile = "Open file…", "Go", App, "ctrl-p", "", true;
    /// The file finder from anywhere, a focused terminal included.
    OpenFileAnywhere = "Open file… (also from a terminal)", "Go", Global, "ctrl-shift-o", "cmd-p", false;
    OpenSettings = "Open settings", "General", App, "ctrl-,", "", true;
    /// Settings from anywhere (macOS: Cmd+,).
    OpenSettingsAnywhere = "Open settings (also from a terminal)", "General", Global, "", "cmd-,", false;
    ToggleChatView = "Switch Console ⇄ Chat", "Session", Global, "ctrl-shift-j", "cmd-shift-j", true;
    ToggleExplorer = "Toggle explorer", "View", App, "ctrl-b", "cmd-b", true;
    NewSession = "New session", "Session", App, "ctrl-shift-t", "cmd-t", true;
    NewSessionWithOptions = "New session with options…", "Session", App, "", "", true;
    SwitchToConsole = "Switch to Console", "Session", App, "", "", true;
    SwitchToChat = "Switch to Chat", "Session", App, "", "", true;
    GoToSession = "Go to session…", "Go", App, "", "", true;
    OpenProject = "Open project…", "Go", App, "ctrl-o", "cmd-o", true;
    BackToProjects = "Back to projects", "Go", App, "", "", true;
    FocusTerminal = "Focus terminal", "View", App, "ctrl-`", "ctrl-`", true;
    ToggleDiffLayout = "Toggle diff layout (split / unified)", "View", App, "", "", true;
    Merge = "Merge…", "Session", App, "", "", true;
    RestartSession = "Restart session", "Session", App, "", "", true;
    StopSession = "Stop session", "Session", App, "", "", true;
    /// Build and run the session's selected run target (.vibe/run.toml).
    StartRun = "Run: build and run", "Session", App, "f5", "f5", true;
    StopRun = "Run: stop", "Session", App, "shift-f5", "shift-f5", true;
    ToggleRunView = "Run: show / hide the Run view", "Session", App, "", "", true;
    EndSession = "End session…", "Session", App, "", "", true;
    SwitchHost = "Switch host…", "Connection", App, "", "", true;
    Reconnect = "Reconnect", "Connection", App, "", "", true;
    VoiceSettings = "Voice settings…", "General", App, "", "", true;
    CheckForUpdates = "Check for updates", "General", App, "", "", true;
    SaveFile = "Save file", "File", Editor, "ctrl-s", "cmd-s", true;
    /// The editor's selection (with its path and lines) to the session's agent.
    SendToChat = "Send selection to chat", "File", Editor, "ctrl-l", "cmd-l", true;
    /// The editor's selection pasted raw into the session's console.
    SendToConsole = "Send selection to console", "File", Editor, "ctrl-shift-l", "cmd-shift-l", true;
    NewFile = "New file…", "File", App, "", "", true;
    NewFolder = "New folder…", "File", App, "", "", true;
    ExplorerShowMaster = "Explorer: show the main checkout (master)", "View", App, "", "", true;
    ExplorerFollowSession = "Explorer: follow the selected session", "View", App, "", "", true;
    /// Follow mode: the center pane jumps to each file the agent writes.
    ToggleFollow = "Follow the agent's edits (on / off)", "View", App, "ctrl-alt-f", "cmd-alt-f", true;
    ToggleVoice = "Start / stop voice input", "Chat", Chat, "ctrl-shift-space", "ctrl-shift-space", false;
    SwitchTheme = "Theme: Switch…", "General", App, "", "", true;
    /// The project's Plan tab (issue planner); again: back to the sessions.
    ShowPlan = "Plan: open the Plan tab", "View", App, "", "", true;
    /// The Plan tab's New idea dialog (text, pictures, files, dictation).
    NewIdea = "Plan: new idea", "View", App, "ctrl-alt-i", "cmd-alt-i", true;
    /// The project's open GitHub issues.
    ShowIssues = "Issues: open the issue list", "View", App, "", "", true;
    /// The project's GitHub Actions runs.
    ShowActions = "Actions: open the GitHub Actions runs", "View", App, "", "", true;
    /// A GitHub repository for a project without a GitHub remote.
    CreateGitHubRepo = "GitHub: create a repo for this project", "General", App, "", "", true;
    /// Copy the open project to another folder or drive (same id).
    MoveProject = "Move project to…", "General", App, "", "", true;
    /// Check the open project's repo for crash damage and repair it.
    RepairRepo = "Git: check & repair this project's repo…", "General", App, "", "", true;
    /// The project's sessions vibed lost track of, to bring back.
    RecoverSessions = "Recover lost sessions…", "General", App, "", "", true;
    /// Talk a bug, a feature request or feedback through with Claude and
    /// file it as an issue on the Vibe IDE repository.
    SendFeedback = "Send feedback…", "General", App, "", "", true;
    /// The Dev Drive wizard (native Windows hosts only).
    SetUpDevDrive = "Dev Drive: set up a Dev Drive (Windows)…", "General", App, "", "", true;
}

/// Category display order.
pub const CATEGORIES: &[&str] = &[
    "General",
    "Go",
    "File",
    "Session",
    "View",
    "Connection",
    "Chat",
];

/// Commands grouped by category (in [`CATEGORIES`] order), keeping their
/// order within a category.
pub fn by_category(bindings: &[(Command, Option<Chord>)]) -> Vec<(Command, Option<Chord>)> {
    let rank = |c: &Command| {
        CATEGORIES
            .iter()
            .position(|x| *x == c.category())
            .unwrap_or(CATEGORIES.len())
    };
    let mut out = bindings.to_vec();
    out.sort_by_key(|(c, _)| rank(c));
    out
}

impl Command {
    pub fn from_id(id: &str) -> Option<Command> {
        Command::ALL.iter().copied().find(|c| c.id() == id)
    }

    /// The command this one runs (the "also from a terminal" variants run
    /// their App-scoped twin).
    pub fn canonical(self) -> Command {
        match self {
            Command::OpenFileAnywhere => Command::OpenFile,
            Command::OpenSettingsAnywhere => Command::OpenSettings,
            c => c,
        }
    }

    /// The other binding of the same command, if any.
    pub fn twin(self) -> Option<Command> {
        match self {
            Command::OpenFile => Some(Command::OpenFileAnywhere),
            Command::OpenFileAnywhere => Some(Command::OpenFile),
            Command::OpenSettings => Some(Command::OpenSettingsAnywhere),
            Command::OpenSettingsAnywhere => Some(Command::OpenSettings),
            _ => None,
        }
    }

    pub fn default_chord(self, os: Os) -> Option<Chord> {
        Chord::parse(self.default_keys(os)).ok()
    }
}

/// One keystroke: modifiers plus a key in gpui's naming ("p", ",",
/// "space", "f5", "up").
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct Chord {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    /// Cmd on macOS, Super/Win elsewhere.
    pub cmd: bool,
    pub key: String,
}

/// Why a chord string didn't parse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChordError {
    Empty,
    /// Only modifiers ("ctrl-shift").
    NoKey,
    UnknownKey(String),
    /// More than one keystroke ("ctrl-k ctrl-s"): not supported.
    Sequence,
}

impl fmt::Display for ChordError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ChordError::Empty => write!(f, "empty key binding"),
            ChordError::NoKey => write!(f, "a key is missing (only modifiers)"),
            ChordError::UnknownKey(k) => write!(f, "unknown key \"{k}\""),
            ChordError::Sequence => write!(f, "key sequences are not supported"),
        }
    }
}

const NAMED_KEYS: &[&str] = &[
    "enter",
    "escape",
    "tab",
    "space",
    "backspace",
    "delete",
    "insert",
    "up",
    "down",
    "left",
    "right",
    "home",
    "end",
    "pageup",
    "pagedown",
];

fn known_key(key: &str) -> bool {
    let mut chars = key.chars();
    let single = matches!((chars.next(), chars.next()), (Some(c), None) if !c.is_whitespace() && !c.is_control());
    single
        || NAMED_KEYS.contains(&key)
        || key
            .strip_prefix('f')
            .and_then(|n| n.parse::<u8>().ok())
            .is_some_and(|n| (1..=24).contains(&n))
}

fn key_alias(key: &str) -> &str {
    match key {
        "esc" => "escape",
        "return" => "enter",
        "del" => "delete",
        "pgup" => "pageup",
        "pgdn" => "pagedown",
        "arrowup" => "up",
        "arrowdown" => "down",
        "arrowleft" => "left",
        "arrowright" => "right",
        k => k,
    }
}

impl Chord {
    /// Parse "ctrl-shift-p" (gpui) or "Ctrl+Shift+P" (display); modifier
    /// names: ctrl/control, alt/option, shift, cmd/super/win/meta.
    pub fn parse(s: &str) -> Result<Chord, ChordError> {
        let s = s.trim();
        if s.is_empty() {
            return Err(ChordError::Empty);
        }
        if s.split_whitespace().nth(1).is_some() {
            return Err(ChordError::Sequence);
        }
        let mut c = Chord::default();
        let mut rest = s;
        loop {
            let lower = rest.to_ascii_lowercase();
            let mut stripped = false;
            for (name, flag) in [
                ("ctrl", 0),
                ("control", 0),
                ("alt", 1),
                ("option", 1),
                ("shift", 2),
                ("cmd", 3),
                ("super", 3),
                ("win", 3),
                ("meta", 3),
                ("platform", 3),
            ] {
                for sep in ['-', '+'] {
                    let prefix = format!("{name}{sep}");
                    if lower.starts_with(&prefix) && lower.len() > prefix.len() {
                        match flag {
                            0 => c.ctrl = true,
                            1 => c.alt = true,
                            2 => c.shift = true,
                            _ => c.cmd = true,
                        }
                        rest = &rest[prefix.len()..];
                        stripped = true;
                        break;
                    }
                }
                if stripped {
                    break;
                }
            }
            if !stripped {
                break;
            }
        }
        let key = rest.to_lowercase();
        if matches!(
            key.as_str(),
            "ctrl" | "control" | "alt" | "option" | "shift" | "cmd" | "super" | "win" | "meta"
        ) {
            return Err(ChordError::NoKey);
        }
        let key = key_alias(&key).to_string();
        if !known_key(&key) {
            return Err(ChordError::UnknownKey(key));
        }
        c.key = key;
        Ok(c)
    }

    /// gpui keystroke syntax, modifiers in a fixed order.
    pub fn to_gpui(&self) -> String {
        let mut s = String::new();
        for (on, name) in [
            (self.ctrl, "ctrl-"),
            (self.alt, "alt-"),
            (self.shift, "shift-"),
            (self.cmd, "cmd-"),
        ] {
            if on {
                s.push_str(name);
            }
        }
        s.push_str(&self.key);
        s
    }

    fn key_label(&self, os: Os) -> String {
        match self.key.as_str() {
            "space" => "Space".into(),
            "escape" => "Esc".into(),
            "enter" => if os == Os::Mac { "↩" } else { "Enter" }.into(),
            "backspace" => if os == Os::Mac { "⌫" } else { "Backspace" }.into(),
            "delete" => if os == Os::Mac { "⌦" } else { "Delete" }.into(),
            "tab" => "Tab".into(),
            "up" => "↑".into(),
            "down" => "↓".into(),
            "left" => "←".into(),
            "right" => "→".into(),
            "pageup" => "PgUp".into(),
            "pagedown" => "PgDn".into(),
            "home" => "Home".into(),
            "end" => "End".into(),
            "insert" => "Insert".into(),
            k if k.len() > 1 && k.starts_with('f') => k.to_uppercase(),
            k => k.to_uppercase(),
        }
    }

    /// "Ctrl+Shift+P" (Windows/Linux) or "⇧⌘P" (macOS).
    pub fn display(&self, os: Os) -> String {
        let key = self.key_label(os);
        match os {
            Os::Mac => {
                let mut s = String::new();
                for (on, sym) in [
                    (self.ctrl, "⌃"),
                    (self.alt, "⌥"),
                    (self.shift, "⇧"),
                    (self.cmd, "⌘"),
                ] {
                    if on {
                        s.push_str(sym);
                    }
                }
                s + &key
            }
            Os::Other => {
                let mut parts: Vec<&str> = Vec::new();
                for (on, name) in [
                    (self.ctrl, "Ctrl"),
                    (self.alt, "Alt"),
                    (self.shift, "Shift"),
                    (self.cmd, "Super"),
                ] {
                    if on {
                        parts.push(name);
                    }
                }
                let mut s = parts.join("+");
                if !s.is_empty() {
                    s.push('+');
                }
                s + &key
            }
        }
    }

    /// Fine as an app shortcut: needs Ctrl, Alt or Cmd, except F-keys
    /// (a bare letter would make it impossible to type that letter).
    pub fn check_shortcut(&self) -> Result<(), &'static str> {
        let fkey = self.key.len() > 1 && self.key.starts_with('f');
        if self.ctrl || self.alt || self.cmd || fkey {
            Ok(())
        } else {
            Err("Use Ctrl, Alt or Cmd with the key (or an F-key)")
        }
    }

    /// A key terminal programs commonly use that this chord takes from
    /// them when bound globally: Ctrl/Alt + a character (^P, ^R, Alt+B…).
    pub fn is_terminal_key(&self) -> bool {
        let single = self.key.chars().count() == 1;
        (self.ctrl || self.alt) && !self.cmd && !self.shift && (single || self.key == "space")
    }
}

impl fmt::Display for Chord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_gpui())
    }
}

/// Each command with its chord: the user's override (`""` unbinds; an
/// invalid one is ignored) or the default.
pub fn effective(os: Os, overrides: &BTreeMap<String, String>) -> Vec<(Command, Option<Chord>)> {
    Command::ALL
        .iter()
        .map(|&cmd| {
            let chord = match overrides.get(cmd.id()) {
                Some(s) if s.trim().is_empty() => None,
                Some(s) => Chord::parse(s).ok().or_else(|| cmd.default_chord(os)),
                None => cmd.default_chord(os),
            };
            (cmd, chord)
        })
        .collect()
}

/// The chord bound to `cmd` (see [`effective`]).
pub fn chord_for(cmd: Command, os: Os, overrides: &BTreeMap<String, String>) -> Option<Chord> {
    match overrides.get(cmd.id()) {
        Some(s) if s.trim().is_empty() => None,
        Some(s) => Chord::parse(s).ok().or_else(|| cmd.default_chord(os)),
        None => cmd.default_chord(os),
    }
}

/// Record `chord` for `cmd` (`None`: unbound). Back to the default drops
/// the override, so later default changes reach the user.
pub fn set_override(
    overrides: &mut BTreeMap<String, String>,
    cmd: Command,
    chord: Option<&Chord>,
    os: Os,
) {
    if chord.cloned() == cmd.default_chord(os) {
        overrides.remove(cmd.id());
    } else {
        overrides.insert(
            cmd.id().to_string(),
            chord.map(Chord::to_gpui).unwrap_or_default(),
        );
    }
}

/// Commands sharing a chord with another command: for each, the others.
pub fn conflicts(bindings: &[(Command, Option<Chord>)]) -> BTreeMap<Command, Vec<Command>> {
    let mut out: BTreeMap<Command, Vec<Command>> = BTreeMap::new();
    for (i, (a, ca)) in bindings.iter().enumerate() {
        let Some(ca) = ca else { continue };
        for (b, cb) in bindings.iter().skip(i + 1) {
            if cb.as_ref() == Some(ca) {
                out.entry(*a).or_default().push(*b);
                out.entry(*b).or_default().push(*a);
            }
        }
    }
    out
}

/// The chords a focused terminal leaves to the app (global commands).
pub fn terminal_reserved(bindings: &[(Command, Option<Chord>)]) -> Vec<(Command, Chord)> {
    bindings
        .iter()
        .filter(|(c, _)| c.scope() == Scope::Global)
        .filter_map(|(c, k)| k.clone().map(|k| (*c, k)))
        .collect()
}

/// Terminal keys programs genuinely lose: global chords that pass
/// [`Chord::is_terminal_key`] (only when the user binds one).
pub fn terminal_lost(bindings: &[(Command, Option<Chord>)]) -> Vec<(Command, Chord)> {
    terminal_reserved(bindings)
        .into_iter()
        .filter(|(_, k)| k.is_terminal_key())
        .collect()
}

/// What a key pressed while recording a shortcut does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Capture {
    /// Not a key of its own (a modifier): keep waiting.
    Ignore,
    /// Plain Escape: stop recording, nothing changes.
    Cancel,
    /// Not usable as a shortcut; keep waiting.
    Reject(String),
    Accept(Chord),
}

/// Decide what the recorder does with `chord` (gpui key names; the
/// modifier keys alone are "shift", "control", "alt", "platform",
/// "function").
pub fn capture(chord: Chord, os: Os) -> Capture {
    if matches!(
        chord.key.as_str(),
        "shift" | "control" | "alt" | "platform" | "function"
    ) {
        return Capture::Ignore;
    }
    let plain = !(chord.ctrl || chord.alt || chord.shift || chord.cmd);
    if plain && chord.key == "escape" {
        return Capture::Cancel;
    }
    if !known_key(&chord.key) {
        return Capture::Reject(format!("\"{}\" can't be bound", chord.key));
    }
    match chord.check_shortcut() {
        Ok(()) => Capture::Accept(chord),
        Err(e) => Capture::Reject(format!("{}: {e}.", chord.display(os))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ch(s: &str) -> Chord {
        Chord::parse(s).unwrap()
    }

    #[test]
    fn parses_gpui_and_display_syntax() {
        let c = ch("ctrl-shift-p");
        assert!(c.ctrl && c.shift && !c.alt && !c.cmd);
        assert_eq!(c.key, "p");
        assert_eq!(ch("Ctrl+Shift+P"), c);
        assert_eq!(ch("shift-ctrl-p"), c, "modifier order doesn't matter");
        assert_eq!(ch("ctrl-,").key, ",");
        assert_eq!(ch("ctrl--").key, "-");
        assert_eq!(ch("ctrl-+").key, "+");
        assert_eq!(ch("cmd-`").key, "`");
        assert!(ch("super-k").cmd && ch("win-k").cmd);
        assert_eq!(ch("Ctrl+Esc").key, "escape");
        assert_eq!(ch("alt-F5").key, "f5");
        assert_eq!(ch("ctrl-shift-space").key, "space");
    }

    #[test]
    fn rejects_bad_chords() {
        assert_eq!(Chord::parse(""), Err(ChordError::Empty));
        assert_eq!(Chord::parse("ctrl-shift"), Err(ChordError::NoKey));
        assert_eq!(Chord::parse("ctrl-k ctrl-s"), Err(ChordError::Sequence));
        assert!(matches!(
            Chord::parse("ctrl-banana"),
            Err(ChordError::UnknownKey(_))
        ));
        assert!(Chord::parse("f25").is_err());
    }

    #[test]
    fn formats_round_trip_and_display() {
        for s in [
            "ctrl-shift-p",
            "cmd-,",
            "alt-shift-cmd-f12",
            "ctrl-`",
            "ctrl-shift-space",
        ] {
            assert_eq!(ch(s).to_gpui(), s);
            assert_eq!(ch(&ch(s).display(Os::Other)), ch(s), "{s}");
        }
        assert_eq!(ch("ctrl-shift-p").display(Os::Other), "Ctrl+Shift+P");
        assert_eq!(ch("cmd-shift-p").display(Os::Mac), "⇧⌘P");
        assert_eq!(ch("ctrl-,").display(Os::Other), "Ctrl+,");
        assert_eq!(ch("ctrl-alt-up").display(Os::Mac), "⌃⌥↑");
        assert_eq!(ch("f5").display(Os::Other), "F5");
        assert_eq!(ch("ctrl-escape").display(Os::Other), "Ctrl+Esc");
    }

    #[test]
    fn defaults_per_platform() {
        let pal = Command::CommandPalette;
        assert_eq!(pal.default_chord(Os::Other), Some(ch("ctrl-shift-p")));
        assert_eq!(pal.default_chord(Os::Mac), Some(ch("cmd-shift-p")));
        assert_eq!(
            Command::OpenSettings.default_chord(Os::Other),
            Some(ch("ctrl-,"))
        );
        assert_eq!(Command::Merge.default_chord(Os::Other), None);
        // Every default parses, and no two defaults collide.
        for os in [Os::Mac, Os::Other] {
            for c in Command::ALL {
                let k = c.default_keys(os);
                assert!(k.is_empty() || Chord::parse(k).is_ok(), "{c:?} {k}");
            }
            let eff = effective(os, &BTreeMap::new());
            assert!(conflicts(&eff).is_empty(), "{os:?}: {:?}", conflicts(&eff));
        }
    }

    #[test]
    fn ids_are_unique_and_round_trip() {
        let mut ids: Vec<&str> = Command::ALL.iter().map(|c| c.id()).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), Command::ALL.len());
        for c in Command::ALL {
            assert_eq!(Command::from_id(c.id()), Some(*c));
        }
        assert_eq!(Command::from_id("Nope"), None);
    }

    #[test]
    fn overrides_apply_and_unbind() {
        let mut o = BTreeMap::new();
        o.insert("ToggleExplorer".to_string(), "ctrl-shift-b".to_string());
        o.insert("OpenFile".to_string(), String::new());
        o.insert("OpenSettings".to_string(), "ctrl-nonsense".to_string());
        o.insert("NotACommand".to_string(), "ctrl-q".to_string());
        let eff = effective(Os::Other, &o);
        let get = |c: Command| eff.iter().find(|(x, _)| *x == c).unwrap().1.clone();
        assert_eq!(get(Command::ToggleExplorer), Some(ch("ctrl-shift-b")));
        assert_eq!(get(Command::OpenFile), None);
        // Invalid: the default stays.
        assert_eq!(get(Command::OpenSettings), Some(ch("ctrl-,")));
        assert_eq!(
            chord_for(Command::ToggleExplorer, Os::Other, &o),
            Some(ch("ctrl-shift-b"))
        );
    }

    #[test]
    fn set_override_drops_defaults() {
        let mut o = BTreeMap::new();
        let os = Os::Other;
        set_override(&mut o, Command::ToggleExplorer, Some(&ch("alt-e")), os);
        assert_eq!(o["ToggleExplorer"], "alt-e");
        set_override(&mut o, Command::ToggleExplorer, Some(&ch("ctrl-b")), os);
        assert!(!o.contains_key("ToggleExplorer"), "back to the default");
        set_override(&mut o, Command::OpenFile, None, os);
        assert_eq!(o["OpenFile"], "");
        // Unbinding a command that has no default is the default.
        set_override(&mut o, Command::Merge, None, os);
        assert!(!o.contains_key("Merge"));
    }

    #[test]
    fn conflicts_are_flagged_both_ways() {
        let mut o = BTreeMap::new();
        o.insert("Merge".to_string(), "ctrl-b".to_string());
        o.insert("Reconnect".to_string(), "ctrl-b".to_string());
        let c = conflicts(&effective(Os::Other, &o));
        assert_eq!(
            c[&Command::ToggleExplorer],
            [Command::Merge, Command::Reconnect]
        );
        assert_eq!(
            c[&Command::Merge],
            [Command::ToggleExplorer, Command::Reconnect]
        );
        assert!(!c.contains_key(&Command::OpenFile));
    }

    #[test]
    fn reserved_terminal_keys_are_the_global_ones() {
        let eff = effective(Os::Other, &BTreeMap::new());
        let reserved: Vec<String> = terminal_reserved(&eff)
            .iter()
            .map(|(_, k)| k.to_gpui())
            .collect();
        assert_eq!(reserved, ["ctrl-shift-p", "ctrl-shift-o", "ctrl-shift-j"]);
        let mac: Vec<String> = terminal_reserved(&effective(Os::Mac, &BTreeMap::new()))
            .iter()
            .map(|(_, k)| k.to_gpui())
            .collect();
        assert_eq!(mac, ["shift-cmd-p", "cmd-p", "cmd-,", "shift-cmd-j"]);
        // By default the terminal loses nothing; binding a global command
        // to Ctrl+P takes ^P (history) from it.
        assert!(terminal_lost(&eff).is_empty());
        let mut o = BTreeMap::new();
        o.insert("OpenFileAnywhere".to_string(), "ctrl-p".to_string());
        let eff = effective(Os::Other, &o);
        assert_eq!(
            terminal_lost(&eff),
            [(Command::OpenFileAnywhere, ch("ctrl-p"))]
        );
        // Unbinding one hands it back to the terminal.
        o.insert("OpenFileAnywhere".to_string(), String::new());
        assert_eq!(terminal_reserved(&effective(Os::Other, &o)).len(), 2);
        assert_eq!(Scope::App.context(), Some("!VibeTerminal"));
        assert_eq!(Scope::Global.context(), None);
        assert_eq!(Scope::Chat.context(), Some("ChatView || Composer"));
        assert!(gpui::KeyBindingContextPredicate::parse("ChatView || Composer").is_ok());
    }

    /// Global defaults never take a key terminal programs use (readline's
    /// ^P history, ^R search, Alt+B…): on Windows/Linux they're Shift
    /// chords or other keys that fail `is_terminal_key`.
    #[test]
    fn global_defaults_leave_terminal_keys_alone() {
        for os in [Os::Other, Os::Mac] {
            for c in Command::ALL.iter().filter(|c| c.scope() == Scope::Global) {
                if let Some(k) = c.default_chord(os) {
                    assert!(!k.is_terminal_key(), "{c:?} {os:?}: {k}");
                    if os == Os::Other {
                        assert!(k.shift || !k.is_terminal_key(), "{c:?}: {k}");
                    }
                }
            }
        }
        // The readline keys stay App-scoped.
        assert_eq!(Command::OpenFile.scope(), Scope::App);
        assert_eq!(Command::OpenSettings.scope(), Scope::App);
    }

    #[test]
    fn twins_run_the_same_command() {
        assert_eq!(Command::OpenFileAnywhere.canonical(), Command::OpenFile);
        assert_eq!(Command::OpenFile.canonical(), Command::OpenFile);
        for c in Command::ALL {
            if let Some(t) = c.twin() {
                assert_eq!(t.twin(), Some(*c));
                assert_eq!(t.canonical(), c.canonical());
            }
        }
    }

    #[test]
    fn capture_decisions() {
        let os = Os::Other;
        let k = |s: &str| ch(s);
        assert_eq!(capture(k("ctrl-k"), os), Capture::Accept(k("ctrl-k")));
        assert_eq!(capture(k("f5"), os), Capture::Accept(k("f5")));
        assert_eq!(capture(k("escape"), os), Capture::Cancel);
        // Escape with a modifier is a shortcut like any other.
        assert_eq!(
            capture(k("ctrl-escape"), os),
            Capture::Accept(k("ctrl-escape"))
        );
        assert!(matches!(capture(k("k"), os), Capture::Reject(_)));
        assert!(matches!(capture(k("shift-k"), os), Capture::Reject(_)));
        let bare_mod = Chord {
            ctrl: true,
            key: "control".into(),
            ..Default::default()
        };
        assert_eq!(capture(bare_mod, os), Capture::Ignore);
        let weird = Chord {
            ctrl: true,
            key: "audiovolumeup".into(),
            ..Default::default()
        };
        assert!(matches!(capture(weird, os), Capture::Reject(_)));
        if let Capture::Reject(msg) = capture(k("q"), os) {
            assert!(msg.starts_with("Q:"), "{msg}");
        }
    }

    #[test]
    fn shortcut_checks() {
        assert!(ch("ctrl-k").check_shortcut().is_ok());
        assert!(ch("f5").check_shortcut().is_ok());
        assert!(ch("k").check_shortcut().is_err());
        assert!(ch("shift-k").check_shortcut().is_err());
        assert!(ch("ctrl-p").is_terminal_key());
        assert!(ch("alt-b").is_terminal_key());
        assert!(!ch("cmd-p").is_terminal_key());
        assert!(!ch("ctrl-f5").is_terminal_key());
        assert!(!ch("ctrl-shift-p").is_terminal_key());
    }

    #[test]
    fn grouped_by_category() {
        let eff = effective(Os::Other, &BTreeMap::new());
        let cats: Vec<&str> = by_category(&eff)
            .iter()
            .map(|(c, _)| c.category())
            .collect();
        let mut seen: Vec<&str> = cats.clone();
        seen.dedup();
        assert_eq!(seen, CATEGORIES, "each category once, in order");
        assert_eq!(by_category(&eff).len(), Command::ALL.len());
        assert!(
            Command::ALL
                .iter()
                .all(|c| CATEGORIES.contains(&c.category()))
        );
    }
}
