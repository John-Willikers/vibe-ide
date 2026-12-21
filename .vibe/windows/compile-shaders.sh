#!/bin/sh
# Compile gpui's D3D11 shaders to .cso with fxc.exe under Wine, the same way
# gpui_renderer_d3d11's build.rs does on Windows (release flags: /O3).
# Usage: compile-shaders.sh <shaders.hlsl> <fxc.exe> <out dir>
set -eu
hlsl=$1 fxc=$2 out=$3
mkdir -p "$out"
for module in quad opaque_quad shadow path_tile underline \
              monochrome_sprite subpixel_sprite polychrome_sprite; do
  for stage in vertex:vs fragment:ps; do
    entry=${module}_${stage%%:*}
    suffix=${stage##*:}
    # fxc wants Windows paths; Wine maps / to Z:\.
    wine "$fxc" /nologo /T "${suffix}_4_1" /E "$entry" \
      /Fo "Z:$(echo "$out/${module}_${suffix}.cso" | tr / '\\')" /O3 \
      "Z:$(echo "$hlsl" | tr / '\\')"
    test -s "$out/${module}_${suffix}.cso"
  done
done
ls -l "$out"
