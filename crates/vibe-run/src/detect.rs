//! Suggest targets for a repo without a run profile.
//!
//! Only cheap, certain signals: a Rust binary crate, a `package.json` with
//! a `dev` or `start` script. The suggestion is shown; the daemon saves
//! it as a `.vibe/run.toml` ([`crate::profile::render`]) when a plugin with
//! suggestions is enabled or the user asks, and the user (or the
//! session's agent) builds on that.
//!
//! Plugins the repo enables add their own suggestions ([`detect_with`]):
//! a Unity project gets "Play" and "Build" from the Unity plugin's
//! modules (`suggest` in its `[[run_module]]`s).

use std::path::Path;

use crate::modules::Modules;
use crate::profile::{PortSpec, Target};

/// [`detect`], then the targets `modules`' plugin modules suggest (a name
/// already taken keeps the first target).
pub fn detect_with(root: &Path, modules: &Modules) -> Vec<Target> {
    let mut out = detect(root);
    for t in modules.suggested() {
        if !out.iter().any(|o| o.name == t.name) {
            out.push(t);
        }
    }
    out
}

/// Suggested targets for the repo at `root` (empty when nothing is clear).
pub fn detect(root: &Path) -> Vec<Target> {
    let mut out = Vec::new();
    if let Ok(text) = std::fs::read_to_string(root.join("Cargo.toml"))
        && let Some(name) = cargo_bin(root, &text)
    {
        out.push(Target {
            name: name.clone(),
            module: Some("cargo".into()),
            package: Some(name),
            ..Target::default()
        });
    }
    if let Ok(text) = std::fs::read_to_string(root.join("package.json"))
        && let Some(script) = ["dev", "start"]
            .into_iter()
            .find(|s| has_npm_script(&text, s))
    {
        let vite = text.contains("\"vite\"");
        let port = if vite { 5173 } else { 3000 };
        out.push(Target {
            name: "web".into(),
            image: Some("node:22-bookworm".into()),
            build: Some("npm install".into()),
            run: Some(if vite {
                format!("npm run {script} -- --host 0.0.0.0")
            } else {
                format!("npm run {script}")
            }),
            ports: vec![PortSpec {
                port,
                path: "/".into(),
                label: Some("App".into()),
            }],
            env: [("HOST".to_string(), "0.0.0.0".to_string())].into(),
            ..Target::default()
        });
    }
    out
}

/// The package name of a root crate that has a binary.
fn cargo_bin(root: &Path, manifest: &str) -> Option<String> {
    let v: toml::Table = toml::from_str(manifest).ok()?;
    let name = v.get("package")?.get("name")?.as_str()?.to_string();
    let has_bin = root.join("src/main.rs").is_file() || v.get("bin").is_some();
    has_bin.then_some(name)
}

fn has_npm_script(package_json: &str, script: &str) -> bool {
    // Avoid a JSON dependency: look for `"scripts": { ... "dev": ` loosely.
    let Some(start) = package_json.find("\"scripts\"") else {
        return false;
    };
    let rest = &package_json[start..];
    let end = rest.find('}').unwrap_or(rest.len());
    rest[..end].contains(&format!("\"{script}\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_a_rust_binary() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("Cargo.toml"), "[package]\nname = \"api\"\n").unwrap();
        assert!(detect(d.path()).is_empty(), "a library is not runnable");
        std::fs::create_dir(d.path().join("src")).unwrap();
        std::fs::write(d.path().join("src/main.rs"), "fn main(){}").unwrap();
        let t = detect(d.path());
        assert_eq!(t[0].name, "api");
        assert!(crate::plan(&t[0]).is_ok());
    }

    #[test]
    fn finds_a_vite_dev_server() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(
            d.path().join("package.json"),
            r#"{"scripts": {"dev": "vite", "build": "vite build"}, "devDependencies": {"vite": "^6"}}"#,
        )
        .unwrap();
        let t = detect(d.path());
        assert_eq!(t[0].ports[0].port, 5173);
        assert!(t[0].run.as_deref().unwrap().contains("--host 0.0.0.0"));
        assert!(crate::plan(&t[0]).is_ok());
    }

    #[test]
    fn nothing_clear_means_nothing() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(
            d.path().join("package.json"),
            r#"{"scripts": {"test": "jest"}}"#,
        )
        .unwrap();
        assert!(detect(d.path()).is_empty());
    }
}
