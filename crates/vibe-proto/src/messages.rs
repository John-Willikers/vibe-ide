//! Control messages exchanged between the client and `vibed`.
//!
//! All types are serialized with postcard inside [`crate::Frame::Control`].
//! File paths (`path`, `worktree_path`, `projects_root`, ...) are UTF-8
//! `String`s on the wire. The daemon must handle non-UTF-8 paths on disk
//! explicitly (skip or lossily convert) rather than assuming they round-trip.
//!
//! Postcard is not self-describing, so avoid serde attributes like
//! `skip_serializing_if`, `flatten`, `tag`, or `untagged` on these types.
//!
//! Enum variants are encoded by position. New variants go at the end, and
//! `ClientMsg::Hello` / `ServerMsg::Error` / `ErrorCode::VersionMismatch`
//! must never move, so a client on another protocol version can still
//! read the `VersionMismatch` reply to its `Hello`.

use serde::{Deserialize, Serialize};

/// Any control message, in either direction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Message {
    Client(ClientMsg),
    Server(ServerMsg),
}

impl From<ClientMsg> for Message {
    fn from(m: ClientMsg) -> Self {
        Message::Client(m)
    }
}

impl From<ServerMsg> for Message {
    fn from(m: ServerMsg) -> Self {
        Message::Server(m)
    }
}

