#!/usr/bin/env bash
# Regenerate the app icons in assets/icon/ from assets/icon/vibe-ide.svg.
# The outputs are committed; rerun this only after editing the SVG.
# Needs: resvg (cargo install resvg), ImageMagick (convert), and
# icnsutil (pip install icnsutil).
set -euo pipefail
cd "$(dirname "$0")/../assets/icon"

for s in 16 24 32 48 64 128 256 512 1024; do
  resvg -w "$s" -h "$s" vibe-ide.svg "png/vibe-ide-$s.png"
done

# Windows: one .ico with every size Explorer and the taskbar ask for.
convert png/vibe-ide-{16,24,32,48,64,128,256}.png vibe-ide.ico

# macOS: .icns. Apple's types are mostly retina pairs, so name the copies
# the way icnsutil maps them (16@2x is the 32px file, and so on).
rm -f vibe-ide.icns
tmp=$(mktemp -d)
cp png/vibe-ide-32.png "$tmp/i16@2x.png"
cp png/vibe-ide-64.png "$tmp/i32@2x.png"
cp png/vibe-ide-128.png png/vibe-ide-256.png png/vibe-ide-512.png "$tmp/"
cp png/vibe-ide-512.png "$tmp/i256@2x.png"
cp png/vibe-ide-1024.png "$tmp/i512@2x.png"
icnsutil compose vibe-ide.icns "$tmp"/*.png
rm -rf "$tmp"
ls -l vibe-ide.ico vibe-ide.icns png
