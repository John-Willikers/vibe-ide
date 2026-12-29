# Vibe IDE plugins

A plugin adds support for a kind of project (a game engine, a framework, a
toolchain) without changing Vibe IDE itself. It is **declarative**: a folder
with a `plugin.toml` manifest, plus the files the manifest points to. No
plugin code runs inside `vibed`; the daemon only reads the manifest, and runs
the commands it declares the same way it runs any other command (setup
terminals, Run targets, Claude sessions).

The manifest is parsed and checked by the `vibe-plugin` crate
(`crates/vibe-plugin`). A minimal working plugin is in
[`examples/plugins/hello/`](../examples/plugins/hello/); a real one, the
Unity plugin, is in [`plugins/unity/`](../plugins/unity/) and walked
through in [Worked example: Unity](#worked-example-the-unity-plugin).

> **Status:** this page describes the format and what each part is for.
> Installing and enabling plugins works (**Settings → Plugins**), Claude
> sessions get enabled plugins with `--plugin-dir`, and ▶ Run uses the
> modules of a project's enabled plugins, and Server setup checks their
> `[[requires]]`. The installers ship the first-party Unity plugin. The
> format itself is what the loader accepts today.

## Where plugins live

Installed plugins live in the daemon's state directory, one folder each,
named after the plugin:

```
<state_dir>/plugins/
  hello/
    plugin.toml
    claude/
      .claude-plugin/plugin.json
      skills/hello/SKILL.md
  unity/
    plugin.toml
    ...
```

Folders starting with `.` (e.g. an install in progress) and plain files are
ignored. Every other folder is loaded; a folder that fails to load (no
`plugin.toml`, a syntax error, a broken rule, or a folder name that doesn't
match the plugin's `name`) is listed as **broken** with its error, never
skipped silently.

### Bundled plugins

The first-party plugins in this repository's [`plugins/`](../plugins/)
folder (Unity) ship with the installers: in a `plugins` folder next to
`vibed` (Windows installer and portable zip, Linux tarball) or in the macOS
app's `Contents/Resources/plugins`. When `vibed` starts it installs each one
into `<state_dir>/plugins/` **once**, from that folder (so Settings → Plugins
shows it as installed from there, and **Update** works), and updates its
copy when an upgrade of Vibe IDE ships another version. A bundled plugin you
remove stays removed (the names already installed once are kept in
`<state_dir>/plugins/.bundled`), and a plugin of the same name installed
from somewhere else is left alone. Nothing is enabled: projects still turn
plugins on themselves. A daemon on a remote server (installed over ssh) has
no bundle: install the plugin there from its GitHub link,
`https://github.com/John-Willikers/vibe-ide/tree/master/plugins/unity`.

## Installing plugins

Open **Settings → Plugins** and paste a source into **Install**:

| Source | Example |
| --- | --- |
| A git URL (the plugin at the repository's root) | `https://github.com/John-Willikers/vibe-godot` |
| … at a branch, tag or commit | `https://github.com/John-Willikers/vibe-godot#v0.1.0` |
| … in a folder of the repository | `https://github.com/John-Willikers/vibe-ide#master:examples/plugins/hello` |
| A GitHub folder link | `https://github.com/John-Willikers/vibe-ide/tree/master/examples/plugins/hello` |
| A folder on the server (absolute, `~/` allowed) | `/home/me/my-plugin` |

**Example: the Godot plugin.** Godot 4 support is a third-party plugin in
its own repository, [John-Willikers/vibe-godot](https://github.com/John-Willikers/vibe-godot),
not bundled with Vibe IDE: paste `https://github.com/John-Willikers/vibe-godot`
into **Install** and it lists as `godot` with that source and the commit it
got. It follows the Unity plugin's layout (detect `project.godot`, Godot 4,
Node and Git LFS in Server setup, the `vibe-godot` Claude plugin with a
Godot MCP server and skill, and editor/play/export/import/git-setup Run
targets), and its README has the manual test. **Update** fetches its
`master` again.

**Example: the Bevy plugin.** [John-Willikers/vibe-bevy](https://github.com/John-Willikers/vibe-bevy)
(Bevy 0.20) installs the same way, as `bevy`, from
`https://github.com/John-Willikers/vibe-bevy`. It shows how one plugin
serves both the desktop and a remote server through `run_on`: its `dev`
(hot-patched `dx serve --hot-patch`), `run`, `build` and `dev-setup`
modules are `host`, so the GUI offers them only when it talks to a daemon
on the same computer, while its `web` module is `server`, a
`rust:1-bookworm` container that builds the wasm game with cargo's home
and target dir under `/cache` and serves it with
`ports = [{ port = 4000, label = "Game" }]` (see
[`[[run_module]]`](#run_module)). Connected over ssh, ▶ Run therefore lists
only `web`, with a **Game** link. Its `[detect]` is `Cargo.toml` (so every
Rust project gets the hint; its checks look for a `bevy` dependency), its
Server setup checks read each enabling project's `Cargo.lock` from
`VIBE_PROJECTS` to install the matching `dx` and `bevy_brp_mcp`, and its
Claude plugin, `vibe-bevy`, runs `bevy_brp_mcp` so Claude can query,
mutate and screenshot the running game over the Bevy Remote Protocol.

`vibed` clones (shallow, with `git` from the agent `PATH`, prompts off) or
copies the source into a dot-folder of `<state_dir>/plugins/`, checks it
exactly as the loader does, and only then moves it into place as
`<name>/`. The `.git` folder isn't kept, and where it came from (plus the
commit) is written to `<name>/.vibe-source`. Symlinks in a cloned
repository are left out, and a `:folder` that leads outside the repository
is refused; a local folder's symlinks are followed. A plugin that doesn't load is
refused with its error; installing a plugin whose name is already taken by
one from another source (or one copied in by hand) is refused too: remove
that one first. Installing again from the same source replaces it.

**Update** fetches the plugin again from its `.vibe-source` and checks it;
if that fails (the source is gone, the new version is broken, or it now
holds a different plugin) the installed copy is kept as it was. A plugin
copied into the folder by hand has no source and can't be updated.
**Remove** deletes the folder; projects that enable it then list it as
missing.

Every client connected to the server sees changes at once
(`PluginsChanged`).

## Enabling plugins for a project

A project turns plugins on in `.vibe/plugins.toml`, next to `.vibe/run.toml`.
It is committed with the repo, so everyone working on it gets the same set:

```toml
# Vibe IDE plugins this project enables (see docs/plugins.md).
# Settings -> Plugins edits this file and commits it.
enabled = ["godot"]

[plugin.godot]
version = "0.1.0"
commit = "3f2a9c1e..."
source = "https://github.com/John-Willikers/vibe-godot"
enabled_at = "2026-12-22T14:03:11-06:00"
```

`enabled` is what counts. A `[plugin.<name>]` table *pins* what was
installed when the plugin was turned on: the manifest `version`, the git
`commit` and `source` it was installed from (from `<name>/.vibe-source`,
when there is one) and when (`enabled_at`, RFC 3339, America/Chicago). Only
`version` is required, and files with just `enabled` are fine. Names that
aren't installed are reported as missing; a `[plugin.x]` for a name that
isn't in `enabled`, and unknown keys, are errors.

**Settings → Plugins → Projects** has a switch per installed plugin for
every project; it writes `.vibe/plugins.toml` in the project's main
checkout. A plugin you switch on is pinned at the installed version; the
plugins already on keep their pins, and one you switch off loses its pin.
When an installed plugin's `[detect]` matches a project that doesn't enable
it yet, the page asks: *"This looks like a Unity project: enable the Unity
plugin?"*.

**The commit.** When the main checkout is on its default branch (`master`,
else `main`), the switch then commits `.vibe/plugins.toml` (and a
`.vibe/run.toml` it just wrote, see below) there, and nothing else: your
other staged and unstaged work is left exactly as it was. The message says
what changed (*"Enable the godot plugin 0.1.0 (Vibe IDE)"*, *"Disable the
unity plugin (Vibe IDE)"*), plus the `run.toml` targets when it wrote one.
It is never pushed: push when you like. The page shows *"Committed to master
as 3f2a9c1."*

It writes the files but doesn't commit them, and the page says why, when
the main checkout is on another branch or a detached HEAD, is in the middle
of a merge, rebase, cherry-pick or revert, or when `.vibe/plugins.toml` or
`.vibe/run.toml` already had uncommitted changes of your own (a file
exactly as Settings wrote it doesn't count). Commit them yourself then.
Session worktrees without a `.vibe/plugins.toml` of their own use the main
checkout's in the meantime (see "How sessions get it" below).

**Version drift.** After a plugin **Update**, a project may pin another
version than the one installed. The project's row in Settings and the
warnings of a Claude session starting in it then say so (*"godot: project
pins 0.1.0, installed 0.2.0"*). The installed version is still used; turn
the plugin off and on to re-pin it.

**A starting `.vibe/run.toml`.** When the plugin you switch on has Run
modules with a [`suggest`](#run_module) and the main checkout has no
`.vibe/run.toml` yet, the same switch writes one there too, with every
target the project would be offered (the plugins' suggestions, plus a Rust
binary or an npm `dev`/`start` script the project has). The page says so
(*"Also wrote .vibe/run.toml with 6 Unity targets (editor, play, build,
tests, pipeline, git-setup)."*) and commits it with `.vibe/plugins.toml`
(see above): sessions created after that see the targets as the project's
own, and you (or the agent) add more by copying a `[[target]]`
table, e.g. one per scene. An existing `.vibe/run.toml` is never touched
(not overwritten, not merged into), and switching a plugin off leaves it
alone.

Sessions that started before the file was committed still show the
targets as suggestions. Their Run view then has **Save as .vibe/run.toml**,
which writes the same file into that session's worktree (a change in its
diff), unless one is already there.

## `plugin.toml`

```toml
schema = 1                     # required; this format is schema 1
name = "unity"                 # required; also the folder name
version = "0.1.0"              # required
description = "Unity game projects: Editor via MCP, open/play/build"
homepage = "https://github.com/..."

# A Claude Code plugin folder (skills, commands, agents, hooks, .mcp.json),
# relative to this folder. Passed to Claude with --plugin-dir in sessions
# of projects that enable the plugin.
claude_plugin = "claude"

# Git-ignored cache folders, relative to the project root, that new session
# worktrees get as block clones of the main checkout's (see below).
worktree_clone = ["Library"]

# Which projects it suits; drives the "enable for this project?" hint.
[detect]
files = ["ProjectSettings/ProjectVersion.txt"]

# Tools it needs on the host, with per-OS install commands.
[[requires]]
id = "unity-hub"
label = "Unity Hub"
check = ["unityhub", "--version"]
install.windows = "winget install -e --id Unity.UnityHub"
install.macos = "brew install --cask unity-hub"

# Run modules it adds to ▶ Run.
[[run_module]]
name = "unity-play"
describe = "Open the project in the Unity Editor and enter Play mode"
run_on = "host"
run = "..."

# Agent presets it adds, same keys as [agents.*] in config.toml.
[agents.my-agent]
command = "my-agent"
```

> **Put top-level keys first.** In TOML, a key written after a `[table]` or
> `[[array]]` header belongs to that table. `claude_plugin = "claude"` placed
> after `[[requires]]` becomes a key of the requirement, which is then
> refused as unknown. Keep `schema`, `name`, `version`, `description`,
> `homepage`, `claude_plugin` and `worktree_clone` above the first header.

### Rules

The loader refuses a manifest (and says why, naming the file) when:

- it isn't valid TOML, or has a **key it doesn't know**, anywhere. A typo
  fails loudly rather than silently doing nothing;
- `schema` is missing, not an integer, or not `1`. A manifest for a newer
  schema says so instead of tripping over the keys that schema added;
- a **name** (`name`, a requirement `id`, a run module `name`, an agent
  name) isn't 1–64 characters of `a-z`, `0-9` and `-`, starts or ends with
  `-`, or is a reserved Windows device name (`con`, `nul`, `com1`...). The
  plugin name is a folder name, so it must be safe as one on every OS;
- a **path** is absolute (`/x`, `\x`, `C:\x`), uses `..`, or is empty.
  `claude_plugin` must also exist as a folder inside the plugin folder, and
  may not lead out of it through a symlink. A `worktree_clone` path also
  may not be the project root itself (`.`), be inside `.git`, or be listed
  twice;
- `version` is empty, or two requirements/run modules share a name;
- a requirement's `action` is empty, longer than 40 characters or not one
  line, or its `after` names an unknown id or itself, or requirements
  wait on each other in a cycle;
- a run module's `defaults` key isn't 1–64 of `A-Z`, `a-z`, `0-9`, `_`
  and `-`, or its `suggest` isn't a valid target name.

Run module templates are checked when a target uses them (an unknown
placeholder is then an error on that target in the Run view).

### `[detect]`

| Key     | Meaning |
|---------|---------|
| `files` | Paths relative to a project's root. The plugin suits the project when **any** of them exists. Empty or missing: never suggested. |

### `[[requires]]`

A tool the plugin needs on the machine the daemon runs on. The Setup view
checks each one and offers its install command in a setup terminal.

| Key       | Meaning |
|-----------|---------|
| `id`      | Unique within the plugin (`a-z0-9-`). |
| `label`   | What the Setup view shows. |
| `check`   | A command as an argv array, e.g. `["unityhub", "--version"]`. Installed when it runs and exits 0. |
| `path`    | A file or folder that exists when the tool is installed. |
| `any_of`  | A list of checks, installed when any passes. Each is an argv array (a command) or a string (a path): `any_of = [["unity", "-version"], "C:/Program Files/Unity/Hub/Editor"]`. |
| `install.windows`, `install.macos`, `install.linux` | Shell command lines that install the tool on that OS. All optional; with none for the host's OS, the plugin's `homepage` is shown instead. |
| `action`  | The text of its button, e.g. `action = "Sign in to Unity"`, for steps that aren't installs. Optional; the default is **Install**. One line of at most 40 characters, not empty. |
| `after`   | Ids of requirements of the **same plugin** that must pass first, e.g. `after = ["unity-cli", "unity-editor"]`. Optional. Each id must exist, a requirement can't name itself, and the requirements can't wait on each other in a cycle. |

Exactly one of `check`, `path` and `any_of` is set.

A three-step setup in order, each step waiting for the one before:

```toml
[[requires]]
id = "tool"
label = "The tool"
check = ["tool", "--version"]
install.windows = "winget install -e --id Some.Tool"

[[requires]]
id = "account"
label = "Tool sign-in"
check = ["tool", "auth", "status"]
install.windows = "tool auth login"
action = "Sign in"
after = ["tool"]

[[requires]]
id = "license"
label = "Tool license"
check = ["tool", "license", "status"]
install.windows = "tool license activate"
action = "Get a license"
after = ["tool", "account"]
```

How Settings → Server setup uses them:

- Only plugins that **at least one project enables** are checked. Their
  requirements show below the built-in items, one card per plugin, and are
  checked again whenever a plugin is installed, updated, removed, enabled
  or disabled.
- A `check` command's program is looked up on the agent `PATH` (with
  `PATHEXT` on Windows, so `unityhub` finds `unityhub.exe`); a program
  written as a path (`./scripts/check.sh`) is relative to the plugin's
  folder. It runs in the plugin's folder with `VIBE_PLUGIN_DIR` set to
  it and `VIBE_PROJECTS` set to the main checkouts of the projects that
  enable the plugin, joined like `PATH` (`:` on Linux and macOS, `;` on
  Windows), so a check can look at what those projects need (the Unity
  plugin reads the Editor version each one names). The first line it
  prints (stdout, else stderr) is shown, usually its version. A check gets 10 seconds (all requirements are checked at
  once); one that runs longer counts as failed. Don't leave processes
  running in the background: output they print after the check exits is
  ignored.
- A `path` starting with `~/` is in the home folder; a relative one is in
  the plugin's folder.
- **Install** runs `install.<os>` as a setup terminal on the server: with
  `sh -c` on Linux and macOS, PowerShell (`-Command`) on Windows, in the
  plugin's folder, with `VIBE_PLUGIN_DIR` and `VIBE_PROJECTS` set as for
  the checks. When it exits the
  requirement is checked again and turns green if it is now met. Only
  plugins some project enables can install their requirements. The
  button says what `action` says, **Install** without one.
- A requirement that isn't met while one of its `after` isn't either has
  no button: it says "Do <label of the first unmet one> first." and gets
  its button once that one is green. Ordering only works within a plugin,
  not across plugins or against the built-in items.

### `claude_plugin`

A folder in the Claude Code plugin format (a `.claude-plugin/plugin.json`
plus `skills/`, `commands/`, `agents/`, `hooks/`, `.mcp.json`...). Claude
sessions in projects that enable the plugin get it with `--plugin-dir`, so
its skills and MCP servers are there without touching the project's own
`.claude/` folder.

How sessions get it:

- On every start of a Claude session (new, resumed, console or chat),
  `vibed` reads the session worktree's `.vibe/plugins.toml` and passes
  `--plugin-dir <state_dir>/plugins/<name>/<claude_plugin>` for each enabled
  plugin that has one. Sessions in other projects, and non-Claude agents,
  get nothing. It sits next to the user's own MCP servers (no
  `--strict-mcp-config`). When the worktree has no `.vibe/plugins.toml`
  of its own (an open session, or one branched before the file was
  committed), the project's main checkout's file is used instead, which
  is where Settings → Plugins writes it. So enabling a plugin applies to a
  Claude session at its next start (resumed or new) without committing
  anything, and to the Run view right away (the profile is read on every
  request; its notes name the plugins taken from the main checkout). A
  worktree that has its own file always wins, so committing it makes the
  set part of the branch.
- Plan threads and spikes run with `--strict-mcp-config`, under which
  Claude skips a plugin's MCP servers. For them, the plugin's servers (from
  `.mcp.json`, or `mcpServers` in `.claude-plugin/plugin.json`) are passed
  with `--mcp-config` too, named as Claude names plugin servers
  (`plugin_<plugin>_<server>`, so tools are still
  `mcp__plugin_<plugin>_<server>__<tool>`), with `${CLAUDE_PLUGIN_ROOT}`
  filled in.
- A plugin that is enabled but not installed, or broken, is skipped; the
  session starts anyway, and the warning shows in the session's header
  (`SessionInfo::warnings`) and the daemon log.
- `--plugin-dir` needs a Claude Code that has it (checked with 2.1.280).
  Rather than trusting a version number, `vibed` asks `claude --help` once
  per binary; when the flag isn't listed, plugins are left out with a
  warning to update Claude Code.

The [`hello`](../examples/plugins/hello/) example ships a `hello` skill and
a tiny dependency-free MCP server (`claude/mcp/hello-server.js`, run with
`node`) with one tool, `say_hello`: enable it for a project, start a
Claude session there, and `/mcp` lists `plugin:hello:hello`.

### `worktree_clone`

Git-ignored cache folders, relative to the project root, that a fresh
session worktree would otherwise rebuild from scratch: Unity's `Library`,
Godot's `.godot`. When a session is created in a project that enables the
plugin, and the worktree's volume can block-clone files from the main
checkout (Btrfs, XFS, APFS, ReFS or a Windows Dev Drive; the same check
that makes the worktree itself out of clones), each listed folder is cloned
from the main checkout into the worktree before the agent starts. The clone
shares the main checkout's blocks, so it takes next to no disk space and
the engine opens without a full re-import.

- Folders are walked: sub-folders are recreated, regular files cloned
  (keeping their times), symlinks and anything else left out. A folder the
  main checkout doesn't have, or that already exists in the worktree, is
  skipped.
- **Nothing is ever copied.** Where cloning isn't possible (ext4, NTFS,
  another volume, `VIBE_NO_CLONE=1`) the folders are left out and the
  daemon log says so: a full copy of a cache costs more than the engine
  rebuilding it. A folder that fails partway is removed again, so a
  worktree never holds half a cache.
- The cloning runs on a background thread, and the session waits for it at
  most two minutes; what isn't done by then is cancelled and left out. The
  log names each folder with its file count and size.
- The caches are cloned once, when the worktree is made; they aren't kept in
  sync afterwards.

### `[[run_module]]`

A module for ▶ Run targets (`module = "<name>"` in `.vibe/run.toml`),
available in projects that enable the plugin.

| Key        | Meaning |
|------------|---------|
| `name`     | Unique within the plugin (`a-z0-9-`). |
| `describe` | One line for the Run view. |
| `run_on`   | `server` (default: a container on the server), `client` (built on the server, run on your machine) or `host` (straight on the daemon's machine, no container: GUI tools like the Unity Editor). |
| `image`    | Container image (default `debian:bookworm`). Not allowed with `run_on = "host"`. |
| `build`, `run` | Command templates; at least one is set. The build runs first, then the program. Each is one command line, or one per shell: `run = { unix = "...", windows = "..." }` (see below). |
| `defaults` | Values for `{target.<key>}` placeholders a target doesn't set: `defaults = { scene = "Assets/Scenes/Main.unity" }`. |
| `ports`    | Ports the program listens on in its container, with the shape of a target's `ports` (`port`, optional `label`, optional `path`, default `/`): `ports = [{ port = 4000, label = "Game" }]`. ▶ Run shows a link for each. Used by targets that set no `ports` of their own (a target's `ports` replace them), so a suggested target needs nothing extra in `.vibe/run.toml`. Ports are not zero, not listed twice, and their `path` starts with `/`. Only with `run_on = "server"`: a `client` program can't publish ports and a `host` one already listens on the host. |
| `suggest`  | A target name (letters, digits, `-`, `_`, `.`). Projects that enable the plugin and have no `.vibe/run.toml` yet get a target of that name using this module, e.g. "Play" and "Build" for a Unity project. Enabling the plugin in Settings writes these targets into a new `.vibe/run.toml` (see [Enabling plugins for a project](#enabling-plugins-for-a-project)), so they become the project's own once committed. |

**Templates.** `build` and `run` are shell command lines with placeholders:

| Placeholder      | In a container (`server`, `client`) | On the host (`host`) |
|------------------|-------------------------------------|----------------------|
| `{worktree}`     | `/work` (the session's worktree)    | the worktree's real path |
| `{plugin_dir}`   | `/plugin` (this plugin's folder, mounted read-only) | the plugin folder's real path |
| `{target.name}`  | the target's name                   | the same |
| `{target.<key>}` | the target's own key `<key>`, else `defaults.<key>` | the same |

Values are inserted already quoted as one word for the shell that runs the
command (`sh` in containers and on Linux/macOS hosts, `cmd.exe` on Windows
hosts), so paths with spaces just work: write `unity -projectPath
{worktree}`, not `"{worktree}"`. `cmd.exe` can't take a value with a double
quote, a `%` (it expands `%VAR%` even inside quotes) or a line break; such a
value is an error, and that includes the worktree or plugin folder path on a
Windows host. Host commands run with `cmd.exe /d /v:off /s /c`, so `!x!`
is never expanded either. Write `{{` and `}}` for
literal braces (a shell's `${HOME}` is `${{HOME}}`); any other `{...}` is an
error, so a typo in a placeholder fails instead of reaching the shell. On a
Windows host, the lines of a multi-line command are joined with `&&`.

**One command per shell.** A host command runs with `sh` on Linux and macOS
but `cmd.exe` on Windows, and the same line rarely works in both. Give
`build` or `run` as a table to write each:

```toml
run = { unix = "sh {plugin_dir}/scripts/open.sh {worktree}", windows = "powershell -NoProfile -ExecutionPolicy Bypass -File {plugin_dir}\\scripts\\open.ps1 {worktree}" }
```

`unix` is for `sh` (containers, Linux and macOS hosts), `windows` for
`cmd.exe` (Windows hosts); only the keys `unix` and `windows` are allowed,
and a string still means "every shell". A module with no command for the
shell it would run in is an error on the target that uses it ("has no
command for Windows (cmd.exe)"), and a container module (`server`,
`client`) needs `unix`. The `{target.<key>}` parameters of all the
variants are the module's parameters. Paths built from a placeholder work
in both shells: `{plugin_dir}/x` in `sh`, `{plugin_dir}\x` in `cmd.exe`
(a quoted value followed by more text is still one argument).

**Targets using a plugin module.** The `{target.<key>}` keys are the
module's parameters: a target sets them next to its other keys, and a key
no template uses is refused (`unknown key`), as are `build`/`run` (the
module brings them) and a `run_on` other than the module's. `env` works as
for any target. Templates can't read the built-in target keys (`image`,
`ports`...) except `name`.

```toml
# .vibe/run.toml
[[target]]
name = "play-level-2"
module = "unity-play"
scene = "Assets/Scenes/Level2.unity"   # {target.scene}
```

**Host runs** (`run_on = "host"`, in a run module or on a plain
`module = "command"` target) run on the machine the daemon runs on, in the
session's worktree, with no container: the build, then the program, each
through the host's shell. They take no `image`, `dockerfile`, `setup`,
`ports` or `artifacts`, and don't need Docker. Their output streams to the
Run view like any run, and **Stop** ends the program with everything it
started (a process group on Linux/macOS, a Job Object on Windows). The GUI
offers host targets only when it is connected to a daemon on the same
computer (local or WSL, not ssh), so a remote server never opens a window
nobody can see.

A module whose name is already taken (by a built-in module, `command` or
`cargo`, or by a plugin enabled earlier in `.vibe/plugins.toml`) is left out.

### `[agents.<name>]`

Agent presets, with the keys of `[agents.*]` in `config.toml`: `command`
(required), `protocol`, `args`, `acp_args`, `resume_args`, `hooks`,
`session_prompt`. A plugin can add agents but not redefine a built-in one
(`claude`, `gemini`, ...).

## Writing a plugin

1. Copy `examples/plugins/hello/` (or `plugins/unity/` for a fuller one)
   and rename the folder and `name`.
2. Fill in `[detect]`, `[[requires]]` and the rest as needed; delete what
   you don't use (every section is optional).
3. Put skills, commands and `.mcp.json` for Claude in `claude/`.
4. Symlink or copy the folder into `<state_dir>/plugins/` and enable it in a
   project's `.vibe/plugins.toml`.

Check a manifest from Rust with `vibe_plugin::Plugin::load(dir)`; errors
name the file and the rule it breaks.

## Worked example: the Unity plugin

[`plugins/unity/`](../plugins/unity/) is the first-party plugin for Unity
game projects, and the reference for writing plugins: it uses every part of
the format. It ships with the installers ([Bundled plugins](#bundled-plugins))
and installs anywhere from
`https://github.com/John-Willikers/vibe-ide/tree/master/plugins/unity`.

With it, a Claude session in a Unity project can see and change the open
scene through **Unity MCP**, and ▶ Run can open the project in its Editor,
enter Play mode, build a player and run the tests. Everything goes through
the **Unity CLI** (`unity`, 1.0 since November 2026), which installs
Editors, opens, builds and tests projects, and is the MCP server: its
`unity mcp` command replaces the deprecated MCP server of the AI Assistant
package.

```
plugins/unity/
  plugin.toml                     detect, requires, run modules
  claude/                         the Claude Code plugin (--plugin-dir)
    .claude-plugin/plugin.json    named "vibe-unity"
    .mcp.json                     the Unity MCP server: unity mcp --tool-groups
    skills/unity-project/SKILL.md Unity conventions for Claude
  scripts/unity.ps1               Windows helper (PowerShell 5.1)
  scripts/unity.sh                Linux/macOS helper (sh)
  templates/unity.gitignore       Unity's .gitignore
  templates/unity.gitattributes   Git LFS rules for binary assets
```

### How it uses each part

**`[detect]`**: `ProjectSettings/ProjectVersion.txt`, which every Unity
project has; Settings → Plugins then offers to enable the plugin.

**`[[requires]]`** (Settings → Server setup, under "unity"):

In this order, the first four one button each, each waiting (`after`) for
the one before:

| Requirement | Button | After | Check | Install (Windows / macOS / Linux) |
|---|---|---|---|---|
| Unity CLI | Install | | `unity --version` | `unity.ps1 cli-install` (winget) / `brew install --cask unity-cli` / `curl -fsSL https://unity.com/install.sh \| bash` |
| Unity Editor (the versions your projects use) | Install Unity Editor | Unity CLI | `scripts/unity.ps1 check` (PowerShell) or `scripts/unity.sh check` (sh), whichever runs | `unity.ps1 install` / `unity.sh install` |
| Unity account (signed in) | Sign in to Unity | Unity Editor | `unity.ps1 auth-check` / `unity.sh auth-check` | `unity.ps1 auth-login` / `unity.sh auth-login` |
| Unity Personal license (terms accepted) | Get a free license | Unity account | `unity.ps1 license-check` / `unity.sh license-check` | `unity.ps1 license-activate` / `unity.sh license-activate` |
| Git LFS | Install | | `git lfs version` | `unity.ps1 lfs-install` (winget) / `brew install git-lfs` / `apt-get install git-lfs` |
| Unity Hub (optional) | Install | | `unity.ps1 hub-check` on Windows (the registry, then the usual folders); its install path on macOS/Linux | `unity.ps1 hub-install` (winget) / `brew install --cask unity-hub` / `unity hub install` |

The Hub isn't needed: the steps above sign in and get the license through
the Unity CLI. It's there for people who like Unity's own app.

On Windows the Hub can be anywhere (winget and Unity's installer choose),
so `unity.ps1 hub-check` asks Windows: the "Unity Hub" uninstall entry in
the registry (`HKLM`, its `WOW6432Node` and `HKCU` `...\Uninstall\*`),
from its `InstallLocation` or the folder of its `DisplayIcon` /
`UninstallString`, then `Unity Hub` under Program Files (both) and
`%LOCALAPPDATA%\Programs`. It prints the `Unity Hub.exe` it found, which
the row shows. The three winget installs (`cli-install`, `lfs-install`,
`hub-install`) count winget's "already installed" answers as done
(`APPINSTALLER_CLI_ERROR_PACKAGE_ALREADY_INSTALLED` 0x8A150061 and
`APPINSTALLER_CLI_ERROR_UPDATE_NOT_APPLICABLE` 0x8A15002B, which a plain
`winget install` of an installed package exits with): pressing Install
on something Setup couldn't see ends with exit code 0 and a re-check,
not "Exited with code 1". Other winget exit codes pass through.

The Editor check is why checks get `VIBE_PROJECTS`: it reads
`m_EditorVersion` from each enabled project's `ProjectVersion.txt`, asks
`unity editors path <version>` whether it's installed (exit 11 when not),
and prints the versions it found ("Unity Editor 6000.3.7f1 installed"), or
fails listing the missing ones. `ProjectVersion.txt` comes from the
repository (maybe a clone you don't trust), and Setup runs the check
unasked, so a version is only used when it looks like one
(`6000.3.7f1`: `^[0-9]+\.[0-9]+\.[0-9]+[abfpx][0-9]+$`, changeset
`^[0-9a-f]{12}$`); anything else fails the check with "Unrecognised Editor
version in <project>" without running `unity`. **Install Unity Editor**
runs `unity install <version> -c <changeset> --yes --accept-eula` for each
missing one (the changeset from `m_EditorVersionWithRevision`) with
`UNITY_NON_INTERACTIVE=1`, in a setup terminal, after saying it's about
5–10 GB and can take 20 minutes or more; then `unity terms accept <version>
--yes` (the Editor's Software Terms, so it opens without their dialog). It
doesn't need a signed-in account. Both scripts are in `any_of`: on Windows
the PowerShell one runs (`sh` is usually not on the `PATH`); elsewhere
`powershell` isn't there and `sh` runs.

**Sign in to Unity** runs `unity auth login`: it opens the browser on the
computer the daemon runs on (the Windows desktop in local mode). Without a
browser (a headless Linux server), the setup terminal shows a
`https://services.api.unity.com/app-linking/…` link to open on any device;
the CLI waits until you've signed in there. The check runs `unity auth
status --json`: exit 0 is signed in (it prints "Signed in as <account>"),
exit 3 is signed out.

**Get a free license** first says that pressing it accepts Unity's
Personal license terms (with the link,
<https://unity.com/legal/editor-terms-of-service/software>), then runs
`unity license activate --personal --accept-eula` (exit 3: not signed in).
The check runs `unity license --json`: exit 0 with a non-empty list in its
`data` passes; exit 3 says "Sign in to Unity first"; exit 6 says "The Unity
licensing client can't run on this computer", which is its own error, not
"no license" (on Linux the licensing client the CLI downloads needs glibc
2.32 or newer: Ubuntu 20.04 can't run it). Plus/Pro serials and floating
license servers aren't handled: activate those by hand (`unity license
activate --serial ...`) and the check turns green.

**`claude_plugin`**: `claude/.mcp.json` registers the Unity MCP server:

```json
{ "mcpServers": { "unity": { "type": "stdio", "command": "unity", "args": ["mcp", "--tool-groups"] } } }
```

`--tool-groups` gives one tool per command group (`scene`, `gameobject`,
`asset`, `console`, `editor_playmode`, `test`...) instead of ~180, which is
what `unity mcp configure` writes too. There is no `--project-path`: Claude
starts the server in the session's worktree, and `unity mcp` drives the
running Editor whose project contains its folder (the worktree's own
Editor; worktrees live under the projects root, not inside another
checkout, so no other Editor matches). The Claude plugin is named
`vibe-unity`, not `unity`, so it doesn't clash with Unity's own Claude Code
plugin (`unity@claude-plugins-official`, skills only), which can be used
next to it. Tools are `mcp__plugin_vibe-unity_unity__<group>`. The
`unity-project` skill tells Claude the Unity rules: open the Editor first,
the Pipeline package, never hand-edit `.meta` files or scenes/prefabs (use
the tools), one `MonoBehaviour` per file, assembly definitions, recompile
and read the Console, Play mode and tests.

**`worktree_clone`**: `["Library"]`. On a Dev Drive (or another volume that
can block-clone), a new session's worktree starts with the main checkout's
`Library` as clones, so the Editor opens it without a full re-import and
the cache barely costs disk space. Elsewhere the worktree starts without
one, as before.

**`[[run_module]]`**, all `run_on = "host"` (offered when Vibe IDE is
connected to a daemon on the same computer). Projects without a
`.vibe/run.toml` get the suggested targets, and enabling the plugin writes
them into a new `.vibe/run.toml` to commit:

| Target | Module | Runs |
|---|---|---|
| `editor` | `unity-editor` | `unity.sh open` / `unity.ps1 open`: checks the project's Editor version is installed, starts that Editor on the worktree, and waits until it's ready (`unity wait ready`, when the project has the Pipeline package; without it, a warning pointing to the `pipeline` target) |
| `play` | `unity-play` | `unity.sh play` / `unity.ps1 play {worktree} {target.scene}`: in the open Editor, opens `scene` (if set) and enters Play mode. `scene` defaults to `""`, the scene already open |
| `build` | `unity-build` | `unity build {worktree} --target <build_target> --output <output>`; `auto` (the default) is this OS's desktop player into `Builds/<target>/<productName>` |
| `tests` | `unity-test` | `unity test {worktree} --mode EditMode --output Logs/test-results.xml` (`mode`, `results` are parameters); the results print in the run's log |
| `git-setup` | `unity-git-setup` | adds what's missing from Unity's `.gitignore` and the Git LFS rules (`.gitattributes`), and `git lfs install --local` |
| `pipeline` | `unity-pipeline` | `unity pipeline install --project-path {worktree}`: adds `com.unity.pipeline` (sign in first: **Sign in to Unity** in Server setup) |

**`play` and the Pipeline package.** `play` drives the running Editor
through the Pipeline package's commands (`unity command --project-path
<worktree> ...`, from `com.unity.pipeline` 1.2's command reference): it
checks the scene path first (relative, under `Assets/`, ending in
`.unity`, no `..` or `\`, the file exists in the worktree; anything else
is refused before `unity` runs, since the path comes from the
repository), then fails unless `Packages/manifest.json` lists
`com.unity.pipeline`, then asks `editor status` (no answer: "run the
editor target first"). With a scene it runs `editor.playmode stop` (a
scene can't be opened in Play mode; it succeeds in Edit mode too),
`unity wait ready`, and `scene open --path <scene>`, which refuses to
replace a scene with unsaved changes (the helper passes neither `--save`
nor `--discard`: save in the Editor and run again); then `editor.playmode
start`. Projects not made with `unity projects create` (Unity Hub's New
project, older projects) lack the Pipeline package, which is why
`pipeline` is suggested too: `editor` warns and `play` fails, both
saying to run it.

The Editor launch is the reason for [per-shell commands](#run_module): it
needs PowerShell on Windows and `sh` elsewhere. It is also why `editor`
**starts the Editor outside the run**: a session has one run at a time, and
starting the next one (Play, Build...) stops the previous run with
everything it started. So the helper starts the Editor on its own
(Windows: through WMI, `Win32_Process.Create`, which is outside the run's
Job Object; macOS: `open -n -a <Unity.app> --args -projectPath`; Linux:
`setsid -f`), falling back to `unity open`; the `editor` run ends once the
Editor is up, and the Editor stays open until you close it. `play` then
works in it; `build` and `tests` start their own batch-mode Editor, which
Unity refuses while the project is open in another one: close the Editor
first, or ask Claude to run the tests in the open Editor (`test` tool).

Other targets are plain `.vibe/run.toml` entries using the modules, such
as one Play target per scene (the `unity-project` skill shows Claude the
modules, their parameters and these examples, so "add a Play target for my
AI sandbox scene" gets a valid target):

```toml
[[target]]
name = "play-ai-sandbox"
module = "unity-play"
scene = "Assets/Scenes/AISandbox.unity"

[[target]]
name = "playmode-tests"
module = "unity-test"
mode = "PlayMode"
results = "Logs/playmode-results.xml"

[[target]]
name = "windows-build"
module = "unity-build"
build_target = "StandaloneWindows64"
output = "Builds/Windows/MyGame.exe"
```

**Git hygiene** is a Run target (`git-setup`) rather than a Setup action:
Setup's actions are per machine, while `.gitignore` and `.gitattributes`
belong to a project, and as a run in the session's worktree the changes show
up in its diff for review and commit like any other. Files committed before
keep their old form; moving them into LFS rewrites history (`git lfs
migrate`), which the target doesn't do.

### Open questions, answered

- **Does Unity MCP need the Editor open?** Yes. `unity mcp` starts without
  an Editor, but then lists only one tool, `unity-cli-status`, which says
  why the Editor's tools are missing. When an Editor opens the project it
  connects and the tools appear (MCP `tools/list_changed`), without
  restarting the session. The Editor also needs the **Unity Pipeline
  package** (`com.unity.pipeline`, Unity 6.0 or later): `unity projects
  create` adds it to new projects; older ones get it from the `pipeline`
  target or `unity pipeline install`. So: run **editor** before asking
  Claude to work in the scene.
- **Worktrees and `Library/`:** each session worktree is its own Unity
  project folder with its own `Library/` cache, so the first `editor` run
  in a new session imports the whole project (slow on big projects). The
  Unity CLI's own guidance for worktrees is the same model: one Editor per
  worktree, each call pinned to its own project. Not solved here; a
  Unity Accelerator (`UNITY_ACCELERATOR`, a local cache server) makes
  re-imports much faster, and copying `Library/` from the main checkout into
  a new worktree, or a "one session at a time in the main checkout" mode,
  are possible follow-ups.

### What is verified, and what isn't

Checked against Unity's documentation (docs.unity.com/en-us/unity-cli, CLI
1.3.0, December 2026) and Unity's `unity-cli` agent skill: `unity mcp` and
its `--tool-groups`, the target resolver (`--project-path`, else the
Editor whose project holds the current folder), `unity open` (and that its
`--wait` isn't supported on Windows), `unity editors path` (exit 11 when not
installed), `unity install <version> -c <changeset>`, `unity build --target
--output`, `unity test --mode --output` (exit 8 when tests fail), `unity
command editor.playmode start`, `unity wait ready`, `unity pipeline
install`, the winget ids `Unity.CLI` and `Unity.UnityHub`, and the Homebrew
casks `unity-cli` and `unity-hub`. From the Pipeline package's command
reference (`docs.unity3d.com/Packages/com.unity.pipeline@1.2`, December
2026): `scene open --path` (path relative to `Assets/`, prefix and
`.unity` optional; blocked in Play mode; refuses unsaved changes without
`--save`/`--discard`), `editor.playmode stop` and `start` (both succeed
when already in that mode), `editor status`, and the `unity command
<group> <name> --<arg> <value>` form.

Not verified (this was written on a Linux server with no Unity):

- `unity.ps1` hasn't run anywhere yet (no PowerShell here); `unity.sh` is
  tested against a fake `unity` (`crates/vibe-plugin/tests/unity_scripts.rs`).
- `play` with a scene against a real Editor: that `unity wait ready`
  returns once `editor.playmode stop` has left Play mode (if it returns
  early, `scene open` fails with "blocked in Play mode": run `play` again),
  and that `editor status` fails fast when no Editor has the worktree open.
- The exact output of `unity editors path`: the helpers take the first line
  that names an existing path, then fall back to the Hub's default folders
  (`C:\Program Files\Unity\Hub\Editor\<version>`,
  `/Applications/Unity/Hub/Editor/<version>`, `~/Unity/Hub/Editor/<version>`).
- That an Editor started through WMI on Windows shows its window and
  licenses normally, and that `unity open` (the fallback) leaves the Editor
  running when the next run stops the `editor` run.
- That Setup's `PATH` lookup finds `unity.exe` when the CLI is installed
  from winget (an MSIX app execution alias in
  `%LOCALAPPDATA%\Microsoft\WindowsApps`). If the CLI shows as missing
  after installing, restart Vibe IDE (the daemon's `PATH`), or install it
  with Unity's script instead: `irm https://unity.com/install.ps1 | iex`.
- That Claude Code picks up the tools when the Editor connects after the
  session started (`tools/list_changed`). If not, `/mcp` → reconnect
  `plugin:vibe-unity:unity`.
- The sign-in and license checks' JSON when they pass (CLI 1.4, seen only
  signed out here): `auth-check` takes the account from `data.account` (a
  string, or its `email`/`username`/`name`), and falls back to "Signed in
  to Unity"; `license-check` passes when `unity license --json` exits 0
  with any non-empty list in its `data`. If a licensed PC shows "No Unity
  license on this computer", that shape is wrong.
- `unity license` with a working licensing client at all (it exits 6 on
  this server, whose glibc is too old for it).

### Manual test on Windows

The end-to-end check (issue #43, task 6), on a Windows PC with Vibe IDE in
local mode ("This computer"):

1. Install this build of Vibe IDE and start it. Settings → Plugins lists
   **unity** as installed (from `...\Vibe IDE\plugins\unity`).
2. Get a Unity project in a git repository: on a clean PC (no Unity at
   all, the case to test first), clone one, or copy any Unity project's
   folder and `git init; git add -A; git commit -m init` it. (With the
   Unity CLI already set up, `unity projects create MyGame --no-cloud`
   makes one with the Pipeline package.)
3. Add the folder as a project in Vibe IDE. Settings → Plugins offers to
   enable the Unity plugin ("This looks like a Unity project"): enable it.
   It commits `.vibe/plugins.toml` (and `.vibe/run.toml`) on `master` and
   says "Committed to master as ...".
4. Settings → Server setup: the **unity** card lists Unity CLI, Unity
   Editor, Unity account, Unity Personal license, Git LFS and Unity Hub
   (optional). Only **Install** (Unity CLI) has a button at first; the
   Editor, account and license rows say "Do <the one before> first."
   Press, in order, each once its row gets its button, and wait for its
   setup terminal to finish:
   - **Install** (Unity CLI): winget installs it. (If it stays red,
     restart Vibe IDE: see the `PATH` note above.)
   - **Install Unity Editor**: says it's ~5–10 GB, then installs the
     project's version without any question, and ends with "Unity
     <version> is installed: done." The row turns green ("Unity Editor
     6000.3.7f1 installed").
   - **Sign in to Unity**: the browser opens; sign in (or make a free
     account), and the terminal says "Signed in: done." The row shows
     "Signed in as <your account>".
   - **Get a free license**: the terminal says pressing it accepts Unity's
     Personal license terms (with the link), activates, and the row shows
     "Unity license active".
   Install Git LFS (and the Hub, if you want it): the card ends all green.
   With the Hub already installed, its row is green with the path to
   `Unity Hub.exe`; pressing Install anyway ends "Unity.UnityHub is
   already installed." and exit code 0.
   Note what `unity auth status --json` and `unity license --json` print
   in PowerShell now (signed in, licensed), for the checks' JSON parsing.
5. Start a Claude session on the project. `/mcp` lists
   `plugin:vibe-unity:unity`; `/skills` (or asking "what Unity skill do you
   have?") shows `unity-project`.
6. ▶ Run → **editor**: the project's Editor opens on the session's worktree
   (the first import takes a while), and the run ends with "The Editor is
   ready".
7. Ask Claude: "Build a small scene: a ground plane, a cube that rotates
   with a script, a light and a camera looking at it; save it as
   Assets/Scenes/Main.unity and add it to the build settings". Watch the
   Editor change; check Claude used the `mcp__plugin_vibe-unity_unity__*`
   tools, didn't hand-edit the `.unity` file, and the Console has no errors.
8. ▶ Run → **play**: the Editor enters Play mode on the open scene and the
   cube spins. Then ask Claude: "make a second scene, Assets/Scenes/Two.unity,
   and add a Play target for it"; check its target uses `module =
   "unity-play"` with `scene = "Assets/Scenes/Two.unity"`. Run it while the
   first scene plays: Play mode stops, Two opens, and Play mode starts
   again. Leave Play mode in the Editor. On a project without the Pipeline
   package (made in Unity Hub), **editor** warns and **play** says to run
   **pipeline**; after running **pipeline** (and reopening the Editor if it
   asks), both work.
9. Close the Editor (save the scene), then ▶ Run → **build**: a player is
   built into `Builds\StandaloneWindows64\MyGame.exe`; run it.
10. ▶ Run → **tests** (Editor closed): runs the EditMode tests and prints
    the results (ask Claude for one small EditMode test first, so there is
    something to run; note what `unity test` does with none).
11. ▶ Run → **git-setup**: `.gitignore` and `.gitattributes` show up in the
    session's changes; `git lfs env` in the worktree shows LFS on.
12. Note anything that didn't work as written above, especially the items
    under "What isn't verified".
