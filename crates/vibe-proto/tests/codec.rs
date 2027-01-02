//! Codec, framing, and handshake tests for `vibe-proto`.

use bytes::{BufMut, Bytes, BytesMut};
use tokio_util::codec::{Decoder, Encoder};
use vibe_proto::*;

fn encode(frame: Frame) -> BytesMut {
    let mut buf = BytesMut::new();
    FrameCodec::default()
        .encode(frame, &mut buf)
        .expect("encode");
    buf
}

fn decode_one(buf: &mut BytesMut) -> Frame {
    let frame = FrameCodec::default()
        .decode(buf)
        .expect("decode")
        .expect("complete frame");
    assert!(buf.is_empty(), "codec left {} trailing bytes", buf.len());
    frame
}

fn agent(id: &str) -> AgentRef {
    AgentRef {
        id: id.into(),
        kind: "claude".into(),
    }
}

fn dev_drive_spec() -> DevDriveSpec {
    DevDriveSpec {
        vhdx_path: "E:\\Vibe Drives\\VibeDevDrive.vhdx".into(),
        size_gb: 120,
        letter: 'X',
        label: "Vibe".into(),
    }
}

fn project() -> ProjectInfo {
    ProjectInfo {
        id: "my-app".into(),
        name: "My App".into(),
        path: "/home/u/vibed/my-app".into(),
        branch: Some("main".into()),
        active_sessions: 2,
        last_opened: Some(1_766_300_000),
        external: false,
        default_agent: Some("gemini".into()),
        share_transcripts: false,
        storage: Some(ProjectStorage {
            filesystem: "NTFS".into(),
            volume: "E:\\".into(),
            can_clone: false,
            checkout_bytes: 30 << 30,
            free_bytes: Some(1 << 40),
        }),
    }
}

fn agent_config(name: &str, protocol: AgentProtocol) -> AgentConfig {
    AgentConfig {
        name: name.into(),
        command: name.into(),
        protocol,
        args: vec!["--yes".into()],
        resume_args: vec![],
        acp_args: vec!["--experimental-acp".into()],
        claude_hooks: protocol == AgentProtocol::Claude,
        session_prompt: false,
    }
}

fn agent_info(name: &str, protocol: AgentProtocol, available: bool) -> AgentInfo {
    AgentInfo {
        name: name.into(),
        command: name.into(),
        protocol,
        available,
        reason: (!available).then(|| format!("`{name}` is not installed")),
        builtin: name != "aider",
        config: agent_config(name, protocol),
    }
}

fn session() -> SessionInfo {
    SessionInfo {
        id: "0b6c3a0e-8f1d-4a52-9d5e-2f7c1a3b4c5d".into(),
        project_id: "my-app".into(),
        title: Some("Fix login".into()),
        branch: "vibe/fix-login".into(),
        worktree_path: "/home/u/vibed/.worktrees/fix-login".into(),
        agent: "claude".into(),
        status: SessionStatus::Exited { code: Some(-1) },
        view: ViewMode::Chat,
        files: vec![
            ChangedFile {
                path: "src/a.rs".into(),
                status: FileStatus::Renamed {
                    from: "src/old.rs".into(),
                },
                additions: 10,
                deletions: 3,
                agents: vec![agent("main"), agent("sub-1")],
                uncertain: true,
                stamp: 0x1234_5678_9abc_def0,
            },
            ChangedFile {
                path: "b.txt".into(),
                status: FileStatus::Untracked,
                additions: 0,
                deletions: 0,
                agents: vec![],
                uncertain: false,
                stamp: 0,
            },
        ],
        created_at: 1_766_300_123,
        editing: vec!["a.txt".into()],
        pending_view: Some(ViewMode::Console),
        kind: SessionKind::Spike {
            thread_id: "t".into(),
            spike_id: "s1".into(),
        },
        issues: vec![12, 14],
        warnings: vec!["Plugin \"x\" is enabled for this project but not installed.".into()],
    }
}

fn claude_profile() -> ClaudeProfile {
    ClaudeProfile {
        version: CLAUDE_PROFILE_VERSION,
        name: "my-server".into(),
        marketplaces: vec![ClaudeProfileMarketplace {
            name: "claude-plugins-official".into(),
            source: "anthropics/claude-plugins-official".into(),
            kind: "github".into(),
        }],
        plugins: vec![ClaudeProfilePlugin {
            id: "fmt@market".into(),
            enabled: false,
            config: [("retries".to_string(), "3".to_string())].into(),
        }],
        mcp_servers: vec![ClaudeProfileMcpServer {
            name: "ctx".into(),
            transport: "stdio".into(),
            command: "npx".into(),
            args: vec!["-y".into(), "ctx".into()],
            url: String::new(),
            env: vec![ClaudeProfileValue {
                name: "TOKEN".into(),
                value: Some("s3cret".into()),
            }],
            headers: vec![ClaudeProfileValue {
                name: "Authorization".into(),
                value: None,
            }],
        }],
        instructions: Some("- Be brief.\n".into()),
        missing_secrets: vec![ClaudeProfileSecret {
            kind: ClaudeSecretKind::PluginOption,
            owner: "fmt@market".into(),
            key: "api_token".into(),
            description: "API token".into(),
        }],
        includes_secrets: true,
    }
}

