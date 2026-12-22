# Vibe IDE plugins

A plugin adds support for a kind of project (a game engine, a framework, a
toolchain) without changing Vibe IDE itself. It is **declarative**: a folder
with a `plugin.toml` manifest, plus the files the manifest points to. No
plugin code runs inside `vibed`; the daemon only reads the manifest, and runs
the commands it declares the same way it runs any other command (setup
terminals, Run targets, Claude sessions).

The manifest is parsed and checked by the `vibe-plugin` crate
(`crates/vibe-plugin`). A minimal working plugin is in
[`examples/plugins/hello/`](../examples/plugins/hello/).

> **Status:** this page describes the format and what each part is for.
> Installing and enabling plugins works (**Settings → Plugins**), Claude
> sessions get enabled plugins with `--plugin-dir`, and ▶ Run uses the
> modules of a project's enabled plugins. The Setup checks are being wired
> in (epic #37); the format itself is what the loader accepts today.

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

## Installing plugins

Open **Settings → Plugins** and paste a source into **Install**:

| Source | Example |
| --- | --- |
| A git URL (the plugin at the repository's root) | `https://github.com/owner/unity-plugin` |
| … at a branch, tag or commit | `https://github.com/owner/unity-plugin#v1.2.0` |
| … in a folder of the repository | `https://github.com/John-Willikers/vibe-ide#master:examples/plugins/hello` |
| A GitHub folder link | `https://github.com/John-Willikers/vibe-ide/tree/master/examples/plugins/hello` |
| A folder on the server (absolute, `~/` allowed) | `/home/me/my-plugin` |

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
Commit it, so everyone working on the repo gets the same set:

```toml
enabled = ["unity"]
```

Names that aren't installed are reported as missing; unknown keys are
errors.

**Settings → Plugins → Projects** has a switch per installed plugin for
every project; it writes `.vibe/plugins.toml` in the project's main
checkout, which then shows up as an ordinary change to commit. When an
installed plugin's `[detect]` matches a project that doesn't enable it yet,
the page asks: *"This looks like a Unity project: enable the Unity
plugin?"*.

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
> `homepage` and `claude_plugin` above the first header.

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
  may not lead out of it through a symlink;
- `version` is empty, or two requirements/run modules share a name;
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

Exactly one of `check`, `path` and `any_of` is set.

How Settings → Server setup uses them:

- Only plugins that **at least one project enables** are checked. Their
  requirements show below the built-in items, one card per plugin, and are
  checked again whenever a plugin is installed, updated, removed, enabled
  or disabled.
- A `check` command's program is looked up on the agent `PATH` (with
  `PATHEXT` on Windows, so `unityhub` finds `unityhub.exe`); a program
  written as a path (`./scripts/check.sh`) is relative to the plugin's
  folder. It runs in the plugin's folder with `VIBE_PLUGIN_DIR` set to
  it, and the first line it prints (stdout, else stderr) is shown, usually
  its version. A check gets 10 seconds (all requirements are checked at
  once); one that runs longer counts as failed. Don't leave processes
  running in the background: output they print after the check exits is
  ignored.
- A `path` starting with `~/` is in the home folder; a relative one is in
  the plugin's folder.
- **Install** runs `install.<os>` as a setup terminal on the server: with
  `sh -c` on Linux and macOS, PowerShell (`-Command`) on Windows, in the
  plugin's folder, with `VIBE_PLUGIN_DIR` set to it. When it exits the
  requirement is checked again and turns green if it is now met. Only
  plugins some project enables can install their requirements.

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
  `--strict-mcp-config`). Since the list is read from the worktree, enabling
  a plugin applies to sessions created after `.vibe/plugins.toml` is
  committed on their base branch.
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

### `[[run_module]]`

A module for ▶ Run targets (`module = "<name>"` in `.vibe/run.toml`),
available in projects that enable the plugin.

| Key        | Meaning |
|------------|---------|
| `name`     | Unique within the plugin (`a-z0-9-`). |
| `describe` | One line for the Run view. |
| `run_on`   | `server` (default: a container on the server), `client` (built on the server, run on your machine) or `host` (straight on the daemon's machine, no container: GUI tools like the Unity Editor). |
| `image`    | Container image (default `debian:bookworm`). Not allowed with `run_on = "host"`. |
| `build`, `run` | Command templates; at least one is set. The build runs first, then the program. |
| `defaults` | Values for `{target.<key>}` placeholders a target doesn't set: `defaults = { scene = "Assets/Scenes/Main.unity" }`. |
| `suggest`  | A target name (letters, digits, `-`, `_`, `.`). Projects that enable the plugin and have no `.vibe/run.toml` yet get a target of that name using this module, e.g. "Play" and "Build" for a Unity project. |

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

1. Copy `examples/plugins/hello/` and rename the folder and `name`.
2. Fill in `[detect]`, `[[requires]]` and the rest as needed; delete what
   you don't use (every section is optional).
3. Put skills, commands and `.mcp.json` for Claude in `claude/`.
4. Symlink or copy the folder into `<state_dir>/plugins/` and enable it in a
   project's `.vibe/plugins.toml`.

Check a manifest from Rust with `vibe_plugin::Plugin::load(dir)`; errors
name the file and the rule it breaks.
