//! Window control on the user's Windows PC: `list_windows` (what's open)
//! and `window(target, action)` (minimize, restore, bring up, maximize),
//! so "minimize Discord", "bring up Vibe IDE" and "put my game down" work
//! by voice. Nothing else: no closing or killing apps, no keystrokes or
//! typing into them, no moving files, no UI automation beyond show, hide
//! and focus. Every action is reversible, so `window` is an everyday
//! write tool (a plain "yeah" is enough), and like the other write tools
//! it only runs in the user's own turn ([`crate::actions::call`]); neither
//! tool is given to background jobs ([`crate::tools::job_registry`]).
//!
//! The OS side is a [`WindowBackend`]: [`win::Win32`] on Windows, a
//! refusal elsewhere ([`Unsupported`]), [`FakeWindows`] in tests. What a
//! target means ([`resolve`], with its aliases and the "the game" rule,
//! [`find_game`]) is plain functions over [`WindowInfo`]s, tested here.

use std::fmt::Write as _;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use vibe_client::jarvis::DebugKind;

use crate::hub::Hub;
use crate::tools::ToolSpec;

#[cfg(windows)]
pub mod win;

pub const LIST_WINDOWS: &str = "list_windows";
pub const WINDOW: &str = "window";

/// What a window tool says away from Windows.
pub const NOT_WINDOWS: &str = "Window control only works on Windows: this Jarvis runs on another \
                               system, so there are no windows here for me to move. Nothing was done.";

/// How a window is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shown {
    Minimized,
    Maximized,
    Normal,
}

/// One top-level app window, as the backend lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowInfo {
    /// The window's handle (an `HWND` as a number).
    pub id: u64,
    pub title: String,
    /// Its process's executable, the full path ("" when Windows won't
    /// say: an elevated process, say).
    pub path: String,
    pub pid: u32,
    pub shown: Shown,
    /// It covers its whole monitor: exclusive or borderless full screen
    /// (for a minimized one, where it comes back to).
    pub fullscreen: bool,
    /// It's the foreground window (the one the user is in).
    pub foreground: bool,
}

impl WindowInfo {
    /// The executable's file name ("Discord.exe"), "" when unknown.
    pub fn exe(&self) -> &str {
        self.path.rsplit(['\\', '/']).next().unwrap_or_default()
    }

    /// [`exe`](Self::exe) lowercase, without `.exe` ("discord").
    pub fn stem(&self) -> String {
        let exe = self.exe().to_lowercase();
        exe.strip_suffix(".exe").map(str::to_string).unwrap_or(exe)
    }

    /// Its state in words.
    pub fn state_text(&self) -> &'static str {
        match (self.shown, self.fullscreen) {
            (Shown::Minimized, _) => "minimized",
            (_, true) => "full screen",
            (Shown::Maximized, _) => "maximized",
            (Shown::Normal, _) => "normal",
        }
    }

    /// The id the tools show and take ("w1a2bp3c4"): the handle and the
    /// process, so a handle Windows reused for another app's window
    /// never names it.
    pub fn key(&self) -> String {
        format!("w{:x}p{:x}", self.id, self.pid)
    }

    /// How it's named in a tool result.
    pub fn describe(&self) -> String {
        let exe = if self.exe().is_empty() {
            "app unknown"
        } else {
            self.exe()
        };
        format!(
            "\"{}\" ({exe}, {}{}, id {})",
            self.title,
            self.state_text(),
            if self.foreground { ", in front" } else { "" },
            self.key()
        )
    }
}

/// What `window` does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Minimize,
    /// Back from minimized (or maximized) to how it was.
    Restore,
    /// Restore, and bring it to the foreground.
    BringUp,
    Maximize,
}

impl Action {
    pub fn parse(s: &str) -> Option<Self> {
        Some(
            match s.trim().to_lowercase().replace([' ', '-'], "_").as_str() {
                "minimize" | "minimise" | "hide" => Self::Minimize,
                "restore" | "unminimize" => Self::Restore,
                "bring_up" | "focus" | "show" | "bring_to_front" => Self::BringUp,
                "maximize" | "maximise" => Self::Maximize,
                _ => return None,
            },
        )
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Minimize => "minimize",
            Self::Restore => "restore",
            Self::BringUp => "bring_up",
            Self::Maximize => "maximize",
        }
    }

    fn done(self) -> &'static str {
        match self {
            Self::Minimize => "Minimized",
            Self::Restore => "Restored",
            Self::BringUp => "Brought up",
            Self::Maximize => "Maximized",
        }
    }
}

/// How an action went, as the backend saw it afterwards.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Done,
    /// `bring_up`: Windows kept it out of the foreground (shown, but not
    /// in front); its taskbar button flashes instead.
    Flashed,
    /// `minimize`: still in front (a full-screen game holding on).
    WontLetGo,
    /// The window is gone (closed since it was listed, or its handle is
    /// another process's now): untouched.
    Gone,
    /// The app isn't responding (`IsHungAppWindow`): untouched.
    Hung,
    /// Nothing changed (an app running as administrator ignores us).
    NoEffect,
}