/// Requests sent from the client to the daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClientMsg {
    /// First message on every connection.
    Hello {
        version: u32,
        token: Option<String>,
    },
    ListProjects,
    CreateProject {
        name: String,
    },
    AddExistingProject {
        path: String,
        /// The user ticked "Trust this folder for Claude Code": the daemon
        /// marks the repo trusted (when its `trust_projects` is on), so
        /// sessions skip Claude's trust prompt. (`CreateProject` always
        /// does: creating a project in the IDE is that consent.)
        trust: bool,
    },
    OpenProject {
        project_id: String,
    },
    CreateSession {
        project_id: String,
        /// Base branch/ref for the new worktree; daemon default when `None`.
        base: Option<String>,
        /// Agent CLI to launch (e.g. "claude"); when `None`, the project's
        /// default agent, else the daemon's. Sessions of an ACP agent
        /// ([`AgentProtocol::Acp`]) start in the chat view and have no
        /// console.
        agent: Option<String>,
        /// Optional initial prompt.
        prompt: Option<String>,
        /// Start in the chat view, `prompt` its first chat message
        /// (protocol 65); else the console (ACP agents: chat anyway).
        #[serde(default)]
        chat: bool,
    },
    ListSessions {
        project_id: Option<String>,
    },
    /// Subscribe to a session's PTY stream, replaying from `since_offset` if possible.
    Attach {
        session_id: String,
        since_offset: Option<u64>,
    },
    Detach {
        session_id: String,
    },
    PtyInput {
        session_id: String,
        #[serde(with = "serde_bytes")]
        bytes: Vec<u8>,
    },
    PtyResize {
        session_id: String,
        cols: u16,
        rows: u16,
    },
    /// Send a user message to a chat-view session (`Conflict` in the
    /// console view). Replies `Ok` once queued; the conversation arrives as
    /// [`ServerMsg::ChatEvent`]s, starting with the `UserMessage`. A message
    /// sent during a turn is queued by Claude for after it. Images: PNG,
    /// JPEG, GIF or WebP, at most 5 MiB each (`InvalidRequest` otherwise).
    /// `File` blocks name a worktree-relative path (upload attachments
    /// first with `UploadFile` to `.vibe/attachments/<name>`); the agent
    /// gets "Attached file: <absolute path>".
    ChatSend {
        session_id: String,
        blocks: Vec<ContentBlock>,
    },
    /// Stop the current turn. Chat view: Claude ends it with a
    /// `TurnResult { interrupted: true, .. }` and the session stays usable.
    /// Console view: sends Escape to the terminal. Replies `Ok`.
    Interrupt {
        session_id: String,
    },
    /// Move a session between the terminal (`Console`) and the
    /// conversation view (`Chat`); it's the same Claude conversation. To
    /// chat: the console agent is stopped and earlier turns are imported
    /// into the chat log; Claude runs headless from the first `ChatSend`.
    /// To console: the chat process is stopped and the agent restarted in
    /// the terminal with `--resume` (re-`Attach`). Replies `SessionUpdated`
    /// (also pushed to all connections); no-op if already in `view`.
    /// ACP sessions are chat-only: `Console` is `InvalidRequest`.
    ///
    /// A chat turn in progress (or a message queued for after it) is never
    /// cut short: `Console` then only records the switch
    /// ([`SessionInfo::pending_view`]), and the daemon makes it when the
    /// turn's result arrives. `Chat` while that is pending cancels it.
    /// [`ClientMsg::SwitchViewNow`] interrupts the turn instead.
    SwitchView {
        session_id: String,
        view: ViewMode,
    },
    /// Answer an [`AgentEvent::PermissionAsk`] (ACP sessions when the
    /// daemon's `acp_auto_approve` is off; Claude chat-view sessions when
    /// `[claude] skip_permissions` is off). Replies `Ok`; `NotFound` if
    /// that request isn't waiting.
    PermissionReply {
        session_id: String,
        request_id: String,
        allow: bool,
    },
    GetDiff {
        session_id: String,
        path: Option<String>,
        mode: DiffMode,
    },
    ReadFile {
        scope: FileScope,
        path: String,
    },
    /// Write `bytes` to `path` (creating parent dirs; at most 8 MiB).
    /// Chat attachments go to `.vibe/attachments/<name>` of the session
    /// worktree; the daemon keeps `.vibe/` out of git. Replies `Ok`.
    /// Session scope only (since protocol 14): the main checkout is
    /// read-only.
    UploadFile {
        scope: FileScope,
        path: String,
        #[serde(with = "serde_bytes")]
        bytes: Vec<u8>,
    },
    ListDir {
        scope: FileScope,
        path: String,
    },
    Merge {
        session_id: String,
        strategy: MergeStrategy,
    },
    /// Replies `Ok`, or `MergeResult { ok: true, message }` when `cleanup`
    /// kept a branch it could not delete without losing commits. With
    /// `keep_branch` (protocol 30), `cleanup` removes the worktree but
    /// never deletes the session's branch: its unmerged commits survive.
    /// Ending an unmerged session with `cleanup` and without `keep_branch`
    /// throws its work away, and unticks the tasks it ticked on its issues
    /// (protocol 33). Ask [`ClientMsg::UnmergedCommits`] first to know
    /// what's at stake.
    EndSession {
        session_id: String,
        cleanup: bool,
        keep_branch: bool,
    },
    Ping,
    /// Start the session's agent again with its resume arguments after it
    /// exited (or after a daemon restart). Replies `SessionUpdated`;
    /// `Conflict` if the agent is still running. Re-`Attach` to see the new
    /// output: a stream that ended with the old process stays ended.
    RestartSession {
        session_id: String,
    },
    /// Drop a [`SessionStatus::Unavailable`] session's record (protocol
    /// 62): it goes to the archive, nothing on disk is touched (no
    /// worktree removal, no branch deletion). Replies `Ok`; `Invalid` if
    /// the session's worktree is there (use `EndSession`).
    ForgetSession {
        session_id: String,
    },
    /// Kill the session's agent (its whole process group) but keep the
    /// session and worktree. Replies `SessionUpdated`.
    StopSession {
        session_id: String,
    },
    /// The rows hidden behind a [`RowKind::Collapsed`] row of `path`'s diff:
    /// `count` lines starting at 1-based `old_start` / `new_start` (copy
    /// them from the collapsed row's `old_line` / `new_line` / `count`).
    /// Replies [`ServerMsg::DiffRows`] laid out for `mode`.
    ExpandDiff {
        session_id: String,
        path: String,
        old_start: u32,
        new_start: u32,
        count: u32,
        mode: DiffMode,
    },
    /// Raw bytes of `path` on one side of the session's diff (e.g. image
    /// before/after). Replies [`ServerMsg::FileContent`] (8 MiB cap, like
    /// `ReadFile`); `NotFound` if the file doesn't exist on that side.
    ReadFileAt {
        session_id: String,
        path: String,
        side: DiffSide,
    },
    /// `GetDiff` for a few `paths` at once (e.g. the files that just
    /// changed under an "All changes" view). Replies [`ServerMsg::DiffResult`]
    /// with the paths that still have changes (a reverted one is simply
    /// absent). Unlike a single-path `GetDiff` this never warms the
    /// daemon's expand cache. At most 20 paths (else `InvalidRequest`):
    /// for more, ask for everything with `GetDiff { path: None }`.
    GetDiffFiles {
        session_id: String,
        paths: Vec<String>,
        mode: DiffMode,
    },
    /// What a [`ClientMsg::Merge`] of the session would do, without doing
    /// it: diff stats, uncommitted work, a conflict pre-check against the
    /// base (uncommitted work included), whether a GitHub PR is possible,
    /// and a suggested title/body. Replies [`ServerMsg::MergePreview`].
    MergePreview {
        session_id: String,
    },
    /// State and checks of the session's pull request (`gh pr view`).
    /// Replies [`ServerMsg::PrStatus`]; `NotFound` if the session has no PR.
    PrStatus {
        session_id: String,
    },
    /// Merge the session's pull request on GitHub (`gh pr merge`), then
    /// fast-forward the main checkout's base branch when it is checked out
    /// and clean (best effort). Replies [`ServerMsg::MergeResult`].
    MergePr {
        session_id: String,
        method: PrMergeMethod,
    },
    /// Bring in what others pushed to the session's branch on `origin`
    /// ([`MergePreview::behind_remote`]): `git pull --ff-only`, or
    /// `git pull --rebase` when the branches diverged and the worktree is
    /// clean. Never forces. A rebase that stops on conflicts is left for
    /// the agent or user to resolve (`conflicts` lists them). Replies
    /// [`ServerMsg::MergeResult`] (`ok: false` with why, when it can't).
    PullSessionBranch {
        session_id: String,
    },
    /// Sessions of `project_id` that were ended, newest first. Replies
    /// [`ServerMsg::Archived`].
    ListArchived {
        project_id: String,
    },
    /// A page of the session's chat log, oldest first: up to `limit`
    /// entries with `seq < before` (the newest ones when `before` is
    /// `None`). Replies [`ServerMsg::ChatHistory`]. Consecutive
    /// `TextDelta`/`ThinkingDelta` of one message come back merged into one
    /// entry carrying the last merged `seq`, so a page holds whole
    /// messages' text and `seq`s stay valid to page/re-sync with.
    ChatHistory {
        session_id: String,
        before: Option<u64>,
        limit: u32,
    },
    /// Every agent the daemon knows (built-ins, presets and `config.toml`
    /// ones), with whether it can run here. Replies [`ServerMsg::Agents`].
    ListAgents,
    /// Add an agent or change one (a built-in's changes are stored as an
    /// override of it) in the daemon's `config.toml`, keeping the file's
    /// comments. Applies to sessions started from now on. Replies
    /// [`ServerMsg::Agents`]; `InvalidRequest` for a bad name or spec.
    SaveAgent {
        spec: AgentConfig,
    },
    /// Remove an agent from `config.toml`; for a built-in this resets it
    /// to its defaults. `Conflict` if it is the default agent (and not a
    /// built-in). Replies [`ServerMsg::Agents`].
    DeleteAgent {
        name: String,
    },
    /// Make `name` the daemon's default agent (`default_agent` in
    /// `config.toml`). Replies [`ServerMsg::Agents`].
    SetDefaultAgent {
        name: String,
    },
    /// The agent `CreateSession` uses for this project when it names none
    /// (`None`: the daemon's default). Replies `Ok`; `ListProjects` /
    /// `OpenProject` then show it in [`ProjectInfo::default_agent`].
    SetProjectAgent {
        project_id: String,
        agent: Option<String>,
    },
    /// [`ClientMsg::SwitchView`] right away: a running chat turn is
    /// interrupted (and any pending switch replaced). Replies
    /// `SessionUpdated`.
    SwitchViewNow {
        session_id: String,
        view: ViewMode,
    },
    /// Is there a newer build of this app? Replies [`ServerMsg::UpdateInfo`]
    /// for this client, and from then on the daemon pushes a fresh
    /// `UpdateInfo` (`req_id` none) whenever its update state changes: a
    /// new build, or the progress of a check.
    ///
    /// `force` polls GitHub now (unless a poll is running already) instead
    /// of answering from what the daemon fetched last; the reply then says
    /// [`UpdateProgress::Checking`] and the result follows as a push.
    CheckUpdate {
        /// `windows-x86_64`, `macos-aarch64`, `linux-x86_64`...
        platform: String,
        /// The client's CI build number (`None`: a local build).
        current_build: Option<u64>,
        /// The client's commit (full or short sha; empty if unknown), for
        /// the release notes.
        current_commit: String,
        force: bool,
    },
    /// One chunk (up to [`UPDATE_CHUNK`] bytes) of build `build`'s
    /// installer from byte `offset`. Replies [`ServerMsg::UpdateChunk`];
    /// `NotFound` when the daemon doesn't have that build (any more).
    /// Clients pull chunk after chunk, so a download never queues more
    /// than one chunk ahead of terminal output.
    DownloadUpdate {
        build: u64,
        offset: u64,
    },
    /// Save `bytes` to the file `path` (replacing it atomically, creating
    /// missing parent dirs; at most 8 MiB). With `expected_sha` (the
    /// lowercase hex sha256 of what the client last read) the write is
    /// refused with `Conflict` when the file on disk is different or gone,
    /// so an editor never overwrites an agent's change unseen. Replies `Ok`.
    ///
    /// This and the other file edits below are session-scope only: the
    /// project's main checkout is read-only (`InvalidRequest`). `.git` is
    /// off-limits, and no path may contain `..` or go through a symlink.
    WriteFile {
        scope: FileScope,
        path: String,
        #[serde(with = "serde_bytes")]
        bytes: Vec<u8>,
        expected_sha: Option<String>,
    },
    /// Create an empty file, or a directory when `dir` (missing parents
    /// are created either way). `AlreadyExists` if `path` exists. Replies
    /// `Ok`.
    CreatePath {
        scope: FileScope,
        path: String,
        dir: bool,
    },
    /// Rename or move `from` to `to` (creating `to`'s missing parents).
    /// `AlreadyExists` if `to` exists. Replies `Ok`.
    RenamePath {
        scope: FileScope,
        from: String,
        to: String,
    },
    /// Delete the file or (recursively) the directory `path`; never the
    /// root itself. Replies `Ok`.
    DeletePath {
        scope: FileScope,
        path: String,
    },
    /// Clean up a voice dictation's transcript (misheard words,
    /// punctuation, filler) with the server's agent CLI. Replies
    /// [`ServerMsg::TidiedDictation`]; an error leaves the text as heard.
    TidyDictation {
        text: String,
        /// Words the speaker uses (names, jargon), as spelled.
        vocabulary: Vec<String>,
        /// The end of the conversation so far (the agent's last reply),
        /// to tell misheard words apart; may be empty.
        context: String,
        /// The model alias, e.g. `sonnet` or `haiku`; empty: the default.
        model: String,
    },
    /// What this server still needs before sessions can run (Claude Code
    /// installed and logged in, git set up, GitHub connected...). Replies
    /// [`ServerMsg::Readiness`]; from then on the daemon pushes a fresh
    /// `Readiness` (`req_id` none) whenever it re-checks, e.g. after a
    /// setup terminal exits or a connector login finishes. `refresh`
    /// re-checks now instead of answering from the last check.
    GetReadiness {
        refresh: bool,
    },
    /// Run a [`SetupAction`] that needs a terminal (installing or logging
    /// in to Claude Code) as a setup terminal: a PTY on the server with no
    /// project or worktree. Replies [`ServerMsg::ToolStarted`]; `Attach`,
    /// `PtyInput` and `PtyResize` take its id like a session id. When it
    /// exits the daemon pushes [`ServerMsg::ToolUpdated`] and re-checks
    /// readiness. `ShareGitHubWithGit` runs without a terminal and replies
    /// `Readiness`; `ConnectGitHub` is [`ClientMsg::ConnectorLogin`].
    RunSetupAction {
        action: SetupAction,
    },
    /// Kill a setup terminal's process. Replies `Ok`; `NotFound` for an
    /// unknown id.
    StopTool {
        id: String,
    },
    /// `git config --global user.name` / `user.email` on the server.
    /// Replies [`ServerMsg::Readiness`]; `InvalidRequest` when either is
    /// empty.
    SetGitIdentity {
        name: String,
        email: String,
    },
    /// Accounts of every connector (GitHub today). Replies
    /// [`ServerMsg::Connectors`]; the daemon pushes a fresh list (`req_id`
    /// none) whenever one changes.
    ListConnectors,
    /// Start logging in to `provider` on `host` (its default host when
    /// `None`) with the device flow. Replies [`ServerMsg::Connectors`] with
    /// that account in [`ConnectorState::LoggingIn`] (the code to enter and
    /// where); the outcome is pushed. `NotFound` for an unknown provider.
    ConnectorLogin {
        provider: String,
        host: Option<String>,
    },
    /// Give up a login in progress. Replies [`ServerMsg::Connectors`].
    ConnectorCancelLogin {
        provider: String,
        host: String,
    },
    /// Log out of the account (for GitHub: `gh auth logout`, so the
    /// server's `gh` and git lose it too). Replies [`ServerMsg::Connectors`].
    ConnectorLogout {
        provider: String,
        host: String,
    },
    /// Token usage in `[from_hour, to_hour)` (hours since the Unix epoch,
    /// UTC), after the daemon reads what's new in the agents' logs.
    /// Replies [`ServerMsg::UsageHistory`].
    GetUsageHistory {
        from_hour: u64,
        to_hour: u64,
    },
    /// The run targets of a session's worktree or a project's main
    /// checkout: its `.vibe/run.toml`, or suggestions when it has none.
    /// Replies [`ServerMsg::RunProfile`].
    GetRunProfile {
        scope: RunScope,
    },
    /// Write the suggested targets the session's profile shows (it has no
    /// `.vibe/run.toml`) into its worktree as `.vibe/run.toml`, an
    /// ordinary change in the session's diff. Replies
    /// [`ServerMsg::RunProfile`] with the fresh profile; `Conflict` when
    /// the worktree has a `.vibe/run.toml` already or nothing is
    /// suggested. `InvalidRequest` for a [`RunScope::Project`]: the main
    /// checkout is never written to.
    SaveRunProfile {
        scope: RunScope,
    },
    /// Build and run `target` of the scope's profile, replacing the
    /// scope's current run. Replies [`ServerMsg::RunUpdated`]; attach to
    /// [`RunInfo::id`] for the live log. Changes are pushed.
    StartRun {
        scope: RunScope,
        target: String,
    },
    /// Stop the scope's run. Replies [`ServerMsg::RunUpdated`].
    StopRun {
        scope: RunScope,
    },
    /// Every current run (sessions' and projects'). Replies
    /// [`ServerMsg::Runs`].
    ListRuns,
    /// `index` of [`RunInfo::artifacts`] from `offset`. Replies
    /// [`ServerMsg::ArtifactChunk`] (at most [`UPDATE_CHUNK`] bytes).
    DownloadArtifact {
        run_id: String,
        index: u32,
        offset: u64,
    },
    /// Where the project's main checkout stands against `origin`: its
    /// branch, and commits ahead/behind as of the last fetch (with
    /// `fetch`, fetch first). Replies [`ServerMsg::BaseSync`].
    GetBaseSync {
        project_id: String,
        fetch: bool,
    },
    /// Push or pull (fast-forward only) the main checkout's branch to or
    /// from `origin`. Never done automatically. Replies
    /// [`ServerMsg::BaseSynced`].
    SyncBase {
        project_id: String,
        op: SyncOp,
    },
    // ---- Issue planner (protocol 20) ----
    /// The project's idea inbox. Replies [`ServerMsg::Inbox`].
    ListInbox {
        project_id: String,
    },
    /// Add an idea to the inbox, with files and pictures (protocol 27; at
    /// most [`attach::MAX_ATTACHMENTS`](crate::attach::MAX_ATTACHMENTS) of
    /// up to [`attach::MAX_ATTACHMENT`](crate::attach::MAX_ATTACHMENT)
    /// bytes, and the whole message must fit in one frame). The text may
    /// be empty when there is at least one attachment. Replies
    /// [`ServerMsg::Inbox`] (also pushed to every connection).
    AddIdea {
        project_id: String,
        text: String,
        #[serde(default)]
        attachments: Vec<IdeaUpload>,
    },
    /// One attachment of an inbox idea (e.g. to draw a thumbnail). Replies
    /// [`ServerMsg::FileContent`] with `path` = `name`; `NotFound` if the
    /// idea or the file is gone.
    GetIdeaAttachment {
        project_id: String,
        idea_id: String,
        name: String,
    },
    /// Remove an idea from the inbox. Replies [`ServerMsg::Inbox`] (also
    /// pushed).
    DeleteIdea {
        project_id: String,
        idea_id: String,
    },
    /// Rewrite an idea still waiting in the inbox (protocol 65): its text
    /// and files become `text` and `attachments` (send the kept files
    /// again; the same limits as [`ClientMsg::AddIdea`]). Refused
    /// (`InvalidRequest`) once a Plan thread picked it up. Replies
    /// [`ServerMsg::Inbox`] (also pushed).
    EditIdea {
        project_id: String,
        idea_id: String,
        text: String,
        #[serde(default)]
        attachments: Vec<IdeaUpload>,
    },
    /// Start a Plan thread: a chat-view session of kind
    /// [`SessionKind::Plan`] whose agent can only read and search, and
    /// shapes issue drafts through the planner tools. With `idea_id`, the
    /// idea is linked to the thread (and leaves the inbox list) and is
    /// sent as the first message; with `prompt`, that is. Replies
    /// [`ServerMsg::SessionCreated`].
    StartPlanThread {
        project_id: String,
        idea_id: Option<String>,
        prompt: Option<String>,
    },
    /// A Plan thread's drafts and spikes. Replies [`ServerMsg::Plan`].
    GetPlan {
        thread_id: String,
    },
    /// Create or replace a draft (by `draft.id`; an empty id makes a new
    /// one). Edits by the user; `issue_number`/`issue_url` are kept from
    /// the stored draft whatever is sent. Replies [`ServerMsg::Plan`]
    /// (also pushed as [`ServerMsg::PlanUpdated`]).
    SaveDraft {
        thread_id: String,
        draft: IssueDraft,
    },
    /// Delete a draft (its children become top-level). Replies
    /// [`ServerMsg::Plan`] (also pushed).
    DeleteDraft {
        thread_id: String,
        draft_id: String,
    },
    /// Publish drafts to GitHub: new ones are created, changed published
    /// ones are edited ("Push changes"). `draft_ids` empty = every draft of
    /// the thread; an epic's id includes its children. Parents go before
    /// children, then sub-issue links, then `Blocked by #N` numbers. A
    /// retry only creates what is missing. Replies [`ServerMsg::Plan`]
    /// once done (`PlanState::error` set if something failed); pushed
    /// while it runs (`publishing`).
    PublishDrafts {
        thread_id: String,
        draft_ids: Vec<String>,
    },
    /// Approve (start) or reject a proposed spike. Replies
    /// [`ServerMsg::Plan`] (also pushed); an approved spike's session is
    /// announced like any other session.
    DecideSpike {
        thread_id: String,
        spike_id: String,
        approve: bool,
    },
    /// Stop a running spike (findings so far are kept). Replies
    /// [`ServerMsg::Plan`].
    StopSpike {
        thread_id: String,
        spike_id: String,
    },
    /// Delete the thread's spike branches and worktrees (findings are
    /// kept). Replies [`ServerMsg::Plan`].
    CleanupSpikes {
        thread_id: String,
    },
    /// The project's open GitHub issues (cached; `refresh` fetches
    /// first). Replies [`ServerMsg::Issues`].
    ListIssues {
        project_id: String,
        refresh: bool,
    },
    /// Start work on an issue. For an epic with
    /// [`IssueSessionMode::PerChild`], one session per open child (in
    /// dependency order); otherwise one session for the issue (an epic's
    /// session closes the epic and all its children). With
    /// [`IssueSessionMode::Epic`] (protocol 25) that one session is a
    /// coordinator: its Claude runs each child through `epic-worker`
    /// sub-agents in waves that respect `blocked_by`, has `epic-reviewer`
    /// review each one and merges it into the session branch (a non-epic
    /// falls back to `Single`). Each session's first prompt carries the
    /// issue, its parent epic and a summary of its Plan thread. `chat`
    /// (protocol 33): the sessions start in the chat view instead of the
    /// console. Replies [`ServerMsg::Sessions`] with the new sessions.
    StartIssueSession {
        project_id: String,
        issue_number: u64,
        mode: IssueSessionMode,
        chat: bool,
    },
    /// Create a GitHub repository for a project that has no GitHub remote
    /// (`gh repo create --source`): it becomes the project's `origin`, and
    /// the current branch is pushed when there are commits. `name` is
    /// `name` or `owner/name` (an organization). Replies
    /// [`ServerMsg::Issues`], fetched again (also pushed).
    CreateGitHubRepo {
        project_id: String,
        name: String,
        private: bool,
        description: String,
    },
    // ---- Actions (protocol 21) ----
    /// The project's GitHub Actions workflow runs, newest first, fetched
    /// now (the view polls). `branch`: only that branch's runs. Replies
    /// [`ServerMsg::Actions`]; never fails (errors are fields).
    ListActions {
        project_id: String,
        branch: Option<String>,
    },
    /// The jobs (with their steps) of a run's latest attempt. Replies
    /// [`ServerMsg::ActionJobs`].
    ActionJobs {
        project_id: String,
        run_id: u64,
    },
    /// The tail of a job's log. Replies [`ServerMsg::ActionLog`].
    ActionLog {
        project_id: String,
        job_id: u64,
    },
    /// Re-run or cancel a run. Replies `Ok` once GitHub accepted it.
    ActionControl {
        project_id: String,
        run_id: u64,
        op: ActionOp,
    },
    // ---- Session plans (protocol 22) ----
    /// The live plan of a session started from GitHub issues: its issues
    /// and their task lists. `refresh` re-reads the issues from GitHub
    /// first (the Plan tab does on opening and every few minutes);
    /// otherwise a recent copy may be served. Replies
    /// [`ServerMsg::SessionPlan`].
    GetSessionPlan {
        session_id: String,
        refresh: bool,
    },
    /// Tick (or untick) one of an issue's tasks. Applied at once (pushed as
    /// [`ServerMsg::SessionPlanChanged`]), then written to the issue on
    /// GitHub in the background. Replies [`ServerMsg::SessionPlan`].
    SetPlanTask {
        session_id: String,
        issue: u64,
        task: PlanTaskRef,
        done: bool,
    },
    /// Add a task to the issue's "Found along the way" checklist (created
    /// when missing). Replies [`ServerMsg::SessionPlan`].
    AddFoundTask {
        session_id: String,
        issue: u64,
        text: String,
        done: bool,
    },
    // ---- Claude page (protocol 23) ----
    /// The daemon's `[claude]` options. Replies [`ServerMsg::ClaudeSettings`].
    GetClaudeSettings,
    /// Set `[claude]` in `config.toml` (comments kept): whether code
    /// sessions pass `--dangerously-skip-permissions`, and their `--model`
    /// (`None`: Claude's default). Applies to sessions started from now
    /// on. Replies [`ServerMsg::ClaudeSettings`]; `InvalidRequest` for a
    /// bad model name.
    SaveClaudeSettings {
        skip_permissions: bool,
        model: Option<String>,
    },
    /// Claude's instruction and memory files the IDE may edit: the global
    /// `~/.claude/CLAUDE.md`, and per project its `CLAUDE.md` and its
    /// auto-memory folder (`~/.claude/projects/<slug>/memory/*.md`).
    /// Replies [`ServerMsg::Memory`].
    ListMemory,
    /// Read one of [`ClientMsg::ListMemory`]'s files (by its `path`).
    /// Replies [`ServerMsg::MemoryFile`]; `NotFound` if it doesn't exist,
    /// `InvalidRequest` for a path outside those files.
    ReadMemory {
        path: String,
    },
    /// Write a memory file. `expected_sha` is the sha256 (lowercase hex)
    /// of what the client read: the write is refused with `Conflict` when
    /// the file changed since. `None` creates a new file (`AlreadyExists`
    /// if it exists). Replies [`ServerMsg::MemoryFile`] with the new sha.
    WriteMemory {
        path: String,
        text: String,
        expected_sha: Option<String>,
    },
    /// Delete a memory file; a memory in an auto-memory folder also loses
    /// its line in that folder's `MEMORY.md`. Replies [`ServerMsg::Memory`].
    DeleteMemory {
        path: String,
    },
    /// The user-scope MCP servers (`mcpServers` of `~/.claude.json`).
    /// With `health`, the daemon also runs `claude mcp list` (slow: it
    /// connects to every server) for their status. Replies
    /// [`ServerMsg::McpServers`].
    ListMcpServers {
        health: bool,
    },
    /// `claude mcp add-json --scope user <name> <json>`. Replies
    /// [`ServerMsg::McpServers`]; `InvalidRequest` for a bad name or a
    /// missing command / URL, `Conflict` if Claude refused it.
    AddMcpServer {
        server: McpServerSpec,
    },
    /// `claude mcp remove --scope user <name>`. Replies
    /// [`ServerMsg::McpServers`].
    RemoveMcpServer {
        name: String,
    },
    /// Open a setup terminal running interactive `claude` (with its normal
    /// permission prompts) asked to install the MCP server of the GitHub
    /// repository `url` and register it with `claude mcp add --scope
    /// user`. Replies [`ServerMsg::ToolStarted`]; its exit is pushed as
    /// [`ServerMsg::ToolUpdated`] (then list the servers again).
    InstallMcpFromGitHub {
        url: String,
    },
    /// Start (`on`) or stop receiving [`ServerMsg::SystemStats`] every few
    /// seconds (the top-bar system pill). The daemon samples only while
    /// some connection watches; disconnecting stops it too. Replies `Ok`.
    WatchSystem {
        on: bool,
    },
    // ---- Plugins (protocol 28) ----
    /// The plugins installed on the daemon host (`<state_dir>/plugins/`)
    /// and the projects' `.vibe/plugins.toml`. Replies
    /// [`ServerMsg::Plugins`].
    ListPlugins,
    /// Install a plugin from `source`: a git URL, optionally followed by
    /// `#<ref>` or `#<ref>:<subfolder>` (a branch, tag or commit; the
    /// plugin in a folder of the repository), a GitHub
    /// `https://github.com/<owner>/<repo>/tree/<ref>/<path>` link, or a
    /// folder on the daemon host. Validated before it goes into place.
    /// Replies [`ServerMsg::Plugins`] (also pushed as
    /// [`ServerMsg::PluginsChanged`]); `InvalidRequest` for an invalid
    /// plugin or a source that can't be fetched, `AlreadyExists` when a
    /// plugin of that name came from somewhere else.
    InstallPlugin {
        source: String,
    },
    /// Fetch an installed plugin again from its source and re-validate it;
    /// a failed update keeps the installed copy. Replies
    /// [`ServerMsg::Plugins`] (also pushed).
    UpdatePlugin {
        name: String,
    },
    /// Delete an installed (or broken) plugin's folder. Projects that
    /// enable it then report it missing. Replies [`ServerMsg::Plugins`]
    /// (also pushed).
    RemovePlugin {
        name: String,
    },
    /// Write the project's `.vibe/plugins.toml` in its main checkout with
    /// `enabled`, in that order, pinning each newly enabled plugin's
    /// version. When newly enabled plugins suggest Run targets and the
    /// checkout has no `.vibe/run.toml`, the suggestions are written there
    /// too ([`PluginList::wrote_run_profile`]); an existing one is never
    /// touched. When the checkout is on its default branch, the file(s)
    /// are then committed there, and nothing else
    /// ([`PluginList::committed`], or why not in
    /// [`PluginList::not_committed`]); never pushed. Replies
    /// [`ServerMsg::Plugins`] (also pushed); `InvalidRequest` for a bad
    /// plugin name.
    SetProjectPlugins {
        project_id: String,
        enabled: Vec<String>,
    },
    /// Run the install command of a plugin's requirement for the server's
    /// OS (`install.<os>` of a `[[requires]]`, see [`ReadinessItem::group`])
    /// as a setup terminal in the plugin's folder. Replies
    /// [`ServerMsg::ToolStarted`]; readiness is re-checked when it exits.
    /// `NotFound` for an unknown plugin or requirement, `Conflict` when it
    /// has no install command for this OS.
    InstallPluginRequirement {
        plugin: String,
        requirement: String,
    },
    /// How many commits ending the session with cleanup (and without
    /// `keep_branch`) would delete: those on its branch not on its base, 0
    /// once merged (protocol 30), and how many task ticks it would undo
    /// (protocol 33). Replies [`ServerMsg::UnmergedCommits`].
    UnmergedCommits {
        session_id: String,
    },
    // ---- Epic sub-issue stages (protocol 32) ----
    /// Set where a sub-issue of an Epic session stands ([`IssueStage`]):
    /// `Building` when the coordinator starts its worker, `Merged` once it
    /// merged the worker's branch (`note`: a line for the Plan tab, e.g.
    /// the reviewer's). Session state, not written to GitHub. Pushed as
    /// [`ServerMsg::SessionPlanChanged`]; replies [`ServerMsg::SessionPlan`].
    SetIssueStage {
        session_id: String,
        issue: u64,
        stage: IssueStage,
        note: Option<String>,
    },
    // ---- Claude Code plugins (protocol 35) ----
    /// Claude Code's installed plugins (`claude plugin list --json`, run
    /// from the home folder). Replies [`ServerMsg::ClaudePlugins`]; when
    /// the command fails or its output can't be read,
    /// [`ClaudePluginList::error`] says so.
    ListClaudePlugins,
    /// `claude plugin enable|disable <id> --scope user`. Replies
    /// [`ServerMsg::ClaudePlugins`]; `Conflict` with Claude's message if
    /// it refused.
    SetClaudePluginEnabled {
        id: String,
        enabled: bool,
    },
    /// `claude plugin update <id> --scope user`. Replies
    /// [`ServerMsg::ClaudePlugins`]; `Conflict` with Claude's message if
    /// it failed.
    UpdateClaudePlugin {
        id: String,
    },
    /// `claude plugin uninstall <id> --scope user`. Replies
    /// [`ServerMsg::ClaudePlugins`]; `Conflict` with Claude's message if
    /// it failed.
    UninstallClaudePlugin {
        id: String,
    },
    // ---- Claude Code plugin options (protocol 36) ----
    /// A plugin's `userConfig` options (`claude plugin configure <id>
    /// --json`; never a sensitive value). Replies
    /// [`ServerMsg::ClaudePluginConfig`]; `NotImplemented` before Claude
    /// Code 2.1.285.
    GetClaudePluginConfig {
        id: String,
    },
    /// Save option values (`--values-stdin`); options left out keep
    /// theirs. Replies [`ServerMsg::ClaudePluginConfig`], re-read, with
    /// [`ClaudePluginConfig::refused`] set when Claude refused them.
    SaveClaudePluginConfig {
        id: String,
        values: std::collections::BTreeMap<String, String>,
    },
    // ---- Claude Code plugin marketplaces (protocol 37) ----
    /// `claude plugin marketplace list --json`. Replies
    /// [`ServerMsg::ClaudeMarketplaces`].
    ListClaudeMarketplaces,
    /// `claude plugin marketplace add <source> --scope user`; `source` is
    /// `owner/repo`, a git URL or a path. Replies
    /// [`ServerMsg::ClaudeMarketplaces`]; `Conflict` with Claude's message.
    AddClaudeMarketplace {
        source: String,
    },
    /// `claude plugin marketplace remove <name>`. Replies
    /// [`ServerMsg::ClaudeMarketplaces`].
    RemoveClaudeMarketplace {
        name: String,
    },
    /// `claude plugin marketplace update <name>`. Replies
    /// [`ServerMsg::ClaudeMarketplaces`].
    UpdateClaudeMarketplace {
        name: String,
    },
    /// `claude plugin list --json --available`. Replies
    /// [`ServerMsg::ClaudeAvailablePlugins`].
    ListAvailableClaudePlugins,
    /// `claude plugin install <id> --scope user`. Replies
    /// [`ServerMsg::ClaudePlugins`], or
    /// [`ServerMsg::ClaudePluginNeedsConsent`] when the marketplace wants
    /// to run a command first: once the user accepted it, send this again
    /// with `accept_command` set to its `sha256`. Never runs it otherwise.
    InstallClaudePlugin {
        id: String,
        accept_command: Option<String>,
    },
    // ---- Claude setup profiles (protocol 38) ----
    /// This host's Claude setup as a [`ClaudeProfile`]: user-scope
    /// marketplaces, plugins (non-sensitive options), MCP servers and,
    /// when `include_instructions`, the global `CLAUDE.md`. MCP env and
    /// header values only when `include_secrets`. Replies
    /// [`ServerMsg::ClaudeProfileExported`].
    ExportClaudeProfile {
        include_secrets: bool,
        include_instructions: bool,
    },
    /// How `profile` compares with this host, item by item. Replies
    /// [`ServerMsg::ClaudeProfilePreview`].
    PreviewClaudeProfile {
        profile: Box<ClaudeProfile>,
    },
    /// Apply the `selected` items of `profile`: marketplace adds, plugin
    /// installs, options, enable / disable, MCP servers, then `CLAUDE.md`
    /// (`instructions_mode` when this host's differs). Never removes
    /// anything, except this host's `CLAUDE.md` text with
    /// [`ClaudeInstructionsMode::Replace`]. `secrets` fill (or override)
    /// secret values; `accept_commands` are the `sha256`s of marketplace
    /// install commands the user accepted. Replies
    /// [`ServerMsg::ClaudeProfileApplied`]; items already here are
    /// skipped, so it can be sent again after a consent.
    ApplyClaudeProfile {
        profile: Box<ClaudeProfile>,
        secrets: Vec<ClaudeProfileSecretValue>,
        selected: Vec<ClaudeProfileItemRef>,
        instructions_mode: ClaudeInstructionsMode,
        accept_commands: Vec<String>,
    },
    // ---- Feedback (protocol 41) ----
    /// Start a Feedback session: a chat-view session of kind
    /// [`SessionKind::Feedback`], with no project, whose Claude talks the
    /// user through a bug, feature request or feedback about Vibe IDE and
    /// proposes the issue (pushed as [`ServerMsg::FeedbackUpdated`]).
    /// `first_message` is its first chat message; `client_version` and
    /// `client_os` (e.g. `"0.1.0+build.57"`, `"windows x86_64"`) go in the
    /// report's Environment block. Replies [`ServerMsg::SessionCreated`].
    StartFeedback {
        first_message: String,
        client_version: String,
        client_os: String,
    },
    /// A Feedback session's report. Replies [`ServerMsg::Feedback`].
    GetFeedback {
        session_id: String,
    },
    /// File the Feedback session's proposed issue on the Vibe IDE
    /// repository. Nothing is filed without it, and only once: a report
    /// already sent is refused (`Conflict`). Replies
    /// [`ServerMsg::Feedback`] with [`FeedbackReport::sent`] set (also
    /// pushed); gh missing or logged out is a `Conflict` error (its message
    /// says to connect GitHub in Settings) and the report stays, to be
    /// sent again.
    SendFeedback {
        session_id: String,
    },
    /// "Include logs" ticked on a Feedback report (protocol 42): the
    /// daemon writes the redacted tails of the GUI's log (`gui_log`,
    /// already tail-cut and redacted with [`crate::redact`] by the GUI;
    /// `None` when it logs to stderr) and of its own `vibed.log` into the
    /// session's `logs.txt`, and tells Claude it may quote from them.
    /// Again to refresh them. Replies [`ServerMsg::Feedback`] (also
    /// pushed) with [`FeedbackReport::logs`] set; refused (`Conflict`)
    /// once sent.
    AttachFeedbackLogs {
        session_id: String,
        gui_log: Option<String>,
    },
    /// "Include logs" unticked (protocol 42): `logs.txt` is deleted and
    /// the proposal loses its `## Logs` section. Replies
    /// [`ServerMsg::Feedback`] (also pushed); refused (`Conflict`) once
    /// sent.
    DetachFeedbackLogs {
        session_id: String,
    },
    // ---- Schedules (protocol 43) ----
    /// The schedules on the daemon host (`<state>/schedules`), by name.
    /// Replies [`ServerMsg::Schedules`].
    ListSchedules,
    /// Save a schedule: a new one when `schedule.id` is empty (the daemon
    /// picks the id and `created_at`), else replace the one with that id.
    /// Replies [`ServerMsg::Schedules`] (also pushed to every connection).
    UpsertSchedule {
        schedule: Schedule,
    },
    /// Delete a schedule and its run history. Replies
    /// [`ServerMsg::Schedules`] (also pushed).
    DeleteSchedule {
        id: String,
    },
    /// Run a schedule's job now. `trigger` says who asks: the GUI's "Run
    /// now" ([`ScheduleTrigger::Manual`], runs even when disabled) or the
    /// OS scheduler through `vibed schedule fire <id>`
    /// ([`ScheduleTrigger::Timer`], refused with `Conflict` when the
    /// schedule is disabled). A run of it still going makes this a
    /// [`ScheduleRunStatus::Skipped`] run. Replies
    /// [`ServerMsg::ScheduleFired`] with the new run at once; the job
    /// goes on in the daemon and its end is pushed as
    /// [`ServerMsg::ScheduleRunFinished`].
    RunScheduleNow {
        id: String,
        trigger: ScheduleTrigger,
    },
    /// A schedule's kept runs, newest first. Replies
    /// [`ServerMsg::ScheduleRuns`].
    ListScheduleRuns {
        id: String,
    },
    /// The host scheduler's status and its jobs Vibe doesn't manage (the
    /// read-only "Other cron jobs" list; protocol 44). Replies
    /// [`ServerMsg::ForeignSchedules`].
    ListForeignSchedules,
    /// Turn a spoken or typed request ("every weekday at seven, give me
    /// the tech news") into a schedule with the server's agent CLI, to
    /// pre-fill the builder; nothing is saved (protocol 45). A project
    /// named in `text` is matched against the host's projects; when it
    /// names none the draft gets `project_hint` (a project id, e.g. the
    /// one picked in the builder). Replies [`ServerMsg::ScheduleDraft`];
    /// `InvalidRequest` when the text doesn't describe a schedule or the
    /// answer couldn't be used, `Internal` when the CLI couldn't run.
    DraftScheduleFromText {
        text: String,
        project_hint: Option<String>,
    },
    // ---- Notifications (protocol 48) ----
    /// The host's notification feed (the last [`NOTIFICATION_FEED_CAP`]
    /// the hub recorded, newest first). Replies
    /// [`ServerMsg::Notifications`].
    ListNotifications,
    /// Mark notifications read: those in `ids`, or every one when `ids` is
    /// empty. Unknown ids are ignored. Replies
    /// [`ServerMsg::Notifications`].
    MarkNotificationsRead {
        ids: Vec<String>,
    },
    /// The host's mute rules (`[notifications]` in `config.toml`).
    /// Replies [`ServerMsg::NotifySettings`].
    GetNotifySettings,
    /// Replace the host's mute rules (written to `config.toml`). A quiet
    /// range that isn't `HH:MM-HH:MM` is refused (`InvalidRequest`).
    /// Replies [`ServerMsg::NotifySettings`].
    SetNotifySettings(Box<NotifySettings>),
    /// Mute or unmute one project's notifications (its id in
    /// [`NotifySettings::muted_projects`]). Replies
    /// [`ServerMsg::NotifySettings`].
    SetProjectMuted {
        project_id: String,
        muted: bool,
    },
    // ---- Phone push (protocol 48) ----
    /// Post a test notification to the phone channel now, once, past the
    /// mute rules (and not recorded in the feed). Replies
    /// [`ServerMsg::NotifySettings`] (its `phone_status` updated) when it
    /// went through; an error saying why when it didn't (`InvalidRequest`
    /// while phone push is off, `Io` when the post failed).
    SendTestNotification,
    /// The user's presence at the computer this client runs on: sent as a
    /// heartbeat (every 15 to 30 s) and at once when it changes. While
    /// some client's heartbeat is fresh (under a minute old) and says the
    /// user is there (not locked, idle under
    /// [`PhoneSettings::idle_secs`]), phone pushes are held (with
    /// [`PhoneSettings::away_only`]); when the user leaves, the held
    /// prompts still waiting go out. Replies [`ServerMsg::Presence`].
    ReportPresence(Box<PresenceReport>),
    /// The "I'm away" switch: on, the phone gets everything at once (as if
    /// away) until a heartbeat shows the user active again after it, or it
    /// is turned off. Replies [`ServerMsg::Presence`].
    SetAway {
        away: bool,
    },
    /// List any folder on the daemon's host (protocol 52), for the "Add
    /// existing folder" browser. Unlike [`ClientMsg::ListDir`] it is not
    /// locked to a project or session root. `None` lists the daemon user's
    /// home folder. Replies [`ServerMsg::HostDirListing`].
    BrowseHost {
        path: Option<String>,
    },
    // ---- Teammates' pull requests (protocol 53) ----
    /// The project's open GitHub pull requests (cached; `refresh` fetches
    /// first). Replies [`ServerMsg::PullRequests`].
    ListPullRequests {
        project_id: String,
        refresh: bool,
    },
    /// Start a session on an open pull request's head branch: the branch
    /// is fetched from `origin` and the worktree made on it (tracking
    /// `origin/<head>`), the session titled with the PR's title and linked
    /// to its closing issues, and the PR attached so a merge as PR pushes
    /// onto it. PRs from forks are refused (`InvalidRequest`); a head
    /// branch checked out in another worktree is a `Conflict`. `agent` and
    /// `chat` as in [`ClientMsg::CreateSession`] /
    /// [`ClientMsg::StartIssueSession`].
    ///
    /// `transcript` (protocol 57; it replaced `resume: bool`) says what
    /// to do with a teammate's Claude conversation shared on the branch
    /// (see [`ClientMsg::SetProjectShareTranscripts`]): the one of Claude
    /// session `transcript_session` when given, else the newest. When it
    /// is wanted but there is none (or it can't be read), the session
    /// starts fresh with the reason in [`SessionInfo::warnings`]. Replies
    /// [`ServerMsg::Sessions`] with the new session.
    StartPrSession {
        project_id: String,
        number: u64,
        agent: Option<String>,
        chat: bool,
        transcript: PrTranscript,
        transcript_session: Option<String>,
    },
    /// Turn sharing of the project's sessions' Claude transcripts on or off
    /// (protocol 54; off by default). While on, every PR push from Vibe
    /// also pushes a redacted copy of the session's transcript to the
    /// hidden ref `refs/vibe/transcripts/<branch>/<session-id>` on
    /// `origin`. Replies `Ok`; `ListProjects` / `OpenProject` then show it
    /// in [`ProjectInfo::share_transcripts`].
    SetProjectShareTranscripts {
        project_id: String,
        share: bool,
    },
    // ---- Import from GitHub (protocol 55) ----
    /// The GitHub repos the server's `gh` account can reach: its own and
    /// its organizations', most recently updated first (cached for a few
    /// minutes). `query`: only those whose name or description contains it
    /// (case-insensitive). Replies [`ServerMsg::GithubRepos`]; an error
    /// when `gh` is missing or not logged in.
    ListGithubRepos {
        query: Option<String>,
    },
    /// Clone a GitHub repo into the projects root and open it as a project.
    /// `repo`: `owner/repo`, an `https://github.com/owner/repo(.git)` URL
    /// or an SSH URL. `name`: the folder (and project id), validated like
    /// [`ClientMsg::CreateProject`]'s; `None` takes the repo's name.
    /// `trust` as for [`ClientMsg::AddExistingProject`]. While it runs, the
    /// requesting connection gets [`ServerMsg::ImportProgress`] lines.
    /// Replies [`ServerMsg::ProjectOpened`] once cloned; `InvalidRequest`
    /// for input that isn't a GitHub repo, `AlreadyExists` when the folder
    /// is taken. A failed clone leaves no folder behind.
    ImportGithubProject {
        repo: String,
        name: Option<String>,
        trust: bool,
    },
    // ---- Run processes (protocol 58) ----
    /// Start (`on`) or stop receiving [`ServerMsg::RunProcesses`] for run
    /// `run_id` ([`RunInfo::id`]) every few seconds: every live process of
    /// its tree (orphans whose parent exited included) and, for a
    /// container run, its container. The daemon samples only while some
    /// connection watches; disconnecting stops it too. Replies `Ok` (an
    /// unknown or finished run is sampled as empty).
    WatchRun {
        run_id: String,
        on: bool,
    },
    // ---- Windows Dev Drive wizard (protocol 60) ----
    /// Check whether this host can make a VHDX Dev Drive, and with what:
    /// Windows 11 build 22621 or later, `Format-Volume -DevDrive`, and for
    /// `spec` (or, when `None`, a suggested one) a valid VHDX path on a
    /// fixed NTFS/ReFS drive with room for the size, a free letter and a
    /// valid label. Replies [`ServerMsg::DevDrivePreflight`]; on a host
    /// that isn't native Windows it says so (`windows: false`), it never
    /// fails for that.
    DevDrivePreflight {
        spec: Option<crate::DevDriveSpec>,
    },
    /// Make the Dev Drive: the spec is checked as in
    /// [`ClientMsg::DevDrivePreflight`] (`InvalidRequest` with the failing
    /// checks' reasons), then a PowerShell script runs as administrator
    /// (the user gets one UAC prompt) that creates and attaches the
    /// growable VHDX with diskpart, initializes it as GPT, makes the
    /// partition with the letter, formats it with `Format-Volume
    /// -DevDrive`, and registers a startup task that re-attaches it after
    /// a reboot. While it runs the requesting connection gets
    /// [`ServerMsg::DevDriveProgress`] lines. Replies
    /// [`ServerMsg::DevDriveCreated`]; on failure an `Io` error naming the
    /// step that failed, its error and what was undone (a half-made drive
    /// is detached and deleted, the startup task removed). A declined UAC
    /// prompt is an `Io` error saying so. `InvalidRequest` off Windows,
    /// `Conflict` while another one is being made.
    CreateDevDrive {
        spec: crate::DevDriveSpec,
    },
    // ---- Dev Drive health (protocol 62) ----
    /// How the Dev Drives Vibe made are doing: the ones it remembered when
    /// it made them and the ones its re-attach tasks in `\Vibe\` attach
    /// (drives made before it remembered them). For each: is the VHDX
    /// there and attached, is the letter mounted, the volume's health, the
    /// re-attach task (its version, last run and result) and its log's
    /// last lines, and what's wrong with which fix. Replies
    /// [`ServerMsg::DevDriveStatus`]; on a host that isn't native Windows
    /// `windows: false` and no drives, never an error. Takes a second or
    /// two (PowerShell).
    DevDriveStatus,
    /// Run `action` on the Dev Drive whose VHDX is `vhdx_path` (one from
    /// [`ClientMsg::DevDriveStatus`]), as administrator: one UAC prompt.
    /// While it runs the connection gets [`ServerMsg::DevDriveProgress`]
    /// lines. Replies [`ServerMsg::DevDriveActionDone`] with the log and
    /// the status after it; an `Io` error when it failed (or the prompt
    /// was declined), `NotFound` for a VHDX Vibe doesn't know,
    /// `InvalidRequest` off Windows, `Conflict` while another Dev Drive
    /// script runs.
    DevDriveAction {
        vhdx_path: String,
        action: crate::DevDriveAction,
    },
    /// Make `path` (absolute; made when missing) the folder new projects
    /// go in, e.g. a new Dev Drive's `X:\vibed` (protocol 60). Written to
    /// `config.toml` as `projects_root`; it takes effect the next time the
    /// daemon starts. The projects in the current folder stay where they
    /// are and stay listed under the same ids (registered as external
    /// ones). Replies [`ServerMsg::ProjectsRootSet`]; `InvalidRequest` for
    /// a relative path, `Io` when the folder can't be made.
    SetProjectsRoot {
        path: String,
    },
    // ---- Move a project (protocol 60) ----
    /// Move project `project_id`'s folder (its git data included) to
    /// `dest`: the new project folder itself, which must not exist yet, in
    /// a folder that does, outside the projects root. Refused (`Conflict`,
    /// naming them) while the project has live sessions. The folder is
    /// copied (robocopy on Windows), the copy checked (`git status` works,
    /// `HEAD` matches), then the project re-registered there under the same
    /// id (so its history, plans and settings stay), and `git worktree
    /// prune` run in it. The original stays until
    /// [`ClientMsg::DeleteOldProjectCopy`]; a failed move removes the
    /// partial copy and changes nothing else. While it runs, the requesting
    /// connection gets [`ServerMsg::MoveProgress`]. Replies
    /// [`ServerMsg::ProjectMoved`].
    MoveProject {
        project_id: String,
        dest: String,
    },
    /// Delete `old_path`, a folder a [`ClientMsg::MoveProject`] of
    /// `project_id` left behind (its [`ProjectMove::old_path`]). Only such
    /// a folder can be deleted this way, and only while it is no project's
    /// folder (nor holds or is inside one): else `Invalid`, and it is no
    /// longer recorded as an old copy. Old copies the user kept stay
    /// recorded. Replies `Ok`; `NotFound` when `old_path` isn't recorded.
    DeleteOldProjectCopy {
        project_id: String,
        old_path: String,
    },
    // ---- Repo health (protocol 62) ----
    /// Check project `project_id`'s repo for damage a crash leaves:
    /// unreadable `.git/config`, `HEAD`, index, refs, `packed-refs`,
    /// worktree links (its sessions' worktrees included), stale locks;
    /// then `git fsck --connectivity-only` when those pass. Read-only.
    /// Replies [`ServerMsg::RepoHealth`].
    CheckRepo {
        project_id: String,
    },
    /// Repair what [`ClientMsg::CheckRepo`] finds: the config from the
    /// copy the daemon saved while it was good (else a minimal one with
    /// `origin`), `HEAD` pointed at its branch again, the index rebuilt
    /// (files on disk kept), refs restored from their reflogs, worktree
    /// links fixed. Every replaced file is moved to
    /// `.git/vibe-repair-<time>/`, none deleted. Missing objects are only
    /// reported. Replies [`ServerMsg::RepoRepaired`].
    RepairRepo {
        project_id: String,
    },
    // ---- Lost sessions (protocol 62) ----
    /// Sessions of `project_id` that are no longer in the daemon's list
    /// (nor its archive) but can be brought back: a worktree folder named
    /// by a session id under the project's worktree roots, a registered
    /// git worktree there or on a `vibe/*` branch, or a Claude transcript
    /// of such a worktree. Replies [`ServerMsg::LostSessions`].
    FindLostSessions {
        project_id: String,
    },
    /// Bring lost session `id` of `project_id` back (one of
    /// [`ServerMsg::LostSessions`]): its worktree adopted (repaired with
    /// `git worktree repair` when its links are broken), re-created on its
    /// branch when the folder is gone, or made on a new branch from the
    /// default branch when only the transcript is left. Listed as exited:
    /// `RestartSession` resumes its conversation. Replies
    /// [`ServerMsg::SessionCreated`]; `NotFound` when it isn't lost.
    RecoverSession {
        project_id: String,
        id: String,
    },
    // ---- Editable session plans (protocol 63) ----
    /// Change a running session's issues: `add` goes to the end of the
    /// list in the order given, `remove` is taken out. Adding one already
    /// there, or removing one that isn't, is a no-op. Added numbers must
    /// be issues of the project's GitHub repo (`InvalidRequest`, "#N isn't
    /// an issue on owner/repo"). Refused (`InvalidRequest`) for Epic
    /// sessions, ended sessions and non-code sessions. Ticks made on a
    /// removed issue stay on GitHub. Replies `SessionUpdated` (also pushed
    /// to every connection); the new plan is pushed as
    /// [`ServerMsg::SessionPlanChanged`].
    SetSessionIssues {
        session_id: String,
        add: Vec<u64>,
        remove: Vec<u64>,
    },
    // ---- Plan proposals (protocol 64) ----
    /// Suggest an issue for the session's plan (the session's agent does,
    /// through its plan tools): it waits in [`SessionPlan::proposals`]
    /// for the user's OK. Nothing is filed or added until it is accepted.
    /// An `Existing` one must be an issue of the project's repo that isn't
    /// in the plan; the same issue (or a new one with the same title)
    /// isn't proposed twice. Refused for Epic and ended sessions.
    /// Replies [`ServerMsg::SessionPlan`] (also pushed).
    ProposePlanIssue {
        session_id: String,
        kind: PlanProposalKind,
        reason: Option<String>,
    },
    /// Accept a proposal: a `New` one is filed on GitHub (with `edit`'s
    /// title, body and labels when given), then added to the session's
    /// issues; an `Existing` one is just added. A failed filing keeps the
    /// proposal with [`PlanProposal::error`] set (and replies the error).
    /// Replies [`ServerMsg::SessionPlan`]; the session is pushed as
    /// `SessionUpdated`. `NotFound` when there's no such proposal.
    AcceptPlanProposal {
        session_id: String,
        id: String,
        edit: Option<ProposalEdit>,
    },
    /// Drop a proposal. Replies [`ServerMsg::SessionPlan`] (also pushed);
    /// `NotFound` when there's no such proposal.
    DiscardPlanProposal {
        session_id: String,
        id: String,
    },
    // ---- Jarvis (protocol 66) ----
    /// What a session (or Plan thread) is about, for Jarvis's gist cards:
    /// its first prompt and its latest messages, from its chat log, else
    /// its Claude transcript. Replies [`ServerMsg::SessionDigest`];
    /// `NotFound` for an unknown session.
    SessionDigest {
        session_id: String,
    },
    /// Search the conversations of every session (live ones and the
    /// archived, ended ones whose Claude transcript is still there) for
    /// `query`'s words, case-insensitively: Jarvis's fallback when no gist
    /// card matches. Best first, at most `limit` (at most 50). Replies
    /// [`ServerMsg::TranscriptHits`].
    SearchTranscripts {
        query: String,
        limit: u32,
    },
}

