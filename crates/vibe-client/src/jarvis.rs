//! The local pipe to the Jarvis tray app (`vibe-jarvis`), shared by its
//! clients: the GUI's Jarvis panel, the `vibe-jarvis mcp` server Claude
//! starts, and `vibe-jarvis ask`.
//!
//! The endpoint ([`endpoint`]) is a per-user named pipe on Windows
//! (`\\.\pipe\vibe-jarvis-<user>`, only the current user can open it,
//! like vibed's) and a mode-0600 unix socket elsewhere. The wire is one
//! JSON object per line: clients send [`Request`]s, the app sends
//! [`Event`]s (replies carry the request's `id`).
//!
//! Nothing here depends on the app: the GUI works as before when no
//! Jarvis runs ([`Link::connect`] just fails).

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, ReadHalf, WriteHalf};

/// Env var: the endpoint to use instead of the default (tests, several
/// development copies side by side).
pub const ENDPOINT_ENV: &str = "VIBE_JARVIS_ENDPOINT";

/// Longest line accepted from the pipe (a panel state with its history).
pub const MAX_LINE: usize = 8 * 1024 * 1024;

/// Where the Jarvis app listens: [`ENDPOINT_ENV`], else the per-user
/// default (see the module docs); a development build's
/// ([`crate::target::is_dev_remote`]) has `-dev` in its name, so a dev
/// Jarvis and its dev GUI never meet the installed ones.
pub fn endpoint() -> PathBuf {
    if let Some(p) = std::env::var_os(ENDPOINT_ENV).filter(|p| !p.is_empty()) {
        return PathBuf::from(p);
    }
    default_endpoint()
}

#[cfg(windows)]
fn default_endpoint() -> PathBuf {
    let user: String = vibe_ipc::current_user_name()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let dev = crate::target::dev_suffix();
    PathBuf::from(format!(r"\\.\pipe\vibe-jarvis{dev}-{user}"))
}

#[cfg(not(windows))]
fn default_endpoint() -> PathBuf {
    dirs::runtime_dir()
        .or_else(dirs::home_dir)
        .unwrap_or_else(std::env::temp_dir)
        .join(format!(".vibe-jarvis{}.sock", crate::target::dev_suffix()))
}

/// What a client asks the app.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    /// The GUI's panel: send [`Event::Panel`] now, then every change.
    Subscribe,
    /// A typed question (the panel's box, `vibe-jarvis ask`). Replied to
    /// with [`Event::Answer`]; the exchange also lands in the conversation.
    Ask { id: u64, text: String },
    /// A tool call from `vibe-jarvis mcp` (on Claude's behalf). Replied to
    /// with [`Event::ToolResult`].
    Tool {
        id: u64,
        name: String,
        #[serde(default)]
        args: Value,
    },
    /// Ask the GUIs watching to show the Jarvis panel (the tray's "Open
    /// panel", a second copy of the app being started).
    ShowPanel,
    /// The gist card of a session or Plan thread (the GUI's hover card).
    /// `host`: its host's key when known (else any host's card of that
    /// session id). Replied to with [`Event::Gist`].
    Gist {
        id: u64,
        #[serde(default)]
        host: Option<String>,
        session_id: String,
    },
    /// Change how Jarvis talks (the panel's Voice tab); kept in his
    /// settings. The change shows in [`Status::voice`].
    SetVoice { settings: VoiceSettings },
    /// Stop talking now, dropping what is queued.
    StopSpeaking,
    /// Push-to-talk: listen now, without the wake word (also while the
    /// wake word is muted).
    Listen,
    /// Start teaching Jarvis the user's voice: he shows lines to read
    /// ([`EarsView::enroll_lines`]) and listens for about 30 seconds.
    Enroll,
    /// Stop the enrollment without keeping anything.
    CancelEnroll,
    /// Change how Jarvis listens (the panel); kept in his settings.
    SetEars { settings: EarsSettings },
    /// Mute the wake word for `minutes` (0: unmute). Push-to-talk still
    /// works while muted.
    Mute { minutes: u32 },
    /// Change the safety settings (the panel's Safety tab); kept in his
    /// settings. The change shows in [`Status::safety`].
    SetSafety { settings: SafetySettings },
    /// Out with what's held ("what you got?", the Held tab's button).
    ResumeHeld,
    /// Drop what's held and waiting, unsaid (the Held tab's button).
    ClearHeld,
    /// A GUI's answer to [`Event::Follow`]: what it did with it.
    Followed {
        id: u64,
        outcome: FollowOutcome,
        /// Which GUI ("vibe-gui 4242 on the server").
        #[serde(default)]
        gui: String,
        /// Why it noticed or skipped ("typed 3 s ago", "already shown").
        #[serde(default)]
        why: String,
    },
}

