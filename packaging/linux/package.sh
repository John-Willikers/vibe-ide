#!/usr/bin/env bash
# Package a Linux build as dist/vibe-ide-<version>-linux-x86_64.tar.gz:
# vibe-gui, vibed (the portable vibed-linux-x86_64), vibed-linux-*, a .desktop
# file, the icon, README.txt and install.sh (per-user install).
# Usage: packaging/linux/package.sh <dir with vibe-gui> <dir with vibed-linux-*>
set -euo pipefail
root="$(cd "$(dirname "$0")/../.." && pwd)"
bin="$(cd "$1" && pwd)"
linux="$(cd "$2" && pwd)"
version="$("$root/packaging/version.sh")"
# Output folder: $DIST, default dist/ at the repo root.
mkdir -p "${DIST:-$root/dist}"
dist="$(cd "${DIST:-$root/dist}" && pwd)"
name="vibe-ide-$version-linux-x86_64"
stage="$dist/stage/$name"

rm -rf "$stage" && mkdir -p "$stage"
cp "$bin/vibe-gui" "$stage/"
# Streaming live dictation (sherpa-onnx + onnxruntime, loaded at runtime;
# the app falls back to Whisper without them).
for lib in libsherpa-onnx-c-api.so libonnxruntime.so; do
  if [[ -f "$bin/$lib" ]]; then cp "$bin/$lib" "$stage/"; else echo "warning: $bin/$lib not found" >&2; fi
done
cp "$linux/vibed-linux-x86_64" "$stage/vibed"
cp "$linux/vibed-linux-x86_64" "$linux/vibed-linux-aarch64" "$stage/"
cp "$root/packaging/README.txt" "$root/packaging/linux/vibe-ide.desktop" "$root/packaging/linux/install.sh" "$stage/"
cp "$root/assets/icon/png/vibe-ide-256.png" "$stage/vibe-ide.png"
# First-party plugins (Unity): vibed installs them from here on first start.
cp -R "$root/plugins" "$stage/plugins"
chmod 755 "$stage"/vibe-gui "$stage"/vibed* "$stage/install.sh"
chmod 644 "$stage"/*.so 2>/dev/null || true
chmod 644 "$stage"/README.txt "$stage"/vibe-ide.desktop "$stage"/vibe-ide.png

tar -C "$dist/stage" -czf "$dist/$name.tar.gz" "$name"
rm -rf "$dist/stage"
ls -l "$dist"
