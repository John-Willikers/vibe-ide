//! The Claude page end to end: an in-process `vibed` with a temp Claude
//! folder and `.claude.json`, and a fake `claude` on its agent `PATH` that
//! keeps one MCP server in that file. Memory files are listed, edited
//! (with the sha check) and deleted; MCP servers added, listed with their
//! health, removed; "Install from GitHub" opens a setup terminal; and
//! Claude Code plugins are listed, disabled and enabled, with an update's
//! failure message passed on; marketplaces added and removed, and a
//! plugin installed only after its marketplace command was accepted.
#![cfg(unix)] // drives `sh` scripts; see local.rs for Windows

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tempfile::TempDir;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use vibe_proto::{
    ClaudeMarketplaceList, ClaudePluginList, ClientMsg, ErrorCode, McpList, McpServerSpec,
    MemoryKind, MemoryList, ServerMsg, SessionStatus,
};
use vibe_transport::{Client, ClientEvent, Events};

const T: Duration = Duration::from_secs(30);

/// `mcp add-json --scope user NAME JSON` writes `{"mcpServers":{NAME:JSON}}`
/// to `$D/claude.json`; `mcp remove` empties it; `mcp list` reports the
/// last added server connected. Anything else (the install terminal) just
/// logs its arguments. Every call is logged to `argv.log`.
const FAKE_CLAUDE: &str = r#"#!/bin/sh
D="$(dirname "$0")/.."
printf '%s\n' "$*" >> "$D/argv.log"
case "$1 $2" in
  "mcp add-json")
    [ "$3 $4" = "--scope user" ] || { echo "not user scope" >&2; exit 1; }
    printf '{"mcpServers":{"%s":%s}}' "$5" "$6" > "$D/claude.json"
    echo "$5" > "$D/last"
    echo "Added stdio MCP server $5 to user config" ;;
  "mcp remove")
    printf '{"mcpServers":{}}' > "$D/claude.json"
    echo "Removed MCP server $5" ;;
  "mcp list")
    echo "Checking MCP server health…"
    echo
    echo "$(cat "$D/last"): npx -y thing - ✔ Connected" ;;
  "plugin list")
    [ "$3" = "--json" ] || { echo "text list"; exit 0; }
    if [ "$4" = "--available" ]; then
      printf '{"installed":[],"available":[{"pluginId":"tool@market","name":"tool","marketplaceName":"market","description":"A tool","version":"2.0.0","installCount":7}]}\n'
      exit 0
    fi
    E=true; [ -f "$D/plugin-off" ] && E=false
    T=""; [ -f "$D/installed" ] && T=',{"id":"tool@market","version":"2.0.0","scope":"user","enabled":true,"installPath":"","hasUserConfig":true}'
    echo "Loading…" >&2
    printf '[{"id":"fmt@market","version":"1.2.0","scope":"user","enabled":%s,"installPath":"%s/plugin-root","hasUserConfig":false,"mcpServers":{"fmt-lsp":{"command":"x"}}},{"id":"team@corp","version":"0.1.0","scope":"project","enabled":true,"installPath":"","errors":["hooks.json: invalid JSON"]}%s]\n' "$E" "$D" "$T" ;;
  "plugin marketplace")
    # `add` / `remove` / `update` don't take --json (as in Claude Code 2.1.280).
    case "$*" in *--json*) [ "$3" = list ] || { echo "error: unknown option '--json'" >&2; exit 1; } ;; esac
    case "$3" in
      list)
        X=""; [ -f "$D/market-added" ] && X=',{"name":"extra","source":"github","repo":"acme/extra","installLocation":"/m/extra"}'
        printf '[{"name":"market","source":"directory","path":"/m/market","installLocation":"/m/market"}%s]\n' "$X" ;;
      add) touch "$D/market-added"; echo "✔ Successfully added marketplace: extra" ;;
      remove)
        [ -f "$D/market-added" ] && [ "$4" = extra ] || { echo "✘ Failed to remove marketplace: Marketplace '$4' not found" >&2; exit 1; }
        rm "$D/market-added"; echo "✔ Removed marketplace: extra" ;;
      update) echo "✔ Updated marketplace: $4" ;;
    esac ;;
  "plugin install")
    case "$*" in *" -y"*|*--yes*) echo "never -y" >&2; exit 2 ;; esac
    SHA=4f2d0c8e9b1a7d3e5f6a8b9c0d1e2f3a4b5c6d7e8f9a0b1c2d3e4f5a6b7c8d9e
    case "$*" in
      *"--accept-command $SHA"*)
        touch "$D/installed"
        echo '{"command":"install","outcome":"success","plugin":"tool@market","scope":"user","message":"Installed tool@market"}' ;;
      *)
        printf '{"command":"install","outcome":"failed","plugin":"tool@market","scope":"user","message":"tool is installed by running a command","shownCommand":{"kind":"command_source","pluginId":"tool@market","command":"npm install -g tool-cli","mode":"copy","catalogRevision":"r1","sha256":"%s"}}\n' "$SHA"
        echo "✘ Failed to install plugin" >&2
        exit 1 ;;
    esac ;;
  "plugin disable")
    if [ -f "$D/plugin-off" ]; then
      echo '{"command":"disable","outcome":"failure","message":"Plugin \"fmt@market\" is already disabled","failureCode":"already_in_goal_state"}'
      exit 1
    fi
    touch "$D/plugin-off"
    echo "Disabling $3"
    echo '{"command":"disable","outcome":"success","message":"Disabled fmt@market"}' ;;
  "plugin enable")
    rm -f "$D/plugin-off"
    echo '{"command":"enable","outcome":"success","message":"Enabled"}' ;;
  "plugin update")
    echo '{"command":"update","outcome":"failure","message":"Marketplace corp is unreachable","failureCode":"fetch_failed"}'
    exit 1 ;;
  *) echo "INSTALLER:$*" ;;
