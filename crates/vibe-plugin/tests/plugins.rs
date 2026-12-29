//! Loading and checking plugins: valid manifests, each validation error,
//! paths escaping the plugin folder, broken plugins next to good ones,
//! detect matching and a project's `.vibe/plugins.toml`.

use std::fs;
use std::path::{Path, PathBuf};

use vibe_plugin::{
    Check, Plugin, PluginError, PluginSet, PortSpec, RunOn, SCHEMA_VERSION, Template, enabled_for,
    parse_enabled,
};

/// A full manifest using every section.
const FULL: &str = r#"
schema = 1
name = "unity"
version = "0.1.0"
description = "Unity game projects"
homepage = "https://example.com/unity"
claude_plugin = "claude"

[detect]
files = ["ProjectSettings/ProjectVersion.txt"]

[[requires]]
id = "unity-hub"
label = "Unity Hub"
check = ["unityhub", "--version"]
install.windows = "winget install -e --id Unity.UnityHub"
install.macos = "brew install --cask unity-hub"

[[requires]]
id = "editor"
label = "Unity Editor"
any_of = [["unity", "-version"], "C:/Program Files/Unity/Hub/Editor"]

[[requires]]
id = "lfs"
label = "Git LFS"
path = "/usr/bin/git-lfs"

[[run_module]]
name = "unity-play"
describe = "Open the project in the Unity Editor and enter Play mode"
run_on = "host"
run = "unity -projectPath {worktree}"

[[run_module]]
name = "unity-build"
describe = "Build the player"
image = "unityci/editor"
build = "build.sh"

[agents.unity-agent]
command = "unity-agent"
args = ["--fast"]
protocol = "acp"
"#;

/// Write a plugin folder `parent/folder` with `manifest` and a `claude/`
/// subfolder.
fn plugin_dir(parent: &Path, folder: &str, manifest: &str) -> PathBuf {
    let dir = parent.join(folder);
    fs::create_dir_all(dir.join("claude")).unwrap();
    fs::write(dir.join("plugin.toml"), manifest).unwrap();
    dir
}

/// A minimal valid manifest named `name`.
fn minimal(name: &str) -> String {
    format!("schema = 1\nname = \"{name}\"\nversion = \"1.0.0\"\n")
}

fn load_str(manifest: &str) -> Result<Plugin, PluginError> {
    let tmp = tempfile::tempdir().unwrap();
    let dir = plugin_dir(tmp.path(), "p", manifest);
    Plugin::load(&dir)
}

/// Load `manifest` and expect an error of `kind` whose message contains
/// `needle`.
fn expect_err(manifest: &str, kind: &str, needle: &str) {
    let err = load_str(manifest).expect_err("manifest should be refused");
    let got = match &err {
        PluginError::Io { .. } => "io",
        PluginError::Syntax { .. } => "syntax",
        PluginError::Invalid { .. } => "invalid",
    };
    assert_eq!(got, kind, "wrong kind for {err}");
    assert!(
        err.message().contains(needle),
        "{err:?} doesn't mention {needle:?}"
    );
    // The message names the manifest file.
    assert!(err.to_string().contains("plugin.toml"), "{err}");
}

#[test]
fn loads_a_full_manifest() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = plugin_dir(tmp.path(), "unity", FULL);
    let p = Plugin::load(&dir).unwrap();
    let m = &p.manifest;
    assert_eq!(m.schema, SCHEMA_VERSION);
    assert_eq!(p.name(), "unity");
    assert_eq!(m.version, "0.1.0");
    assert_eq!(m.homepage.as_deref(), Some("https://example.com/unity"));
    assert_eq!(m.detect.files, ["ProjectSettings/ProjectVersion.txt"]);

    assert_eq!(m.requires.len(), 3);
    let hub = &m.requires[0];
    assert_eq!(hub.label, "Unity Hub");
    assert_eq!(
        hub.checks(),
        [Check::Command(vec!["unityhub".into(), "--version".into()])]
    );
    assert_eq!(
        hub.install.for_os("windows"),
        Some("winget install -e --id Unity.UnityHub")
    );
    assert_eq!(hub.install.for_os("linux"), None);
    assert_eq!(
        m.requires[1].checks(),
        [
            Check::Command(vec!["unity".into(), "-version".into()]),
            Check::Path("C:/Program Files/Unity/Hub/Editor".into()),
        ]
    );
    assert_eq!(
        m.requires[2].checks(),
        [Check::Path("/usr/bin/git-lfs".into())]
    );

    assert_eq!(p.claude_plugin_dir(), Some(dir.join("claude")));

    assert_eq!(m.run_modules.len(), 2);
    assert_eq!(m.run_modules[0].run_on, RunOn::Host);
    assert_eq!(m.run_modules[1].run_on, RunOn::Server);
    assert_eq!(m.run_modules[1].image.as_deref(), Some("unityci/editor"));

    let spec = m.agents["unity-agent"].to_spec("unity-agent");
    assert_eq!(spec.name, "unity-agent");
    assert_eq!(spec.command, "unity-agent");
    assert_eq!(spec.args, ["--fast"]);
    assert_eq!(spec.protocol, vibe_config::AgentProtocol::Acp);
    assert!(!spec.session_prompt);
}

