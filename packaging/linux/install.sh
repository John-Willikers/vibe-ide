#!/usr/bin/env bash
# Install Vibe IDE for the current user from this unpacked tarball:
#   ~/.local/share/vibe-ide/       the binaries
#   ~/.local/bin/vibe-gui          a symlink
#   a menu entry and icon under ~/.local/share/
# Rerun it from a newer tarball to upgrade.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
data="${XDG_DATA_HOME:-$HOME/.local/share}"
dest="$data/vibe-ide"

mkdir -p "$dest" "$HOME/.local/bin" "$data/applications" "$data/icons/hicolor/256x256/apps"
install -m 755 "$here"/vibe-gui "$here"/vibed "$here"/vibed-linux-x86_64 "$here"/vibed-linux-aarch64 "$dest/"
install -m 644 "$here/README.txt" "$dest/"
# First-party plugins, next to vibed (replaced whole on upgrade).
rm -rf "$dest/plugins"
cp -R "$here/plugins" "$dest/plugins"
ln -sf "$dest/vibe-gui" "$HOME/.local/bin/vibe-gui"
install -m 644 "$here/vibe-ide.png" "$data/icons/hicolor/256x256/apps/vibe-ide.png"
sed "s|@EXEC@|$dest/vibe-gui|" "$here/vibe-ide.desktop" > "$data/applications/vibe-ide.desktop"
command -v update-desktop-database >/dev/null && update-desktop-database "$data/applications" || true
echo "Installed to $dest; launch Vibe IDE from your app menu or run vibe-gui."
