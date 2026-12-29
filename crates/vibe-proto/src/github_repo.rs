//! What the user typed into "Import from GitHub" ([`ClientMsg::ImportGithubProject`]),
//! as a canonical `owner/repo`. Shared by the daemon (which clones it) and
//! the GUI (which checks it as you type and suggests the folder name).
//!
//! [`ClientMsg::ImportGithubProject`]: crate::ClientMsg::ImportGithubProject

/// Longest GitHub owner or repo name.
const MAX_PART: usize = 100;

/// `owner/repo` from `owner/repo`, `github.com/owner/repo`,
/// `https://github.com/owner/repo(.git)` (a browser URL deeper into the
/// repo, like `.../tree/main`, works too), `git@github.com:owner/repo.git`
/// or `ssh://git@github.com/owner/repo`. The error says what is wrong, in
/// words fit for the user.
pub fn parse_github_repo(input: &str) -> Result<String, String> {
    let input = input.trim();
    if input.is_empty() {
        return Err("Type a repo as owner/repo, or paste its GitHub URL.".into());
    }
    let (host, path, deep_ok) = if let Some((scheme, rest)) = input.split_once("://") {
        let scheme = scheme.to_ascii_lowercase();
        if !matches!(scheme.as_str(), "https" | "http" | "ssh" | "git") {
            return Err(format!("{scheme}:// URLs can't be imported."));
        }
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        let host = authority.rsplit('@').next().unwrap_or(authority);
        let host = host.split(':').next().unwrap_or(host);
        // Only a web URL can point deeper into the repo (`/tree/main`).
        (Some(host), path, scheme.starts_with("http"))
    } else if let Some((left, path)) = input.split_once(':')
        && !left.contains('/')
    {
        // scp-like: [user@]host:owner/repo
        (Some(left.rsplit('@').next().unwrap_or(left)), path, false)
    } else if let Some((first, rest)) = input.split_once('/')
        && first.contains('.')
        && !first.starts_with('.')
    {
        // `github.com/owner/repo`, no scheme.
        (Some(first), rest, true)
    } else {
        (None, input, false)
    };
    if let Some(host) = host {
        let host = host.to_ascii_lowercase();
        if host != "github.com" && host != "www.github.com" {
            let shown = if host.is_empty() { "that host" } else { &host };
            return Err(format!(
                "Only GitHub repos can be imported, not {shown} ones."
            ));
        }
    }
    let path = path.split(['?', '#']).next().unwrap_or_default();
    let mut parts = path.split('/').filter(|p| !p.is_empty());
    let (Some(owner), Some(repo)) = (parts.next(), parts.next()) else {
        return Err("Name the repo as owner/repo.".into());
    };
    if parts.next().is_some() && !deep_ok {
        return Err("Name the repo as owner/repo.".into());
    }
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    if !valid_part(owner) || !valid_part(repo) {
        return Err(format!(
            "{owner}/{repo} isn't a valid GitHub repo name (letters, digits, '.', '-' and '_')."
        ));
    }
    Ok(format!("{owner}/{repo}"))
}

/// The project folder an imported `owner/repo` gets by default: the repo's
/// name, made a valid project name (no leading `.` or `-`, no reserved
/// `ext-` prefix).
pub fn default_folder_name(full_name: &str) -> String {
    let repo = full_name.rsplit('/').next().unwrap_or(full_name);
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    let mut name: String = repo
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_start_matches(['.', '-'])
        .to_string();
    if name.starts_with("ext-") {
        name.insert_str(0, "gh-");
    }
    name.truncate(MAX_PART);
    if name.is_empty() { "repo".into() } else { name }
}

fn valid_part(p: &str) -> bool {
    !p.is_empty()
        && p.len() <= MAX_PART
        && p != "."
        && p != ".."
        && p.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_every_spelling_of_a_repo() {
        for input in [
            "octo/hello",
            "  octo/hello  ",
            "octo/hello.git",
            "github.com/octo/hello",
            "https://github.com/octo/hello",
            "https://github.com/octo/hello/",
            "https://github.com/octo/hello.git",
            "http://www.github.com/octo/hello",
            "HTTPS://GitHub.com/octo/hello",
            "https://user:token@github.com/octo/hello.git",
            "https://github.com/octo/hello/tree/main/src",
            "https://github.com/octo/hello?tab=readme",
            "git@github.com:octo/hello.git",
            "git@github.com:octo/hello",
            "ssh://git@github.com/octo/hello.git",
            "ssh://git@github.com:22/octo/hello",
        ] {
            assert_eq!(
                parse_github_repo(input).as_deref(),
                Ok("octo/hello"),
                "{input}"
            );
        }
        assert_eq!(parse_github_repo("a-b/c_d.e").as_deref(), Ok("a-b/c_d.e"));
    }

    #[test]
    fn refuses_other_hosts_and_junk() {
        let err = |s: &str| parse_github_repo(s).unwrap_err();
        assert!(err("").contains("owner/repo"));
        assert!(err("hello").contains("owner/repo"));
        assert!(err("octo/").contains("owner/repo"));
        assert!(err("https://github.com/octo").contains("owner/repo"));
        assert!(err("octo/hello/extra").contains("owner/repo"));
        assert!(err("git@github.com:octo/hello/extra").contains("owner/repo"));
        assert!(err("https://gitlab.com/octo/hello").contains("gitlab.com"));
        assert!(err("git@bitbucket.org:octo/hello.git").contains("bitbucket.org"));
        assert!(err("gitlab.com/octo/hello").contains("gitlab.com"));
        assert!(err("file:///tmp/repo").contains("file://"));
        assert!(err("octo/hel lo").contains("valid"));
        assert!(err("../etc").contains("valid"));
        assert!(err("octo/..").contains("valid"));
        assert!(err("octo/hello;rm -rf").contains("valid"));
    }

    #[test]
    fn folder_names_are_valid_project_names() {
        assert_eq!(default_folder_name("octo/hello"), "hello");
        assert_eq!(default_folder_name("octo/.github"), "github");
        assert_eq!(default_folder_name("octo/-x"), "x");
        assert_eq!(default_folder_name("octo/ext-tools"), "gh-ext-tools");
        assert_eq!(default_folder_name("octo/..."), "repo");
        assert_eq!(default_folder_name("hello"), "hello");
    }
}
