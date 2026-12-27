//! Server setup decisions (no gpui): what each fix is called, which
//! problems open Settings → Server setup by themselves, and how a
//! readiness item looks.

use vibe_proto::{Readiness, ReadinessItem, ReadinessState, SetupAction};

/// Items that stop sessions from working: when one of these needs
/// attention right after connecting, Settings → Server setup opens by
/// itself (once per host per app run). The rest only light the top-bar
/// pill.
pub const BLOCKING: [&str; 3] = ["git", "claude", "claude-login"];

/// Should the setup screen open by itself for this check?
pub fn should_auto_open(r: &Readiness) -> bool {
    r.items
        .iter()
        .any(|i| BLOCKING.contains(&i.id.as_str()) && i.state.needs_attention())
}

/// How many items want the user's attention (for the top-bar pill).
pub fn attention_count(r: &Readiness) -> usize {
    r.items.iter().filter(|i| i.state.needs_attention()).count()
}

/// The top-bar pill's text, when something needs attention.
pub fn pill_label(r: &Readiness) -> Option<String> {
    match attention_count(r) {
        0 => None,
        1 => Some("Setup: 1 to fix".into()),
        n => Some(format!("Setup: {n} to fix")),
    }
}

/// A button's label for `action` on `item` (an item that is already fine
/// offers softer wording: "Switch account" rather than "Log in"). A plugin
/// requirement's button says what its `action` says, "Install" otherwise.
pub fn action_label(action: SetupAction, item: &ReadinessItem) -> String {
    if action == SetupAction::InstallPluginRequirement
        && let Some(label) = item
            .action_label
            .as_deref()
            .filter(|l| !l.trim().is_empty())
    {
        return label.to_string();
    }
    builtin_action_label(action, item.state == ReadinessState::Ok).to_string()
}

fn builtin_action_label(action: SetupAction, ok: bool) -> &'static str {
    match action {
        SetupAction::InstallClaude => "Install Claude Code",
        SetupAction::UpdateClaude => "Update",
        SetupAction::LoginClaude if ok => "Switch account",
        SetupAction::LoginClaude => "Log in with Claude",
        SetupAction::LoginClaudeConsole => "Use a Console account",
        SetupAction::ClaudeSetupToken => "Long-lived token",
        SetupAction::ConnectGitHub => "Connect GitHub",
        SetupAction::ShareGitHubWithGit => "Use it for git",
        SetupAction::SetGitIdentity if ok => "Change",
        SetupAction::SetGitIdentity => "Set name & email",
        SetupAction::InstallGit => "Install Git for Windows",
        SetupAction::InstallGitHubCli => "Install GitHub CLI",
        SetupAction::InstallDocker => "Install Docker Desktop",
        SetupAction::InstallPluginRequirement => "Install",
        SetupAction::DisablePasswordLogin => "Turn off password login",
    }
}

/// The first action is the recommended one, unless the item is fine.
pub fn is_primary(index: usize, item: &ReadinessItem) -> bool {
    index == 0 && item.state != ReadinessState::Ok
}

/// What an action does, as a tooltip.
pub fn action_hint(action: SetupAction) -> &'static str {
    match action {
        SetupAction::InstallClaude => {
            "Runs the official installer (curl -fsSL https://claude.ai/install.sh | bash; install.ps1 on Windows) in a terminal on the server."
        }
        SetupAction::UpdateClaude => "Runs `claude update` on the server.",
        SetupAction::LoginClaude => {
            "Runs `claude auth login`: open the sign-in page, then paste the code it shows into the terminal."
        }
        SetupAction::LoginClaudeConsole => {
            "Runs `claude auth login --console`: an Anthropic Console account, billed by API usage."
        }
        SetupAction::ClaudeSetupToken => {
            "Runs `claude setup-token`: a long-lived token, for servers without a browser login."
        }
        SetupAction::ConnectGitHub => {
            "Logs the server's GitHub CLI in: you enter a short code on github.com."
        }
        SetupAction::ShareGitHubWithGit => {
            "Runs `gh auth setup-git`, so git push and clone over HTTPS sign in as your GitHub account."
        }
        SetupAction::SetGitIdentity => "git config --global user.name / user.email on the server.",
        SetupAction::InstallGit => {
            "Runs `winget install Git.Git` in a terminal: git, plus the Git Bash Claude Code needs on Windows."
        }
        SetupAction::InstallGitHubCli => "Runs `winget install GitHub.cli` in a terminal.",
        SetupAction::InstallDocker => {
            "Runs `winget install Docker.DockerDesktop` in a terminal (it may ask to sign out or restart)."
        }
        SetupAction::InstallPluginRequirement => {
            "Runs the plugin's install command for the server's OS in a terminal on the server."
        }
        SetupAction::DisablePasswordLogin => {
            "Adds /etc/ssh/sshd_config.d/00-vibe-no-passwords.conf (it asks for sudo in a terminal on the server), checks it with `sshd -t` and reloads ssh. Open sessions stay connected."
        }
    }
}

