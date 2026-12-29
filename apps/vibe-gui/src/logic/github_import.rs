//! The "Import from GitHub" dialog's state, free of gpui: the repo list
//! (filtered as you type with [`fuzzy`](super::fuzzy)), the folder name that
//! follows the repo until edited, the clone's last progress line, and the
//! "Open it instead" offer when the folder is already a project.

use vibe_proto::github_repo::{default_folder_name, parse_github_repo};
use vibe_proto::{GithubRepoInfo, ProjectInfo};

use super::fuzzy::{self, Match};

/// Rows shown at most (the list is a picker, not a browser).
pub const MAX_ROWS: usize = 100;

#[derive(Debug, Default)]
pub struct GithubImport {
    /// What `ListGithubRepos` returned, newest first.
    pub repos: Vec<GithubRepoInfo>,
    /// `ListGithubRepos` is in flight.
    pub loading: bool,
    /// Why the list couldn't be loaded (no `gh`, logged out...).
    pub list_error: Option<String>,
    /// The user typed in the folder name box: stop following the repo.
    pub name_edited: bool,
    /// The canonical `owner/repo` being cloned now.
    pub cloning: Option<String>,
    /// Its last progress line.
    pub progress: Option<String>,
    /// Id of the existing project the chosen folder name clashes with.
    pub open_instead: Option<String>,
}

impl GithubImport {
    /// A fresh dialog, its list loading.
    pub fn loading() -> Self {
        Self {
            loading: true,
            ..Self::default()
        }
    }

    pub fn set_repos(&mut self, result: Result<Vec<GithubRepoInfo>, String>) {
        self.loading = false;
        match result {
            Ok(repos) => {
                self.repos = repos;
                self.list_error = None;
            }
            Err(e) => self.list_error = Some(e),
        }
    }

    /// Repos matching what's in the repo box, best first (all of them, in
    /// list order, while it's empty), at most [`MAX_ROWS`]. A pasted URL
    /// filters by the `owner/repo` it names.
    pub fn visible(&self, input: &str) -> Vec<(&GithubRepoInfo, Match)> {
        let query = parse_github_repo(input).unwrap_or_else(|_| input.trim().to_string());
        fuzzy::rank(
            &query,
            self.repos.iter().map(|r| r.full_name.as_str()),
            false,
        )
        .into_iter()
        .take(MAX_ROWS)
        .map(|(ix, m)| (&self.repos[ix], m))
        .collect()
    }

    /// The folder name to show for repo box text `input`, unless the user
    /// edited it: `None` leaves the name box alone.
    pub fn follow_name(&self, input: &str) -> Option<String> {
        if self.name_edited {
            return None;
        }
        Some(parse_github_repo(input).map_or_else(|_| String::new(), |r| default_folder_name(&r)))
    }

    /// Starting a clone of `repo`: clears the last attempt's leftovers.
    pub fn start(&mut self, repo: String) {
        self.cloning = Some(repo);
        self.progress = None;
        self.open_instead = None;
    }

    /// The clone ended (either way).
    pub fn finish(&mut self) {
        self.cloning = None;
        self.progress = None;
    }

    /// A pushed `ImportProgress`: kept when it is the clone we started.
    pub fn on_progress(&mut self, repo: &str, line: &str) -> bool {
        if self.cloning.as_deref() == Some(repo) {
            self.progress = Some(line.to_string());
            true
        } else {
            false
        }
    }
}

/// What to send for the dialog's boxes: `(owner/repo, folder name)`, or
/// the message to show instead. An empty name takes the repo's.
pub fn validate(input: &str, name: &str) -> Result<(String, String), String> {
    let repo = parse_github_repo(input)?;
    let name = match name.trim() {
        "" => default_folder_name(&repo),
        n => n.to_string(),
    };
    Ok((repo, name))
}