/// What the app sends.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    /// Everything the panel shows (after [`Request::Subscribe`]).
    Panel(Box<PanelState>),
    /// A new line of the conversation.
    Said(ConvEntry),
    /// A new line of the debug log.
    Debug(DebugEntry),
    /// Hosts, the brain, held items or jobs changed.
    Status(Box<Status>),
    /// Reply to [`Request::Ask`].
    Answer {
        id: u64,
        text: String,
        #[serde(default)]
        is_error: bool,
    },
    /// Reply to [`Request::Tool`].
    ToolResult {
        id: u64,
        text: String,
        #[serde(default)]
        is_error: bool,
        /// Images handed to Claude with the text (a screenshot), as MCP
        /// image content.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ToolImage>,
    },
    /// Show the Jarvis panel.
    ShowPanel,
    /// Reply to [`Request::Gist`]: the card, `None` when there is none.
    Gist {
        id: u64,
        session_id: String,
        card: Option<Box<GistCard>>,
    },
    /// Open a project (on another host: switch to it first). Jarvis sends
    /// it to a GUI that runs instead of starting a second one
    /// (`open_gui`: the window comes forward).
    Open(OpenProject),
    /// Jarvis started something the user can look at (a session, a Plan
    /// thread, an Epic): the GUIs watching show it, without bringing their
    /// window forward, per their "Follow Jarvis" setting, and answer with
    /// [`Request::Followed`]. Older GUIs skip it.
    Follow(Box<Follow>),
}

/// What [`Event::Follow`] asks to show.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Follow {
    /// Answered in [`Request::Followed`].
    pub id: u64,
    /// What it is, for the GUI's notice ("the session \"Fix the tray\"").
    pub what: String,
    /// Where it is. Never a new session: it was started already.
    pub open: OpenProject,
}

/// What a GUI did with an [`Event::Follow`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FollowOutcome {
    /// It shows it now (its window wasn't brought forward).
    Switched,
    /// The user was busy in it: a notice with a Show button instead.
    Noticed,
    /// Nothing (Follow Jarvis is off, or it was shown already).
    #[default]
    Skipped,
}

/// "Open project X on host Y" (and maybe a session in it, or a new one):
/// what `vibe-gui --project` asks for on its command line, and Jarvis
/// over the pipe ([`Event::Open`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OpenProject {
    /// [`crate::HostChoice::presence_key`] of the host; empty: the one
    /// the GUI is on (or starts on).
    pub host: String,
    /// The project's name or id.
    pub project: String,
    /// Show this session (an id, or its first 8 characters).
    pub session: Option<String>,
    /// Start a new session in it.
    pub new_session: bool,
    /// The new session's first prompt.
    pub prompt: Option<String>,
    /// Show this Plan thread in the project's Plan tab (an id, or its
    /// first 8 characters).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_thread: Option<String>,
    /// With [`session`](Self::session): its Plan tab (an Epic session's
    /// stages) rather than its console or chat.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub session_plan: bool,
}

/// `vibe-gui`'s arguments to open `req` on `target`: `--remote HOST`,
/// `--wsl DISTRO` or `--state-dir DIR` (none: the GUI's own choice), then
/// `--project NAME` and `--session ID` or `--new-session [--prompt TEXT]`.
/// The GUI's `cli.rs` parses them back (tested there).
pub fn gui_args(target: Option<&crate::Target>, req: &OpenProject) -> Vec<String> {
    let mut args = Vec::new();
    match target {
        Some(crate::Target::Remote { host }) => {
            args.push("--remote".to_string());
            args.push(host.clone());
        }
        Some(crate::Target::Wsl { distro }) => {
            args.push("--wsl".to_string());
            args.push(distro.clone());
        }
        Some(crate::Target::Local { state_dir }) => {
            args.push("--state-dir".to_string());
            args.push(state_dir.to_string_lossy().into_owned());
        }
        None => {}
    }
    // `--flag=value`: a value starting with '-' stays a value.
    args.push(format!("--project={}", req.project));
    if let Some(s) = &req.session {
        args.push(format!("--session={s}"));
    } else if req.new_session {
        args.push("--new-session".into());
        if let Some(p) = &req.prompt {
            args.push(format!("--prompt={p}"));
        }
    }
    args
}

