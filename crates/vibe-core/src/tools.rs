//! Setup terminals: one-off commands in a PTY on the server, with no
//! project, worktree or agent tracking (installing Claude Code, `claude
//! auth login`...). Clients attach to, type into and resize them exactly
//! like sessions, by id ([`is_tool_id`]); [`SessionManager`] routes those
//! calls here.
//!
//! Each run gets a watcher thread that follows its output and calls the
//! update callback when it prints its first link (if
//! [`ToolSpec::find_link`]), when its root process exits while the rest of
//! its tree keeps it open (if [`ToolSpec::hold_while_tree`]; see
//! [`ToolTerminals::root_exit`]) and when it exits, so the daemon can push the
//! change and re-check what the command was meant to fix. Finished runs
//! are kept (for re-attaching and their output) up to [`KEEP_FINISHED`].
//!
//! [`SessionManager`]: crate::SessionManager

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use vibe_proto::{SessionStatus, ToolTerminal};

use crate::error::{CoreError, Result};
use crate::pty::{Attachment, Runtime, SpawnSpec};

/// Ids of setup terminals start with this; session ids never do.
pub const TOOL_PREFIX: &str = "tool-";
/// Ids of run terminals (the Run button's build/run logs; see
/// [`ToolTerminals::with_prefix`]) start with this.
pub const RUN_PREFIX: &str = "run-";
/// Output kept per setup terminal.
const TOOL_RING: usize = 1024 * 1024;
/// Finished setup terminals kept for re-attaching; older ones are dropped.
pub const KEEP_FINISHED: usize = 8;
/// How long the watcher waits for the exit status after the process went.
const STATUS_GRACE: Duration = Duration::from_secs(1);
/// Generous size: installers print long lines and URLs.
const COLS: u16 = 120;
const ROWS: u16 = 32;

/// Is `id` a setup terminal's?
pub fn is_tool_id(id: &str) -> bool {
    id.starts_with(TOOL_PREFIX)
}

/// Is `id` a run terminal's?
pub fn is_run_id(id: &str) -> bool {
    id.starts_with(RUN_PREFIX)
}

/// What to run.
pub struct ToolSpec<'a> {
    pub title: &'a str,
    /// Absolute path of the program.
    pub program: &'a Path,
    pub args: &'a [String],
    pub cwd: &'a Path,
    /// `PATH` for the process; the daemon's when `None`.
    pub path_env: Option<&'a OsStr>,
    pub env: &'a [(String, String)],
    /// Report the first `https://` link printed (a sign-in page).
    pub find_link: bool,
    /// Keep the terminal open (output, input, `Working`) after the program
    /// exits for as long as anything it started still runs; it exits, with
    /// the program's code, once its process tree is empty.
    pub hold_while_tree: bool,
}

/// Output scanned for a link before giving up.
const LINK_SCAN_LIMIT: usize = 64 * 1024;

type OnExit = Arc<dyn Fn(ToolTerminal) + Send + Sync>;

struct Entry {
    rt: Arc<Runtime>,
    title: String,
    command: String,
    link: Option<String>,
    /// Insertion order, for pruning.
    seq: u64,
}

impl Entry {
    fn info(&self, id: &str) -> ToolTerminal {
        ToolTerminal {
            id: id.to_string(),
            title: self.title.clone(),
            command: self.command.clone(),
            status: self.rt.status(),
            link: self.link.clone(),
        }
    }
}

#[derive(Default)]
struct Table {
    entries: BTreeMap<String, Entry>,
    seq: u64,
}

/// The daemon's setup terminals (or, [`with_prefix`](Self::with_prefix)
/// [`RUN_PREFIX`], its run terminals).
pub struct ToolTerminals {
    prefix: &'static str,
    /// Finished terminals kept ([`KEEP_FINISHED`] by default).
    keep: std::sync::atomic::AtomicUsize,
    table: Mutex<Table>,
    on_exit: Mutex<Option<OnExit>>,
}

impl Default for ToolTerminals {
    fn default() -> Self {
        Self::with_prefix(TOOL_PREFIX)
    }
}

impl ToolTerminals {
    /// Terminals whose ids start with `prefix`.
    pub fn with_prefix(prefix: &'static str) -> Self {
        Self {
            prefix,
            keep: std::sync::atomic::AtomicUsize::new(KEEP_FINISHED),
            table: Mutex::default(),
            on_exit: Mutex::default(),
        }
    }

