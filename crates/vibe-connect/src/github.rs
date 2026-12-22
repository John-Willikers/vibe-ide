//! GitHub, through the server's GitHub CLI (`gh`).
//!
//! There is no Vibe IDE OAuth App: `gh auth login --web` already runs
//! GitHub's device flow with gh's own app. We run it without a terminal,
//! pick the one-time code and URL out of its output, and wait for it to
//! exit. The token lands in gh's store, so the server's `gh` (and the
//! agents that use it) share the account, and `gh auth setup-git` makes
//! plain git over HTTPS use it too.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use crate::{Account, CResult, Connector, ConnectorError, DeviceCode, LoginFlow};

/// Scopes asked for on top of gh's defaults (`repo`, `read:org`, `gist`):
/// Actions workflows, and the profile for names and emails.
pub const EXTRA_SCOPES: &str = "workflow,read:user,user:email";
/// How long `gh auth login` may take to print its code.
const CODE_TIMEOUT: Duration = Duration::from_secs(20);
/// How often a waiting login checks for exit or cancel.
const POLL: Duration = Duration::from_millis(100);
/// Output lines kept for error messages.
const KEEP_LINES: usize = 20;

/// Finds a command on the server (`gh`, `git`).
pub type Resolve = Arc<dyn Fn(&str) -> Option<PathBuf> + Send + Sync>;

pub struct GitHub {
    resolve: Resolve,
    /// `PATH` for gh and git.
    path_env: Option<OsString>,
    /// Extra environment (tests point `GH_CONFIG_DIR` somewhere else).
    env: Vec<(String, String)>,
    /// (host, login) -> display name, asked once.
    names: Mutex<HashMap<(String, String), Option<String>>>,
}

impl GitHub {
    pub fn new(resolve: Resolve, path_env: Option<OsString>) -> Self {
        Self {
            resolve,
            path_env,
            env: Vec::new(),
            names: Mutex::new(HashMap::new()),
        }
    }

    /// Extra environment for every gh and git run.
    pub fn with_env(mut self, env: Vec<(String, String)>) -> Self {
        self.env = env;
        self
    }

    fn gh(&self) -> CResult<PathBuf> {
        (self.resolve)("gh").ok_or_else(|| ConnectorError::Unavailable(GH_MISSING.into()))
    }

    fn command(&self, program: PathBuf) -> Command {
        let mut cmd = Command::new(program);
        if let Some(p) = &self.path_env {
            cmd.env("PATH", p);
        }
        cmd.env("NO_COLOR", "1")
            .env("GH_NO_UPDATE_NOTIFIER", "1")
            .env("GH_PROMPT_DISABLED", "1")
            // Never open a browser on the server: the user opens the link.
            .env("GH_BROWSER", "true")
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::null());
        cmd
    }

    /// Run gh to completion: stdout on success, else its error text.
    fn run_gh(&self, args: &[&str]) -> CResult<String> {
        let out = self
            .command(self.gh()?)
            .args(args)
            .output()
            .map_err(|e| ConnectorError::Failed(format!("could not run gh: {e}")))?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        } else {
            Err(ConnectorError::Failed(error_text(
                &String::from_utf8_lossy(&out.stderr),
                &String::from_utf8_lossy(&out.stdout),
            )))
        }
    }

    fn name_of(&self, host: &str, login: &str) -> Option<String> {
        let key = (host.to_string(), login.to_string());
        if let Some(n) = self
            .names
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
        {
            return n.clone();
        }
        let name = self
            .run_gh(&["api", "user", "--hostname", host, "--jq", ".name // \"\""])
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        self.names
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, name.clone());
        name
    }
}

const GH_MISSING: &str = "The GitHub CLI (gh) is not installed on the server. Install it from https://cli.github.com (e.g. `sudo apt install gh`).";