/// The whole panel.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PanelState {
    pub status: Status,
    /// Oldest first (the newest few hundred).
    pub conversation: Vec<ConvEntry>,
    /// Oldest first (the newest few hundred).
    pub debug: Vec<DebugEntry>,
}

/// How Jarvis is doing: the tray icon's state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Health {
    #[default]
    Ok,
    /// A host that was reachable isn't (or none is).
    HostDown,
    /// The brain (`claude`) isn't running and won't come back by itself.
    BrainDown,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Status {
    pub health: Health,
    pub hosts: Vec<HostView>,
    pub brain: BrainView,
    /// Things Jarvis has to say and holds back for now, in the order
    /// he'll say them.
    pub held: Vec<HeldItem>,
    /// Why they wait.
    pub hold: HoldView,
    /// Background jobs (filled by #212).
    pub jobs: Vec<JobView>,
    /// The voice: its state and settings, and the choices for them.
    pub voice: VoiceView,
    /// The ears: the microphone, the wake word, the user's voiceprint.
    pub ears: EarsView,
    /// The safety settings (skip permissions).
    pub safety: SafetySettings,
}

/// How careful Jarvis is with risky actions (`jarvis.json`'s `safety`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SafetySettings {
    /// Like Claude Code's `--dangerously-skip-permissions`: risky actions
    /// (sends, buys, merges, ending sessions, force-pushes) run without a
    /// confirm question, each one logged. Permanent deletes are refused
    /// outright while it's on. Off on a fresh install.
    pub skip_permissions: bool,
}

/// The ears (the microphone and wake word), for the panel and the tray.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EarsView {
    pub state: EarsState,
    /// Why he can't listen, or the model download's progress.
    pub detail: String,
    pub settings: EarsSettings,
    /// Unix milliseconds the wake word is muted until; 0: not muted.
    pub muted_until_ms: u64,
    /// The user's voice is enrolled (wakes are checked against it).
    pub enrolled: bool,
    /// While enrolling: the lines to read out loud.
    pub enroll_lines: Vec<String>,
    /// While enrolling: how much of the speech needed was heard (0 to 1).
    pub enroll_progress: f32,
    /// The input devices' names.
    pub devices: Vec<String>,
    /// He asked something and listens for the answer without the wake
    /// word (the follow-up window).
    pub follow_up: bool,
    /// In a conversation: after "hey Jarvis" (or the hotkey) he takes
    /// everything the user says without the wake word, until it ends
    /// (dismissed, the brain is done, or quiet for a while).
    pub conversation: bool,
    /// What transcribes his lines now, and why ("cloud: ElevenLabs Scribe
    /// v3 Live (the dictation settings)", "local: the dictation is local").
    pub stt: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EarsState {
    /// Not listening (turned off, or no ears in this build).
    #[default]
    Off,
    /// Loading the models, opening the microphone.
    Starting,
    /// The wake word and voice check models are being downloaded.
    Downloading,
    /// Waiting for the wake word.
    Listening,
    /// Hearing a request (after the wake word, the hotkey, a follow-up).
    Hearing,
    /// Learning the user's voice.
    Enrolling,
    /// The microphone is gone or taken: the tray icon is grey until it
    /// is back ([`EarsView::detail`] says why).
    MicLost,
    /// The ears can't work (the engine's libraries or models):
    /// [`EarsView::detail`] says why.
    Broken,
}

/// How Jarvis listens. Kept in Jarvis's settings file and shown (and
/// changed) in the GUI's Jarvis panel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EarsSettings {
    /// Listen at all (off: no microphone, no wake word, no hotkey).
    pub enabled: bool,
    /// The push-to-talk hotkey, like `Ctrl+Alt+J` (empty: none).
    pub hotkey: String,
    /// The input device's name; empty for the system default.
    pub input_device: String,
    /// Voices scoring below this against the user's voiceprint are
    /// someone else (0 to 1).
    pub voice_threshold: f32,
    /// Transcripts less sure than this get "Say again?" (0 to 1).
    pub min_confidence: f32,
    /// How long he listens for a reply after speaking up on his own (a
    /// reply opens a conversation).
    pub follow_up_secs: u32,
    /// A conversation closes after this long without a word from the
    /// user once he's done talking.
    pub conversation_idle_secs: u32,
    /// What turns his lines into text (after the wake word only: the wake
    /// word spotter and the voice check are always local).
    pub stt: SttChoice,
    /// [`SttChoice::Cloud`]'s service and key.
    pub cloud_stt: CloudSttSettings,
}