/// The built-in readiness items, then each plugin's requirements under
/// its name.
pub type Grouped<'a> = (
    Vec<&'a ReadinessItem>,
    Vec<(&'a str, Vec<&'a ReadinessItem>)>,
);

/// The readiness items split for the Setup view: the built-in ones, then
/// each plugin's requirements under its name, in the daemon's order.
pub fn grouped(items: &[ReadinessItem]) -> Grouped<'_> {
    let mut builtin = Vec::new();
    let mut groups: Vec<(&str, Vec<&ReadinessItem>)> = Vec::new();
    for item in items {
        match item.group.as_deref() {
            None => builtin.push(item),
            Some(g) => match groups.iter_mut().find(|(name, _)| *name == g) {
                Some((_, list)) => list.push(item),
                None => groups.push((g, vec![item])),
            },
        }
    }
    (builtin, groups)
}

/// The plugin and requirement id of a plugin requirement's item (its id
/// is `<plugin>/<requirement>`).
pub fn plugin_requirement(item: &ReadinessItem) -> Option<(String, String)> {
    let plugin = item.group.as_deref()?;
    let req = item.id.strip_prefix(plugin)?.strip_prefix('/')?;
    Some((plugin.to_string(), req.to_string()))
}

/// A setup terminal's command for its header: `$ ` and the first line
/// (an install prompt runs over many), `…` when there is more.
pub fn command_line(command: &str) -> String {
    let mut lines = command.lines();
    let first = lines.next().unwrap_or_default();
    if lines.next().is_some() {
        format!("$ {first}…")
    } else {
        format!("$ {first}")
    }
}

/// The "Password login is on" tip's readiness item (added by the GUI, not
/// the daemon: see [`password_item`]).
pub const PASSWORD_ITEM: &str = "ssh-password-login";
pub const PASSWORD_TITLE: &str = "Password login is on";
/// The tip's hover text.
pub const PASSWORD_TIP: &str = "Bots try passwords on every public server around the clock. \
     You log in with a key now, so turning passwords off closes that door.";
/// How to turn it off by hand (servers the button doesn't handle).
pub const PASSWORD_DOCS: &str =
    "https://github.com/John-Willikers/vibe-ide/blob/master/docs/ssh-password-login.md";

/// What a server runs, from `uname -sr` over ssh.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerOs {
    Linux,
    /// Linux in WSL: its ssh server is usually Windows' own, so the
    /// button's `systemctl reload` wouldn't apply.
    Wsl,
    /// macOS, BSD, Windows (no `uname`), anything else.
    Other,
}

pub fn server_os(uname_sr: &str) -> ServerOs {
    let mut words = uname_sr.split_whitespace();
    match (words.next(), words.next()) {
        (Some("Linux"), Some(release))
            if release.to_ascii_lowercase().contains("microsoft") || release.contains("WSL") =>
        {
            ServerOs::Wsl
        }
        (Some("Linux"), _) => ServerOs::Linux,
        _ => ServerOs::Other,
    }
}

/// The ssh host's password login, as the background check found it (it
/// only runs where key login works).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PasswordLogin {
    /// `password` or `keyboard-interactive` is still offered.
    pub on: bool,
    pub os: ServerOs,
}

impl PasswordLogin {
    /// The one-click fix only exists for plain Linux servers; the others
    /// get a link to the manual steps.
    pub fn can_fix(&self) -> bool {
        self.on && self.os == ServerOs::Linux
    }
}

/// The tip as a Server setup row: [`SetupAction::DisablePasswordLogin`] on
/// Linux, a docs link elsewhere. `None` when passwords are off. It is
/// optional: it never lights the pill or opens the screen.
pub fn password_item(p: &PasswordLogin) -> Option<ReadinessItem> {
    p.on.then(|| ReadinessItem {
        id: PASSWORD_ITEM.into(),
        title: PASSWORD_TITLE.into(),
        state: ReadinessState::Optional,
        detail: if p.can_fix() {
            "Your key login works, so the ssh server doesn't need passwords any more.".into()
        } else {
            "Your key login works, so the ssh server doesn't need passwords any more. \
             Turn them off in its sshd settings."
                .into()
        },
        actions: if p.can_fix() {
            vec![SetupAction::DisablePasswordLogin]
        } else {
            vec![]
        },
        group: None,
        link: (!p.can_fix()).then(|| PASSWORD_DOCS.to_string()),
        action_label: None,
    })
}