fn client_samples() -> Vec<ClientMsg> {
    let sid = || "sess-1".to_string();
    vec![
        ClientMsg::Hello {
            version: PROTOCOL_VERSION,
            token: Some("t0k".into()),
        },
        ClientMsg::Hello {
            version: 7,
            token: None,
        },
        ClientMsg::ListProjects,
        ClientMsg::CreateProject { name: "new".into() },
        ClientMsg::AddExistingProject {
            path: "/src/thing".into(),
            trust: true,
        },
        ClientMsg::OpenProject {
            project_id: "my-app".into(),
        },
        ClientMsg::CreateSession {
            project_id: "my-app".into(),
            base: Some("main".into()),
            agent: Some("claude".into()),
            prompt: Some("do the thing".into()),
            chat: true,
        },
        ClientMsg::CreateSession {
            project_id: "p".into(),
            base: None,
            agent: None,
            prompt: None,
            chat: false,
        },
        ClientMsg::ListSessions {
            project_id: Some("my-app".into()),
        },
        ClientMsg::ListSessions { project_id: None },
        ClientMsg::Attach {
            session_id: sid(),
            since_offset: Some(u64::MAX),
        },
        ClientMsg::Attach {
            session_id: sid(),
            since_offset: None,
        },
        ClientMsg::Detach { session_id: sid() },
        ClientMsg::PtyInput {
            session_id: sid(),
            bytes: vec![0x1b, b'[', b'A', 0xff, 0x00],
        },
        ClientMsg::PtyResize {
            session_id: sid(),
            cols: 120,
            rows: 40,
        },
        ClientMsg::ChatSend {
            session_id: sid(),
            blocks: vec![
                ContentBlock::Text("héllo 🦀".into()),
                ContentBlock::Image {
                    media_type: "image/png".into(),
                    data: vec![0x89, b'P', b'N', b'G'],
                },
                ContentBlock::File {
                    name: "a.rs".into(),
                    path: "src/a.rs".into(),
                },
            ],
        },
        ClientMsg::Interrupt { session_id: sid() },
        ClientMsg::SwitchView {
            session_id: sid(),
            view: ViewMode::Console,
        },
        ClientMsg::SwitchViewNow {
            session_id: sid(),
            view: ViewMode::Console,
        },
        ClientMsg::PermissionReply {
            session_id: sid(),
            request_id: "r1".into(),
            allow: true,
        },
        ClientMsg::GetDiff {
            session_id: sid(),
            path: Some("src/a.rs".into()),
            mode: DiffMode::SideBySide,
        },
        ClientMsg::GetDiff {
            session_id: sid(),
            path: None,
            mode: DiffMode::Unified,
        },
        ClientMsg::ReadFile {
            scope: FileScope::Project {
                project_id: "p".into(),
            },
            path: "README.md".into(),
        },
        ClientMsg::UploadFile {
            scope: FileScope::Session { session_id: sid() },
            path: "img.png".into(),
            bytes: (0..=255).collect(),
        },
        ClientMsg::ListDir {
            scope: FileScope::Session { session_id: sid() },
            path: ".".into(),
        },
        ClientMsg::Merge {
            session_id: sid(),
            strategy: MergeStrategy::Local,
        },
        ClientMsg::Merge {
            session_id: sid(),
            strategy: MergeStrategy::PullRequest {
                title: "T".into(),
                body: "B".into(),
            },
        },
        ClientMsg::EndSession {
            session_id: sid(),
            cleanup: true,
            keep_branch: true,
        },
        ClientMsg::Ping,
        ClientMsg::RestartSession { session_id: sid() },
        ClientMsg::ForgetSession { session_id: sid() },
        ClientMsg::StopSession { session_id: sid() },
        ClientMsg::ExpandDiff {
            session_id: sid(),
            path: "src/a.rs".into(),
            old_start: 3,
            new_start: 5,
            count: 30,
            mode: DiffMode::SideBySide,
        },
        ClientMsg::ReadFileAt {
            session_id: sid(),
            path: "logo.png".into(),
            side: DiffSide::Base,
        },
        ClientMsg::ReadFileAt {
            session_id: sid(),
            path: "logo.png".into(),
            side: DiffSide::Working,
        },
        ClientMsg::GetDiffFiles {
            session_id: sid(),
            paths: vec!["src/a.rs".into(), "logo.png".into()],
            mode: DiffMode::Unified,
        },
        ClientMsg::Merge {
            session_id: sid(),
            strategy: MergeStrategy::LocalWithMessage {
                title: "Fix login".into(),
                body: String::new(),
            },
        },
        ClientMsg::MergePreview { session_id: sid() },
        ClientMsg::PullSessionBranch { session_id: sid() },
        ClientMsg::PrStatus { session_id: sid() },
        ClientMsg::MergePr {
            session_id: sid(),
            method: PrMergeMethod::Squash,
        },
        ClientMsg::MergePr {
            session_id: sid(),
            method: PrMergeMethod::Merge,
        },
        ClientMsg::MergePr {
            session_id: sid(),
            method: PrMergeMethod::Rebase,
        },
        ClientMsg::ListArchived {
            project_id: "my-app".into(),
        },
        ClientMsg::FindLostSessions {
            project_id: "my-app".into(),
        },
        ClientMsg::RecoverSession {
            project_id: "my-app".into(),
            id: sid(),
        },
        ClientMsg::ChatHistory {
            session_id: sid(),
            before: None,
            limit: 200,
        },
        ClientMsg::ChatHistory {
            session_id: sid(),
            before: Some(42),
            limit: 50,
        },
        ClientMsg::ListAgents,
        ClientMsg::SaveAgent {
            spec: agent_config("goose", AgentProtocol::Acp),
        },
        ClientMsg::DeleteAgent {
            name: "goose".into(),
        },
        ClientMsg::SetDefaultAgent {
            name: "gemini".into(),
        },
        ClientMsg::SetProjectAgent {
            project_id: "my-app".into(),
            agent: Some("gemini".into()),
        },
        ClientMsg::SetProjectAgent {
            project_id: "my-app".into(),
            agent: None,
        },
        ClientMsg::CheckUpdate {
            platform: "windows-x86_64".into(),
            current_build: Some(57),
            current_commit: "a1b2c3d4e5f6".into(),
            force: true,
        },
        ClientMsg::CheckUpdate {
            platform: "linux-x86_64".into(),
            current_build: None,
            current_commit: String::new(),
            force: false,
        },
        ClientMsg::DownloadUpdate {
            build: 58,
            offset: 3 * 1024 * 1024,
        },
        ClientMsg::WriteFile {
            scope: FileScope::Session {
                session_id: "s1".into(),
            },
            path: "src/main.rs".into(),
            bytes: b"fn main() {}\n".to_vec(),
            expected_sha: Some(
                "ea7aea198bbc8d387f817cb25b26970bde89c202f662017a10346e2d6b79c117".into(),
            ),
        },
        ClientMsg::WriteFile {
            scope: FileScope::Session {
                session_id: "s1".into(),
            },
            path: "new.txt".into(),
            bytes: vec![],
            expected_sha: None,
        },
        ClientMsg::CreatePath {
            scope: FileScope::Session {
                session_id: "s1".into(),
            },
            path: "docs/notes".into(),
            dir: true,
        },
        ClientMsg::RenamePath {
            scope: FileScope::Session {
                session_id: "s1".into(),
            },
            from: "a.md".into(),
            to: "docs/b.md".into(),
        },
        ClientMsg::DeletePath {
            scope: FileScope::Project {
                project_id: "my-app".into(),
            },
            path: "old".into(),
        },
        ClientMsg::TidyDictation {
            text: "hey cloud fix the bug in the voice you eye".into(),
            vocabulary: vec!["Vibe IDE".into(), "vibed".into()],
            context: "Option A or B?".into(),
            model: "sonnet".into(),
        },
        ClientMsg::TidyDictation {
            text: String::new(),
            vocabulary: vec![],
            context: String::new(),
            model: String::new(),
        },
        ClientMsg::GetReadiness { refresh: true },
        ClientMsg::RunSetupAction {
            action: SetupAction::LoginClaudeConsole,
        },
        ClientMsg::RunSetupAction {
            action: SetupAction::DisablePasswordLogin,
        },
        ClientMsg::StopTool {
            id: "tool-1a2b".into(),
        },
        ClientMsg::SetGitIdentity {
            name: "John Willikers".into(),
            email: "jw@example.com".into(),
        },
        ClientMsg::ListConnectors,
        ClientMsg::ConnectorLogin {
            provider: "github".into(),
            host: None,
        },
        ClientMsg::ConnectorLogin {
            provider: "github".into(),
            host: Some("ghe.example.com".into()),
        },
        ClientMsg::ConnectorCancelLogin {
            provider: "github".into(),
            host: "github.com".into(),
        },
        ClientMsg::ConnectorLogout {
            provider: "github".into(),
            host: "github.com".into(),
        },
        ClientMsg::GetUsageHistory {
            from_hour: 499_000,
            to_hour: 499_744,
        },
        ClientMsg::GetRunProfile {
            scope: RunScope::session("s1"),
        },
        ClientMsg::GetRunProfile {
            scope: RunScope::project("p1"),
        },
        ClientMsg::SaveRunProfile {
            scope: RunScope::session("s1"),
        },
        ClientMsg::StartRun {
            scope: RunScope::session("s1"),
            target: "web".into(),
        },
        ClientMsg::StartRun {
            scope: RunScope::project("p1"),
            target: "web".into(),
        },
        ClientMsg::StopRun {
            scope: RunScope::project("p1"),
        },
        ClientMsg::ListRuns,
        ClientMsg::DownloadArtifact {
            run_id: "run-abc".into(),
            index: 1,
            offset: 1 << 20,
        },
        ClientMsg::GetBaseSync {
            project_id: "p".into(),
            fetch: true,
        },
        ClientMsg::SyncBase {
            project_id: "p".into(),
            op: SyncOp::Pull,
        },
        ClientMsg::GetSessionPlan {
            session_id: "s".into(),
            refresh: true,
        },
        ClientMsg::SetPlanTask {
            session_id: "s".into(),
            issue: 12,
            task: PlanTaskRef::Found(1),
            done: true,
        },
        ClientMsg::SetPlanTask {
            session_id: "s".into(),
            issue: 12,
            task: PlanTaskRef::Text("Add `x`".into()),
            done: false,
        },
        ClientMsg::AddFoundTask {
            session_id: "s".into(),
            issue: 12,
            text: "Fix a typo".into(),
            done: true,
        },
        ClientMsg::SetIssueStage {
            session_id: "s".into(),
            issue: 12,
            stage: IssueStage::Merged,
            note: Some("Reviewer: tidy".into()),
        },
        ClientMsg::SetIssueStage {
            session_id: "s".into(),
            issue: 13,
            stage: IssueStage::Building,
            note: None,
        },
        ClientMsg::GetClaudeSettings,
        ClientMsg::SaveClaudeSettings {
            skip_permissions: false,
            model: Some("opus".into()),
        },
        ClientMsg::ListMemory,
        ClientMsg::ReadMemory {
            path: "/h/.claude/CLAUDE.md".into(),
        },
        ClientMsg::WriteMemory {
            path: "/h/.claude/CLAUDE.md".into(),
            text: "- be nice\n".into(),
            expected_sha: Some("ab".into()),
        },
        ClientMsg::DeleteMemory {
            path: "/h/.claude/projects/-p/memory/x.md".into(),
        },
        ClientMsg::ListMcpServers { health: true },
        ClientMsg::ListClaudePlugins,
        ClientMsg::SetClaudePluginEnabled {
            id: "fmt@market".into(),
            enabled: false,
        },
        ClientMsg::UpdateClaudePlugin {
            id: "fmt@market".into(),
        },
        ClientMsg::UninstallClaudePlugin {
            id: "fmt@market".into(),
        },
        ClientMsg::GetClaudePluginConfig {
            id: "fmt@market".into(),
        },
        ClientMsg::SaveClaudePluginConfig {
            id: "fmt@market".into(),
            values: [("api_token".to_string(), "sk".to_string())].into(),
        },
        ClientMsg::ListClaudeMarketplaces,
        ClientMsg::AddClaudeMarketplace {
            source: "anthropics/claude-plugins-official".into(),
        },
        ClientMsg::RemoveClaudeMarketplace {
            name: "market".into(),
        },
        ClientMsg::UpdateClaudeMarketplace {
            name: "market".into(),
        },
        ClientMsg::ListAvailableClaudePlugins,
        ClientMsg::InstallClaudePlugin {
            id: "fmt@market".into(),
            accept_command: Some("ab".repeat(32)),
        },
        ClientMsg::ExportClaudeProfile {
            include_secrets: true,
            include_instructions: false,
        },
        ClientMsg::PreviewClaudeProfile {
            profile: Box::new(claude_profile()),
        },
        ClientMsg::ApplyClaudeProfile {
            profile: Box::new(claude_profile()),
            secrets: vec![ClaudeProfileSecretValue {
                kind: ClaudeSecretKind::McpHeader,
                owner: "ctx".into(),
                key: "Authorization".into(),
                value: "Bearer t".into(),
            }],
            selected: vec![
                ClaudeProfileItemRef {
                    kind: ClaudeProfileKind::Plugin,
                    name: "fmt@market".into(),
                },
                ClaudeProfileItemRef {
                    kind: ClaudeProfileKind::Instructions,
                    name: String::new(),
                },
            ],
            instructions_mode: ClaudeInstructionsMode::Replace,
            accept_commands: vec!["ab".repeat(32)],
        },
        ClientMsg::AddMcpServer {
            server: McpServerSpec {
                name: "ctx".into(),
                transport: "http".into(),
                command: String::new(),
                args: vec![],
                url: "https://x.example/mcp".into(),
                env: vec![("A".into(), "1".into())],
                headers: vec![("Authorization".into(), "Bearer t".into())],
            },
        },
        ClientMsg::RemoveMcpServer { name: "ctx".into() },
        ClientMsg::InstallMcpFromGitHub {
            url: "https://github.com/o/r".into(),
        },
        ClientMsg::StartIssueSession {
            project_id: "p".into(),
            issue_number: 49,
            mode: IssueSessionMode::Epic,
            chat: true,
        },
        ClientMsg::StartIssueSession {
            project_id: "p".into(),
            issue_number: 10,
            mode: IssueSessionMode::PerChild,
            chat: false,
        },
        ClientMsg::AddIdea {
            project_id: "p".into(),
            text: "dark mode".into(),
            attachments: vec![],
        },
        ClientMsg::AddIdea {
            project_id: "p".into(),
            text: String::new(),
            attachments: vec![
                IdeaUpload {
                    name: "shot.png".into(),
                    bytes: b"\x89PNG\r\n\x1a\n..".to_vec(),
                },
                IdeaUpload {
                    name: "notes.txt".into(),
                    bytes: b"hi".to_vec(),
                },
            ],
        },
        ClientMsg::GetIdeaAttachment {
            project_id: "p".into(),
            idea_id: "ab12cd34".into(),
            name: "shot.png".into(),
        },
        ClientMsg::EditIdea {
            project_id: "p".into(),
            idea_id: "ab12cd34".into(),
            text: "dark mode, also for the editor".into(),
            attachments: vec![IdeaUpload {
                name: "shot.png".into(),
                bytes: b"\x89PNG\r\n\x1a\n..".to_vec(),
            }],
        },
        ClientMsg::SessionDigest {
            session_id: "s1".into(),
        },
        ClientMsg::SearchTranscripts {
            query: "dale tavern".into(),
            limit: 10,
        },
        ClientMsg::WatchSystem { on: true },
        ClientMsg::WatchSystem { on: false },
        ClientMsg::WatchRun {
            run_id: "t-1".into(),
            on: true,
        },
        ClientMsg::WatchRun {
            run_id: "t-1".into(),
            on: false,
        },
        ClientMsg::DevDrivePreflight { spec: None },
        ClientMsg::DevDrivePreflight {
            spec: Some(dev_drive_spec()),
        },
        ClientMsg::CreateDevDrive {
            spec: dev_drive_spec(),
        },
        ClientMsg::DevDriveStatus,
        ClientMsg::DevDriveAction {
            vhdx_path: "E:\\Vibe Drives\\VibeDevDrive.vhdx".into(),
            action: DevDriveAction::Reattach,
        },
        ClientMsg::DevDriveAction {
            vhdx_path: "E:\\x.vhdx".into(),
            action: DevDriveAction::ScanFix,
        },
        ClientMsg::DevDriveAction {
            vhdx_path: "E:\\x.vhdx".into(),
            action: DevDriveAction::UpdateTask,
        },
        ClientMsg::SetProjectsRoot {
            path: "X:\\vibed".into(),
        },
        ClientMsg::ListPlugins,
        ClientMsg::InstallPlugin {
            source: "https://github.com/o/r#main:plugins/unity".into(),
        },
        ClientMsg::UpdatePlugin {
            name: "unity".into(),
        },
        ClientMsg::RemovePlugin {
            name: "unity".into(),
        },
        ClientMsg::SetProjectPlugins {
            project_id: "p".into(),
            enabled: vec!["unity".into(), "hello".into()],
        },
        ClientMsg::InstallPluginRequirement {
            plugin: "unity".into(),
            requirement: "unity-hub".into(),
        },
        ClientMsg::UnmergedCommits { session_id: sid() },
        ClientMsg::StartFeedback {
            first_message: "the diff view flickers".into(),
            client_version: "0.1.0+build.57".into(),
            client_os: "windows x86_64".into(),
        },
        ClientMsg::GetFeedback { session_id: sid() },
        ClientMsg::SendFeedback { session_id: sid() },
        ClientMsg::AttachFeedbackLogs {
            session_id: sid(),
            gui_log: Some("[INFO vibe_gui] connected to ~\n".into()),
        },
        ClientMsg::AttachFeedbackLogs {
            session_id: sid(),
            gui_log: None,
        },
        ClientMsg::DetachFeedbackLogs { session_id: sid() },
        ClientMsg::ListSchedules,
        ClientMsg::UpsertSchedule {
            schedule: schedule(),
        },
        ClientMsg::UpsertSchedule {
            schedule: Schedule {
                id: String::new(),
                cadence: Cadence::Monthly {
                    day: 31,
                    at: TimeOfDay {
                        hour: 23,
                        minute: 59,
                    },
                },
                job: Job::ClaudePrompt {
                    prompt: "Summarize the news".into(),
                    html: true,
                },
                project_id: None,
                ..schedule()
            },
        },
        ClientMsg::UpsertSchedule {
            schedule: Schedule {
                job: Job::StartSession {
                    prompt: "Triage the open bugs".into(),
                    agent: Some("claude".into()),
                },
                ..schedule()
            },
        },
        ClientMsg::UpsertSchedule {
            schedule: Schedule {
                job: Job::FileIssues {
                    prompt: "File an issue per TODO".into(),
                },
                ..schedule()
            },
        },
        ClientMsg::DeleteSchedule { id: "a1b2".into() },
        ClientMsg::RunScheduleNow {
            id: "a1b2".into(),
            trigger: ScheduleTrigger::Timer,
        },
        ClientMsg::ListScheduleRuns { id: "a1b2".into() },
        ClientMsg::ListForeignSchedules,
        ClientMsg::DraftScheduleFromText {
            text: "every weekday at seven, give me the tech news".into(),
            project_hint: None,
        },
        ClientMsg::DraftScheduleFromText {
            text: String::new(),
            project_hint: Some("vibe-ide".into()),
        },
        ClientMsg::ListNotifications,
        ClientMsg::MarkNotificationsRead { ids: vec![] },
        ClientMsg::MarkNotificationsRead {
            ids: vec!["n-1".into(), "n-2".into()],
        },
        ClientMsg::GetNotifySettings,
        ClientMsg::SetNotifySettings(Box::new(NotifySettings {
            quiet: Some("22:00-07:00".into()),
            ..NotifySettings::default()
        })),
        ClientMsg::SetProjectMuted {
            project_id: "p".into(),
            muted: true,
        },
        ClientMsg::SendTestNotification,
        ClientMsg::ReportPresence(Box::new(PresenceReport {
            client: "c-1".into(),
            idle_secs: 42,
            locked: false,
        })),
        ClientMsg::SetAway { away: true },
        ClientMsg::BrowseHost { path: None },
        ClientMsg::BrowseHost {
            path: Some("C:\\Users\\me".into()),
        },
        ClientMsg::ListPullRequests {
            project_id: "p".into(),
            refresh: true,
        },
        ClientMsg::StartPrSession {
            project_id: "p".into(),
            number: 42,
            agent: Some("claude".into()),
            chat: true,
            transcript: PrTranscript::Show,
            transcript_session: None,
        },
        ClientMsg::StartPrSession {
            project_id: "p".into(),
            number: 7,
            agent: None,
            chat: false,
            transcript: PrTranscript::Resume,
            transcript_session: Some("11111111-2222-3333-4444-555555555555".into()),
        },
        ClientMsg::SetProjectShareTranscripts {
            project_id: "my-app".into(),
            share: true,
        },
        ClientMsg::ListGithubRepos { query: None },
        ClientMsg::ListGithubRepos {
            query: Some("vibe".into()),
        },
        ClientMsg::ImportGithubProject {
            repo: "ssh://github.com/octo/hello.git".into(),
            name: None,
            trust: true,
        },
        ClientMsg::ImportGithubProject {
            repo: "octo/hello".into(),
            name: Some("hello-2".into()),
            trust: false,
        },
        ClientMsg::MoveProject {
            project_id: "my-game".into(),
            dest: "X:\\MyGame".into(),
        },
        ClientMsg::DeleteOldProjectCopy {
            project_id: "my-game".into(),
            old_path: "C:\\Users\\me\\vibed\\my-game".into(),
        },
        ClientMsg::CheckRepo {
            project_id: "my-app".into(),
        },
        ClientMsg::RepairRepo {
            project_id: "my-app".into(),
        },
        ClientMsg::SetSessionIssues {
            session_id: "s1".into(),
            add: vec![12, 7],
            remove: vec![3],
        },
        ClientMsg::SetSessionIssues {
            session_id: "s1".into(),
            add: vec![],
            remove: vec![],
        },
        ClientMsg::ProposePlanIssue {
            session_id: "s1".into(),
            kind: PlanProposalKind::New {
                title: "Split the parser".into(),
                body: "## Why\nBig.\n\n## Tasks\n- [ ] Split\n".into(),
                labels: vec!["enhancement".into()],
            },
            reason: Some("It grew".into()),
        },
        ClientMsg::ProposePlanIssue {
            session_id: "s1".into(),
            kind: PlanProposalKind::Existing {
                number: 45,
                title: String::new(),
            },
            reason: None,
        },
        ClientMsg::AcceptPlanProposal {
            session_id: "s1".into(),
            id: "p1".into(),
            edit: Some(ProposalEdit {
                title: "Split it".into(),
                body: "b".into(),
                labels: vec![],
            }),
        },
        ClientMsg::AcceptPlanProposal {
            session_id: "s1".into(),
            id: "p2".into(),
            edit: None,
        },
        ClientMsg::DiscardPlanProposal {
            session_id: "s1".into(),
            id: "p1".into(),
        },
    ]
}

