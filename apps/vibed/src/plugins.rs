//! Installed plugins and the projects' `.vibe/plugins.toml`, for Settings →
//! Plugins: `ListPlugins`, `InstallPlugin`, `UpdatePlugin`, `RemovePlugin`
//! and `SetProjectPlugins`, each followed by a `PluginsChanged` push.
//!
//! Plugins live on the daemon host, where the tools and the agents run:
//! `<state_dir>/plugins/<name>/` (see `docs/plugins.md`). An install
//! fetches the source (a git clone, or a copy of a local folder) into a
//! dot-folder next to them (which [`PluginSet::scan`] skips), checks it with
//! [`Plugin::load`], and only then renames it into place, so a bad source or
//! a failed update never touches the installed copy. Where a plugin came
//! from is kept in its [`SOURCE_FILE`]; an update fetches from there again
//! (a fresh shallow clone rather than a `git pull`: it works the same for a
//! plugin in a subfolder of a repository, and for a force-pushed branch).
//! The `.git` folder isn't kept: the installed plugin is plain files.
//! Symlinks in a cloned repository are left out (a link to `/` or
//! `~/.ssh` must not copy host files in), and a subfolder that resolves
//! outside the clone is refused; a local folder's links are followed (it
//! is the user's own). `.vibe/plugins.toml` is only rewritten when it
//! reads: a broken hand-edited one is left for the user to fix.
//!
//! Nothing here runs plugin code; `git` is the only program run.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use vibe_git::{CliGit, GitBackend};
use vibe_plugin::{Pin, Plugin, PluginError, PluginSet};
use vibe_proto::{
    ErrorCode, PluginInfo, PluginList, PluginsCommit, ProjectPlugins, WroteRunProfile,
};

use crate::server::{Push, State};

/// A failed plugin request, for `ServerMsg::Error`.
pub(crate) type PluginsError = (ErrorCode, String);

/// The plugins folder under the state dir.
pub(crate) const PLUGINS_DIR: &str = "plugins";

/// Where an installed plugin came from, in its folder.
pub(crate) const SOURCE_FILE: &str = ".vibe-source";

/// A clone of a plugin repository.
const GIT_TIMEOUT: Duration = Duration::from_secs(300);

/// Folder copies stop this deep (a symlink loop, or not a plugin).
const MAX_DEPTH: usize = 32;

/// One change at a time: two installs of the same plugin must not race to
/// rename into place.
static CHANGES: Mutex<()> = Mutex::new(());

/// `<state_dir>/plugins`.
pub(crate) fn plugins_dir(state: &State) -> PathBuf {
    state.config.state_dir.join(PLUGINS_DIR)
}

/// What [`SOURCE_FILE`] holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SourceRecord {
    /// The source as the user gave it.
    pub source: String,
    /// The commit installed, for a git source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
}

/// Read a plugin folder's [`SOURCE_FILE`] (`None`: missing or unreadable,
/// i.e. copied in by hand).
pub(crate) fn read_source(dir: &Path) -> Option<SourceRecord> {
    let text = std::fs::read_to_string(dir.join(SOURCE_FILE)).ok()?;
    toml::from_str(&text).ok()
}

fn write_source(dir: &Path, rec: &SourceRecord) -> std::io::Result<()> {
    let text = toml::to_string(rec).map_err(std::io::Error::other)?;
    std::fs::write(
        dir.join(SOURCE_FILE),
        format!("# Where Vibe IDE installed this plugin from (used by Update).\n{text}"),
    )
}

/// An install source, parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Source {
    /// A folder on the daemon host, copied.
    Folder(PathBuf),
    /// A git repository, cloned. `subdir`: the plugin's folder in it.
    Git {
        url: String,
        reference: Option<String>,
        subdir: Option<String>,
    },
}

/// Parse an install source: a GitHub `…/tree/<ref>/<path>` link, a git URL
/// with an optional `#<ref>` or `#<ref>:<subfolder>`, or an absolute folder
/// path on this host (`~/` allowed).
pub(crate) fn parse_source(source: &str) -> Result<Source, String> {
    let s = source.trim();
    if s.is_empty() {
        return Err("give a git URL or a folder on the server".into());
    }
    let path = match s.strip_prefix("~/").or_else(|| s.strip_prefix("~\\")) {
        Some(rest) => match crate::platform::home_dir() {
            Some(home) => home.join(rest),
            None => return Err("no home folder to expand ~ in".into()),
        },
        None => PathBuf::from(s),
    };
    // An existing folder first: its name may well contain '#' or '@'.
    if path.is_absolute() && path.is_dir() {
        return Ok(Source::Folder(path));
    }
    if let Some(src) = github_tree(s) {
        return src;
    }
    if let Some((url, frag)) = s.split_once('#') {
        if url.is_empty() {
            return Err(format!("{s:?}: nothing before the '#'"));
        }
        let (reference, subdir) = match frag.split_once(':') {
            Some((r, d)) => (r, Some(d)),
            None => (frag, None),
        };
        let reference = match reference {
            "" => None,
            r => Some(check_ref(r)?),
        };
        let subdir = match subdir.map(|d| d.trim_matches('/')) {
            Some("") | None => None,
            Some(d) => Some(check_subdir(d)?),
        };
        return Ok(Source::Git {
            url: url.to_string(),
            reference,
            subdir,
        });
    }
    if looks_like_git_url(s) {
        return Ok(Source::Git {
            url: s.to_string(),
            reference: None,
            subdir: None,
        });
    }
    if !path.is_absolute() {
        return Err(format!(
            "{s:?} is neither a git URL nor an absolute folder path on the server"
        ));
    }
    if !path.is_dir() {
        return Err(format!("{} is not a folder on the server", path.display()));
    }
    Ok(Source::Folder(path))
}

fn looks_like_git_url(s: &str) -> bool {
    s.contains("://")
        || s.ends_with(".git")
        || (s.contains('@') && s.contains(':') && !s.contains('\\'))
}

/// `https://github.com/<owner>/<repo>/tree/<ref>[/<path>]` (a plugin's
/// homepage link). The ref is taken to be one path segment. `None`: not
/// such a link; an error for a bad ref or folder.
fn github_tree(s: &str) -> Option<Result<Source, String>> {
    let rest = s
        .strip_prefix("https://github.com/")
        .or_else(|| s.strip_prefix("http://github.com/"))?;
    let mut parts = rest.trim_end_matches('/').splitn(5, '/');
    let (owner, repo, tree, reference) =
        (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    if tree != "tree" || owner.is_empty() || repo.is_empty() || reference.is_empty() {
        return None;
    }
    let repo = repo.trim_end_matches(".git");
    Some((|| {
        let reference = check_ref(reference)?;
        let subdir = parts.next().map(check_subdir).transpose()?;
        Ok(Source::Git {
            url: format!("https://github.com/{owner}/{repo}.git"),
            reference: Some(reference),
            subdir,
        })
    })())
}

/// A ref git won't read as an option: no leading `-`, no whitespace.
fn check_ref(r: &str) -> Result<String, String> {
    if r.is_empty() || r.starts_with('-') || r.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        Err(format!("{r:?} is not a git ref"))
    } else {
        Ok(r.to_string())
    }
}

/// A relative path inside the repository: no `..`, not absolute.
fn check_subdir(d: &str) -> Result<String, String> {
    let p = Path::new(d);
    if p.components().all(|c| matches!(c, Component::Normal(_))) {
        Ok(d.to_string())
    } else {
        Err(format!("{d:?} is not a folder inside the repository"))
    }
}

/// A plugin folder name: what `RemovePlugin` may delete.
fn check_folder_name(name: &str) -> Result<(), PluginsError> {
    let ok = !name.is_empty()
        && !name.starts_with('.')
        && !name.contains(['/', '\\', ':'])
        && Path::new(name)
            .components()
            .all(|c| matches!(c, Component::Normal(_)));
    if ok {
        Ok(())
    } else {
        Err((
            ErrorCode::InvalidRequest,
            format!("{name:?} is not a plugin name"),
        ))
    }
}

/// How to run `git`.
#[derive(Debug, Clone)]
pub(crate) struct Git {
    pub program: PathBuf,
    /// `PATH` for it (the agent `PATH`), or the daemon's own.
    pub path: Option<std::ffi::OsString>,
}