#[test]
fn loads_a_minimal_manifest() {
    let p = load_str(&minimal("tiny")).unwrap();
    assert_eq!(p.name(), "tiny");
    assert!(p.manifest.requires.is_empty());
    assert!(p.manifest.detect.files.is_empty());
    assert_eq!(p.claude_plugin_dir(), None);
}

#[test]
fn missing_manifest_is_an_io_error() {
    let tmp = tempfile::tempdir().unwrap();
    let err = Plugin::load(tmp.path()).unwrap_err();
    assert!(matches!(err, PluginError::Io { .. }), "{err:?}");
    assert!(err.message().contains("no plugin.toml"), "{err}");
}

#[test]
fn refuses_bad_toml_and_unknown_keys() {
    expect_err("schema = 1\nname = ", "syntax", "");
    // A typo in a top-level key, and in nested tables.
    expect_err(
        &format!("{}descripton = \"x\"\n", minimal("a")),
        "syntax",
        "descripton",
    );
    expect_err(
        &format!("{}[detect]\nfile = [\"x\"]\n", minimal("a")),
        "syntax",
        "file",
    );
    expect_err(
        &format!(
            "{}[[requires]]\nid = \"x\"\nlabel = \"X\"\ncheck = [\"x\"]\ninstall.window = \"y\"\n",
            minimal("a")
        ),
        "syntax",
        "window",
    );
    expect_err(
        &format!(
            "{}[[run_module]]\nname = \"m\"\ndescribe = \"d\"\nrun = \"r\"\nimg = \"i\"\n",
            minimal("a")
        ),
        "syntax",
        "img",
    );
    expect_err(
        &format!("{}[agents.x]\ncommand = \"x\"\nargz = []\n", minimal("a")),
        "syntax",
        "argz",
    );
    // A bad enum value.
    expect_err(
        &format!(
            "{}[[run_module]]\nname = \"m\"\ndescribe = \"d\"\nrun = \"r\"\nrun_on = \"moon\"\n",
            minimal("a")
        ),
        "syntax",
        "moon",
    );
    // A required key left out.
    expect_err("schema = 1\nname = \"a\"\n", "syntax", "version");
}

#[test]
fn refuses_missing_or_unsupported_schema() {
    expect_err(
        "name = \"a\"\nversion = \"1\"\n",
        "invalid",
        "missing `schema`",
    );
    expect_err(
        "schema = 2\nname = \"a\"\nversion = \"1\"\nnew_key = true\n",
        "invalid",
        "unsupported schema 2",
    );
    expect_err(
        "schema = \"1\"\nname = \"a\"\nversion = \"1\"\n",
        "invalid",
        "must be an integer",
    );
}

#[test]
fn refuses_unsafe_names() {
    for bad in [
        "",
        "Unity",
        "my_plugin",
        "-a",
        "a-",
        "a/b",
        "..",
        "a.b",
        "con",
        "com1",
        "nul",
    ] {
        expect_err(&minimal(bad), "invalid", "plugin name");
    }
    let long = "a".repeat(65);
    expect_err(&minimal(&long), "invalid", "plugin name");
    // Good ones.
    for good in ["a", "unity", "my-plugin-2", "console", "com10"] {
        load_str(&minimal(good)).unwrap();
    }
}

#[test]
fn refuses_an_empty_version() {
    expect_err(
        "schema = 1\nname = \"a\"\nversion = \" \"\n",
        "invalid",
        "`version` is empty",
    );
}

