#!/usr/bin/env bash
# Print the app version (vibe-gui's Cargo version, e.g. 0.1.0).
set -euo pipefail
cd "$(dirname "$0")/.."
cargo pkgid -p vibe-gui | sed 's/.*[#@]//'