impl Git {
    pub(crate) fn for_state(state: &State) -> Git {
        let own = std::env::var_os("PATH").unwrap_or_default();
        let path = state.sessions.agent_path().map(OsStr::to_os_string);
        let program =
            vibe_core::agent_env::find_in_path("git", path.as_deref().unwrap_or(own.as_os_str()))
                .unwrap_or_else(|| PathBuf::from("git"));
        Git { program, path }
    }

    /// Run git with `args`; its trimmed stdout, or why it failed.
    fn run(&self, cwd: Option<&Path>, args: &[&OsStr]) -> Result<String, String> {
        let mut cmd = Command::new(&self.program);
        // A plugin URL comes from the user's clipboard: no `ext::` transport
        // (it runs a command), no submodules pulled in behind its back.
        cmd.args([
            "-c",
            "protocol.ext.allow=never",
            "-c",
            "submodule.recurse=false",
        ])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never")
        .env("NO_COLOR", "1")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE");
        if let Some(d) = cwd {
            cmd.current_dir(d);
        }
        if let Some(p) = &self.path {
            cmd.env("PATH", p);
        }
        let out = vibe_git::output_with_timeout(cmd, GIT_TIMEOUT)
            .map_err(|e| format!("running git: {e}"))?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
        } else {
            let err = String::from_utf8_lossy(&out.stderr);
            let msg = err
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with("warning:"))
                .collect::<Vec<_>>()
                .join(" ");
            Err(if msg.is_empty() {
                format!("git exited with {}", out.status)
            } else {
                msg
            })
        }
    }
}

/// A dot-folder in the plugins folder, deleted when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(plugins_dir: &Path, kind: &str) -> std::io::Result<Scratch> {
        std::fs::create_dir_all(plugins_dir)?;
        let dir = plugins_dir.join(format!(".{kind}-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir(&dir)?;
        Ok(Scratch(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = remove_tree(&self.0);
    }
}

/// `remove_dir_all`, clearing read-only flags first if it fails (git's
/// object files on Windows).
fn remove_tree(dir: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => {
            make_writable(dir);
            std::fs::remove_dir_all(dir)
        }
        ok => ok,
    }
}

fn make_writable(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        let Ok(meta) = std::fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.is_dir() {
            make_writable(&p);
        }
        let mut perm = meta.permissions();
        if perm.readonly() {
            #[allow(clippy::permissions_set_readonly_false)]
            perm.set_readonly(false);
            let _ = std::fs::set_permissions(&p, perm);
        }
    }
}

/// How [`copy_tree`] treats symlinks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Links {
    /// Copy what they point to: a folder on the host is the user's own
    /// (handy for a plugin linking shared files while it's written).
    Follow,
    /// Leave them out: a cloned repository is someone else's, and a link
    /// in it (`x -> /`, `x -> ~/.ssh`) must not copy host files into the
    /// plugin.
    Skip,
}

/// Copy the folder `from` to `to` (created), leaving out `.git` and
/// [`SOURCE_FILE`]; symlinks are followed or left out as `links` says.
fn copy_tree(from: &Path, to: &Path, links: Links, depth: usize) -> std::io::Result<()> {
    if depth > MAX_DEPTH {
        return Err(std::io::Error::other(format!(
            "{}: folders nested too deep (a symlink loop?)",
            from.display()
        )));
    }
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let name = entry.file_name();
        if depth == 0 && (name == ".git" || name == SOURCE_FILE) {
            continue;
        }
        let src = entry.path();
        let meta = match links {
            Links::Follow => std::fs::metadata(&src)?,
            Links::Skip => {
                let m = std::fs::symlink_metadata(&src)?;
                if m.file_type().is_symlink() || !(m.is_dir() || m.is_file()) {
                    continue;
                }
                m
            }
        };
        if meta.is_dir() {
            if name == ".git" {
                continue;
            }
            copy_tree(&src, &to.join(&name), links, depth + 1)?;
        } else {
            std::fs::copy(&src, to.join(&name))?;
        }
    }
    Ok(())
}

/// A fetched, checked plugin in a scratch folder.
struct Fetched {
    _scratch: Scratch,
    dir: PathBuf,
    plugin: Plugin,
    record: SourceRecord,
}

/// Fetch `source` into a scratch folder of `plugins_dir` and check it.
fn fetch(git: &Git, plugins_dir: &Path, source: &str) -> Result<Fetched, PluginsError> {
    let bad = |m: String| (ErrorCode::InvalidRequest, m);
    let io = |e: std::io::Error| (ErrorCode::Io, format!("{}: {e}", plugins_dir.display()));
    let parsed = parse_source(source).map_err(bad)?;
    let scratch = Scratch::new(plugins_dir, "install").map_err(io)?;
    let dir = scratch.0.join("plugin");
    let commit = match &parsed {
        Source::Folder(from) => {
            copy_tree(from, &dir, Links::Follow, 0)
                .map_err(|e| bad(format!("copying {}: {e}", from.display())))?;
            None
        }
        Source::Git {
            url,
            reference,
            subdir,
        } => {
            let repo = scratch.0.join("repo");
            clone(git, url, reference.as_deref(), &repo)
                .map_err(|e| bad(format!("cloning {url}: {e}")))?;
            let commit = git
                .run(Some(&repo), &["rev-parse".as_ref(), "HEAD".as_ref()])
                .ok();
            let root = match subdir {
                Some(d) => repo.join(d),
                None => repo.clone(),
            };
            let missing = || {
                bad(format!(
                    "{url} has no folder {:?}",
                    subdir.as_deref().unwrap_or_default()
                ))
            };
            // The subfolder (or a folder on its way) may be a symlink out
            // of the clone: resolve it and insist it stays inside.
            let (Ok(real_root), Ok(real_repo)) = (root.canonicalize(), repo.canonicalize()) else {
                return Err(missing());
            };
            if !real_root.starts_with(&real_repo) {
                return Err(bad(format!(
                    "{:?} in {url} leads outside the repository",
                    subdir.as_deref().unwrap_or_default()
                )));
            }
            if !real_root.is_dir() {
                return Err(missing());
            }
            copy_tree(&real_root, &dir, Links::Skip, 0).map_err(io)?;
            let _ = remove_tree(&repo);
            commit
        }
    };
    let plugin = Plugin::load(&dir).map_err(|e| bad(invalid_text(source, &dir, &e)))?;
    Ok(Fetched {
        _scratch: scratch,
        dir,
        plugin,
        record: SourceRecord {
            source: source.trim().to_string(),
            commit,
        },
    })
}

/// `git clone` `url` (at `reference`) into `dest`: shallow when it can be
/// (a branch or tag), a full clone and a checkout otherwise (a commit).
fn clone(git: &Git, url: &str, reference: Option<&str>, dest: &Path) -> Result<(), String> {
    let d = dest.as_os_str();
    let mut args: Vec<&OsStr> = vec!["clone".as_ref(), "--quiet".as_ref(), "--depth=1".as_ref()];
    if let Some(r) = reference {
        args.extend([OsStr::new("--branch"), OsStr::new(r)]);
    }
    args.extend([OsStr::new("--"), OsStr::new(url), d]);
    let shallow = git.run(None, &args);
    let Some(r) = reference else {
        return shallow.map(drop);
    };
    if shallow.is_ok() {
        return Ok(());
    }
    let _ = remove_tree(dest);
    git.run(
        None,
        &[
            "clone".as_ref(),
            "--quiet".as_ref(),
            "--".as_ref(),
            url.as_ref(),
            d,
        ],
    )?;
    git.run(
        Some(dest),
        &[
            "-c".as_ref(),
            "advice.detachedHead=false".as_ref(),
            "checkout".as_ref(),
            "--quiet".as_ref(),
            "--detach".as_ref(),
            r.as_ref(),
            "--".as_ref(),
        ],
    )
    .map(drop)
    .map_err(|e| format!("{r:?}: {e}"))
}

/// A load error with the path made relative to the fetched plugin.
fn invalid_text(source: &str, dir: &Path, e: &PluginError) -> String {
    let rel = e.path().strip_prefix(dir).unwrap_or(e.path());
    let at = if rel.as_os_str().is_empty() {
        String::new()
    } else {
        format!("{}: ", rel.display())
    };
    format!(
        "{} is not a valid plugin: {at}{}",
        source.trim(),
        e.message()
    )
}