/// What [`ClientMsg::StartPrSession`] does with a teammate's shared Claude
/// conversation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PrTranscript {
    /// Leave it: a fresh conversation, nothing looked up.
    #[default]
    Ignore,
    /// Show it read-only in the chat log, under a [`ChatEvent::Divider`],
    /// above a fresh conversation.
    Show,
    /// Take it over (its id and transcript, moved to the new worktree):
    /// Claude carries on with it.
    Resume,
}

/// One client's [`ClientMsg::ReportPresence`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresenceReport {
    /// The reporting app instance (random per run): each client's latest
    /// heartbeat counts.
    pub client: String,
    /// Seconds since the last keyboard or mouse input anywhere on that
    /// computer (the OS's idle time; the app's own input where the OS
    /// can't say).
    pub idle_secs: u32,
    /// The screen is locked (or the computer just woke from sleep and
    /// nobody has touched it yet).
    pub locked: bool,
}

/// The host's view of the user ([`ServerMsg::Presence`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresenceState {
    /// Nobody is at a computer (no fresh heartbeat saying so), or "I'm
    /// away" is on: phone pushes go out at once.
    pub away: bool,
    /// The "I'm away" switch ([`ClientMsg::SetAway`]) is on.
    pub manual_away: bool,
    /// Phone pushes held while the user is at the computer.
    pub held: u32,
}

/// Which task [`ClientMsg::SetPlanTask`] means.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlanTaskRef {
    /// Position in [`PlanIssue::tasks`], from 0.
    Task(u32),
    /// Position in [`PlanIssue::found`], from 0.
    Found(u32),
    /// The task's exact text (tasks first, then found tasks; case is
    /// ignored when nothing matches exactly).
    Text(String),
}

/// What [`ClientMsg::ActionControl`] does to a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ActionOp {
    /// Re-run every job.
    Rerun,
    /// Re-run the failed jobs (and what depends on them).
    RerunFailed,
    Cancel,
}

/// What [`ClientMsg::SyncBase`] does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SyncOp {
    Push,
    Pull,
}

/// Bytes per [`ServerMsg::UpdateChunk`].
pub const UPDATE_CHUNK: usize = 1024 * 1024;