impl Connector for GitHub {
    fn id(&self) -> &'static str {
        "github"
    }

    fn name(&self) -> &'static str {
        "GitHub"
    }

    fn default_host(&self) -> &'static str {
        "github.com"
    }

    fn available(&self) -> Result<(), String> {
        self.gh().map(|_| ()).map_err(|e| e.to_string())
    }

    fn accounts(&self) -> CResult<Vec<Account>> {
        let gh = self.gh()?;
        let out = self
            .command(gh)
            .args(["auth", "status", "--json", "hosts"])
            .output()
            .map_err(|e| ConnectorError::Failed(format!("could not run gh: {e}")))?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        let mut accounts = if out.status.success() || stdout.trim_start().starts_with('{') {
            parse_status_json(&stdout).map_err(ConnectorError::Failed)?
        } else {
            // Older gh without `--json`: read the human output instead.
            let text = self
                .command(self.gh()?)
                .args(["auth", "status"])
                .output()
                .map_err(|e| ConnectorError::Failed(format!("could not run gh: {e}")))?;
            parse_status_text(&format!(
                "{}\n{}",
                String::from_utf8_lossy(&text.stdout),
                String::from_utf8_lossy(&text.stderr)
            ))
        };
        for a in &mut accounts {
            a.name = self.name_of(&a.host, &a.login);
        }
        Ok(accounts)
    }

    fn start_login(&self, host: &str) -> CResult<Box<dyn LoginFlow>> {
        let mut child = self
            .command(self.gh()?)
            .args([
                "auth",
                "login",
                "--hostname",
                host,
                "--git-protocol",
                "https",
                "--web",
                "--scopes",
                EXTRA_SCOPES,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| ConnectorError::Failed(format!("could not run gh: {e}")))?;
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let (tx, rx) = mpsc::channel::<String>();
        for stream in [
            child
                .stdout
                .take()
                .map(|s| Box::new(s) as Box<dyn Read + Send>),
            child
                .stderr
                .take()
                .map(|s| Box::new(s) as Box<dyn Read + Send>),
        ]
        .into_iter()
        .flatten()
        {
            let (tx, lines) = (tx.clone(), Arc::clone(&lines));
            thread::spawn(move || {
                for line in BufReader::new(stream).lines() {
                    let Ok(line) = line else { break };
                    let mut l = lines.lock().unwrap_or_else(|e| e.into_inner());
                    l.push(line.clone());
                    if l.len() > KEEP_LINES {
                        l.remove(0);
                    }
                    drop(l);
                    let _ = tx.send(line);
                }
            });
        }
        drop(tx);
        let deadline = Instant::now() + CODE_TIMEOUT;
        let (mut user_code, mut uri) = (None, None);
        while user_code.is_none() {
            // Err: both streams closed (gh exited), or out of time.
            let Ok(line) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            else {
                break;
            };
            user_code = parse_code(&line);
            uri = uri.or_else(|| parse_uri(&line));
        }
        if user_code.is_some() && uri.is_none() {
            // The URL line follows the code; don't wait long for it.
            let until = Instant::now() + POLL * 10;
            while let Ok(line) = rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
                if let Some(u) = parse_uri(&line) {
                    uri = Some(u);
                    break;
                }
            }
        }
        let Some(user_code) = user_code else {
            let _ = child.kill();
            let _ = child.wait();
            let text = lines.lock().unwrap_or_else(|e| e.into_inner()).join("\n");
            return Err(ConnectorError::Failed(if text.trim().is_empty() {
                "gh did not print a login code".into()
            } else {
                format!("gh auth login failed: {}", error_text(&text, ""))
            }));
        };
        Ok(Box::new(GhLogin {
            code: DeviceCode {
                user_code,
                verification_uri: uri.unwrap_or_else(|| format!("https://{host}/login/device")),
            },
            child: Arc::new(Mutex::new(child)),
            cancelled: Arc::new(AtomicBool::new(false)),
            lines,
        }))
    }

    fn logout(&self, host: &str, login: &str) -> CResult<()> {
        self.run_gh(&["auth", "logout", "--hostname", host, "--user", login])
            .map(|_| ())
    }

    fn shared_with_git(&self, host: &str) -> bool {
        let Some(git) = (self.resolve)("git") else {
            return false;
        };
        let key = format!("credential.https://{host}.helper");
        self.command(git)
            .args(["config", "--global", "--get-all", &key])
            .output()
            .is_ok_and(|o| {
                o.status.success() && String::from_utf8_lossy(&o.stdout).contains("git-credential")
            })
    }

    fn share_with_git(&self, host: &str) -> CResult<()> {
        self.run_gh(&["auth", "setup-git", "--hostname", host])
            .map(|_| ())
    }
}