/// Put `fetched` in place as `plugins_dir/<name>`, replacing what's there.
/// The old copy is restored when the rename fails.
fn put_in_place(plugins_dir: &Path, fetched: &Fetched) -> Result<(), PluginsError> {
    let io = |e: std::io::Error| (ErrorCode::Io, format!("{}: {e}", plugins_dir.display()));
    write_source(&fetched.dir, &fetched.record).map_err(io)?;
    let target = plugins_dir.join(fetched.plugin.name());
    let old = plugins_dir.join(format!(".old-{}", uuid::Uuid::new_v4().simple()));
    let had_old = std::fs::symlink_metadata(&target).is_ok();
    if had_old {
        std::fs::rename(&target, &old).map_err(io)?;
    }
    if let Err(e) = std::fs::rename(&fetched.dir, &target) {
        if had_old {
            let _ = std::fs::rename(&old, &target);
        }
        return Err(io(e));
    }
    if had_old {
        let _ = remove_tree(&old);
    }
    Ok(())
}

/// Install `source` into `plugins_dir`. Refuses to replace a plugin of the
/// same name that came from another source (or was copied in by hand);
/// from the same source it's an update. Returns the plugin's name.
pub(crate) fn install_in(
    git: &Git,
    plugins_dir: &Path,
    source: &str,
) -> Result<String, PluginsError> {
    let _guard = CHANGES.lock().unwrap_or_else(|e| e.into_inner());
    let fetched = fetch(git, plugins_dir, source)?;
    let name = fetched.plugin.name().to_string();
    let target = plugins_dir.join(&name);
    if std::fs::symlink_metadata(&target).is_ok() {
        match read_source(&target) {
            Some(rec) if rec.source == fetched.record.source => {}
            Some(rec) => {
                return Err((
                    ErrorCode::AlreadyExists,
                    format!(
                        "a plugin named {name:?} is already installed from {}; remove it first",
                        rec.source
                    ),
                ));
            }
            None => {
                return Err((
                    ErrorCode::AlreadyExists,
                    format!(
                        "a plugin named {name:?} is already installed (copied in by hand); \
                         remove it first"
                    ),
                ));
            }
        }
    }
    put_in_place(plugins_dir, &fetched)?;
    Ok(name)
}

/// Fetch the plugin `name` again from its recorded source. On any failure
/// the installed copy stays as it was.
pub(crate) fn update_in(git: &Git, plugins_dir: &Path, name: &str) -> Result<(), PluginsError> {
    check_folder_name(name)?;
    let _guard = CHANGES.lock().unwrap_or_else(|e| e.into_inner());
    let target = plugins_dir.join(name);
    if !target.is_dir() {
        return Err((ErrorCode::NotFound, format!("no plugin named {name:?}")));
    }
    let Some(rec) = read_source(&target) else {
        return Err((
            ErrorCode::InvalidRequest,
            format!("{name:?} was copied in by hand: there is no source to update it from"),
        ));
    };
    let fetched = fetch(git, plugins_dir, &rec.source)?;
    if fetched.plugin.name() != name {
        return Err((
            ErrorCode::InvalidRequest,
            format!(
                "{} now holds the plugin {:?}, not {name:?}; kept the installed copy",
                rec.source,
                fetched.plugin.name()
            ),
        ));
    }
    put_in_place(plugins_dir, &fetched)
}

/// Delete the plugin folder `name`.
pub(crate) fn remove_in(plugins_dir: &Path, name: &str) -> Result<(), PluginsError> {
    check_folder_name(name)?;
    let _guard = CHANGES.lock().unwrap_or_else(|e| e.into_inner());
    let target = plugins_dir.join(name);
    if std::fs::symlink_metadata(&target).is_err() {
        return Err((ErrorCode::NotFound, format!("no plugin named {name:?}")));
    }
    let io = |e: std::io::Error| (ErrorCode::Io, format!("{}: {e}", target.display()));
    // A symlinked plugin (one being written): drop the link, not its files.
    if std::fs::symlink_metadata(&target).is_ok_and(|m| m.file_type().is_symlink()) {
        return std::fs::remove_file(&target)
            .or_else(|_| std::fs::remove_dir(&target))
            .map_err(io);
    }
    // Hide it first, so a delete that stops half-way leaves no broken plugin.
    let gone = plugins_dir.join(format!(".removed-{}", uuid::Uuid::new_v4().simple()));
    std::fs::rename(&target, &gone).map_err(io)?;
    let _ = remove_tree(&gone);
    Ok(())
}

/// The plugins shipped with Vibe IDE (`plugins/` in the repository): a
/// `plugins` folder next to the `vibed` executable (Windows installer,
/// portable zip, Linux tarball), or `Contents/Resources/plugins` in the
/// macOS app.
pub(crate) fn bundled_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    [
        dir.join(PLUGINS_DIR),
        dir.join("..").join("Resources").join(PLUGINS_DIR),
    ]
    .into_iter()
    .find(|d| d.is_dir())
}

/// In the plugins folder: the bundled plugins already installed once, one
/// name per line (a plain file, which [`PluginSet::scan`] skips).
const BUNDLED_FILE: &str = ".bundled";

/// Install the bundled plugins of `bundled` into `plugins_dir`, as if the
/// user installed each from its folder: a plugin the first time this
/// daemon sees it (removing it later keeps it removed), and again when a
/// copy installed from the bundle has another version than the bundle
/// (Vibe IDE was upgraded). Installing doesn't enable anything: projects
/// still opt in. Returns what it did, one line each.
pub(crate) fn seed_bundled_in(git: &Git, plugins_dir: &Path, bundled: &Path) -> Vec<String> {
    let mut done = Vec::new();
    let Ok(entries) = std::fs::read_dir(bundled) else {
        return done;
    };
    let record = plugins_dir.join(BUNDLED_FILE);
    let mut seen: Vec<String> = std::fs::read_to_string(&record)
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();
    let seen_before = seen.clone();
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    for dir in dirs {
        // No `..` (macOS: `Contents/MacOS/../Resources`), and no `\\?\`
        // (Windows canonical paths) in the source Settings shows.
        let dir = crate::platform::canonical(&dir).unwrap_or(dir);
        let plugin = match Plugin::load(&dir) {
            Ok(p) => p,
            Err(e) => {
                done.push(format!("bundled plugin {} is broken: {e}", dir.display()));
                continue;
            }
        };
        let name = plugin.name().to_string();
        let source = dir.to_string_lossy().into_owned();
        let target = plugins_dir.join(&name);
        let result = if target.exists() {
            let ours = read_source(&target).is_some_and(|r| r.source == source);
            let version = Plugin::load(&target).ok().map(|p| p.manifest.version);
            if ours && version.as_deref() != Some(plugin.manifest.version.as_str()) {
                update_in(git, plugins_dir, &name).map(|()| {
                    format!(
                        "updated bundled plugin {name} to {}",
                        plugin.manifest.version
                    )
                })
            } else {
                Ok(String::new())
            }
        } else if !seen.contains(&name) {
            std::fs::create_dir_all(plugins_dir)
                .map_err(|e| (ErrorCode::Io, e.to_string()))
                .and_then(|()| install_in(git, plugins_dir, &source))
                .map(|_| {
                    format!(
                        "installed bundled plugin {name} {}",
                        plugin.manifest.version
                    )
                })
        } else {
            Ok(String::new())
        };
        match result {
            Ok(line) if !line.is_empty() => done.push(line),
            Ok(_) => {}
            Err((_, e)) => done.push(format!("bundled plugin {name}: {e}")),
        }
        if !seen.contains(&name) {
            seen.push(name);
        }
    }
    if seen != seen_before {
        let _ = std::fs::write(&record, seen.join("\n") + "\n");
    }
    done
}

/// [`seed_bundled_in`] for the daemon's plugins folder, at start (no
/// clients yet, so nothing to push).
pub(crate) fn seed_bundled(plugins_dir: &Path) {
    let Some(bundled) = bundled_dir() else {
        return;
    };
    // Folder sources only: git isn't run.
    let git = Git {
        program: PathBuf::from("git"),
        path: None,
    };
    for line in seed_bundled_in(&git, plugins_dir, &bundled) {
        eprintln!("vibed: {line}");
    }
}

