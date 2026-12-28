#!/usr/bin/env bash
# Run cargo on vibe-gui WITH the `webview` feature inside a Debian bookworm
# container (WebKitGTK 4.1), for hosts that can't build it natively, like an
# Ubuntu 20.04 server (it only ships webkit2gtk 4.0). The image is built once
# (tag vibe-webview-build); the target dir and the cargo registry persist.
#
#   scripts/webview-docker.sh                     # clippy -p vibe-gui, -D warnings
#   scripts/webview-docker.sh test -p vibe-gui --lib html_view
#   scripts/webview-docker.sh build -p vibe-gui
#
# The binary lands in $VIBE_WEBVIEW_TARGET (default /tmp/vibe-webview-target)
# and links against the container's libraries, so run it in the container
# too: scripts/html-demo-shot.sh does that under Xvfb.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
IMAGE=vibe-webview-build
TARGET="${VIBE_WEBVIEW_TARGET:-/tmp/vibe-webview-target}"
mkdir -p "$TARGET" "$HOME/.cargo/registry"

if ! docker image inspect "$IMAGE" >/dev/null 2>&1; then
    docker build -q -t "$IMAGE" - <<'DOCKERFILE'
FROM rust:bookworm
RUN apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends \
      libwebkit2gtk-4.1-dev \
      libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev libvulkan-dev \
      libfontconfig1-dev libfreetype6-dev libasound2-dev libx11-xcb-dev libxcb-xkb-dev \
      cmake clang libclang-dev mesa-vulkan-drivers xvfb xdotool imagemagick x11-utils \
    && rm -rf /var/lib/apt/lists/* \
    && rustup component add clippy rustfmt
DOCKERFILE
fi

[ $# -gt 0 ] || set -- clippy -p vibe-gui --all-targets -- -D warnings
# VIBE_WEBVIEW_CMD: run something other than cargo (the shot script);
# VIBE_WEBVIEW_MOUNT=HOST:CONTAINER: one more volume.
# shellcheck disable=SC2086
exec docker run --rm --init \
    --user "$(id -u):$(id -g)" \
    -e HOME=/tmp -e CARGO_TARGET_DIR=/target -e CARGO_INCREMENTAL=0 \
    -e RUST_LOG="${RUST_LOG:-}" -e VIBE_HTML_DEMO_CLICKS="${VIBE_HTML_DEMO_CLICKS:-}" \
    ${VIBE_WEBVIEW_MOUNT:+-v "$VIBE_WEBVIEW_MOUNT"} \
    -v "$HOME/.cargo/registry:/usr/local/cargo/registry" \
    -v "$TARGET:/target" \
    -v "$ROOT:/w" -w /w \
    "$IMAGE" ${VIBE_WEBVIEW_CMD:-cargo} "$@"