/// What transcribes the user's lines to Jarvis.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SttChoice {
    /// Whatever the GUI's live dictation uses: its cloud engine and key
    /// when it dictates in the cloud, else local.
    #[default]
    Dictation,
    /// A cloud streaming model of its own ([`CloudSttSettings`]).
    Cloud,
    /// The local streaming Zipformer (offline).
    Local,
}

impl SttChoice {
    pub const ALL: [SttChoice; 3] = [Self::Dictation, Self::Cloud, Self::Local];

    pub fn label(self) -> &'static str {
        match self {
            Self::Dictation => "Same as dictation",
            Self::Cloud => "Cloud (own key)",
            Self::Local => "Local (offline)",
        }
    }
}

/// A cloud speech-to-text service for Jarvis alone, like the GUI's cloud
/// dictation settings: the key is a variable naming it (checked first),
/// or the key itself (plain text), then `VIBE_STT_API_KEY` (and
/// `OPENROUTER_API_KEY` for OpenRouter).
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CloudSttSettings {
    /// The model (`elevenlabs/scribe-v3-live`, AssemblyAI's...); empty for
    /// the default (Scribe v3 Live on OpenRouter).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub model: String,
    /// The `wss://` endpoint; empty for the model's own.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub base_url: String,
    /// Name of an environment variable holding the key.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    /// The key itself (stored in plain text).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
}

impl std::fmt::Debug for CloudSttSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CloudSttSettings")
            .field("model", &self.model)
            .field("base_url", &self.base_url)
            .field("api_key_env", &self.api_key_env)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// The push-to-talk hotkey's default.
pub const DEFAULT_HOTKEY: &str = "Ctrl+Alt+J";

impl Default for EarsSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            hotkey: DEFAULT_HOTKEY.into(),
            input_device: String::new(),
            voice_threshold: 0.5,
            min_confidence: 0.45,
            follow_up_secs: 8,
            conversation_idle_secs: 20,
            stt: SttChoice::default(),
            cloud_stt: CloudSttSettings::default(),
        }
    }
}

/// The voice, for the panel.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceView {
    pub state: VoiceState,
    /// Why it can't speak, or the model download's progress.
    pub detail: String,
    pub settings: VoiceSettings,
    /// The engines to pick from.
    pub engines: Vec<VoiceOption>,
    /// The picked engine's voices (its default first).
    pub voices: Vec<VoiceOption>,
    /// The output devices' names.
    pub devices: Vec<String>,
}

/// One choice in a list: its id and what to show.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceOption {
    pub id: String,
    pub label: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceState {
    /// No voice: answers are toasts (turned off, or no voice in this build).
    #[default]
    Off,
    Ready,
    Speaking,
    /// The voice model is being downloaded (answers are toasts meanwhile).
    Downloading,
    /// It can't speak (model missing, audio device gone): answers are
    /// toasts; [`VoiceView::detail`] says why.
    Broken,
}

/// One host's connection.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HostView {
    /// [`crate::HostChoice::presence_key`].
    pub key: String,
    /// Its machine name, else the address.
    pub label: String,
    pub state: HostState,
    /// Why it is down, or the version mismatch.
    pub detail: String,
    /// Sessions working or waiting for input there.
    pub running: u32,
    pub sessions: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostState {
    #[default]
    Connecting,
    Up,
    Down,
    /// Its vibed speaks another protocol: the GUI updates it on connect.
    VersionMismatch,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BrainView {
    pub state: BrainState,
    /// The model, or what went wrong and what to check.
    pub detail: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrainState {
    #[default]
    Starting,
    Ready,
    Thinking,
    Restarting,
    /// It kept failing: [`BrainView::detail`] says what to check.
    GaveUp,
    /// `claude` isn't installed.
    Missing,
}

/// Why [`Status::held`] waits.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HoldView {
    /// Unix milliseconds the user said "not right now"; 0: not held.
    pub held_since_ms: u64,
    /// The hold's reminder chime was given.
    pub reminded: bool,
    /// Why he keeps quiet otherwise ("you're away", "muted", "waiting for
    /// a gap in the talk"); empty: he isn't.
    pub quiet: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HeldItem {
    pub id: String,
    /// Unix milliseconds.
    pub at_ms: u64,
    pub text: String,
}

/// A background job: a hard request handed to a bigger model (Opus at
/// once, Fable only after the user's yes).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct JobView {
    pub id: String,
    /// The request, shortened.
    pub title: String,
    pub state: JobState,
    /// "Opus", "Fable".
    pub tier: String,
    /// The model it runs on (`claude-opus-5-5`...).
    pub model: String,
    /// The request in full.
    pub request: String,
    /// Why it was escalated.
    pub reason: String,
    /// Unix milliseconds the last run started; 0 while only offered.
    pub started_ms: u64,
    /// Unix milliseconds the last run ended; 0 while running.
    pub finished_ms: u64,
    /// The whole answer (done).
    pub result: String,
    /// Why it failed (failed).
    pub error: String,
    /// Runs so far (a retry adds one).
    pub attempts: u32,
    /// Waiting for the user's yes: to start (offered) or to retry (failed).
    pub awaiting_yes: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    /// Offered (Fable), waiting for a yes.
    #[default]
    Offered,
    Running,
    Done,
    Failed,
    /// Offered, and the user said no (or moved on).
    Declined,
}

/// What a [`GistCard`] is about.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkKind {
    /// A coding session.
    #[default]
    Session,
    /// A Plan-mode thread (its id is its Plan session's id).
    PlanThread,
    /// A Plan thread's throwaway spike.
    Spike,
}