/// Responses and events sent from the daemon to the client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServerMsg {
    Welcome {
        version: u32,
        daemon_version: String,
        host: String,
        projects_root: String,
        /// Agents `CreateSession.agent` may name.
        agents: Vec<AgentInfo>,
        /// Agent used when `CreateSession.agent` is `None`.
        default_agent: String,
    },
    Projects(Vec<ProjectInfo>),
    ProjectOpened(ProjectInfo),
    Sessions(Vec<SessionInfo>),
    SessionCreated(SessionInfo),
    /// PTY output for `session_id` will now arrive as `PtyData` frames on `channel`.
    Attached {
        session_id: String,
        channel: u32,
        /// Byte offset of the first `PtyData` frame that will follow.
        replay_from: u64,
        /// Optional serialized terminal snapshot when replay is not possible.
        #[serde(with = "serde_bytes")]
        snapshot: Option<Vec<u8>>,
    },
    SessionUpdated(SessionInfo),
    AgentEvent {
        session_id: String,
        event: AgentEvent,
    },
    DiffResult(DiffResult),
    DirListing {
        path: String,
        entries: Vec<DirEntry>,
    },
    FileContent {
        path: String,
        #[serde(with = "serde_bytes")]
        bytes: Vec<u8>,
        is_binary: bool,
    },
    MergeResult(MergeResult),
    Ok,
    Pong,
    Error {
        code: ErrorCode,
        message: String,
    },
    /// Reply to [`ClientMsg::ExpandDiff`]: `rows` for
    /// [`DiffMode::Unified`], `split` for [`DiffMode::SideBySide`] (the
    /// other is empty). No hunk headers or collapsed rows, just the lines.
    DiffRows {
        session_id: String,
        path: String,
        rows: Vec<DiffRow>,
        split: Vec<SplitRow>,
    },
    /// Reply to [`ClientMsg::MergePreview`] (boxed: it's large, and boxing
    /// doesn't change the encoding).
    MergePreview(Box<MergePreview>),
    /// Reply to [`ClientMsg::PrStatus`].
    PrStatus(PrStatus),
    /// Reply to [`ClientMsg::ListArchived`], newest first.
    Archived(Vec<ArchivedSession>),
    /// A new entry of a chat-view session's conversation, pushed to every
    /// connection. `seq` is its position in the session's chat log
    /// (strictly increasing per session); a client that sees a gap (or
    /// reconnects) re-syncs with [`ClientMsg::ChatHistory`].
    ChatEvent {
        session_id: String,
        seq: u64,
        event: ChatEvent,
    },
    /// Reply to [`ClientMsg::ChatHistory`]: entries oldest first;
    /// `has_more` when older entries exist before the first one.
    ChatHistory {
        session_id: String,
        events: Vec<ChatEntry>,
        has_more: bool,
    },
    /// Reply to [`ClientMsg::ListAgents`] and the agent-editing requests.
    Agents {
        agents: Vec<AgentInfo>,
        /// Agent used when `CreateSession.agent` is `None` and the project
        /// has no default of its own.
        default_agent: String,
    },
    /// Reply to [`ClientMsg::CheckUpdate`], and pushed when the daemon's
    /// update state changes (boxed: it's large, and boxing doesn't change
    /// the encoding).
    UpdateInfo(Box<UpdateInfo>),
    /// Reply to [`ClientMsg::DownloadUpdate`]: `bytes` of the installer
    /// from `offset`, `total` bytes in all. Empty only at `offset == total`.
    UpdateChunk {
        build: u64,
        offset: u64,
        #[serde(with = "serde_bytes")]
        bytes: Vec<u8>,
        total: u64,
    },
    /// Reply to [`ClientMsg::TidyDictation`].
    TidiedDictation {
        text: String,
    },
    /// Reply to [`ClientMsg::GetReadiness`], `SetGitIdentity` and
    /// `RunSetupAction { ShareGitHubWithGit }`; also pushed after every
    /// re-check once the client asked.
    Readiness(Box<Readiness>),
    /// Reply to [`ClientMsg::RunSetupAction`]: attach to `id` for its
    /// output.
    ToolStarted(ToolTerminal),
    /// A setup terminal changed (it printed a link, or exited), pushed to
    /// every connection.
    ToolUpdated(ToolTerminal),
    /// Reply to the connector requests; pushed when an account changes.
    Connectors(Vec<ConnectorStatus>),
    /// The latest plan limits per agent account. Pushed on connect and
    /// whenever a running agent reports new ones.
    UsageLimits(UsageLimits),
    /// Reply to [`ClientMsg::GetUsageHistory`] (boxed: it's large).
    UsageHistory(Box<UsageHistory>),
    /// Reply to [`ClientMsg::GetRunProfile`].
    RunProfile(Box<RunProfileInfo>),
    /// Reply to [`ClientMsg::StartRun`] / [`ClientMsg::StopRun`]; pushed
    /// to every connection whenever a run changes.
    RunUpdated(RunInfo),
    /// Reply to [`ClientMsg::ListRuns`].
    Runs(Vec<RunInfo>),
    /// Reply to [`ClientMsg::DownloadArtifact`]. Empty only at
    /// `offset == total`.
    ArtifactChunk {
        run_id: String,
        index: u32,
        offset: u64,
        #[serde(with = "serde_bytes")]
        bytes: Vec<u8>,
        total: u64,
    },
    /// Reply to [`ClientMsg::GetBaseSync`].
    BaseSync(BaseSync),
    /// Reply to [`ClientMsg::SyncBase`]: what happened, and where it
    /// stands now. `ok: false` carries git's message (nothing pushed or
    /// pulled).
    BaseSynced {
        ok: bool,
        message: String,
        sync: BaseSync,
    },
    // ---- Issue planner (protocol 20) ----
    /// Reply to the inbox requests; pushed to every connection when a
    /// project's inbox changes.
    Inbox {
        project_id: String,
        ideas: Vec<InboxIdea>,
    },
    /// Reply to the plan requests.
    Plan(Box<PlanState>),
    /// A Plan thread's drafts or spikes changed (the planner used a tool,
    /// the user edited, a publish or spike moved on). Pushed to every
    /// connection.
    PlanUpdated(Box<PlanState>),
    /// Reply to [`ClientMsg::ListIssues`]; pushed after a background
    /// refresh (e.g. after a publish).
    Issues(Box<IssueList>),
    // ---- Actions (protocol 21) ----
    /// Reply to [`ClientMsg::ListActions`].
    Actions(Box<ActionList>),
    /// Reply to [`ClientMsg::ActionJobs`].
    ActionJobs {
        project_id: String,
        run_id: u64,
        jobs: Vec<ActionJob>,
    },
    /// Reply to [`ClientMsg::ActionLog`]: the last lines, timestamps and
    /// colour codes stripped.
    ActionLog {
        project_id: String,
        job_id: u64,
        text: String,
    },
    // ---- Session plans (protocol 22) ----
    /// Reply to the session plan requests.
    SessionPlan(Box<SessionPlan>),
    /// A session's plan changed (a task ticked or added, a write reached
    /// GitHub or failed, a refresh saw edits made on GitHub). Pushed to
    /// every connection.
    SessionPlanChanged(Box<SessionPlan>),
    // ---- Claude page (protocol 23) ----
    /// Reply to [`ClientMsg::GetClaudeSettings`] / `SaveClaudeSettings`.
    ClaudeSettings {
        skip_permissions: bool,
        model: Option<String>,
        /// Suggestions for the model picker (aliases, then full ids); any
        /// other name may be typed.
        models: Vec<String>,
    },
    /// Reply to [`ClientMsg::ListMemory`] and `DeleteMemory`.
    Memory(Box<MemoryList>),
    /// Reply to [`ClientMsg::ReadMemory`] and `WriteMemory`.
    MemoryFile {
        path: String,
        text: String,
        /// sha256 (lowercase hex) of `text`, for the next `WriteMemory`.
        sha: String,
    },
    /// Reply to the MCP server requests.
    McpServers(Box<McpList>),
    /// Server load and Vibe's share of it, pushed every few seconds while
    /// the connection watches ([`ClientMsg::WatchSystem`]).
    SystemStats(Box<SystemStats>),
    // ---- Plugins (protocol 28) ----
    /// Reply to the plugin requests.
    Plugins(Box<PluginList>),
    /// The installed plugins or a project's enabled ones changed (any
    /// client's plugin request). Pushed to every connection.
    PluginsChanged(Box<PluginList>),
    /// Reply to [`ClientMsg::UnmergedCommits`] (protocol 30).
    UnmergedCommits {
        session_id: String,
        /// The branch the session merges into.
        base: String,
        count: u32,
        /// Tasks it ticked on GitHub that ending it this way unticks
        /// (protocol 33).
        ticks: u32,
    },
    /// Reply to the Claude Code plugin requests (protocol 35).
    ClaudePlugins(Box<ClaudePluginList>),
    /// Reply to the Claude Code plugin option requests (protocol 36).
    ClaudePluginConfig(Box<ClaudePluginConfig>),
    /// Reply to the Claude Code marketplace requests (protocol 37).
    ClaudeMarketplaces(Box<ClaudeMarketplaceList>),
    /// Reply to [`ClientMsg::ListAvailableClaudePlugins`] (protocol 37).
    ClaudeAvailablePlugins(Box<ClaudeAvailableList>),
    /// [`ClientMsg::InstallClaudePlugin`] stopped: the marketplace installs
    /// `id` by running `command` (protocol 37). Nothing ran.
    ClaudePluginNeedsConsent {
        id: String,
        command: String,
        sha256: String,
    },
    /// Reply to [`ClientMsg::ExportClaudeProfile`] (protocol 38).
    ClaudeProfileExported(Box<ClaudeProfileExport>),
    /// Reply to [`ClientMsg::PreviewClaudeProfile`] (protocol 38).
    ClaudeProfilePreview(Box<ClaudeProfilePreview>),
    /// Reply to [`ClientMsg::ApplyClaudeProfile`] (protocol 38).
    ClaudeProfileApplied(Box<ClaudeProfileApplied>),
    /// Reply to [`ClientMsg::GetFeedback`] and
    /// [`ClientMsg::SendFeedback`] (protocol 41).
    Feedback(Box<FeedbackReport>),
    /// A Feedback session's report changed (Claude proposed or revised the
    /// issue, or it was sent). Pushed to every connection (protocol 41).
    FeedbackUpdated(Box<FeedbackReport>),
    /// Reply to [`ClientMsg::ListSchedules`], [`ClientMsg::UpsertSchedule`]
    /// and [`ClientMsg::DeleteSchedule`]; pushed to every connection when a
    /// schedule is saved or deleted (protocol 43).
    Schedules(Vec<ScheduleInfo>),
    /// Reply to [`ClientMsg::RunScheduleNow`]: the run it started (status
    /// `Running`) or recorded as `Skipped` (protocol 43).
    ScheduleFired(Box<ScheduleRun>),
    /// Reply to [`ClientMsg::ListScheduleRuns`]: newest first (protocol
    /// 43). Older runs' output may be cut to its end so the reply stays a
    /// few MB.
    ScheduleRuns {
        id: String,
        runs: Vec<ScheduleRun>,
    },
    /// A schedule's job started. Pushed to every connection (protocol 43).
    ScheduleRunStarted(Box<ScheduleRun>),
    /// A schedule's run ended (or was skipped). Pushed to every
    /// connection (protocol 43).
    ScheduleRunFinished(Box<ScheduleRun>),
    /// Reply to [`ClientMsg::ListForeignSchedules`] (protocol 44).
    ForeignSchedules {
        /// Whether the schedules will fire on their own, and if not why.
        status: SchedulerStatus,
        entries: Vec<ForeignSchedule>,
    },
    /// Reply to [`ClientMsg::DraftScheduleFromText`] (protocol 45).
    ScheduleDraft(Box<ScheduleDraft>),
    /// Reply to [`ClientMsg::ListNotifications`] and
    /// [`ClientMsg::MarkNotificationsRead`] (protocol 48).
    Notifications(Box<NotificationFeed>),
    /// Reply to the notification settings requests (protocol 48).
    NotifySettings(Box<NotifySettings>),
    /// Reply to [`ClientMsg::ReportPresence`] and [`ClientMsg::SetAway`]
    /// (protocol 48).
    Presence(PresenceState),
    /// The hub posted a notification whose GUI channel isn't muted
    /// (protocol 48). Pushed to every connection; clients show it (toast,
    /// OS notification) as they see fit.
    NotificationPosted(Box<Notification>),
    /// Reply to [`ClientMsg::BrowseHost`] (protocol 52).
    HostDirListing {
        /// The absolute, normalized folder that was listed.
        path: String,
        /// `None` at a filesystem root.
        parent: Option<String>,
        /// The drive roots on Windows (`C:\`, `D:\`...); `["/"]` on Unix.
        roots: Vec<String>,
        /// Folders first, then by name; hidden entries included.
        entries: Vec<HostDirEntry>,
    },
    /// Reply to [`ClientMsg::ListPullRequests`] (protocol 53).
    PullRequests {
        project_id: String,
        prs: Vec<PullRequestInfo>,
    },
    /// Reply to [`ClientMsg::ListGithubRepos`] (protocol 55).
    GithubRepos {
        repos: Vec<GithubRepoInfo>,
    },
    /// A progress line of a running [`ClientMsg::ImportGithubProject`]
    /// (git's own, e.g. "Receiving objects:  42% (420/1000)"). Pushed to
    /// the connection that asked (protocol 55).
    ImportProgress {
        /// The canonical `owner/repo` being cloned.
        repo: String,
        line: String,
    },
    /// A sample of a run's processes, pushed every few seconds while the
    /// connection watches the run ([`ClientMsg::WatchRun`], protocol 58).
    RunProcesses(Box<RunProcesses>),
    /// Reply to [`ClientMsg::DevDrivePreflight`] (protocol 60).
    DevDrivePreflight(Box<crate::DevDrivePreflight>),
    /// A line of a running [`ClientMsg::CreateDevDrive`]'s log, pushed to
    /// the connection that asked (protocol 60).
    DevDriveProgress {
        line: String,
    },
    /// Reply to [`ClientMsg::CreateDevDrive`] (protocol 60).
    DevDriveCreated(Box<crate::DevDriveCreated>),
    /// Reply to [`ClientMsg::DevDriveStatus`] (protocol 62).
    DevDriveStatus(Box<crate::DevDriveReport>),
    /// Reply to [`ClientMsg::DevDriveAction`] (protocol 62).
    DevDriveActionDone(Box<crate::DevDriveActionDone>),
    /// Reply to [`ClientMsg::SetProjectsRoot`] (protocol 60).
    ProjectsRootSet {
        /// The new projects folder, used from the next daemon start.
        path: String,
        /// Projects of the old folder registered now so they stay listed.
        kept: Vec<String>,
    },
    /// A project's [`ProjectStorage`] was (re)probed, pushed to every
    /// client (protocol 60). `ListProjects` / `OpenProject` carry the
    /// last probe, or `None` while the first one runs; this follows.
    ProjectStorage {
        project_id: String,
        storage: ProjectStorage,
    },
    /// Progress of a running [`ClientMsg::MoveProject`]: bytes copied so
    /// far out of the folder's total. Pushed to the connection that asked,
    /// a few times a second at most (protocol 60).
    MoveProgress {
        project_id: String,
        copied: u64,
        total: u64,
    },
    /// Reply to [`ClientMsg::MoveProject`] (protocol 60).
    ProjectMoved(Box<ProjectMove>),
    /// Reply to [`ClientMsg::CheckRepo`] (protocol 62).
    RepoHealth(Box<crate::RepoHealth>),
    /// Reply to [`ClientMsg::RepairRepo`] (protocol 62).
    RepoRepaired(Box<crate::RepoRepair>),
    /// Reply to [`ClientMsg::FindLostSessions`] (protocol 62), most
    /// recently active first.
    LostSessions {
        project_id: String,
        sessions: Vec<LostSession>,
    },
    /// Reply to [`ClientMsg::SessionDigest`] (protocol 66).
    SessionDigest(Box<SessionDigest>),
    /// Reply to [`ClientMsg::SearchTranscripts`] (protocol 66).
    TranscriptHits {
        query: String,
        hits: Vec<TranscriptHit>,
    },
}

/// A session whose conversation matched a [`ClientMsg::SearchTranscripts`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptHit {
    pub session_id: String,
    pub project_id: String,
    pub title: Option<String>,
    pub branch: String,
    /// It ended (found among the archived sessions).
    pub ended: bool,
    /// How many of the query's words it has, then how often (higher is
    /// better).
    pub score: u32,
    /// How many of the query's words it has.
    pub words: u32,
    /// A few matching passages, `User: ...` / `Agent: ...`, each at most
    /// about 300 bytes.
    pub snippets: Vec<String>,
}

/// What a session is about ([`ClientMsg::SessionDigest`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionDigest {
    pub session_id: String,
    /// The first message the user sent (at most 4 KiB); `None` when none
    /// is known (a console session without a transcript yet).
    pub first_prompt: Option<String>,
    /// The latest messages of the main thread, oldest first, each cut to
    /// at most 1 KiB: what the user sent and the agent's text answers.
    pub recent: Vec<DigestLine>,
}

/// One message of a [`SessionDigest`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DigestLine {
    /// The user sent it (else the agent wrote it).
    pub user: bool,
    pub text: String,
}

/// A finished [`ClientMsg::MoveProject`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectMove {
    /// The project at its new path, same id as before.
    pub project: ProjectInfo,
    /// The original folder, still there: delete it with
    /// [`ClientMsg::DeleteOldProjectCopy`].
    pub old_path: String,
    /// Its size in bytes (what deleting it frees).
    pub old_bytes: u64,
}

/// One repo in [`ServerMsg::GithubRepos`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GithubRepoInfo {
    /// `owner/repo`.
    pub full_name: String,
    /// Empty when the repo has none.
    pub description: String,
    pub private: bool,
    /// ISO 8601 (`2026-12-28T15:04:05Z`), as GitHub gives it; sorts as text.
    pub updated_at: String,
    /// `None` for an empty repo.
    pub default_branch: Option<String>,
}

/// How many notifications a host's feed keeps.
pub const NOTIFICATION_FEED_CAP: usize = 200;

/// What a [`Notification`] is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum NotifyKind {
    /// A session finished its turn (went Idle after working).
    SessionDone,
    /// A session waits for the user: a permission prompt or a question.
    SessionInput,
    /// A GitHub Actions run finished.
    ActionsRunFinished,
    /// A schedule ran.
    ScheduleRun,
    /// A Dev Drive Vibe made is not attached, or its startup task is out
    /// of date (protocol 62). Links to `vibe://devdrive/<letter>`.
    DevDrive,
}

impl NotifyKind {
    /// Every kind, in settings order.
    pub const ALL: [NotifyKind; 5] = [
        NotifyKind::SessionDone,
        NotifyKind::SessionInput,
        NotifyKind::ActionsRunFinished,
        NotifyKind::ScheduleRun,
        NotifyKind::DevDrive,
    ];

    /// Its key in `[notifications.channels]` of `config.toml`.
    pub fn as_str(self) -> &'static str {
        match self {
            NotifyKind::SessionDone => "session_done",
            NotifyKind::SessionInput => "session_input",
            NotifyKind::ActionsRunFinished => "actions_run_finished",
            NotifyKind::ScheduleRun => "schedule_run",
            NotifyKind::DevDrive => "dev_drive",
        }
    }

    /// [`as_str`](Self::as_str) back.
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == s)
    }

    /// The priority its notifications get unless the source says
    /// otherwise: [`NotifyPriority::High`] for input requests, else
    /// [`NotifyPriority::Normal`].
    pub fn default_priority(self) -> NotifyPriority {
        match self {
            NotifyKind::SessionInput => NotifyPriority::High,
            _ => NotifyPriority::Normal,
        }
    }
}

/// How urgent a [`Notification`] is. High priority goes through the
/// phone's quiet hours.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum NotifyPriority {
    Low,
    Normal,
    High,
}

/// Where the hub delivers notifications.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum NotifyChannel {
    /// Connected clients ([`ServerMsg::NotificationPosted`]).
    Gui,
    /// The phone (ntfy).
    Phone,
}

impl NotifyChannel {
    pub const ALL: [NotifyChannel; 2] = [NotifyChannel::Gui, NotifyChannel::Phone];

    /// Its name in `config.toml`.
    pub fn as_str(self) -> &'static str {
        match self {
            NotifyChannel::Gui => "gui",
            NotifyChannel::Phone => "phone",
        }
    }

    /// [`as_str`](Self::as_str) back.
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.as_str() == s)
    }
}

/// One notification of a host's hub.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notification {
    /// UUID string.
    pub id: String,
    /// Unix seconds.
    pub at: i64,
    /// The daemon's host name.
    pub host: String,
    /// The project it is about; `None` for host-wide ones.
    pub project_id: Option<String>,
    pub kind: NotifyKind,
    /// Short: the session's title (or branch), the workflow run.
    pub title: String,
    pub body: String,
    /// Where clicking it leads: `vibe://session/<session id>` for a
    /// session, the run's `https://github.com/...` page for an Actions run.
    pub link: Option<String>,
    pub priority: NotifyPriority,
    /// Marked read ([`ClientMsg::MarkNotificationsRead`]).
    pub read: bool,
}

/// A host's notification feed ([`ServerMsg::Notifications`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationFeed {
    /// Newest first.
    pub items: Vec<Notification>,
    /// How many of them are unread.
    pub unread: u32,
}

/// Which channels one kind of notification goes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotifyRoute {
    pub kind: NotifyKind,
    pub gui: bool,
    pub phone: bool,
}

/// A host's mute rules, `[notifications]` in its `config.toml`. They
/// apply host first, then project, then kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotifySettings {
    /// The host's master switch: off, nothing notifies (nor is recorded).
    pub enabled: bool,
    /// Projects whose notifications are dropped (not recorded either).
    pub muted_projects: Vec<String>,
    /// Which channels each kind goes to, one per [`NotifyKind`] (a kind
    /// left out goes everywhere). A kind routed nowhere is still recorded
    /// in the feed.
    pub routes: Vec<NotifyRoute>,
    /// Phone quiet hours, `HH:MM-HH:MM` in the host's local time (may
    /// wrap midnight: `22:00-07:00`); high priority still goes through.
    pub quiet: Option<String>,
    /// The phone channel, `[notifications.ntfy]` (protocol 48).
    pub phone: PhoneSettings,
    /// How phone delivery has gone (protocol 48). Read only: ignored by
    /// [`ClientMsg::SetNotifySettings`].
    pub phone_status: PhoneStatus,
}

/// Public ntfy, [`PhoneSettings::server`]'s default.
pub const NTFY_SERVER: &str = "https://ntfy.sh";

/// Phone push through ntfy: every host posts to the same topic, which the
/// ntfy app subscribes to once.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhoneSettings {
    /// On (and a topic set). Turning it on without a topic has the daemon
    /// generate one (`vibe-` + 24 random URL-safe chars); off keeps it.
    pub enabled: bool,
    /// The ntfy server, default [`NTFY_SERVER`].
    pub server: String,
    /// The topic posted to; whoever knows it can read it.
    pub topic: Option<String>,
    /// An ntfy access token (`Authorization: Bearer`), for reserved topics.
    pub token: Option<String>,
    /// Only push while the user is away from every computer running the
    /// app ([`ClientMsg::ReportPresence`]); held pushes go out when they
    /// leave. Default on.
    pub away_only: bool,
    /// Input idle for this long (seconds) counts as away. Default 120.
    pub idle_secs: u32,
    /// A held input request or finished turn with no keyboard or mouse
    /// activity this long (seconds) after it was posted goes to the phone
    /// anyway (a toast nobody saw). Default 60.
    pub unanswered_secs: u32,
}

/// [`PhoneSettings::idle_secs`]'s default.
pub const DEFAULT_IDLE_SECS: u32 = 120;
/// [`PhoneSettings::unanswered_secs`]'s default.
pub const DEFAULT_UNANSWERED_SECS: u32 = 60;

impl Default for PhoneSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            server: NTFY_SERVER.to_string(),
            topic: None,
            token: None,
            away_only: true,
            idle_secs: DEFAULT_IDLE_SECS,
            unanswered_secs: DEFAULT_UNANSWERED_SECS,
        }
    }
}

/// How phone delivery has gone, for Settings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhoneStatus {
    /// Unix seconds of the last post that went through.
    pub last_sent_at: Option<i64>,
    /// The last delivery's failure (after its retries); a success clears
    /// it.
    pub last_error: Option<String>,
    /// Unix seconds.
    pub last_error_at: Option<i64>,
    /// Where the user is, as the host sees it.
    pub presence: PresenceState,
}

impl Default for NotifySettings {
    fn default() -> Self {
        Self {
            enabled: true,
            muted_projects: Vec::new(),
            routes: NotifyKind::ALL
                .into_iter()
                .map(|kind| NotifyRoute {
                    kind,
                    gui: true,
                    phone: true,
                })
                .collect(),
            quiet: None,
            phone: PhoneSettings::default(),
            phone_status: PhoneStatus::default(),
        }
    }
}

