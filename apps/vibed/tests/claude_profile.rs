//! Claude setup profiles end to end: an in-process `vibed` with a temp
//! Claude folder, `.claude.json` and `CLAUDE.md`, and a fake `claude` on
//! its agent `PATH` that keeps marketplaces, plugins, their options and
//! MCP servers in files. A profile is exported (with and without
//! secrets, with and without the instructions), previewed against
//! another host, and applied there.
#![cfg(unix)] // drives `sh` scripts; see local.rs for Windows

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tempfile::TempDir;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use vibe_proto::{
    ClaudeInstructionsMode, ClaudeProfile, ClaudeProfileApplied, ClaudeProfileExport,
    ClaudeProfileItemRef, ClaudeProfileKind, ClaudeProfileOutcome, ClaudeProfilePreview,
    ClaudeProfileSecretValue, ClaudeProfileStatus, ClaudeSecretKind, ClientMsg, ServerMsg,
};
use vibe_transport::{Client, Events};

const T: Duration = Duration::from_secs(30);

/// A stateful `claude`, all in `$D`:
/// - `markets`: `name|kind|location` lines; `plugin marketplace add SRC`
///   adds `basename(SRC, .git)|github|SRC`;
/// - `plugins`: `id enabled` lines; `install` needs the marketplace, and
///   `tool@market` needs `--accept-command <SHA>`;
/// - `cfg/<id>`: the inputs saved by `configure --values-stdin`
///   (`configure --json` prints them back, sensitive ones too, as a
///   careless Claude might: the daemon must drop them);
/// - `mcp/<name>.json`: user MCP servers, gathered into `claude.json`.
///
/// Every call is logged to `argv.log`.
const FAKE_CLAUDE: &str = r#"#!/bin/sh
D="$(dirname "$0")/.."
printf '%s\n' "$*" >> "$D/argv.log"
SHA=4f2d0c8e9b1a7d3e5f6a8b9c0d1e2f3a4b5c6d7e8f9a0b1c2d3e4f5a6b7c8d9e
touch "$D/markets" "$D/plugins"
mkdir -p "$D/cfg" "$D/mcp"
gather() {
  OUT='{"mcpServers":{'; SEP=''
  for f in "$D"/mcp/*.json; do
    [ -f "$f" ] || continue
    N="$(basename "$f" .json)"
    OUT="$OUT$SEP\"$N\":$(cat "$f")"; SEP=','
  done
  printf '%s}}' "$OUT" > "$D/claude.json"
}
case "$1 $2" in
  "plugin marketplace")
    case "$3" in
      list)
        printf '['; SEP=''
        while IFS='|' read -r N K L; do
          [ -n "$N" ] || continue
          printf '%s{"name":"%s","source":"%s","repo":"%s","installLocation":"/m/%s"}' "$SEP" "$N" "$K" "$L" "$N"; SEP=','
        done < "$D/markets"
        printf ']\n' ;;
      add)
        N="$(basename "$4" .git)"
        grep -q "^$N|" "$D/markets" && { echo "✘ Marketplace '$N' is already installed" >&2; exit 1; }
        echo "$N|github|$4" >> "$D/markets"
        echo '{"command":"marketplace add","outcome":"success","message":"Added"}' ;;
    esac ;;
  "plugin list")
    printf '['; SEP=''
    while read -r ID E; do
      [ -n "$ID" ] || continue
      printf '%s{"id":"%s","version":"1.0.0","scope":"user","enabled":%s,"installPath":"","hasUserConfig":true}' "$SEP" "$ID" "$E"; SEP=','
    done < "$D/plugins"
    printf ']\n' ;;
  "plugin install")
    M="${3#*@}"
    grep -q "^$M|" "$D/markets" || { echo "{\"command\":\"install\",\"outcome\":\"failed\",\"message\":\"Marketplace $M not found\",\"failureCode\":\"not_found\"}"; exit 1; }
    if [ "$3" = tool@market ]; then
      case "$*" in
        *"--accept-command $SHA"*) ;;
        *) printf '{"command":"install","outcome":"failed","message":"runs a command","shownCommand":{"command":"npm install -g tool-cli","sha256":"%s"}}\n' "$SHA"; exit 1 ;;
      esac
    fi
    echo "$3 true" >> "$D/plugins"
    echo '{"command":"install","outcome":"success","message":"Installed"}' ;;
  "plugin enable"|"plugin disable")
    V=true; [ "$2" = disable ] && V=false
    grep -v "^$3 " "$D/plugins" > "$D/plugins.new"; echo "$3 $V" >> "$D/plugins.new"; mv "$D/plugins.new" "$D/plugins"
    echo '{"command":"x","outcome":"success","message":"ok"}' ;;
  "plugin configure")
    F="$D/cfg/$3"
    if [ "$4" = "--values-stdin" ]; then
      cat > "$F"
      echo '{"pluginId":"x","saved":[]}'
      exit 0
    fi
    IN='{}'; DONE='[]'
    [ -f "$F" ] && { IN="$(cat "$F")"; DONE='["endpoint","api_token"]'; }
    printf '{"pluginId":"%s","schema":{"endpoint":{"type":"string","title":"Endpoint"},"api_token":{"type":"string","title":"API token","description":"Your key","required":true,"sensitive":true}},"inputs":%s,"choices":{},"configured":%s}\n' "$3" "$IN" "$DONE" ;;
  "mcp add-json")
    [ "$3 $4" = "--scope user" ] || { echo "not user scope" >&2; exit 1; }
    [ -f "$D/mcp/$5.json" ] && { echo "MCP server $5 already exists in user config" >&2; exit 1; }
    printf '%s' "$6" > "$D/mcp/$5.json"; gather
    echo "Added $5" ;;
  "mcp remove")
    rm -f "$D/mcp/$5.json"; gather
    echo "Removed $5" ;;
  *) echo "unexpected: $*" >&2; exit 1 ;;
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
        Self::start_with(None).await
    }

    /// With `real` = (a real `claude`, its `CLAUDE_CONFIG_DIR`) instead of
    /// the fake one and the temp Claude folder.
    async fn start_with(real: Option<(&str, &Path)>) -> Self {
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
        for d in [
            &state,
            &bin,
            &tmp.path().join("projects"),
            &tmp.path().join("dot-claude"),
            &tmp.path().join("mcp"),
        ] {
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
        match real {
            Some((claude, _)) => std::os::unix::fs::symlink(claude, bin.join("claude")).unwrap(),
            None => {
                std::fs::write(bin.join("claude"), FAKE_CLAUDE).unwrap();
                std::fs::set_permissions(
                    bin.join("claude"),
                    std::fs::Permissions::from_mode(0o755),
                )
                .unwrap();
            }
        }
        let (claude_dir, claude_json) = match real {
            Some((_, dir)) => (dir.to_path_buf(), dir.join(".claude.json")),
            None => (
                tmp.path().join("dot-claude"),
                tmp.path().join("claude.json"),
            ),
        };
        let path = std::env::join_paths([bin.as_path(), Path::new("/usr/bin"), Path::new("/bin")])
            .unwrap();
        let server = vibed::Server::bind_with_agent_path(&state, move || Some(path))
            .await
            .unwrap()
            .with_claude_config(None)
            .with_claude_paths(Some(claude_dir), Some(claude_json));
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

    fn read(&self, rel: &str) -> String {
        std::fs::read_to_string(self.path(rel)).unwrap_or_default()
    }

    fn write(&self, rel: &str, text: &str) {
        std::fs::write(self.path(rel), text).unwrap();
    }

    fn argv(&self) -> String {
        self.read("argv.log")
    }

    /// The source host: two marketplaces, two plugins (one configured
    /// with a sensitive option), two MCP servers with secrets, and a
    /// global `CLAUDE.md`.
    fn seed_source(&self) {
        self.write(
            "markets",
            "market|github|acme/market\nextra|git|https://git.example/extra.git\n",
        );
        self.write("plugins", "fmt@market false\ntool@market true\n");
        std::fs::create_dir_all(self.path("cfg")).unwrap();
        self.write(
            "cfg/fmt@market",
            r#"{"endpoint":"https://x.example","api_token":"plugin-s3cret"}"#,
        );
        self.write(
            "mcp/ctx.json",
            r#"{"type":"stdio","command":"npx","args":["-y","ctx"],"env":{"TOKEN":"env-s3cret"}}"#,
        );
        self.write(
            "mcp/web.json",
            r#"{"type":"http","url":"https://w.example/mcp","headers":{"Authorization":"Bearer hdr-s3cret"}}"#,
        );
        self.write(
            "claude.json",
            r#"{"mcpServers":{"ctx":{"type":"stdio","command":"npx","args":["-y","ctx"],"env":{"TOKEN":"env-s3cret"}},"web":{"type":"http","url":"https://w.example/mcp","headers":{"Authorization":"Bearer hdr-s3cret"}}},"oauthAccount":{"emailAddress":"me@example.com"}}"#,
        );
        self.write("dot-claude/CLAUDE.md", "- Speak plainly.\n");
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

async fn export(
    c: &Client,
    include_secrets: bool,
    include_instructions: bool,
) -> ClaudeProfileExport {
    match c
        .request(ClientMsg::ExportClaudeProfile {
            include_secrets,
            include_instructions,
        })
        .await
        .unwrap()
    {
        ServerMsg::ClaudeProfileExported(e) => *e,
        other => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn export_keeps_secrets_out_unless_asked() {
    let f = Fixture::start().await;
    f.seed_source();
    let (c, _ev) = f.client().await;

    let e = export(&c, false, true).await;
    assert!(e.warnings.is_empty(), "{:?}", e.warnings);
    let p = &e.profile;
    let text = serde_json::to_string(p).unwrap();
    for secret in [
        "env-s3cret",
        "hdr-s3cret",
        "plugin-s3cret",
        "me@example.com",
    ] {
        assert!(!text.contains(secret), "{secret} in {text}");
    }
    assert!(!p.includes_secrets);
    let markets: Vec<_> = p
        .marketplaces
        .iter()
        .map(|m| (m.name.as_str(), m.source.as_str()))
        .collect();
    assert_eq!(
        markets,
        [
            ("extra", "https://git.example/extra.git"),
            ("market", "acme/market")
        ]
    );
    let plugins: Vec<_> = p
        .plugins
        .iter()
        .map(|x| (x.id.as_str(), x.enabled))
        .collect();
    assert_eq!(plugins, [("fmt@market", false), ("tool@market", true)]);
    assert_eq!(
        p.plugins[0].config,
        [("endpoint".to_string(), "https://x.example".to_string())].into()
    );
    let missing: Vec<_> = p
        .missing_secrets
        .iter()
        .map(|s| (s.kind, s.owner.as_str(), s.key.as_str()))
        .collect();
    assert_eq!(
        missing,
        [
            (ClaudeSecretKind::PluginOption, "fmt@market", "api_token"),
            // Never configured, but required.
            (ClaudeSecretKind::PluginOption, "tool@market", "api_token"),
            (ClaudeSecretKind::McpEnv, "ctx", "TOKEN"),
            (ClaudeSecretKind::McpHeader, "web", "Authorization"),
        ]
    );
    assert_eq!(p.missing_secrets[0].description, "API token: Your key");
    assert_eq!(p.instructions.as_deref(), Some("- Speak plainly.\n"));

    // With secrets: the MCP values, never the plugin's; no instructions.
    let e = export(&c, true, false).await;
    let p = &e.profile;
    let text = serde_json::to_string(p).unwrap();
    assert!(p.includes_secrets);
    assert!(text.contains("env-s3cret") && text.contains("Bearer hdr-s3cret"));
    assert!(!text.contains("plugin-s3cret"), "{text}");
    let missing: Vec<_> = p.missing_secrets.iter().map(|s| s.owner.as_str()).collect();
    assert_eq!(missing, ["fmt@market", "tool@market"]);
    assert!(p.instructions.is_none());
    // Exporting changed nothing.
    assert!(
        !f.argv().contains("add") && !f.argv().contains("--values-stdin"),
        "{}",
        f.argv()
    );
    drop(c);
    f.shutdown().await;
}

const SHA: &str = "4f2d0c8e9b1a7d3e5f6a8b9c0d1e2f3a4b5c6d7e8f9a0b1c2d3e4f5a6b7c8d9e";

fn item(kind: ClaudeProfileKind, name: &str) -> ClaudeProfileItemRef {
    ClaudeProfileItemRef {
        kind,
        name: name.into(),
    }
}

fn given(kind: ClaudeSecretKind, owner: &str, key: &str, value: &str) -> ClaudeProfileSecretValue {
    ClaudeProfileSecretValue {
        kind,
        owner: owner.into(),
        key: key.into(),
        value: value.into(),
    }
}

async fn preview(c: &Client, profile: &ClaudeProfile) -> ClaudeProfilePreview {
    match c
        .request(ClientMsg::PreviewClaudeProfile {
            profile: Box::new(profile.clone()),
        })
        .await
        .unwrap()
    {
        ServerMsg::ClaudeProfilePreview(p) => *p,
        other => panic!("{other:?}"),
    }
}

async fn apply(
    c: &Client,
    profile: &ClaudeProfile,
    secrets: Vec<ClaudeProfileSecretValue>,
    selected: Vec<ClaudeProfileItemRef>,
    instructions_mode: ClaudeInstructionsMode,
    accept_commands: Vec<String>,
) -> ClaudeProfileApplied {
    match c
        .request(ClientMsg::ApplyClaudeProfile {
            profile: Box::new(profile.clone()),
            secrets,
            selected,
            instructions_mode,
            accept_commands,
        })
        .await
        .unwrap()
    {
        ServerMsg::ClaudeProfileApplied(a) => *a,
        other => panic!("{other:?}"),
    }
}

fn outcomes(a: &ClaudeProfileApplied) -> Vec<(ClaudeProfileKind, String, ClaudeProfileOutcome)> {
    a.results
        .iter()
        .map(|r| (r.item.kind, r.item.name.clone(), r.outcome))
        .collect()
}

/// The profile of a source host (see [`Fixture::seed_source`]).
async fn source_profile(include_secrets: bool) -> ClaudeProfile {
    let src = Fixture::start().await;
    src.seed_source();
    let (c, _ev) = src.client().await;
    let p = export(&c, include_secrets, true).await.profile;
    drop(c);
    src.shutdown().await;
    p
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apply_merges_in_order_pauses_for_consent_and_appends() {
    use ClaudeProfileKind as K;
    use ClaudeProfileOutcome as O;
    use ClaudeProfileStatus as S;
    let profile = source_profile(false).await;

    // The target already has the same `market`, a plugin and an MCP server
    // of its own, a `web` server set up differently, and its own CLAUDE.md.
    let f = Fixture::start().await;
    f.write("markets", "market|github|acme/market\n");
    f.write("plugins", "own@market true\n");
    f.write(
        "mcp/own.json",
        r#"{"type":"stdio","command":"own-mcp","args":[],"env":{}}"#,
    );
    f.write(
        "mcp/web.json",
        r#"{"type":"http","url":"https://old.example/mcp","headers":{}}"#,
    );
    f.write(
        "claude.json",
        r#"{"mcpServers":{"own":{"type":"stdio","command":"own-mcp","args":[],"env":{}},"web":{"type":"http","url":"https://old.example/mcp","headers":{}}}}"#,
    );
    f.write("dot-claude/CLAUDE.md", "- Mine.\n");
    let (c, _ev) = f.client().await;

    let pv = preview(&c, &profile).await;
    let statuses: Vec<_> = pv
        .items
        .iter()
        .map(|i| (i.item.kind, i.item.name.as_str(), i.status))
        .collect();
    assert_eq!(
        statuses,
        [
            (K::Marketplace, "extra", S::New),
            (K::Marketplace, "market", S::Same),
            (K::Plugin, "fmt@market", S::New),
            (K::Plugin, "tool@market", S::New),
            (K::McpServer, "ctx", S::New),
            (K::McpServer, "web", S::Differs),
            (K::Instructions, "", S::Differs),
        ]
    );
    // Previewing changed nothing.
    assert!(!f.argv().contains("install") && !f.argv().contains("add"));

    let everything: Vec<_> = pv.items.iter().map(|i| i.item.clone()).collect();
    let secrets = vec![
        given(
            ClaudeSecretKind::PluginOption,
            "fmt@market",
            "api_token",
            "tok",
        ),
        given(ClaudeSecretKind::McpEnv, "ctx", "TOKEN", "t1"),
        given(
            ClaudeSecretKind::McpHeader,
            "web",
            "Authorization",
            "Bearer new",
        ),
    ];
    let a = apply(
        &c,
        &profile,
        secrets.clone(),
        everything.clone(),
        ClaudeInstructionsMode::Append,
        vec![],
    )
    .await;
    assert_eq!(
        outcomes(&a),
        [
            (K::Marketplace, "extra".into(), O::Done),
            (K::Marketplace, "market".into(), O::Skipped),
            (K::Plugin, "fmt@market".into(), O::Done),
            (K::Plugin, "tool@market".into(), O::NeedsConsent),
            (K::McpServer, "ctx".into(), O::Done),
            (K::McpServer, "web".into(), O::Done),
            (K::Instructions, String::new(), O::Done),
        ],
        "{a:?}"
    );
    assert_eq!(a.results[2].message, "Installed, options set, disabled");
    assert_eq!(a.needs_consent.len(), 1);
    assert_eq!(
        (
            a.needs_consent[0].id.as_str(),
            a.needs_consent[0].command.as_str()
        ),
        ("tool@market", "npm install -g tool-cli")
    );
    assert_eq!(a.needs_consent[0].sha256, SHA);

    // In order: marketplaces, installs, options, enable/disable, MCP.
    let log = f.argv();
    let at = |needle: &str| {
        log.find(needle)
            .unwrap_or_else(|| panic!("{needle} in {log}"))
    };
    assert!(
        at("plugin marketplace add https://git.example/extra.git")
            < at("plugin install fmt@market")
    );
    assert!(at("plugin install tool@market") < at("plugin configure fmt@market --values-stdin"));
    assert!(at("plugin configure fmt@market --values-stdin") < at("plugin disable fmt@market"));
    assert!(at("plugin disable fmt@market") < at("mcp add-json --scope user ctx"));
    assert!(!log.contains("--accept-command"), "{log}");
    assert!(!log.contains(" -y"), "{log}");
    // The options with the secret the user typed.
    let cfg = f.read("cfg/fmt@market");
    assert!(
        cfg.contains(r#""api_token":"tok""#) && cfg.contains("https://x.example"),
        "{cfg}"
    );
    assert!(f.read("plugins").contains("fmt@market false"));
    assert!(f.read("mcp/ctx.json").contains(r#""TOKEN":"t1""#));
    let web = f.read("mcp/web.json");
    assert!(
        web.contains("https://w.example/mcp") && web.contains("Bearer new"),
        "{web}"
    );
    // Nothing of the host's own was removed.
    assert!(f.read("plugins").contains("own@market true"));
    assert!(f.path("mcp/own.json").exists());
    assert!(!log.contains("uninstall") && !log.contains("marketplace remove"));
    assert_eq!(
        f.read("dot-claude/CLAUDE.md"),
        format!(
            "- Mine.\n\n<!-- from {} -->\n- Speak plainly.\n",
            profile.name
        )
    );

    // Accepted: only the paused install runs; the rest is already here.
    let a = apply(
        &c,
        &profile,
        secrets,
        everything,
        ClaudeInstructionsMode::Append,
        vec![SHA.to_string()],
    )
    .await;
    let done: Vec<_> = outcomes(&a)
        .into_iter()
        .filter(|(_, _, o)| *o != O::Skipped)
        .collect();
    assert_eq!(done, [(K::Plugin, "tool@market".into(), O::Done)], "{a:?}");
    assert!(a.needs_consent.is_empty());
    assert!(f.argv().contains(&format!(
        "plugin install tool@market --scope user --json --accept-command {SHA}"
    )));
    assert!(f.read("plugins").contains("tool@market true"));
    // Appended once only.
    assert_eq!(
        f.read("dot-claude/CLAUDE.md")
            .matches("Speak plainly")
            .count(),
        1
    );

    // Replace, when chosen, does replace this host's text.
    f.write("dot-claude/CLAUDE.md", "- Changed meanwhile.\n");
    let a = apply(
        &c,
        &profile,
        vec![],
        vec![item(K::Instructions, "")],
        ClaudeInstructionsMode::Replace,
        vec![],
    )
    .await;
    assert_eq!(outcomes(&a), [(K::Instructions, String::new(), O::Done)]);
    assert_eq!(f.read("dot-claude/CLAUDE.md"), "- Speak plainly.\n");
    drop(c);
    f.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apply_with_secrets_carries_mcp_values_and_asks_for_the_rest() {
    use ClaudeProfileKind as K;
    use ClaudeProfileOutcome as O;
    let with = source_profile(true).await;
    let without = source_profile(false).await;
    let f = Fixture::start().await;
    let (c, _ev) = f.client().await;
    // Without secrets and nothing typed: the MCP servers can't be added.
    let mcp_only = vec![item(K::McpServer, "ctx"), item(K::McpServer, "web")];
    let a = apply(
        &c,
        &without,
        vec![],
        mcp_only.clone(),
        ClaudeInstructionsMode::Append,
        vec![],
    )
    .await;
    assert_eq!(
        outcomes(&a),
        [
            (K::McpServer, "ctx".into(), O::Failed),
            (K::McpServer, "web".into(), O::Failed)
        ]
    );
    assert_eq!(a.results[0].message, "Fill in TOKEN first");
    assert!(!f.argv().contains("mcp add-json"));
    // With them, the values carry over.
    let a = apply(
        &c,
        &with,
        vec![],
        mcp_only,
        ClaudeInstructionsMode::Append,
        vec![],
    )
    .await;
    assert!(a.results.iter().all(|r| r.outcome == O::Done), "{a:?}");
    assert!(f.read("mcp/ctx.json").contains("env-s3cret"));
    assert!(f.read("mcp/web.json").contains("Bearer hdr-s3cret"));
    // Unselected items are left alone; no CLAUDE.md is written.
    assert!(!f.argv().contains("plugin install"));
    assert!(!f.path("dot-claude/CLAUDE.md").exists());
    drop(c);
    f.shutdown().await;
}

/// Everything a profile has but its instructions.
fn every_item_but_instructions(p: &ClaudeProfile) -> Vec<ClaudeProfileItemRef> {
    use ClaudeProfileKind as K;
    let mut items: Vec<_> = p
        .marketplaces
        .iter()
        .map(|m| item(K::Marketplace, &m.name))
        .collect();
    items.extend(p.plugins.iter().map(|x| item(K::Plugin, &x.id)));
    items.extend(p.mcp_servers.iter().map(|x| item(K::McpServer, &x.name)));
    items
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apply_without_claude_says_it_is_not_installed() {
    let profile = source_profile(true).await;
    let f = Fixture::start().await;
    std::fs::remove_file(f.path("bin/claude")).unwrap();
    let (c, _ev) = f.client().await;
    let selected = every_item_but_instructions(&profile);
    let a = apply(
        &c,
        &profile,
        vec![],
        selected.clone(),
        ClaudeInstructionsMode::Append,
        vec![],
    )
    .await;
    assert_eq!(a.results.len(), selected.len(), "{a:?}");
    for r in &a.results {
        assert_eq!(r.outcome, ClaudeProfileOutcome::Failed, "{r:?}");
        assert!(r.message.contains("Claude Code is not installed"), "{r:?}");
    }
    drop(c);
    f.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apply_with_a_silent_claude_names_the_command() {
    use ClaudeProfileKind as K;
    let profile = source_profile(true).await;
    let f = Fixture::start().await;
    f.write("bin/claude", "#!/bin/sh\nexit 1\n");
    let (c, _ev) = f.client().await;
    let a = apply(
        &c,
        &profile,
        vec![],
        every_item_but_instructions(&profile),
        ClaudeInstructionsMode::Append,
        vec![],
    )
    .await;
    let message = |kind: K, name: &str| {
        a.results
            .iter()
            .find(|r| r.item.kind == kind && r.item.name == name)
            .map(|r| (r.outcome, r.message.clone()))
            .unwrap()
    };
    assert_eq!(
        message(K::Marketplace, "market"),
        (
            ClaudeProfileOutcome::Failed,
            "`claude plugin marketplace add acme/market` failed with no output".into()
        )
    );
    assert_eq!(
        message(K::Plugin, "fmt@market"),
        (
            ClaudeProfileOutcome::Failed,
            "`claude plugin install fmt@market` failed with no output".into()
        )
    );
    assert_eq!(
        message(K::McpServer, "ctx"),
        (
            ClaudeProfileOutcome::Failed,
            "`claude mcp add-json` failed with no output".into()
        )
    );
    assert!(
        a.results.iter().all(|r| !r.message.trim().is_empty()),
        "{a:?}"
    );
    drop(c);
    f.shutdown().await;
}

/// `claude <args>` (the real one) with `CLAUDE_CONFIG_DIR=dir`, piping
/// `input`; its stdout.
fn real_claude(claude: &str, dir: &Path, args: &[&str], input: Option<&str>) -> String {
    use std::io::Write;
    let mut child = std::process::Command::new(claude)
        .args(args)
        .env("CLAUDE_CONFIG_DIR", dir)
        .current_dir(dir)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    if let Some(i) = input {
        stdin.write_all(i.as_bytes()).unwrap();
    }
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "claude {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// The real thing, by hand: `VIBE_REAL_CLAUDE=<claude 2.1.285+>
/// VIBE_REAL_MARKET=<a local marketplace folder with the plugin
/// secretive@vibe-test (options endpoint, retries, sensitive api_token)>
/// cargo test -p vibed --test claude_profile -- --ignored real_claude`.
/// Two throwaway `CLAUDE_CONFIG_DIR`s stand for two hosts: the source is
/// set up with the real `claude`, exported through its daemon, and the
/// profile applied through the other's; then `claude plugin list`,
/// `claude mcp get` and `CLAUDE.md` on the second match the first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs a real Claude Code 2.1.285+ and a local marketplace"]
async fn real_claude_profile_round_trip() {
    use ClaudeProfileOutcome as O;
    let (Ok(claude), Ok(market)) = (
        std::env::var("VIBE_REAL_CLAUDE"),
        std::env::var("VIBE_REAL_MARKET"),
    ) else {
        panic!("set VIBE_REAL_CLAUDE and VIBE_REAL_MARKET");
    };
    let hosts = TempDir::new().unwrap();
    let (a, b) = (hosts.path().join("a"), hosts.path().join("b"));
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    let id = "secretive@vibe-test";
    let run = |dir: &Path, args: &[&str]| real_claude(&claude, dir, args, None);

    // The source host.
    run(
        &a,
        &["plugin", "marketplace", "add", &market, "--scope", "user"],
    );
    run(&a, &["plugin", "install", id, "--scope", "user", "--json"]);
    real_claude(
        &claude,
        &a,
        &["plugin", "configure", id, "--values-stdin", "--json"],
        Some(r#"{"api_token":"plugin-s3cret","endpoint":"https://real.example","retries":"3"}"#),
    );
    run(&a, &["plugin", "disable", id, "--scope", "user", "--json"]);
    run(
        &a,
        &[
            "mcp",
            "add-json",
            "--scope",
            "user",
            "ctx",
            r#"{"type":"stdio","command":"npx","args":["-y","ctx"],"env":{"TOKEN":"mcp-s3cret"}}"#,
        ],
    );
    std::fs::write(a.join("CLAUDE.md"), "- Speak plainly.\n").unwrap();

    // SAFETY: only this (ignored, run alone) test reads it, through the
    // `claude` the daemon starts.
    unsafe { std::env::set_var("CLAUDE_CONFIG_DIR", &a) };
    let src = Fixture::start_with(Some((&claude, &a))).await;
    let (c, _ev) = src.client().await;
    let plain = export(&c, false, true).await;
    assert!(plain.warnings.is_empty(), "{:?}", plain.warnings);
    let text = serde_json::to_string(&plain.profile).unwrap();
    assert!(!text.contains("s3cret"), "{text}");
    let profile = export(&c, true, true).await.profile;
    let text = serde_json::to_string(&profile).unwrap();
    assert!(
        text.contains("mcp-s3cret") && !text.contains("plugin-s3cret"),
        "{text}"
    );
    drop(c);
    src.shutdown().await;

    // The other host: preview, then apply what's ticked by default.
    unsafe { std::env::set_var("CLAUDE_CONFIG_DIR", &b) };
    let dst = Fixture::start_with(Some((&claude, &b))).await;
    let (c, _ev) = dst.client().await;
    let pv = preview(&c, &profile).await;
    assert!(
        pv.items
            .iter()
            .all(|i| i.status == ClaudeProfileStatus::New),
        "{pv:?}"
    );
    let all: Vec<_> = pv.items.iter().map(|i| i.item.clone()).collect();
    let a_done = apply(
        &c,
        &profile,
        vec![given(
            ClaudeSecretKind::PluginOption,
            id,
            "api_token",
            "token-for-b",
        )],
        all,
        ClaudeInstructionsMode::Append,
        vec![],
    )
    .await;
    assert!(
        a_done.results.iter().all(|r| r.outcome == O::Done),
        "{a_done:?}"
    );
    // Again: everything is already here.
    let again = preview(&c, &profile).await;
    assert!(
        again
            .items
            .iter()
            .all(|i| i.status == ClaudeProfileStatus::Same),
        "{again:?}"
    );
    drop(c);
    dst.shutdown().await;
    unsafe { std::env::remove_var("CLAUDE_CONFIG_DIR") };

    // What the real claude says on both.
    let plugins = |dir: &Path| {
        let v: serde_json::Value =
            serde_json::from_str(&run(dir, &["plugin", "list", "--json"])).unwrap();
        v.as_array()
            .unwrap()
            .iter()
            .map(|p| {
                (
                    p["id"].as_str().unwrap().to_string(),
                    p["enabled"].as_bool(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(plugins(&a), plugins(&b));
    // Besides Claude Code's own `@builtin` plugins.
    let ours: Vec<_> = plugins(&b)
        .into_iter()
        .filter(|(p, _)| !p.ends_with("@builtin"))
        .collect();
    assert_eq!(ours, [(id.to_string(), Some(false))]);
    let get = |dir: &Path| run(dir, &["mcp", "get", "ctx"]);
    assert!(get(&b).contains("npx"), "{}", get(&b));
    let cfg = std::fs::read_to_string(b.join(".claude.json")).unwrap();
    assert!(cfg.contains("mcp-s3cret"), "{cfg}");
    let options = run(&b, &["plugin", "configure", id, "--json"]);
    assert!(
        options.contains("https://real.example") && options.contains(r#""api_token""#),
        "{options}"
    );
    assert!(!options.contains("token-for-b"), "{options}");
    assert_eq!(
        std::fs::read_to_string(b.join("CLAUDE.md")).unwrap(),
        "- Speak plainly.\n"
    );
    println!("plugin list on b: {:?}", plugins(&b));
    println!("mcp get ctx on b:\n{}", get(&b));
    println!("configure on b: {options}");
}