#[test]
fn refuses_bad_requirements() {
    let req = |body: &str| format!("{}[[requires]]\n{body}\n", minimal("a"));
    expect_err(
        &req("id = \"Hub\"\nlabel = \"H\"\ncheck = [\"h\"]"),
        "invalid",
        "requirement id",
    );
    expect_err(
        &req("id = \"h\"\nlabel = \"\"\ncheck = [\"h\"]"),
        "invalid",
        "`label` is empty",
    );
    expect_err(
        &req("id = \"h\"\nlabel = \"H\""),
        "invalid",
        "exactly one of",
    );
    expect_err(
        &req("id = \"h\"\nlabel = \"H\"\ncheck = [\"h\"]\npath = \"/h\""),
        "invalid",
        "exactly one of",
    );
    expect_err(
        &req("id = \"h\"\nlabel = \"H\"\nany_of = []"),
        "invalid",
        "`any_of` is empty",
    );
    expect_err(
        &req("id = \"h\"\nlabel = \"H\"\ncheck = []"),
        "invalid",
        "no program",
    );
    expect_err(
        &req("id = \"h\"\nlabel = \"H\"\npath = \"\""),
        "invalid",
        "check path is empty",
    );
    expect_err(
        &req("id = \"h\"\nlabel = \"H\"\ncheck = [\"h\"]\ninstall.linux = \"\""),
        "invalid",
        "install command is empty",
    );
    expect_err(
        &format!(
            "{}[[requires]]\nid = \"h\"\nlabel = \"H\"\ncheck = [\"h\"]\n\
             [[requires]]\nid = \"h\"\nlabel = \"H2\"\npath = \"/h\"\n",
            minimal("a")
        ),
        "invalid",
        "two requirements",
    );
}

#[test]
fn requirements_take_an_action_and_an_order() {
    let p = load_str(&format!(
        "{}[[requires]]\nid = \"cli\"\nlabel = \"CLI\"\ncheck = [\"cli\"]\n\
         [[requires]]\nid = \"login\"\nlabel = \"Sign-in\"\ncheck = [\"cli\", \"auth\"]\n\
         action = \"Sign in\"\nafter = [\"cli\"]\n",
        minimal("a")
    ))
    .unwrap();
    let r = &p.manifest.requires;
    assert_eq!(r[0].action, None);
    assert!(r[0].after.is_empty());
    assert_eq!(r[1].action.as_deref(), Some("Sign in"));
    assert_eq!(r[1].after, vec!["cli".to_string()]);
}

#[test]
fn refuses_bad_actions_and_orders() {
    let two = |a: &str, b: &str| {
        format!(
            "{}[[requires]]\nid = \"a\"\nlabel = \"A\"\ncheck = [\"a\"]\n{a}\n\
             [[requires]]\nid = \"b\"\nlabel = \"B\"\ncheck = [\"b\"]\n{b}\n",
            minimal("p")
        )
    };
    expect_err(&two("action = \" \"", ""), "invalid", "`action` is empty");
    expect_err(
        &two(&format!("action = \"{}\"", "x".repeat(41)), ""),
        "invalid",
        "at most 40",
    );
    expect_err(&two("action = \"a\\nb\"", ""), "invalid", "one line");
    expect_err(&two("after = [\"a\"]", ""), "invalid", "names itself");
    expect_err(
        &two("after = [\"zzz\"]", ""),
        "invalid",
        "isn't a requirement",
    );
    expect_err(
        &two("after = [\"b\"]", "after = [\"a\"]"),
        "invalid",
        "cycle: a -> b -> a",
    );
    // A longer cycle, through a third requirement.
    expect_err(
        &format!(
            "{}[[requires]]\nid = \"c\"\nlabel = \"C\"\ncheck = [\"c\"]\nafter = [\"a\"]\n",
            two("after = [\"b\"]", "after = [\"c\"]")
        ),
        "invalid",
        "cycle",
    );
    // A chain is fine.
    load_str(&two("", "after = [\"a\"]")).unwrap();
}