/// The OS's windows.
pub trait WindowBackend: Send + Sync {
    /// The top-level app windows, the top of the z-order first (the most
    /// recently active first): visible, not tool windows, not cloaked,
    /// not the shell's. Jarvis's own are left out by [`apps`].
    fn list(&self) -> Result<Vec<WindowInfo>, String>;
    /// Do `action` to window `id` of process `pid` and check how it went
    /// (it may wait a moment: call it off the async threads). A window
    /// `id` that isn't `pid`'s any more (closed, the handle reused) is
    /// [`Outcome::Gone`], untouched.
    fn act(&self, id: u64, pid: u32, action: Action) -> Result<Outcome, String>;
}

impl std::fmt::Debug for dyn WindowBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WindowBackend")
    }
}

/// Away from Windows: every call is refused, saying why.
pub struct Unsupported;

impl WindowBackend for Unsupported {
    fn list(&self) -> Result<Vec<WindowInfo>, String> {
        Err(NOT_WINDOWS.into())
    }
    fn act(&self, _id: u64, _pid: u32, _action: Action) -> Result<Outcome, String> {
        Err(NOT_WINDOWS.into())
    }
}

/// This system's windows: Win32 on Windows, [`Unsupported`] elsewhere.
pub fn system() -> Arc<dyn WindowBackend> {
    #[cfg(windows)]
    {
        Arc::new(win::Win32)
    }
    #[cfg(not(windows))]
    {
        Arc::new(Unsupported)
    }
}

/// A pretend desktop for tests: `act` changes the listed state the way
/// Windows would, and records every call.
#[derive(Default)]
pub struct FakeWindows {
    pub windows: Mutex<Vec<WindowInfo>>,
    pub acts: Mutex<Vec<(u64, Action)>>,
    /// Windows that stay in front when minimized (an exclusive
    /// full-screen game).
    pub stubborn: Mutex<Vec<u64>>,
}

impl FakeWindows {
    pub fn new(windows: Vec<WindowInfo>) -> Self {
        Self {
            windows: Mutex::new(windows),
            ..Default::default()
        }
    }

    /// Window `id` as listed now.
    pub fn get(&self, id: u64) -> Option<WindowInfo> {
        self.windows
            .lock()
            .unwrap()
            .iter()
            .find(|w| w.id == id)
            .cloned()
    }
}

impl WindowBackend for FakeWindows {
    fn list(&self) -> Result<Vec<WindowInfo>, String> {
        Ok(self.windows.lock().unwrap().clone())
    }

    fn act(&self, id: u64, pid: u32, action: Action) -> Result<Outcome, String> {
        let stubborn = self.stubborn.lock().unwrap().contains(&id);
        let mut all = self.windows.lock().unwrap();
        // Like Win32: the handle must still be that process's window, or
        // nothing is touched.
        let Some(i) = all.iter().position(|w| w.id == id && w.pid == pid) else {
            return Ok(Outcome::Gone);
        };
        self.acts.lock().unwrap().push((id, action));
        match action {
            Action::Minimize if stubborn => return Ok(Outcome::WontLetGo),
            Action::Minimize => {
                all[i].shown = Shown::Minimized;
                all[i].foreground = false;
            }
            Action::Restore => all[i].shown = Shown::Normal,
            Action::Maximize | Action::BringUp => {
                if action == Action::Maximize {
                    all[i].shown = Shown::Maximized;
                } else if all[i].shown == Shown::Minimized {
                    all[i].shown = Shown::Normal;
                }
                for w in all.iter_mut() {
                    w.foreground = false;
                }
                all[i].foreground = true;
                // To the top of the z-order.
                let w = all.remove(i);
                all.insert(0, w);
            }
        }
        Ok(Outcome::Done)
    }
}

/// The windows the tools deal with: `all` without Jarvis's own (its
/// process `own_pid`, or any vibe-jarvis) and untitled ones.
pub fn apps(all: &[WindowInfo], own_pid: u32) -> Vec<WindowInfo> {
    all.iter()
        .filter(|w| w.pid != own_pid && w.stem() != "vibe-jarvis" && !w.title.trim().is_empty())
        .cloned()
        .collect()
}

/// Names people use for apps, and the executables (stems, lowercase; a
/// trailing `*` is a prefix) they mean. A target that's one of these
/// names means only those apps: "vibe" never falls back to a browser tab
/// titled "vibe".
const ALIASES: &[(&[&str], &[&str])] = &[
    (
        &[
            "vibe ide",
            "vibe",
            "vibe gui",
            "vibeide",
            "ide",
            "vibe ide gui",
        ],
        &["vibe-gui"],
    ),
    (&["jarvis"], &["vibe-jarvis"]),
    (&["discord"], &["discord", "discordcanary", "discordptb"]),
    (&["chrome", "google chrome"], &["chrome"]),
    (&["edge", "microsoft edge"], &["msedge"]),
    (&["firefox"], &["firefox"]),
    (&["spotify"], &["spotify"]),
    (&["steam"], &["steam", "steamwebhelper"]),
    (
        &["vs code", "vscode", "code", "visual studio code"],
        &["code"],
    ),
    (&["visual studio"], &["devenv"]),
    (&["terminal", "windows terminal"], &["windowsterminal"]),
    (&["explorer", "file explorer", "files"], &["explorer"]),
    (&["obs", "obs studio"], &["obs64", "obs32", "obs"]),
    (&["teams", "microsoft teams"], &["ms-teams", "teams"]),
    (&["outlook"], &["outlook", "olk"]),
    (&["unity hub"], &["unity hub", "unityhub"]),
    (&["unity", "unity editor"], &["unity"]),
    (&["godot", "godot editor"], &["godot*"]),
];