fn schedule() -> Schedule {
    Schedule {
        id: "a1b2".into(),
        name: "Backup".into(),
        enabled: true,
        cadence: Cadence::Weekly {
            days: vec![Weekday::Mon, Weekday::Fri],
            at: TimeOfDay { hour: 7, minute: 5 },
        },
        job: Job::Shell {
            command: "make backup".into(),
            cwd: Some("/srv".into()),
        },
        project_id: Some("p1".into()),
        created_at: 1_767_000_000,
        timeout_secs: 0,
        // Off, so the round trip shows it travels.
        notify: false,
    }
}

fn schedule_run(status: ScheduleRunStatus) -> ScheduleRun {
    ScheduleRun {
        id: "0001767000000123".into(),
        schedule_id: "a1b2".into(),
        trigger: ScheduleTrigger::Manual,
        started: 1_767_000_000,
        finished: (status != ScheduleRunStatus::Running).then_some(1_767_000_009),
        status,
        output: "done\n".into(),
        exit_code: Some(0),
        session_id: None,
        issues: Vec::new(),
        format: OutputFormat::Text,
    }
}

fn update_meta() -> UpdateMeta {
    UpdateMeta {
        build: 58,
        commit: "0123456789abcdef0123456789abcdef01234567".into(),
        version: "0.1.0".into(),
        size: 24_300_756,
        sha256: "ea7aea198bbc8d387f817cb25b26970bde89c202f662017a10346e2d6b79c117".into(),
        file_name: "VibeIDE-Setup-0.1.0-x86_64.exe".into(),
        created_at: "2026-12-21T12:04:58Z".into(),
        title: "Merge pull request #17 from John-Willikers/feat/auto-updates".into(),
    }
}