impl NotifySettings {
    /// `kind`'s route (everywhere when it has none).
    pub fn route(&self, kind: NotifyKind) -> NotifyRoute {
        self.routes
            .iter()
            .find(|r| r.kind == kind)
            .copied()
            .unwrap_or(NotifyRoute {
                kind,
                gui: true,
                phone: true,
            })
    }
}

/// The plugins on the daemon host and what each project enables. See
/// [`ClientMsg::ListPlugins`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginList {
    /// Installed plugins (broken ones included), by name.
    pub plugins: Vec<PluginInfo>,
    /// Every project, by name.
    pub projects: Vec<ProjectPlugins>,
    /// Where plugins are installed on the host.
    pub plugins_dir: String,
    /// In the reply to [`ClientMsg::SetProjectPlugins`] (never in the
    /// push): it also wrote the project's `.vibe/run.toml`.
    #[serde(default)]
    pub wrote_run_profile: Option<WroteRunProfile>,
    /// In the reply to [`ClientMsg::SetProjectPlugins`]: the commit it made
    /// on the main checkout's default branch.
    #[serde(default)]
    pub committed: Option<PluginsCommit>,
    /// In the reply to [`ClientMsg::SetProjectPlugins`]: why it wrote the
    /// files but didn't commit them (another branch checked out, a merge in
    /// progress, a git error...).
    #[serde(default)]
    pub not_committed: Option<String>,
}

/// The commit [`ClientMsg::SetProjectPlugins`] made.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginsCommit {
    pub project_id: String,
    /// The branch it is on (the default branch).
    pub branch: String,
    /// Its short oid.
    pub sha: String,
}

/// `.vibe/run.toml` written by [`ClientMsg::SetProjectPlugins`] from the
/// suggested targets.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WroteRunProfile {
    pub project_id: String,
    /// The newly enabled plugins whose modules suggested targets.
    pub plugins: Vec<String>,
    /// The targets written, in the file's order.
    pub targets: Vec<String>,
}

/// One installed plugin folder.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginInfo {
    /// The plugin's name (its folder's, for a broken one).
    pub name: String,
    /// Empty for a broken plugin.
    pub version: String,
    pub description: String,
    pub homepage: Option<String>,
    /// Where it was installed from (`None`: copied in by hand).
    pub source: Option<String>,
    /// The commit it was installed at, for a git source.
    pub commit: Option<String>,
    /// Why it doesn't load (`None`: it does).
    pub error: Option<String>,
    /// Its manifest declares a Claude Code plugin folder.
    pub has_claude_plugin: bool,
    /// How many `[[requires]]`, `[[run_module]]` and `[agents.*]` it has.
    pub requires: u32,
    pub run_modules: u32,
    pub agents: u32,
}

/// A project's `.vibe/plugins.toml`, and the plugins that suit it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectPlugins {
    pub project_id: String,
    pub name: String,
    /// The plugins it enables, in the file's order (installed or not).
    pub enabled: Vec<String>,
    /// Installed plugins whose `[detect]` matches the project but that it
    /// doesn't enable: the "enable it?" hint.
    pub suggested: Vec<String>,
    /// `.vibe/plugins.toml` can't be read.
    pub error: Option<String>,
    /// Enabled plugins whose installed version isn't the one the project
    /// pins, as "godot: project pins 0.1.0, installed 0.2.0".
    #[serde(default)]
    pub drift: Vec<String>,
}

/// A sample of the server's load ([`ServerMsg::SystemStats`]).
///
/// CPU figures are basis points of the whole machine (10000 = every core
/// busy), so a process's, a group's and the host's share add up.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemStats {
    /// When it was sampled (unix milliseconds).
    pub sampled_at: u64,
    pub host: HostStats,
    /// The daemon's process tree (itself and every descendant: sessions'
    /// agents, terminals, plan agents...), grouped: the daemon itself
    /// first, then one group per session, then everything else.
    pub groups: Vec<ProcGroup>,
    /// The largest processes of that tree by resident memory (a few).
    pub top: Vec<ProcStat>,
    /// This daemon's Run containers (outside its process tree, inside the
    /// host's memory total). Empty when no run is active or there's no
    /// Docker; sampled on a slower cadence, so possibly a few seconds old.
    pub containers: Vec<ContainerStat>,
}

/// Whole-machine totals.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostStats {
    pub cpu_bp: u32,
    /// Logical CPUs.
    pub cores: u32,
    /// 1, 5 and 15 minute load averages in hundredths (`None` where the
    /// OS has none, e.g. Windows).
    pub load_avg: Option<[u32; 3]>,
    /// Bytes.
    pub mem_total: u64,
    pub mem_used: u64,
    pub swap_total: u64,
    pub swap_used: u64,
    /// The filesystem holding the projects root.
    pub disk: Option<DiskStats>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskStats {
    /// Where it's mounted (`/`, `C:\`).
    pub mount: String,
    /// Bytes.
    pub total: u64,
    pub used: u64,
}

/// What a [`ProcGroup`] is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProcGroupKind {
    /// The daemon process itself.
    Daemon,
    /// A session's processes (agent, its tools, the session's terminals).
    Session { session_id: String },
    /// Every other descendant (setup terminals, Run launchers...).
    Other,
}

/// Some processes of the daemon's tree, summed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcGroup {
    pub kind: ProcGroupKind,
    /// For display: "vibed", the session's title or branch, "Other".
    pub label: String,
    pub cpu_bp: u32,
    /// Resident memory, bytes.
    pub rss: u64,
    pub procs: u32,
}

/// One process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcStat {
    pub pid: u32,
    pub name: String,
    pub cpu_bp: u32,
    /// Resident memory, bytes.
    pub rss: u64,
}

/// One Run container (`docker stats`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerStat {
    pub name: String,
    /// The session it runs for (its `vibe.run.session` label).
    pub session_id: Option<String>,
    /// For display: the session's title or branch, else the container's
    /// name.
    pub label: String,
    pub cpu_bp: u32,
    /// The container's memory use (its cgroup's), bytes.
    pub mem: u64,
    /// Its memory limit (the host's memory when it has none), bytes.
    pub mem_limit: u64,
}

/// A sample of a run's processes ([`ServerMsg::RunProcesses`]). CPU is in
/// basis points of the whole machine, like [`SystemStats`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunProcesses {
    /// The run ([`RunInfo::id`]).
    pub run_id: String,
    /// When it was sampled (unix milliseconds).
    pub sampled_at: u64,
    /// Totals: [`Self::procs`] plus the container's.
    pub cpu_bp: u32,
    /// Resident memory, bytes.
    pub rss: u64,
    /// How many processes: [`Self::procs`] plus the container's (its
    /// [`RunContainer::procs`], or 1 when they couldn't be listed).
    pub count: u32,
    /// The live processes of the run's tree on the daemon's host, by pid.
    /// For a container run that's the launcher and the `docker` client.
    pub procs: Vec<RunProc>,
    /// A container run's container, once it's up.
    pub container: Option<RunContainer>,
}

/// One process of a run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunProc {
    pub pid: u32,
    /// Its parent's pid (possibly not one of the run's: an orphan's
    /// parent is gone, the run's root's is the daemon).
    pub parent: Option<u32>,
    pub name: String,
    /// Its command line, arguments joined by spaces, truncated to
    /// [`RUN_PROC_COMMAND_MAX`] bytes (with a trailing `…`).
    pub command: String,
    pub cpu_bp: u32,
    /// Resident memory, bytes.
    pub rss: u64,
    /// Unix seconds (0 when unknown).
    pub started_at: u64,
}

/// The longest [`RunProc::command`], in bytes.
pub const RUN_PROC_COMMAND_MAX: usize = 1024;

/// A container run's container (`docker stats`, `docker top`), sampled on
/// a slower cadence than the host processes (a few seconds old at most).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunContainer {
    pub name: String,
    pub cpu_bp: u32,
    /// The container's memory use (its cgroup's), bytes.
    pub mem: u64,
    /// Its memory limit (the host's memory when it has none), bytes.
    pub mem_limit: u64,
    /// Its processes (`docker top`; pids as Docker reports them). Their
    /// CPU is `ps`'s average over each process's life, not a live
    /// figure. Empty when they couldn't be listed.
    pub procs: Vec<RunProc>,
}

/// The plan of a session started from GitHub issues, built from them: the
/// issues in work order (an epic before its sub-issues, which come
/// blockers first) with their `- [ ]` task lists. GitHub is the source of
/// truth: changes are written back to the issues.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionPlan {
    pub session_id: String,
    pub items: Vec<PlanIssue>,
    /// Unix seconds of the last change or GitHub read; 0 = never read.
    pub updated_at: i64,
    /// The last read from GitHub failed (the items are the last copy).
    pub error: Option<String>,
    /// An Epic session (protocol 32): its sub-issues have a
    /// [`PlanIssue::stage`] set by the coordinator.
    #[serde(default)]
    pub epic: bool,
    /// Its issues are being read from GitHub in the background (protocol
    /// 51): the items are the last copy, an update is pushed if they
    /// change.
    #[serde(default)]
    pub reading: bool,
    /// Issues the session's agent suggested, waiting for the user's OK
    /// (protocol 64; see [`ClientMsg::ProposePlanIssue`]), oldest first.
    #[serde(default)]
    pub proposals: Vec<PlanProposal>,
}

/// An issue suggested for a [`SessionPlan`], not in it yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanProposal {
    /// The session's own id for it (for Accept / Discard).
    pub id: String,
    pub kind: PlanProposalKind,
    /// Why the agent suggests it (one line).
    pub reason: Option<String>,
    /// Why the last attempt to file it on GitHub failed.
    #[serde(default)]
    pub error: Option<String>,
}

/// What a [`PlanProposal`] adds to the plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlanProposalKind {
    /// An issue to file (`body` is markdown, with a `- [ ]` task list).
    New {
        title: String,
        body: String,
        labels: Vec<String>,
    },
    /// An issue already on GitHub; `title` as read when it was proposed.
    Existing { number: u64, title: String },
}

/// The user's changes to a `New` proposal before filing it (see
/// [`ClientMsg::AcceptPlanProposal`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposalEdit {
    pub title: String,
    pub body: String,
    pub labels: Vec<String>,
}

/// One issue of a [`SessionPlan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanIssue {
    pub number: u64,
    pub title: String,
    pub url: String,
    pub open: bool,
    /// Its epic, when it is a sub-issue.
    pub parent: Option<u64>,
    /// The checklist under `## Tasks` (the whole body's when it has no
    /// such section), in order.
    pub tasks: Vec<PlanTask>,
    /// The checklist under `## Found along the way`: small side tasks
    /// found while working.
    pub found: Vec<PlanTask>,
    /// Why the last write to GitHub failed (it is being retried).
    pub sync_error: Option<String>,
    /// Where it stands in an Epic session (protocol 32; always `Waiting`
    /// elsewhere). Session state: GitHub closes it only when the session
    /// is merged.
    #[serde(default)]
    pub stage: IssueStage,
    /// A line from the coordinator about its stage (e.g. at the merge).
    #[serde(default)]
    pub stage_note: Option<String>,
}

/// Where a sub-issue of an Epic session stands (see
/// [`ClientMsg::SetIssueStage`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum IssueStage {
    /// No worker started on it yet.
    #[default]
    Waiting,
    /// A worker is on it (or the coordinator is reviewing its branch).
    Building,
    /// The coordinator merged its worker's branch into the session.
    Merged,
}

/// One `- [ ]` line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanTask {
    /// Markdown (inline).
    pub text: String,
    pub done: bool,
    /// Nesting: 0 for top-level items.
    pub depth: u32,
    /// `false` while the change isn't on GitHub yet.
    pub synced: bool,
}

impl SessionPlan {
    /// `(done, total)` over every issue's tasks and found tasks.
    pub fn progress(&self) -> (usize, usize) {
        self.items
            .iter()
            .flat_map(|i| i.tasks.iter().chain(&i.found))
            .fold((0, 0), |(d, t), task| (d + usize::from(task.done), t + 1))
    }
}

/// Claude's instruction and memory files, grouped (global first, then one
/// group per project). See [`ClientMsg::ListMemory`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryList {
    pub groups: Vec<MemoryGroup>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryGroup {
    /// `Global`, or the project's name.
    pub label: String,
    /// `None` for the global group.
    pub project_id: Option<String>,
    /// The auto-memory folder (`~/.claude/projects/<slug>/memory`), where
    /// new memories go; `None` for the global group.
    pub memory_dir: Option<String>,
    pub files: Vec<MemoryFileInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryFileInfo {
    /// Absolute path on the server; what the memory requests take.
    pub path: String,
    pub kind: MemoryKind,
    /// The frontmatter `name` (memories), else the file name.
    pub name: String,
    /// The frontmatter `description`; empty if none.
    pub description: String,
    /// `false` for a `CLAUDE.md` that could be created.
    pub exists: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MemoryKind {
    /// A `CLAUDE.md` (global or a project's).
    Instructions,
    /// An auto-memory folder's `MEMORY.md`.
    Index,
    /// One memory file in an auto-memory folder.
    Memory,
}

/// The user-scope MCP servers. See [`ClientMsg::ListMcpServers`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpList {
    pub servers: Vec<McpServerInfo>,
    /// `claude mcp list` ran: [`McpServerInfo::health`] is filled in.
    pub health_checked: bool,
    /// Reading `~/.claude.json` or running `claude` failed.
    pub error: Option<String>,
}

/// One MCP server as configured (secret values left out).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerInfo {
    pub name: String,
    /// `stdio`, `http` or `sse`.
    pub transport: String,
    /// stdio: the command; empty otherwise.
    pub command: String,
    pub args: Vec<String>,
    /// http / sse: the URL; empty for stdio.
    pub url: String,
    /// Names of its environment variables (values are not sent).
    pub env: Vec<String>,
    /// Names of its HTTP headers (values are not sent).
    pub headers: Vec<String>,
    /// `claude mcp list`'s status (`✓ Connected`, `✗ Failed to
    /// connect`...); `None` when not checked or not listed.
    pub health: Option<String>,
    /// Whether that status is good.
    pub healthy: Option<bool>,
}

/// Claude Code's installed plugins. See [`ClientMsg::ListClaudePlugins`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudePluginList {
    /// By id.
    pub plugins: Vec<ClaudePluginInfo>,
    /// `claude plugin list --json` failed or printed something else (an
    /// older Claude Code, for one).
    pub error: Option<String>,
}

/// One installed Claude Code plugin, from `claude plugin list --json` and
/// its `.claude-plugin/plugin.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudePluginInfo {
    /// `<plugin>@<marketplace>`.
    pub id: String,
    /// `name` of its `plugin.json`; empty when unknown.
    pub name: String,
    /// `displayName` of its `plugin.json`; empty when unknown.
    pub display_name: String,
    /// `description` of its `plugin.json`; empty when unknown.
    pub description: String,
    pub version: String,
    /// `user`, `project`, `local` or `managed`. Only `user` plugins are
    /// edited from Vibe.
    pub scope: String,
    pub enabled: bool,
    pub install_path: String,
    /// Why it failed to load.
    pub errors: Vec<String>,
    /// Warnings about it.
    pub notes: Vec<String>,
    /// It has `userConfig` options.
    pub has_user_config: bool,
    /// The MCP servers it brings, by name.
    pub mcp_servers: Vec<String>,
}

/// A plugin's `userConfig` options (protocol 36). See
/// [`ClientMsg::GetClaudePluginConfig`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudePluginConfig {
    pub id: String,
    /// In the plugin's order.
    pub options: Vec<ClaudePluginOption>,
    /// Why Claude refused the last save; nothing was saved then.
    pub refused: Option<String>,
    /// The option it refused, when it named one.
    pub refused_option: Option<String>,
}

/// One `userConfig` option, from `claude plugin configure <id> --json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudePluginOption {
    pub key: String,
    /// `string`, `number`, `boolean`, `directory` or `file`.
    pub kind: String,
    /// Empty when it has none (show the key).
    pub title: String,
    pub description: String,
    pub required: bool,
    /// Its default as text; empty when none.
    pub default: String,
    /// The values it may take (`options`; `true`/`false` for a boolean).
    pub choices: Vec<String>,
    /// Takes a comma-separated list.
    pub multiple: bool,
    /// Its value is a secret: write-only, `value` is always empty.
    pub sensitive: bool,
    /// A number's bounds, as Claude printed them.
    pub min: Option<String>,
    pub max: Option<String>,
    /// The value now (or what the form starts with), as text.
    pub value: String,
    /// It has a stored value.
    pub configured: bool,
}

/// Claude Code's plugin marketplaces (protocol 37). See
/// [`ClientMsg::ListClaudeMarketplaces`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudeMarketplaceList {
    /// By name.
    pub marketplaces: Vec<ClaudeMarketplace>,
    /// `claude plugin marketplace list --json` failed.
    pub error: Option<String>,
}

/// One marketplace of `claude plugin marketplace list --json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudeMarketplace {
    pub name: String,
    /// `github`, `git`, `directory`, `url`...
    pub source: String,
    /// The repository (`owner/repo`), URL or path it comes from.
    pub location: String,
    /// Where Claude keeps its copy.
    pub install_location: String,
}

/// The plugins the marketplaces offer that aren't installed (protocol
/// 37). See [`ClientMsg::ListAvailableClaudePlugins`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudeAvailableList {
    /// By id.
    pub plugins: Vec<ClaudeAvailablePlugin>,
    pub error: Option<String>,
}

/// One entry of `claude plugin list --json --available`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudeAvailablePlugin {
    /// `<plugin>@<marketplace>`, what [`ClientMsg::InstallClaudePlugin`]
    /// takes.
    pub id: String,
    pub name: String,
    pub marketplace: String,
    pub description: String,
    /// Empty when the marketplace doesn't say.
    pub version: String,
    pub install_count: Option<u64>,
}

/// The [`ClaudeProfile::version`] this build writes.
pub const CLAUDE_PROFILE_VERSION: u32 = 1;

/// A portable Claude setup (protocol 38): a `*.vibe-claude.json` file
/// (`*.secrets.vibe-claude.json` when [`Self::includes_secrets`]). Every
/// field has a default so hand-edited files still read.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ClaudeProfile {
    /// [`CLAUDE_PROFILE_VERSION`] when written.
    pub version: u32,
    /// Where it came from (the exporting host), for the `CLAUDE.md`
    /// append marker.
    pub name: String,
    pub marketplaces: Vec<ClaudeProfileMarketplace>,
    pub plugins: Vec<ClaudeProfilePlugin>,
    pub mcp_servers: Vec<ClaudeProfileMcpServer>,
    /// The global `CLAUDE.md`'s text; `None` when left out or absent.
    pub instructions: Option<String>,
    /// The secrets this file doesn't carry: the importer asks for them.
    pub missing_secrets: Vec<ClaudeProfileSecret>,
    /// The MCP servers' env and header values are in it.
    pub includes_secrets: bool,
}

/// A marketplace of a [`ClaudeProfile`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ClaudeProfileMarketplace {
    pub name: String,
    /// What `claude plugin marketplace add` takes: `owner/repo`, a git
    /// URL, a path...
    pub source: String,
    /// `github`, `git`, `directory`... as listed; for display.
    pub kind: String,
}

/// A plugin of a [`ClaudeProfile`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ClaudeProfilePlugin {
    /// `<plugin>@<marketplace>`.
    pub id: String,
    pub enabled: bool,
    /// Its configured non-sensitive `userConfig` values, as text.
    pub config: std::collections::BTreeMap<String, String>,
}

/// A user-scope MCP server of a [`ClaudeProfile`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ClaudeProfileMcpServer {
    pub name: String,
    /// `stdio`, `http` or `sse`.
    pub transport: String,
    pub command: String,
    pub args: Vec<String>,
    pub url: String,
    /// Its environment variables; values only with secrets.
    pub env: Vec<ClaudeProfileValue>,
    /// Its HTTP headers; values only with secrets.
    pub headers: Vec<ClaudeProfileValue>,
}

/// A named value that is only carried with secrets.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ClaudeProfileValue {
    pub name: String,
    pub value: Option<String>,
}

/// What a secret belongs to.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ClaudeSecretKind {
    /// A plugin's sensitive `userConfig` option (never exported).
    #[default]
    PluginOption,
    /// An MCP server's environment variable.
    McpEnv,
    /// An MCP server's HTTP header.
    McpHeader,
}

/// A secret a [`ClaudeProfile`] doesn't carry.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ClaudeProfileSecret {
    pub kind: ClaudeSecretKind,
    /// The plugin id or MCP server name.
    pub owner: String,
    /// The option key, env var or header name.
    pub key: String,
    /// What it is (the option's title and description); may be empty.
    pub description: String,
}

/// A secret's value given to [`ClientMsg::ApplyClaudeProfile`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudeProfileSecretValue {
    pub kind: ClaudeSecretKind,
    pub owner: String,
    pub key: String,
    pub value: String,
}

/// What [`ClientMsg::ExportClaudeProfile`] built.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudeProfileExport {
    pub profile: ClaudeProfile,
    /// What couldn't be read (a plugin's options with an older Claude
    /// Code...): the profile is still usable without it.
    pub warnings: Vec<String>,
}

/// The kind of a profile item.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ClaudeProfileKind {
    #[default]
    Marketplace,
    Plugin,
    McpServer,
    /// The global `CLAUDE.md` (its name is empty).
    Instructions,
}

