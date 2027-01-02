//! Jarvis: a tray app that keeps a connection to every Vibe IDE host the
//! user has (the GUI's saved hosts), watches what happens there, and
//! answers questions about it through one persistent Claude (Sonnet).
//!
//! - [`app`]: the core and its [`app::Config`];
//! - [`hub`]: the panel's state (conversation, debug log, status) and its
//!   subscribers; [`ui`]: the [`ui::Ui`] and [`ui::Speaker`] extension
//!   points (the tray, the voice of #207);
//! - [`hosts`]: one connection per host, reconnecting with backoff;
//!   [`snapshot`]: what each host pushed (sessions, events);
//! - [`ack`]: the quick "On it." said the moment a line is taken;
//! - [`style`]: the brief, the short and skinny, tell me more; spoken
//!   text vs full text;
//! - [`brain`]: the persistent `claude` ([`claude_check`]: finding it,
//!   or how to install it); [`context`]: the snapshot put
//!   in front of each question;
//! - [`server`]: the local pipe clients talk to (the GUI's Jarvis panel,
//!   `vibe-jarvis mcp`, `vibe-jarvis ask`);
//! - [`escalate`]: the difficulty rubric and the `escalate` tool's
//!   arguments;
//!   [`jobs`]: the background Opus / Fable jobs it starts;
//! - [`gists`]: the gist cards of sessions and Plan threads, written by
//!   [`gist_writer`];
//! - [`work`]: `find_work`, finding work by what it is about, and
//!   [`transcripts`]: `search_transcripts`, when no card matches;
//!   [`agents`]: `list_agents` / `read_agent`, sessions' sub-agents;
//! - [`announce`]: speaking up on his own (a prompt waiting, a session
//!   done, CI red), one at a time, and "not right now"; [`presence`]:
//!   is the user there (the hosts' notifications hubs)?
//! - [`tools`]: the tool registry and the read-only tools; [`actions`]:
//!   the write tools, behind [`gate`]'s tiers and [`authorize`]'s "did the
//!   user ask for it?"; [`projects`]: which
//!   host a project is on; [`plan`]: Plan mode by voice (the current
//!   Plan thread, its drafts published when asked for); [`dispatch`]:
//!   starting work on issues on the host with room; [`runs`]: a
//!   project's run targets (built on its host, launched on this PC);
//!   [`desktop`]: window control on
//!   Windows (minimize Discord, bring up Vibe IDE); [`computer`]: computer
//!   use on Windows (screenshots, click, type, keys; the panic stop);
//!   [`mcp`]: the `vibe-jarvis mcp` server Claude
//!   starts, which calls them over the pipe; [`follow`]: the GUIs
//!   showing what the write tools started (never raising the window);
//! - [`tray`]: the Windows tray icon, menu and Ask box;
//! - [`voice`]: the text-to-speech engines and the speaker; [`ears`]:
//!   the always-on microphone, wake word, push-to-talk and voice check;
//! - [`instance`], [`autostart`], [`settings`], [`logging`]: single
//!   instance, start with Windows, `jarvis.json`, the log file.

pub mod ack;
pub mod actions;
pub mod agents;
pub mod announce;
pub mod app;
pub mod authorize;
pub mod autostart;
pub mod background;
pub mod brain;
pub mod claude_check;
pub mod computer;
pub mod context;
pub mod desktop;
pub mod dispatch;
pub mod ears;
pub mod escalate;
pub mod follow;
pub mod gate;
pub mod gist_writer;
pub mod gists;
pub mod hosts;
pub mod hub;
pub mod instance;
pub mod jobs;
pub mod logging;
pub mod mcp;
pub mod plan;
pub mod presence;
pub mod projects;
pub mod reply;
pub mod runs;
pub mod server;
pub mod settings;
pub mod snapshot;
pub mod style;
pub mod tools;
pub mod transcripts;
pub mod tray;
pub mod ui;
pub mod voice;
pub mod work;