/// `gh auth login --web`, running.
struct GhLogin {
    code: DeviceCode,
    child: Arc<Mutex<Child>>,
    cancelled: Arc<AtomicBool>,
    lines: Arc<Mutex<Vec<String>>>,
}

impl LoginFlow for GhLogin {
    fn code(&self) -> &DeviceCode {
        &self.code
    }

    fn wait(&mut self) -> CResult<()> {
        loop {
            if self.cancelled.load(Ordering::SeqCst) {
                let mut c = self.child.lock().unwrap_or_else(|e| e.into_inner());
                let _ = c.kill();
                let _ = c.wait();
                return Err(ConnectorError::Failed("login cancelled".into()));
            }
            let status = self
                .child
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .try_wait()
                .map_err(|e| ConnectorError::Failed(format!("gh: {e}")))?;
            if let Some(status) = status {
                // Let the readers catch the last lines.
                thread::sleep(POLL);
                if status.success() {
                    return Ok(());
                }
                let text = self
                    .lines
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .join("\n");
                return Err(ConnectorError::Failed(format!(
                    "GitHub login failed: {}",
                    error_text(&text, "")
                )));
            }
            thread::sleep(POLL);
        }
    }

    fn canceller(&self) -> Box<dyn Fn() + Send + Sync> {
        let (cancelled, child) = (Arc::clone(&self.cancelled), Arc::clone(&self.child));
        Box::new(move || {
            cancelled.store(true, Ordering::SeqCst);
            let _ = child.lock().unwrap_or_else(|e| e.into_inner()).kill();
        })
    }
}

/// The one-time code in a line of `gh auth login --web`, in either form:
/// `! First copy your one-time code: 8767-1309`, or, from a gh that could
/// put it on the clipboard (a desktop, e.g. Windows local mode),
/// `! One-time code (8767-1309) copied to clipboard`.
pub fn parse_code(line: &str) -> Option<String> {
    let lower = line.to_ascii_lowercase();
    let at = lower.find("one-time code")? + "one-time code".len();
    let code = line[at..]
        .trim_start_matches(|c: char| c == ':' || c == '(' || c.is_whitespace())
        .split(|c: char| c.is_whitespace() || c == ')')
        .next()?;
    let code = code.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-');
    // A code is letters/digits around a dash (`8767-1309`), never a word.
    (code.contains('-') && code.len() >= 5).then(|| code.to_string())
}

/// The `https://…/login/device` URL in a line.
pub fn parse_uri(line: &str) -> Option<String> {
    line.split_whitespace()
        .find(|w| w.starts_with("https://") && w.contains("/login/device"))
        .map(|w| w.trim_end_matches(['.', ',', ')']).to_string())
}

/// Logged-in accounts from `gh auth status --json hosts`.
pub fn parse_status_json(json: &str) -> Result<Vec<Account>, String> {
    #[derive(serde::Deserialize)]
    struct Status {
        hosts: HashMap<String, Vec<Entry>>,
    }
    #[derive(serde::Deserialize)]
    struct Entry {
        state: String,
        #[serde(default)]
        active: bool,
        host: String,
        login: String,
        #[serde(default)]
        scopes: String,
    }
    let s: Status = serde_json::from_str(json.trim())
        .map_err(|e| format!("could not read `gh auth status`: {e}"))?;
    let mut out: Vec<Account> = s
        .hosts
        .into_values()
        .flatten()
        .filter(|e| e.state == "success" && e.active)
        .map(|e| Account {
            host: e.host,
            login: e.login,
            name: None,
            scopes: split_scopes(&e.scopes),
        })
        .collect();
    out.sort_by(|a, b| a.host.cmp(&b.host));
    Ok(out)
}