/// One item of a profile, by kind and name (`id` for plugins).
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ClaudeProfileItemRef {
    pub kind: ClaudeProfileKind,
    pub name: String,
}

/// How a profile item compares with the host.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaudeProfileStatus {
    /// Not on this host.
    #[default]
    New,
    /// Already here, the same.
    Same,
    /// Here, but set up differently.
    Differs,
    /// Can't be set up here (a path that doesn't exist on this host...).
    WontWork,
}

/// One row of [`ClaudeProfilePreview`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudeProfileItem {
    pub item: ClaudeProfileItemRef,
    pub status: ClaudeProfileStatus,
    /// What differs, or why it won't work; may be empty.
    pub detail: String,
}

/// Reply to [`ClientMsg::PreviewClaudeProfile`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudeProfilePreview {
    /// Marketplaces, plugins, MCP servers, then the instructions.
    pub items: Vec<ClaudeProfileItem>,
    /// What couldn't be read on this host.
    pub warnings: Vec<String>,
}

/// What to do with a host `CLAUDE.md` that differs from the profile's.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaudeInstructionsMode {
    /// Add the profile's text below the host's, under a
    /// `<!-- from <profile> -->` marker.
    #[default]
    Append,
    /// Replace the host's text with the profile's.
    Replace,
}

/// How applying one item went.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaudeProfileOutcome {
    #[default]
    Done,
    /// Already here: nothing to do.
    Skipped,
    Failed,
    /// Its marketplace wants to run a command first (see
    /// [`ClaudeProfileApplied::needs_consent`]).
    NeedsConsent,
}

/// One line of [`ClaudeProfileApplied`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudeProfileResult {
    pub item: ClaudeProfileItemRef,
    pub outcome: ClaudeProfileOutcome,
    pub message: String,
}

/// A plugin install waiting for the user to accept its marketplace's
/// command (like [`ServerMsg::ClaudePluginNeedsConsent`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudeProfileConsent {
    pub id: String,
    pub command: String,
    pub sha256: String,
}

/// Reply to [`ClientMsg::ApplyClaudeProfile`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudeProfileApplied {
    /// In the order they ran.
    pub results: Vec<ClaudeProfileResult>,
    /// Installs that paused: accept their commands and apply again.
    pub needs_consent: Vec<ClaudeProfileConsent>,
}

/// A server to add with [`ClientMsg::AddMcpServer`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerSpec {
    pub name: String,
    /// `stdio`, `http` or `sse`.
    pub transport: String,
    pub command: String,
    pub args: Vec<String>,
    pub url: String,
    pub env: Vec<(String, String)>,
    pub headers: Vec<(String, String)>,
}

/// One GitHub Actions workflow run. Statuses and conclusions are GitHub's,
/// lower case (`queued`, `in_progress`, `completed`...; `success`,
/// `failure`, `cancelled`, `skipped`... or empty before completion).
/// Times are Unix seconds, 0 when unknown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionRun {
    pub id: u64,
    /// The workflow's name (`CI`).
    pub workflow: String,
    /// The run's title (the commit message's first line, the PR title).
    pub title: String,
    /// `#N` of the workflow.
    pub number: u64,
    pub attempt: u32,
    pub branch: String,
    pub sha: String,
    /// `push`, `pull_request`, `workflow_dispatch`...
    pub event: String,
    pub status: String,
    pub conclusion: String,
    pub url: String,
    pub actor: String,
    pub created_at: i64,
    pub started_at: i64,
    pub updated_at: i64,
    /// Pull requests the run is for (same repository).
    pub pull_requests: Vec<u64>,
    /// Live sessions of the project on this run's branch.
    pub sessions: Vec<String>,
}

/// A project's workflow runs, as fetched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionList {
    pub project_id: String,
    /// The branch asked for (`None`: all).
    pub branch: Option<String>,
    /// `https://github.com/owner/name`, when known.
    pub repo_url: Option<String>,
    pub runs: Vec<ActionRun>,
    /// Unix seconds.
    pub fetched_at: i64,
    /// The fetch failed.
    pub error: Option<String>,
    /// Why GitHub isn't available (gh not logged in, no GitHub remote).
    pub unavailable: Option<String>,
    /// The project has no GitHub remote yet.
    pub needs_repo: bool,
}

/// One job of a workflow run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionJob {
    pub id: u64,
    pub name: String,
    pub status: String,
    pub conclusion: String,
    pub url: String,
    pub started_at: i64,
    pub completed_at: i64,
    pub steps: Vec<ActionStep>,
}

/// One step of a job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionStep {
    pub number: u32,
    pub name: String,
    pub status: String,
    pub conclusion: String,
    pub started_at: i64,
    pub completed_at: i64,
}

/// What a session is for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionKind {
    /// A normal coding session.
    Code,
    /// A Plan thread: chat only, read-and-search tools plus the planner
    /// tools; never merged. Not shown as a session tab.
    Plan,
    /// A throwaway spike for a Plan thread, on a local `spike/...` branch
    /// that is never pushed or merged.
    Spike { thread_id: String, spike_id: String },
    /// A Feedback session (protocol 41): chat only, no project and no
    /// worktree (it runs in a scratch folder of the daemon's), no built-in
    /// tools; it proposes an issue about Vibe IDE that the user sends.
    /// Never merged. Not shown as a session tab.
    Feedback,
}

/// How big a piece of work a draft is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DraftSize {
    /// A bug fix or tiny tweak: no design decisions.
    Note,
    /// Needs a spec; one session, one merge.
    Feature,
    /// Several pieces mergeable on their own: a parent issue with
    /// children as sub-issues.
    Epic,
}

/// An issue being shaped in a Plan thread, local until published.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueDraft {
    /// Stable within the thread (`d1`, `d2`, ...).
    pub id: String,
    /// The epic draft this one is a child of.
    pub parent: Option<String>,
    pub size: DraftSize,
    pub title: String,
    /// Markdown body (without the hidden `vibe:plan` marker).
    pub body: String,
    pub labels: Vec<String>,
    /// Draft ids (or `#N` for existing issues) this one waits on.
    pub blocked_by: Vec<String>,
    /// Position among its siblings.
    pub order: u32,
    /// Set once published.
    pub issue_number: Option<u64>,
    pub issue_url: Option<String>,
    /// Changed since it was last published ("Push changes").
    pub dirty: bool,
    /// Unix seconds.
    pub updated_at: i64,
}

/// Where a spike stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SpikeStatus {
    /// Proposed by the planner; waiting for the user's go.
    Proposed,
    Rejected,
    Running,
    /// Reported its findings.
    Done,
    /// Stopped by the user or its time limit.
    Stopped,
    Failed {
        message: String,
    },
}

/// A throwaway experiment for a Plan thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Spike {
    pub id: String,
    /// One line: what it finds out.
    pub goal: String,
    /// What it will do.
    pub plan: String,
    /// The draft whose "Spike findings" it fills.
    pub draft_id: Option<String>,
    pub time_limit_minutes: u32,
    pub status: SpikeStatus,
    /// Its session, once approved.
    pub session_id: Option<String>,
    /// Its local branch, while it exists.
    pub branch: Option<String>,
    /// Markdown findings, once reported.
    pub findings: Option<String>,
    /// Kept files (dumps, notes), relative to the thread's spike folder.
    pub files: Vec<String>,
    /// Unix seconds.
    pub created_at: i64,
}

/// A Plan thread's drafts and spikes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanState {
    /// The Plan session's id.
    pub thread_id: String,
    pub project_id: String,
    pub drafts: Vec<IssueDraft>,
    pub spikes: Vec<Spike>,
    /// A publish is running.
    pub publishing: bool,
    /// The last publish's error, if it failed (cleared by the next).
    pub error: Option<String>,
    /// Bumps on every change.
    pub rev: u64,
}

/// What a Feedback report is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FeedbackKind {
    Bug,
    /// A feature request.
    Feature,
    /// Anything else: praise, a gripe, a question.
    Feedback,
}

impl FeedbackKind {
    /// Its name in the reporter's tools and the issue's hidden marker.
    pub fn as_str(self) -> &'static str {
        match self {
            FeedbackKind::Bug => "bug",
            FeedbackKind::Feature => "feature",
            FeedbackKind::Feedback => "feedback",
        }
    }

    /// [`as_str`](Self::as_str) back (case and spacing ignored; also
    /// `feature request` and `enhancement`).
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_lowercase().replace(['-', '_'], " ").as_str() {
            "bug" => Some(FeedbackKind::Bug),
            "feature" | "feature request" | "enhancement" => Some(FeedbackKind::Feature),
            "feedback" => Some(FeedbackKind::Feedback),
            _ => None,
        }
    }

    /// The GitHub label of the issue.
    pub fn label(self) -> &'static str {
        match self {
            FeedbackKind::Bug => "bug",
            FeedbackKind::Feature => "enhancement",
            FeedbackKind::Feedback => "feedback",
        }
    }

    /// What starts the issue's title (labels from outside users are
    /// dropped by GitHub, the title keeps the kind).
    pub fn title_prefix(self) -> &'static str {
        match self {
            FeedbackKind::Bug => "[Bug]",
            FeedbackKind::Feature => "[Feature]",
            FeedbackKind::Feedback => "[Feedback]",
        }
    }
}

/// The issue as Claude proposed it (its `propose_issue` tool).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedbackProposal {
    pub kind: FeedbackKind,
    pub title: String,
    /// Markdown, without the Environment block (the daemon adds it).
    pub body: String,
}

/// Where the report comes from: filled by the daemon, not by Claude.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedbackEnvironment {
    /// The GUI's version, as the client sent it.
    pub client_version: String,
    /// The GUI's OS, as the client sent it.
    pub client_os: String,
    /// `vibed`'s version.
    pub vibed_version: String,
    /// `vibed`'s protocol version.
    pub protocol: u32,
    /// The server's OS and CPU (`linux`, `x86_64`...).
    pub server_os: String,
    pub server_arch: String,
}

/// Exactly what Send files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedbackIssue {
    /// With the kind's prefix (`[Bug] ...`).
    pub title: String,
    /// The proposal's body, the Environment block and a hidden
    /// `<!-- vibe-feedback: <kind> -->` marker.
    pub body: String,
    pub labels: Vec<String>,
}

/// The issue a report was filed as.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedbackSent {
    pub number: u64,
    pub url: String,
}

/// A Feedback session's report (see [`ClientMsg::StartFeedback`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedbackReport {
    pub session_id: String,
    pub environment: FeedbackEnvironment,
    /// Claude's latest proposal; `None` until it made one.
    pub proposal: Option<FeedbackProposal>,
    /// What Send files, from the proposal; `None` without one.
    pub issue: Option<FeedbackIssue>,
    /// Set once filed: Send is refused after that.
    pub sent: Option<FeedbackSent>,
    /// Logs attached ("Include logs", protocol 42); `None` when off.
    pub logs: Option<FeedbackLogs>,
}

/// The redacted log tails attached to a Feedback report, for Claude to
/// quote from (see [`ClientMsg::AttachFeedbackLogs`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedbackLogs {
    /// Lines of the GUI's log (0 when it sent none).
    pub gui_lines: u32,
    /// Lines of `vibed.log` (0 when there is none).
    pub vibed_lines: u32,
}

/// An idea waiting in a project's inbox.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxIdea {
    pub id: String,
    pub text: String,
    /// Unix seconds.
    pub created_at: i64,
    /// The Plan thread it was picked up in.
    pub thread_id: Option<String>,
    /// Its files, in the order they were added (protocol 27).
    #[serde(default)]
    pub attachments: Vec<IdeaAttachment>,
}

/// A file stored with an inbox idea (fetch it with
/// [`ClientMsg::GetIdeaAttachment`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdeaAttachment {
    /// The stored (sanitized, unique within the idea) file name.
    pub name: String,
    /// Bytes.
    pub size: u64,
    /// Set for images Claude accepts (PNG, JPEG, GIF, WebP).
    pub media_type: Option<String>,
}

/// A file sent with [`ClientMsg::AddIdea`]. The daemon sanitizes and
/// de-duplicates `name`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdeaUpload {
    pub name: String,
    #[serde(with = "serde_bytes")]
    pub bytes: Vec<u8>,
}

/// How [`ClientMsg::StartIssueSession`] splits an epic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum IssueSessionMode {
    /// One session for the issue (an epic: the whole epic).
    Single,
    /// One session per open child of the epic.
    PerChild,
    /// One coordinator session for the epic: sub-agents build each child,
    /// a reviewer sub-agent checks them, and the coordinator merges them
    /// into the session branch. A non-epic is started as `Single`.
    Epic,
}

/// A GitHub issue as the Issues view shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueInfo {
    pub number: u64,
    pub title: String,
    pub body: String,
    pub url: String,
    /// `true` while open.
    pub open: bool,
    pub labels: Vec<String>,
    /// The parent issue's number (sub-issues).
    pub parent: Option<u64>,
    /// Sub-issue numbers, in GitHub's order.
    pub children: Vec<u64>,
    /// `#N` issues it is blocked by (from its body).
    pub blocked_by: Vec<u64>,
    /// The Plan thread it came from (from its hidden marker).
    pub plan_thread: Option<String>,
    /// Sessions (live) working on it.
    pub sessions: Vec<String>,
    /// ISO 8601.
    pub updated_at: String,
    /// The GitHub login of who opened it (empty when unknown).
    /// (`default`: caches written before it existed still load.)
    #[serde(default)]
    pub author: String,
}

/// The project's issues, as last fetched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueList {
    pub project_id: String,
    pub issues: Vec<IssueInfo>,
    /// Unix seconds of the fetch; 0 = never.
    pub fetched_at: i64,
    /// The last refresh failed; `issues` is the cached copy.
    pub error: Option<String>,
    /// Publishing / listing needs GitHub: why it isn't available (gh not
    /// logged in, no GitHub remote), if it isn't.
    pub unavailable: Option<String>,
    /// The project has no GitHub remote yet: offer
    /// [`ClientMsg::CreateGitHubRepo`]. (`default`: caches written before
    /// it existed still load; postcard always encodes it.)
    #[serde(default)]
    pub needs_repo: bool,
    /// The GitHub login gh is logged in as on the server, as of the
    /// fetch (the Issues view's "Mine" filter); `None` when unknown.
    #[serde(default)]
    pub viewer: Option<String>,
}

/// The main checkout against `origin` (see [`ClientMsg::GetBaseSync`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaseSync {
    pub project_id: String,
    /// Checked-out branch; `None` when detached.
    pub branch: Option<String>,
    /// `origin`'s URL (credentials removed); `None`: no `origin`.
    pub remote_url: Option<String>,
    /// Commits on the branch not on `origin/<branch>`, and the reverse, as
    /// of the last fetch. `None` when `origin/<branch>` isn't known yet.
    pub ahead: Option<u32>,
    pub behind: Option<u32>,
    /// Tracked files have uncommitted changes (a pull is refused).
    pub dirty: bool,
    /// Why the fetch failed, when one was asked for.
    pub fetch_error: Option<String>,
}

/// What the daemon knows about updates, for one client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateInfo {
    /// `latest` is newer than the client's build and can be downloaded
    /// for its platform.
    pub available: bool,
    /// The newest build the daemon has downloaded, if any.
    pub latest: Option<UpdateMeta>,
    /// What changed between the client's commit and `latest` (merged PR
    /// titles), newest first.
    pub notes: Vec<String>,
    /// Why the last check failed (gh missing, not logged in, offline...).
    /// `latest` stays what was fetched before.
    pub error: Option<String>,
    /// When the last check finished (unix seconds).
    pub checked_at: Option<u64>,
    /// What the daemon is doing about updates right now.
    pub progress: UpdateProgress,
}

/// One downloadable build.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateMeta {
    /// CI run number.
    pub build: u64,
    /// Full commit sha.
    pub commit: String,
    /// App version, e.g. `0.1.0`.
    pub version: String,
    /// Installer size in bytes.
    pub size: u64,
    /// Installer sha256, lowercase hex.
    pub sha256: String,
    /// e.g. `VibeIDE-Setup-0.1.0-x86_64.exe`.
    pub file_name: String,
    /// When CI built it (RFC 3339).
    pub created_at: String,
    /// The CI run's title (usually the merge commit's subject).
    pub title: String,
}

/// The daemon's update activity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum UpdateProgress {
    Idle,
    /// Asking GitHub for the latest build.
    Checking,
    /// Downloading build `build` from GitHub onto the server.
    Fetching {
        build: u64,
        done: u64,
        total: u64,
    },
}

/// Plan limits, as agents last reported them ([`ServerMsg::UsageLimits`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageLimits {
    pub accounts: Vec<AccountLimits>,
}

/// One agent account's limits (for Claude: the logged-in plan).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountLimits {
    /// Agent name, e.g. `claude`.
    pub agent: String,
    /// Each window the agent reported, e.g. `five_hour`, `seven_day`,
    /// `seven_day_opus`, sorted by kind.
    pub windows: Vec<LimitWindow>,
    /// `allowed`, `allowed_warning`, `rejected`...
    pub status: String,
    pub overage_status: Option<String>,
    pub overage_disabled_reason: Option<String>,
    /// Usage past the plan is being billed as extra usage right now.
    pub using_overage: bool,
    /// When `using_overage` last turned on (unix seconds).
    pub overage_since: Option<u64>,
    /// When the agent last reported (unix seconds).
    pub seen_at: u64,
}

/// One rate-limit window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LimitWindow {
    pub kind: String,
    /// Utilization in basis points (1900 = 19%; may exceed 10000).
    pub used_bp: u32,
    pub resets_at: Option<u64>,
    /// Recent `(unix seconds, used_bp)` readings, oldest first, the last
    /// 3 hours at most: the pace estimate.
    pub samples: Vec<(u64, u32)>,
}

/// Reply to [`ClientMsg::GetUsageHistory`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageHistory {
    pub rows: Vec<UsageRow>,
    /// Log lines that couldn't be read (all time).
    pub skipped_lines: u64,
    /// Models seen in `rows` with no price.
    pub unpriced_models: Vec<String>,
    pub scanned_at: u64,
}

/// Usage of one (hour, agent, model, project, overage).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageRow {
    /// Hours since the Unix epoch (UTC).
    pub hour: u64,
    pub agent: String,
    pub model: String,
    /// Project folder name (the transcript's cwd basename).
    pub project: String,
    /// Used while the account was in overage.
    pub overage: bool,
    pub messages: u64,
    pub tokens: TokenCounts,
    /// API-equivalent cost; `None` if the model has no price.
    pub cost_usd_micros: Option<u64>,
}

/// Token counts by kind, as the agent's transcript reports them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenCounts {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write_5m: u64,
    pub cache_write_1h: u64,
}

impl TokenCounts {
    /// Every kind, cache reads included (they usually dominate).
    /// Saturates: counts come from logs we don't control.
    pub fn total(&self) -> u64 {
        [
            self.output,
            self.cache_read,
            self.cache_write_5m,
            self.cache_write_1h,
        ]
        .into_iter()
        .fold(self.input, u64::saturating_add)
    }

    /// Add `o`'s counts, saturating.
    pub fn add(&mut self, o: &TokenCounts) {
        self.input = self.input.saturating_add(o.input);
        self.output = self.output.saturating_add(o.output);
        self.cache_read = self.cache_read.saturating_add(o.cache_read);
        self.cache_write_5m = self.cache_write_5m.saturating_add(o.cache_write_5m);
        self.cache_write_1h = self.cache_write_1h.saturating_add(o.cache_write_1h);
    }
}

/// Machine-readable error categories for [`ServerMsg::Error`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ErrorCode {
    VersionMismatch,
    Unauthorized,
    NotFound,
    AlreadyExists,
    InvalidRequest,
    Conflict,
    Io,
    Internal,
    /// The daemon understands the request but doesn't support it yet.
    NotImplemented,
    /// git failed in a way that looks like a damaged repo (unreadable
    /// config, bad objects, a corrupt index, an invalid `HEAD`): offer
    /// [`ClientMsg::CheckRepo`] / [`ClientMsg::RepairRepo`] (protocol 62).
    RepoDamaged,
}

/// An agent CLI the daemon can launch, as advertised in `Welcome` and
/// [`ServerMsg::Agents`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentInfo {
    /// Name to pass as `CreateSession.agent`.
    pub name: String,
    /// Executable the daemon runs for it.
    pub command: String,
    pub protocol: AgentProtocol,
    /// Its command was found on the daemon's agent `PATH`: sessions can
    /// use it.
    pub available: bool,
    /// Why it isn't available (e.g. "`gemini` is not installed").
    pub reason: Option<String>,
    /// Built into the daemon (can be overridden and reset, not removed).
    pub builtin: bool,
    /// The full spec, for editing ([`ClientMsg::SaveAgent`]).
    pub config: AgentConfig,
}

/// How a session runs an agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AgentProtocol {
    /// A terminal CLI in the session's PTY (console view only).
    Pty,
    /// Claude Code: PTY console plus the stream-json chat view.
    Claude,
    /// An Agent Client Protocol agent: chat view only.
    Acp,
}

/// What a server still needs, from [`ClientMsg::GetReadiness`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Readiness {
    /// In display order: git, Claude Code, GitHub CLI, GitHub account,
    /// Node.js.
    pub items: Vec<ReadinessItem>,
    /// When it was checked (unix seconds).
    pub checked_at: u64,
}