/// A TOML basic string.
fn quoted(s: &str) -> String {
    toml::Value::String(s.to_string()).to_string()
}

/// The text of a project's `.vibe/plugins.toml` enabling `enabled`, with
/// the pins of those that have one (in `enabled`'s order).
pub(crate) fn project_file_text(enabled: &[String], pins: &BTreeMap<String, Pin>) -> String {
    let names: Vec<String> = enabled.iter().map(|n| quoted(n)).collect();
    let mut text = format!(
        "# Vibe IDE plugins this project enables (see docs/plugins.md).\n\
         # Settings -> Plugins edits this file and commits it.\n\
         enabled = [{}]\n",
        names.join(", ")
    );
    for name in enabled {
        let Some(pin) = pins.get(name) else {
            continue;
        };
        text.push_str(&format!(
            "\n[plugin.{name}]\nversion = {}\n",
            quoted(&pin.version)
        ));
        for (key, value) in [
            ("commit", &pin.commit),
            ("source", &pin.source),
            ("enabled_at", &pin.enabled_at),
        ] {
            if let Some(v) = value {
                text.push_str(&format!("{key} = {}\n", quoted(v)));
            }
        }
    }
    text
}

/// Now, in America/Chicago, as RFC 3339 (a pin's `enabled_at`).
pub(crate) fn now_chicago() -> Option<String> {
    let now = jiff::ZonedDateTime::now().in_tz("America/Chicago").ok()?;
    Some(now.strftime("%Y-%m-%dT%H:%M:%S%:z").to_string())
}

/// The pin for `name` as installed in `set`, enabled at `enabled_at`
/// (`None`: not installed, or broken).
fn pin_for(set: &PluginSet, name: &str, enabled_at: Option<&str>) -> Option<Pin> {
    let p = set.get(name)?;
    let rec = read_source(&p.dir);
    Some(Pin {
        version: p.manifest.version.clone(),
        commit: rec.as_ref().and_then(|r| r.commit.clone()),
        source: rec.map(|r| r.source),
        enabled_at: enabled_at.map(str::to_string),
    })
}

/// Write `.vibe/plugins.toml` in `worktree`. Names are checked and
/// de-duplicated; nothing is written when there is no file and nothing to
/// enable. A newly enabled plugin is pinned at its version in `set` (and
/// the time); one that was already enabled keeps its pin, and a disabled
/// one loses it. Returns whether the file changed.
pub(crate) fn write_project(
    worktree: &Path,
    enabled: &[String],
    set: &PluginSet,
) -> Result<bool, PluginsError> {
    let mut names: Vec<String> = Vec::new();
    for n in enabled {
        if !vibe_plugin::is_valid_name(n) {
            return Err((
                ErrorCode::InvalidRequest,
                format!("{n:?} is not a valid plugin name"),
            ));
        }
        if !names.contains(n) {
            names.push(n.clone());
        }
    }
    let path = worktree.join(vibe_plugin::PROJECT_PLUGINS_PATH);
    // A file that doesn't read (edited by hand) is the user's to fix: never
    // overwrite it.
    let before = vibe_plugin::project_for(worktree).map_err(|e| {
        (
            ErrorCode::Conflict,
            format!("{e}; fix or delete the file first"),
        )
    })?;
    if names.is_empty() && !path.exists() {
        return Ok(false);
    }
    let now = now_chicago();
    let mut pins = BTreeMap::new();
    for name in &names {
        let pin = if before.enabled.contains(name) {
            before.pins.get(name).cloned()
        } else {
            pin_for(set, name, now.as_deref())
        };
        if let Some(pin) = pin {
            pins.insert(name.clone(), pin);
        }
    }
    let text = project_file_text(&names, &pins);
    if std::fs::read_to_string(&path).is_ok_and(|t| t == text) {
        return Ok(false);
    }
    let io = |e: std::io::Error| (ErrorCode::Io, format!("{}: {e}", path.display()));
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(io)?;
    }
    std::fs::write(&path, text).map_err(io)?;
    Ok(true)
}

/// One plugin folder for the list.
fn plugin_info(p: &Plugin) -> PluginInfo {
    let m = &p.manifest;
    let rec = read_source(&p.dir);
    PluginInfo {
        name: m.name.clone(),
        version: m.version.clone(),
        description: m.description.clone(),
        homepage: m.homepage.clone(),
        source: rec.as_ref().map(|r| r.source.clone()),
        commit: rec.and_then(|r| r.commit),
        error: None,
        has_claude_plugin: m.claude_plugin.is_some(),
        requires: m.requires.len() as u32,
        run_modules: m.run_modules.len() as u32,
        agents: m.agents.len() as u32,
    }
}

