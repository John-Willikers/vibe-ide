#!/usr/bin/env bash
# Package the Windows build (run in Git Bash on a Windows runner):
#   dist/vibe-ide-<version>-windows-x86_64-portable.zip
#   dist/VibeIDE-Setup-<version>-x86_64.exe   (Inno Setup)
# Usage: packaging/windows/package.sh <dir with vibe-gui.exe and vibed.exe> <dir with vibed-linux-*>
set -euo pipefail
root="$(cd "$(dirname "$0")/../.." && pwd)"
bin="$(cd "$1" && pwd)"
linux="$(cd "$2" && pwd)"
version="$("$root/packaging/version.sh")"
# Output folder: $DIST, default dist/ at the repo root.
mkdir -p "${DIST:-$root/dist}"
dist="$(cd "${DIST:-$root/dist}" && pwd)"
name="vibe-ide-$version-windows-x86_64"
stage="$dist/stage/$name"

rm -rf "$stage" && mkdir -p "$stage"
cp "$bin/vibe-gui.exe" "$stage/"
# The local daemon ("This computer"): the GUI starts the one next to it.
cp "$bin/vibed.exe" "$stage/"
# Jarvis, the tray app (builds from before it existed don't have it).
if [[ -f "$bin/vibe-jarvis.exe" ]]; then cp "$bin/vibe-jarvis.exe" "$stage/"; else echo "warning: $bin/vibe-jarvis.exe not found" >&2; fi
# Streaming live dictation (sherpa-onnx + onnxruntime, loaded at runtime;
# the app falls back to Whisper without them). Copied next to the exe by
# sherpa-onnx-sys's build script.
for dll in sherpa-onnx-c-api.dll onnxruntime.dll; do
  if [[ -f "$bin/$dll" ]]; then cp "$bin/$dll" "$stage/"; else echo "warning: $bin/$dll not found" >&2; fi
done
cp "$linux/vibed-linux-x86_64" "$linux/vibed-linux-aarch64" "$stage/"
# Notepad wants CRLF.
sed 's/$/\r/' "$root/packaging/README.txt" > "$stage/README.txt"
# First-party plugins (Unity): vibed installs them from here on first start.
cp -R "$root/plugins" "$stage/plugins"

(cd "$dist/stage" && 7z a -tzip "$dist/$name-portable.zip" "$name" >/dev/null)

iscc="$(command -v iscc || true)"
for c in "/c/Program Files (x86)/Inno Setup 6/ISCC.exe" "/c/Program Files/Inno Setup 6/ISCC.exe"; do
  [[ -z "$iscc" && -f "$c" ]] && iscc="$c"
done
if [[ -z "$iscc" ]]; then
  echo "Inno Setup not found; installing it with choco" >&2
  choco install innosetup -y --no-progress >/dev/null
  iscc="/c/Program Files (x86)/Inno Setup 6/ISCC.exe"
fi
# ISCC is a Windows program: hand it Windows paths, and stop Git Bash from
# rewriting its /D... switches as if they were paths.
winpath() { cygpath -w "$1"; }
MSYS_NO_PATHCONV=1 MSYS2_ARG_CONV_EXCL='*' "$iscc" /Qp \
  "/DAppVersion=$version" \
  "/DStageDir=$(winpath "$stage")" \
  "/DOutDir=$(winpath "$dist")" \
  "$(winpath "$root/packaging/windows/vibe-ide.iss")"

rm -rf "$dist/stage"
ls -l "$dist"