fn server_samples() -> Vec<ServerMsg> {
    let sid = || "sess-1".to_string();
    let a = agent("main");
    let events = vec![
        AgentEvent::MessageDelta { text: "hi".into() },
        AgentEvent::ToolStart {
            tool_use_id: "tu1".into(),
            tool_name: "Edit".into(),
            agent: a.clone(),
            paths: vec!["src/a.rs".into()],
        },
        AgentEvent::ToolEnd {
            tool_use_id: "tu1".into(),
            agent: a.clone(),
            paths: vec![],
            ok: false,
        },
        AgentEvent::SubagentStart {
            agent: agent("sub-1"),
        },
        AgentEvent::SubagentStop {
            agent: agent("sub-1"),
            background: false,
            still_running: 0,
        },
        AgentEvent::SubagentStop {
            agent: agent("epic-worker-1"),
            background: true,
            still_running: 2,
        },
        AgentEvent::TitleChanged {
            title: "New title".into(),
        },
        AgentEvent::TurnDone,
        AgentEvent::PermissionAsk {
            request_id: "r1".into(),
            tool_name: "Bash".into(),
            summary: "rm -rf".into(),
        },
        AgentEvent::Notification {
            kind: "idle".into(),
            message: "waiting".into(),
        },
    ];
    let mut v = vec![
        ServerMsg::Welcome {
            version: PROTOCOL_VERSION,
            daemon_version: "0.1.0".into(),
            host: "box".into(),
            projects_root: "/home/u/vibed".into(),
            agents: vec![
                agent_info("claude", AgentProtocol::Claude, true),
                agent_info("aider", AgentProtocol::Pty, true),
            ],
            default_agent: "claude".into(),
        },
        ServerMsg::Projects(vec![
            project(),
            ProjectInfo {
                external: true,
                branch: None,
                last_opened: None,
                default_agent: None,
                share_transcripts: true,
                storage: None,
                ..project()
            },
        ]),
        ServerMsg::Projects(vec![]),
        ServerMsg::ProjectOpened(project()),
        ServerMsg::Sessions(vec![session()]),
        ServerMsg::SessionCreated(session()),
        ServerMsg::Attached {
            session_id: sid(),
            channel: 42,
            replay_from: 1 << 40,
            snapshot: Some(vec![0, 1, 0xfe]),
        },
        ServerMsg::Attached {
            session_id: sid(),
            channel: 1,
            replay_from: 0,
            snapshot: None,
        },
        ServerMsg::SessionUpdated(SessionInfo {
            status: SessionStatus::NeedsInput,
            title: None,
            ..session()
        }),
        ServerMsg::DiffResult(DiffResult {
            session_id: sid(),
            files: vec![FileDiff {
                path: "src/a.rs".into(),
                old_path: Some("src/old.rs".into()),
                status: FileStatus::Modified,
                rows: vec![
                    DiffRow {
                        kind: RowKind::HunkHeader,
                        old_line: None,
                        new_line: None,
                        text: "@@ -1 +1 @@".into(),
                        highlights: vec![],
                    },
                    DiffRow {
                        kind: RowKind::Context,
                        old_line: Some(1),
                        new_line: Some(1),
                        text: "fn a() {}".into(),
                        highlights: vec![],
                    },
                    DiffRow {
                        kind: RowKind::Removed,
                        old_line: Some(2),
                        new_line: None,
                        text: "let x = 1;".into(),
                        highlights: vec![Span {
                            start: 0,
                            end: 3,
                            style: 7,
                            emphasis: false,
                        }],
                    },
                    DiffRow {
                        kind: RowKind::Added,
                        old_line: None,
                        new_line: Some(2),
                        text: "let x = 2;".into(),
                        highlights: vec![Span {
                            start: 8,
                            end: 9,
                            style: 0,
                            emphasis: true,
                        }],
                    },
                    DiffRow {
                        kind: RowKind::Collapsed { count: 30 },
                        old_line: Some(3),
                        new_line: Some(3),
                        text: String::new(),
                        highlights: vec![],
                    },
                ],
                binary: false,
                split: vec![],
                too_large: false,
                old_no_newline_at_eof: false,
                new_no_newline_at_eof: true,
            }],
        }),
        ServerMsg::DiffResult(DiffResult {
            session_id: sid(),
            files: vec![
                FileDiff {
                    path: "src/b.rs".into(),
                    old_path: None,
                    status: FileStatus::Modified,
                    rows: vec![],
                    binary: false,
                    split: vec![
                        SplitRow::Full(DiffRow {
                            kind: RowKind::HunkHeader,
                            old_line: None,
                            new_line: None,
                            text: "@@ -1,2 +1,2 @@".into(),
                            highlights: vec![],
                        }),
                        SplitRow::Pair {
                            left: Some(DiffRow {
                                kind: RowKind::Removed,
                                old_line: Some(1),
                                new_line: None,
                                text: "a".into(),
                                highlights: vec![Span {
                                    start: 0,
                                    end: 1,
                                    style: 0,
                                    emphasis: true,
                                }],
                            }),
                            right: None,
                        },
                    ],
                    too_large: false,
                    old_no_newline_at_eof: true,
                    new_no_newline_at_eof: false,
                },
                FileDiff {
                    path: "huge.bin".into(),
                    old_path: None,
                    status: FileStatus::Added,
                    rows: vec![],
                    binary: true,
                    split: vec![],
                    too_large: true,
                    old_no_newline_at_eof: false,
                    new_no_newline_at_eof: false,
                },
            ],
        }),
        ServerMsg::DirListing {
            path: ".".into(),
            entries: vec![
                DirEntry {
                    name: "src".into(),
                    is_dir: true,
                    size: 0,
                },
                DirEntry {
                    name: "Cargo.toml".into(),
                    is_dir: false,
                    size: 512,
                },
            ],
        },
        ServerMsg::FileContent {
            path: "logo.png".into(),
            bytes: vec![0x89, 0x50, 0xff],
            is_binary: true,
        },
        ServerMsg::MergeResult(MergeResult {
            session_id: sid(),
            ok: false,
            pr_url: Some("https://example.com/pr/1".into()),
            conflicts: vec!["src/a.rs".into()],
            message: "conflicts".into(),
        }),
        ServerMsg::Ok,
        ServerMsg::Pong,
        ServerMsg::Error {
            code: ErrorCode::VersionMismatch,
            message: "upgrade".into(),
        },
        ServerMsg::Error {
            code: ErrorCode::NotFound,
            message: "nope".into(),
        },
        ServerMsg::DiffRows {
            session_id: sid(),
            path: "src/a.rs".into(),
            rows: vec![DiffRow {
                kind: RowKind::Context,
                old_line: Some(3),
                new_line: Some(5),
                text: "let y = 3;".into(),
                highlights: vec![Span {
                    start: 0,
                    end: 3,
                    style: 7,
                    emphasis: false,
                }],
            }],
            split: vec![],
        },
        ServerMsg::DiffRows {
            session_id: sid(),
            path: "src/a.rs".into(),
            rows: vec![],
            split: vec![SplitRow::Pair {
                left: Some(DiffRow {
                    kind: RowKind::Context,
                    old_line: Some(3),
                    new_line: Some(5),
                    text: "x".into(),
                    highlights: vec![],
                }),
                right: Some(DiffRow {
                    kind: RowKind::Context,
                    old_line: Some(3),
                    new_line: Some(5),
                    text: "x".into(),
                    highlights: vec![],
                }),
            }],
        },
    ];
    // Every ErrorCode.
    v.extend(
        [
            ErrorCode::VersionMismatch,
            ErrorCode::Unauthorized,
            ErrorCode::NotFound,
            ErrorCode::AlreadyExists,
            ErrorCode::InvalidRequest,
            ErrorCode::Conflict,
            ErrorCode::Io,
            ErrorCode::Internal,
            ErrorCode::NotImplemented,
            ErrorCode::RepoDamaged,
        ]
        .into_iter()
        .map(|code| ServerMsg::Error {
            code,
            message: format!("{code:?}"),
        }),
    );
    // Every SessionStatus, paired with the remaining FileStatus variants.
    let statuses = [
        SessionStatus::Starting,
        SessionStatus::Working,
        SessionStatus::NeedsInput,
        SessionStatus::Idle,
        SessionStatus::Standby { shells: 2 },
        SessionStatus::Exited { code: None },
        SessionStatus::Ended,
        SessionStatus::Unavailable {
            missing: "F:\\vibe\\s1".into(),
        },
    ];
    let file_statuses = [FileStatus::Added, FileStatus::Deleted];
    v.extend(statuses.into_iter().enumerate().map(|(i, status)| {
        let mut s = session();
        s.status = status;
        s.files[0].status = file_statuses[i % 2].clone();
        ServerMsg::SessionUpdated(s)
    }));
    v.extend(events.into_iter().map(|event| ServerMsg::AgentEvent {
        session_id: sid(),
        event,
    }));
    v.push(ServerMsg::MergePreview(Box::new(MergePreview {
        session_id: sid(),
        base: "master".into(),
        branch: "vibe/0b6c3a0e".into(),
        ahead_commits: 2,
        unpushed_commits: 1,
        uncommitted_files: 1,
        files: session().files,
        clean: false,
        conflicts: vec!["src/a.rs".into()],
        has_remote: true,
        remote_url: Some("git@github.com:u/my-app.git".into()),
        gh_available: false,
        suggested_title: "Fix login".into(),
        suggested_body: "Generated in Vibe IDE".into(),
        pr_url: None,
        merged: false,
        large_files: vec![LargeFile {
            path: "data/dump.sql".into(),
            bytes: 9 << 20,
        }],
        uncommitted_dirs: vec![DirCount {
            path: "node_modules/".into(),
            files: 1234,
        }],
        head_branch: Some("feature/login".into()),
        branch_mismatch: true,
        nothing_to_merge: false,
        merged_before: true,
        pr_author: Some("mate".into()),
        pr_adopted: true,
        behind_remote: 3,
    })));
    for (state, mergeable) in [
        (PrState::Open, PrMergeable::Mergeable),
        (PrState::Merged, PrMergeable::Unknown),
        (PrState::Closed, PrMergeable::Conflicting),
    ] {
        v.push(ServerMsg::PrStatus(PrStatus {
            session_id: sid(),
            url: "https://github.com/u/my-app/pull/7".into(),
            number: 7,
            state,
            mergeable,
            checks: vec![PrCheck {
                name: "build".into(),
                status: "COMPLETED".into(),
                conclusion: "SUCCESS".into(),
                run_id: Some(12345),
                job_id: Some(67890),
            }],
        }));
    }
    v.push(ServerMsg::Archived(vec![]));
    v.push(ServerMsg::SessionDigest(Box::new(SessionDigest {
        session_id: sid(),
        first_prompt: Some("Write Dale's dialogue for the tavern".into()),
        recent: vec![
            DigestLine {
                user: true,
                text: "Make him grumpier".into(),
            },
            DigestLine {
                user: false,
                text: "Done: 12 lines in dale.dialogue.".into(),
            },
        ],
    })));
    v.push(ServerMsg::SessionDigest(Box::default()));
    v.push(ServerMsg::TranscriptHits {
        query: "dale tavern".into(),
        hits: vec![TranscriptHit {
            session_id: sid(),
            project_id: "aos-godot".into(),
            title: None,
            branch: "vibe/0b6c3a0e".into(),
            ended: true,
            score: 2003,
            words: 2,
            snippets: vec!["User: …write Dale's tavern lines…".into()],
        }],
    });
    v.push(ServerMsg::LostSessions {
        project_id: "my-app".into(),
        sessions: vec![],
    });
    v.push(ServerMsg::LostSessions {
        project_id: "my-app".into(),
        sessions: vec![
            LostSession {
                id: sid(),
                worktree_path: Some("/home/u/.vibe/worktrees/my-app/x".into()),
                branch: Some("vibe/0b6c3a0e".into()),
                unpushed: 3,
                last_active: Some(1_766_300_000),
                title: Some("Fix login".into()),
                has_transcript: true,
                needs_repair: true,
            },
            LostSession {
                id: sid(),
                worktree_path: None,
                branch: None,
                unpushed: 0,
                last_active: None,
                title: None,
                has_transcript: false,
                needs_repair: false,
            },
        ],
    });
    v.push(ServerMsg::Archived(vec![ArchivedSession {
        id: sid(),
        project_id: "my-app".into(),
        title: Some("Fix login".into()),
        branch: "vibe/0b6c3a0e".into(),
        base: "master".into(),
        agent: "claude".into(),
        pr_url: Some("https://github.com/u/my-app/pull/7".into()),
        merged_at: Some(1_766_300_000),
        created_at: 1_766_200_000,
        ended_at: 1_766_300_100,
        files_changed: 3,
        additions: 40,
        deletions: 2,
    }]));
    let chat = vec![
        ChatEvent::UserMessage {
            id: "u1".into(),
            blocks: vec![
                ContentBlock::Text("look".into()),
                ContentBlock::Image {
                    media_type: "image/png".into(),
                    data: vec![0x89, b'P', b'N', b'G'],
                },
                ContentBlock::File {
                    name: "a.log".into(),
                    path: ".vibe/attachments/a.log".into(),
                },
            ],
        },
        ChatEvent::AssistantStart {
            id: "msg_1".into(),
            parent_tool_use_id: None,
            model: "claude-opus-5-5".into(),
        },
        ChatEvent::ThinkingDelta {
            id: "msg_1".into(),
            text: String::new(),
        },
        ChatEvent::TextDelta {
            id: "msg_1".into(),
            text: "pine".into(),
        },
        ChatEvent::ToolUse {
            id: "msg_1".into(),
            tool_use_id: "toolu_1".into(),
            name: "Read".into(),
            input_json: r#"{"file_path":"/a"}"#.into(),
            parent_tool_use_id: Some("toolu_0".into()),
        },
        ChatEvent::ToolResult {
            tool_use_id: "toolu_1".into(),
            is_error: false,
            content_text: "ok".into(),
            parent_tool_use_id: None,
            media: vec![vibe_proto::ToolMedia {
                media_type: "image/png".into(),
                name: "a.png".into(),
                data: vec![137, 80, 78, 71, 0, 255],
            }],
        },
        ChatEvent::AssistantEnd { id: "msg_1".into() },
        ChatEvent::TurnResult(TurnResult {
            is_error: false,
            subtype: "success".into(),
            interrupted: false,
            duration_ms: 3343,
            cost_usd_micros: Some(251_392),
            input_tokens: 2,
            output_tokens: 6,
            cache_read_tokens: 100,
            cache_creation_tokens: 3,
            num_turns: 1,
            text: "pineapple".into(),
        }),
        ChatEvent::Error {
            message: "boom".into(),
        },
        ChatEvent::Status {
            text: "retrying".into(),
        },
        ChatEvent::ToolSummary {
            tool_use_id: "toolu_1".into(),
            text: "41 passed, 2 failed in vibe-core".into(),
        },
        ChatEvent::Plan {
            entries: vec![
                PlanEntry {
                    content: "Read the code".into(),
                    status: PlanStatus::Completed,
                },
                PlanEntry {
                    content: "Fix it".into(),
                    status: PlanStatus::InProgress,
                },
                PlanEntry {
                    content: "Test".into(),
                    status: PlanStatus::Pending,
                },
            ],
        },
        ChatEvent::AgentStarted {
            tool_use_id: "toolu_2".into(),
            agent_id: "a43a53c5ffd936172".into(),
            kind: "general-purpose".into(),
            description: "bg-C".into(),
            background: true,
            prompt: "Read f3.txt".into(),
            started_at_ms: 1_798_334_964_000,
        },
        ChatEvent::AgentProgress {
            tool_use_id: "toolu_2".into(),
            activity: "Reading f3.txt".into(),
            usage: AgentUsage {
                tool_uses: 2,
                total_tokens: 33_203,
                duration_ms: 15_216,
            },
        },
        ChatEvent::AgentFinished {
            tool_use_id: "toolu_2".into(),
            status: "completed".into(),
            summary: "C done".into(),
            usage: AgentUsage::default(),
        },
        ChatEvent::Divider {
            text: "Conversation from @alice's session, shared 2026-12-28".into(),
        },
    ];
    for (i, event) in chat.iter().enumerate() {
        v.push(ServerMsg::ChatEvent {
            session_id: sid(),
            seq: i as u64,
            event: event.clone(),
        });
    }
    v.push(ServerMsg::ChatHistory {
        session_id: sid(),
        events: chat
            .into_iter()
            .enumerate()
            .map(|(i, event)| ChatEntry {
                seq: i as u64 + 1,
                event,
            })
            .collect(),
        has_more: true,
    });
    v.push(ServerMsg::Agents {
        agents: vec![
            agent_info("claude", AgentProtocol::Claude, true),
            agent_info("gemini", AgentProtocol::Acp, false),
        ],
        default_agent: "claude".into(),
    });
    v.push(ServerMsg::UpdateInfo(Box::new(UpdateInfo {
        available: true,
        latest: Some(update_meta()),
        notes: vec![
            "Auto-updates (#17)".into(),
            "Voice: live transcription (#16)".into(),
        ],
        error: None,
        checked_at: Some(1_766_354_400),
        progress: UpdateProgress::Idle,
    })));
    v.push(ServerMsg::UpdateInfo(Box::new(UpdateInfo {
        available: false,
        latest: None,
        notes: vec![],
        error: Some("gh is not logged in on the server".into()),
        checked_at: None,
        progress: UpdateProgress::Fetching {
            build: 58,
            done: 1 << 20,
            total: 24_300_756,
        },
    })));
    v.push(ServerMsg::UpdateInfo(Box::new(UpdateInfo {
        available: false,
        latest: Some(update_meta()),
        notes: vec![],
        error: None,
        checked_at: Some(1),
        progress: UpdateProgress::Checking,
    })));
    v.push(ServerMsg::UpdateChunk {
        build: 58,
        offset: 1 << 20,
        bytes: vec![0x4d, 0x5a, 0, 255],
        total: 24_300_756,
    });
    v.push(ServerMsg::UpdateChunk {
        build: 58,
        offset: 4,
        bytes: vec![],
        total: 4,
    });
    v.push(ServerMsg::TidiedDictation {
        text: "Hey Claude, fix the bug in the voice UI.".into(),
    });
    v.push(ServerMsg::Readiness(Box::new(Readiness {
        items: vec![
            ReadinessItem {
                id: "claude".into(),
                title: "Claude Code".into(),
                state: ReadinessState::Missing,
                detail: "not installed".into(),
                actions: vec![SetupAction::InstallClaude],
                group: None,
                link: None,
                action_label: None,
            },
            ReadinessItem {
                id: "git".into(),
                title: "git".into(),
                state: ReadinessState::Ok,
                detail: "2.25.1".into(),
                actions: vec![],
                group: None,
                link: None,
                action_label: None,
            },
            ReadinessItem {
                id: "unity/unity-hub".into(),
                title: "Unity Hub".into(),
                state: ReadinessState::Missing,
                detail: "Not found.".into(),
                actions: vec![SetupAction::InstallPluginRequirement],
                group: Some("unity".into()),
                link: Some("https://unity.com".into()),
                action_label: Some("Sign in to Unity".into()),
            },
        ],
        checked_at: 1_766_300_000,
    })));
    let tool = ToolTerminal {
        id: "tool-1a2b".into(),
        title: "Log in to Claude Code".into(),
        command: "claude auth login".into(),
        status: SessionStatus::Working,
        link: None,
    };
    v.push(ServerMsg::ToolStarted(tool.clone()));
    v.push(ServerMsg::ToolUpdated(ToolTerminal {
        status: SessionStatus::Exited { code: Some(0) },
        link: Some("https://claude.com/cai/oauth/authorize?code=true".into()),
        ..tool
    }));
    v.push(ServerMsg::Connectors(vec![
        ConnectorStatus {
            provider: "github".into(),
            provider_name: "GitHub".into(),
            host: "github.com".into(),
            available: true,
            reason: None,
            state: ConnectorState::LoggingIn {
                user_code: "8767-1309".into(),
                verification_uri: "https://github.com/login/device".into(),
            },
            account: None,
            shared_with_git: false,
            error: None,
        },
        ConnectorStatus {
            provider: "github".into(),
            provider_name: "GitHub".into(),
            host: "ghe.example.com".into(),
            available: true,
            reason: None,
            state: ConnectorState::LoggedIn,
            account: Some(ConnectorAccount {
                login: "octo".into(),
                name: Some("Octo Cat".into()),
                scopes: vec!["repo".into(), "workflow".into()],
            }),
            shared_with_git: true,
            error: Some("rate limited".into()),
        },
    ]));
    v.push(ServerMsg::Connectors(vec![]));
    v.push(ServerMsg::UsageLimits(UsageLimits {
        accounts: vec![AccountLimits {
            agent: "claude".into(),
            windows: vec![LimitWindow {
                kind: "seven_day".into(),
                used_bp: 1900,
                resets_at: Some(1_798_203_600),
                samples: vec![(1_798_000_000, 1800), (1_798_000_600, 1900)],
            }],
            status: "allowed".into(),
            overage_status: Some("rejected".into()),
            overage_disabled_reason: Some("out_of_credits".into()),
            using_overage: false,
            overage_since: None,
            seen_at: 1_798_000_600,
        }],
    }));
    v.push(ServerMsg::UsageHistory(Box::new(UsageHistory {
        rows: vec![UsageRow {
            hour: 1_798_000_000 / 3600,
            agent: "claude".into(),
            model: "claude-opus-5-5".into(),
            project: "vibe-ide".into(),
            overage: false,
            messages: 3,
            tokens: TokenCounts {
                input: 10,
                output: 1725,
                cache_read: 213_443,
                cache_write_5m: 0,
                cache_write_1h: 51_170,
            },
            cost_usd_micros: Some(486_589),
        }],
        skipped_lines: 2,
        unpriced_models: vec!["mystery-1".into()],
        scanned_at: 1_798_000_700,
    })));
    v.push(ServerMsg::RunProfile(Box::new(RunProfileInfo {
        scope: RunScope::project("p1"),
        branch: Some("master".into()),
        targets: vec![RunTargetInfo {
            name: "gui".into(),
            module: "cargo".into(),
            run_on: RunPlace::Client,
            summary: "cargo · rust:bookworm".into(),
            error: Some("needs `package`".into()),
        }],
        detected: true,
        error: None,
        disabled: Some("docker not found".into()),
        plugins_from_main: vec!["unity".into()],
        modules: vec![
            RunModuleInfo {
                name: "cargo".into(),
                describe: "Build a Rust package with cargo".into(),
                run_on: RunPlace::Server,
                plugin: None,
                params: vec![],
            },
            RunModuleInfo {
                name: "unity-play".into(),
                describe: "Enter Play mode".into(),
                run_on: RunPlace::Host,
                plugin: Some("unity".into()),
                params: vec![
                    ("scene".into(), Some(String::new())),
                    ("speed".into(), None),
                ],
            },
        ],
    })));
    let run = RunInfo {
        id: "run-abc".into(),
        scope: RunScope::session("s1"),
        target: "web".into(),
        run_on: RunPlace::Server,
        phase: RunPhase::Failed { code: Some(2) },
        ports: vec![RunPort {
            container: 3000,
            host: 41_234,
            path: "/".into(),
            label: Some("App".into()),
            ready: true,
        }],
        artifacts: vec![RunArtifact {
            name: "app.exe".into(),
            size: 9,
            sha256: "ab".into(),
        }],
        args: vec!["--x".into()],
        started_at: 1_798_000_000,
        note: Some("artifact missing".into()),
        launcher_exit: Some(LauncherExit { code: Some(0) }),
        ended: Some(RunEnd::Died { code: Some(0) }),
    };
    v.push(ServerMsg::RunUpdated(run.clone()));
    v.push(ServerMsg::Runs(vec![run]));
    v.push(ServerMsg::ArtifactChunk {
        run_id: "run-abc".into(),
        index: 0,
        offset: 0,
        bytes: vec![0, 1, 2],
        total: 3,
    });
    let sync = BaseSync {
        project_id: "p".into(),
        branch: Some("master".into()),
        remote_url: Some("https://github.com/o/r.git".into()),
        ahead: Some(3),
        behind: None,
        dirty: true,
        fetch_error: Some("offline".into()),
    };
    v.push(ServerMsg::BaseSync(sync.clone()));
    v.push(ServerMsg::BaseSynced {
        ok: false,
        message: "rejected".into(),
        sync,
    });
    let plan = SessionPlan {
        session_id: "s".into(),
        items: vec![PlanIssue {
            number: 12,
            title: "Dark mode".into(),
            url: "https://github.com/o/r/issues/12".into(),
            open: true,
            parent: Some(10),
            tasks: vec![PlanTask {
                text: "Add `dark`".into(),
                done: true,
                depth: 1,
                synced: false,
            }],
            found: Vec::new(),
            sync_error: Some("offline".into()),
            stage: IssueStage::Merged,
            stage_note: Some("merged".into()),
        }],
        updated_at: 1_700_000_000,
        error: None,
        epic: true,
        reading: true,
        proposals: vec![
            PlanProposal {
                id: "p1".into(),
                kind: PlanProposalKind::New {
                    title: "Split".into(),
                    body: "## Tasks\n- [ ] a\n".into(),
                    labels: vec!["enhancement".into()],
                },
                reason: Some("big".into()),
                error: Some("HTTP 503".into()),
            },
            PlanProposal {
                id: "p2".into(),
                kind: PlanProposalKind::Existing {
                    number: 45,
                    title: "Old one".into(),
                },
                reason: None,
                error: None,
            },
        ],
    };
    v.push(ServerMsg::SessionPlan(Box::new(plan.clone())));
    v.push(ServerMsg::SessionPlanChanged(Box::new(plan)));
    v.push(ServerMsg::ClaudeSettings {
        skip_permissions: true,
        model: None,
        models: vec!["opus".into()],
    });
    v.push(ServerMsg::Memory(Box::new(MemoryList {
        groups: vec![MemoryGroup {
            label: "vibe-ide".into(),
            project_id: Some("p".into()),
            memory_dir: Some("/h/.claude/projects/-p/memory".into()),
            files: vec![MemoryFileInfo {
                path: "/h/.claude/projects/-p/memory/x.md".into(),
                kind: MemoryKind::Memory,
                name: "x".into(),
                description: "a fact".into(),
                exists: true,
            }],
        }],
    })));
    v.push(ServerMsg::MemoryFile {
        path: "/h/.claude/CLAUDE.md".into(),
        text: "hi".into(),
        sha: "ab".into(),
    });
    v.push(ServerMsg::McpServers(Box::new(McpList {
        servers: vec![McpServerInfo {
            name: "fs".into(),
            transport: "stdio".into(),
            command: "npx".into(),
            args: vec!["-y".into(), "fs".into()],
            url: String::new(),
            env: vec!["TOKEN".into()],
            headers: vec![],
            health: Some("✓ Connected".into()),
            healthy: Some(true),
        }],
        health_checked: true,
        error: None,
    })));
    v.push(ServerMsg::ClaudePlugins(Box::new(ClaudePluginList {
        plugins: vec![ClaudePluginInfo {
            id: "fmt@market".into(),
            name: "fmt".into(),
            display_name: "Formatter".into(),
            description: "Formats code".into(),
            version: "1.2.0".into(),
            scope: "user".into(),
            enabled: true,
            install_path: "/h/.claude/plugins/cache/market/fmt/1.2.0".into(),
            errors: vec!["bad hook".into()],
            notes: vec![],
            has_user_config: true,
            mcp_servers: vec!["fmt-server".into()],
        }],
        error: None,
    })));
    v.push(ServerMsg::ClaudePluginConfig(Box::new(
        ClaudePluginConfig {
            id: "fmt@market".into(),
            options: vec![ClaudePluginOption {
                key: "retries".into(),
                kind: "number".into(),
                title: "Retries".into(),
                required: true,
                default: "2".into(),
                min: Some("0".into()),
                max: Some("5".into()),
                value: "3".into(),
                configured: true,
                ..Default::default()
            }],
            refused: Some("Retries: It takes a number between 0 and 5.".into()),
            refused_option: Some("retries".into()),
        },
    )));
    v.push(ServerMsg::ClaudeMarketplaces(Box::new(
        ClaudeMarketplaceList {
            marketplaces: vec![ClaudeMarketplace {
                name: "claude-plugins-official".into(),
                source: "github".into(),
                location: "anthropics/claude-plugins-official".into(),
                install_location: "/h/.claude/plugins/marketplaces/claude-plugins-official".into(),
            }],
            error: None,
        },
    )));
    v.push(ServerMsg::ClaudeAvailablePlugins(Box::new(
        ClaudeAvailableList {
            plugins: vec![ClaudeAvailablePlugin {
                id: "fmt@market".into(),
                name: "fmt".into(),
                marketplace: "market".into(),
                description: "Formats code".into(),
                version: String::new(),
                install_count: Some(42),
            }],
            error: Some("partial".into()),
        },
    )));
    v.push(ServerMsg::ClaudePluginNeedsConsent {
        id: "fmt@market".into(),
        command: "npm install -g fmt".into(),
        sha256: "ab".repeat(32),
    });
    v.push(ServerMsg::ClaudeProfileExported(Box::new(
        ClaudeProfileExport {
            profile: claude_profile(),
            warnings: vec!["fmt@market: options not read".into()],
        },
    )));
    v.push(ServerMsg::ClaudeProfilePreview(Box::new(
        ClaudeProfilePreview {
            items: vec![ClaudeProfileItem {
                item: ClaudeProfileItemRef {
                    kind: ClaudeProfileKind::McpServer,
                    name: "ctx".into(),
                },
                status: ClaudeProfileStatus::WontWork,
                detail: "/opt/ctx does not exist here".into(),
            }],
            warnings: vec![],
        },
    )));
    let environment = FeedbackEnvironment {
        client_version: "0.1.0".into(),
        client_os: "windows x86_64".into(),
        vibed_version: "0.1.0".into(),
        protocol: PROTOCOL_VERSION,
        server_os: "linux".into(),
        server_arch: "x86_64".into(),
    };
    v.push(ServerMsg::Feedback(Box::new(FeedbackReport {
        session_id: sid(),
        environment: environment.clone(),
        proposal: None,
        issue: None,
        sent: None,
        logs: None,
    })));
    v.push(ServerMsg::FeedbackUpdated(Box::new(FeedbackReport {
        session_id: sid(),
        environment,
        proposal: Some(FeedbackProposal {
            kind: FeedbackKind::Bug,
            title: "Diff flickers".into(),
            body: "It flickers.".into(),
        }),
        issue: Some(FeedbackIssue {
            title: "[Bug] Diff flickers".into(),
            body: "It flickers.\n\n## Environment\n".into(),
            labels: vec!["bug".into()],
        }),
        sent: Some(FeedbackSent {
            number: 7,
            url: "https://github.com/John-Willikers/vibe-ide/issues/7".into(),
        }),
        logs: Some(FeedbackLogs {
            gui_lines: 0,
            vibed_lines: 300,
        }),
    })));
    v.push(ServerMsg::ClaudeProfileApplied(Box::new(
        ClaudeProfileApplied {
            results: vec![ClaudeProfileResult {
                item: ClaudeProfileItemRef {
                    kind: ClaudeProfileKind::Marketplace,
                    name: "market".into(),
                },
                outcome: ClaudeProfileOutcome::Failed,
                message: "unreachable".into(),
            }],
            needs_consent: vec![ClaudeProfileConsent {
                id: "fmt@market".into(),
                command: "npm i -g fmt".into(),
                sha256: "ab".repeat(32),
            }],
        },
    )));
    v.push(ServerMsg::Inbox {
        project_id: "p".into(),
        ideas: vec![
            InboxIdea {
                id: "ab12cd34".into(),
                text: "dark mode".into(),
                created_at: 1_766_400_000,
                thread_id: None,
                attachments: vec![
                    IdeaAttachment {
                        name: "shot.png".into(),
                        size: 10,
                        media_type: Some("image/png".into()),
                    },
                    IdeaAttachment {
                        name: "notes.txt".into(),
                        size: 2,
                        media_type: None,
                    },
                ],
            },
            InboxIdea {
                id: "ef56".into(),
                text: "plain".into(),
                created_at: 1,
                thread_id: Some("t".into()),
                attachments: vec![],
            },
        ],
    });
    v.push(ServerMsg::SystemStats(Box::default()));
    v.push(ServerMsg::SystemStats(Box::new(SystemStats {
        sampled_at: 1_766_400_000_000,
        host: HostStats {
            cpu_bp: 2300,
            cores: 8,
            load_avg: Some([152, 98, 40]),
            mem_total: 16 << 30,
            mem_used: 9 << 30,
            swap_total: 2 << 30,
            swap_used: 0,
            disk: Some(DiskStats {
                mount: "/".into(),
                total: 500 << 30,
                used: 200 << 30,
            }),
        },
        groups: vec![
            ProcGroup {
                kind: ProcGroupKind::Daemon,
                label: "vibed".into(),
                cpu_bp: 12,
                rss: 40 << 20,
                procs: 1,
            },
            ProcGroup {
                kind: ProcGroupKind::Session {
                    session_id: "s1".into(),
                },
                label: "fix-login".into(),
                cpu_bp: 800,
                rss: 300 << 20,
                procs: 4,
            },
            ProcGroup {
                kind: ProcGroupKind::Other,
                label: "Other".into(),
                cpu_bp: 0,
                rss: 5 << 20,
                procs: 1,
            },
        ],
        top: vec![ProcStat {
            pid: 4242,
            name: "claude".into(),
            cpu_bp: 700,
            rss: 250 << 20,
        }],
        containers: vec![ContainerStat {
            name: "vibe-run-s1".into(),
            session_id: Some("s1".into()),
            label: "fix-login".into(),
            cpu_bp: 150,
            mem: 120 << 20,
            mem_limit: 16 << 30,
        }],
    })));
    v.push(ServerMsg::RunProcesses(Box::default()));
    v.push(ServerMsg::DevDrivePreflight(Box::default()));
    v.push(ServerMsg::DevDrivePreflight(Box::new(DevDrivePreflight {
        windows: true,
        ready: false,
        checks: vec![DevDriveCheck {
            id: "letter".into(),
            title: "Drive letter".into(),
            ok: false,
            detail: "X: is taken".into(),
        }],
        volumes: vec![DevDriveVolume {
            root: "E:\\".into(),
            label: "Data".into(),
            filesystem: "NTFS".into(),
            free_bytes: 400 << 30,
            size_bytes: 1 << 40,
        }],
        free_letters: vec!['D', 'X', 'Z'],
        spec: Some(dev_drive_spec()),
        largest_project_bytes: 12 << 30,
    })));
    v.push(ServerMsg::DevDriveProgress {
        line: "Formatting it as a Dev Drive (ReFS)...".into(),
    });
    v.push(ServerMsg::DevDriveCreated(Box::new(DevDriveCreated {
        spec: dev_drive_spec(),
        root: "X:\\".into(),
        reattach_task: "\\Vibe\\Attach Dev Drive X".into(),
        log: vec!["Creating...".into(), "Done".into()],
    })));
    v.push(ServerMsg::DevDriveStatus(Box::default()));
    let health = DevDriveHealth {
        spec: dev_drive_spec(),
        root: "X:\\".into(),
        discovered: true,
        vhdx_found: true,
        attached: false,
        mounted: false,
        filesystem: String::new(),
        health: String::new(),
        operational: String::new(),
        task: Some(DevDriveTask {
            path: "\\Vibe\\Attach Dev Drive X".into(),
            version: 1,
            state: "Ready".into(),
            last_run: Some("2026-12-31T08:00:05Z".into()),
            last_result: Some(0x8007_0005),
        }),
        log: vec![DevDriveLogLine {
            at: "2026-12-31T08:00:05Z".into(),
            kind: "retry".into(),
            text: "Try 1 failed".into(),
        }],
        problems: vec![
            DevDriveProblem {
                text: "X: is not attached.".into(),
                fix: Some(DevDriveAction::Reattach),
            },
            DevDriveProblem {
                text: "Not fixable here.".into(),
                fix: None,
            },
        ],
    };
    v.push(ServerMsg::DevDriveStatus(Box::new(DevDriveReport {
        windows: true,
        drives: vec![health.clone()],
    })));
    v.push(ServerMsg::DevDriveActionDone(Box::new(
        DevDriveActionDone {
            log: vec!["Attaching...".into()],
            report: DevDriveReport {
                windows: true,
                drives: vec![health],
            },
        },
    )));
    v.push(ServerMsg::ProjectsRootSet {
        path: "X:\\vibed".into(),
        kept: vec!["my-app".into()],
    });
    v.push(ServerMsg::RunProcesses(Box::new(RunProcesses {
        run_id: "t-1".into(),
        sampled_at: 1_766_400_000_000,
        cpu_bp: 1250,
        rss: 300 << 20,
        count: 4,
        procs: vec![
            RunProc {
                pid: 100,
                parent: Some(1),
                name: "vibed".into(),
                command: "vibed run-launch --host /tmp/x.json".into(),
                cpu_bp: 0,
                rss: 10 << 20,
                started_at: 1_766_400_000,
            },
            RunProc {
                pid: 120,
                parent: None,
                name: "dx".into(),
                command: "dx serve --hot-patch".into(),
                cpu_bp: 1000,
                rss: 170 << 20,
                started_at: 0,
            },
        ],
        container: Some(RunContainer {
            name: "vibe-run-s1".into(),
            cpu_bp: 250,
            mem: 120 << 20,
            mem_limit: 16 << 30,
            procs: vec![RunProc {
                pid: 5000,
                parent: Some(4990),
                name: "node".into(),
                command: "node server.js".into(),
                cpu_bp: 250,
                rss: 0,
                started_at: 0,
            }],
        }),
    })));
    let plugins = PluginList {
        plugins: vec![
            PluginInfo {
                name: "hello".into(),
                version: "0.1.0".into(),
                description: "says hello".into(),
                homepage: Some("https://example.com".into()),
                source: Some("file:///r#main".into()),
                commit: Some("abc123".into()),
                error: None,
                has_claude_plugin: true,
                requires: 1,
                run_modules: 1,
                agents: 0,
            },
            PluginInfo {
                name: "broken".into(),
                error: Some("plugin.toml: missing".into()),
                ..PluginInfo::default()
            },
        ],
        projects: vec![ProjectPlugins {
            project_id: "p".into(),
            name: "game".into(),
            enabled: vec!["gone".into()],
            suggested: vec!["hello".into()],
            error: None,
            drift: vec!["godot: project pins 0.1.0, installed 0.2.0".into()],
        }],
        plugins_dir: "/s/plugins".into(),
        wrote_run_profile: None,
        committed: None,
        not_committed: None,
    };
    v.push(ServerMsg::Plugins(Box::new(PluginList {
        wrote_run_profile: Some(WroteRunProfile {
            project_id: "p".into(),
            plugins: vec!["unity".into()],
            targets: vec!["editor".into(), "play".into()],
        }),
        committed: Some(PluginsCommit {
            project_id: "p".into(),
            branch: "master".into(),
            sha: "3f2a9c1".into(),
        }),
        ..plugins.clone()
    })));
    v.push(ServerMsg::Plugins(Box::new(PluginList {
        not_committed: Some("the main checkout is on feature, not master".into()),
        ..plugins.clone()
    })));
    v.push(ServerMsg::Plugins(Box::new(plugins.clone())));
    v.push(ServerMsg::PluginsChanged(Box::new(plugins)));
    v.push(ServerMsg::UnmergedCommits {
        session_id: sid(),
        base: "master".into(),
        count: 4,
        ticks: 12,
    });
    v.push(ServerMsg::Schedules(vec![
        ScheduleInfo {
            schedule: schedule(),
            describe: "Every Mon and Fri at 7:05".into(),
            last_run: Some(schedule_run(ScheduleRunStatus::Succeeded)),
            running: false,
        },
        ScheduleInfo {
            schedule: Schedule {
                cadence: Cadence::EveryMinutes(15),
                ..schedule()
            },
            describe: "Every 15 minutes".into(),
            last_run: None,
            running: true,
        },
    ]));
    v.push(ServerMsg::ScheduleFired(Box::new(schedule_run(
        ScheduleRunStatus::Running,
    ))));
    v.push(ServerMsg::ScheduleRuns {
        id: "a1b2".into(),
        runs: vec![
            schedule_run(ScheduleRunStatus::TimedOut),
            schedule_run(ScheduleRunStatus::Skipped),
            ScheduleRun {
                session_id: Some("s-42".into()),
                ..schedule_run(ScheduleRunStatus::Succeeded)
            },
            ScheduleRun {
                output: "<h2>News</h2><p>Quiet day.</p>".into(),
                format: OutputFormat::Html,
                ..schedule_run(ScheduleRunStatus::Succeeded)
            },
            ScheduleRun {
                issues: vec![
                    FiledIssue {
                        number: 12,
                        title: "Fix the flaky test".into(),
                        url: "https://github.com/o/r/issues/12".into(),
                    },
                    FiledIssue {
                        number: 13,
                        title: "Ünïcode title".into(),
                        url: "https://github.com/o/r/issues/13".into(),
                    },
                ],
                ..schedule_run(ScheduleRunStatus::Succeeded)
            },
        ],
    });
    v.push(ServerMsg::ScheduleRunStarted(Box::new(schedule_run(
        ScheduleRunStatus::Running,
    ))));
    v.push(ServerMsg::ScheduleRunFinished(Box::new(schedule_run(
        ScheduleRunStatus::Failed,
    ))));
    v.push(ServerMsg::ForeignSchedules {
        status: SchedulerStatus {
            backend: "cron".into(),
            problem: Some("the cron service isn't running".into()),
        },
        entries: vec![
            ForeignSchedule {
                when: "15 3 * * *".into(),
                command: "/usr/bin/backup --all".into(),
                source: "crontab".into(),
                user: None,
            },
            ForeignSchedule {
                when: "@reboot".into(),
                command: "start".into(),
                source: "/etc/cron.d/x".into(),
                user: Some("root".into()),
            },
        ],
    });
    v.push(ServerMsg::ForeignSchedules {
        status: SchedulerStatus::default(),
        entries: Vec::new(),
    });
    v.push(ServerMsg::ScheduleDraft(Box::new(ScheduleDraft {
        schedule: Schedule {
            id: String::new(),
            created_at: 0,
            ..schedule()
        },
        assumptions: vec!["'In the morning' taken as 7:00.".into()],
    })));
    v.push(ServerMsg::ScheduleDraft(Box::new(ScheduleDraft {
        schedule: schedule(),
        assumptions: Vec::new(),
    })));
    v.push(ServerMsg::Schedules(vec![ScheduleInfo {
        schedule: Schedule {
            cadence: Cadence::EveryHours(2),
            ..schedule()
        },
        describe: String::new(),
        last_run: None,
        running: false,
    }]));
    v.push(ServerMsg::Schedules(vec![ScheduleInfo {
        schedule: Schedule {
            cadence: Cadence::Daily {
                at: TimeOfDay { hour: 0, minute: 0 },
            },
            ..schedule()
        },
        describe: String::new(),
        last_run: None,
        running: false,
    }]));
    let posted = Notification {
        id: "n-1".into(),
        at: 1_766_800_000,
        host: "box".into(),
        project_id: Some("my-app".into()),
        kind: NotifyKind::SessionInput,
        title: "Fix parser".into(),
        body: "Claude needs your permission to use Bash".into(),
        link: Some("vibe://session/sess-1".into()),
        priority: NotifyPriority::High,
        read: false,
    };
    v.push(ServerMsg::NotificationPosted(Box::new(posted.clone())));
    v.push(ServerMsg::HostDirListing {
        path: "/home/me".into(),
        parent: Some("/home".into()),
        roots: vec!["/".into()],
        entries: vec![
            HostDirEntry {
                name: "repo".into(),
                is_dir: true,
                size: 0,
                is_git_repo: true,
            },
            HostDirEntry {
                name: ".bashrc".into(),
                is_dir: false,
                size: 3771,
                is_git_repo: false,
            },
        ],
    });
    v.push(ServerMsg::HostDirListing {
        path: "C:\\".into(),
        parent: None,
        roots: vec!["C:\\".into(), "D:\\".into()],
        entries: Vec::new(),
    });
    v.push(ServerMsg::GithubRepos { repos: Vec::new() });
    v.push(ServerMsg::GithubRepos {
        repos: vec![
            GithubRepoInfo {
                full_name: "octo/hello".into(),
                description: "Says hi".into(),
                private: false,
                updated_at: "2026-12-28T15:04:05Z".into(),
                default_branch: Some("main".into()),
            },
            GithubRepoInfo {
                full_name: "acme/empty".into(),
                description: String::new(),
                private: true,
                updated_at: "2026-01-01T00:00:00Z".into(),
                default_branch: None,
            },
        ],
    });
    v.push(ServerMsg::ImportProgress {
        repo: "octo/hello".into(),
        line: "Receiving objects:  42% (420/1000)".into(),
    });
    v.push(ServerMsg::ProjectStorage {
        project_id: "my-app".into(),
        storage: ProjectStorage {
            filesystem: "ReFS".into(),
            volume: "D:\\".into(),
            can_clone: true,
            checkout_bytes: 5,
            free_bytes: None,
        },
    });
    v.push(ServerMsg::MoveProgress {
        project_id: "my-game".into(),
        copied: 12 << 30,
        total: 30 << 30,
    });
    v.push(ServerMsg::ProjectMoved(Box::new(ProjectMove {
        project: project(),
        old_path: "E:\\Games\\MyGame".into(),
        old_bytes: 30 << 30,
    })));
    let problem = |kind, path: &str, fixable| RepoProblem {
        kind,
        path: path.into(),
        reason: "is filled with zero bytes".into(),
        fixable,
    };
    v.push(ServerMsg::RepoHealth(Box::new(RepoHealth {
        project_id: "my-app".into(),
        problems: vec![
            problem(RepoProblemKind::Config, ".git/config", true),
            problem(RepoProblemKind::Head, ".git/HEAD", true),
            problem(RepoProblemKind::Index, ".git/index", true),
            problem(RepoProblemKind::Ref, ".git/refs/heads/x", true),
            problem(RepoProblemKind::PackedRefs, ".git/packed-refs", true),
            problem(RepoProblemKind::Worktree, "/w/s1/.git", true),
            problem(RepoProblemKind::Lock, ".git/index.lock", true),
            problem(RepoProblemKind::Objects, ".git/objects", false),
        ],
    })));
    v.push(ServerMsg::RepoHealth(Box::new(RepoHealth {
        project_id: "my-app".into(),
        problems: vec![],
    })));
    v.push(ServerMsg::RepoRepaired(Box::new(RepoRepair {
        project_id: "my-app".into(),
        log: vec!["Restored .git/config.".into()],
        backup_dir: Some(".git/vibe-repair-20261231-120000".into()),
        remaining: vec![problem(RepoProblemKind::Objects, ".git/objects", false)],
    })));
    v.push(ServerMsg::Notifications(Box::default()));
    v.push(ServerMsg::Notifications(Box::new(NotificationFeed {
        items: vec![
            posted,
            Notification {
                id: "n-0".into(),
                at: 1,
                host: "box".into(),
                project_id: None,
                kind: NotifyKind::ActionsRunFinished,
                title: "CI #7 on master".into(),
                body: "success".into(),
                link: None,
                priority: NotifyPriority::Low,
                read: true,
            },
        ],
        unread: 1,
    })));
    v.push(ServerMsg::NotifySettings(Box::default()));
    v.push(ServerMsg::NotifySettings(Box::new(NotifySettings {
        enabled: false,
        muted_projects: vec!["noisy".into()],
        routes: vec![NotifyRoute {
            kind: NotifyKind::ScheduleRun,
            gui: false,
            phone: true,
        }],
        quiet: Some("22:00-07:00".into()),
        phone: PhoneSettings {
            enabled: true,
            server: "https://ntfy.sh".into(),
            topic: Some("vibe-abcdefghijklmnopqrstuvwx".into()),
            token: Some("tk_1".into()),
            away_only: false,
            idle_secs: 300,
            unanswered_secs: 90,
        },
        phone_status: PhoneStatus {
            last_sent_at: Some(1_766_000_000),
            last_error: Some("ntfy.sh answered 429".into()),
            last_error_at: Some(1_766_000_100),
            presence: PresenceState {
                away: true,
                manual_away: true,
                held: 2,
            },
        },
    })));
    v.push(ServerMsg::Presence(PresenceState::default()));
    v.push(ServerMsg::PullRequests {
        project_id: "p".into(),
        prs: vec![],
    });
    v.push(ServerMsg::PullRequests {
        project_id: "p".into(),
        prs: vec![PullRequestInfo {
            number: 42,
            title: "Add the thing".into(),
            url: "https://github.com/o/r/pull/42".into(),
            author: "teammate".into(),
            head: "feature/thing".into(),
            base: "master".into(),
            cross_repo: false,
            draft: true,
            updated_at: "2026-12-28T10:00:00Z".into(),
            closing_issues: vec![7, 9],
            session_id: Some("s-1".into()),
            has_transcript: true,
        }],
    });
    v
}