/// The installed plugins in `plugins_dir`, by name, broken ones included.
pub(crate) fn list_plugins(set: &PluginSet) -> Vec<PluginInfo> {
    let mut out: Vec<PluginInfo> = set.plugins.iter().map(plugin_info).collect();
    for b in &set.broken {
        let rec = read_source(&b.dir);
        let rel = b
            .error
            .path()
            .strip_prefix(&b.dir)
            .unwrap_or(b.error.path());
        let error = if rel.as_os_str().is_empty() {
            b.error.message().to_string()
        } else {
            format!("{}: {}", rel.display(), b.error.message())
        };
        out.push(PluginInfo {
            name: b.folder_name(),
            source: rec.as_ref().map(|r| r.source.clone()),
            commit: rec.and_then(|r| r.commit),
            error: Some(error),
            ..PluginInfo::default()
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// A project's plugins: what its `.vibe/plugins.toml` enables, and the
/// installed plugins that suit it but aren't enabled.
pub(crate) fn project_plugins(
    set: &PluginSet,
    project_id: &str,
    name: &str,
    worktree: &Path,
) -> ProjectPlugins {
    let (project, error) = match vibe_plugin::project_for(worktree) {
        Ok(p) => (p, None),
        Err(e) => (vibe_plugin::ProjectFile::default(), Some(e.to_string())),
    };
    let drift = project
        .enabled
        .iter()
        .filter_map(|n| {
            let installed = set.get(n)?;
            project.pins.get(n)?.drift(n, &installed.manifest.version)
        })
        .collect();
    let enabled = project.enabled;
    let suggested = set
        .detected_for(worktree)
        .into_iter()
        .map(|p| p.name().to_string())
        .filter(|n| !enabled.contains(n))
        .collect();
    ProjectPlugins {
        project_id: project_id.to_string(),
        name: name.to_string(),
        enabled,
        suggested,
        error,
        drift,
    }
}

/// `ListPlugins`.
pub(crate) fn list(state: &State) -> PluginList {
    let dir = plugins_dir(state);
    let set = PluginSet::scan(&dir);
    let mut projects: Vec<ProjectPlugins> = state
        .projects
        .list()
        .unwrap_or_default()
        .iter()
        .map(|p| project_plugins(&set, &p.id, &p.name, Path::new(&p.path)))
        .collect();
    projects.sort_by_key(|p| p.name.to_lowercase());
    PluginList {
        plugins: list_plugins(&set),
        projects,
        plugins_dir: dir.display().to_string(),
        wrote_run_profile: None,
        committed: None,
        not_committed: None,
    }
}

/// The new list, pushed to every client; Setup re-checks the plugins'
/// requirements in the background.
fn changed(state: &State) -> PluginList {
    let list = list(state);
    let _ = state.updates.send(Push::Plugins(Box::new(list.clone())));
    state.setup.plugins_changed();
    list
}

/// `InstallPlugin`.
pub(crate) fn install(state: &State, source: &str) -> Result<PluginList, PluginsError> {
    install_in(&Git::for_state(state), &plugins_dir(state), source)?;
    Ok(changed(state))
}

/// `UpdatePlugin`.
pub(crate) fn update(state: &State, name: &str) -> Result<PluginList, PluginsError> {
    update_in(&Git::for_state(state), &plugins_dir(state), name)?;
    Ok(changed(state))
}

/// `RemovePlugin`.
pub(crate) fn remove(state: &State, name: &str) -> Result<PluginList, PluginsError> {
    remove_in(&plugins_dir(state), name)?;
    Ok(changed(state))
}

/// `SetProjectPlugins`: in the project's main checkout, then committed
/// there when it is on its default branch ([`commit_project`]).
pub(crate) fn set_project(
    state: &State,
    project_id: &str,
    enabled: &[String],
) -> Result<PluginList, PluginsError> {
    let path = state
        .projects
        .path_of(project_id)
        .map_err(|e| (ErrorCode::NotFound, e.to_string()))?;
    let before = vibe_plugin::enabled_for(&path).unwrap_or_default();
    let set = PluginSet::scan(&plugins_dir(state));
    // Before writing: uncommitted edits of the user's own in our files
    // mean we don't commit (they'd be swept in).
    let foreign = foreign_edits(&CliGit, &path);
    write_project(&path, enabled, &set)?;
    let wrote = write_run_scaffold(&set, &path, &before);
    let commit = foreign.and_then(|foreign| {
        commit_project(
            &CliGit,
            &path,
            &before,
            wrote.as_ref().map(|w| &w.1),
            &foreign,
        )
    });
    let mut list = changed(state);
    list.wrote_run_profile = wrote.map(|(plugins, targets)| WroteRunProfile {
        project_id: project_id.to_string(),
        plugins,
        targets,
    });
    match commit {
        Ok(Some((branch, sha))) => {
            list.committed = Some(PluginsCommit {
                project_id: project_id.to_string(),
                branch,
                sha,
            })
        }
        Ok(None) => {}
        Err(why) => list.not_committed = Some(why),
    }
    Ok(list)
}

/// The text a Vibe IDE before pins wrote to `.vibe/plugins.toml`.
fn legacy_project_file_text(enabled: &[String]) -> String {
    let names: Vec<String> = enabled.iter().map(|n| format!("{n:?}")).collect();
    format!(
        "# Vibe IDE plugins this project enables (see docs/plugins.md).\n\
         # Settings -> Plugins edits this file; commit it with the project.\n\
         enabled = [{}]\n",
        names.join(", ")
    )
}

/// Which of `.vibe/plugins.toml` and `.vibe/run.toml` in the checkout
/// `dir` have uncommitted changes that Vibe IDE didn't write: a
/// `plugins.toml` exactly as Settings -> Plugins writes it (now or before
/// pins) is ours to commit; anything else, and any uncommitted
/// `run.toml`, is the user's. `Err`: why we can't tell (no repo...).
fn foreign_edits(git: &impl GitBackend, dir: &Path) -> Result<Vec<&'static str>, String> {
    let dirty = git
        .uncommitted_paths(dir)
        .map_err(|e| format!("git: {e}"))?;
    let mut out = Vec::new();
    if dirty.iter().any(|p| p == vibe_plugin::PROJECT_PLUGINS_PATH) {
        let ours = std::fs::read_to_string(dir.join(vibe_plugin::PROJECT_PLUGINS_PATH))
            .ok()
            .zip(vibe_plugin::project_for(dir).ok())
            .is_some_and(|(text, p)| {
                text == project_file_text(&p.enabled, &p.pins)
                    || (p.pins.is_empty() && text == legacy_project_file_text(&p.enabled))
            });
        if !ours {
            out.push(vibe_plugin::PROJECT_PLUGINS_PATH);
        }
    }
    if dirty.iter().any(|p| p == vibe_run::PROFILE_PATH) {
        out.push(vibe_run::PROFILE_PATH);
    }
    Ok(out)
}

/// The commit message for `.vibe/plugins.toml` going from `before` to
/// what `dir` enables now (pinned versions in the subject), plus a line
/// for the `run.toml` targets when one was written.
fn commit_message(dir: &Path, before: &[String], targets: Option<&Vec<String>>) -> String {
    let now = vibe_plugin::project_for(dir).unwrap_or_default();
    let mut parts: Vec<String> = Vec::new();
    for name in now.enabled.iter().filter(|n| !before.contains(n)) {
        parts.push(match now.pins.get(name) {
            Some(pin) => format!("enable the {name} plugin {}", pin.version),
            None => format!("enable the {name} plugin"),
        });
    }
    for name in before.iter().filter(|n| !now.enabled.contains(n)) {
        parts.push(format!("disable the {name} plugin"));
    }
    let mut subject = if parts.is_empty() {
        "update the project's plugins".to_string()
    } else {
        parts.join(", ")
    };
    // Sentence case.
    subject.replace_range(..1, &subject[..1].to_uppercase());
    let mut message = format!("{subject} (Vibe IDE)\n");
    if let Some(targets) = targets {
        message.push_str(&format!(
            "\nRun targets in {}: {}.\n",
            vibe_run::PROFILE_PATH,
            targets.join(", ")
        ));
    }
    message
}

/// Commit `.vibe/plugins.toml` (and `.vibe/run.toml` when `targets` says
/// it was just written) in the main checkout `dir`, and nothing else, when
/// it is on its default branch, not in the middle of a merge or rebase,
/// and those files hold no edits of the user's (`foreign`). Never pushed.
/// `Ok(Some((branch, short sha)))`: committed; `Ok(None)`: nothing to
/// commit; `Err`: why not, for Settings.
fn commit_project(
    git: &impl GitBackend,
    dir: &Path,
    before: &[String],
    targets: Option<&Vec<String>>,
    foreign: &[&str],
) -> Result<Option<(String, String)>, String> {
    let git_err = |e: vibe_git::GitError| format!("git: {e}");
    let Some(branch) = git.current_branch(dir).map_err(git_err)? else {
        return Err("the main checkout has a detached HEAD".into());
    };
    let default = git.default_branch(dir).map_err(git_err)?;
    if branch != default {
        return Err(format!(
            "the main checkout is on {branch}, not the default branch {default}"
        ));
    }
    if let Some(what) = git.operation_in_progress(dir).map_err(git_err)? {
        return Err(format!("the main checkout is in the middle of {what}"));
    }
    if !foreign.is_empty() {
        return Err(format!(
            "{} already had uncommitted changes of your own",
            foreign.join(" and ")
        ));
    }
    let mut paths = Vec::new();
    if dir.join(vibe_plugin::PROJECT_PLUGINS_PATH).exists() {
        paths.push(vibe_plugin::PROJECT_PLUGINS_PATH);
    }
    if targets.is_some() {
        paths.push(vibe_run::PROFILE_PATH);
    }
    let message = commit_message(dir, before, targets);
    let sha = git.commit_paths(dir, &paths, &message).map_err(git_err)?;
    Ok(sha.map(|sha| (branch, sha)))
}

/// After `.vibe/plugins.toml` changed in `worktree` (it enabled `before`):
/// when a newly enabled plugin suggests Run targets and there is no
/// `.vibe/run.toml`, write one with every suggestion
/// ([`vibe_run::detect::detect_with`]), so the project has a starting
/// point to commit. An existing `run.toml` is never touched. Returns the
/// plugins that suggested targets and the targets written.
pub(crate) fn write_run_scaffold(
    set: &PluginSet,
    worktree: &Path,
    before: &[String],
) -> Option<(Vec<String>, Vec<String>)> {
    if worktree.join(vibe_run::PROFILE_PATH).exists() {
        return None;
    }
    let after = vibe_plugin::enabled_for(worktree).ok()?;
    let suggesting: Vec<String> = after
        .iter()
        .filter(|n| !before.contains(n))
        .filter_map(|n| set.get(n))
        .filter(|p| !vibe_run::Modules::with_plugins([*p]).suggested().is_empty())
        .map(|p| p.name().to_string())
        .collect();
    if suggesting.is_empty() {
        return None;
    }
    let modules = vibe_run::Modules::for_worktree(set, worktree).ok()?;
    let targets = vibe_run::detect::detect_with(worktree, &modules);
    match vibe_run::profile::create(worktree, &targets) {
        Ok(()) => Some((suggesting, targets.into_iter().map(|t| t.name).collect())),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => None,
        Err(e) => {
            eprintln!(
                "vibed: {}: {e}",
                worktree.join(vibe_run::PROFILE_PATH).display()
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HELLO: &str = "schema = 1\nname = \"hello\"\nversion = \"0.1.0\"\n\
                         description = \"hi\"\n[detect]\nfiles = [\"hello.txt\"]\n";

    fn git() -> Git {
        Git {
            program: PathBuf::from("git"),
            path: None,
        }
    }

    fn sh_git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    /// A git repository holding the plugin `manifest` at `sub` (or its root).
    fn repo(root: &Path, sub: Option<&str>, manifest: &str) -> PathBuf {
        let repo = root.join("repo");
        let dir = sub.map_or(repo.clone(), |s| repo.join(s));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("plugin.toml"), manifest).unwrap();
        sh_git(&repo, &["init", "--quiet", "--initial-branch=main"]);
        sh_git(&repo, &["add", "."]);
        sh_git(&repo, &["commit", "--quiet", "-m", "one"]);
        repo
    }

    fn file_url(p: &Path) -> String {
        let s = p.to_string_lossy().replace('\\', "/");
        if s.starts_with('/') {
            format!("file://{s}")
        } else {
            format!("file:///{s}")
        }
    }

    #[test]
    fn sources_parse() {
        assert_eq!(
            parse_source("https://github.com/o/r#v1:plugins/unity").unwrap(),
            Source::Git {
                url: "https://github.com/o/r".into(),
                reference: Some("v1".into()),
                subdir: Some("plugins/unity".into()),
            }
        );
        assert_eq!(
            parse_source(
                "https://github.com/John-Willikers/vibe-ide/tree/master/examples/plugins/hello"
            )
            .unwrap(),
            Source::Git {
                url: "https://github.com/John-Willikers/vibe-ide.git".into(),
                reference: Some("master".into()),
                subdir: Some("examples/plugins/hello".into()),
            }
        );
        assert_eq!(
            parse_source("git@github.com:o/r.git").unwrap(),
            Source::Git {
                url: "git@github.com:o/r.git".into(),
                reference: None,
                subdir: None,
            }
        );
        assert!(parse_source("https://x/r#main:../up").is_err());
        assert!(parse_source("https://x/r#--upload-pack=x").is_err());
        // GitHub links get the same checks.
        assert!(parse_source("https://github.com/o/r/tree/--upload-pack=x/p").is_err());
        assert!(parse_source("https://github.com/o/r/tree/main/../x").is_err());
        assert!(parse_source("https://github.com/o/r/tree/main/a/../../x").is_err());
        assert_eq!(
            parse_source("https://github.com/o/r/tree/main").unwrap(),
            Source::Git {
                url: "https://github.com/o/r.git".into(),
                reference: Some("main".into()),
                subdir: None,
            }
        );
        assert!(parse_source("relative/folder").is_err());
        assert!(parse_source("").is_err());
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(
            parse_source(&tmp.path().to_string_lossy()).unwrap(),
            Source::Folder(tmp.path().to_path_buf())
        );
        assert!(parse_source(&tmp.path().join("nope").to_string_lossy()).is_err());
        // An existing folder wins over the '#' and '@' syntax (no ':' in
        // it: Windows forbids that in names).
        let odd = tmp.path().join("me@host#main");
        std::fs::create_dir_all(&odd).unwrap();
        assert_eq!(
            parse_source(&odd.to_string_lossy()).unwrap(),
            Source::Folder(odd.clone())
        );
    }

    /// A cloned repository's symlinks never bring host files into the
    /// plugin, and a subfolder that is a link out of the clone is refused.
    #[cfg(unix)]
    #[test]
    fn git_symlinks_out_of_the_clone_are_not_followed() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let secret = tmp.path().join("secret");
        std::fs::create_dir_all(&secret).unwrap();
        std::fs::write(secret.join("id_rsa"), "KEY").unwrap();

        let repo = tmp.path().join("repo");
        let plugin = repo.join("plugins/hello");
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::write(plugin.join("plugin.toml"), HELLO).unwrap();
        symlink("/", plugin.join("root")).unwrap();
        symlink(&secret, plugin.join("ssh")).unwrap();
        symlink(secret.join("id_rsa"), plugin.join("key")).unwrap();
        symlink("plugin.toml", plugin.join("inside-link")).unwrap();
        // A whole "plugin" folder that is a link out of the repository.
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("plugin.toml"), HELLO).unwrap();
        std::fs::write(outside.join("stolen"), "x").unwrap();
        symlink(&outside, repo.join("escape")).unwrap();
        sh_git(&repo, &["init", "--quiet", "--initial-branch=main"]);
        sh_git(&repo, &["add", "."]);
        sh_git(&repo, &["commit", "--quiet", "-m", "links"]);

        let plugins = tmp.path().join("plugins");
        let source = format!("{}#main:plugins/hello", file_url(&repo));
        install_in(&git(), &plugins, &source).unwrap();
        let dir = plugins.join("hello");
        let mut names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, vec![SOURCE_FILE.to_string(), "plugin.toml".into()]);

        let (code, msg) = install_in(
            &git(),
            &plugins,
            &format!("{}#main:escape", file_url(&repo)),
        )
        .unwrap_err();
        assert_eq!(code, ErrorCode::InvalidRequest);
        assert!(msg.contains("outside the repository"), "{msg}");
        assert!(!plugins.join("hello/stolen").exists());
    }

    #[test]
    fn installs_from_a_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(src.join("claude/.git")).unwrap();
        std::fs::create_dir_all(src.join(".git")).unwrap();
        std::fs::write(src.join("plugin.toml"), HELLO).unwrap();
        std::fs::write(src.join("claude/x.md"), "x").unwrap();
        std::fs::write(src.join(".git/HEAD"), "ref").unwrap();
        let plugins = tmp.path().join("plugins");
        let source = src.to_string_lossy().into_owned();

        assert_eq!(install_in(&git(), &plugins, &source).unwrap(), "hello");
        let dir = plugins.join("hello");
        assert!(dir.join("claude/x.md").is_file());
        assert!(!dir.join(".git").exists(), "the repo's .git isn't copied");
        assert_eq!(read_source(&dir).unwrap().source, source);
        let set = PluginSet::scan(&plugins);
        assert_eq!(set.plugins.len(), 1, "{set:?}");
        assert!(set.broken.is_empty(), "scratch folders are gone: {set:?}");
        let infos = list_plugins(&set);
        assert_eq!(infos[0].source.as_deref(), Some(source.as_str()));
        assert_eq!(infos[0].commit, None);

        // Same source again: replaced in place.
        std::fs::write(src.join("plugin.toml"), HELLO.replace("0.1.0", "0.2.0")).unwrap();
        install_in(&git(), &plugins, &source).unwrap();
        assert_eq!(
            PluginSet::scan(&plugins).plugins[0].manifest.version,
            "0.2.0"
        );
        // Only `hello/`, no leftovers.
        let names: Vec<_> = std::fs::read_dir(&plugins)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("hello")]);

        // Another source with the same plugin name: refused.
        let other = tmp.path().join("other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("plugin.toml"), HELLO).unwrap();
        let (code, msg) = install_in(&git(), &plugins, &other.to_string_lossy()).unwrap_err();
        assert_eq!(code, ErrorCode::AlreadyExists, "{msg}");
        assert_eq!(read_source(&dir).unwrap().source, source);

        remove_in(&plugins, "hello").unwrap();
        assert!(!dir.exists());
        assert_eq!(
            remove_in(&plugins, "hello").unwrap_err().0,
            ErrorCode::NotFound
        );
        assert_eq!(
            remove_in(&plugins, "..").unwrap_err().0,
            ErrorCode::InvalidRequest
        );
    }

    #[test]
    fn installs_from_a_local_git_repo_and_updates() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = repo(tmp.path(), Some("plugins/hello"), HELLO);
        let plugins = tmp.path().join("plugins");
        let source = format!("{}#main:plugins/hello", file_url(&repo));

        assert_eq!(install_in(&git(), &plugins, &source).unwrap(), "hello");
        let dir = plugins.join("hello");
        assert!(dir.join("plugin.toml").is_file());
        assert!(!dir.join(".git").exists());
        let rec = read_source(&dir).unwrap();
        assert_eq!(rec.source, source);
        let first = rec.commit.clone().expect("commit recorded");
        assert_eq!(first.len(), 40);

        // A new commit: Update picks it up.
        std::fs::write(
            repo.join("plugins/hello/plugin.toml"),
            HELLO.replace("0.1.0", "0.2.0"),
        )
        .unwrap();
        sh_git(&repo, &["commit", "--quiet", "-am", "two"]);
        update_in(&git(), &plugins, "hello").unwrap();
        let set = PluginSet::scan(&plugins);
        assert_eq!(set.plugins[0].manifest.version, "0.2.0");
        assert_ne!(read_source(&dir).unwrap().commit.unwrap(), first);

        // A pinned commit (not a branch): a full clone and a checkout.
        let pinned = format!("{}#{first}:plugins/hello", file_url(&repo));
        remove_in(&plugins, "hello").unwrap();
        install_in(&git(), &plugins, &pinned).unwrap();
        let set = PluginSet::scan(&plugins);
        assert_eq!(set.plugins[0].manifest.version, "0.1.0");

        // A missing ref fails cleanly.
        remove_in(&plugins, "hello").unwrap();
        let (code, _) =
            install_in(&git(), &plugins, &format!("{}#nope", file_url(&repo))).unwrap_err();
        assert_eq!(code, ErrorCode::InvalidRequest);
        assert_eq!(std::fs::read_dir(&plugins).unwrap().count(), 0);
    }

    #[test]
    fn a_failed_update_keeps_the_installed_copy() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = repo(tmp.path(), None, HELLO);
        let plugins = tmp.path().join("plugins");
        install_in(&git(), &plugins, &file_url(&repo)).unwrap();

        // The source breaks the manifest.
        std::fs::write(repo.join("plugin.toml"), "schema = 1\nname = \"hello\"\n").unwrap();
        sh_git(&repo, &["commit", "--quiet", "-am", "broken"]);
        let (code, msg) = update_in(&git(), &plugins, "hello").unwrap_err();
        assert_eq!(code, ErrorCode::InvalidRequest);
        assert!(msg.contains("not a valid plugin"), "{msg}");
        assert!(msg.contains("plugin.toml"), "{msg}");
        assert!(!msg.contains(".install-"), "no scratch paths: {msg}");
        let set = PluginSet::scan(&plugins);
        assert_eq!(set.plugins.len(), 1, "{set:?}");
        assert_eq!(set.plugins[0].manifest.version, "0.1.0");

        // The source is gone.
        remove_tree(&repo).unwrap();
        assert!(update_in(&git(), &plugins, "hello").is_err());
        assert_eq!(PluginSet::scan(&plugins).plugins.len(), 1);
        assert_eq!(std::fs::read_dir(&plugins).unwrap().count(), 1);

        // Copied in by hand: no source.
        let hand = plugins.join("byhand");
        std::fs::create_dir_all(&hand).unwrap();
        std::fs::write(hand.join("plugin.toml"), HELLO.replace("hello", "byhand")).unwrap();
        assert_eq!(
            update_in(&git(), &plugins, "byhand").unwrap_err().0,
            ErrorCode::InvalidRequest
        );
    }

    #[test]
    fn invalid_plugins_are_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let plugins = tmp.path().join("plugins");
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        // No plugin.toml.
        let (code, _) = install_in(&git(), &plugins, &src.to_string_lossy()).unwrap_err();
        assert_eq!(code, ErrorCode::InvalidRequest);
        // A path escaping the plugin.
        std::fs::write(
            src.join("plugin.toml"),
            format!("claude_plugin = \"../x\"\n{HELLO}"),
        )
        .unwrap();
        let (code, msg) = install_in(&git(), &plugins, &src.to_string_lossy()).unwrap_err();
        assert_eq!(code, ErrorCode::InvalidRequest, "{msg}");
        // Bad TOML.
        std::fs::write(src.join("plugin.toml"), "schema = = 1").unwrap();
        assert!(install_in(&git(), &plugins, &src.to_string_lossy()).is_err());
        assert!(PluginSet::scan(&plugins).plugins.is_empty());
        assert_eq!(std::fs::read_dir(&plugins).unwrap().count(), 0);
    }

    #[test]
    fn project_plugins_toml_is_written() {
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path();
        let set = PluginSet::default();
        // Nothing to enable and no file: nothing written.
        assert!(!write_project(wt, &[], &set).unwrap());
        assert!(!wt.join(".vibe").exists());

        assert!(
            write_project(wt, &["unity".into(), "hello".into(), "unity".into()], &set).unwrap()
        );
        let path = wt.join(vibe_plugin::PROJECT_PLUGINS_PATH);
        assert_eq!(
            vibe_plugin::enabled_for(wt).unwrap(),
            vec!["unity".to_string(), "hello".into()]
        );
        assert!(std::fs::read_to_string(&path).unwrap().starts_with('#'));
        // Not installed: nothing to pin.
        assert!(vibe_plugin::project_for(wt).unwrap().pins.is_empty());

        assert!(write_project(wt, &[], &set).unwrap());
        assert!(vibe_plugin::enabled_for(wt).unwrap().is_empty());
        assert!(path.exists(), "kept, now empty: the change shows up");
        assert!(!write_project(wt, &[], &set).unwrap(), "unchanged");

        assert_eq!(
            write_project(wt, &["../x".into()], &set).unwrap_err().0,
            ErrorCode::InvalidRequest
        );

        // A broken hand-edited file is left alone.
        std::fs::write(&path, "enabled = [\"a\"\nmine = 1\n").unwrap();
        let (code, msg) = write_project(wt, &["hello".into()], &set).unwrap_err();
        assert_eq!(code, ErrorCode::Conflict, "{msg}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "enabled = [\"a\"\nmine = 1\n"
        );
    }

    #[test]
    fn newly_enabled_plugins_are_pinned_and_others_keep_their_pin() {
        let tmp = tempfile::tempdir().unwrap();
        let plugins = tmp.path().join("plugins");
        for (name, version) in [("hello", "0.1.0"), ("other", "2.0.0")] {
            std::fs::create_dir_all(plugins.join(name)).unwrap();
            std::fs::write(
                plugins.join(name).join("plugin.toml"),
                format!("schema = 1\nname = \"{name}\"\nversion = \"{version}\"\n"),
            )
            .unwrap();
        }
        write_source(
            &plugins.join("hello"),
            &SourceRecord {
                source: "https://example.com/hello \"q\"".into(),
                commit: Some("abc1234".into()),
            },
        )
        .unwrap();
        let wt = tmp.path().join("proj");
        std::fs::create_dir_all(&wt).unwrap();
        let set = PluginSet::scan(&plugins);

        write_project(&wt, &["hello".into()], &set).unwrap();
        let p = vibe_plugin::project_for(&wt).unwrap();
        let pin = &p.pins["hello"];
        assert_eq!(pin.version, "0.1.0");
        assert_eq!(pin.commit.as_deref(), Some("abc1234"));
        assert_eq!(
            pin.source.as_deref(),
            Some("https://example.com/hello \"q\"")
        );
        let at = pin.enabled_at.clone().expect("enabled_at");
        // RFC 3339 with Chicago's offset (CST or CDT).
        assert!(at.ends_with("-06:00") || at.ends_with("-05:00"), "{at}");
        assert_eq!(at.len(), "2026-12-22T14:03:11-06:00".len(), "{at}");

        // Pretend it was enabled long ago; enabling another plugin keeps it.
        let text = std::fs::read_to_string(wt.join(vibe_plugin::PROJECT_PLUGINS_PATH)).unwrap();
        let old = text.replace(&at, "2020-01-01T00:00:00-06:00");
        std::fs::write(wt.join(vibe_plugin::PROJECT_PLUGINS_PATH), &old).unwrap();
        write_project(&wt, &["hello".into(), "other".into()], &set).unwrap();
        let p = vibe_plugin::project_for(&wt).unwrap();
        assert_eq!(
            p.pins["hello"].enabled_at.as_deref(),
            Some("2020-01-01T00:00:00-06:00")
        );
        assert_eq!(p.pins["other"].version, "2.0.0");
        assert_eq!(p.pins["other"].commit, None);
        assert_eq!(p.pins["other"].source, None);

        // Disabling drops the pin; enabling again re-pins it.
        write_project(&wt, &["other".into()], &set).unwrap();
        let p = vibe_plugin::project_for(&wt).unwrap();
        assert_eq!(p.pins.keys().collect::<Vec<_>>(), ["other"]);
        write_project(&wt, &["other".into(), "hello".into()], &set).unwrap();
        let p = vibe_plugin::project_for(&wt).unwrap();
        assert_ne!(
            p.pins["hello"].enabled_at.as_deref(),
            Some("2020-01-01T00:00:00-06:00")
        );
    }

    #[test]
    fn commits_are_skipped_with_a_reason() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        sh_git(dir, &["init", "-q", "-b", "master"]);
        sh_git(dir, &["commit", "-q", "--allow-empty", "-m", "base"]);
        let path = dir.join(vibe_plugin::PROJECT_PLUGINS_PATH);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();

        // A file Vibe IDE wrote (before pins too) is ours to commit.
        std::fs::write(&path, legacy_project_file_text(&["unity".into()])).unwrap();
        assert!(foreign_edits(&CliGit, dir).unwrap().is_empty());
        write_project(
            dir,
            &["unity".into(), "godot".into()],
            &PluginSet::default(),
        )
        .unwrap();
        assert!(foreign_edits(&CliGit, dir).unwrap().is_empty());
        // A hand edit isn't.
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, format!("# mine\n{text}")).unwrap();
        assert_eq!(
            foreign_edits(&CliGit, dir).unwrap(),
            [vibe_plugin::PROJECT_PLUGINS_PATH]
        );
        let why = commit_project(
            &CliGit,
            dir,
            &[],
            None,
            &[vibe_plugin::PROJECT_PLUGINS_PATH],
        )
        .unwrap_err();
        assert!(why.contains("uncommitted changes of your own"), "{why}");

        sh_git(dir, &["checkout", "-q", "-b", "feature"]);
        let why = commit_project(&CliGit, dir, &[], None, &[]).unwrap_err();
        assert_eq!(
            why,
            "the main checkout is on feature, not the default branch master"
        );
        sh_git(dir, &["checkout", "-q", "--detach"]);
        let why = commit_project(&CliGit, dir, &[], None, &[]).unwrap_err();
        assert_eq!(why, "the main checkout has a detached HEAD");

        // Not a repository at all.
        let plain = tempfile::tempdir().unwrap();
        assert!(
            foreign_edits(&CliGit, plain.path())
                .unwrap_err()
                .starts_with("git: ")
        );
    }

    #[test]
    fn commit_messages_name_the_change() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let pins = BTreeMap::from([(
            "godot".to_string(),
            Pin {
                version: "0.1.0".into(),
                ..Pin::default()
            },
        )]);
        std::fs::create_dir_all(dir.join(".vibe")).unwrap();
        std::fs::write(
            dir.join(vibe_plugin::PROJECT_PLUGINS_PATH),
            project_file_text(&["godot".into()], &pins),
        )
        .unwrap();
        assert_eq!(
            commit_message(dir, &[], None),
            "Enable the godot plugin 0.1.0 (Vibe IDE)\n"
        );
        assert_eq!(
            commit_message(
                dir,
                &["godot".into(), "unity".into()],
                Some(&vec!["editor".into(), "play".into()])
            ),
            "Disable the unity plugin (Vibe IDE)\n\nRun targets in .vibe/run.toml: editor, play.\n"
        );
        assert_eq!(
            commit_message(dir, &["godot".into()], None),
            "Update the project's plugins (Vibe IDE)\n"
        );
    }

    #[test]
    fn suggestions_skip_enabled_plugins() {
        let tmp = tempfile::tempdir().unwrap();
        let plugins = tmp.path().join("plugins");
        std::fs::create_dir_all(plugins.join("hello")).unwrap();
        std::fs::write(plugins.join("hello/plugin.toml"), HELLO).unwrap();
        let wt = tmp.path().join("proj");
        std::fs::create_dir_all(&wt).unwrap();
        let set = PluginSet::scan(&plugins);

        let p = project_plugins(&set, "p", "proj", &wt);
        assert!(p.suggested.is_empty());
        std::fs::write(wt.join("hello.txt"), "hi").unwrap();
        let p = project_plugins(&set, "p", "proj", &wt);
        assert_eq!(p.suggested, vec!["hello".to_string()]);
        write_project(&wt, &["hello".into()], &set).unwrap();
        let p = project_plugins(&set, "p", "proj", &wt);
        assert!(p.suggested.is_empty());
        assert_eq!(p.enabled, vec!["hello".to_string()]);
    }

    #[test]
    fn bundled_plugins_install_once_and_follow_upgrades() {
        let tmp = tempfile::tempdir().unwrap();
        let bundled = tmp.path().join("bundled");
        let src = bundled.join("hello");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("plugin.toml"), HELLO).unwrap();
        std::fs::create_dir_all(bundled.join("broken")).unwrap();
        let plugins = tmp.path().join("state/plugins");

        // First start: installed (from the bundle's folder).
        let done = seed_bundled_in(&git(), &plugins, &bundled);
        assert!(
            done.iter()
                .any(|l| l == "installed bundled plugin hello 0.1.0"),
            "{done:?}"
        );
        assert!(done.iter().any(|l| l.contains("broken")), "{done:?}");
        let set = PluginSet::scan(&plugins);
        assert_eq!(set.plugins.len(), 1, "{set:?}");
        assert!(
            set.broken.is_empty(),
            "the record file isn't a plugin: {set:?}"
        );
        let source = crate::platform::canonical(&src)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert_eq!(read_source(&plugins.join("hello")).unwrap().source, source);

        // Same version: nothing to do.
        assert!(
            seed_bundled_in(&git(), &plugins, &bundled)
                .iter()
                .all(|l| l.contains("broken"))
        );

        // An upgrade ships a new version: the copy follows.
        std::fs::write(src.join("plugin.toml"), HELLO.replace("0.1.0", "0.2.0")).unwrap();
        let done = seed_bundled_in(&git(), &plugins, &bundled);
        assert!(
            done.iter()
                .any(|l| l == "updated bundled plugin hello to 0.2.0"),
            "{done:?}"
        );
        assert_eq!(
            PluginSet::scan(&plugins).plugins[0].manifest.version,
            "0.2.0"
        );

        // Removed by the user: stays removed.
        remove_in(&plugins, "hello").unwrap();
        seed_bundled_in(&git(), &plugins, &bundled);
        assert!(!plugins.join("hello").exists());

        // A plugin of that name from elsewhere is left alone.
        let other = tmp.path().join("other-state/plugins");
        let mine = tmp.path().join("mine");
        std::fs::create_dir_all(&mine).unwrap();
        std::fs::write(mine.join("plugin.toml"), HELLO.replace("0.1.0", "9.0.0")).unwrap();
        install_in(&git(), &other, &mine.to_string_lossy()).unwrap();
        seed_bundled_in(&git(), &other, &bundled);
        assert_eq!(PluginSet::scan(&other).plugins[0].manifest.version, "9.0.0");
    }

    /// `plugins/unity` installs like any folder (what the installers ship).
    #[test]
    fn the_unity_plugin_installs_from_its_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_plugins = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins");
        let plugins = tmp.path().join("plugins");
        let done = seed_bundled_in(&git(), &plugins, &repo_plugins);
        assert!(
            done.iter()
                .any(|l| l.starts_with("installed bundled plugin unity ")),
            "{done:?}"
        );
        let set = PluginSet::scan(&plugins);
        assert!(set.broken.is_empty(), "{set:?}");
        let unity = set.get("unity").unwrap();
        assert!(unity.dir.join("scripts/unity.ps1").is_file());
        assert!(
            unity
                .claude_plugin_dir()
                .unwrap()
                .join(".mcp.json")
                .is_file()
        );

        // Enabling it on a fresh Unity project scaffolds its targets.
        let game = tmp.path().join("game");
        std::fs::create_dir_all(game.join("ProjectSettings")).unwrap();
        std::fs::write(game.join("ProjectSettings/ProjectVersion.txt"), "x").unwrap();
        write_project(&game, &["unity".into()], &set).unwrap();
        let (by, targets) = write_run_scaffold(&set, &game, &[]).unwrap();
        assert_eq!(by, ["unity"]);
        assert_eq!(
            targets,
            ["editor", "play", "build", "tests", "pipeline", "git-setup"]
        );
        let p = vibe_run::load(&game).unwrap().unwrap();
        let modules = vibe_run::Modules::for_worktree(&set, &game).unwrap();
        for t in &p.targets {
            assert_eq!(modules.run_on(t), vibe_run::RunOn::Host, "{}", t.name);
        }
        // Already enabled before: nothing more.
        std::fs::remove_file(game.join(vibe_run::PROFILE_PATH)).unwrap();
        assert_eq!(write_run_scaffold(&set, &game, &["unity".into()]), None);
        assert!(!game.join(vibe_run::PROFILE_PATH).exists());
    }
}