impl Readiness {
    /// Something the user should fix (not merely optional).
    pub fn needs_attention(&self) -> bool {
        self.items.iter().any(|i| i.state.needs_attention())
    }
}

/// One thing a server needs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadinessItem {
    /// Stable id: `git`, `git-identity`, `claude`, `claude-login`, `gh`,
    /// `github`, `github-git`, `node`; a plugin's requirement is
    /// `<plugin>/<requirement id>`.
    pub id: String,
    pub title: String,
    pub state: ReadinessState,
    /// One line: the version, the account, or what's wrong.
    pub detail: String,
    /// What fixes it, the recommended one first.
    pub actions: Vec<SetupAction>,
    /// The plugin whose `[[requires]]` this is; `None` for the built-in
    /// items. Shown grouped under the plugin's name, after the built-ins.
    pub group: Option<String>,
    /// A page explaining how to install it by hand (the plugin's
    /// `homepage`, when it has no install command for this OS).
    pub link: Option<String>,
    /// The text of the [`SetupAction::InstallPluginRequirement`] button
    /// (a requirement's `action`, like "Sign in to Unity"); `None` means
    /// "Install" (protocol 39).
    #[serde(default)]
    pub action_label: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ReadinessState {
    Ok,
    /// Not installed (or not set up) and needed.
    Missing,
    /// Installed but not logged in.
    NeedsLogin,
    /// Works, but something is off (e.g. git name unset).
    Warning,
    /// Not installed, but only some features need it.
    Optional,
}

impl ReadinessState {
    pub fn needs_attention(self) -> bool {
        matches!(
            self,
            ReadinessState::Missing | ReadinessState::NeedsLogin | ReadinessState::Warning
        )
    }
}

/// A fix the daemon knows how to run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SetupAction {
    /// The official native installer (`curl -fsSL https://claude.ai/install.sh | bash`;
    /// `install.ps1` with PowerShell on Windows).
    InstallClaude,
    /// `claude update`.
    UpdateClaude,
    /// `claude auth login` (Claude subscription).
    LoginClaude,
    /// `claude auth login --console` (Anthropic Console, API billing).
    LoginClaudeConsole,
    /// `claude setup-token` (a long-lived token).
    ClaudeSetupToken,
    /// [`ClientMsg::ConnectorLogin`] for GitHub.
    ConnectGitHub,
    /// `gh auth setup-git`: git over HTTPS uses the GitHub login.
    ShareGitHubWithGit,
    /// [`ClientMsg::SetGitIdentity`] (the client asks for name and email).
    SetGitIdentity,
    /// Windows: `winget install Git.Git` (git, and the Git Bash Claude Code
    /// needs).
    InstallGit,
    /// Windows: `winget install GitHub.cli`.
    InstallGitHubCli,
    /// Windows: `winget install Docker.DockerDesktop` (Run targets).
    InstallDocker,
    /// A plugin requirement's install command for this OS: sent as
    /// [`ClientMsg::InstallPluginRequirement`] with the item's
    /// [`group`](ReadinessItem::group) and requirement id
    /// (`RunSetupAction` refuses it).
    InstallPluginRequirement,
    /// Linux: turn off ssh password (and keyboard-interactive) login with
    /// a drop-in `/etc/ssh/sshd_config.d/00-vibe-no-passwords.conf`, in a
    /// setup terminal (it asks for `sudo`). Refuses without an
    /// `~/.ssh/authorized_keys`; never leaves a config that fails
    /// `sshd -t` (protocol 43).
    DisablePasswordLogin,
}

/// Where a run target's program runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunPlace {
    /// In the session's container on the server; its ports are reachable
    /// on the server's loopback ([`RunPort::host`]).
    Server,
    /// Built on the server; the client downloads [`RunInfo::artifacts`]
    /// and runs the first one.
    Client,
    /// Straight on the daemon's machine, no container (GUI tools like the
    /// Unity Editor). Only useful when the daemon runs on the user's own
    /// machine: the GUI offers these targets only on local connections.
    Host,
}

/// Whose run it is: a session's (in its worktree) or a project's (in its
/// main checkout, as it sits on disk). Each scope has at most one run, and
/// a session's run never replaces its project's or the other way round.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum RunScope {
    Session { session_id: String },
    Project { project_id: String },
}

impl RunScope {
    pub fn session(session_id: impl Into<String>) -> Self {
        Self::Session {
            session_id: session_id.into(),
        }
    }

    pub fn project(project_id: impl Into<String>) -> Self {
        Self::Project {
            project_id: project_id.into(),
        }
    }

    /// The session, for a session scope.
    pub fn session_id(&self) -> Option<&str> {
        match self {
            Self::Session { session_id } => Some(session_id),
            Self::Project { .. } => None,
        }
    }

    /// The project, for a project scope.
    pub fn project_id(&self) -> Option<&str> {
        match self {
            Self::Project { project_id } => Some(project_id),
            Self::Session { .. } => None,
        }
    }
}

/// One target of a session's run profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunTargetInfo {
    pub name: String,
    pub module: String,
    pub run_on: RunPlace,
    /// One line for menus, e.g. `cargo · rust:bookworm`.
    pub summary: String,
    /// Why it can't run (a planning error), if it can't.
    pub error: Option<String>,
}

/// Reply to [`ClientMsg::GetRunProfile`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunProfileInfo {
    pub scope: RunScope,
    /// A project scope: the main checkout's current branch (`None` when
    /// detached or unknown). Always `None` for a session.
    pub branch: Option<String>,
    pub targets: Vec<RunTargetInfo>,
    /// The targets are suggestions: the worktree has no `.vibe/run.toml`.
    pub detected: bool,
    /// The profile exists but is broken (shown instead of the targets).
    pub error: Option<String>,
    /// Runs are turned off on this server (no Docker, or `[run]` off).
    pub disabled: Option<String>,
    /// The plugins enabled by the project's main checkout's
    /// `.vibe/plugins.toml` (Settings → Plugins writes it there), used
    /// because the worktree has no such file of its own yet.
    pub plugins_from_main: Vec<String>,
    /// The modules targets can use here: the built-in ones, then those of
    /// the plugins the project enables (empty when they couldn't be read).
    pub modules: Vec<RunModuleInfo>,
}

/// A Run module a target can name in `module` (see [`RunProfileInfo`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunModuleInfo {
    pub name: String,
    /// One line about what it does.
    pub describe: String,
    /// Where its targets run unless they say otherwise.
    pub run_on: RunPlace,
    /// The plugin that brings it (`None`: built in).
    pub plugin: Option<String>,
    /// A plugin module's parameters (each `{target.<key>}` its commands
    /// use) and their defaults; a key without one must be set. Empty for
    /// the built-in modules.
    pub params: Vec<(String, Option<String>)>,
}

/// Where a run is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunPhase {
    /// Building (and, for server targets, running) in the container.
    Running,
    /// A client target built: its artifacts are ready to download.
    Ready,
    /// Finished on its own with exit code 0.
    Succeeded,
    Failed {
        code: Option<i32>,
    },
    /// Stopped by a user (or the session ended).
    Stopped,
}

/// A port a server run publishes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunPort {
    /// The port inside the container.
    pub container: u16,
    /// Where it's published on the server's 127.0.0.1.
    pub host: u16,
    /// What **Open** shows, e.g. `/`.
    pub path: String,
    pub label: Option<String>,
    /// Something accepts connections on it.
    pub ready: bool,
}

/// A file a client run ships.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunArtifact {
    /// File name (no directories).
    pub name: String,
    pub size: u64,
    pub sha256: String,
}

/// A session's or a project's run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunInfo {
    /// Attach to this (like a session id) for the build/run log.
    pub id: String,
    pub scope: RunScope,
    pub target: String,
    pub run_on: RunPlace,
    pub phase: RunPhase,
    pub ports: Vec<RunPort>,
    /// Client runs, once [`RunPhase::Ready`]: the first is the program.
    pub artifacts: Vec<RunArtifact>,
    /// Arguments for the client program.
    pub args: Vec<String>,
    /// Unix seconds.
    pub started_at: i64,
    /// Why it failed when the log can't say (e.g. an artifact is missing).
    pub note: Option<String>,
    /// Set once the run's launcher (`vibed run-launch`, or a container
    /// run's `docker run` client) exited while the program it started runs
    /// on: the run stays [`RunPhase::Running`] until that is gone too.
    /// Kept after the run ends.
    #[serde(default)]
    pub launcher_exit: Option<LauncherExit>,
    /// How the run ended; `None` while it runs.
    #[serde(default)]
    pub ended: Option<RunEnd>,
}

/// A run's launcher exited before the program it started (see
/// [`RunInfo::launcher_exit`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LauncherExit {
    /// Its exit code (`None`: killed by a signal).
    pub code: Option<i32>,
}

/// How a run ended (see [`RunInfo::ended`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunEnd {
    /// A user stopped it (or replaced it, or its session ended).
    Stopped,
    /// It finished on its own: its launcher exited 0, taking everything it
    /// started with it.
    Exited { code: Option<i32> },
    /// It went away on its own otherwise: a failing exit code, killed by a
    /// signal (`None`), or the program died after outliving its launcher
    /// ([`RunInfo::launcher_exit`]; the code is then the launcher's, the
    /// program's own is unknown).
    Died { code: Option<i32> },
}

/// A setup terminal (see [`ClientMsg::RunSetupAction`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolTerminal {
    /// Attach to this like a session id.
    pub id: String,
    pub title: String,
    /// The command line, for display.
    pub command: String,
    /// `Working` while it runs, then `Exited`.
    pub status: SessionStatus,
    /// The first link it printed (a sign-in page), for an "Open" button:
    /// long URLs wrap in the terminal and are hard to click.
    pub link: Option<String>,
}

/// One account of a connector (a git hosting provider).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectorStatus {
    /// `github`, later `gitlab`...
    pub provider: String,
    /// `GitHub`.
    pub provider_name: String,
    /// `github.com`, or a self-hosted instance.
    pub host: String,
    /// The connector can work on this server (e.g. `gh` is installed).
    pub available: bool,
    /// Why not, when `available` is false.
    pub reason: Option<String>,
    pub state: ConnectorState,
    pub account: Option<ConnectorAccount>,
    /// git on the server authenticates to `host` with this account.
    pub shared_with_git: bool,
    /// Why the last login or check failed.
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConnectorState {
    LoggedOut,
    /// Waiting for the user to enter `user_code` at `verification_uri`.
    LoggingIn {
        user_code: String,
        verification_uri: String,
    },
    LoggedIn,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectorAccount {
    pub login: String,
    pub name: Option<String>,
    /// OAuth scopes granted.
    pub scopes: Vec<String>,
}

/// An agent's spec as stored in `config.toml` (`[agents.<name>]`).
/// `{session_id}` in the argument lists is replaced with the session id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentConfig {
    /// Letters, digits, `-` and `_`.
    pub name: String,
    /// Executable, looked up on the agent `PATH` unless it contains `/`.
    pub command: String,
    pub protocol: AgentProtocol,
    /// Arguments for a new session in the PTY.
    pub args: Vec<String>,
    /// Arguments to resume in the PTY (`args` when empty).
    pub resume_args: Vec<String>,
    /// Arguments that start its ACP server (`args` when empty).
    pub acp_args: Vec<String>,
    /// It speaks Claude Code hooks (status, attribution, titles).
    pub claude_hooks: bool,
    /// Pass Claude Code's `--append-system-prompt` with the session rules.
    pub session_prompt: bool,
}

/// Where a file path is resolved.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FileScope {
    /// Relative to the project's main checkout.
    Project { project_id: String },
    /// Relative to the session's worktree.
    Session { session_id: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectInfo {
    /// Stable id (folder name for projects under the projects root).
    pub id: String,
    pub name: String,
    pub path: String,
    pub branch: Option<String>,
    pub active_sessions: u32,
    /// Unix seconds.
    pub last_opened: Option<i64>,
    /// True when the project lives outside the projects root.
    pub external: bool,
    /// Agent for this project's new sessions (see
    /// [`ClientMsg::SetProjectAgent`]); `None`: the daemon's default.
    pub default_agent: Option<String>,
    /// PR pushes also share the session's redacted Claude transcript (see
    /// [`ClientMsg::SetProjectShareTranscripts`], protocol 54).
    pub share_transcripts: bool,
    /// The project's disk as last probed (protocol 60); `None` until the
    /// daemon's first background probe of it finishes, then
    /// [`ServerMsg::ProjectStorage`] brings it.
    pub storage: Option<ProjectStorage>,
}

/// What a project's disk costs per session: each session's worktree is a
/// full copy of the checkout unless the volume can clone files
/// (copy-on-write: Btrfs, XFS, APFS, ReFS / a Windows Dev Drive).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectStorage {
    /// The volume's filesystem as the OS names it (`NTFS`, `ReFS`,
    /// `ext4`, `btrfs`, `apfs`, ...); empty when it couldn't be found.
    pub filesystem: String,
    /// The volume's mount point (`E:\`, `/`, `/mnt/data`); empty when
    /// it couldn't be found.
    pub volume: String,
    /// Files on the volume can be cloned, so sessions share their data.
    pub can_clone: bool,
    /// Bytes of the checkout (the repo's tracked files).
    pub checkout_bytes: u64,
    /// Free bytes on the volume, when known.
    pub free_bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    /// UUID string.
    pub id: String,
    pub project_id: String,
    pub title: Option<String>,
    pub branch: String,
    pub worktree_path: String,
    pub agent: String,
    pub status: SessionStatus,
    pub view: ViewMode,
    pub files: Vec<ChangedFile>,
    /// Unix seconds.
    pub created_at: i64,
    /// Worktree-relative paths an agent is writing right now (between a
    /// file tool's `ToolStart` and `ToolEnd`), for "editing now" markers.
    /// Always empty for agents without hook telemetry.
    pub editing: Vec<String>,
    /// A view switch waiting for the running chat turn to end (see
    /// [`ClientMsg::SwitchView`]); `None` when nothing waits.
    pub pending_view: Option<ViewMode>,
    /// What the session is for (protocol 20).
    pub kind: SessionKind,
    /// GitHub issues this session works on; its merge closes them.
    pub issues: Vec<u64>,
    /// Problems from the agent's last start worth showing (protocol 28),
    /// e.g. a plugin the project enables that isn't installed or is
    /// broken, or a Claude Code too old for `--plugin-dir`. The session
    /// started anyway.
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionStatus {
    Starting,
    Working,
    NeedsInput,
    Idle,
    /// The agent's turn is over and it waits for input, but background
    /// shells it started (a dev server, a watcher) still run (protocol 29).
    /// Acts like [`SessionStatus::Idle`] everywhere but the display.
    Standby {
        shells: u32,
    },
    Exited {
        code: Option<i32>,
    },
    Ended,
    /// The session's worktree folder isn't there (protocol 62), e.g. the
    /// drive holding it isn't mounted yet after a reboot. The session is
    /// kept; it turns `Exited { code: None }` once `missing` is back
    /// (re-checked on `ListSessions` and periodically, and by
    /// `RestartSession`). [`ClientMsg::ForgetSession`] drops it without
    /// touching the disk.
    Unavailable {
        missing: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ViewMode {
    Console,
    Chat,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangedFile {
    pub path: String,
    pub status: FileStatus,
    pub additions: u32,
    pub deletions: u32,
    /// Agents believed to have touched this file.
    pub agents: Vec<AgentRef>,
    /// True when attribution is a guess.
    pub uncertain: bool,
    /// Changes whenever the working-tree file does (a hash of its mtime
    /// and size; 0 when it doesn't exist, e.g. deleted). Lets clients see
    /// edits that keep the line counts (and binary files, always 0/0).
    pub stamp: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileStatus {
    Added,
    Modified,
    Deleted,
    Renamed { from: String },
    Untracked,
}

/// Identifies the main agent (`id == "main"`, `kind == "main"`) or a
/// subagent (`id` = Claude's `agent_id`, `kind` = its `agent_type`, e.g.
/// `general-purpose`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct AgentRef {
    pub id: String,
    pub kind: String,
}

impl AgentRef {
    /// Id and kind of the main agent.
    pub const MAIN: &'static str = "main";

    pub fn main() -> Self {
        Self {
            id: Self::MAIN.into(),
            kind: Self::MAIN.into(),
        }
    }

    pub fn is_main(&self) -> bool {
        self.id == Self::MAIN
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ContentBlock {
    Text(String),
    Image {
        media_type: String,
        #[serde(with = "serde_bytes")]
        data: Vec<u8>,
    },
    File {
        name: String,
        path: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DiffMode {
    Unified,
    SideBySide,
}

/// Which version of a file [`ClientMsg::ReadFileAt`] reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DiffSide {
    /// The session's diff base: the merge-base of its base branch and HEAD.
    Base,
    /// The worktree as it is on disk now (uncommitted changes included).
    Working,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MergeStrategy {
    /// Merge the session branch into the base locally.
    Local,
    /// Push and open a pull request.
    PullRequest { title: String, body: String },
    /// Like [`MergeStrategy::Local`], with the message for the commit of
    /// the uncommitted work (and the merge commit): `title`, a blank line,
    /// then `body` (if not empty).
    LocalWithMessage { title: String, body: String },
}

/// How [`ClientMsg::MergePr`] merges a pull request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PrMergeMethod {
    Squash,
    Merge,
    Rebase,
}

/// Structured events parsed from the agent (hooks / chat stream).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentEvent {
    MessageDelta {
        text: String,
    },
    ToolStart {
        tool_use_id: String,
        tool_name: String,
        agent: AgentRef,
        paths: Vec<String>,
    },
    ToolEnd {
        tool_use_id: String,
        agent: AgentRef,
        paths: Vec<String>,
        ok: bool,
    },
    SubagentStart {
        agent: AgentRef,
    },
    SubagentStop {
        agent: AgentRef,
        /// It outlived the main turn that launched it (a background agent):
        /// Claude wakes the main agent up next. Protocol 32.
        #[serde(default)]
        background: bool,
        /// Background agents still running after this one.
        #[serde(default)]
        still_running: u32,
    },
    TitleChanged {
        title: String,
    },
    TurnDone,
    PermissionAsk {
        request_id: String,
        tool_name: String,
        summary: String,
    },
    Notification {
        kind: String,
        message: String,
    },
    /// A [`AgentEvent::PermissionAsk`] was answered (by any client) or
    /// given up on (timed out, the agent stopped): clients drop its prompt.
    /// Protocol 23; Claude chat-view sessions only.
    PermissionResolved {
        request_id: String,
        allow: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
}

/// An open GitHub pull request, as [`ServerMsg::PullRequests`] lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestInfo {
    pub number: u64,
    pub title: String,
    pub url: String,
    /// The author's GitHub login.
    pub author: String,
    /// The PR's branch.
    pub head: String,
    /// The branch it merges into.
    pub base: String,
    /// Opened from a fork (a session can't be started on it).
    pub cross_repo: bool,
    pub draft: bool,
    /// ISO 8601.
    pub updated_at: String,
    /// Issues the PR closes when merged.
    pub closing_issues: Vec<u64>,
    /// The open session already on this PR, if any.
    pub session_id: Option<String>,
    /// A teammate shared a Claude transcript for this PR's branch.
    pub has_transcript: bool,
}

/// One entry of a [`ServerMsg::HostDirListing`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostDirEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    /// A folder with a `.git` entry directly inside it.
    pub is_git_repo: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffResult {
    pub session_id: String,
    pub files: Vec<FileDiff>,
}

/// One file's diff, laid out for the requested [`DiffMode`].
///
/// Exactly one of `rows` (unified) / `split` (side-by-side) is filled; the
/// other is empty. Both are empty when `binary` or `too_large` is set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileDiff {
    pub path: String,
    pub old_path: Option<String>,
    pub status: FileStatus,
    /// Unified layout ([`DiffMode::Unified`]).
    pub rows: Vec<DiffRow>,
    pub binary: bool,
    /// Side-by-side layout ([`DiffMode::SideBySide`]).
    pub split: Vec<SplitRow>,
    /// Too large to diff at all; no rows are sent.
    pub too_large: bool,
    /// The old side's last line has no trailing newline.
    pub old_no_newline_at_eof: bool,
    /// The new side's last line has no trailing newline.
    pub new_no_newline_at_eof: bool,
}

/// One visual row of a side-by-side diff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SplitRow {
    /// Spans both columns: a [`RowKind::HunkHeader`] or [`RowKind::Collapsed`] row.
    Full(DiffRow),
    /// Left = old side, right = new side. A `None` cell is blank filler
    /// (e.g. the left of a pure addition). Context rows fill both cells.
    Pair {
        left: Option<DiffRow>,
        right: Option<DiffRow>,
    },
}

/// A line (or marker row) of a diff.
///
/// `old_line` / `new_line` are 1-based. For a [`RowKind::Collapsed`] row
/// they are the first hidden line on each side, so the hidden ranges are
/// `old_line..old_line + count` and `new_line..new_line + count`; a
/// client expands it by asking for those lines.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffRow {
    pub kind: RowKind,
    pub old_line: Option<u32>,
    pub new_line: Option<u32>,
    pub text: String,
    pub highlights: Vec<Span>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RowKind {
    Context,
    Added,
    Removed,
    HunkHeader,
    /// Folded run of `count` unchanged lines.
    Collapsed {
        count: u32,
    },
}

/// Highlight span over a [`DiffRow::text`], in byte offsets.
///
/// Syntax spans (`emphasis == false`) carry a `style` id from the table in
/// `vibe_diff::style` (0 = plain). Word-diff spans (`emphasis == true`) have
/// `style == 0` and may overlap syntax spans: paint the syntax color as the
/// foreground and emphasis as a stronger background.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Span {
    pub start: u32,
    pub end: u32,
    /// Highlight class id.
    pub style: u16,
    /// Word-diff emphasis.
    pub emphasis: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeResult {
    pub session_id: String,
    pub ok: bool,
    pub pr_url: Option<String>,
    pub conflicts: Vec<String>,
    pub message: String,
}

/// Reply to [`ClientMsg::MergePreview`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergePreview {
    pub session_id: String,
    /// Branch the session merges into.
    pub base: String,
    /// The session's branch (`vibe/<id8>`).
    pub branch: String,
    /// Commits on the session branch not on `base`.
    pub ahead_commits: u32,
    /// Commits on HEAD that aren't on `origin/<branch>` (all of
    /// `ahead_commits` when the branch was never pushed): what a push to
    /// an open PR would add, besides the uncommitted files.
    pub unpushed_commits: u32,
    /// Uncommitted paths in the worktree (untracked included); a merge
    /// commits them first.
    pub uncommitted_files: u32,
    /// Everything that differs from the base, as in `SessionInfo::files`.
    pub files: Vec<ChangedFile>,
    /// The merge pre-check found no conflicts.
    pub clean: bool,
    /// Paths that would conflict merging into `base` (empty when `clean`).
    pub conflicts: Vec<String>,
    /// The project repo has an `origin` remote.
    pub has_remote: bool,
    pub remote_url: Option<String>,
    /// The `gh` CLI was found on the daemon's (agent) `PATH`.
    pub gh_available: bool,
    pub suggested_title: String,
    pub suggested_body: String,
    /// The session's pull request, if one was opened already.
    pub pr_url: Option<String>,
    /// The session was already merged (locally or its PR).
    pub merged: bool,
    /// Uncommitted files over [`LARGE_FILE_BYTES`] that a merge would
    /// commit, biggest first: candidates for `.gitignore`.
    pub large_files: Vec<LargeFile>,
    /// When more than [`MANY_UNCOMMITTED`] files are uncommitted, where they
    /// are: uncommitted files per top-level directory, most first (at most
    /// 10; root-level files aren't counted). Empty otherwise.
    pub uncommitted_dirs: Vec<DirCount>,
    /// The branch the worktree actually has checked out (`None` on a
    /// detached HEAD). The agent may have switched away from `branch`; a
    /// merge or PR uses this one (or the HEAD commit when detached).
    pub head_branch: Option<String>,
    /// `head_branch` isn't the session's `branch`.
    pub branch_mismatch: bool,
    /// HEAD has no commits that aren't on `base` and nothing is
    /// uncommitted: a merge would do nothing, so it's refused.
    pub nothing_to_merge: bool,
    /// Merged before, and there is new work since: it can be merged again
    /// (`merged` is then false, and a merged PR's `pr_url` is dropped).
    pub merged_before: bool,
    /// GitHub login of who opened the session's PR, when the session
    /// picked up a teammate's PR (`ClientMsg::StartPrSession`).
    #[serde(default)]
    pub pr_author: Option<String>,
    /// The session's PR is someone else's that it picked up (and it isn't
    /// merged and done with): a PR push adds commits to it, never opens
    /// one, and `MergePr` merges *their* PR.
    #[serde(default)]
    pub pr_adopted: bool,
    /// Commits on `origin/<branch>` the worktree's HEAD doesn't have (the
    /// remote branch is fetched first, best effort): a teammate pushed
    /// since. A PR push is refused until they are pulled
    /// ([`ClientMsg::PullSessionBranch`]).
    #[serde(default)]
    pub behind_remote: u32,
}

/// Uncommitted file size above which [`MergePreview::large_files`] warns.
pub const LARGE_FILE_BYTES: u64 = 5 * 1024 * 1024;
/// Uncommitted file count above which [`MergePreview::uncommitted_dirs`]
/// is filled.
pub const MANY_UNCOMMITTED: u32 = 200;

/// A big file in a [`MergePreview`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LargeFile {
    pub path: String,
    pub bytes: u64,
}

/// Uncommitted files under one top-level path in a [`MergePreview`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirCount {
    /// Top-level directory, with a trailing `/`.
    pub path: String,
    pub files: u32,
}

/// State of a GitHub pull request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PrState {
    Open,
    Merged,
    Closed,
}