/// Logged-in accounts from older gh's human `gh auth status` output.
pub fn parse_status_text(text: &str) -> Vec<Account> {
    let mut out: Vec<Account> = Vec::new();
    for line in text.lines() {
        let l = line.trim().trim_start_matches(['✓', '-', ' ']);
        // "Logged in to github.com account octo (keyring)" (newer) or
        // "Logged in to github.com as octo (...)" (older).
        if let Some(rest) = l.strip_prefix("Logged in to ") {
            let mut words = rest.split_whitespace();
            let host = words.next().unwrap_or_default().to_string();
            let login = match words.next() {
                Some("account") | Some("as") => words.next().unwrap_or_default().to_string(),
                _ => continue,
            };
            out.push(Account {
                host,
                login,
                name: None,
                scopes: Vec::new(),
            });
        } else if let Some(scopes) = l.strip_prefix("Token scopes:")
            && let Some(last) = out.last_mut()
        {
            last.scopes = split_scopes(scopes);
        }
    }
    out
}

fn split_scopes(s: &str) -> Vec<String> {
    s.split(',')
        .map(|x| x.trim().trim_matches('\'').to_string())
        .filter(|x| !x.is_empty() && x != "none")
        .collect()
}

/// The useful part of gh's output for an error message.
fn error_text(stderr: &str, stdout: &str) -> String {
    let text = if stderr.trim().is_empty() {
        stdout
    } else {
        stderr
    };
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| {
            !l.is_empty()
                && !l.to_ascii_lowercase().contains("one-time code")
                && !l.contains("login/device")
        })
        .collect();
    if lines.is_empty() {
        return "gh exited with an error".into();
    }
    lines[lines.len().saturating_sub(3)..].join(" ")
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use vibe_proto::ConnectorState;

    use super::*;
    use crate::Hub;

    #[test]
    fn parses_the_device_code_and_url() {
        assert_eq!(
            parse_code("! First copy your one-time code: 9AAC-4209").as_deref(),
            Some("9AAC-4209")
        );
        assert_eq!(
            parse_code("! One-time code (B1C2-D3E4) copied to clipboard").as_deref(),
            Some("B1C2-D3E4")
        );
        assert_eq!(
            parse_code("! First copy your one-time code: 9AAC-4209\r").as_deref(),
            Some("9AAC-4209")
        );
        assert_eq!(parse_code("nothing here"), None);
        assert_eq!(
            parse_code("Waiting for the one-time code to be entered..."),
            None
        );
        assert_eq!(
            parse_uri(
                "Open this URL to continue in your web browser: https://github.com/login/device"
            )
            .as_deref(),
            Some("https://github.com/login/device")
        );
        assert_eq!(
            parse_uri(
                "Press Enter to open https://ghe.example.com/login/device in your browser..."
            )
            .as_deref(),
            Some("https://ghe.example.com/login/device")
        );
    }

    #[test]
    fn parses_status_json() {
        let json = r#"{"hosts":{"github.com":[
            {"state":"success","active":true,"host":"github.com","login":"octo",
             "tokenSource":"/x","scopes":"gist, read:org, repo, workflow","gitProtocol":"https"},
            {"state":"success","active":false,"host":"github.com","login":"other","scopes":""}],
          "ghe.example.com":[{"state":"error","active":true,"host":"ghe.example.com","login":"x","error":"bad token"}]}}"#;
        let a = parse_status_json(json).unwrap();
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].login, "octo");
        assert_eq!(a[0].scopes, ["gist", "read:org", "repo", "workflow"]);
        assert_eq!(parse_status_json(r#"{"hosts":{}}"#).unwrap(), vec![]);
    }

    #[test]
    fn parses_old_status_text() {
        let text = "github.com\n  ✓ Logged in to github.com account octo (keyring)\n  - Active account: true\n  - Token scopes: 'gist', 'read:org', 'repo'\n";
        let a = parse_status_text(text);
        assert_eq!(a.len(), 1);
        assert_eq!(
            (a[0].host.as_str(), a[0].login.as_str()),
            ("github.com", "octo")
        );
        assert_eq!(a[0].scopes, ["gist", "read:org", "repo"]);
        let older =
            "github.com\n  ✓ Logged in to github.com as octo (/home/u/.config/gh/hosts.yml)\n";
        assert_eq!(parse_status_text(older)[0].login, "octo");
    }

    /// A fake `gh` that logs in when the file `approve` appears in its
    /// state dir, and records git setup.
    fn fake_gh(dir: &Path) -> PathBuf {
        let state = dir.join("state");
        fs::create_dir_all(&state).unwrap();
        let gh = dir.join("gh");
        let script = format!(
            r#"#!/bin/sh
S="{state}"
case "$1 $2" in
  "auth status")
    if [ -f "$S/token" ]; then
      echo '{{"hosts":{{"github.com":[{{"state":"success","active":true,"host":"github.com","login":"octo","scopes":"repo, workflow"}}]}}}}'
    else
      echo '{{"hosts":{{}}}}'
    fi ;;
  "auth login")
    echo
    echo "! First copy your one-time code: ABCD-1234"
    echo "Open this URL to continue in your web browser: https://github.com/login/device" >&2
    while [ ! -f "$S/approve" ] && [ ! -f "$S/deny" ]; do sleep 0.05; done
    if [ -f "$S/deny" ]; then echo "error: access denied" >&2; exit 1; fi
    touch "$S/token"; echo "✓ Logged in as octo" >&2 ;;
  "auth setup-git") touch "$S/git" ;;
  "auth logout") rm -f "$S/token" ;;
  "api user") echo "Octo Cat" ;;
  *) echo "unexpected: $*" >&2; exit 2 ;;