/// Apps that are never "the game" (stems): browsers, chat, launchers,
/// editors, tools. Plus every alias's apps, the Godot editor (a Godot
/// window titled "... - Godot Engine") and Unity (its play mode runs in
/// the editor's own window).
const NOT_GAMES: &[&str] = &[
    "applicationframehost",
    "battle.net",
    "blender",
    "brave",
    "clion64",
    "cmd",
    "conhost",
    "eadesktop",
    "epicgameslauncher",
    "galaxyclient",
    "gamebar",
    "gimp",
    "idea64",
    "krita",
    "mpv",
    "notepad",
    "notepad++",
    "nvidia app",
    "opera",
    "powershell",
    "pwsh",
    "riotclientservices",
    "riotclientux",
    "rider64",
    "signal",
    "slack",
    "systemsettings",
    "taskmgr",
    "telegram",
    "ubisoftconnect",
    "upc",
    "vlc",
    "whatsapp",
    "wt",
    "xboxpcapp",
    "zoom",
];

/// Folders games are installed in (lowercase, `\` separators): a window
/// of an executable under one is a game even when windowed.
const GAME_DIRS: &[&str] = &[
    "\\steamapps\\common\\",
    "\\epic games\\",
    "\\xboxgames\\",
    "\\riot games\\",
    "\\gog galaxy\\games\\",
    "\\gog games\\",
    "\\ea games\\",
    "\\ubisoft game launcher\\games\\",
];

fn stem_matches(stem: &str, pattern: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => stem.starts_with(prefix),
        None => stem == pattern,
    }
}

/// A Godot window that isn't the editor (a game run from it, or an
/// exported game still named Godot).
fn godot_game(w: &WindowInfo) -> bool {
    w.stem().starts_with("godot") && !w.title.contains("Godot Engine")
}

/// A known app, never "the game".
pub fn known_app(w: &WindowInfo) -> bool {
    let stem = w.stem();
    if stem.starts_with("godot") {
        return !godot_game(w);
    }
    NOT_GAMES.contains(&stem.as_str())
        || ALIASES
            .iter()
            .flat_map(|(_, exes)| exes.iter())
            .any(|p| stem_matches(&stem, p))
}

/// Installed where games go ([`GAME_DIRS`]).
pub fn in_game_dir(w: &WindowInfo) -> bool {
    let path = w.path.to_lowercase().replace('/', "\\");
    GAME_DIRS.iter().any(|d| path.contains(d))
}

/// Whether `w` may be a game: not a known app ([`known_app`]), and full
/// screen (or borderless), installed in a game folder ([`in_game_dir`])
/// or a Godot game window.
pub fn may_be_game(w: &WindowInfo) -> bool {
    !known_app(w) && (w.fullscreen || in_game_dir(w) || godot_game(w))
}

/// "The game": among `apps` (the z-order, top first) the windows that
/// may be a game: not a known app ([`known_app`]), and full screen (or
/// borderless), installed in a game folder ([`in_game_dir`]) or a Godot
/// game window. The pick: the foreground full-screen one, else the most
/// recently active full-screen one, else the most recently active other
/// candidate. To minimize, shown ones go before already-minimized ones.
pub fn find_game(apps: &[WindowInfo], action: Action) -> Option<WindowInfo> {
    let mut candidates: Vec<(usize, &WindowInfo)> = apps
        .iter()
        .enumerate()
        .filter(|(_, w)| may_be_game(w))
        .collect();
    candidates.sort_by_key(|(z, w)| {
        (
            action == Action::Minimize && w.shown == Shown::Minimized,
            !(w.foreground && w.fullscreen),
            !w.fullscreen,
            *z,
        )
    });
    candidates.first().map(|(_, w)| (*w).clone())
}

/// A window id as [`WindowInfo::key`] writes it ("w1a2bp3c4"): the
/// handle and the process id.
pub fn parse_key(s: &str) -> Option<(u64, u32)> {
    let (hwnd, pid) = s.trim().strip_prefix('w')?.split_once('p')?;
    let hex = |h: &str| !h.is_empty() && h.chars().all(|c| c.is_ascii_hexdigit());
    if !hex(hwnd) || !hex(pid) {
        return None;
    }
    Some((
        u64::from_str_radix(hwnd, 16).ok()?,
        u32::from_str_radix(pid, 16).ok()?,
    ))
}