#[test]
fn notify_kind_and_channel_names_round_trip() {
    for k in NotifyKind::ALL {
        assert_eq!(NotifyKind::parse(k.as_str()), Some(k));
    }
    for c in NotifyChannel::ALL {
        assert_eq!(NotifyChannel::parse(c.as_str()), Some(c));
    }
    assert_eq!(NotifyKind::parse("nope"), None);
    assert_eq!(
        NotifyKind::SessionInput.default_priority(),
        NotifyPriority::High
    );
    let s = NotifySettings::default();
    assert!(s.enabled && s.routes.len() == NotifyKind::ALL.len());
    let none = NotifySettings {
        routes: vec![],
        ..s
    };
    assert!(none.route(NotifyKind::SessionDone).gui);
}

/// A full 1 MiB chunk fits a frame with room to spare.
#[test]
fn a_full_update_chunk_fits_in_a_frame() {
    let frame = Frame::Control(Envelope {
        channel: 0,
        req_id: Some(u64::MAX),
        msg: Message::Server(ServerMsg::UpdateChunk {
            build: u64::MAX,
            offset: u64::MAX,
            bytes: vec![0xab; UPDATE_CHUNK],
            total: u64::MAX,
        }),
    });
    let mut buf = encode(frame.clone());
    assert!(buf.len() < MAX_FRAME_LEN / 8);
    assert_eq!(decode_one(&mut buf), frame);
}

