#!/bin/sh
# Helper of the Vibe IDE Unity plugin, for Linux and macOS (scripts/unity.ps1
# is the Windows one). It drives the Unity CLI (`unity`).
#
#   unity.sh check                      Setup: are the Editor versions the
#                                       projects in $VIBE_PROJECTS name installed?
#   unity.sh install                    Setup: install the missing ones
#   unity.sh open <project>             Run: open the project in its Editor
#   unity.sh build <project> <target> <output>
#                                       Run: build a player ("auto": this OS)
#   unity.sh git-setup <project>        Run: Unity .gitignore + Git LFS rules
set -u

plugin_dir=$(cd "$(dirname "$0")/.." && pwd)

say() { printf '%s\n' "$*"; }
die() { printf '%s\n' "$*" >&2; exit 1; }

# "<version> <changeset>" from a project's ProjectVersion.txt (the
# changeset may be empty). Returns 1 when the project has none (not a Unity
# project, or not one yet), 2 when what it says isn't a Unity version: the
# file comes from the repository, so only a well-formed version (and
# changeset) ever reaches a `unity` command line.
version_of() {
  f="$1/ProjectSettings/ProjectVersion.txt"
  [ -f "$f" ] || return 1
  v=$(sed -n 's/^m_EditorVersion:[[:space:]]*//p' "$f" | tr -d '\r' | head -n 1 | sed 's/[[:space:]]*$//')
  c=$(sed -n 's/^m_EditorVersionWithRevision:[^(]*(\(.*\)).*/\1/p' "$f" | tr -d '\r' | head -n 1)
  [ -n "$v" ] || return 1
  printf '%s\n' "$v" | grep -Eqx '[0-9]+\.[0-9]+\.[0-9]+[abfpx][0-9]+' || return 2
  if [ -n "$c" ]; then
    printf '%s\n' "$c" | grep -Eqx '[0-9a-f]{12}' || return 2
  fi
  printf '%s %s\n' "$v" "$c"
}

# Is Editor <version> installed? (`unity editors path` exits 11 when not.)
installed() {
  unity editors path "$1" >/dev/null 2>&1
}

# The projects enabling the plugin, one per line ($VIBE_PROJECTS is joined
# like PATH).
projects() {
  [ -n "${VIBE_PROJECTS:-}" ] || return 0
  printf '%s\n' "$VIBE_PROJECTS" | tr ':' '\n'
}

# What the projects need, one line each, sorted: "ok <version> <changeset>"
# or "bad <project>" (an unrecognised ProjectVersion.txt).
needed() {
  projects | while IFS= read -r p; do
    [ -n "$p" ] || continue
    vc=$(version_of "$p")
    case $? in
      0) printf 'ok %s\n' "$vc" ;;
      2) printf 'bad %s\n' "$p" ;;
    esac
  done | sort -u
}

not_on_windows() {
  # Git Bash's sh on Windows: the PowerShell script does this there.
  [ "${OS:-}" != "Windows_NT" ] || die "On Windows, scripts/unity.ps1 does this."
}

need_cli() {
  command -v unity >/dev/null 2>&1 || die "The Unity CLI (unity) is not installed: install it in Settings > Server setup."
}

cmd_check() {
  not_on_windows
  need_cli
  export UNITY_NON_INTERACTIVE=1
  # (The block runs in the pipeline's subshell; its exit is the script's.)
  needed | {
    have="" missing="" bad=""
    while IFS= read -r line; do
      case $line in
        "bad "*) bad="${bad:+$bad, }${line#bad }"; continue ;;
      esac
      set -- $line # "ok <version> [<changeset>]": checked, no wildcards
      v=$2
      case " $have $missing " in *" $v "*) continue ;; esac
      if installed "$v"; then have="$have $v"; else missing="$missing $v"; fi
    done
    if [ -n "$bad" ]; then
      say "Unrecognised Editor version in $bad"
      exit 1
    fi
    if [ -n "$missing" ]; then
      say "Missing Unity Editor:$missing"
      exit 1
    fi
    if [ -n "$have" ]; then
      say "Unity Editor$have installed"
    else
      say "No Unity project names an Editor version yet"
    fi
  }
}

cmd_install() {
  not_on_windows
  need_cli
  # (The loop runs in a subshell: a failed install ends it with 1.)
  needed | while IFS= read -r line; do
    case $line in
      "bad "*) say "Unrecognised Editor version in ${line#bad }: skipped"; continue ;;
    esac
    set -- $line # "ok <version> [<changeset>]": checked, no wildcards
    v=$2 c=${3:-}
    if installed "$v"; then
      say "Unity $v is installed."
      continue
    fi
    say "Installing Unity $v..."
    if [ -n "$c" ]; then
      unity install "$v" -c "$c" || exit 1
    else
      unity install "$v" || exit 1
    fi
  done || exit 1
}

# The Editor's install folder for <version>, from the CLI, else the Hub's
# default place.
editor_dir() {
  out=$(unity editors path "$1" 2>/dev/null) || out=""
  printf '%s\n' "$out" | while IFS= read -r line; do
    line=$(printf '%s' "$line" | sed 's/^[[:space:]]*//; s/[[:space:]]*$//')
    if [ -n "$line" ] && [ -e "$line" ]; then printf '%s\n' "$line"; break; fi
  done | head -n 1 | grep . && return 0
  for d in "/Applications/Unity/Hub/Editor/$1" "$HOME/Unity/Hub/Editor/$1"; do
    [ -e "$d" ] && { printf '%s\n' "$d"; return 0; }
  done
  return 1
}

