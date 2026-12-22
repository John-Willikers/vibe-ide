#!/usr/bin/env bash
# Package a macOS build as dist/vibe-ide-<version>-macos-<arch>.zip holding
# "Vibe IDE.app" and README.txt.
#
# Everything sits in Contents/MacOS: vibe-gui finds the local vibed and the
# vibed-linux-* it uploads to servers next to its own executable
# (apps/vibe-gui/src/cli.rs, bootstrap.rs).
#
# Usage: packaging/macos/package.sh <dir with vibe-gui and vibed> <dir with vibed-linux-*> <arch>
set -euo pipefail
root="$(cd "$(dirname "$0")/../.." && pwd)"
bin="$(cd "$1" && pwd)"
linux="$(cd "$2" && pwd)"
arch="$3"
version="$("$root/packaging/version.sh")"
# Output folder: $DIST, default dist/ at the repo root.
mkdir -p "${DIST:-$root/dist}"
dist="$(cd "${DIST:-$root/dist}" && pwd)"
name="vibe-ide-$version-macos-$arch"
stage="$dist/stage/$name"
app="$stage/Vibe IDE.app"

rm -rf "$stage" && mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
sed "s/@VERSION@/$version/g" "$root/packaging/macos/Info.plist" > "$app/Contents/Info.plist"
printf 'APPL????' > "$app/Contents/PkgInfo"
cp "$root/assets/icon/vibe-ide.icns" "$app/Contents/Resources/"
# First-party plugins (Unity): vibed installs them from here on first start
# (Resources, not MacOS: that folder is for code only).
cp -R "$root/plugins" "$app/Contents/Resources/plugins"
cp "$bin/vibe-gui" "$bin/vibed" "$app/Contents/MacOS/"
cp "$linux/vibed-linux-x86_64" "$linux/vibed-linux-aarch64" "$app/Contents/MacOS/"
# Streaming live dictation (sherpa-onnx + onnxruntime, loaded at runtime;
# the app falls back to Whisper without them).
for lib in "$bin"/libsherpa-onnx-c-api.dylib "$bin"/libonnxruntime*.dylib; do
  if [[ -f "$lib" ]]; then cp "$lib" "$app/Contents/MacOS/"; else echo "warning: $lib not found" >&2; fi
done
chmod 755 "$app/Contents/MacOS/"*
cp "$root/packaging/README.txt" "$stage/"

# Drop extended attributes (e.g. from downloaded artifacts): they would
# land in the zip as ._* files.
xattr -cr "$stage"

# Ad-hoc signature (no Apple identity): enough for Apple Silicon to run it
# once the quarantine flag is cleared.
codesign --force --deep --sign - "$app"
codesign --verify --deep "$app"

(cd "$dist/stage" && ditto -c -k --norsrc --noextattr --keepParent "$name" "$dist/$name.zip")
rm -rf "$dist/stage"
ls -l "$dist"
