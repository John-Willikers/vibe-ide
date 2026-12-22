---
name: unity-project
description: How to work in this Unity project from Vibe IDE - drive the open Unity Editor through the Unity MCP tools (scenes, GameObjects, assets, Console, Play mode, tests), where scripts and assembly definitions go, and which files never to edit by hand. Use for any change to a Unity project (scenes, prefabs, assets, C# scripts, packages, tests).
---

# Working in a Unity project (Vibe IDE)

This session works in its own git worktree of a Unity project. The Unity
Editor is reached through the **Unity MCP server** (`unity mcp`, from the
Unity CLI) that the Vibe IDE Unity plugin adds; its tools are named
`mcp__plugin_vibe-unity_unity__<group>`. Each tool is a command group
(`scene`, `gameobject`, `asset`, `console`, `editor`, `editor_playmode`,
`script`, `test`, ...): pass the command in `command` and its parameters in
`args`, e.g. the `scene` tool with
`{"command": "save", "args": {"path": "Assets/Scenes/Main.unity"}}`. Each
tool's description lists its commands and their parameters; read it rather
than guessing. `job_start` / `job_wait` run long commands (a test run, a
build) without holding a tool call open.

## Before you start

1. **The Editor must be open on this worktree.** If the only Unity tool is
   `unity-cli-status`, no Editor is connected: call it to see why, then ask
   the user to run the **editor** target in ▶ Run (Open in Editor) and wait
   until it says the Editor is ready. The tools appear by themselves once
   it connects. Never drive an Editor that has another checkout open: it
   would change that checkout, not this one.
2. **The project needs the Unity Pipeline package** (`com.unity.pipeline` in
   `Packages/manifest.json`, Unity 6.0 or later). If it's missing, tell the
   user and offer to add it: `unity pipeline install --project-path <this
   worktree>` (it needs `unity auth login` first), or the user's
   **pipeline** Run target (`module = "unity-pipeline"`).
3. Read the Editor version in `ProjectSettings/ProjectVersion.txt`: APIs
   differ between versions; check the docs of that version
   (`https://docs.unity3d.com/<6000.x>/Documentation/...`).
4. If the Editor opened with compile errors it is in **Safe Mode** and the
   tools don't answer. Run `unity status --project-path <this worktree>` in
   the shell: it lists the compile errors. Fix the C# files, and the Editor
   leaves Safe Mode.

## Files: what to edit, what never to touch

- **Never hand-edit `.meta` files.** They hold the GUIDs every reference in
  the project points to. Create, move, rename and delete assets through the
  Editor (the `asset` tools), so their `.meta` files follow. If you really
  must move a file on disk, move its `.meta` with it, unchanged.
- **Never hand-edit scenes (`.unity`), prefabs (`.prefab`), materials
  (`.mat`), ScriptableObject `.asset` files or `ProjectSettings/*.asset`.**
  They are YAML Unity rewrites on save, full of file IDs and GUIDs. Change
  them with the `scene`, `gameobject` and `asset` tools, then save the scene
  (`scene` → `save`).
- **Never edit or commit `Library/`, `Temp/`, `Logs/`, `obj/`, `Builds/` or
  `UserSettings/`.** The Editor regenerates them; `*.csproj` and `*.sln` too.
- **Packages:** add and remove them with the Package Manager or `unity`
  commands, not by editing `Packages/packages-lock.json`.

## C# scripts

- Scripts live under `Assets/` (this project's own layout first: look at
  where its scripts already are; `Assets/Scripts/` otherwise). Editor-only
  code goes in a folder named `Editor` or an Editor-only assembly.
- **One `MonoBehaviour` (or `ScriptableObject`) per file, named after the
  class** (`PlayerController` in `PlayerController.cs`). Unity binds
  components to scripts by file name: a second one in the same file works in
  the Editor and breaks the built player.
- **Assembly definitions** (`*.asmdef`): every script belongs to the
  assembly of the nearest `.asmdef` above it (or to `Assembly-CSharp` when
  there is none). Code that uses another assembly needs it in its asmdef's
  `references`, or it won't compile. Editor-only assemblies set
  `"includePlatforms": ["Editor"]`.
- After changing C#, recompile and read the Console before anything else:
  the `script` tool's `recompile`, then `console` → `get` with
  `{"level": "error"}` (or `unity recompile --project-path <this worktree>`
  in the shell). Don't call a change done with errors in the Console.

## Play mode and the Console

- Check `editor` → `status` first; if `playMode` isn't `stopped`, the user
  is playing: ask before you stop it.
- `editor_playmode` → `start` / `stop` enter and leave Play mode on the
  open scene. Read what happened in the Console (`console` → `get`), not
  only from a screenshot.
- Leave the Editor as you found it: stop Play mode you started, save the
  scenes you changed.

## Tests (Unity Test Framework)

- Tests live in their own assembly: an `.asmdef` referencing
  `UnityEngine.TestRunner` and `UnityEditor.TestRunner`, with
  `"overrideReferences": true`, `"precompiledReferences":
  ["nunit.framework.dll"]` and `"defineConstraints": ["UNITY_INCLUDE_TESTS"]`.
  EditMode tests also set `"includePlatforms": ["Editor"]`.
- With the Editor open, run them through the `test` tool (`run`, mode
  `editor` or `playmode`; PlayMode runs go through `job_start` / `job_wait`
  since they reload the domain).
- The ▶ Run **tests** target (`unity test`, batch mode) can't run while the
  Editor has the project open; it's for when the Editor is closed.

## Shell alternative

The same Editor commands are available from the shell, which is faster for
long sequences: `unity command --project-path <this worktree> <group>
<command> ...` (`unity command --project-path <this worktree>` alone lists
them). Always pass `--project-path` with this worktree's full path.