#[test]
fn every_control_message_round_trips() {
    let msgs: Vec<Message> = client_samples()
        .into_iter()
        .map(Message::from)
        .chain(server_samples().into_iter().map(Message::from))
        .collect();
    assert!(msgs.len() > 40);

    for (i, msg) in msgs.into_iter().enumerate() {
        let frame = Frame::Control(Envelope {
            channel: i as u32 * 7,
            req_id: if i % 2 == 0 { Some(i as u64) } else { None },
            msg,
        });
        let mut buf = encode(frame.clone());
        assert_eq!(decode_one(&mut buf), frame, "sample #{i}");
    }
}

#[test]
fn control_frame_header_layout() {
    let mut buf = encode(Frame::Control(Envelope {
        channel: 0x0102_0304,
        req_id: None,
        msg: ClientMsg::Ping.into(),
    }));
    let len = u32::from_be_bytes(buf[0..4].try_into().unwrap()) as usize;
    assert_eq!(len, buf.len() - 4);
    assert_eq!(buf[4], 0, "control kind");
    assert_eq!(&buf[5..9], &[1, 2, 3, 4]);
    decode_one(&mut buf);
}

#[test]
fn pty_data_round_trips_raw_bytes() {
    let raw: Vec<u8> = vec![
        0xff, 0xfe, 0x00, 0x1b, b'[', b'3', b'1', b'm', 0xc3, 0x28, 0x80,
    ];
    let frame = Frame::PtyData {
        channel: 9,
        offset: 0xdead_beef_1234,
        bytes: Bytes::from(raw.clone()),
    };
    let mut buf = encode(frame.clone());

    // Wire layout: header, then u64 BE offset, then the bytes verbatim.
    assert_eq!(buf[4], 1, "pty kind");
    assert_eq!(&buf[5..9], &9u32.to_be_bytes());
    assert_eq!(&buf[9..17], &0xdead_beef_1234u64.to_be_bytes());
    assert_eq!(&buf[17..], &raw[..]);

    match decode_one(&mut buf) {
        Frame::PtyData {
            channel,
            offset,
            bytes,
        } => {
            assert_eq!(channel, 9);
            assert_eq!(offset, 0xdead_beef_1234);
            assert_eq!(&bytes[..], &raw[..]);
        }
        other => panic!("expected PtyData, got {other:?}"),
    }
}

