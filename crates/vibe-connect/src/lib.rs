//! Connectors: the daemon's accounts on git hosting providers.
//!
//! A [`Connector`] is one provider (GitHub today; GitLab, Gitea... later).
//! It reports the accounts logged in on the server, runs a **device-flow
//! login** (the user enters a short code on the provider's site, so it
//! works with the GUI on another machine and no callback URL), logs out,
//! and shares the login with the server's git. The [`Hub`] holds every
//! connector, runs logins in the background and reports changes through
//! one callback, as [`vibe_proto::ConnectorStatus`] lists.
//!
//! Tokens stay on the server, in the provider tool's own store (`gh`'s for
//! GitHub); clients only ever see accounts.
//!
//! The provider features built on accounts (repos, pull requests, CI runs)
//! are declared on the trait with [`Unsupported`](ConnectorError::Unsupported)
//! defaults, so each provider fills them in as they're built.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;

use vibe_proto::{ConnectorAccount, ConnectorState, ConnectorStatus};

pub mod actions;
pub mod github;
pub mod issues;

/// A device-flow login waiting for the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceCode {
    pub user_code: String,
    pub verification_uri: String,
}

/// A logged-in account on one host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub host: String,
    pub login: String,
    pub name: Option<String>,
    pub scopes: Vec<String>,
}

impl Account {
    fn to_proto(&self) -> ConnectorAccount {
        ConnectorAccount {
            login: self.login.clone(),
            name: self.name.clone(),
            scopes: self.scopes.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectorError {
    /// The provider (or this server) can't do that (yet).
    Unsupported,
    /// The provider's tool is missing or not logged in.
    Unavailable(String),
    /// It ran and failed.
    Failed(String),
}

impl std::fmt::Display for ConnectorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConnectorError::Unsupported => f.write_str("not supported for this provider yet"),
            ConnectorError::Unavailable(m) | ConnectorError::Failed(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for ConnectorError {}

pub type CResult<T> = Result<T, ConnectorError>;

/// A repository, for browsing and cloning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoSummary {
    /// `owner/name`.
    pub full_name: String,
    pub description: Option<String>,
    pub private: bool,
    /// HTTPS clone URL.
    pub clone_url: String,
    pub default_branch: String,
}

/// What to create with [`Connector::create_repo`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewRepo {
    /// The user's login or an organization.
    pub owner: String,
    pub name: String,
    pub description: String,
    pub private: bool,
    /// Start with a README (so it can be cloned right away).
    pub with_readme: bool,
}

/// A pull / merge request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequestSummary {
    pub number: u64,
    pub title: String,
    pub url: String,
    /// `open`, `closed`, `merged`.
    pub state: String,
}

/// One CI run (a GitHub Actions workflow run, a GitLab pipeline).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CiRun {
    pub id: u64,
    pub name: String,
    /// `queued`, `in_progress`, `completed`...
    pub status: String,
    /// `success`, `failure`, `cancelled`... once completed.
    pub conclusion: Option<String>,
    pub url: String,
    pub head_sha: String,
}

/// One git hosting provider.
///
/// Calls may block (they run the provider's CLI or call its API): call
/// them off async threads.
pub trait Connector: Send + Sync {
    /// Stable id: `github`.
    fn id(&self) -> &'static str;
    /// `GitHub`.
    fn name(&self) -> &'static str;
    /// `github.com`.
    fn default_host(&self) -> &'static str;
    /// `Err(why)` when it can't work on this server (tool missing).
    fn available(&self) -> Result<(), String>;
    /// Accounts logged in on the server, any host.
    fn accounts(&self) -> CResult<Vec<Account>>;
    /// Start a device-flow login on `host`. Returns once the code to enter
    /// is known.
    fn start_login(&self, host: &str) -> CResult<Box<dyn LoginFlow>>;
    fn logout(&self, host: &str, login: &str) -> CResult<()>;
    /// git on the server authenticates to `host` with this login.
    fn shared_with_git(&self, host: &str) -> bool;
    fn share_with_git(&self, host: &str) -> CResult<()>;

