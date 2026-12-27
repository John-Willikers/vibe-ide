//! Key setup's pure parts (see `crate::ssh_keys`): reading `ssh -G`, the
//! `Permission denied (...)` method list, which key file to use, the
//! remote install script and the hints shown when a step fails.

use std::path::{Path, PathBuf};

/// What `ssh -G <host>` resolved for a host (an alias from `~/.ssh/config`
/// or a plain `user@host`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HostConfig {
    /// The real host name or address to connect to.
    pub hostname: String,
    pub user: String,
    pub port: u16,
    /// `identityfile` entries, as ssh prints them (`~/.ssh/id_rsa`).
    pub identity_files: Vec<String>,
    /// `userknownhostsfile` entries.
    pub user_known_hosts: Vec<String>,
    /// `hostkeyalias`: the name the host key is recorded under.
    pub host_key_alias: Option<String>,
    /// `proxyjump` or `proxycommand`, when set (not supported here).
    pub proxy: Option<String>,
}

impl HostConfig {
    /// The name and port the host key is recorded under in known_hosts
    /// (the `hostkeyalias` when set, else the host name).
    pub fn known_hosts_name(&self) -> &str {
        self.host_key_alias.as_deref().unwrap_or(&self.hostname)
    }
}

/// Parses `ssh -G` output (`keyword value` lines, lowercase keywords; CRLF
/// on Win32-OpenSSH). `None` without a `hostname` line. A missing or bad
/// `port` is 22; `none` proxies count as unset.
pub fn parse_ssh_g(text: &str) -> Option<HostConfig> {
    let mut cfg = HostConfig {
        port: 22,
        ..HostConfig::default()
    };
    let mut have_host = false;
    for line in text.lines() {
        let line = line.trim();
        let Some((key, value)) = line.split_once(char::is_whitespace) else {
            continue;
        };
        let value = value.trim();
        match key.to_ascii_lowercase().as_str() {
            "hostname" => {
                cfg.hostname = value.to_string();
                have_host = !value.is_empty();
            }
            "user" => cfg.user = value.to_string(),
            "port" => cfg.port = value.parse().unwrap_or(22),
            "identityfile" => cfg.identity_files.push(unquote(value).to_string()),
            "userknownhostsfile" => cfg
                .user_known_hosts
                .extend(split_paths(value).into_iter().map(str::to_string)),
            "hostkeyalias" if !value.eq_ignore_ascii_case("none") => {
                cfg.host_key_alias = Some(value.to_string())
            }
            "proxyjump" | "proxycommand" if !value.eq_ignore_ascii_case("none") => {
                cfg.proxy = Some(format!("{key} {value}"))
            }
            _ => {}
        }
    }
    have_host.then_some(cfg)
}

fn unquote(s: &str) -> &str {
    s.strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(s)
}

/// Space-separated paths, where a `"…"` path may hold spaces.
fn split_paths(value: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = value.trim();
    while !rest.is_empty() {
        if let Some(r) = rest.strip_prefix('"') {
            let end = r.find('"').unwrap_or(r.len());
            out.push(&r[..end]);
            rest = r.get(end + 1..).unwrap_or("").trim_start();
        } else {
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            out.push(&rest[..end]);
            rest = rest[end..].trim_start();
        }
    }
    out
}

/// The auth methods a server offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AuthMethods {
    pub publickey: bool,
    pub password: bool,
    pub keyboard_interactive: bool,
}

impl AuthMethods {
    /// A password (or keyboard-interactive) login is possible, so the key
    /// can be installed.
    pub fn can_install(&self) -> bool {
        self.password || self.keyboard_interactive
    }
}

/// The method list from ssh's `user@host: Permission denied
/// (publickey,password,keyboard-interactive).` line, if there is one.
pub fn parse_denied_methods(stderr: &str) -> Option<AuthMethods> {
    let line = stderr.lines().find(|l| l.contains("Permission denied ("))?;
    let start = line.find("Permission denied (")? + "Permission denied (".len();
    let list = &line[start..];
    let list = &list[..list.find(')')?];
    // ssh method names only (`publickey,gssapi-with-mic`), not an OS error
    // such as `Permission denied (os error 13)`.
    let is_method = |m: &str| {
        !m.is_empty()
            && m.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "-@.".contains(c))
    };
    if !list.split(',').all(is_method) {
        return None;
    }
    let mut methods = AuthMethods::default();
    for m in list.split(',').map(str::trim) {
        match m {
            "publickey" => methods.publickey = true,
            "password" => methods.password = true,
            "keyboard-interactive" => methods.keyboard_interactive = true,
            _ => {}
        }
    }
    Some(methods)
}