esac
"#,
            state = state.display()
        );
        crate::write_script(&gh, &script);
        gh
    }

    fn connector(gh: PathBuf) -> Arc<GitHub> {
        Arc::new(GitHub::new(
            Arc::new(move |cmd: &str| (cmd == "gh").then(|| gh.clone())),
            None,
        ))
    }

    #[test]
    fn device_login_through_a_fake_gh() {
        let dir = tempfile::tempdir().unwrap();
        let gh = connector(fake_gh(dir.path()));
        assert!(gh.available().is_ok());
        assert!(gh.accounts().unwrap().is_empty());

        let hub = Hub::new(vec![gh.clone() as Arc<dyn Connector>]);
        let (tx, rx) = mpsc::channel();
        hub.set_on_change(move || {
            let _ = tx.send(());
        });
        hub.login("github", None).unwrap();
        assert_eq!(
            hub.statuses()[0].state,
            ConnectorState::LoggingIn {
                user_code: "ABCD-1234".into(),
                verification_uri: "https://github.com/login/device".into(),
            }
        );
        fs::write(dir.path().join("state/approve"), "").unwrap();
        rx.recv_timeout(Duration::from_secs(10)).unwrap();
        let s = &hub.statuses()[0];
        assert_eq!(s.state, ConnectorState::LoggedIn, "{s:?}");
        let account = s.account.as_ref().unwrap();
        assert_eq!(account.login, "octo");
        assert_eq!(account.name.as_deref(), Some("Octo Cat"));
        assert!(dir.path().join("state/git").exists(), "setup-git ran");

        hub.logout("github", "github.com").unwrap();
        assert_eq!(hub.statuses()[0].state, ConnectorState::LoggedOut);
    }

    #[test]
    fn denied_and_cancelled_logins() {
        let dir = tempfile::tempdir().unwrap();
        let gh = connector(fake_gh(dir.path()));
        let hub = Hub::new(vec![gh as Arc<dyn Connector>]);
        let (tx, rx) = mpsc::channel();
        hub.set_on_change(move || {
            let _ = tx.send(());
        });
        hub.login("github", None).unwrap();
        fs::write(dir.path().join("state/deny"), "").unwrap();
        rx.recv_timeout(Duration::from_secs(10)).unwrap();
        let s = &hub.statuses()[0];
        assert_eq!(s.state, ConnectorState::LoggedOut);
        assert!(
            s.error.as_deref().unwrap().contains("access denied"),
            "{s:?}"
        );

        fs::remove_file(dir.path().join("state/deny")).unwrap();
        hub.login("github", None).unwrap();
        assert_eq!(hub.statuses()[0].error, None);
        hub.cancel("github", "github.com");
        assert_eq!(hub.statuses()[0].state, ConnectorState::LoggedOut);
    }

    #[test]
    fn missing_gh_is_unavailable() {
        let gh = GitHub::new(Arc::new(|_: &str| None), None);
        let err = gh.available().unwrap_err();
        assert!(err.contains("not installed"));
        let hub = Hub::new(vec![Arc::new(gh) as Arc<dyn Connector>]);
        let s = &hub.statuses()[0];
        assert!(!s.available);
        assert!(hub.login("github", None).is_err());
    }
}