#[test]
fn refuses_bad_run_modules() {
    let module = |body: &str| format!("{}[[run_module]]\n{body}\n", minimal("a"));
    expect_err(
        &module("name = \"Play\"\ndescribe = \"d\"\nrun = \"r\""),
        "invalid",
        "run module name",
    );
    expect_err(
        &module("name = \"play\"\ndescribe = \" \"\nrun = \"r\""),
        "invalid",
        "`describe` is empty",
    );
    expect_err(
        &module("name = \"play\"\ndescribe = \"d\""),
        "invalid",
        "set `build`, `run` or both",
    );
    expect_err(
        &module("name = \"play\"\ndescribe = \"d\"\nrun = \"r\"\nrun_on = \"host\"\nimage = \"x\""),
        "invalid",
        "`image` can't be used",
    );
    expect_err(
        &format!(
            "{}[[run_module]]\nname = \"p\"\ndescribe = \"d\"\nrun = \"r\"\n\
             [[run_module]]\nname = \"p\"\ndescribe = \"d\"\nbuild = \"b\"\n",
            minimal("a")
        ),
        "invalid",
        "two run modules",
    );
    expect_err(
        &module("name = \"play\"\ndescribe = \"d\"\nrun = \"r\"\nsuggest = \"a b\""),
        "invalid",
        "suggested target name",
    );
    expect_err(
        &module("name = \"play\"\ndescribe = \"d\"\nrun = \"r\"\ndefaults = { \"a.b\" = \"x\" }"),
        "invalid",
        "default \"a.b\"",
    );
}

#[test]
fn run_modules_take_ports() {
    let p = load_str(&format!(
        "{}[[run_module]]\nname = \"web\"\ndescribe = \"d\"\nrun = \"serve\"\n\
         ports = [{{ port = 4000, label = \"Game\" }}, {{ port = 4001, path = \"/admin\" }}]\n",
        minimal("p")
    ))
    .unwrap();
    let ports = &p.manifest.run_modules[0].ports;
    assert_eq!(
        ports,
        &[
            PortSpec {
                port: 4000,
                path: "/".into(),
                label: Some("Game".into()),
            },
            PortSpec {
                port: 4001,
                path: "/admin".into(),
                label: None,
            },
        ]
    );
    // None by default.
    let p = load_str(&format!(
        "{}[[run_module]]\nname = \"web\"\ndescribe = \"d\"\nrun = \"serve\"\n",
        minimal("p")
    ))
    .unwrap();
    assert!(p.manifest.run_modules[0].ports.is_empty());
}

#[test]
fn refuses_bad_run_module_ports() {
    let module = |body: &str| {
        format!(
            "{}[[run_module]]\nname = \"web\"\ndescribe = \"d\"\nrun = \"r\"\n{body}\n",
            minimal("a")
        )
    };
    expect_err(
        &module("ports = [{ port = 4000 }, { port = 4000 }]"),
        "invalid",
        "port 4000 is zero or listed twice",
    );
    expect_err(
        &module("ports = [{ port = 0 }]"),
        "invalid",
        "port 0 is zero or listed twice",
    );
    expect_err(
        &module("ports = [{ port = 1, path = \"x\" }]"),
        "invalid",
        "must start with '/'",
    );
    expect_err(
        &module("ports = [{ port = 1, host = 2 }]"),
        "syntax",
        "host",
    );
    expect_err(
        &module("run_on = \"host\"\nports = [{ port = 1 }]"),
        "invalid",
        "runs on the host, so it has no ports to publish",
    );
    expect_err(
        &module("run_on = \"client\"\nports = [{ port = 1 }]"),
        "invalid",
        "runs on the client, so it can't publish ports",
    );
}

#[test]
fn run_modules_take_defaults_and_a_suggested_target() {
    let p = load_str(&format!(
        "{}[[run_module]]\nname = \"play\"\ndescribe = \"d\"\nrun_on = \"host\"\n\
         run = \"unity -scene {{target.scene}}\"\nsuggest = \"Play\"\n\
         defaults = {{ scene = \"Main\" }}\n",
        minimal("p")
    ))
    .unwrap();
    let rm = &p.manifest.run_modules[0];
    assert_eq!(rm.suggest.as_deref(), Some("Play"));
    assert_eq!(rm.defaults["scene"], "Main");
}