/// The key files OpenSSH tries when none is configured, in its order.
const OPENSSH_DEFAULTS: [&str; 7] = [
    "id_rsa",
    "id_dsa",
    "id_ecdsa",
    "id_ecdsa_sk",
    "id_ed25519",
    "id_ed25519_sk",
    "id_xmss",
];

/// Our preference among the defaults (no passphrase-less hardware keys,
/// no DSA or XMSS).
pub const PREFERRED_KEYS: [&str; 3] = ["id_ed25519", "id_ecdsa", "id_rsa"];

/// True when `entry` is `~/.ssh/<one of OpenSSH's default names>`.
fn is_default_entry(entry: &str) -> bool {
    let entry = entry.replace('\\', "/");
    entry
        .strip_prefix("~/.ssh/")
        .is_some_and(|name| OPENSSH_DEFAULTS.contains(&name))
}

/// The key files to look at, in order: the configured `IdentityFile`s
/// (`ssh -G` lists only those when one is set), or, when ssh lists just
/// its defaults, [`PREFERRED_KEYS`]. Paths are expanded with `home`.
pub fn key_candidates(identity_files: &[String], home: &Path) -> Vec<PathBuf> {
    if identity_files.is_empty() || identity_files.iter().all(|e| is_default_entry(e)) {
        PREFERRED_KEYS
            .iter()
            .map(|n| home.join(".ssh").join(n))
            .collect()
    } else {
        identity_files
            .iter()
            .map(|e| expand_path(e, home))
            .collect()
    }
}

/// `~` / `%d` (home) expansion of an ssh path; other `%` tokens are left
/// alone.
pub fn expand_path(path: &str, home: &Path) -> PathBuf {
    let path = unquote(path);
    if let Some(rest) = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
        return home.join(rest);
    }
    if path == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = path
        .strip_prefix("%d/")
        .or_else(|| path.strip_prefix("%d\\"))
    {
        return home.join(rest);
    }
    PathBuf::from(path)
}

/// The first candidate with both its private file and its `.pub`.
pub fn pick_existing_key(
    candidates: &[PathBuf],
    exists: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    candidates
        .iter()
        .find(|p| exists(p) && exists(&pub_path(p)))
        .cloned()
}

/// Where a new key goes when [`pick_existing_key`] found none: the first
/// candidate (`~/.ssh/id_ed25519`, or the first configured
/// `IdentityFile`), unless its private or public file exists (a private
/// key without its `.pub`, say): then `None`, nothing is overwritten.
pub fn new_key_path(candidates: &[PathBuf], exists: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    candidates
        .first()
        .filter(|p| !exists(p) && !exists(&pub_path(p)))
        .cloned()
}

/// `<key>.pub`.
pub fn pub_path(key: &Path) -> PathBuf {
    let mut s = key.as_os_str().to_owned();
    s.push(".pub");
    PathBuf::from(s)
}

/// The new key's comment, `vibe-ide@<pc name>` (only `[A-Za-z0-9._-]` of
/// the name kept).
pub fn key_comment(pc_name: &str) -> String {
    let name: String = pc_name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        .collect();
    if name.is_empty() {
        "vibe-ide".into()
    } else {
        format!("vibe-ide@{name}")
    }
}

/// A `.pub` file's key line: its first non-empty line, which must look
/// like `<type> <base64> [comment]`.
pub fn parse_public_key(text: &str) -> Option<String> {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    let mut parts = line.split_whitespace();
    let kind = parts.next()?;
    let data = parts.next()?;
    let ok_kind = kind.starts_with("ssh-") || kind.starts_with("ecdsa-") || kind.starts_with("sk-");
    let ok_data = data
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='));
    (ok_kind && ok_data).then(|| line.to_string())
}

/// A key line's type, short (`ssh-ed25519` → `ED25519`,
/// `ecdsa-sha2-nistp256` → `ECDSA`, `sk-ssh-ed25519@openssh.com` →
/// `ED25519-SK`), and its comment (empty when it has none).
pub fn key_summary(line: &str) -> (String, String) {
    let mut parts = line.split_whitespace();
    let kind = parts.next().unwrap_or_default();
    let _data = parts.next();
    let comment = parts.collect::<Vec<_>>().join(" ");
    let (sk, base) = match kind.strip_prefix("sk-") {
        Some(rest) => (true, rest.split('@').next().unwrap_or(rest)),
        None => (false, kind),
    };
    let short = match base {
        "ssh-ed25519" => "ED25519".to_string(),
        "ssh-rsa" => "RSA".to_string(),
        "ssh-dss" => "DSA".to_string(),
        b if b.starts_with("ecdsa-") => "ECDSA".to_string(),
        b => b.strip_prefix("ssh-").unwrap_or(b).to_uppercase(),
    };
    (if sk { format!("{short}-SK") } else { short }, comment)
}