    /// Keep up to `n` finished terminals (and their output).
    pub fn set_keep_finished(&self, n: usize) {
        self.keep.store(n, std::sync::atomic::Ordering::Relaxed);
    }

    /// Called (on a watcher thread) when a run found its link, when its
    /// program exited while the rest of its tree holds it open (status still
    /// `Working`; see [`root_exit`](Self::root_exit)) and when it exited
    /// (with its final status).
    pub fn set_on_exit(&self, f: impl Fn(ToolTerminal) + Send + Sync + 'static) {
        *lock(&self.on_exit) = Some(Arc::new(f));
    }

    /// Start `spec` in a fresh PTY.
    pub fn start(self: &Arc<Self>, spec: ToolSpec<'_>) -> Result<ToolTerminal> {
        let id = format!(
            "{}{}",
            self.prefix,
            &uuid::Uuid::new_v4().simple().to_string()[..12]
        );
        let rt = Runtime::new(&id, TOOL_RING, COLS, ROWS, SessionStatus::Working)?;
        rt.spawn(SpawnSpec {
            command: spec.program.as_os_str(),
            args: spec.args,
            cwd: spec.cwd,
            path_env: spec.path_env,
            env: spec.env,
            env_remove: &[],
            hold_while_tree: spec.hold_while_tree,
        })?;
        // From offset 0: what it printed so far comes as the replay.
        let mut att = rt.attach(Some(0));
        let command = command_line(spec.program, spec.args);
        let info = {
            let mut t = lock(&self.table);
            t.seq += 1;
            let entry = Entry {
                rt: Arc::clone(&rt),
                title: spec.title.to_string(),
                command,
                link: None,
                seq: t.seq,
            };
            let info = entry.info(&id);
            t.entries.insert(id.clone(), entry);
            prune(&mut t, self.keep.load(std::sync::atomic::Ordering::Relaxed));
            info
        };
        if spec.hold_while_tree {
            // Tell the daemon when the program itself exits while what it
            // started keeps the terminal open.
            let me = Arc::downgrade(self);
            let watch_id = id.clone();
            let rt = Arc::clone(&rt);
            thread::Builder::new()
                .name("vibed-tool-root".into())
                .spawn(move || {
                    while rt
                        .wait_root_exit(Instant::now() + Duration::from_secs(3600))
                        .is_none()
                        && rt.is_running()
                    {}
                    // Only when something is really left: the usual end
                    // (the tree goes with the root) is reported by the
                    // exit. Pids, not `tree_alive`: on Linux that counts
                    // unreaped zombies.
                    if rt.is_running()
                        && !rt.tree_pids().is_empty()
                        && let Some(me) = me.upgrade()
                    {
                        me.notify(&watch_id);
                    }
                })
                .map_err(|e| CoreError::Pty(format!("tool watcher: {e}")))?;
        }
        let me = Arc::downgrade(self);
        let watch_id = id.clone();
        let mut scan = spec.find_link.then(LinkScanner::default);
        thread::Builder::new()
            .name("vibed-tool".into())
            .spawn(move || {
                let mut pending = Some(std::mem::take(&mut att.replay));
                loop {
                    let next = match pending.take() {
                        Some(replay) => Ok((0, replay)),
                        None => att.rx.blocking_recv(),
                    };
                    match next {
                        Ok((_, bytes)) => {
                            let Some(s) = scan.as_mut() else { continue };
                            if let Some(link) = s.feed(&bytes) {
                                scan = None;
                                let Some(me) = me.upgrade() else { return };
                                if let Some(e) = lock(&me.table).entries.get_mut(&watch_id) {
                                    e.link = Some(link);
                                }
                                me.notify(&watch_id);
                            } else if s.exhausted() {
                                scan = None;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
                // Far enough to mean "until it exits".
                while !rt.wait_stopped(Instant::now() + Duration::from_secs(3600)) {}
                let deadline = Instant::now() + STATUS_GRACE;
                while !matches!(rt.status(), SessionStatus::Exited { .. })
                    && Instant::now() < deadline
                {
                    thread::sleep(Duration::from_millis(10));
                }
                if let Some(me) = me.upgrade() {
                    me.notify(&watch_id);
                }
            })
            .map_err(|e| CoreError::Pty(format!("tool watcher: {e}")))?;
        Ok(info)
    }

    fn notify(&self, id: &str) {
        let Some(info) = self.get(id) else { return };
        let cb = lock(&self.on_exit).clone();
        if let Some(cb) = cb {
            cb(info);
        }
    }

    pub fn get(&self, id: &str) -> Option<ToolTerminal> {
        lock(&self.table).entries.get(id).map(|e| e.info(id))
    }

    /// Every setup terminal, oldest first.
    pub fn list(&self) -> Vec<ToolTerminal> {
        let t = lock(&self.table);
        let mut v: Vec<_> = t.entries.iter().collect();
        v.sort_by_key(|(_, e)| e.seq);
        v.into_iter().map(|(id, e)| e.info(id)).collect()
    }

    pub fn attach(&self, id: &str, since_offset: Option<u64>) -> Result<Attachment> {
        Ok(self.runtime(id)?.attach(since_offset))
    }

    pub fn write_input(&self, id: &str, bytes: &[u8]) -> Result<()> {
        self.runtime(id)?.write_input(bytes)
    }

    pub fn resize(&self, id: &str, cols: u16, rows: u16) -> Result<()> {
        self.runtime(id)?.resize(cols, rows)
    }

    pub fn output_offset(&self, id: &str) -> Result<u64> {
        Ok(self.runtime(id)?.output_offset())
    }

    pub fn term_size(&self, id: &str) -> Result<(u16, u16)> {
        Ok(self.runtime(id)?.size())
    }

    /// Whether any process of the terminal's process tree is alive, even
    /// after its root process exited (unix: its process group; Windows:
    /// its job).
    pub fn tree_alive(&self, id: &str) -> Result<bool> {
        Ok(self.runtime(id)?.tree_alive())
    }

    /// The pids of the live processes in the terminal's process tree,
    /// sorted, including ones whose parent already exited.
    pub fn tree_pids(&self, id: &str) -> Result<Vec<u32>> {
        Ok(self.runtime(id)?.tree_pids())
    }

    /// `Some(code)` once the terminal's program itself exited, even while
    /// what it started keeps the terminal open ([`ToolSpec::hold_while_tree`]);
    /// `None` while it runs.
    pub fn root_exit(&self, id: &str) -> Result<Option<Option<i32>>> {
        Ok(self.runtime(id)?.root_exit())
    }

    /// Kill the run (its whole process group).
    pub fn stop(&self, id: &str) -> Result<()> {
        self.runtime(id)?.stop()
    }

    /// Hang up every run and give them a moment to exit.
    pub fn shutdown(&self, grace: Duration) {
        let rts: Vec<_> = lock(&self.table)
            .entries
            .values()
            .map(|e| Arc::clone(&e.rt))
            .collect();
        for rt in &rts {
            rt.hangup();
        }
        let deadline = Instant::now() + grace;
        for rt in &rts {
            if !rt.wait_stopped(deadline) {
                let _ = rt.stop();
            }
        }
    }

    fn runtime(&self, id: &str) -> Result<Arc<Runtime>> {
        lock(&self.table)
            .entries
            .get(id)
            .map(|e| Arc::clone(&e.rt))
            .ok_or_else(|| CoreError::SessionNotFound(id.to_string()))
    }
}

/// Finds the first `https://` link in terminal output (escape sequences
/// stripped; a link split across chunks is still found).
#[derive(Default)]
struct LinkScanner {
    text: String,
    seen: usize,
    /// Inside an escape sequence: `Some(kind)` (`[` CSI, `]` OSC...).
    esc: Option<Option<char>>,
}

impl LinkScanner {
    fn feed(&mut self, bytes: &[u8]) -> Option<String> {
        self.seen += bytes.len();
        for ch in String::from_utf8_lossy(bytes).chars() {
            match self.esc {
                None if ch == '\x1b' => self.esc = Some(None),
                None => self.text.push(if ch.is_control() { ' ' } else { ch }),
                Some(None) => {
                    self.esc = match ch {
                        '[' | ']' | 'P' | '_' => Some(Some(ch)),
                        _ => None, // two-byte sequence
                    }
                }
                // CSI ends with a final byte in @..~.
                Some(Some('[')) if ('@'..='~').contains(&ch) => self.esc = None,
                Some(Some('[')) => {}
                // OSC/DCS/APC end with BEL or ST (ESC \\).
                Some(Some(_)) if ch == '\x07' || ch == '\\' => self.esc = None,
                Some(Some(_)) => {}
            }
        }
        let start = self.text.find("https://")?;
        let rest = &self.text[start..];
        let end = rest.find(|c: char| c.is_whitespace())?;
        Some(rest[..end].to_string())
    }

    fn exhausted(&self) -> bool {
        self.seen > LINK_SCAN_LIMIT
    }
}

/// Drop the oldest finished runs beyond [`KEEP_FINISHED`].
fn prune(t: &mut Table, keep: usize) {
    let mut finished: Vec<(u64, String)> = t
        .entries
        .iter()
        .filter(|(_, e)| !e.rt.is_running())
        .map(|(id, e)| (e.seq, id.clone()))
        .collect();
    if finished.len() <= keep {
        return;
    }
    finished.sort();
    let drop_n = finished.len() - keep;
    for (_, id) in finished.into_iter().take(drop_n) {
        t.entries.remove(&id);
    }
}

/// `program args...` for display, quoting words with spaces.
fn command_line(program: &Path, args: &[String]) -> String {
    let name = program
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| program.display().to_string());
    std::iter::once(name)
        .chain(args.iter().map(|a| {
            if a.is_empty() || a.chars().any(char::is_whitespace) {
                format!("'{}'", a.replace('\'', "'\\''"))
            } else {
                a.clone()
            }
        }))
        .collect::<Vec<_>>()
        .join(" ")
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::sync::mpsc;

    use super::*;

    #[cfg(unix)]
    fn sh(tools: &Arc<ToolTerminals>, script: &str) -> ToolTerminal {
        let args = vec!["-c".to_string(), script.to_string()];
        tools
            .start(ToolSpec {
                title: "test",
                program: Path::new("/bin/sh"),
                args: &args,
                cwd: Path::new("/"),
                path_env: None,
                env: &[],
                find_link: true,
                hold_while_tree: false,
            })
            .unwrap()
    }

    #[test]
    fn ids_are_recognised() {
        assert!(is_tool_id("tool-abc"));
        assert!(!is_tool_id("abc"));
    }

    // Runs `/bin/sh` scripts.
    #[cfg(unix)]
    #[test]
    fn runs_reports_exit_and_keeps_output() {
        let tools = Arc::new(ToolTerminals::default());
        let (tx, rx) = mpsc::channel();
        tools.set_on_exit(move |info| tx.send(info).unwrap());
        let info = sh(&tools, "echo hello-tool; exit 3");
        assert!(is_tool_id(&info.id));
        assert_eq!(info.command, "sh -c 'echo hello-tool; exit 3'");
        let done = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(done.id, info.id);
        assert_eq!(done.status, SessionStatus::Exited { code: Some(3) });
        assert_eq!(done.link, None);
        let att = tools.attach(&info.id, Some(0)).unwrap();
        assert!(String::from_utf8_lossy(&att.replay).contains("hello-tool"));
        assert_eq!(tools.list().len(), 1);
    }

    // Runs `/bin/sh` scripts.
    #[cfg(unix)]
    #[test]
    fn takes_input_and_can_be_stopped() {
        let tools = Arc::new(ToolTerminals::default());
        let (tx, rx) = mpsc::channel();
        tools.set_on_exit(move |info| tx.send(info).unwrap());
        let info = sh(&tools, "read line; echo got-$line; sleep 30");
        tools.write_input(&info.id, b"abc\r").unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let att = tools.attach(&info.id, Some(0)).unwrap();
            if String::from_utf8_lossy(&att.replay).contains("got-abc") {
                break;
            }
            assert!(Instant::now() < deadline, "no echo");
            thread::sleep(Duration::from_millis(20));
        }
        tools.stop(&info.id).unwrap();
        let done = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(matches!(done.status, SessionStatus::Exited { .. }));
        assert!(tools.stop("tool-nope").is_err());
    }

    // Runs `/bin/sh` scripts.
    #[cfg(unix)]
    #[test]
    fn reports_the_first_link() {
        let tools = Arc::new(ToolTerminals::default());
        let (tx, rx) = mpsc::channel();
        tools.set_on_exit(move |info| tx.send(info).unwrap());
        let info = sh(
            &tools,
            "printf 'visit: \\033[1mhttps://example.com/a?b=c&d\\033[0m\\n'; sleep 0.2; echo https://example.com/second",
        );
        let found = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(found.id, info.id);
        assert_eq!(found.link.as_deref(), Some("https://example.com/a?b=c&d"));
        let done = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(matches!(done.status, SessionStatus::Exited { .. }));
        assert_eq!(done.link.as_deref(), Some("https://example.com/a?b=c&d"));
    }

    // Runs `/bin/sh` scripts.
    #[cfg(unix)]
    #[test]
    fn the_tree_outlives_its_root_until_stopped() {
        let tools = Arc::new(ToolTerminals::default());
        let (tx, rx) = mpsc::channel();
        tools.set_on_exit(move |info| tx.send(info).unwrap());
        // The kernel hangs up the terminal's foreground group when the
        // shell (session leader) exits, so the background job ignores it.
        let info = sh(&tools, "trap '' HUP; sleep 30 & echo bg=$!; exit 0");
        let done = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(done.id, info.id);
        assert_eq!(done.status, SessionStatus::Exited { code: Some(0) });
        let att = tools.attach(&info.id, Some(0)).unwrap();
        let out = String::from_utf8_lossy(&att.replay).into_owned();
        let bg: u32 = out
            .split("bg=")
            .nth(1)
            .and_then(|s| s.split_whitespace().next())
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| panic!("no pid in {out:?}"));

        assert!(tools.tree_alive(&info.id).unwrap());
        assert_eq!(tools.tree_pids(&info.id).unwrap(), vec![bg]);

        tools.stop(&info.id).unwrap();
        assert!(!tools.tree_alive(&info.id).unwrap());
        assert!(tools.tree_pids(&info.id).unwrap().is_empty());
        assert!(tools.tree_alive("tool-nope").is_err());
    }

    // Runs `/bin/sh` scripts.
    #[cfg(unix)]
    #[test]
    fn a_held_terminal_reports_its_root_exit_then_stays_until_stopped() {
        let tools = Arc::new(ToolTerminals::default());
        let (tx, rx) = mpsc::channel();
        tools.set_on_exit(move |info| tx.send(info).unwrap());
        let args = vec![
            "-c".to_string(),
            "trap '' HUP; sleep 30 & exit 5".to_string(),
        ];
        let info = tools
            .start(ToolSpec {
                title: "test",
                program: Path::new("/bin/sh"),
                args: &args,
                cwd: Path::new("/"),
                path_env: None,
                env: &[],
                find_link: false,
                hold_while_tree: true,
            })
            .unwrap();
        let root = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(root.id, info.id);
        assert_eq!(root.status, SessionStatus::Working);
        assert_eq!(tools.root_exit(&info.id).unwrap(), Some(Some(5)));
        assert!(tools.tree_alive(&info.id).unwrap());

        tools.stop(&info.id).unwrap();
        let done = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(done.status, SessionStatus::Exited { code: Some(5) });
        assert!(!tools.tree_alive(&info.id).unwrap());
    }

    #[test]
    fn link_scanner_handles_split_chunks_and_osc() {
        let mut s = LinkScanner::default();
        assert_eq!(s.feed(b"go to \x1b]8;;https://x.y/\x07https://ex"), None);
        assert_eq!(
            s.feed(b"ample.com/p\x1b]8;;\x07 now").as_deref(),
            Some("https://example.com/p")
        );
    }

    // Runs `/bin/sh` scripts.
    #[cfg(unix)]
    #[test]
    fn old_finished_runs_are_pruned() {
        let tools = Arc::new(ToolTerminals::default());
        let (tx, rx) = mpsc::channel();
        tools.set_on_exit(move |info| tx.send(info).unwrap());
        for _ in 0..KEEP_FINISHED + 2 {
            sh(&tools, "true");
            rx.recv_timeout(Duration::from_secs(10)).unwrap();
        }
        sh(&tools, "true");
        assert!(tools.list().len() <= KEEP_FINISHED + 1);
    }
}