impl WorkKind {
    /// In a sentence ("session", "plan thread").
    pub fn noun(self) -> &'static str {
        match self {
            WorkKind::Session => "session",
            WorkKind::PlanThread => "plan thread",
            WorkKind::Spike => "spike",
        }
    }
}

/// How Jarvis talks: the engine (by id, see `vibe_jarvis::voice`), its
/// voice, the speed and the output device. Kept in Jarvis's settings file
/// and shown (and changed) in the GUI's Jarvis panel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceSettings {
    /// Speak answers out loud (off: toasts only).
    pub enabled: bool,
    /// The engine's id (`kokoro`: local).
    pub engine: String,
    /// The engine's voice id; empty for its default.
    pub voice: String,
    /// 1.0 is normal; 0.5 to 2.0.
    pub speed: f32,
    /// The output device's name; empty for the system default.
    pub output_device: String,
    /// The ElevenLabs cloud voice's key and model (used when `engine` is
    /// [`ELEVENLABS_TTS_ENGINE`]).
    pub elevenlabs: ElevenLabsSettings,
    /// Which defaults these were saved under ([`Self::DEFAULTS`]); 0 (the
    /// key missing) is a file from before it, see [`Self::upgraded`].
    #[serde(default)]
    pub defaults: u32,
}

/// The ElevenLabs engine's id.
pub const ELEVENLABS_TTS_ENGINE: &str = "elevenlabs";

/// The ElevenLabs key, like the cloud dictation key: a variable naming it
/// (checked first), or the key itself (plain text), then
/// `ELEVENLABS_API_KEY`.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ElevenLabsSettings {
    /// Name of an environment variable holding the key.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    /// The key itself (stored in plain text).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// The model id; empty for the default (Flash v2.5).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub model: String,
}

impl std::fmt::Debug for ElevenLabsSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ElevenLabsSettings")
            .field("api_key_env", &self.api_key_env)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("model", &self.model)
            .finish()
    }
}

/// The local engine: the default, and what any other engine falls back to.
pub const LOCAL_TTS_ENGINE: &str = "kokoro";

impl Default for VoiceSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            engine: LOCAL_TTS_ENGINE.into(),
            voice: String::new(),
            speed: Self::DEFAULT_SPEED,
            output_device: String::new(),
            elevenlabs: ElevenLabsSettings::default(),
            defaults: Self::DEFAULTS,
        }
    }
}

/// A short card per session or Plan thread, so Jarvis finds a piece of
/// work by what it is about ("the Dale work") rather than by its name:
/// two lines of intent and some keywords, written by a cheap model.
/// Kept on the PC running Jarvis, keyed by host and session id; a card
/// of an ended session is kept, marked [`ended`](Self::ended).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GistCard {
    /// The host's key ([`crate::HostChoice::presence_key`]).
    pub host: String,
    /// What the host is called (its machine name once known).
    pub host_label: String,
    pub session_id: String,
    pub kind: WorkKind,
    pub project_id: String,
    /// The session's title when the card was written (may be empty).
    pub title: String,
    pub branch: String,
    /// GitHub issues it works on.
    pub issues: Vec<u64>,
    /// Two short lines: what it is for, and where it stands.
    pub intent: String,
    /// Words it may be asked about ("dale", "dialogue", "godot").
    pub keywords: Vec<String>,
    /// The model that wrote it, or `"fallback"` when none could.
    pub written_by: String,
    /// Unix milliseconds, when it was last written.
    pub updated_ms: u64,
    /// The session ended (the card is kept for "what did we do on...").
    pub ended: bool,
}

