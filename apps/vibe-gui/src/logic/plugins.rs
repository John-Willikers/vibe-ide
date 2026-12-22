//! Settings → Plugins: the pure parts (toggles, the "enable it?" hint,
//! labels).

use vibe_proto::{PluginInfo, PluginsCommit, ProjectPlugins, WroteRunProfile};

/// A project's enabled list with `name` turned on or off (order kept, a
/// newly enabled plugin goes last).
pub fn toggled(enabled: &[String], name: &str, on: bool) -> Vec<String> {
    let mut out: Vec<String> = enabled.iter().filter(|n| *n != name).cloned().collect();
    if on {
        out.push(name.to_string());
    }
    out
}

/// A plugin name for a sentence: `unity` → `Unity`, `godot-4` → `Godot 4`.
pub fn display_name(name: &str) -> String {
    name.split('-')
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut c = w.chars();
            match c.next() {
                Some(f) => f.to_uppercase().chain(c).collect::<String>(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The hint for a project a plugin's `[detect]` matches.
pub fn suggestion_text(plugin: &str) -> String {
    let n = display_name(plugin);
    format!("This looks like a {n} project: enable the {n} plugin?")
}

/// Plugins the project enables that aren't installed (or are broken).
pub fn missing<'a>(project: &'a ProjectPlugins, installed: &[PluginInfo]) -> Vec<&'a str> {
    project
        .enabled
        .iter()
        .filter(|n| !installed.iter().any(|p| &p.name == *n && p.error.is_none()))
        .map(String::as_str)
        .collect()
}

/// What a plugin brings, for its row: `Claude plugin · 2 requirements · 1
/// Run module`.
pub fn contents(p: &PluginInfo) -> String {
    let mut parts: Vec<String> = Vec::new();
    if p.has_claude_plugin {
        parts.push("Claude plugin".into());
    }
    let count = |n: u32, one: &str, many: &str| match n {
        0 => None,
        1 => Some(format!("1 {one}")),
        n => Some(format!("{n} {many}")),
    };
    parts.extend(count(p.requires, "requirement", "requirements"));
    parts.extend(count(p.run_modules, "Run module", "Run modules"));
    parts.extend(count(p.agents, "agent preset", "agent presets"));
    parts.join(" · ")
}

/// Where it came from, with the commit: `https://… @ 1a2b3c4`.
pub fn source_label(p: &PluginInfo) -> String {
    match (&p.source, &p.commit) {
        (Some(s), Some(c)) => format!("{s} @ {}", &c[..c.len().min(7)]),
        (Some(s), None) => s.clone(),
        (None, _) => "copied in by hand".into(),
    }
}

/// The notice after enabling a plugin also wrote `.vibe/run.toml`: "Also
/// wrote .vibe/run.toml with 6 Unity targets (editor, play, ...)."
pub fn wrote_run_profile_text(w: &WroteRunProfile) -> String {
    let by: Vec<String> = w.plugins.iter().map(|p| display_name(p)).collect();
    let n = w.targets.len();
    let noun = if n == 1 { "target" } else { "targets" };
    let by = match by.as_slice() {
        [] => String::new(),
        [one] => format!("{one} "),
        [rest @ .., last] => format!("{} and {last} ", rest.join(", ")),
    };
    format!(
        "Also wrote .vibe/run.toml with {n} {by}{noun} ({}).",
        w.targets.join(", ")
    )
}

/// The notice after `SetProjectPlugins` committed: "Committed to master as
/// 3f2a9c1."
pub fn committed_text(c: &PluginsCommit) -> String {
    format!("Committed to {} as {}.", c.branch, c.sha)
}

/// The notice when it wrote the files but didn't commit them (`why`, from
/// the daemon); `run_toml`: it wrote `.vibe/run.toml` too.
pub fn not_committed_text(why: &str, run_toml: bool) -> String {
    let files = if run_toml {
        ".vibe/plugins.toml and .vibe/run.toml"
    } else {
        ".vibe/plugins.toml"
    };
    format!("Not committed: {why}. Commit {files} yourself when you're ready.")
}

/// A source the daemon could take: not empty. The daemon checks the rest
/// (and says why).
pub fn source_ok(source: &str) -> bool {
    !source.trim().is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn toggles_keep_order() {
        assert_eq!(toggled(&s(&["a", "b"]), "c", true), s(&["a", "b", "c"]));
        assert_eq!(toggled(&s(&["a", "b"]), "a", false), s(&["b"]));
        assert_eq!(toggled(&s(&["a", "b"]), "a", true), s(&["b", "a"]));
        assert_eq!(toggled(&s(&["a"]), "z", false), s(&["a"]));
    }

    #[test]
    fn hint_reads_well() {
        assert_eq!(
            suggestion_text("unity"),
            "This looks like a Unity project: enable the Unity plugin?"
        );
        assert_eq!(display_name("godot-4"), "Godot 4");
    }

    #[test]
    fn run_profile_notice_reads_well() {
        let w = WroteRunProfile {
            project_id: "p".into(),
            plugins: s(&["unity"]),
            targets: s(&["editor", "play", "build", "tests", "pipeline", "git-setup"]),
        };
        assert_eq!(
            wrote_run_profile_text(&w),
            "Also wrote .vibe/run.toml with 6 Unity targets (editor, play, build, tests, pipeline, git-setup)."
        );
        let w = WroteRunProfile {
            plugins: s(&["a", "b-c", "d"]),
            targets: s(&["x"]),
            ..w
        };
        assert_eq!(
            wrote_run_profile_text(&w),
            "Also wrote .vibe/run.toml with 1 A, B C and D target (x)."
        );
    }

    #[test]
    fn commit_notices_read_well() {
        let c = PluginsCommit {
            project_id: "p".into(),
            branch: "master".into(),
            sha: "3f2a9c1".into(),
        };
        assert_eq!(committed_text(&c), "Committed to master as 3f2a9c1.");
        assert_eq!(
            not_committed_text("the main checkout has a detached HEAD", false),
            "Not committed: the main checkout has a detached HEAD. \
             Commit .vibe/plugins.toml yourself when you're ready."
        );
        assert!(not_committed_text("x", true).contains(".vibe/plugins.toml and .vibe/run.toml"));
    }

    #[test]
    fn labels() {
        let mut p = PluginInfo {
            name: "hello".into(),
            has_claude_plugin: true,
            requires: 1,
            run_modules: 2,
            ..PluginInfo::default()
        };
        assert_eq!(
            contents(&p),
            "Claude plugin · 1 requirement · 2 Run modules"
        );
        assert_eq!(source_label(&p), "copied in by hand");
        p.source = Some("file:///r".into());
        p.commit = Some("0123456789abcdef".into());
        assert_eq!(source_label(&p), "file:///r @ 0123456");

        let project = ProjectPlugins {
            enabled: s(&["hello", "gone", "broken"]),
            ..ProjectPlugins::default()
        };
        let broken = PluginInfo {
            name: "broken".into(),
            error: Some("x".into()),
            ..PluginInfo::default()
        };
        assert_eq!(missing(&project, &[p, broken]), vec!["gone", "broken"]);
        assert!(!source_ok("  "));
    }
}