#[test]
fn empty_pty_data_round_trips() {
    let frame = Frame::PtyData {
        channel: 3,
        offset: 5,
        bytes: Bytes::new(),
    };
    let mut buf = encode(frame.clone());
    assert_eq!(decode_one(&mut buf), frame);
}

#[test]
fn partial_reads_yield_frame_only_when_complete() {
    let frame = Frame::Control(Envelope {
        channel: 1,
        req_id: Some(99),
        // DiffResult: a meaty, nested payload.
        msg: server_samples()
            .into_iter()
            .find(|m| matches!(m, ServerMsg::DiffResult(_)))
            .unwrap()
            .into(),
    });
    let encoded = encode(frame.clone());

    let mut codec = FrameCodec::default();
    let mut buf = BytesMut::new();
    for (i, b) in encoded.iter().enumerate() {
        buf.put_u8(*b);
        let out = codec.decode(&mut buf).expect("decode");
        if i + 1 < encoded.len() {
            assert!(out.is_none(), "frame yielded early at byte {i}");
        } else {
            assert_eq!(out, Some(frame.clone()));
        }
    }
    assert!(buf.is_empty());
}

#[test]
fn concatenated_frames_decode_separately() {
    let a = Frame::Control(Envelope {
        channel: 0,
        req_id: Some(1),
        msg: ClientMsg::ListProjects.into(),
    });
    let b = Frame::PtyData {
        channel: 5,
        offset: 100,
        bytes: Bytes::from_static(b"\xffhello"),
    };
    let mut buf = encode(a.clone());
    buf.extend_from_slice(&encode(b.clone()));

    let mut codec = FrameCodec::default();
    assert_eq!(codec.decode(&mut buf).unwrap(), Some(a));
    assert_eq!(codec.decode(&mut buf).unwrap(), Some(b));
    assert_eq!(codec.decode(&mut buf).unwrap(), None);
    assert!(buf.is_empty());
}

#[test]
fn oversize_frame_header_is_rejected() {
    let mut buf = BytesMut::new();
    buf.put_u32(MAX_FRAME_LEN as u32 + 1);
    buf.put_u8(1);
    let err = FrameCodec::default().decode(&mut buf).unwrap_err();
    assert!(
        matches!(err, ProtoError::FrameTooLarge { len } if len == MAX_FRAME_LEN + 1),
        "{err:?}"
    );
}

#[test]
fn oversize_frame_is_rejected_on_encode() {
    let frame = Frame::PtyData {
        channel: 1,
        offset: 0,
        bytes: Bytes::from(vec![0u8; MAX_FRAME_LEN]),
    };
    let mut buf = BytesMut::new();
    let err = FrameCodec::default().encode(frame, &mut buf).unwrap_err();
    assert!(matches!(err, ProtoError::FrameTooLarge { .. }), "{err:?}");
    assert!(buf.is_empty(), "nothing written on error");
}

#[test]
fn unknown_kind_is_rejected() {
    let mut buf = BytesMut::new();
    buf.put_u32(5);
    buf.put_u8(0x7f);
    buf.put_u32(0);
    let err = FrameCodec::default().decode(&mut buf).unwrap_err();
    assert!(matches!(err, ProtoError::UnknownKind(0x7f)), "{err:?}");
}

#[test]
fn truncated_frames_are_malformed() {
    // len too small to hold kind + channel.
    let mut buf = BytesMut::new();
    buf.put_u32(2);
    buf.put_u8(0);
    buf.put_u8(0);
    assert!(matches!(
        FrameCodec::default().decode(&mut buf).unwrap_err(),
        ProtoError::Malformed(_)
    ));

    // PtyData too short to hold its offset.
    let mut buf = BytesMut::new();
    buf.put_u32(5 + 3);
    buf.put_u8(1);
    buf.put_u32(1);
    buf.put_slice(&[1, 2, 3]);
    assert!(matches!(
        FrameCodec::default().decode(&mut buf).unwrap_err(),
        ProtoError::Malformed(_)
    ));
}

/// Raw control frame with an arbitrary payload.
fn raw_control(channel: u32, payload: &[u8]) -> BytesMut {
    let mut buf = BytesMut::new();
    buf.put_u32(5 + payload.len() as u32);
    buf.put_u8(0);
    buf.put_u32(channel);
    buf.put_slice(payload);
    buf
}

fn ping_frame() -> Frame {
    Frame::Control(Envelope {
        channel: 0,
        req_id: Some(7),
        msg: ClientMsg::Ping.into(),
    })
}

#[test]
fn undecodable_message_is_recoverable_and_keeps_req_id() {
    // Valid req_id = Some(42) (postcard: tag 1, varint 42), then a bogus
    // message discriminant.
    let mut buf = raw_control(3, &[0x01, 42, 0x7f, 0xff, 0xff]);
    buf.extend_from_slice(&encode(ping_frame()));

    let mut codec = FrameCodec::default();
    assert_eq!(
        codec.decode(&mut buf).unwrap(),
        Some(Frame::Undecodable {
            channel: 3,
            req_id: Some(42)
        })
    );
    // Stream stays in sync: the next frame decodes normally.
    assert_eq!(codec.decode(&mut buf).unwrap(), Some(ping_frame()));
    assert!(buf.is_empty());
}

#[test]
fn undecodable_req_id_is_recoverable() {
    let mut buf = raw_control(0, &[0xff, 0xff]);
    assert_eq!(
        decode_one(&mut buf),
        Frame::Undecodable {
            channel: 0,
            req_id: None
        }
    );
}

#[test]
fn trailing_bytes_after_message_are_undecodable() {
    let mut buf = encode(ping_frame());
    buf.put_u8(0xaa);
    // Patch len to include the extra byte.
    let len = u32::from_be_bytes(buf[0..4].try_into().unwrap()) + 1;
    buf[0..4].copy_from_slice(&len.to_be_bytes());
    assert_eq!(
        decode_one(&mut buf),
        Frame::Undecodable {
            channel: 0,
            req_id: Some(7)
        }
    );
}

#[test]
fn undecodable_cannot_be_encoded() {
    let mut buf = BytesMut::new();
    let frame = Frame::Undecodable {
        channel: 0,
        req_id: None,
    };
    assert!(FrameCodec::default().encode(frame, &mut buf).is_err());
    assert!(buf.is_empty());
}

#[test]
fn configurable_max_frame_len() {
    const SMALL: usize = 64 * 1024;
    let mut codec = FrameCodec::with_max_frame_len(SMALL);
    assert_eq!(codec.max_frame_len(), SMALL);

    let mut buf = BytesMut::new();
    buf.put_u32(SMALL as u32 + 1);
    buf.put_u8(1);
    let err = codec.decode(&mut buf).unwrap_err();
    assert!(
        matches!(err, ProtoError::FrameTooLarge { len } if len == SMALL + 1),
        "{err:?}"
    );

    // Raised after the handshake: the same header is now fine (incomplete).
    codec.set_max_frame_len(MAX_FRAME_LEN);
    assert_eq!(codec.max_frame_len(), MAX_FRAME_LEN);
    assert!(codec.decode(&mut buf).unwrap().is_none());
}

#[test]
fn max_frame_len_is_capped_at_hard_limit() {
    let codec = FrameCodec::with_max_frame_len(usize::MAX);
    assert_eq!(codec.max_frame_len(), MAX_FRAME_LEN);
    assert_eq!(FrameCodec::default().max_frame_len(), MAX_FRAME_LEN);
}

#[test]
fn len_equal_to_max_is_accepted() {
    const MAX: usize = 1024;
    // len = kind(1) + channel(4) + offset(8) + data.
    let exact = Frame::PtyData {
        channel: 1,
        offset: 0,
        bytes: Bytes::from(vec![0xab; MAX - 13]),
    };
    let mut buf = encode(exact.clone());
    assert_eq!(buf.len(), 4 + MAX);
    let mut codec = FrameCodec::with_max_frame_len(MAX);
    assert_eq!(codec.decode(&mut buf).unwrap(), Some(exact));

    let over = Frame::PtyData {
        channel: 1,
        offset: 0,
        bytes: Bytes::from(vec![0xab; MAX - 12]),
    };
    let mut buf = encode(over);
    assert!(matches!(
        codec.decode(&mut buf).unwrap_err(),
        ProtoError::FrameTooLarge { len } if len == MAX + 1
    ));
}