impl VoiceSettings {
    /// Slowest and fastest speed.
    pub const SPEEDS: (f32, f32) = (0.5, 2.0);

    /// The speed out of the box: a touch quicker than Kokoro's own pace
    /// (the user found 1.0 slow; still clear through Whisper up to 1.3).
    pub const DEFAULT_SPEED: f32 = 1.2;

    /// The defaults' generation these settings were made under
    /// ([`Self::defaults`]): 1 is the 1.2× speed.
    pub const DEFAULTS: u32 = 1;

    /// `speed` kept in [`SPEEDS`](Self::SPEEDS) (and the default when not
    /// a number).
    pub fn clamped_speed(&self) -> f32 {
        if self.speed.is_finite() {
            self.speed.clamp(Self::SPEEDS.0, Self::SPEEDS.1)
        } else {
            Self::DEFAULT_SPEED
        }
    }

    /// Settings read from a file saved under older defaults, brought up
    /// to date: a speed still at the old default (1.0, saved before the
    /// speed was ever offered as anything else) becomes the new one. A
    /// speed the user picked is kept.
    pub fn upgraded(mut self) -> Self {
        if self.defaults < 1 && self.speed == 1.0 {
            self.speed = Self::DEFAULT_SPEED;
        }
        self.defaults = Self::DEFAULTS;
        self
    }
}

/// Who said a conversation line.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Who {
    #[default]
    User,
    Jarvis,
    /// Jarvis speaking up on his own (a host lost, the brain restarting).
    Notice,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ConvEntry {
    /// Unix milliseconds.
    pub at_ms: u64,
    pub who: Who,
    /// The full text.
    pub text: String,
    /// What was said out loud (Jarvis's answers; empty when it was the
    /// text's first paragraph, as for notices).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub spoken: String,
}

/// An image in a tool result: base64 data and its MIME type
/// (`image/png`, `image/jpeg`), the shape of MCP's image content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolImage {
    pub data: String,
    #[serde(rename = "mimeType")]
    pub mime_type: String,
}

/// What a debug-log line is about.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DebugKind {
    /// What he heard (voice, #208) or was typed.
    #[default]
    Heard,
    /// A tool call: `text` the tool, `detail` its input.
    ToolCall,
    /// A tool's result: `detail` the text.
    ToolResult,
    /// A host event (a session done, an agent started...).
    Event,
    Host,
    Brain,
    /// Gist cards: one written, or which cards a search matched and the
    /// pick.
    Gist,
    /// The voice: a silent engine fallback, the model download, breakage.
    Voice,
    /// The ears: wake hits, voice check scores, ignored or accepted lines
    /// and why, the microphone.
    Ears,
    /// A write tool: `text` the action and its tier (run, held for "do
    /// it", confirmed, refused), `detail` what it did.
    Action,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DebugEntry {
    /// Unix milliseconds.
    pub at_ms: u64,
    pub kind: DebugKind,
    pub text: String,
    /// Inputs, results: may be long.
    pub detail: String,
}

/// Milliseconds since the Unix epoch, now.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// One JSON line (with its newline) for `msg`.
pub fn line<T: Serialize>(msg: &T) -> String {
    let mut s = serde_json::to_string(msg).expect("pipe messages serialize");
    s.push('\n');
    s
}

/// A client's connection to the app.
pub struct Link {
    reader: LinkReader,
    writer: LinkWriter,
}

impl Link {
    /// Connect to the app at `endpoint`. Fails at once when none runs.
    pub async fn connect(endpoint: &Path) -> io::Result<Self> {
        let stream = vibe_ipc::Stream::connect(endpoint).await?;
        let (r, w) = tokio::io::split(stream);
        Ok(Self {
            reader: LinkReader {
                reader: BufReader::new(r),
                buf: String::new(),
            },
            writer: LinkWriter { writer: w },
        })
    }

    pub async fn send(&mut self, req: &Request) -> io::Result<()> {
        self.writer.send(req).await
    }

    /// The next event; `Ok(None)` when the app closed the pipe.
    pub async fn next(&mut self) -> io::Result<Option<Event>> {
        self.reader.next().await
    }

    /// Split into the two halves, for a reader task and a writer.
    pub fn split(self) -> (LinkReader, LinkWriter) {
        (self.reader, self.writer)
    }
}