/// The project folder `name` already is (one in the projects root, which
/// is what an import would collide with).
pub fn existing_project<'a>(projects: &'a [ProjectInfo], name: &str) -> Option<&'a ProjectInfo> {
    projects.iter().find(|p| !p.external && p.id == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(name: &str) -> GithubRepoInfo {
        GithubRepoInfo {
            full_name: name.into(),
            description: String::new(),
            private: false,
            updated_at: String::new(),
            default_branch: Some("main".into()),
        }
    }

    fn names(st: &GithubImport, input: &str) -> Vec<String> {
        st.visible(input)
            .into_iter()
            .map(|(r, _)| r.full_name.clone())
            .collect()
    }

    fn project(id: &str, external: bool) -> ProjectInfo {
        ProjectInfo {
            id: id.into(),
            name: id.into(),
            path: format!("/p/{id}"),
            branch: None,
            active_sessions: 0,
            last_opened: None,
            external,
            default_agent: None,
            share_transcripts: false,
            storage: None,
        }
    }

    #[test]
    fn list_loads_or_explains() {
        let mut st = GithubImport::loading();
        assert!(st.loading);
        st.set_repos(Err("gh is not logged in on the server".into()));
        assert!(!st.loading);
        assert!(st.list_error.is_some());
        st.set_repos(Ok(vec![repo("octo/hello")]));
        assert!(st.list_error.is_none());
        assert_eq!(st.repos.len(), 1);
    }

    #[test]
    fn filters_fuzzily_and_by_pasted_urls() {
        let mut st = GithubImport::default();
        st.set_repos(Ok(vec![
            repo("acme/tool"),
            repo("octo/hello"),
            repo("octo/hello-world"),
        ]));
        assert_eq!(
            names(&st, ""),
            ["acme/tool", "octo/hello", "octo/hello-world"]
        );
        assert_eq!(names(&st, "hlo"), ["octo/hello", "octo/hello-world"]);
        assert_eq!(names(&st, "tool")[0], "acme/tool");
        assert_eq!(
            names(&st, "https://github.com/octo/hello.git")[0],
            "octo/hello"
        );
        assert!(names(&st, "zzz").is_empty());

        st.set_repos(Ok((0..300).map(|i| repo(&format!("o/r{i}"))).collect()));
        assert_eq!(st.visible("").len(), MAX_ROWS);
    }

    #[test]
    fn name_follows_the_repo_until_edited() {
        let mut st = GithubImport::default();
        assert_eq!(st.follow_name("octo/hello").as_deref(), Some("hello"));
        assert_eq!(
            st.follow_name("git@github.com:octo/.github.git").as_deref(),
            Some("github")
        );
        assert_eq!(st.follow_name("not a repo").as_deref(), Some(""));
        st.name_edited = true;
        assert_eq!(st.follow_name("octo/other"), None);
    }

    #[test]
    fn validates_before_sending() {
        assert_eq!(
            validate("https://github.com/octo/hello", ""),
            Ok(("octo/hello".into(), "hello".into()))
        );
        assert_eq!(
            validate("octo/hello", " mine "),
            Ok(("octo/hello".into(), "mine".into()))
        );
        assert!(
            validate("https://gitlab.com/a/b", "")
                .unwrap_err()
                .contains("gitlab")
        );
        assert!(validate("", "x").is_err());
    }

    #[test]
    fn progress_only_for_our_clone() {
        let mut st = GithubImport {
            open_instead: Some("old".into()),
            ..GithubImport::default()
        };
        assert!(!st.on_progress("octo/hello", "Receiving objects: 5%"));
        st.start("octo/hello".into());
        assert!(st.open_instead.is_none());
        assert!(!st.on_progress("octo/other", "x"));
        assert!(st.on_progress("octo/hello", "Receiving objects: 5%"));
        assert_eq!(st.progress.as_deref(), Some("Receiving objects: 5%"));
        st.finish();
        assert!(st.progress.is_none() && st.cloning.is_none());
    }

    #[test]
    fn only_root_projects_clash() {
        let ps = [project("hello", false), project("ext-tool", true)];
        assert_eq!(
            existing_project(&ps, "hello").map(|p| p.id.as_str()),
            Some("hello")
        );
        assert!(existing_project(&ps, "ext-tool").is_none());
        assert!(existing_project(&ps, "other").is_none());
    }
}