#[test]
fn run_module_templates_can_differ_per_shell() {
    let p = load_str(&format!(
        "{}[[run_module]]\nname = \"open\"\ndescribe = \"d\"\nrun_on = \"host\"\n\
         build = \"unity --version\"\n\
         run = {{ unix = \"sh open.sh\", windows = \"open.cmd\" }}\n",
        minimal("p")
    ))
    .unwrap();
    let rm = &p.manifest.run_modules[0];
    assert_eq!(rm.build, Some(Template::from("unity --version")));
    let run = rm.run.as_ref().unwrap();
    assert_eq!(run.for_shell(false), Some("sh open.sh"));
    assert_eq!(run.for_shell(true), Some("open.cmd"));
    assert_eq!(run.all(), ["sh open.sh", "open.cmd"]);
    assert_eq!(
        rm.build.as_ref().unwrap().for_shell(true),
        Some("unity --version")
    );

    // One shell only is fine on the host.
    let p = load_str(&format!(
        "{}[[run_module]]\nname = \"w\"\ndescribe = \"d\"\nrun_on = \"host\"\n\
         run = {{ windows = \"x\" }}\n",
        minimal("p")
    ))
    .unwrap();
    assert_eq!(
        p.manifest.run_modules[0]
            .run
            .as_ref()
            .unwrap()
            .for_shell(false),
        None
    );

    let module = |body: &str| {
        format!(
            "{}[[run_module]]\nname = \"m\"\ndescribe = \"d\"\n{body}\n",
            minimal("a")
        )
    };
    expect_err(
        &module("run_on = \"host\"\nrun = { unx = \"x\" }"),
        "syntax",
        "unx",
    );
    expect_err(
        &module("run_on = \"host\"\nrun = {}"),
        "invalid",
        "needs `unix`, `windows` or both",
    );
    expect_err(
        &module("run_on = \"host\"\nrun = { unix = \"x\", windows = \" \" }"),
        "invalid",
        "empty command line",
    );
    // A container always runs sh.
    expect_err(
        &module("run = { windows = \"x\" }"),
        "invalid",
        "needs `unix`",
    );
    expect_err(&module("run = 3"), "syntax", "command line");
}

#[test]
fn refuses_bad_agents() {
    let agent = |name: &str, body: &str| format!("{}[agents.{name}]\n{body}\n", minimal("a"));
    expect_err(
        &agent("claude", "command = \"x\""),
        "invalid",
        "built-in agent",
    );
    expect_err(
        &agent("My_Agent", "command = \"x\""),
        "invalid",
        "agent name",
    );
    expect_err(
        &agent("mine", "command = \"\""),
        "invalid",
        "`command` is empty",
    );
    expect_err(&agent("mine", "args = []"), "syntax", "command");
}

#[test]
fn refuses_paths_escaping_the_plugin_folder() {
    let with_claude = |p: &str| format!("{}claude_plugin = '{p}'\n", minimal("a"));
    expect_err(&with_claude("../elsewhere"), "invalid", "must not use '..'");
    expect_err(
        &with_claude("claude/../../x"),
        "invalid",
        "must not use '..'",
    );
    expect_err(
        &with_claude("claude\\..\\..\\x"),
        "invalid",
        "must not use '..'",
    );
    expect_err(&with_claude("/etc"), "invalid", "must be relative");
    expect_err(
        &with_claude("\\\\server\\share"),
        "invalid",
        "must be relative",
    );
    expect_err(&with_claude("C:\\Windows"), "invalid", "must be relative");
    expect_err(&with_claude(""), "invalid", "is empty");
    expect_err(&with_claude("nope"), "invalid", "doesn't exist");
    // Detect files are relative to the project and get the same checks.
    expect_err(
        &format!("{}[detect]\nfiles = ['../secret']\n", minimal("a")),
        "invalid",
        "detect file",
    );
    expect_err(
        &format!("{}[detect]\nfiles = ['/etc/passwd']\n", minimal("a")),
        "invalid",
        "must be relative",
    );
}

#[test]
fn worktree_clone_lists_cache_folders() {
    assert!(
        load_str(&minimal("a"))
            .unwrap()
            .manifest
            .worktree_clone
            .is_empty()
    );
    let p = load_str(&format!(
        "{}worktree_clone = ['Library', '.godot', 'Assets/Cache']\n",
        minimal("a")
    ))
    .unwrap();
    assert_eq!(
        p.manifest.worktree_clone,
        ["Library", ".godot", "Assets/Cache"]
    );
    // The folders don't have to exist anywhere at load time.
}