/// The reading half of a [`Link`].
pub struct LinkReader {
    reader: BufReader<ReadHalf<vibe_ipc::Stream>>,
    buf: String,
}

impl LinkReader {
    /// See [`Link::next`].
    pub async fn next(&mut self) -> io::Result<Option<Event>> {
        loop {
            self.buf.clear();
            let n = read_line_capped(&mut self.reader, &mut self.buf).await?;
            if n == 0 {
                return Ok(None);
            }
            let text = self.buf.trim();
            if text.is_empty() {
                continue;
            }
            match serde_json::from_str(text) {
                Ok(ev) => return Ok(Some(ev)),
                // A newer app's event this client doesn't know: skip it.
                Err(e) => log::debug!("jarvis: skipping an unknown event ({e})"),
            }
        }
    }
}

/// The writing half of a [`Link`].
pub struct LinkWriter {
    writer: WriteHalf<vibe_ipc::Stream>,
}

impl LinkWriter {
    pub async fn send(&mut self, req: &Request) -> io::Result<()> {
        self.writer.write_all(line(req).as_bytes()).await?;
        self.writer.flush().await
    }
}

/// `read_line`, failing on lines over [`MAX_LINE`].
pub async fn read_line_capped<R: tokio::io::AsyncBufRead + Unpin>(
    r: &mut R,
    buf: &mut String,
) -> io::Result<usize> {
    let mut bytes = Vec::new();
    loop {
        let chunk = r.fill_buf().await?;
        if chunk.is_empty() {
            break;
        }
        let (take, done) = match chunk.iter().position(|&b| b == b'\n') {
            Some(i) => (i + 1, true),
            None => (chunk.len(), false),
        };
        bytes.extend_from_slice(&chunk[..take]);
        r.consume(take);
        if bytes.len() > MAX_LINE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "line too long on the Jarvis pipe",
            ));
        }
        if done {
            break;
        }
    }
    let n = bytes.len();
    buf.push_str(&String::from_utf8_lossy(&bytes));
    Ok(n)
}