/// `s` lowercase, words split on anything but letters and digits.
fn norm_words(s: &str) -> Vec<String> {
    s.to_lowercase()
        .replace(['\'', '\u{2019}'], "")
        .split(|c: char| !c.is_alphanumeric() && c != '+' && c != '.')
        .map(|w| w.trim_matches('.'))
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

/// The target's words without "the", "my", "window", "app".
fn target_words(target: &str) -> Vec<String> {
    let mut words = norm_words(target);
    while words
        .first()
        .is_some_and(|w| matches!(w.as_str(), "the" | "my" | "that" | "this"))
    {
        words.remove(0);
    }
    while words.len() > 1
        && words
            .last()
            .is_some_and(|w| matches!(w.as_str(), "window" | "windows" | "app" | "application"))
    {
        words.pop();
    }
    words
}

fn is_game_words(words: &[String]) -> bool {
    matches!(
        words.join(" ").as_str(),
        "game" | "games" | "video game" | "game window"
    )
}

/// Which windows of `apps` (the z-order, top first, Jarvis's own left
/// out) `target` names, for `action`, in one place:
///
/// 1. a window id from `list_windows` ("w1a2b");
/// 2. "the game", "my game": [`find_game`];
/// 3. an alias ("vibe ide" and "vibe" are vibe-gui.exe, "chrome" is
///    chrome.exe...): only those apps' windows;
/// 4. the executable's name ("discord" for Discord.exe);
/// 5. the title or the executable containing the target;
/// 6. every word of the target in the title or the executable.
///
/// The first rule that finds any wins. Several windows: all of them (the
/// caller asks which); none: why not.
pub fn resolve(
    target: &str,
    apps: &[WindowInfo],
    action: Action,
) -> Result<Vec<WindowInfo>, String> {
    let words = target_words(target);
    if words.is_empty() {
        return Err(
            "target is required: which window (\"discord\", \"vibe ide\", \"the game\").".into(),
        );
    }
    let phrase = words.join(" ");
    let squashed: String = words.concat();
    // 1. An id: its handle and its process both in the fresh list; else
    // the window closed (its handle may be another app's now): nothing,
    // and no falling through to the title rules.
    if let Some((id, pid)) = parse_key(&phrase) {
        return match apps.iter().find(|w| w.id == id && w.pid == pid) {
            Some(w) => Ok(vec![w.clone()]),
            None => Err(format!(
                "That window ({phrase}) has closed since it was listed. Nothing was done; \
                 list_windows shows what's open now."
            )),
        };
    }
    // 2. The game.
    if is_game_words(&words) {
        return find_game(apps, action).map(|w| vec![w]).ok_or_else(|| {
            "I don't see a game window: nothing full screen that isn't a regular app, and \
             nothing from a game folder. list_windows shows what's open; ask the user which one."
                .to_string()
        });
    }
    // 3. An alias.
    if let Some((names, exes)) = ALIASES.iter().find(|(names, _)| {
        names
            .iter()
            .any(|n| *n == phrase || n.replace(' ', "") == squashed)
    }) {
        let found: Vec<WindowInfo> = apps
            .iter()
            .filter(|w| exes.iter().any(|p| stem_matches(&w.stem(), p)))
            .cloned()
            .collect();
        if found.is_empty() {
            let name = names[0];
            return Err(if exes.contains(&"vibe-gui") {
                "Vibe IDE isn't running (no vibe-gui window open). open_gui starts it on a project."
                    .to_string()
            } else {
                format!("No {name} window is open.")
            });
        }
        return Ok(found);
    }
    let haystack = |w: &WindowInfo| format!("{} {}", w.title.to_lowercase(), w.stem());
    let squash = |s: &str| s.replace([' ', '-', '_', '.'], "");
    let rules: [&dyn Fn(&WindowInfo) -> bool; 3] = [
        // 4. The executable's name.
        &|w| !w.stem().is_empty() && squash(&w.stem()) == squash(&squashed),
        // 5. Containing it.
        &|w| {
            w.title.to_lowercase().contains(&phrase)
                || (!w.stem().is_empty() && squash(&w.stem()).contains(&squash(&squashed)))
        },
        // 6. Every word somewhere.
        &|w| {
            let h = haystack(w);
            words.iter().all(|word| h.contains(word.as_str()))
        },
    ];
    for rule in rules {
        let found: Vec<WindowInfo> = apps.iter().filter(|w| rule(w)).cloned().collect();
        if !found.is_empty() {
            return Ok(found);
        }
    }
    Err(format!(
        "No open window matches {target:?} (list_windows shows what's open)."
    ))
}

/// The tools, as Claude sees them.
pub fn specs() -> Vec<ToolSpec> {
    vec![
        ToolSpec {
            name: LIST_WINDOWS,
            description: "The app windows open on the user's Windows PC (\"what's open?\"): title, \
                          app, minimized / maximized / normal / full screen, which one is in front, \
                          and an id for window. Windows only.",
            schema: json!({"type": "object", "properties": {}, "additionalProperties": false}),
            read_only: true,
        },
        ToolSpec {
            name: WINDOW,
            description: "Minimize, restore, bring up (restore and put in front) or maximize an app \
                          window on the user's Windows PC: \"minimize Discord\", \"bring up Vibe IDE\", \
                          \"put my game down\". target is plain words (an app or part of a title: \
                          \"discord\", \"vibe ide\", \"chrome\", \"the game\") or an id from \
                          list_windows. Several matches come back to ask the user which. It can't \
                          close apps or type into them. Windows only.",
            schema: json!({
                "type": "object",
                "properties": {
                    "target": {"type": "string", "description": "Which window, in plain words, or its id from list_windows."},
                    "action": {"type": "string", "enum": ["minimize", "restore", "bring_up", "maximize"]}
                },
                "required": ["target", "action"],
                "additionalProperties": false
            }),
            read_only: false,
        },
    ]
}

/// `list_windows`.
pub async fn list_windows(backend: Arc<dyn WindowBackend>, hub: &Hub) -> Result<String, String> {
    let all = tokio::task::spawn_blocking(move || backend.list())
        .await
        .map_err(|e| format!("listing windows failed: {e}"))??;
    let apps = apps(&all, std::process::id());
    let text = list_text(&apps);
    hub.debug(
        DebugKind::Action,
        &format!("list_windows: {} window(s)", apps.len()),
        &text,
    );
    Ok(text)
}

/// `list_windows`'s text.
pub fn list_text(apps: &[WindowInfo]) -> String {
    if apps.is_empty() {
        return "No app windows are open.".into();
    }
    let mut out = format!(
        "{} window(s) open, the most recently used first:\n",
        apps.len()
    );
    for w in apps {
        let _ = writeln!(out, "- {}", w.describe());
    }
    out
}

/// `window(target, action)`: resolve the target, act, say how it went.
/// The match and the result go in the debug log.
pub async fn window(
    backend: Arc<dyn WindowBackend>,
    hub: &Hub,
    args: &Value,
) -> Result<String, String> {
    let target = crate::actions::arg(args, "target")
        .ok_or("target is required: which window (\"discord\", \"vibe ide\", \"the game\").")?;
    let action_arg = crate::actions::arg(args, "action").unwrap_or_default();
    let action = Action::parse(action_arg).ok_or_else(|| {
        format!("action {action_arg:?}: use minimize, restore, bring_up or maximize.")
    })?;
    let log = |result: &str, matched: &str| {
        hub.debug(
            DebugKind::Action,
            &format!("window {} {target:?}: {result}", action.name()),
            matched,
        );
    };
    let lister = Arc::clone(&backend);
    let all = tokio::task::spawn_blocking(move || lister.list())
        .await
        .map_err(|e| format!("listing windows failed: {e}"))?
        .inspect_err(|e| log("refused", e))?;
    let apps = apps(&all, std::process::id());
    let found = match resolve(target, &apps, action) {
        Ok(found) => found,
        Err(why) => {
            log("no match", &why);
            return Err(why);
        }
    };
    let w = match found.as_slice() {
        [one] => one.clone(),
        many => {
            let list: Vec<String> = many.iter().take(8).map(WindowInfo::describe).collect();
            let text = format!(
                "Which one? {} windows match {target:?}: {}. Ask the user (name them by their \
                 titles), then call window again with the id.",
                many.len(),
                list.join("; ")
            );
            log("several matches", &list.join("\n"));
            return Err(text);
        }
    };
    let who = w.describe();
    let already = match action {
        Action::Minimize => w.shown == Shown::Minimized,
        Action::Restore => w.shown == Shown::Normal,
        Action::Maximize => w.shown == Shown::Maximized,
        Action::BringUp => w.foreground && w.shown != Shown::Minimized,
    };
    if already {
        let text = format!(
            "{who} is already {}: nothing to do.",
            match action {
                Action::BringUp => "in front",
                _ => w.state_text(),
            }
        );
        log("already so", &who);
        return Ok(text);
    }
    let (id, pid) = (w.id, w.pid);
    let outcome = tokio::task::spawn_blocking(move || backend.act(id, pid, action))
        .await
        .map_err(|e| format!("the window call failed: {e}"))?
        .inspect_err(|e| log("failed", &format!("{who}: {e}")))?;
    let result = match outcome {
        Outcome::Done => Ok(format!("{} {who}.", action.done())),
        Outcome::Flashed => Ok(format!(
            "Windows wouldn't let me put {who} in front (it only lets the app you're in hand \
             the focus over), so it's shown and its taskbar button is flashing: one click \
             brings it up. Tell the user so."
        )),
        Outcome::WontLetGo => Ok(format!(
            "I told {who} to minimize, but it's still full screen in front: the game won't let \
             go. Tell the user honestly (\"the game won't let go, boss\"); Alt+Tab or the \
             Windows key gets them out."
        )),
        Outcome::Gone => Err(format!(
            "{who} closed before I got to it. Nothing was done."
        )),
        Outcome::Hung => Err(format!(
            "{who} isn't responding, so I left it alone. Nothing was done."
        )),
        Outcome::NoEffect => Err(format!(
            "I asked, but {who} didn't change: it may run as administrator, which Windows \
             doesn't let me touch. Nothing changed."
        )),
    };
    match &result {
        Ok(t) => log(&format!("{outcome:?}"), &format!("{who}\n{t}")),
        Err(e) => log(&format!("{outcome:?}"), &format!("{who}\n{e}")),
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(id: u64, title: &str, path: &str, shown: Shown) -> WindowInfo {
        WindowInfo {
            id,
            title: title.into(),
            path: path.into(),
            pid: id as u32 + 1000,
            shown,
            fullscreen: false,
            foreground: false,
        }
    }

    fn fs(mut x: WindowInfo) -> WindowInfo {
        x.fullscreen = true;
        x
    }

    fn fg(mut x: WindowInfo) -> WindowInfo {
        x.foreground = true;
        x
    }

    /// A typical desktop, top of the z-order first.
    fn desk() -> Vec<WindowInfo> {
        vec![
            fg(w(
                1,
                "#general - Discord",
                r"C:\Users\u\AppData\Local\Discord\app-1.0\Discord.exe",
                Shown::Normal,
            )),
            w(
                2,
                "Vibe IDE",
                r"C:\Program Files\Vibe IDE\vibe-gui.exe",
                Shown::Maximized,
            ),
            w(
                3,
                "Jarvis",
                r"C:\Program Files\Vibe IDE\vibe-jarvis.exe",
                Shown::Normal,
            ),
            w(
                4,
                "YouTube - Google Chrome",
                r"C:\Program Files\Google\Chrome\Application\chrome.exe",
                Shown::Normal,
            ),
            w(
                5,
                "Pull requests - Google Chrome",
                r"C:\Program Files\Google\Chrome\Application\chrome.exe",
                Shown::Minimized,
            ),
            w(
                6,
                "Steam",
                r"C:\Program Files (x86)\Steam\steamwebhelper.exe",
                Shown::Normal,
            ),
        ]
    }

    fn ids(r: Result<Vec<WindowInfo>, String>) -> Vec<u64> {
        r.unwrap().iter().map(|w| w.id).collect()
    }

    fn pick(target: &str, windows: &[WindowInfo]) -> Result<Vec<WindowInfo>, String> {
        resolve(target, &apps(windows, 1), Action::Minimize)
    }

    #[test]
    fn names_and_states() {
        let d = desk();
        assert_eq!(d[0].exe(), "Discord.exe");
        assert_eq!(d[0].stem(), "discord");
        assert_eq!(w(9, "x", "", Shown::Normal).exe(), "");
        assert_eq!(d[1].state_text(), "maximized");
        assert_eq!(fs(d[1].clone()).state_text(), "full screen");
        assert_eq!(d[4].state_text(), "minimized");
        assert_eq!(
            d[0].describe(),
            "\"#general - Discord\" (Discord.exe, normal, in front, id w1p3e9)"
        );
        assert_eq!(Action::parse("Bring up"), Some(Action::BringUp));
        assert_eq!(Action::parse("close"), None);
    }

    #[test]
    fn jarvis_and_untitled_windows_are_left_out() {
        let mut d = desk();
        d.push(w(7, "  ", r"C:\x\app.exe", Shown::Normal));
        // Another process of ours, by pid.
        let mut mine = w(8, "Ask Jarvis", r"C:\elsewhere\renamed.exe", Shown::Normal);
        mine.pid = 4242;
        d.push(mine);
        let a: Vec<u64> = apps(&d, 4242).iter().map(|w| w.id).collect();
        assert_eq!(a, [1, 2, 4, 5, 6]);
        // Not even by name.
        assert!(pick("jarvis", &d).unwrap_err().contains("No jarvis window"));
    }

    #[test]
    fn aliases_and_app_names() {
        let d = desk();
        assert_eq!(ids(pick("discord", &d)), [1]);
        assert_eq!(ids(pick("Discord.", &d)), [1]);
        assert_eq!(ids(pick("vibe ide", &d)), [2]);
        assert_eq!(ids(pick("Vibe", &d)), [2]);
        assert_eq!(ids(pick("the Vibe IDE window", &d)), [2]);
        assert_eq!(ids(pick("VibeIDE", &d)), [2]);
        assert_eq!(ids(pick("steam", &d)), [6]);
        // Plain exe name and titles.
        assert_eq!(ids(pick("steamwebhelper", &d)), [6]);
        assert_eq!(ids(pick("youtube", &d)), [4]);
        assert_eq!(ids(pick("pull requests", &d)), [5]);
        // Every word somewhere (title + exe).
        assert_eq!(ids(pick("youtube chrome", &d)), [4]);
        // An id (handle and process).
        assert_eq!(d[3].key(), "w4p3ec");
        assert_eq!(parse_key("w4p3ec"), Some((4, 0x3ec)));
        assert_eq!(parse_key("web"), None);
        assert_eq!(parse_key("wp"), None);
        assert_eq!(ids(pick("w4p3ec", &d)), [4]);
        assert!(pick("w99p1", &d).unwrap_err().contains("has closed since"));
    }

    #[tokio::test]
    async fn a_reused_handle_never_gets_the_new_window_touched() {
        let (hub, _) = crate::hub::tests::hub();
        let d = desk();
        let listed = d[3].key(); // YouTube's Chrome window, w4p3ec.
        // It closes; Windows hands handle 4 to another app's window
        // (a new process) before the user answers "which one?".
        let mut now: Vec<WindowInfo> = d.into_iter().filter(|w| w.id != 4).collect();
        let mut stranger = w(4, "Bank - Secure Login", r"C:\Bank\bank.exe", Shown::Normal);
        stranger.pid = 0x999;
        now.push(stranger);
        let e = resolve(&listed, &apps(&now, 1), Action::Minimize).unwrap_err();
        assert!(e.contains("has closed since it was listed"), "{e}");
        // Through the tool: nothing acted on.
        let fake = Arc::new(FakeWindows::new(now));
        let e = window(
            fake.clone(),
            &hub,
            &json!({"target": listed, "action": "minimize"}),
        )
        .await
        .unwrap_err();
        assert!(e.contains("has closed since"), "{e}");
        assert!(fake.acts.lock().unwrap().is_empty());
        assert_eq!(fake.get(4).unwrap().shown, Shown::Normal);
        // And the backend itself refuses a handle of another process.
        assert_eq!(fake.act(4, 0x3ec, Action::Minimize), Ok(Outcome::Gone));
        assert!(fake.acts.lock().unwrap().is_empty());
        assert_eq!(fake.get(4).unwrap().shown, Shown::Normal);
    }

    #[test]
    fn several_matches_come_back_all() {
        let d = desk();
        assert_eq!(ids(pick("chrome", &d)), [4, 5]);
        assert_eq!(ids(pick("google chrome", &d)), [4, 5]);
    }

    #[test]
    fn no_match_says_so() {
        let d = desk();
        assert!(
            pick("spotify", &d)
                .unwrap_err()
                .contains("No spotify window is open")
        );
        assert!(
            pick("photoshop", &d)
                .unwrap_err()
                .contains("No open window matches")
        );
        assert!(pick("the", &d).unwrap_err().contains("target is required"));
        // Vibe IDE not running: the alias doesn't fall back to a tab
        // titled vibe, and open_gui is suggested.
        let mut d2: Vec<WindowInfo> = d.into_iter().filter(|w| w.id != 2).collect();
        d2.push(w(
            9,
            "vibe ide - GitHub - Google Chrome",
            r"C:\c\chrome.exe",
            Shown::Normal,
        ));
        let e = pick("vibe ide", &d2).unwrap_err();
        assert!(
            e.contains("Vibe IDE isn't running") && e.contains("open_gui"),
            "{e}"
        );
    }

    fn game(id: u64, title: &str, path: &str) -> WindowInfo {
        w(id, title, path, Shown::Normal)
    }

    #[test]
    fn the_game_is_the_foreground_full_screen_window() {
        let mut d = desk();
        for x in d.iter_mut() {
            x.foreground = false;
        }
        d.insert(
            0,
            fg(fs(game(
                10,
                "ELDEN RING",
                r"D:\SteamLibrary\steamapps\common\ELDEN RING\Game\eldenring.exe",
            ))),
        );
        d.push(fs(game(11, "Some Other Game", r"C:\Games\other.exe")));
        for t in ["the game", "my game", "game", "the game window", "My Game."] {
            assert_eq!(ids(pick(t, &d)), [10], "{t}");
        }
    }

    #[test]
    fn the_game_is_the_most_recent_full_screen_non_app() {
        let d = vec![
            // A full-screen browser (F11) and Vibe IDE aren't games.
            fg(fs(w(
                1,
                "YouTube - Google Chrome",
                r"C:\c\chrome.exe",
                Shown::Normal,
            ))),
            fs(w(2, "Vibe IDE", r"C:\v\vibe-gui.exe", Shown::Normal)),
            // Borderless, behind: the game.
            fs(game(3, "Hades II", r"C:\Games\Hades2.exe")),
            fs(game(4, "Older Game", r"C:\Games\old.exe")),
        ];
        assert_eq!(ids(pick("the game", &d)), [3]);
        // Full screen beats a windowed game from a game folder; with no
        // full-screen one, the game folder's counts.
        let mut d2 = d.clone();
        d2.insert(
            0,
            game(
                5,
                "Stardew Valley",
                r"C:\Steam\steamapps\common\Stardew Valley\Stardew Valley.exe",
            ),
        );
        assert_eq!(ids(pick("the game", &d2)), [3]);
        d2.retain(|w| w.id != 3 && w.id != 4);
        assert_eq!(ids(pick("the game", &d2)), [5]);
    }

    #[test]
    fn editors_are_apps_but_their_game_windows_are_games() {
        let editor = fs(w(
            1,
            "AOS - Godot Engine",
            r"C:\Godot\Godot_v4.3-stable_win64.exe",
            Shown::Maximized,
        ));
        let unity = fs(w(
            2,
            "AOS - Main - Windows, Mac, Linux - Unity 2022.3.10f1 <DX11>",
            r"C:\Unity\Editor\Unity.exe",
            Shown::Maximized,
        ));
        let hub = w(3, "Unity Hub", r"C:\Unity Hub\Unity Hub.exe", Shown::Normal);
        let d = vec![editor.clone(), unity.clone(), hub.clone()];
        assert!(
            pick("the game", &d)
                .unwrap_err()
                .contains("don't see a game")
        );
        // The game the Godot editor runs: its own window, windowed.
        let running = game(4, "AOS (DEBUG)", r"C:\Godot\Godot_v4.3-stable_win64.exe");
        let d = vec![editor, running, unity, hub];
        assert_eq!(ids(pick("the game", &d)), [4]);
        // "godot" names both Godot windows: the brain asks.
        assert_eq!(ids(pick("godot", &d)), [1, 4]);
        assert_eq!(ids(pick("unity", &d)), [2]);
        assert_eq!(ids(pick("unity hub", &d)), [3]);
    }

    #[test]
    fn minimizing_the_game_skips_an_already_minimized_one() {
        let mut down = fs(game(1, "Game A", r"C:\Games\a.exe"));
        down.shown = Shown::Minimized;
        let up = fs(game(2, "Game B", r"C:\Games\b.exe"));
        let d = vec![down.clone(), up];
        assert_eq!(ids(resolve("the game", &d, Action::Minimize)), [2]);
        assert_eq!(ids(resolve("the game", &d, Action::BringUp)), [1]);
        assert_eq!(ids(resolve("the game", &[down], Action::Minimize)), [1]);
    }

    #[test]
    fn the_brain_is_taught_the_window_tools() {
        let p = crate::brain::SYSTEM_PROMPT;
        for want in [
            "\"minimize Discord\"",
            "\"put my game down\"",
            "is list_windows",
            "is open_gui instead",
            "won't let go",
        ] {
            assert!(p.contains(want), "{want}");
        }
    }

    #[test]
    fn a_full_screen_video_player_is_not_the_game() {
        let d = vec![fg(fs(w(
            1,
            "movie.mkv - VLC",
            r"C:\VLC\vlc.exe",
            Shown::Normal,
        )))];
        assert!(pick("the game", &d).is_err());
    }

    #[tokio::test]
    async fn window_acts_and_reports() {
        let (hub, _) = crate::hub::tests::hub();
        let fake = Arc::new(FakeWindows::new(desk()));
        let b: Arc<dyn WindowBackend> = fake.clone();
        let t = window(
            b.clone(),
            &hub,
            &json!({"target": "discord", "action": "minimize"}),
        )
        .await
        .unwrap();
        assert!(t.starts_with("Minimized \"#general - Discord\""), "{t}");
        assert_eq!(fake.get(1).unwrap().shown, Shown::Minimized);
        let t = window(
            b.clone(),
            &hub,
            &json!({"target": "discord", "action": "minimize"}),
        )
        .await
        .unwrap();
        assert!(t.contains("already minimized"), "{t}");
        let t = window(
            b.clone(),
            &hub,
            &json!({"target": "vibe", "action": "bring_up"}),
        )
        .await
        .unwrap();
        assert!(t.starts_with("Brought up \"Vibe IDE\""), "{t}");
        assert!(fake.get(2).unwrap().foreground);
        let e = window(
            b.clone(),
            &hub,
            &json!({"target": "chrome", "action": "maximize"}),
        )
        .await
        .unwrap_err();
        assert!(
            e.starts_with("Which one? 2 windows match")
                && e.contains("YouTube")
                && e.contains("Pull requests"),
            "{e}"
        );
        let e = window(
            b.clone(),
            &hub,
            &json!({"target": "discord", "action": "close"}),
        )
        .await
        .unwrap_err();
        assert!(
            e.contains("use minimize, restore, bring_up or maximize"),
            "{e}"
        );
        // A stubborn game.
        fake.windows
            .lock()
            .unwrap()
            .insert(0, fg(fs(game(20, "Game", r"C:\Games\g.exe"))));
        fake.stubborn.lock().unwrap().push(20);
        let t = window(
            b.clone(),
            &hub,
            &json!({"target": "my game", "action": "minimize"}),
        )
        .await
        .unwrap();
        assert!(t.contains("won't let go"), "{t}");
        // Not Windows.
        let e = window(
            Arc::new(Unsupported),
            &hub,
            &json!({"target": "discord", "action": "minimize"}),
        )
        .await
        .unwrap_err();
        assert_eq!(e, NOT_WINDOWS);
        let logged: Vec<String> = hub.panel().debug.into_iter().map(|d| d.text).collect();
        assert!(
            logged
                .iter()
                .any(|l| l == "window minimize \"discord\": Done"),
            "{logged:?}"
        );
        assert!(
            logged
                .iter()
                .any(|l| l == "window maximize \"chrome\": several matches"),
            "{logged:?}"
        );
    }
}
