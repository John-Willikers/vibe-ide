#!/usr/bin/env bash
# Makes the WAV clips Jarvis's ears tests listen to
# (apps/vibe-jarvis/tests/fixtures/ears/), 16 kHz mono 16-bit.
#
# Nobody can record the user's voice on a build server, so two Kokoro
# voices stand in: "me" (am_michael) is the user, who enrolls and wakes
# him; "her" (bf_emma) and "tv" (bm_george) are other voices in the room.
# The enrollment lines are apps/vibe-jarvis/src/ears/enroll.rs's LINES.
#
# Needs ffmpeg and the Kokoro model (downloaded by the tts_say example).
# The clips checked in were made with Kokoro v0.19; running this again
# makes them with v1.0 (same voices by name, different audio).
#
#   scripts/jarvis-ears-fixtures.sh
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
out="$root/apps/vibe-jarvis/tests/fixtures/ears"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$out"

cargo build --release -p vibe-voice --no-default-features --features tts --example tts_say \
    --manifest-path "$root/Cargo.toml"
say_bin="$root/target/release/examples/tts_say"

ME=am_michael
HER=bf_emma
TV=bm_george

# say NAME VOICE TEXT: NAME.wav in $out (16 kHz mono s16).
say() {
    "$say_bin" "$3" "$tmp/$1.24k.wav" "$2" 1.0 2>/dev/null
    ffmpeg -loglevel error -y -i "$tmp/$1.24k.wav" -ac 1 -ar 16000 -sample_fmt s16 "$out/$1.wav"
}

# Enrollment: the lines the user reads (enroll.rs's LINES, in order).
say enroll-1 $ME "Hey Jarvis, this is my voice. Listen to me, and only to me."
say enroll-2 $ME "The quick brown fox jumps over the lazy dog, and the dog doesn't mind one bit."
say enroll-3 $ME "What's running on the server right now, and does anything need me?"
say enroll-4 $ME "Yo Jarvis, go quiet for an hour, then tell me how the merge went."
say enroll-5 $ME "I'm reading these lines so you'll know me when I call you."
say enroll-6 $ME "Numbers too: one, two, three, four, five, six, seven, eight, nine, ten."

# Wakes: the user's, and the same line from other voices.
say me-hey-running $ME "Hey Jarvis, what's running?"
say me-yo-running $ME "Yo Jarvis, what's running?"
say her-hey-running $HER "Hey Jarvis, what's running?"
say tv-hey-running $TV "Hey Jarvis, what's running?"

# Talking about him, not to him (a follow-up window or the hotkey hears it).
say me-told-jarvis $ME "I told Jarvis to do that."
# The wake phrase inside a sentence about him (the model check decides).
say me-said-hey-jarvis $ME "So then I said hey Jarvis, what's running, and he just sat there."

# Dismissals and barge-in.
say me-hold-up $ME "Hold up."
say me-hey-never-mind $ME "Hey Jarvis, never mind."
say me-go-quiet $ME "Hey Jarvis, go quiet for an hour."
say me-yeah $ME "Yeah, do that."

# A mumble: the wake word, then speech played backwards (speech-like, no words).
say me-hey $ME "Hey Jarvis,"
"$say_bin" "Can you check on the build for the thing over on the other box?" \
    "$tmp/mumble.24k.wav" $ME 1.0 2>/dev/null
ffmpeg -loglevel error -y -i "$tmp/mumble.24k.wav" -af "areverse,volume=0.6" -ac 1 -ar 16000 \
    -sample_fmt s16 "$tmp/mumble.wav"
ffmpeg -loglevel error -y -i "$out/me-hey.wav" -i "$tmp/mumble.wav" \
    -filter_complex "[0:a][1:a]concat=n=2:v=0:a=1" -ac 1 -ar 16000 -sample_fmt s16 \
    "$out/me-hey-mumble.wav"
# me-hey.wav stays: a bare wake ("Yes, boss?").

ls -l "$out"