esac
"#;

struct Fixture {
    tmp: TempDir,
    sock: PathBuf,
    stop: Option<oneshot::Sender<()>>,
    join: Option<JoinHandle<anyhow::Result<()>>>,
}

impl Fixture {
    async fn start() -> Self {
        // SAFETY: set before the daemon (and any thread reading it) starts;
        // every test sets the same values.
        unsafe {
            std::env::set_var("VIBED_UPDATES", "off");
            std::env::set_var("GIT_CONFIG_GLOBAL", "/dev/null");
            std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
        }
        let tmp = TempDir::new().unwrap();
        let state = tmp.path().join("state");
        let bin = tmp.path().join("bin");
        for d in [&state, &bin, &tmp.path().join("projects")] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(
            state.join("config.toml"),
            format!(
                "projects_root = \"{}\"\ntrust_projects = false\nauto_title = false\n",
                tmp.path().join("projects").display()
            ),
        )
        .unwrap();
        std::fs::write(bin.join("claude"), FAKE_CLAUDE).unwrap();
        std::fs::set_permissions(bin.join("claude"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let path = std::env::join_paths([bin.as_path(), Path::new("/usr/bin"), Path::new("/bin")])
            .unwrap();
        let server = vibed::Server::bind_with_agent_path(&state, move || Some(path))
            .await
            .unwrap()
            .with_claude_config(None)
            .with_claude_paths(
                Some(tmp.path().join("dot-claude")),
                Some(tmp.path().join("claude.json")),
            );
        let sock = server.socket_path().to_path_buf();
        let (stop, rx) = oneshot::channel();
        let join = tokio::spawn(server.run(async {
            let _ = rx.await;
        }));
        Self {
            tmp,
            sock,
            stop: Some(stop),
            join: Some(join),
        }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.tmp.path().join(rel)
    }

    fn argv(&self) -> String {
        std::fs::read_to_string(self.path("argv.log")).unwrap_or_default()
    }

    async fn client(&self) -> (Client, Events) {
        let c = Client::connect_unix(&self.sock).await.unwrap();
        let ev = c.events().unwrap();
        c.handshake().await.unwrap();
        (c, ev)
    }

    async fn shutdown(mut self) {
        let _ = self.stop.take().unwrap().send(());
        tokio::time::timeout(T, self.join.take().unwrap())
            .await
            .expect("daemon shut down in time")
            .unwrap()
            .unwrap();
    }
}

async fn code(c: &Client, msg: ClientMsg) -> ErrorCode {
    c.request(msg).await.unwrap_err().code().unwrap()
}

async fn memory(c: &Client, msg: ClientMsg) -> MemoryList {
    match c.request(msg).await.unwrap() {
        ServerMsg::Memory(m) => *m,
        other => panic!("{other:?}"),
    }
}

async fn file(c: &Client, msg: ClientMsg) -> (String, String) {
    match c.request(msg).await.unwrap() {
        ServerMsg::MemoryFile { text, sha, .. } => (text, sha),
        other => panic!("{other:?}"),
    }
}

async fn mcp(c: &Client, msg: ClientMsg) -> McpList {
    match c.request(msg).await.unwrap() {
        ServerMsg::McpServers(m) => *m,
        other => panic!("{other:?}"),
    }
}

fn s(p: PathBuf) -> String {
    p.to_string_lossy().into_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_files_are_listed_edited_and_deleted() {
    let f = Fixture::start().await;
    let (c, _ev) = f.client().await;
    let project = match c
        .request(ClientMsg::CreateProject { name: "p".into() })
        .await
        .unwrap()
    {
        ServerMsg::ProjectOpened(p) => p,
        other => panic!("{other:?}"),
    };
    let list = memory(&c, ClientMsg::ListMemory).await;
    assert_eq!(list.groups.len(), 2);
    assert_eq!(list.groups[0].label, "Global");
    let global = list.groups[0].files[0].clone();
    assert_eq!(global.path, s(f.path("dot-claude/CLAUDE.md")));
    assert!(!global.exists);
    let group = &list.groups[1];
    assert_eq!(group.project_id.as_deref(), Some("p"));
    let slug: String = project
        .path
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let mem_dir = f.path("dot-claude/projects").join(&slug).join("memory");
    assert_eq!(
        group.memory_dir.as_deref(),
        Some(s(mem_dir.clone()).as_str())
    );
    assert_eq!(group.files[0].path, format!("{}/CLAUDE.md", project.path));

    // The global CLAUDE.md: create, edit with its sha, refuse a stale one.
    let (_, sha) = file(
        &c,
        ClientMsg::WriteMemory {
            path: global.path.clone(),
            text: "- keep\n- store project plans in project-plans\n".into(),
            expected_sha: None,
        },
    )
    .await;
    let (text, sha2) = file(
        &c,
        ClientMsg::ReadMemory {
            path: global.path.clone(),
        },
    )
    .await;
    assert_eq!(sha, sha2);
    let edited = text.replace("- store project plans in project-plans\n", "");
    file(
        &c,
        ClientMsg::WriteMemory {
            path: global.path.clone(),
            text: edited,
            expected_sha: Some(sha.clone()),
        },
    )
    .await;
    assert_eq!(
        std::fs::read_to_string(f.path("dot-claude/CLAUDE.md")).unwrap(),
        "- keep\n"
    );
    assert_eq!(
        code(
            &c,
            ClientMsg::WriteMemory {
                path: global.path.clone(),
                text: "x".into(),
                expected_sha: Some(sha),
            }
        )
        .await,
        ErrorCode::Conflict
    );

    // A memory and its index line; deleting it drops the line.
    let mem = s(mem_dir.join("plans.md"));
    file(
        &c,
        ClientMsg::WriteMemory {
            path: mem.clone(),
            text: "---\nname: plans\ndescription: Where plans go\n---\nproject-plans/\n".into(),
            expected_sha: None,
        },
    )
    .await;
    file(
        &c,
        ClientMsg::WriteMemory {
            path: s(mem_dir.join("MEMORY.md")),
            text: "- [Plans](plans.md) — where plans go\n- [Other](other.md) — x\n".into(),
            expected_sha: None,
        },
    )
    .await;
    let list = memory(&c, ClientMsg::ListMemory).await;
    let files = &list.groups[1].files;
    let kinds: Vec<_> = files.iter().map(|f| (f.kind, f.name.as_str())).collect();
    assert_eq!(
        kinds,
        [
            (MemoryKind::Instructions, "CLAUDE.md"),
            (MemoryKind::Index, "MEMORY.md"),
            (MemoryKind::Memory, "plans"),
        ]
    );
    assert_eq!(files[2].description, "Where plans go");
    let list = memory(&c, ClientMsg::DeleteMemory { path: mem.clone() }).await;
    assert_eq!(list.groups[1].files.len(), 2);
    assert!(!mem_dir.join("plans.md").exists());
    assert_eq!(
        std::fs::read_to_string(mem_dir.join("MEMORY.md")).unwrap(),
        "- [Other](other.md) — x\n"
    );

    // Nothing outside the allow-list.
    for path in [
        s(f.path("dot-claude/settings.json")),
        s(mem_dir.join("../../../CLAUDE.md")),
        s(f.path("state/config.toml")),
        "CLAUDE.md".to_string(),
    ] {
        assert_eq!(
            code(&c, ClientMsg::ReadMemory { path: path.clone() }).await,
            ErrorCode::InvalidRequest,
            "{path}"
        );
    }
    drop(c);
    f.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_servers_added_listed_removed_and_installed() {
    let f = Fixture::start().await;
    let (c, mut ev) = f.client().await;
    let list = mcp(&c, ClientMsg::ListMcpServers { health: false }).await;
    assert!(list.servers.is_empty() && list.error.is_none(), "{list:?}");

    let spec = McpServerSpec {
        name: "fs".into(),
        transport: "stdio".into(),
        command: "npx".into(),
        args: vec!["-y".into(), "thing".into()],
        url: String::new(),
        env: vec![("TOKEN".into(), "s3cret".into())],
        headers: vec![],
    };
    let list = mcp(
        &c,
        ClientMsg::AddMcpServer {
            server: spec.clone(),
        },
    )
    .await;
    assert_eq!(list.servers.len(), 1);
    let fs = &list.servers[0];
    assert_eq!(
        (fs.name.as_str(), fs.transport.as_str(), fs.command.as_str()),
        ("fs", "stdio", "npx")
    );
    assert_eq!(fs.env, ["TOKEN"]);
    assert!(!format!("{list:?}").contains("s3cret"));
    assert!(
        f.argv().contains("mcp add-json --scope user fs {"),
        "{}",
        f.argv()
    );

    let list = mcp(&c, ClientMsg::ListMcpServers { health: true }).await;
    assert!(list.health_checked, "{list:?}");
    assert_eq!(list.servers[0].health.as_deref(), Some("✔ Connected"));
    assert_eq!(list.servers[0].healthy, Some(true));

    // Bad input never reaches claude.
    let mut bad = spec.clone();
    bad.name = "has space".into();
    assert_eq!(
        code(&c, ClientMsg::AddMcpServer { server: bad }).await,
        ErrorCode::InvalidRequest
    );

    let list = mcp(&c, ClientMsg::RemoveMcpServer { name: "fs".into() }).await;
    assert!(list.servers.is_empty());
    assert!(f.argv().contains("mcp remove --scope user fs"));

    // Install from a GitHub link: a setup terminal with interactive
    // claude, never skipping permissions.
    assert_eq!(
        code(
            &c,
            ClientMsg::InstallMcpFromGitHub {
                url: "https://example.com/o/r".into()
            }
        )
        .await,
        ErrorCode::InvalidRequest
    );
    let tool = match c
        .request(ClientMsg::InstallMcpFromGitHub {
            url: "https://github.com/acme/weather-mcp".into(),
        })
        .await
        .unwrap()
    {
        ServerMsg::ToolStarted(t) => t,
        other => panic!("{other:?}"),
    };
    assert_eq!(tool.title, "Install MCP server acme/weather-mcp");
    tokio::time::timeout(T, async {
        loop {
            match ev.recv().await {
                Some(ClientEvent::Server(ServerMsg::ToolUpdated(t)))
                    if t.id == tool.id && matches!(t.status, SessionStatus::Exited { .. }) =>
                {
                    break;
                }
                Some(ClientEvent::Server(_)) | Some(ClientEvent::Pty { .. }) => {}
                other => panic!("connection ended: {other:?}"),
            }
        }
    })
    .await
    .expect("the install terminal exits");
    let argv = f.argv();
    assert!(
        argv.contains(
            "\nInstall the MCP server from the GitHub repository https://github.com/acme/weather-mcp"
        ),
        "{argv}"
    );
    assert!(!argv.contains("--dangerously-skip-permissions"), "{argv}");
    drop(c);
    f.shutdown().await;
}

async fn plugins(c: &Client, msg: ClientMsg) -> ClaudePluginList {
    match c.request(msg).await.unwrap() {
        ServerMsg::ClaudePlugins(m) => *m,
        other => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_plugins_listed_toggled_and_failures_shown() {
    let f = Fixture::start().await;
    std::fs::create_dir_all(f.path("plugin-root/.claude-plugin")).unwrap();
    std::fs::write(
        f.path("plugin-root/.claude-plugin/plugin.json"),
        r#"{"name":"fmt","displayName":"Formatter","description":"Formats code"}"#,
    )
    .unwrap();
    let (c, _ev) = f.client().await;
    let list = plugins(&c, ClientMsg::ListClaudePlugins).await;
    assert!(list.error.is_none(), "{list:?}");
    assert_eq!(list.plugins.len(), 2);
    let fmt = &list.plugins[0];
    assert_eq!(
        (fmt.id.as_str(), fmt.version.as_str(), fmt.scope.as_str()),
        ("fmt@market", "1.2.0", "user")
    );
    assert!(fmt.enabled);
    assert_eq!(fmt.display_name, "Formatter");
    assert_eq!(fmt.description, "Formats code");
    assert_eq!(fmt.mcp_servers, ["fmt-lsp"]);
    let team = &list.plugins[1];
    assert_eq!(team.scope, "project");
    assert_eq!(team.errors, ["hooks.json: invalid JSON"]);

    let list = plugins(
        &c,
        ClientMsg::SetClaudePluginEnabled {
            id: "fmt@market".into(),
            enabled: false,
        },
    )
    .await;
    assert!(!list.plugins[0].enabled, "{list:?}");
    assert!(
        f.argv()
            .contains("plugin disable fmt@market --scope user --json"),
        "{}",
        f.argv()
    );
    // Already disabled: still a success.
    let list = plugins(
        &c,
        ClientMsg::SetClaudePluginEnabled {
            id: "fmt@market".into(),
            enabled: false,
        },
    )
    .await;
    assert!(!list.plugins[0].enabled);
    let list = plugins(
        &c,
        ClientMsg::SetClaudePluginEnabled {
            id: "fmt@market".into(),
            enabled: true,
        },
    )
    .await;
    assert!(list.plugins[0].enabled);

    // A failed update carries Claude's message.
    let err = c
        .request(ClientMsg::UpdateClaudePlugin {
            id: "fmt@market".into(),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::Conflict));
    assert!(
        format!("{err:?}").contains("Marketplace corp is unreachable"),
        "{err:?}"
    );
    // Ids that read as flags never reach claude.
    assert_eq!(
        code(&c, ClientMsg::UninstallClaudePlugin { id: "--all".into() }).await,
        ErrorCode::InvalidRequest
    );
    assert!(!f.argv().contains("--all"));
    drop(c);
    f.shutdown().await;
}

async fn marketplaces(c: &Client, msg: ClientMsg) -> ClaudeMarketplaceList {
    match c.request(msg).await.unwrap() {
        ServerMsg::ClaudeMarketplaces(m) => *m,
        other => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_marketplaces_added_and_plugins_installed_after_consent() {
    let f = Fixture::start().await;
    let (c, _ev) = f.client().await;
    let list = marketplaces(&c, ClientMsg::ListClaudeMarketplaces).await;
    assert!(list.error.is_none(), "{list:?}");
    let names = |l: &ClaudeMarketplaceList| {
        l.marketplaces
            .iter()
            .map(|m| m.name.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(names(&list), ["market"]);
    assert_eq!(list.marketplaces[0].location, "/m/market");

    // `add` doesn't take --json here: re-run plainly.
    let list = marketplaces(
        &c,
        ClientMsg::AddClaudeMarketplace {
            source: " acme/extra ".into(),
        },
    )
    .await;
    assert_eq!(names(&list), ["extra", "market"]);
    assert_eq!(list.marketplaces[0].location, "acme/extra");
    assert!(
        f.argv()
            .contains("plugin marketplace add acme/extra --scope user\n"),
        "{}",
        f.argv()
    );
    marketplaces(
        &c,
        ClientMsg::UpdateClaudeMarketplace {
            name: "extra".into(),
        },
    )
    .await;
    assert!(f.argv().contains("plugin marketplace update extra\n"));
    // A failure carries Claude's message without its mark.
    let err = c
        .request(ClientMsg::RemoveClaudeMarketplace {
            name: "nope".into(),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Some(ErrorCode::Conflict));
    assert!(
        format!("{err:?}").contains("Failed to remove marketplace: Marketplace 'nope' not found"),
        "{err:?}"
    );
    let list = marketplaces(
        &c,
        ClientMsg::RemoveClaudeMarketplace {
            name: "extra".into(),
        },
    )
    .await;
    assert_eq!(names(&list), ["market"]);
    assert_eq!(
        code(
            &c,
            ClientMsg::AddClaudeMarketplace {
                source: "--sparse".into()
            }
        )
        .await,
        ErrorCode::InvalidRequest
    );

    let available = match c
        .request(ClientMsg::ListAvailableClaudePlugins)
        .await
        .unwrap()
    {
        ServerMsg::ClaudeAvailablePlugins(a) => *a,
        other => panic!("{other:?}"),
    };
    assert!(available.error.is_none(), "{available:?}");
    assert_eq!(available.plugins.len(), 1);
    let tool = &available.plugins[0];
    assert_eq!(
        (
            tool.id.as_str(),
            tool.marketplace.as_str(),
            tool.install_count
        ),
        ("tool@market", "market", Some(7))
    );

    // The marketplace installs it with a command: nothing runs until the
    // user accepts that exact command.
    let (command, sha256) = match c
        .request(ClientMsg::InstallClaudePlugin {
            id: "tool@market".into(),
            accept_command: None,
        })
        .await
        .unwrap()
    {
        ServerMsg::ClaudePluginNeedsConsent {
            id,
            command,
            sha256,
        } => {
            assert_eq!(id, "tool@market");
            (command, sha256)
        }
        other => panic!("{other:?}"),
    };
    assert_eq!(command, "npm install -g tool-cli");
    assert!(!f.path("installed").exists());
    assert!(
        f.argv()
            .contains("plugin install tool@market --scope user --json\n"),
        "{}",
        f.argv()
    );
    let list = plugins(
        &c,
        ClientMsg::InstallClaudePlugin {
            id: "tool@market".into(),
            accept_command: Some(sha256.clone()),
        },
    )
    .await;
    assert!(
        f.argv().contains(&format!(
            "plugin install tool@market --scope user --json --accept-command {sha256}\n"
        )),
        "{}",
        f.argv()
    );
    let installed = list.plugins.iter().find(|p| p.id == "tool@market").unwrap();
    assert!(installed.enabled && installed.has_user_config);
    // Never -y, and a bad sha never reaches claude.
    assert!(!f.argv().contains(" -y"), "{}", f.argv());
    assert_eq!(
        code(
            &c,
            ClientMsg::InstallClaudePlugin {
                id: "tool@market".into(),
                accept_command: Some("-y".into()),
            }
        )
        .await,
        ErrorCode::InvalidRequest
    );
    drop(c);
    f.shutdown().await;
}
