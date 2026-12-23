#!/usr/bin/env sh
# pty smoke test for the full-screen interactive UI.
#
# The unit tests and `tests/cli_smoke.rs` run headless (pipes), which cannot
# exercise the alternate-screen UI (transcript, rounded prompt, player line).
# This script drives the real binary through a pty via `script(1)` and asserts
# the help screen renders, so layout regressions are caught on a real
# terminal. `scripts/pty_resize_check.py` goes further (resizes, pages, mouse).
#
# Input is typed like a person would: after the UI is up, with Return (`\r`)
# and pauses. Piping everything at once would race the startup — `script`
# sends ^D when its input ends, and Ctrl-D on an empty prompt quits.
#
# Usage: scripts/pty-smoke.sh [path-to-scl]
# macOS:  script -q /dev/null <cmd>      Linux: script -qec "<cmd>" /dev/null
set -eu

bin="${1:-./target/release/scl}"
[ -x "$bin" ] || { echo "no binary at $bin — build first (cargo build --release)" >&2; exit 1; }

log="$(mktemp)"
cfg="$(mktemp -d)"
trap 'rm -rf "$log" "$cfg"' EXIT
# A throw-away config dir keeps the run off the real session and settings.
# No home mix at launch: the test is about the UI, not the network.
export XDG_CONFIG_HOME="$cfg"
mkdir -p "$cfg/soundclied"
printf '[settings]\nhome_on_launch = false\n' > "$cfg/soundclied/config.toml"

keys() {
  sleep 4
  printf 'help\r'
  sleep 2
  printf 'quit\r'
  sleep 2
}

if script -q /dev/null true >/dev/null 2>&1; then
  # BSD/macOS script: trailing args are the command.
  keys | script -q "$log" "$bin" --no-color >/dev/null 2>&1 || true
else
  # util-linux script: one command string.
  keys | script -qec "$bin --no-color" "$log" >/dev/null 2>&1 || true
fi

# Strip ANSI escapes (CSI and OSC) before matching.
clean="$(sed -e 's/\x1b\[[0-9;?<>]*[A-Za-z]//g' -e 's/\x1b\][^\x07]*\x07//g' -e 's/\x1b[78]//g' "$log")"
# Help opens at its top (like every view), so match its first section heading.
if printf '%s' "$clean" | grep -q 'BROWSE'; then
  echo "pty smoke: ok (rendered the help screen under a pty)"
else
  echo "pty smoke: FAILED — no help output captured" >&2
  printf '%s\n' "$clean" | head -40 >&2
  exit 1
fi