#[test]
fn refuses_bad_worktree_clone_paths() {
    let with = |list: &str| format!("{}worktree_clone = [{list}]\n", minimal("a"));
    expect_err(&with("'../Library'"), "invalid", "must not use '..'");
    expect_err(&with("'Library/../..'"), "invalid", "must not use '..'");
    expect_err(&with("'/var/cache'"), "invalid", "must be relative");
    expect_err(&with("'C:\\\\Library'"), "invalid", "must be relative");
    expect_err(&with("''"), "invalid", "is empty");
    expect_err(&with("'.'"), "invalid", "project root");
    expect_err(&with("'./'"), "invalid", "project root");
    expect_err(&with("'.git'"), "invalid", "inside .git");
    expect_err(&with("'.git/lfs'"), "invalid", "inside .git");
    expect_err(&with("'Library', './Library/'"), "invalid", "twice");
    expect_err(&with("1"), "syntax", "worktree_clone");
    expect_err(
        &format!("{}worktree_clone = 'Library'\n", minimal("a")),
        "syntax",
        "worktree_clone",
    );
}

#[test]
fn claude_plugin_must_be_a_folder() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = plugin_dir(
        tmp.path(),
        "a",
        &format!("{}claude_plugin = 'file.txt'\n", minimal("a")),
    );
    fs::write(dir.join("file.txt"), "x").unwrap();
    let err = Plugin::load(&dir).unwrap_err();
    assert!(err.message().contains("is not a folder"), "{err}");
}

#[cfg(unix)]
#[test]
fn refuses_a_symlink_leading_out_of_the_plugin_folder() {
    let tmp = tempfile::tempdir().unwrap();
    let outside = tmp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    let dir = plugin_dir(
        tmp.path(),
        "a",
        &format!("{}claude_plugin = 'link'\n", minimal("a")),
    );
    std::os::unix::fs::symlink(&outside, dir.join("link")).unwrap();
    let err = Plugin::load(&dir).unwrap_err();
    assert!(
        err.message().contains("leads outside the plugin folder"),
        "{err}"
    );
}

#[test]
fn scan_keeps_broken_plugins_next_to_good_ones() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    plugin_dir(root, "good", &minimal("good"));
    plugin_dir(root, "unity", FULL);
    plugin_dir(root, "typo", &format!("{}nmae = 'x'\n", minimal("typo")));
    plugin_dir(root, "wrong-folder", &minimal("other"));
    fs::create_dir(root.join("empty")).unwrap();
    // Skipped: a file and a dot-folder (e.g. an install in progress).
    fs::write(root.join("README.md"), "hi").unwrap();
    plugin_dir(root, ".installing", "garbage");

    let set = PluginSet::scan(root);
    let names: Vec<_> = set.plugins.iter().map(|p| p.name()).collect();
    assert_eq!(names, ["good", "unity"]);
    let broken: Vec<_> = set.broken.iter().map(|b| b.folder_name()).collect();
    assert_eq!(broken, ["empty", "typo", "wrong-folder"]);
    assert!(matches!(set.broken[0].error, PluginError::Io { .. }));
    assert!(matches!(set.broken[1].error, PluginError::Syntax { .. }));
    assert!(
        set.broken[2]
            .error
            .message()
            .contains("must be named after the plugin"),
        "{}",
        set.broken[2].error
    );
    assert!(set.get("unity").is_some());
    assert!(set.get("typo").is_none());
}

#[test]
fn scan_of_a_missing_folder_is_empty() {
    let tmp = tempfile::tempdir().unwrap();
    let set = PluginSet::scan(&tmp.path().join("plugins"));
    assert!(set.plugins.is_empty());
    assert!(set.broken.is_empty());
}