/// `<type> <base64>` of a key line (no comment): what the install script
/// looks for, so the same key under another comment is not added twice.
pub fn key_body(line: &str) -> String {
    line.split_whitespace()
        .take(2)
        .collect::<Vec<_>>()
        .join(" ")
}

/// [`install_script`]'s output when the key was already there.
pub const PRESENT: &str = "vibe-key-present";
/// [`install_script`]'s output when it appended the key.
pub const ADDED: &str = "vibe-key-added";

/// The remote script that appends `public_key` (a [`parse_public_key`]
/// line) to `~/.ssh/authorized_keys` unless it is there already (a final
/// newline is added first when the file lacks one). Run with `sh -c` (see
/// [`install_command`]). Prints [`PRESENT`] or [`ADDED`]; fails (non-zero)
/// when it can't write the file.
pub fn install_script(public_key: &str) -> String {
    let line = crate::bootstrap::sh_quote(public_key);
    let body = crate::bootstrap::sh_quote(&key_body(public_key));
    format!(
        "umask 077; mkdir -p ~/.ssh && touch ~/.ssh/authorized_keys && \
         if grep -qF {body} ~/.ssh/authorized_keys; then echo {PRESENT}; else \
         {{ [ -z \"$(tail -c 1 ~/.ssh/authorized_keys)\" ] || echo >> ~/.ssh/authorized_keys; }} && \
         echo {line} >> ~/.ssh/authorized_keys && echo {ADDED}; fi"
    )
}

/// The exec request for [`install_script`]: wrapped in `sh -c` so it runs
/// the same whatever the login shell is (fish, csh…).
pub fn install_command(public_key: &str) -> String {
    format!(
        "sh -c {}",
        crate::bootstrap::sh_quote(&install_script(public_key))
    )
}

/// What to tell the user when key login still fails after the key was
/// installed, from the verify run's stderr.
pub fn verify_hint(stderr: &str) -> String {
    if stderr.contains("Permission denied") {
        "The key was added to ~/.ssh/authorized_keys, but the server still refuses it. \
         Most often sshd's StrictModes rejects it because the home directory, ~/.ssh or \
         ~/.ssh/authorized_keys is writable by others: on the server run \
         `chmod go-w ~ && chmod 700 ~/.ssh && chmod 600 ~/.ssh/authorized_keys`. \
         Also check that sshd allows PubkeyAuthentication and reads ~/.ssh/authorized_keys \
         (AuthorizedKeysFile)."
            .into()
    } else if stderr.contains("Host key verification failed") {
        "The host key is not in known_hosts under the name ssh uses for this host. \
         Connect once from a terminal with `ssh <host>` to check and accept it."
            .into()
    } else {
        let last = last_line(stderr);
        if last.is_empty() {
            "Key login still fails after installing the key.".into()
        } else {
            format!("Key login still fails after installing the key: {last}")
        }
    }
}

/// ssh's stderr says the host couldn't be reached at all (bad name,
/// refused, timed out, no route), so asking it for its auth methods is
/// pointless.
pub fn is_unreachable(stderr: &str) -> bool {
    const SIGNS: [&str; 7] = [
        "Could not resolve hostname",
        "Name or service not known",
        "Connection refused",
        "Connection timed out",
        "Operation timed out",
        "No route to host",
        "Network is unreachable",
    ];
    SIGNS.iter().any(|s| stderr.contains(s))
}

/// The last non-empty line of ssh's stderr (its actual error; earlier
/// lines are warnings and banners).
pub fn last_line(stderr: &str) -> &str {
    stderr
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .unwrap_or("")
}