    // ---- Provider features (Milestone C), unsupported until built. ----

    /// Repositories the account can see (its own and its organizations').
    fn list_repos(&self, _host: &str) -> CResult<Vec<RepoSummary>> {
        Err(ConnectorError::Unsupported)
    }
    fn create_repo(&self, _host: &str, _repo: &NewRepo) -> CResult<RepoSummary> {
        Err(ConnectorError::Unsupported)
    }
    /// The open (or last) pull request whose head is `branch` of `repo`
    /// (`owner/name`).
    fn pull_request_for_branch(
        &self,
        _host: &str,
        _repo: &str,
        _branch: &str,
    ) -> CResult<Option<PullRequestSummary>> {
        Err(ConnectorError::Unsupported)
    }
    /// CI runs for `branch` of `repo`, newest first.
    fn ci_runs_for_branch(&self, _host: &str, _repo: &str, _branch: &str) -> CResult<Vec<CiRun>> {
        Err(ConnectorError::Unsupported)
    }
    /// The tail of a run's failed logs.
    fn ci_run_log(&self, _host: &str, _repo: &str, _run: u64) -> CResult<String> {
        Err(ConnectorError::Unsupported)
    }
    fn ci_rerun_failed(&self, _host: &str, _repo: &str, _run: u64) -> CResult<()> {
        Err(ConnectorError::Unsupported)
    }
}

/// A device-flow login in progress.
pub trait LoginFlow: Send {
    fn code(&self) -> &DeviceCode;
    /// Block until the user approved (`Ok`), denied, the code expired or
    /// [`cancel`](Self::cancel) was called.
    fn wait(&mut self) -> CResult<()>;
    /// Make `wait` return early. Callable from another thread through
    /// [`canceller`](Self::canceller).
    fn canceller(&self) -> Box<dyn Fn() + Send + Sync>;
}

type OnChange = Arc<dyn Fn() + Send + Sync>;

/// A login waiting for the user.
struct Pending {
    code: DeviceCode,
    cancel: Box<dyn Fn() + Send + Sync>,
    /// Bumped per login, so a cancelled login's late result is ignored.
    generation: u64,
}

#[derive(Default)]
struct HubState {
    /// (provider, host) -> the login in progress.
    pending: BTreeMap<(String, String), Pending>,
    /// (provider, host) -> why the last login/logout failed.
    errors: BTreeMap<(String, String), String>,
    generation: u64,
}

/// Every connector, and the logins in progress.
pub struct Hub {
    connectors: Vec<Arc<dyn Connector>>,
    state: Mutex<HubState>,
    on_change: Mutex<Option<OnChange>>,
}

impl Hub {
    pub fn new(connectors: Vec<Arc<dyn Connector>>) -> Arc<Self> {
        Arc::new(Self {
            connectors,
            state: Mutex::new(HubState::default()),
            on_change: Mutex::new(None),
        })
    }

    /// Called (on some thread) whenever a status may have changed.
    pub fn set_on_change(&self, f: impl Fn() + Send + Sync + 'static) {
        *lock(&self.on_change) = Some(Arc::new(f));
    }

    pub fn connector(&self, provider: &str) -> Option<Arc<dyn Connector>> {
        self.connectors.iter().find(|c| c.id() == provider).cloned()
    }