/// Whether GitHub can merge a pull request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PrMergeable {
    Mergeable,
    Conflicting,
    /// Not computed yet (GitHub answers this lazily).
    Unknown,
}

/// One CI check (check run or commit status) on a pull request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrCheck {
    pub name: String,
    /// GitHub's status, upper case: `QUEUED`, `IN_PROGRESS`, `COMPLETED`, ...
    /// Commit statuses map `PENDING` to `IN_PROGRESS`, anything else to
    /// `COMPLETED`.
    pub status: String,
    /// GitHub's conclusion once completed, upper case: `SUCCESS`,
    /// `FAILURE`, `NEUTRAL`, `SKIPPED`, `CANCELLED`, ...; empty before.
    pub conclusion: String,
    /// The GitHub Actions workflow run behind this check, parsed from its
    /// `detailsUrl` (`.../actions/runs/<run_id>/job/<job_id>`). `None` for
    /// commit statuses and checks from other CI.
    pub run_id: Option<u64>,
    /// The Actions job behind this check; `None` like [`Self::run_id`].
    pub job_id: Option<u64>,
}

/// Reply to [`ClientMsg::PrStatus`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrStatus {
    pub session_id: String,
    pub url: String,
    pub number: u64,
    pub state: PrState,
    pub mergeable: PrMergeable,
    pub checks: Vec<PrCheck>,
}

/// A session the daemon lost track of that can be recovered, see
/// [`ClientMsg::FindLostSessions`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LostSession {
    /// The session id (also the Claude conversation's).
    pub id: String,
    /// Its worktree folder, `None` when it is gone.
    pub worktree_path: Option<String>,
    /// Its branch, `None` when there is none any more (only the transcript
    /// is left).
    pub branch: Option<String>,
    /// Commits on `branch` not pushed (not on its upstream, or not on the
    /// project's default branch when it has none).
    pub unpushed: u32,
    /// Unix seconds of its last activity (the transcript's last write,
    /// else the worktree folder's).
    pub last_active: Option<i64>,
    /// The first prompt of its conversation, as a title guess.
    pub title: Option<String>,
    /// Its Claude transcript exists: recovering it resumes the
    /// conversation.
    pub has_transcript: bool,
    /// `git worktree list` reports its worktree as prunable or its links
    /// broken: recovering runs `git worktree repair` first.
    pub needs_repair: bool,
}

/// A session that was ended, as kept in the daemon's archive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchivedSession {
    pub id: String,
    pub project_id: String,
    pub title: Option<String>,
    pub branch: String,
    pub base: String,
    pub agent: String,
    pub pr_url: Option<String>,
    /// Unix seconds the session was merged (locally or its PR), if it was.
    pub merged_at: Option<i64>,
    /// Unix seconds.
    pub created_at: i64,
    /// Unix seconds.
    pub ended_at: i64,
    /// Files changed against the base when it was merged or ended.
    pub files_changed: u32,
    pub additions: u32,
    pub deletions: u32,
}

/// One entry of a session's chat log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatEntry {
    pub seq: u64,
    pub event: ChatEvent,
}

/// A viewable file in a [`ChatEvent::ToolResult`]: an image, a PDF, an
/// HTML page or an SVG drawing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolMedia {
    /// `image/png`, `image/jpeg`, `image/gif`, `image/webp`,
    /// `image/svg+xml`, `application/pdf` or `text/html`.
    pub media_type: String,
    /// The file's name (`a.png`) when it came from a file, else empty.
    pub name: String,
    #[serde(with = "serde_bytes")]
    pub data: Vec<u8>,
}

/// One step of a chat-view conversation, normalized from Claude's
/// stream-json output (or imported from its transcript when a session
/// switches from the console to chat).
///
/// An assistant message is `AssistantStart`, then its content in order
/// (`ThinkingDelta` / `TextDelta` chunks, `ToolUse`s), then
/// `AssistantEnd`. A `TextDelta` after a `ToolUse` of the same message
/// starts a new paragraph. Messages of a sub-agent carry the
/// `parent_tool_use_id` of the `Task`/`Agent` tool call that runs it.
/// `id` is Claude's message id (`msg_...`) for assistant messages and a
/// daemon-made id for user messages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChatEvent {
    /// A message the user sent (or, imported, typed in the console).
    /// `File` blocks are as sent; the agent got them as text.
    UserMessage {
        id: String,
        blocks: Vec<ContentBlock>,
    },
    AssistantStart {
        id: String,
        parent_tool_use_id: Option<String>,
        /// Model id, e.g. `claude-opus-5-5`; empty if unknown.
        model: String,
    },
    TextDelta {
        id: String,
        text: String,
    },
    /// Thinking text. Claude often redacts it: an empty `text` just means
    /// "thinking now" (sent once at the start of a thinking block).
    ThinkingDelta {
        id: String,
        text: String,
    },
    ToolUse {
        /// Assistant message id.
        id: String,
        tool_use_id: String,
        name: String,
        /// The tool input as JSON (at most 16 KiB, else cut and not valid JSON).
        input_json: String,
        parent_tool_use_id: Option<String>,
    },
    ToolResult {
        tool_use_id: String,
        is_error: bool,
        /// The result's text (at most 16 KiB; images become `[image]`).
        content_text: String,
        parent_tool_use_id: Option<String>,
        /// What the chat can show of the result besides its text: the
        /// images and PDFs the tool returned, and the HTML / SVG file a
        /// `Read` read (since protocol 67).
        #[serde(default)]
        media: Vec<ToolMedia>,
    },
    AssistantEnd {
        id: String,
    },
    /// The turn is over (Claude's `result`): the session is idle again.
    TurnResult(TurnResult),
    /// Something went wrong outside a turn's result: the chat process
    /// failed to start or died, or its output was unreadable.
    Error {
        message: String,
    },
    /// Transient progress worth showing, e.g. an API retry or compaction.
    Status {
        text: String,
    },
    /// The agent's current plan (ACP agents): the whole list, replacing
    /// any earlier plan of the same turn.
    Plan {
        entries: Vec<PlanEntry>,
    },
    /// A one-line summary of a finished tool call's result, written by a
    /// small model after the call ("41 passed, 2 failed in vibe-core").
    /// Made once per call and kept in the log; may never come.
    ToolSummary {
        tool_use_id: String,
        text: String,
    },
    /// A sub-agent started (Claude's `system/task_started` of a
    /// `local_agent`). Its messages carry `tool_use_id` as their
    /// `parent_tool_use_id`.
    AgentStarted {
        /// The `Task`/`Agent` call that launched it.
        tool_use_id: String,
        /// Claude's agent id (the hooks' `agent_id`, as in file badges).
        agent_id: String,
        /// `subagent_type`, e.g. `general-purpose`; empty if unknown.
        kind: String,
        description: String,
        /// It runs in the background: its call's result comes at once and
        /// it keeps working after the turn ends, until [`Self::AgentFinished`].
        background: bool,
        /// The prompt it was given (at most 16 KiB).
        prompt: String,
        /// Unix milliseconds, when the daemon saw it start.
        started_at_ms: u64,
    },
    /// A running sub-agent's latest step (`system/task_progress`, after
    /// each of its tool calls).
    AgentProgress {
        tool_use_id: String,
        /// What it is doing, e.g. "Reading f3.txt".
        activity: String,
        usage: AgentUsage,
    },
    /// A sub-agent is done (`system/task_notification`).
    AgentFinished {
        tool_use_id: String,
        /// `completed`, `failed`, `killed`, ...
        status: String,
        /// Its final text, as Claude summarizes it (at most 16 KiB).
        summary: String,
        usage: AgentUsage,
    },
    /// A labelled line across the conversation (protocol 57), e.g. above a
    /// teammate's conversation brought into a session picked up from their
    /// pull request ("Conversation from @alice's session, shared ...").
    Divider {
        text: String,
    },
}

/// What a sub-agent used so far ([`ChatEvent::AgentProgress`] /
/// [`ChatEvent::AgentFinished`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentUsage {
    pub tool_uses: u32,
    pub total_tokens: u64,
    /// Since it started.
    pub duration_ms: u64,
}

/// One step of a [`ChatEvent::Plan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanEntry {
    pub content: String,
    pub status: PlanStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlanStatus {
    Pending,
    InProgress,
    Completed,
}

/// Summary of a finished chat turn ([`ChatEvent::TurnResult`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnResult {
    pub is_error: bool,
    /// Claude's result subtype: `success`, `error_during_execution`,
    /// `error_max_turns`, ...
    pub subtype: String,
    /// The turn ended because of [`ClientMsg::Interrupt`].
    pub interrupted: bool,
    pub duration_ms: u64,
    /// Claude's running cost total for the session, in millionths of a
    /// USD (`None` if not reported).
    pub cost_usd_micros: Option<u64>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_creation_tokens: u64,
    pub num_turns: u32,
    /// The final result text (or error text), at most 16 KiB.
    pub text: String,
}

// ---- Schedules (protocol 43) ----
// `Cadence::to_cron` / `describe` and the other helpers: `crate::schedule`.

/// A time of day on the daemon host's clock (24 h).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TimeOfDay {
    /// 0-23.
    pub hour: u8,
    /// 0-59.
    pub minute: u8,
}

/// A day of the week.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Weekday {
    Mon,
    Tue,
    Wed,
    Thu,
    Fri,
    Sat,
    Sun,
}

/// When a schedule fires, on the daemon host's clock. Structured rather
/// than a cron string so both OS backends (cron, Task Scheduler) can
/// translate it; see [`Cadence::to_cron`] and [`Cadence::describe`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Cadence {
    /// Every `n` minutes (1-59), on the minutes of the hour divisible by
    /// `n`.
    EveryMinutes(u32),
    /// Every `n` hours (1-23), on the hour, at the hours divisible by `n`.
    EveryHours(u32),
    Daily {
        at: TimeOfDay,
    },
    /// On each of `days` (at least one).
    Weekly {
        days: Vec<Weekday>,
        at: TimeOfDay,
    },
    /// On day `day` (1-31) of each month; months without it are skipped.
    Monthly {
        day: u8,
        at: TimeOfDay,
    },
}

/// What a schedule runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Job {
    /// `command` through the user's shell (`$SHELL -c`, `cmd /C` on
    /// Windows) with the agent PATH, in `cwd` (default: the project's
    /// checkout, else the home folder). Output is stdout and stderr.
    Shell {
        command: String,
        cwd: Option<String>,
    },
    /// A headless `claude -p` run of `prompt` in the project's checkout
    /// (the home folder when the schedule has no project), with the user's
    /// settings and MCP servers. Output is Claude's answer.
    ClaudePrompt {
        prompt: String,
        /// Ask Claude to answer with a Vibe page-kit fragment, which the
        /// run keeps as [`OutputFormat::Html`] (protocol 50). On for new
        /// schedules; off for schedules saved before it existed, which
        /// keep their Markdown answers.
        #[serde(default)]
        html: bool,
    },
    /// Start a Vibe session in the schedule's project (required) with
    /// `prompt` as its first prompt, the way [`ClientMsg::CreateSession`]
    /// does; `agent` as there (`None`: the project's default agent). The
    /// run records the session ([`ScheduleRun::session_id`]), which stays
    /// open for the user to pick up (protocol 46).
    StartSession {
        prompt: String,
        agent: Option<String>,
    },
    /// A headless `claude -p` run of `prompt` in the schedule's project
    /// (required) with a `file_issue` tool that files GitHub issues on the
    /// project's repository through its GitHub connector. The run records
    /// them ([`ScheduleRun::issues`]); none is a valid result (protocol
    /// 46).
    FileIssues { prompt: String },
}

/// A recurring job, kept as `<state>/schedules/<id>.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Schedule {
    /// Lowercase letters, digits and `-` (it goes on a crontab line).
    /// Empty in a [`ClientMsg::UpsertSchedule`] for a new schedule.
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub cadence: Cadence,
    pub job: Job,
    /// The project it runs in (its main checkout), if any.
    pub project_id: Option<String>,
    /// Unix seconds.
    pub created_at: i64,
    /// A run still going after this many seconds is killed and recorded
    /// as [`ScheduleRunStatus::TimedOut`]. 0 means the default (30 min,
    /// [`crate::schedule::DEFAULT_TIMEOUT_SECS`]).
    pub timeout_secs: u32,
    /// "Notify me": its finished runs post a [`NotifyKind::ScheduleRun`]
    /// notification to the host's hub (protocol 49). On by default (also
    /// for schedules saved before it existed); off keeps a noisy
    /// every-few-minutes job silent.
    #[serde(default = "crate::schedule::notify_default")]
    pub notify: bool,
}

/// One schedule as [`ServerMsg::Schedules`] lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleInfo {
    pub schedule: Schedule,
    /// [`Cadence::describe`], e.g. "Every weekday at 7:00".
    pub describe: String,
    /// Its newest run (its output cut to the last few KB), if any.
    pub last_run: Option<ScheduleRun>,
    /// A run of it is going now.
    pub running: bool,
}

/// Who started a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ScheduleTrigger {
    /// "Run now" in a client.
    Manual,
    /// The OS scheduler, through `vibed schedule fire <id>`.
    Timer,
}

/// How a run went.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ScheduleRunStatus {
    Running,
    /// Exit status 0.
    Succeeded,
    /// A non-zero exit, or the job couldn't start (the output says why).
    Failed,
    /// Killed after the schedule's timeout.
    TimedOut,
    /// Not started: a run of the same schedule was still going.
    Skipped,
}

/// One run of a schedule, kept as
/// `<state>/schedules/runs/<schedule_id>/<id>.json` (the last 50).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleRun {
    /// Unique among the schedule's runs, and they sort by it in start
    /// order (unix milliseconds, zero-padded).
    pub id: String,
    pub schedule_id: String,
    pub trigger: ScheduleTrigger,
    /// Unix seconds.
    pub started: i64,
    /// Unix seconds; `None` while running.
    pub finished: Option<i64>,
    pub status: ScheduleRunStatus,
    /// What the job printed (or why it couldn't start), at most about
    /// 256 KB: a longer output keeps its end, after a note.
    pub output: String,
    /// The job's exit status, when it exited by itself.
    pub exit_code: Option<i32>,
    /// The session a [`Job::StartSession`] run started (protocol 46).
    #[serde(default)]
    pub session_id: Option<String>,
    /// The issues a [`Job::FileIssues`] run filed, in order (protocol 46).
    #[serde(default)]
    pub issues: Vec<FiledIssue>,
    /// What `output` holds (protocol 50): [`OutputFormat::Html`] is a bare
    /// page-kit fragment, never cut off, for a client to wrap with its
    /// own copy of the kit. Runs saved before it read as `Text`.
    #[serde(default)]
    pub format: OutputFormat,
}

/// What a [`ScheduleRun::output`] holds (protocol 50).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum OutputFormat {
    /// Plain text or Markdown, as the job printed it.
    #[default]
    Text,
    /// A page-kit fragment from a [`Job::ClaudePrompt`] with `html` on.
    Html,
}

/// A GitHub issue a [`Job::FileIssues`] run filed (protocol 46).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FiledIssue {
    pub number: u64,
    pub title: String,
    /// Its page on GitHub.
    pub url: String,
}

/// A schedule drafted from a spoken or typed request, for the builder to
/// show; see [`ClientMsg::DraftScheduleFromText`] (protocol 45).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleDraft {
    /// Valid as it is (it passed the same checks as `UpsertSchedule`), but
    /// not saved: `id` empty, `enabled` and `notify` on, `created_at` and
    /// `timeout_secs` 0.
    pub schedule: Schedule,
    /// What the request left open and was filled in, in words ("in the
    /// morning" taken as 7:00), for the user to check.
    pub assumptions: Vec<String>,
}

/// A job of the host's scheduler that Vibe doesn't manage (a line of the
/// user's crontab outside the Vibe block, or of `/etc/cron.d`), listed
/// read-only by [`ServerMsg::ForeignSchedules`] (protocol 44).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForeignSchedule {
    /// When it runs, as the scheduler writes it: `0 7 * * 1-5`,
    /// `@reboot`.
    pub when: String,
    /// What it runs.
    pub command: String,
    /// Where it is: `crontab` (the user's), `/etc/cron.d/<file>`.
    pub source: String,
    /// The user it runs as, when the source says (`/etc/cron.d`).
    pub user: Option<String>,
}

/// Whether the host's scheduler will fire the schedules (protocol 44).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SchedulerStatus {
    /// `cron`, or empty when this daemon has no OS scheduler (schedules
    /// then run only with "Run now").
    pub backend: String,
    /// Why schedules may not fire on their own, if anything stands in the
    /// way: no `crontab` command, the cron service not running, the last
    /// sync failing, no OS scheduler.
    pub problem: Option<String>,
}

#[cfg(test)]
mod token_counts_tests {
    use super::TokenCounts;

    #[test]
    fn add_and_total_saturate() {
        let mut t = TokenCounts {
            input: u64::MAX - 1,
            output: 5,
            ..Default::default()
        };
        t.add(&TokenCounts {
            input: 10,
            output: 1,
            ..Default::default()
        });
        assert_eq!((t.input, t.output), (u64::MAX, 6));
        assert_eq!(t.total(), u64::MAX);
    }
}