/// The error for a host behind a jump host or proxy command.
pub fn proxy_unsupported(host: &str, proxy: &str) -> String {
    format!(
        "{host} connects through a proxy ({proxy}), which automatic key setup doesn't \
         support. Install your key by hand: run `ssh-copy-id {host}` in a terminal."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn os_errors_are_not_a_method_list() {
        assert_eq!(
            parse_denied_methods("could not open /x: Permission denied (os error 13)"),
            None
        );
        assert_eq!(parse_denied_methods("Permission denied ()"), None);
        assert!(
            parse_denied_methods("me@box: Permission denied (publickey,gssapi-with-mic).")
                .is_some()
        );
    }

    #[test]
    fn unreachable_hosts() {
        for e in [
            "ssh: Could not resolve hostname nope: Name or service not known",
            "ssh: connect to host 10.0.0.9 port 22: Connection timed out",
            "ssh: connect to host box port 22: Connection refused",
            "ssh: connect to host box port 22: No route to host",
        ] {
            assert!(is_unreachable(e), "{e}");
        }
        assert!(!is_unreachable(
            "me@box: Permission denied (publickey,password)."
        ));
        assert!(!is_unreachable("Host key verification failed."));
    }

    const LINUX_G: &str = "\
user ubuntu
hostname 10.0.0.5
port 2222
addressfamily any
batchmode no
identityfile ~/.ssh/id_rsa
identityfile ~/.ssh/id_dsa
identityfile ~/.ssh/id_ecdsa
identityfile ~/.ssh/id_ecdsa_sk
identityfile ~/.ssh/id_ed25519
identityfile ~/.ssh/id_ed25519_sk
identityfile ~/.ssh/id_xmss
globalknownhostsfile /etc/ssh/ssh_known_hosts /etc/ssh/ssh_known_hosts2
userknownhostsfile ~/.ssh/known_hosts ~/.ssh/known_hosts2
stricthostkeychecking ask
";

    // Win32-OpenSSH 8.1 (Windows 10): CRLF, the same defaults, the
    // program-data global file.
    const WIN32_G: &str = "user john\r\nhostname devbox.lan\r\nport 22\r\n\
identityfile ~/.ssh/id_rsa\r\nidentityfile ~/.ssh/id_dsa\r\nidentityfile ~/.ssh/id_ecdsa\r\n\
identityfile ~/.ssh/id_ed25519\r\nidentityfile ~/.ssh/id_xmss\r\n\
globalknownhostsfile __PROGRAMDATA__\\ssh/ssh_known_hosts __PROGRAMDATA__\\ssh/ssh_known_hosts2\r\n\
userknownhostsfile ~/.ssh/known_hosts ~/.ssh/known_hosts2\r\n\
proxycommand none\r\n";

    #[test]
    fn parses_linux_ssh_g() {
        let c = parse_ssh_g(LINUX_G).unwrap();
        assert_eq!(c.hostname, "10.0.0.5");
        assert_eq!(c.user, "ubuntu");
        assert_eq!(c.port, 2222);
        assert_eq!(c.identity_files.len(), 7);
        assert_eq!(c.identity_files[0], "~/.ssh/id_rsa");
        assert_eq!(
            c.user_known_hosts,
            ["~/.ssh/known_hosts", "~/.ssh/known_hosts2"]
        );
        assert_eq!(c.proxy, None);
        assert_eq!(c.known_hosts_name(), "10.0.0.5");
    }

    #[test]
    fn parses_win32_ssh_g() {
        let c = parse_ssh_g(WIN32_G).unwrap();
        assert_eq!(c.hostname, "devbox.lan");
        assert_eq!(c.user, "john");
        assert_eq!(c.port, 22);
        assert_eq!(c.identity_files.len(), 5);
        assert_eq!(c.user_known_hosts[0], "~/.ssh/known_hosts");
        assert_eq!(c.proxy, None, "`proxycommand none` is no proxy");
    }

    #[test]
    fn spots_proxies_and_aliases() {
        let c = parse_ssh_g("hostname inner\nproxyjump bastion\nhostkeyalias inner-key\n").unwrap();
        assert_eq!(c.proxy.as_deref(), Some("proxyjump bastion"));
        assert_eq!(c.known_hosts_name(), "inner-key");
        let c = parse_ssh_g("hostname x\nproxycommand nc -X 5 %h %p\n").unwrap();
        assert_eq!(c.proxy.as_deref(), Some("proxycommand nc -X 5 %h %p"));
        assert_eq!(c.port, 22, "default port");
        assert!(parse_ssh_g("user x\n").is_none(), "no hostname");
    }

    #[test]
    fn quoted_paths_keep_spaces() {
        let c = parse_ssh_g(
            "hostname h\nidentityfile \"C:\\Users\\John Doe\\.ssh\\work\"\n\
             userknownhostsfile \"C:\\Users\\John Doe\\.ssh\\known_hosts\" ~/.ssh/kh2\n",
        )
        .unwrap();
        assert_eq!(c.identity_files, [r"C:\Users\John Doe\.ssh\work"]);
        assert_eq!(
            c.user_known_hosts,
            [r"C:\Users\John Doe\.ssh\known_hosts", "~/.ssh/kh2"]
        );
    }

    #[test]
    fn parses_denied_method_lists() {
        let m = parse_denied_methods(
            "Warning: Permanently added 'x' (ED25519) to the list of known hosts.\n\
             ubuntu@10.0.0.5: Permission denied (publickey,password,keyboard-interactive).\n",
        )
        .unwrap();
        assert_eq!(
            m,
            AuthMethods {
                publickey: true,
                password: true,
                keyboard_interactive: true
            }
        );
        assert!(m.can_install());
        // Win32-OpenSSH, CRLF.
        let m = parse_denied_methods(
            "john@devbox: Permission denied (publickey,keyboard-interactive).\r\n",
        )
        .unwrap();
        assert!(m.keyboard_interactive && !m.password && m.can_install());
        let m = parse_denied_methods("u@h: Permission denied (publickey).").unwrap();
        assert!(m.publickey && !m.can_install());
        let m =
            parse_denied_methods("u@h: Permission denied (publickey,gssapi-with-mic).").unwrap();
        assert!(!m.can_install());
        assert!(
            parse_denied_methods("ssh: connect to host h port 22: Connection refused").is_none()
        );
    }

    #[test]
    fn default_entries_use_our_preference() {
        let home = Path::new("/home/u");
        let c = parse_ssh_g(LINUX_G).unwrap();
        assert_eq!(
            key_candidates(&c.identity_files, home),
            [
                home.join(".ssh/id_ed25519"),
                home.join(".ssh/id_ecdsa"),
                home.join(".ssh/id_rsa")
            ]
        );
        let c = parse_ssh_g(WIN32_G).unwrap();
        assert_eq!(
            key_candidates(&c.identity_files, home)[0],
            home.join(".ssh/id_ed25519")
        );
        assert_eq!(key_candidates(&[], home).len(), 3);
    }

    #[test]
    fn configured_entries_come_as_given() {
        let home = Path::new("/home/u");
        let files = vec![
            "~/.ssh/work_key".to_string(),
            "/etc/keys/k".to_string(),
            "%d/.ssh/x".into(),
        ];
        assert_eq!(
            key_candidates(&files, home),
            [
                home.join(".ssh/work_key"),
                PathBuf::from("/etc/keys/k"),
                home.join(".ssh/x")
            ]
        );
    }

    #[test]
    fn picks_the_first_key_with_a_pub_file() {
        let home = Path::new("/h");
        let cands = key_candidates(&[], home);
        let have =
            |set: &'static [&'static str]| move |p: &Path| set.iter().any(|s| Path::new(s) == p);
        // ed25519 without its .pub doesn't count; ecdsa does.
        let exists = have(&[
            "/h/.ssh/id_ed25519",
            "/h/.ssh/id_ecdsa",
            "/h/.ssh/id_ecdsa.pub",
            "/h/.ssh/id_rsa",
            "/h/.ssh/id_rsa.pub",
        ]);
        assert_eq!(
            pick_existing_key(&cands, exists),
            Some(PathBuf::from("/h/.ssh/id_ecdsa"))
        );
        assert_eq!(pick_existing_key(&cands, have(&[])), None);
        // A new key goes to the first name, never over a taken one.
        assert_eq!(
            new_key_path(&cands, have(&[])),
            Some(PathBuf::from("/h/.ssh/id_ed25519"))
        );
        assert_eq!(new_key_path(&cands, have(&["/h/.ssh/id_ed25519"])), None);
        assert_eq!(
            new_key_path(&cands, have(&["/h/.ssh/id_ed25519.pub"])),
            None
        );
        let configured = [PathBuf::from("/k/work")];
        assert_eq!(
            new_key_path(&configured, have(&[])),
            Some(PathBuf::from("/k/work"))
        );
    }

    #[test]
    fn expands_home() {
        let home = Path::new("/home/u");
        assert_eq!(expand_path("~/.ssh/k", home), home.join(".ssh/k"));
        assert_eq!(expand_path("~\\.ssh\\k", home), home.join(".ssh\\k"));
        assert_eq!(expand_path("\"~/a b\"", home), home.join("a b"));
        assert_eq!(expand_path("/abs", home), PathBuf::from("/abs"));
        assert_eq!(
            pub_path(Path::new("/h/.ssh/id_rsa")),
            PathBuf::from("/h/.ssh/id_rsa.pub")
        );
    }

    #[test]
    fn key_comments_are_safe() {
        assert_eq!(key_comment("DESKTOP-AB12"), "vibe-ide@DESKTOP-AB12");
        assert_eq!(key_comment("my pc'; rm"), "vibe-ide@mypcrm");
        assert_eq!(key_comment(""), "vibe-ide");
    }

    #[test]
    fn parses_public_key_lines() {
        let k = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ vibe-ide@pc";
        assert_eq!(parse_public_key(&format!("\n{k}\r\n")).as_deref(), Some(k));
        assert_eq!(
            key_body(k),
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ"
        );
        assert!(parse_public_key("ecdsa-sha2-nistp256 AAAA=").is_some());
        assert!(parse_public_key("-----BEGIN OPENSSH PRIVATE KEY-----").is_none());
        assert!(parse_public_key("ssh-rsa AA'AA").is_none());
        assert!(parse_public_key("").is_none());
    }

    #[test]
    fn install_script_is_idempotent_and_quoted() {
        let k = "ssh-ed25519 AAAAB3 o'brien@pc";
        let s = install_script(k);
        assert!(s.starts_with("umask 077; mkdir -p ~/.ssh && touch ~/.ssh/authorized_keys"));
        assert!(s.contains("if grep -qF 'ssh-ed25519 AAAAB3' ~/.ssh/authorized_keys; then"));
        assert!(s.contains(r"echo 'ssh-ed25519 AAAAB3 o'\''brien@pc' >> ~/.ssh/authorized_keys"));
        assert!(install_command(k).starts_with("sh -c 'umask 077;"));
    }

    #[cfg(unix)]
    #[test]
    fn install_script_runs_in_sh() {
        let dir = tempfile::tempdir().unwrap();
        let k = "ssh-ed25519 AAAAB3NzaKEY vibe-ide@pc";
        let ssh = dir.path().join(".ssh");
        std::fs::create_dir_all(&ssh).unwrap();
        // An existing file without a final newline.
        std::fs::write(ssh.join("authorized_keys"), "ssh-rsa OTHER x").unwrap();
        for want in [ADDED, PRESENT] {
            let out = std::process::Command::new("sh")
                .args(["-c", &install_script(k)])
                .env("HOME", dir.path())
                .output()
                .unwrap();
            assert!(out.status.success());
            assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), want);
        }
        let text = std::fs::read_to_string(ssh.join("authorized_keys")).unwrap();
        assert_eq!(text, format!("ssh-rsa OTHER x\n{k}\n"));
        // The same key under another comment counts as there.
        let ok = std::process::Command::new("sh")
            .args(["-c", &install_script("ssh-ed25519 AAAAB3NzaKEY other")])
            .env("HOME", dir.path())
            .output()
            .unwrap();
        assert!(ok.status.success());
        assert_eq!(String::from_utf8_lossy(&ok.stdout).trim(), PRESENT);
        assert_eq!(
            std::fs::read_to_string(ssh.join("authorized_keys")).unwrap(),
            text
        );
    }

    #[test]
    fn hints() {
        assert!(verify_hint("u@h: Permission denied (publickey).").contains("StrictModes"));
        assert!(verify_hint("Host key verification failed.").contains("known_hosts"));
        assert!(
            verify_hint("banner\nssh: connect to host h port 22: Connection refused\n")
                .ends_with("Connection refused")
        );
        assert_eq!(last_line("a\n\nb\n\n"), "b");
        assert!(proxy_unsupported("box", "proxyjump bastion").contains("ssh-copy-id box"));
    }

    #[test]
    fn key_summary_shortens_the_type_and_keeps_the_comment() {
        assert_eq!(
            key_summary("ssh-ed25519 AAAA me@pc"),
            ("ED25519".into(), "me@pc".into())
        );
        assert_eq!(key_summary("ssh-rsa AAAA"), ("RSA".into(), String::new()));
        assert_eq!(
            key_summary("ecdsa-sha2-nistp256 AAAA= a b"),
            ("ECDSA".into(), "a b".into())
        );
        assert_eq!(
            key_summary("sk-ssh-ed25519@openssh.com AAAA yubi"),
            ("ED25519-SK".into(), "yubi".into())
        );
        assert_eq!(
            key_summary("sk-ecdsa-sha2-nistp256@openssh.com AAAA"),
            ("ECDSA-SK".into(), String::new())
        );
    }
}
