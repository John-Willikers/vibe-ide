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
> Run modules work (▶ Run uses the modules of a project's enabled
> plugins). Installing plugins, the Setup checks and Claude `--plugin-dir`
> are being wired in step by step (epic #37); the format itself is what the
> loader accepts today.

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

## Enabling plugins for a project

A project turns plugins on in `.vibe/plugins.toml`, next to `.vibe/run.toml`.
Commit it, so everyone working on the repo gets the same set:

```toml
enabled = ["unity"]
```

Names that aren't installed are reported as missing; unknown keys are
errors.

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

### `claude_plugin`

A folder in the Claude Code plugin format (a `.claude-plugin/plugin.json`
plus `skills/`, `commands/`, `agents/`, `hooks/`, `.mcp.json`...). Claude
sessions in projects that enable the plugin get it with `--plugin-dir`, so
its skills and MCP servers are there without touching the project's own
`.claude/` folder.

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