    /// One status per (provider, host): each provider's default host,
    /// plus every other host with an account or a login in progress.
    pub fn statuses(&self) -> Vec<ConnectorStatus> {
        let mut out = Vec::new();
        for c in &self.connectors {
            let available = c.available();
            let (accounts, list_error) = match &available {
                Ok(()) => match c.accounts() {
                    Ok(a) => (a, None),
                    Err(e) => (Vec::new(), Some(e.to_string())),
                },
                Err(_) => (Vec::new(), None),
            };
            let st = lock(&self.state);
            let mut hosts: Vec<String> = vec![c.default_host().to_string()];
            for h in accounts.iter().map(|a| a.host.clone()).chain(
                st.pending
                    .keys()
                    .chain(st.errors.keys())
                    .filter(|(p, _)| p == c.id())
                    .map(|(_, h)| h.clone()),
            ) {
                if !hosts.contains(&h) {
                    hosts.push(h);
                }
            }
            for host in hosts {
                let key = (c.id().to_string(), host.clone());
                let account = accounts.iter().find(|a| a.host == host);
                let state = if let Some(p) = st.pending.get(&key) {
                    ConnectorState::LoggingIn {
                        user_code: p.code.user_code.clone(),
                        verification_uri: p.code.verification_uri.clone(),
                    }
                } else if account.is_some() {
                    ConnectorState::LoggedIn
                } else {
                    ConnectorState::LoggedOut
                };
                out.push(ConnectorStatus {
                    provider: c.id().to_string(),
                    provider_name: c.name().to_string(),
                    host: host.clone(),
                    available: available.is_ok(),
                    reason: available.clone().err(),
                    state,
                    account: account.map(Account::to_proto),
                    shared_with_git: account.is_some() && c.shared_with_git(&host),
                    error: st.errors.get(&key).cloned().or_else(|| list_error.clone()),
                });
            }
        }
        out
    }

    /// Start a login; returns once its code is known. A login already
    /// waiting on that host is replaced.
    pub fn login(self: &Arc<Self>, provider: &str, host: Option<&str>) -> CResult<()> {
        let c = self
            .connector(provider)
            .ok_or_else(|| ConnectorError::Failed(format!("unknown provider {provider:?}")))?;
        c.available().map_err(ConnectorError::Unavailable)?;
        let host = host
            .map(str::trim)
            .filter(|h| !h.is_empty())
            .unwrap_or(c.default_host())
            .to_string();
        let key = (provider.to_string(), host.clone());
        self.cancel(provider, &host);
        let mut flow = match c.start_login(&host) {
            Ok(f) => f,
            Err(e) => {
                lock(&self.state).errors.insert(key, e.to_string());
                return Err(e);
            }
        };
        let generation = {
            let mut st = lock(&self.state);
            st.generation += 1;
            let generation = st.generation;
            st.errors.remove(&key);
            st.pending.insert(
                key.clone(),
                Pending {
                    code: flow.code().clone(),
                    cancel: flow.canceller(),
                    generation,
                },
            );
            generation
        };
        let hub = Arc::clone(self);
        thread::Builder::new()
            .name("vibed-login".into())
            .spawn(move || {
                let result = flow.wait();
                let finished = {
                    let mut st = lock(&hub.state);
                    if st.pending.get(&key).map(|p| p.generation) == Some(generation) {
                        st.pending.remove(&key);
                        if let Err(e) = &result {
                            st.errors.insert(key.clone(), e.to_string());
                        }
                        true
                    } else {
                        false // cancelled or replaced: its outcome no longer matters
                    }
                };
                if finished && result.is_ok() {
                    // Agents and plain git push with the new login too.
                    if let Err(e) = c.share_with_git(&key.1) {
                        lock(&hub.state)
                            .errors
                            .insert(key.clone(), format!("logged in, but git setup failed: {e}"));
                    }
                }
                if finished {
                    hub.changed();
                }
            })
            .map_err(|e| ConnectorError::Failed(format!("login thread: {e}")))?;
        Ok(())
    }

    /// Give up the login waiting on `host` (if any).
    pub fn cancel(&self, provider: &str, host: &str) {
        let pending = lock(&self.state)
            .pending
            .remove(&(provider.to_string(), host.to_string()));
        if let Some(p) = pending {
            (p.cancel)();
        }
    }

    pub fn logout(&self, provider: &str, host: &str) -> CResult<()> {
        let c = self
            .connector(provider)
            .ok_or_else(|| ConnectorError::Failed(format!("unknown provider {provider:?}")))?;
        self.cancel(provider, host);
        let key = (provider.to_string(), host.to_string());
        let login = c
            .accounts()?
            .into_iter()
            .find(|a| a.host == host)
            .map(|a| a.login);
        let result = match login {
            Some(login) => c.logout(host, &login),
            None => Ok(()),
        };
        let mut st = lock(&self.state);
        match &result {
            Ok(()) => st.errors.remove(&key),
            Err(e) => st.errors.insert(key, e.to_string()),
        };
        result
    }