#[test]
fn len_equal_to_hard_max_encodes_and_decodes() {
    let frame = Frame::PtyData {
        channel: 2,
        offset: 1,
        bytes: Bytes::from(vec![7u8; MAX_FRAME_LEN - 13]),
    };
    let mut buf = encode(frame.clone());
    assert_eq!(buf.len(), 4 + MAX_FRAME_LEN);
    assert_eq!(decode_one(&mut buf), frame);
}

#[test]
fn huge_claimed_len_does_not_reserve_whole_frame() {
    let mut buf = BytesMut::new();
    buf.put_u32(MAX_FRAME_LEN as u32);
    buf.put_u8(1);
    buf.put_u32(0);
    assert!(FrameCodec::default().decode(&mut buf).unwrap().is_none());
    assert!(
        buf.capacity() <= 128 * 1024,
        "reserved {} bytes for an unauthenticated header",
        buf.capacity()
    );
}

#[test]
fn unknown_kind_rejected_with_only_prefix_buffered() {
    let mut buf = BytesMut::new();
    buf.put_u32(1000);
    buf.put_u8(0x7f);
    let err = FrameCodec::default().decode(&mut buf).unwrap_err();
    assert!(matches!(err, ProtoError::UnknownKind(0x7f)), "{err:?}");
}

#[test]
fn decode_eof_with_partial_frame_errors() {
    let full = encode(ping_frame());
    let mut buf = BytesMut::from(&full[..full.len() - 1]);
    let mut codec = FrameCodec::default();
    assert!(codec.decode_eof(&mut buf).is_err());

    // A clean EOF (empty buffer) is fine.
    let mut empty = BytesMut::new();
    assert_eq!(codec.decode_eof(&mut empty).unwrap(), None);
}

#[test]
fn error_codes_for_proto_errors() {
    assert_eq!(
        check_version(PROTOCOL_VERSION + 1).unwrap_err().code(),
        ErrorCode::VersionMismatch
    );
    assert_eq!(
        ProtoError::FrameTooLarge { len: 1 }.code(),
        ErrorCode::InvalidRequest
    );
    assert_eq!(ProtoError::UnknownKind(9).code(), ErrorCode::InvalidRequest);
    assert_eq!(ProtoError::Malformed("x").code(), ErrorCode::InvalidRequest);
    assert_eq!(
        ProtoError::Io(std::io::Error::other("boom")).code(),
        ErrorCode::Io
    );
    assert_eq!(
        ErrorCode::from(&ProtoError::UnknownKind(1)),
        ErrorCode::InvalidRequest
    );
}

#[test]
fn version_check() {
    assert!(check_version(PROTOCOL_VERSION).is_ok());
    let err = check_version(PROTOCOL_VERSION + 1).unwrap_err();
    assert!(
        matches!(err, ProtoError::VersionMismatch { client, server } if client == PROTOCOL_VERSION + 1 && server == PROTOCOL_VERSION),
        "{err:?}"
    );
}

#[test]
fn protocol_version_is_67() {
    assert_eq!(PROTOCOL_VERSION, 67);
}

/// A preview of a picked-up PR that's behind origin, and the pull that
/// fixes it, survive the wire (postcard) and JSON; a preview JSON from
/// before these fields reads as the session's own, up-to-date PR.
#[test]
fn adopted_pr_preview_and_pull_session_branch() {
    let sid = || "sess-1".to_string();
    let msg = ClientMsg::PullSessionBranch { session_id: sid() };
    let bytes = postcard::to_stdvec(&msg).unwrap();
    assert_eq!(postcard::from_bytes::<ClientMsg>(&bytes).unwrap(), msg);
    let text = serde_json::to_string(&msg).unwrap();
    assert_eq!(serde_json::from_str::<ClientMsg>(&text).unwrap(), msg);

    let preview = MergePreview {
        session_id: sid(),
        base: "master".into(),
        branch: "feature/thing".into(),
        ahead_commits: 1,
        unpushed_commits: 0,
        uncommitted_files: 0,
        files: Vec::new(),
        clean: true,
        conflicts: Vec::new(),
        has_remote: true,
        remote_url: None,
        gh_available: true,
        suggested_title: String::new(),
        suggested_body: String::new(),
        pr_url: Some("https://github.com/u/r/pull/42".into()),
        merged: false,
        large_files: Vec::new(),
        uncommitted_dirs: Vec::new(),
        head_branch: Some("feature/thing".into()),
        branch_mismatch: false,
        nothing_to_merge: false,
        merged_before: false,
        pr_author: Some("mate".into()),
        pr_adopted: true,
        behind_remote: 2,
    };
    let reply = ServerMsg::MergePreview(Box::new(preview.clone()));
    let bytes = postcard::to_stdvec(&reply).unwrap();
    assert_eq!(postcard::from_bytes::<ServerMsg>(&bytes).unwrap(), reply);
    let mut json: serde_json::Value = serde_json::to_value(&preview).unwrap();
    assert_eq!(json["behind_remote"], 2);
    assert_eq!(json["pr_author"], "mate");
    let obj = json.as_object_mut().unwrap();
    for key in ["pr_author", "pr_adopted", "behind_remote"] {
        obj.remove(key);
    }
    let old: MergePreview = serde_json::from_value(json).unwrap();
    assert_eq!(
        (old.pr_author, old.pr_adopted, old.behind_remote),
        (None, false, 0)
    );

    let result = ServerMsg::MergeResult(MergeResult {
        session_id: sid(),
        ok: false,
        pr_url: None,
        conflicts: vec!["theirs.txt".into()],
        message: "Rebasing onto origin/feature/thing stopped on conflicts".into(),
    });
    let bytes = postcard::to_stdvec(&result).unwrap();
    assert_eq!(postcard::from_bytes::<ServerMsg>(&bytes).unwrap(), result);
}

/// `Hello` and `Error` must keep their wire positions across protocol
/// versions so a mismatched client still gets a readable `VersionMismatch`.
#[test]
fn handshake_variants_keep_their_wire_indices() {
    let hello = postcard::to_stdvec(&Message::Client(ClientMsg::Hello {
        version: 1,
        token: None,
    }))
    .unwrap();
    assert_eq!(&hello[..2], [0, 0], "Message::Client, ClientMsg::Hello");
    let err = postcard::to_stdvec(&Message::Server(ServerMsg::Error {
        code: ErrorCode::VersionMismatch,
        message: String::new(),
    }))
    .unwrap();
    assert_eq!(
        &err[..3],
        [1, 14, 0],
        "Message::Server, ServerMsg::Error, VersionMismatch"
    );
}

/// A Claude profile is also a JSON file: it round-trips through
/// serde_json with its documented field names, and a hand-written file
/// with fields left out still reads.
#[test]
fn claude_profile_file_round_trips() {
    let p = claude_profile();
    let text = serde_json::to_string_pretty(&p).unwrap();
    for field in [
        "\"version\": 1",
        "\"includes_secrets\": true",
        "\"instructions\": \"- Be brief.\\n\"",
        "\"missing_secrets\"",
        "\"mcp_servers\"",
        "\"kind\": \"plugin_option\"",
    ] {
        assert!(text.contains(field), "{field} in {text}");
    }
    assert_eq!(serde_json::from_str::<ClaudeProfile>(&text).unwrap(), p);
    let without = ClaudeProfile {
        instructions: None,
        includes_secrets: false,
        ..p
    };
    let text = serde_json::to_string(&without).unwrap();
    assert!(text.contains("\"instructions\":null"), "{text}");
    assert_eq!(
        serde_json::from_str::<ClaudeProfile>(&text).unwrap(),
        without
    );
    let sparse: ClaudeProfile = serde_json::from_str(
        r#"{"version": 1, "plugins": [{"id": "x@y", "enabled": true}],
            "mcp_servers": [{"name": "web", "transport": "http", "url": "https://x"}]}"#,
    )
    .unwrap();
    assert_eq!(sparse.plugins[0].id, "x@y");
    assert!(sparse.plugins[0].config.is_empty());
    assert_eq!(sparse.mcp_servers[0].url, "https://x");
    assert!(!sparse.includes_secrets && sparse.instructions.is_none());
}

/// A readiness item's `action_label` round-trips, and an item written
/// without one (an older peer's JSON) reads as `None`.
#[test]
fn readiness_item_action_label() {
    let item = ReadinessItem {
        id: "unity/unity-account".into(),
        title: "Unity sign-in".into(),
        state: ReadinessState::NeedsLogin,
        detail: "Not signed in.".into(),
        actions: vec![SetupAction::InstallPluginRequirement],
        group: Some("unity".into()),
        link: None,
        action_label: Some("Sign in to Unity".into()),
    };
    let bytes = postcard::to_stdvec(&item).unwrap();
    assert_eq!(postcard::from_bytes::<ReadinessItem>(&bytes).unwrap(), item);
    let text = serde_json::to_string(&item).unwrap();
    assert!(
        text.contains("\"action_label\":\"Sign in to Unity\""),
        "{text}"
    );
    assert_eq!(serde_json::from_str::<ReadinessItem>(&text).unwrap(), item);
    let old = r#"{"id": "git", "title": "git", "state": "Ok", "detail": "2.25.1",
        "actions": [], "group": null, "link": null}"#;
    assert_eq!(
        serde_json::from_str::<ReadinessItem>(old)
            .unwrap()
            .action_label,
        None
    );
}

/// A Claude prompt schedule saved before `html` existed reads with it off
/// (it keeps its Markdown answers), and a run saved before `format` reads
/// as `Text`; both new fields round-trip.
#[test]
fn claude_prompt_html_and_run_format_defaults() {
    let old = r#"{"ClaudePrompt": {"prompt": "Summarize the news"}}"#;
    assert_eq!(
        serde_json::from_str::<Job>(old).unwrap(),
        Job::ClaudePrompt {
            prompt: "Summarize the news".into(),
            html: false,
        }
    );
    let job = Job::ClaudePrompt {
        prompt: "p".into(),
        html: true,
    };
    let text = serde_json::to_string(&job).unwrap();
    assert_eq!(serde_json::from_str::<Job>(&text).unwrap(), job);
    let bytes = postcard::to_stdvec(&job).unwrap();
    assert_eq!(postcard::from_bytes::<Job>(&bytes).unwrap(), job);

    let old_run = r#"{"id": "1", "schedule_id": "a1b2", "trigger": "Manual",
        "started": 1, "finished": 2, "status": "Succeeded", "output": "done",
        "exit_code": 0}"#;
    let run = serde_json::from_str::<ScheduleRun>(old_run).unwrap();
    assert_eq!(run.format, OutputFormat::Text);
    let html = ScheduleRun {
        format: OutputFormat::Html,
        ..run
    };
    let text = serde_json::to_string(&html).unwrap();
    assert!(text.contains("\"format\":\"Html\""), "{text}");
    assert_eq!(serde_json::from_str::<ScheduleRun>(&text).unwrap(), html);
    assert_eq!(OutputFormat::default(), OutputFormat::Text);
}

#[test]
fn session_plan_reading_defaults_to_false() {
    let old = r#"{"session_id": "s", "items": [], "updated_at": 0, "error": null, "epic": true}"#;
    let plan = serde_json::from_str::<SessionPlan>(old).unwrap();
    assert!(plan.epic && !plan.reading);
    assert!(plan.proposals.is_empty());
    let reading = SessionPlan {
        reading: true,
        ..plan
    };
    let bytes = postcard::to_stdvec(&reading).unwrap();
    assert_eq!(
        postcard::from_bytes::<SessionPlan>(&bytes).unwrap(),
        reading
    );
}

#[test]
fn feedback_kinds_parse_label_and_prefix() {
    for k in [
        FeedbackKind::Bug,
        FeedbackKind::Feature,
        FeedbackKind::Feedback,
    ] {
        assert_eq!(FeedbackKind::parse(k.as_str()), Some(k));
    }
    assert_eq!(
        FeedbackKind::parse(" Feature Request "),
        Some(FeedbackKind::Feature)
    );
    assert_eq!(
        FeedbackKind::parse("feature-request"),
        Some(FeedbackKind::Feature)
    );
    assert_eq!(
        FeedbackKind::parse("enhancement"),
        Some(FeedbackKind::Feature)
    );
    assert_eq!(FeedbackKind::parse("question"), None);
    assert_eq!(FeedbackKind::Feature.label(), "enhancement");
    assert_eq!(FeedbackKind::Bug.title_prefix(), "[Bug]");
}

/// `SetupAction` is append-only: `DisablePasswordLogin` (protocol 43)
/// came after `InstallPluginRequirement`, so older actions keep their
/// wire indices.
#[test]
fn disable_password_login_is_appended() {
    let index = |a: SetupAction| postcard::to_stdvec(&a).unwrap();
    assert_eq!(index(SetupAction::InstallClaude), [0]);
    assert_eq!(index(SetupAction::InstallPluginRequirement), [11]);
    assert_eq!(index(SetupAction::DisablePasswordLogin), [12]);
    let bytes = index(SetupAction::DisablePasswordLogin);
    assert_eq!(
        postcard::from_bytes::<SetupAction>(&bytes).unwrap(),
        SetupAction::DisablePasswordLogin
    );
}