/// Send `req` to the app and wait for the event that replies to `id`
/// (other events are skipped).
pub async fn call(endpoint: &Path, req: Request) -> io::Result<Event> {
    let id = match &req {
        Request::Ask { id, .. } | Request::Tool { id, .. } | Request::Gist { id, .. } => Some(*id),
        _ => None,
    };
    let mut link = Link::connect(endpoint).await?;
    link.send(&req).await?;
    let Some(id) = id else {
        return Ok(Event::ShowPanel);
    };
    while let Some(ev) = link.next().await? {
        match &ev {
            Event::Answer { id: got, .. }
            | Event::ToolResult { id: got, .. }
            | Event::Gist { id: got, .. }
                if *got == id =>
            {
                return Ok(ev);
            }
            _ => {}
        }
    }
    Err(io::Error::new(
        io::ErrorKind::UnexpectedEof,
        "Jarvis closed the pipe before answering",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_shapes() {
        assert_eq!(
            line(&Request::Ask {
                id: 3,
                text: "hi".into()
            }),
            "{\"type\":\"ask\",\"id\":3,\"text\":\"hi\"}\n"
        );
        let t: Request =
            serde_json::from_str(r#"{"type":"tool","id":1,"name":"list_hosts"}"#).unwrap();
        assert_eq!(
            t,
            Request::Tool {
                id: 1,
                name: "list_hosts".into(),
                args: Value::Null
            }
        );
        let ev = Event::Status(Box::new(Status {
            health: Health::HostDown,
            ..Default::default()
        }));
        let back: Event = serde_json::from_str(&line(&ev)).unwrap();
        assert_eq!(back, ev);
        // Older/newer peers: missing fields default.
        let s: Status = serde_json::from_str(r#"{"health":"brain_down"}"#).unwrap();
        assert_eq!(s.health, Health::BrainDown);
        assert_eq!(s.ears.settings, EarsSettings::default());
        let m: Request = serde_json::from_str(r#"{"type":"mute","minutes":60}"#).unwrap();
        assert_eq!(m, Request::Mute { minutes: 60 });
        assert_eq!(line(&Request::Listen), "{\"type\":\"listen\"}\n");
        let e: EarsSettings = serde_json::from_str(r#"{"hotkey":"F9"}"#).unwrap();
        assert_eq!(e.hotkey, "F9");
        assert_eq!(e.follow_up_secs, 8);
        assert_eq!(e.conversation_idle_secs, 20);
        assert_eq!(e.stt, SttChoice::Dictation);
        let e: EarsSettings = serde_json::from_str(
            r#"{"stt":"cloud","cloud_stt":{"model":"assemblyai/x","api_key":"sk-1"}}"#,
        )
        .unwrap();
        assert_eq!(e.stt, SttChoice::Cloud);
        assert_eq!(e.cloud_stt.api_key.as_deref(), Some("sk-1"));
        assert!(!format!("{e:?}").contains("sk-1"));
        let back: EarsSettings = serde_json::from_str(&serde_json::to_string(&e).unwrap()).unwrap();
        assert_eq!(back, e);
    }

    #[test]
    fn follow_round_trips_and_old_messages_still_parse() {
        let ev = Event::Follow(Box::new(Follow {
            id: 4,
            what: "the Plan thread \"Tray menu\"".into(),
            open: OpenProject {
                host: "box".into(),
                project: "demo".into(),
                plan_thread: Some("abcd1234".into()),
                ..Default::default()
            },
        }));
        let back: Event = serde_json::from_str(&line(&ev)).unwrap();
        assert_eq!(back, ev);
        let epic = OpenProject {
            project: "p".into(),
            session: Some("s1".into()),
            session_plan: true,
            ..Default::default()
        };
        let back: OpenProject =
            serde_json::from_str(&serde_json::to_string(&epic).unwrap()).unwrap();
        assert_eq!(back, epic);
        let ack = Request::Followed {
            id: 4,
            outcome: FollowOutcome::Noticed,
            gui: "vibe-gui 7".into(),
            why: "typed 2 s ago".into(),
        };
        assert_eq!(
            line(&ack),
            "{\"type\":\"followed\",\"id\":4,\"outcome\":\"noticed\",\"gui\":\"vibe-gui 7\",\
             \"why\":\"typed 2 s ago\"}\n"
        );
        let back: Request = serde_json::from_str(&line(&ack)).unwrap();
        assert_eq!(back, ack);
        let bare: Request =
            serde_json::from_str(r#"{"type":"followed","id":1,"outcome":"switched"}"#).unwrap();
        assert_eq!(
            bare,
            Request::Followed {
                id: 1,
                outcome: FollowOutcome::Switched,
                gui: String::new(),
                why: String::new()
            }
        );
        // An older Jarvis's Open (no plan_thread / session_plan) parses...
        let old: Event = serde_json::from_str(
            r#"{"type":"open","host":"box","project":"p","session":null,"new_session":true,"prompt":"go"}"#,
        )
        .unwrap();
        assert_eq!(
            old,
            Event::Open(OpenProject {
                host: "box".into(),
                project: "p".into(),
                new_session: true,
                prompt: Some("go".into()),
                ..Default::default()
            })
        );
        // ...and a plain Open is written as before (older GUIs read it).
        assert_eq!(
            line(&Event::Open(OpenProject {
                project: "p".into(),
                ..Default::default()
            })),
            "{\"type\":\"open\",\"host\":\"\",\"project\":\"p\",\"session\":null,\
             \"new_session\":false,\"prompt\":null}\n"
        );
    }

    #[tokio::test]
    async fn call_waits_for_its_reply() {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        let ep = dir.path().join("j.sock");
        #[cfg(windows)]
        let ep = {
            let _ = &dir;
            PathBuf::from(format!(r"\\.\pipe\vibe-jarvis-test-{}", std::process::id()))
        };
        let mut listener = vibe_ipc::Listener::bind(&ep).unwrap();
        let server = tokio::spawn(async move {
            let s = listener.accept().await.unwrap();
            let (r, mut w) = tokio::io::split(s);
            let mut r = BufReader::new(r);
            let mut l = String::new();
            read_line_capped(&mut r, &mut l).await.unwrap();
            let req: Request = serde_json::from_str(l.trim()).unwrap();
            let Request::Ask { id, text } = req else {
                panic!("{req:?}")
            };
            w.write_all(line(&Event::ShowPanel).as_bytes())
                .await
                .unwrap();
            w.write_all(b"{\"type\":\"from_the_future\"}\n")
                .await
                .unwrap();
            let reply = Event::Answer {
                id,
                text: format!("you said {text}"),
                is_error: false,
            };
            w.write_all(line(&reply).as_bytes()).await.unwrap();
        });
        let ev = call(
            &ep,
            Request::Ask {
                id: 9,
                text: "hi".into(),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            ev,
            Event::Answer {
                id: 9,
                text: "you said hi".into(),
                is_error: false
            }
        );
        server.await.unwrap();
    }
}