#[test]
fn detect_matches_projects_with_any_listed_file() {
    let tmp = tempfile::tempdir().unwrap();
    let plugins = tmp.path().join("plugins");
    plugin_dir(&plugins, "unity", FULL);
    plugin_dir(
        &plugins,
        "multi",
        &format!(
            "{}[detect]\nfiles = ['a.txt', 'sub/b.txt']\n",
            minimal("multi")
        ),
    );
    plugin_dir(&plugins, "never", &minimal("never"));
    let set = PluginSet::scan(&plugins);
    assert!(set.broken.is_empty(), "{:?}", set.broken);

    let unity_project = tmp.path().join("game");
    fs::create_dir_all(unity_project.join("ProjectSettings")).unwrap();
    fs::write(unity_project.join("ProjectSettings/ProjectVersion.txt"), "").unwrap();
    let other = tmp.path().join("other");
    fs::create_dir_all(other.join("sub")).unwrap();
    fs::write(other.join("sub/b.txt"), "").unwrap();
    let plain = tmp.path().join("plain");
    fs::create_dir_all(&plain).unwrap();

    let names = |w: &Path| -> Vec<String> {
        set.detected_for(w)
            .iter()
            .map(|p| p.name().to_string())
            .collect()
    };
    assert_eq!(names(&unity_project), ["unity"]);
    assert_eq!(names(&other), ["multi"]);
    assert!(names(&plain).is_empty());
    assert!(set.get("unity").unwrap().detects(&unity_project));
}

#[test]
fn project_enables_plugins_in_vibe_plugins_toml() {
    let tmp = tempfile::tempdir().unwrap();
    let plugins = tmp.path().join("plugins");
    plugin_dir(&plugins, "unity", FULL);
    plugin_dir(&plugins, "good", &minimal("good"));
    let set = PluginSet::scan(&plugins);

    let project = tmp.path().join("project");
    fs::create_dir_all(project.join(".vibe")).unwrap();
    // No file: nothing enabled.
    assert!(enabled_for(&project).unwrap().is_empty());
    assert!(set.enabled_for(&project).unwrap().plugins.is_empty());

    fs::write(
        project.join(".vibe/plugins.toml"),
        "enabled = [\"unity\", \"gone\", \"unity\"]\n",
    )
    .unwrap();
    assert_eq!(enabled_for(&project).unwrap(), ["unity", "gone"]);
    let enabled = set.enabled_for(&project).unwrap();
    let names: Vec<_> = enabled.plugins.iter().map(|p| p.name()).collect();
    assert_eq!(names, ["unity"]);
    assert_eq!(enabled.missing, ["gone"]);

    // Errors name the file.
    fs::write(project.join(".vibe/plugins.toml"), "enable = []\n").unwrap();
    let err = enabled_for(&project).unwrap_err();
    assert!(matches!(err, PluginError::Syntax { .. }), "{err:?}");
    assert!(err.to_string().contains("plugins.toml"), "{err}");
    let err = parse_enabled("enabled = [\"../x\"]", Path::new("p.toml")).unwrap_err();
    assert!(matches!(err, PluginError::Invalid { .. }), "{err:?}");
}