has_pipeline() {
  grep -q '"com.unity.pipeline"' "$1/Packages/manifest.json" 2>/dev/null
}

cmd_open() {
  p=${1:?usage: unity.sh open <project>}
  need_cli
  vc=$(version_of "$p")
  case $? in
    1) die "$p is not a Unity project (no ProjectSettings/ProjectVersion.txt)." ;;
    2) die "Unrecognised Editor version in $p/ProjectSettings/ProjectVersion.txt." ;;
  esac
  v=${vc%% *}
  installed "$v" || die "Unity $v isn't installed. Install it in Settings > Server setup (Unity plugin), or run: unity install $v"
  dir=$(editor_dir "$v") || dir=""
  say "Opening $p in Unity $v"
  # Start the Editor on its own, outside this run: the next run (Play,
  # Build...) stops this one and everything it started.
  started=""
  case "$(uname -s)" in
    Darwin)
      app=""
      case "$dir" in
        *.app) app=$dir ;;
        ?*) [ -d "$dir/Unity.app" ] && app="$dir/Unity.app" ;;
      esac
      if [ -n "$app" ]; then
        open -n -a "$app" --args -projectPath "$p" && started=1
      fi
      ;;
    *)
      exe=""
      for e in "$dir/Editor/Unity" "$dir/Unity"; do
        [ -n "$dir" ] && [ -x "$e" ] && { exe=$e; break; }
      done
      if [ -n "$exe" ] && command -v setsid >/dev/null 2>&1; then
        (cd "$p" && setsid -f "$exe" -projectPath "$p" </dev/null >/dev/null 2>&1) && started=1
      fi
      ;;
  esac
  if [ -z "$started" ]; then
    say "(starting it through the Unity CLI: if the next run closes the Editor, reopen it from Unity Hub)"
    unity open "$p" || exit 1
  fi
  if has_pipeline "$p"; then
    say "Waiting for the Editor to be ready..."
    if unity wait ready --project-path "$p" --timeout 900; then
      say "The Editor is ready: Claude's Unity tools and the play target work now."
    else
      say "The Editor didn't report ready (still importing?). Check its window."
    fi
  else
    say "The Editor is starting. Note: this project has no Unity Pipeline package"
    say "(com.unity.pipeline), which Claude's Unity tools and the play target need."
    say "Add it with a target using module = \"unity-pipeline\", or ask Claude."
  fi
}

# The project's product name (Player settings), for the default output.
product_name() {
  n=$(sed -n 's/^[[:space:]]*productName:[[:space:]]*//p' "$1/ProjectSettings/ProjectSettings.asset" 2>/dev/null | tr -d '\r' | head -n 1)
  n=$(printf '%s' "$n" | tr -d '/\\:*?"<>|')
  [ -n "$n" ] && printf '%s\n' "$n" || printf 'Game\n'
}

cmd_build() {
  p=${1:?usage: unity.sh build <project> <target> <output>}
  target=${2:-auto}
  out=${3:-auto}
  need_cli
  if [ "$target" = auto ]; then
    case "$(uname -s)" in
      Darwin) target=StandaloneOSX ;;
      *) target=StandaloneLinux64 ;;
    esac
  fi
  if [ "$out" = auto ]; then
    name=$(product_name "$p")
    case "$target" in
      StandaloneOSX) out="Builds/$target/$name.app" ;;
      StandaloneWindows*) out="Builds/$target/$name.exe" ;;
      *) out="Builds/$target/$name" ;;
    esac
  fi
  say "Building $target into $out"
  exec unity build "$p" --target "$target" --output "$out"
}

# Append the lines of template $1 missing from file $2 (blank lines and
# comments aside), or copy it when $2 doesn't exist.
merge_lines() {
  tpl=$1 dest=$2
  if [ ! -e "$dest" ]; then
    cp "$tpl" "$dest"
    say "Created $(basename "$dest")"
    return
  fi
  added=0
  missing=$(while IFS= read -r line; do
    line=$(printf '%s' "$line" | tr -d '\r')
    case "$line" in ''|'#'*) continue ;; esac
    tr -d '\r' < "$dest" | grep -qxF -- "$line" || printf '%s\n' "$line"
  done < "$tpl")
  if [ -n "$missing" ]; then
    # Make sure the file ends with a line break first.
    [ -z "$(tail -c 1 "$dest")" ] || printf '\n' >> "$dest"
    printf '\n# Added by the Vibe IDE Unity plugin\n%s\n' "$missing" >> "$dest"
    added=$(printf '%s\n' "$missing" | wc -l | tr -d ' ')
  fi
  say "$(basename "$dest"): $added line(s) added"
}

cmd_git_setup() {
  p=${1:?usage: unity.sh git-setup <project>}
  cd "$p" || exit 1
  merge_lines "$plugin_dir/templates/unity.gitignore" .gitignore
  merge_lines "$plugin_dir/templates/unity.gitattributes" .gitattributes
  if git lfs version >/dev/null 2>&1; then
    git lfs install --local >/dev/null && say "Git LFS is on for this repository."
  else
    say "Git LFS isn't installed: install it in Settings > Server setup, then run this again."
  fi
  say "Review and commit .gitignore and .gitattributes. Files committed before"
  say "keep their old form; moving them to LFS rewrites history (git lfs migrate)."
}

case "${1:-}" in
  check) cmd_check ;;
  install) cmd_install ;;
  open) shift; cmd_open "$@" ;;
  build) shift; cmd_build "$@" ;;
  git-setup) shift; cmd_git_setup "$@" ;;
  *) die "usage: unity.sh check|install|open <project>|build <project> <target> <output>|git-setup <project>" ;;
esac