/// The label of an item's link button.
pub fn link_label(item: &ReadinessItem) -> &'static str {
    if item.id == PASSWORD_ITEM {
        "How to turn it off"
    } else {
        "How to install"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_os_from_uname() {
        assert_eq!(server_os("Linux 6.8.0-1012-aws"), ServerOs::Linux);
        assert_eq!(
            server_os("Linux 5.15.167.4-microsoft-standard-WSL2"),
            ServerOs::Wsl
        );
        assert_eq!(server_os("Darwin 24.1.0"), ServerOs::Other);
        assert_eq!(server_os("FreeBSD 14.1-RELEASE"), ServerOs::Other);
        assert_eq!(server_os(""), ServerOs::Other);
    }

    #[test]
    fn password_tip_offers_the_button_only_on_linux() {
        let off = PasswordLogin {
            on: false,
            os: ServerOs::Linux,
        };
        assert_eq!(password_item(&off), None);

        let linux = PasswordLogin {
            on: true,
            os: ServerOs::Linux,
        };
        let item = password_item(&linux).unwrap();
        assert_eq!(item.title, "Password login is on");
        assert_eq!(item.actions, [SetupAction::DisablePasswordLogin]);
        assert_eq!(item.link, None);
        // Gentle: never counted as something to fix.
        assert!(!item.state.needs_attention());
        assert_eq!(
            action_label(SetupAction::DisablePasswordLogin, &item),
            "Turn off password login"
        );

        for os in [ServerOs::Wsl, ServerOs::Other] {
            let item = password_item(&PasswordLogin { on: true, os }).unwrap();
            assert!(item.actions.is_empty(), "{os:?}");
            assert_eq!(item.link.as_deref(), Some(PASSWORD_DOCS));
            assert_eq!(link_label(&item), "How to turn it off");
        }
        assert!(PASSWORD_TIP.starts_with("Bots try passwords"));
    }

    fn item(id: &str, state: ReadinessState) -> ReadinessItem {
        ReadinessItem {
            id: id.into(),
            title: id.into(),
            state,
            detail: String::new(),
            actions: vec![],
            group: None,
            link: None,
            action_label: None,
        }
    }

    fn plugin_item(plugin: &str, req: &str) -> ReadinessItem {
        ReadinessItem {
            group: Some(plugin.into()),
            ..item(&format!("{plugin}/{req}"), ReadinessState::Missing)
        }
    }

    #[test]
    fn plugin_requirements_group_after_the_builtins() {
        let items = vec![
            item("git", ReadinessState::Ok),
            plugin_item("unity", "hub"),
            item("node", ReadinessState::Optional),
            plugin_item("hello", "git"),
            plugin_item("unity", "editor"),
        ];
        let (builtin, groups) = grouped(&items);
        let ids = |v: &[&ReadinessItem]| v.iter().map(|i| i.id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(&builtin), ["git", "node"]);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].0, "unity");
        assert_eq!(ids(&groups[0].1), ["unity/hub", "unity/editor"]);
        assert_eq!(groups[1].0, "hello");

        assert_eq!(
            plugin_requirement(&items[1]),
            Some(("unity".into(), "hub".into()))
        );
        assert_eq!(plugin_requirement(&items[0]), None);
        // A missing plugin requirement lights the pill too.
        assert_eq!(attention_count(&readiness(items)), 3);
    }

    fn readiness(items: Vec<ReadinessItem>) -> Readiness {
        Readiness {
            items,
            checked_at: 0,
        }
    }

    #[test]
    fn only_blocking_problems_open_the_screen() {
        let r = readiness(vec![
            item("claude", ReadinessState::Ok),
            item("claude-login", ReadinessState::Ok),
            item("github", ReadinessState::NeedsLogin),
            item("node", ReadinessState::Optional),
        ]);
        assert!(!should_auto_open(&r));
        assert_eq!(attention_count(&r), 1);
        assert_eq!(pill_label(&r).as_deref(), Some("Setup: 1 to fix"));

        let r = readiness(vec![
            item("claude", ReadinessState::Missing),
            item("git-identity", ReadinessState::Warning),
        ]);
        assert!(should_auto_open(&r));
        assert_eq!(pill_label(&r).as_deref(), Some("Setup: 2 to fix"));

        let r = readiness(vec![item("node", ReadinessState::Optional)]);
        assert_eq!(pill_label(&r), None);
    }

    #[test]
    fn labels_soften_when_fine() {
        let ok = item("claude-login", ReadinessState::Ok);
        let bad = item("claude-login", ReadinessState::NeedsLogin);
        assert_eq!(
            action_label(SetupAction::LoginClaude, &ok),
            "Switch account"
        );
        assert_eq!(
            action_label(SetupAction::LoginClaude, &bad),
            "Log in with Claude"
        );
        assert!(is_primary(0, &bad));
        assert!(!is_primary(0, &ok));
        assert!(!is_primary(1, &bad));
    }

    #[test]
    fn plugin_requirements_use_their_action_label() {
        let plain = plugin_item("unity", "unity-hub");
        assert_eq!(
            action_label(SetupAction::InstallPluginRequirement, &plain),
            "Install"
        );
        let sign_in = ReadinessItem {
            action_label: Some("Sign in to Unity".into()),
            ..plugin_item("unity", "unity-account")
        };
        assert_eq!(
            action_label(SetupAction::InstallPluginRequirement, &sign_in),
            "Sign in to Unity"
        );
        // Only the plugin button takes it.
        assert_eq!(
            action_label(SetupAction::LoginClaude, &sign_in),
            "Log in with Claude"
        );
    }

    #[test]
    fn command_lines_show_the_first_line() {
        assert_eq!(command_line("claude auth login"), "$ claude auth login");
        assert_eq!(
            command_line("claude 'Install\n\n1. Read'"),
            "$ claude 'Install…"
        );
    }
}