/// `plugins/unity`, the first-party Unity plugin (bundled with the
/// installers).
#[test]
fn unity_plugin_loads() {
    let plugins = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins");
    let set = PluginSet::scan(&plugins);
    assert!(set.broken.is_empty(), "{:?}", set.broken);
    let unity = set.get("unity").expect("plugins/unity");
    let m = &unity.manifest;
    assert_eq!(m.detect.files, ["ProjectSettings/ProjectVersion.txt"]);
    // Its import cache is cloned into new worktrees.
    assert_eq!(m.worktree_clone, ["Library"]);

    // Its Claude Code plugin: the Unity MCP server and the skill.
    let claude = unity.claude_plugin_dir().unwrap();
    assert!(claude.join(".claude-plugin/plugin.json").is_file());
    assert!(claude.join("skills/unity-project/SKILL.md").is_file());
    let mcp = fs::read_to_string(claude.join(".mcp.json")).unwrap();
    assert!(
        mcp.contains("\"unity\"") && mcp.contains("\"mcp\""),
        "{mcp}"
    );

    // Requirements: Windows and macOS can install each one.
    let ids: Vec<&str> = m.requires.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "unity-cli",
            "unity-editor",
            "unity-account",
            "unity-license",
            "git-lfs",
            "unity-hub"
        ]
    );
    for r in &m.requires {
        for os in ["windows", "macos"] {
            assert!(r.install.for_os(os).is_some(), "{} on {os}", r.id);
        }
    }
    // A beginner's steps, one button each, each waiting for the one before:
    // CLI, Editor, sign in, license. Git LFS and the Hub stand alone.
    let steps: Vec<(&str, Option<&str>, Vec<&str>)> = m
        .requires
        .iter()
        .map(|r| {
            (
                r.id.as_str(),
                r.action.as_deref(),
                r.after.iter().map(String::as_str).collect(),
            )
        })
        .collect();
    assert_eq!(
        steps,
        [
            ("unity-cli", None, vec![]),
            (
                "unity-editor",
                Some("Install Unity Editor"),
                vec!["unity-cli"]
            ),
            (
                "unity-account",
                Some("Sign in to Unity"),
                vec!["unity-editor"]
            ),
            (
                "unity-license",
                Some("Get a free license"),
                vec!["unity-account"]
            ),
            ("git-lfs", None, vec![]),
            ("unity-hub", None, vec![]),
        ]
    );
    assert!(
        m.requires[5].label.contains("optional"),
        "{}",
        m.requires[5].label
    );
    // The Editor, account and license checks have a script for each shell
    // (the subcommand after it), and the installs run the matching one.
    for (r, check, install) in [
        (&m.requires[1], "check", "install"),
        (&m.requires[2], "auth-check", "auth-login"),
        (&m.requires[3], "license-check", "license-activate"),
    ] {
        let checks = r.checks();
        assert_eq!(checks.len(), 2, "{}", r.id);
        for script in ["scripts/unity.ps1", "scripts/unity.sh"] {
            assert!(unity.dir.join(script).is_file(), "{script}");
            assert!(
                checks.iter().any(|c| matches!(
                    c,
                    Check::Command(argv) if argv.ends_with(&[script.to_string(), check.to_string()])
                )),
                "{} {script} {check}",
                r.id
            );
        }
        assert_eq!(
            r.install.for_os("windows"),
            Some(format!("& ./scripts/unity.ps1 {install}").as_str()),
            "{}",
            r.id
        );
        for os in ["macos", "linux"] {
            assert_eq!(
                r.install.for_os(os),
                Some(format!("sh scripts/unity.sh {install}").as_str()),
                "{} on {os}",
                r.id
            );
        }
    }
    // The Hub: Windows asks the script where it is (the registry), macOS
    // and Linux look at its install path. The winget installs go through
    // the script, which counts "already installed" as done.
    let hub = &m.requires[5];
    assert_eq!(
        hub.checks(),
        [
            Check::Command(
                [
                    "powershell",
                    "-NoProfile",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-File",
                    "scripts/unity.ps1",
                    "hub-check"
                ]
                .map(String::from)
                .to_vec()
            ),
            Check::Path("/Applications/Unity Hub.app".into()),
            Check::Path("/opt/unityhub/unityhub".into()),
        ]
    );
    for (r, install) in [
        (&m.requires[0], "cli-install"),
        (&m.requires[4], "lfs-install"),
        (hub, "hub-install"),
    ] {
        assert_eq!(
            r.install.for_os("windows"),
            Some(format!("& ./scripts/unity.ps1 {install}").as_str()),
            "{}",
            r.id
        );
    }
    let ps1 = fs::read_to_string(unity.dir.join("scripts/unity.ps1")).unwrap();
    for cmd in ["hub-check", "hub-install", "cli-install", "lfs-install"] {
        assert!(ps1.contains(&format!("'{cmd}' {{")), "unity.ps1 {cmd}");
    }
    for t in ["templates/unity.gitignore", "templates/unity.gitattributes"] {
        assert!(unity.dir.join(t).is_file(), "{t}");
    }

    // Run modules, all on the host.
    let names: Vec<&str> = m.run_modules.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "unity-editor",
            "unity-play",
            "unity-build",
            "unity-test",
            "unity-pipeline",
            "unity-git-setup"
        ]
    );
    for rm in &m.run_modules {
        assert_eq!(rm.run_on, RunOn::Host, "{}", rm.name);
        let run = rm.run.as_ref().unwrap();
        assert!(run.for_shell(false).is_some(), "{} on sh", rm.name);
        assert!(run.for_shell(true).is_some(), "{} on cmd.exe", rm.name);
    }
}

#[test]
fn example_plugin_loads() {
    let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/plugins");
    let set = PluginSet::scan(&examples);
    assert!(set.broken.is_empty(), "{:?}", set.broken);
    let hello = set.get("hello").expect("hello example plugin");
    assert!(
        hello
            .claude_plugin_dir()
            .unwrap()
            .join("skills/hello/SKILL.md")
            .is_file()
    );
    assert_eq!(hello.manifest.run_modules[0].name, "hello-print");
    assert!(
        hello.manifest.requires[0]
            .install
            .for_os("windows")
            .is_some()
    );
}