    pub fn share_with_git(&self, provider: &str, host: &str) -> CResult<()> {
        let c = self
            .connector(provider)
            .ok_or_else(|| ConnectorError::Failed(format!("unknown provider {provider:?}")))?;
        c.share_with_git(host)
    }

    fn changed(&self) {
        let cb = lock(&self.on_change).clone();
        if let Some(cb) = cb {
            cb();
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Write an executable `#!/bin/sh` script for the tests to run in place of
/// a real program, and return once it can be exec'd. Another test's fork
/// may still hold the script open for writing for a moment, and exec fails
/// with `ETXTBSY` until it lets go; once our write handle is closed no new
/// writer can appear, so one successful exec settles it. The probe run
/// exits before the script's own lines (`VIBE_PROBE`), so its logs stay
/// clean.
#[cfg(test)]
pub(crate) fn write_script(path: &std::path::Path, script: &str) {
    use std::os::unix::fs::PermissionsExt as _;
    let body = script
        .strip_prefix("#!/bin/sh\n")
        .expect("a #!/bin/sh script");
    std::fs::write(
        path,
        format!("#!/bin/sh\n[ -n \"$VIBE_PROBE\" ] && exit 0\n{body}"),
    )
    .unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    for _ in 0..200 {
        match std::process::Command::new(path)
            .env("VIBE_PROBE", "1")
            .status()
        {
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                thread::sleep(std::time::Duration::from_millis(10));
            }
            r => {
                r.unwrap();
                return;
            }
        }
    }
    panic!("{} stayed busy", path.display());
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;

    /// A provider whose logins finish when told to.
    struct Fake {
        logged_in: Arc<Mutex<Vec<Account>>>,
        approve: Arc<Mutex<Option<mpsc::Receiver<bool>>>>,
        shared: AtomicBool,
        logins: AtomicUsize,
    }

    struct FakeFlow {
        code: DeviceCode,
        rx: mpsc::Receiver<bool>,
        cancelled: Arc<AtomicBool>,
        accounts: Arc<Mutex<Vec<Account>>>,
        host: String,
    }

    impl LoginFlow for FakeFlow {
        fn code(&self) -> &DeviceCode {
            &self.code
        }
        fn wait(&mut self) -> CResult<()> {
            loop {
                if self.cancelled.load(Ordering::SeqCst) {
                    return Err(ConnectorError::Failed("cancelled".into()));
                }
                match self.rx.recv_timeout(Duration::from_millis(10)) {
                    Ok(true) => {
                        self.accounts.lock().unwrap().push(Account {
                            host: self.host.clone(),
                            login: "octo".into(),
                            name: None,
                            scopes: vec!["repo".into()],
                        });
                        return Ok(());
                    }
                    Ok(false) => return Err(ConnectorError::Failed("denied".into())),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(_) => return Err(ConnectorError::Failed("gone".into())),
                }
            }
        }
        fn canceller(&self) -> Box<dyn Fn() + Send + Sync> {
            let c = Arc::clone(&self.cancelled);
            Box::new(move || c.store(true, Ordering::SeqCst))
        }
    }

    impl Connector for Fake {
        fn id(&self) -> &'static str {
            "fake"
        }
        fn name(&self) -> &'static str {
            "Fake"
        }
        fn default_host(&self) -> &'static str {
            "fake.dev"
        }
        fn available(&self) -> Result<(), String> {
            Ok(())
        }
        fn accounts(&self) -> CResult<Vec<Account>> {
            Ok(self.logged_in.lock().unwrap().clone())
        }
        fn start_login(&self, host: &str) -> CResult<Box<dyn LoginFlow>> {
            let n = self.logins.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(FakeFlow {
                code: DeviceCode {
                    user_code: format!("CODE-{n}"),
                    verification_uri: format!("https://{host}/device"),
                },
                rx: self.approve.lock().unwrap().take().unwrap(),
                cancelled: Arc::new(AtomicBool::new(false)),
                accounts: Arc::clone(&self.logged_in),
                host: host.to_string(),
            }))
        }
        fn logout(&self, host: &str, _login: &str) -> CResult<()> {
            self.logged_in.lock().unwrap().retain(|a| a.host != host);
            Ok(())
        }
        fn shared_with_git(&self, _host: &str) -> bool {
            self.shared.load(Ordering::SeqCst)
        }
        fn share_with_git(&self, _host: &str) -> CResult<()> {
            self.shared.store(true, Ordering::SeqCst);
            Ok(())
        }
    }

    fn hub() -> (Arc<Hub>, Arc<Fake>, mpsc::Receiver<()>) {
        let fake = Arc::new(Fake {
            logged_in: Arc::default(),
            approve: Arc::default(),
            shared: AtomicBool::new(false),
            logins: AtomicUsize::new(0),
        });
        let hub = Hub::new(vec![fake.clone() as Arc<dyn Connector>]);
        let (tx, rx) = mpsc::channel();
        hub.set_on_change(move || {
            let _ = tx.send(());
        });
        (hub, fake, rx)
    }

    fn arm(fake: &Fake) -> mpsc::Sender<bool> {
        let (tx, rx) = mpsc::channel();
        *fake.approve.lock().unwrap() = Some(rx);
        tx
    }

    #[test]
    fn default_host_shows_logged_out() {
        let (hub, _, _) = hub();
        let s = hub.statuses();
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].host, "fake.dev");
        assert_eq!(s[0].state, ConnectorState::LoggedOut);
        assert!(s[0].available);
    }

    #[test]
    fn approved_login_shows_the_code_then_the_account_and_shares_with_git() {
        let (hub, fake, changes) = hub();
        let approve = arm(&fake);
        hub.login("fake", None).unwrap();
        assert_eq!(
            hub.statuses()[0].state,
            ConnectorState::LoggingIn {
                user_code: "CODE-0".into(),
                verification_uri: "https://fake.dev/device".into()
            }
        );
        approve.send(true).unwrap();
        changes.recv_timeout(Duration::from_secs(5)).unwrap();
        let s = &hub.statuses()[0];
        assert_eq!(s.state, ConnectorState::LoggedIn);
        assert_eq!(s.account.as_ref().unwrap().login, "octo");
        assert!(s.shared_with_git);
        assert_eq!(s.error, None);

        hub.logout("fake", "fake.dev").unwrap();
        assert_eq!(hub.statuses()[0].state, ConnectorState::LoggedOut);
    }

    #[test]
    fn denied_login_reports_the_error() {
        let (hub, fake, changes) = hub();
        let approve = arm(&fake);
        hub.login("fake", None).unwrap();
        approve.send(false).unwrap();
        changes.recv_timeout(Duration::from_secs(5)).unwrap();
        let s = &hub.statuses()[0];
        assert_eq!(s.state, ConnectorState::LoggedOut);
        assert_eq!(s.error.as_deref(), Some("denied"));
    }

    #[test]
    fn cancelled_login_is_quiet_and_other_hosts_are_listed() {
        let (hub, fake, changes) = hub();
        let _approve = arm(&fake);
        hub.login("fake", Some("git.example.com")).unwrap();
        let s = hub.statuses();
        assert_eq!(s.len(), 2);
        assert!(matches!(s[1].state, ConnectorState::LoggingIn { .. }));
        hub.cancel("fake", "git.example.com");
        assert!(
            changes.recv_timeout(Duration::from_millis(300)).is_err(),
            "a cancelled login reports nothing"
        );
        assert_eq!(hub.statuses().len(), 1);
    }

    #[test]
    fn unknown_provider_is_an_error() {
        let (hub, _, _) = hub();
        assert!(hub.login("nope", None).is_err());
    }
}
