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
