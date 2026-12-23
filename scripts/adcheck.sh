#!/usr/bin/env bash
# Live ad-free smoke test.
#
# Searches SoundCloud through the in-CLI ad filter, streams public tracks
# with mpv, and proves nothing ad-shaped was inserted: the stream duration
# reported by mpv must match the API track duration (ad stitching, pre-rolls
# and Go+ snippets all change it).
#
# Usage: scripts/adcheck.sh [query] [count]
# Exit: 0 when all checks pass, 1 on any mismatch or stream failure.

set -euo pipefail

BIN="${SCL_PROBE:-./target/debug/scl-probe}"
MPV="${MPV:-mpv}"
QUERY="${1:-nujabes}"
COUNT="${2:-5}"
TOLERANCE="${TOLERANCE:-1.5}"

if ! command -v "$MPV" >/dev/null; then
  echo "mpv not found (brew install mpv)" >&2
  exit 1
fi

results="$("$BIN" search "$QUERY" --limit 25)"
if [[ -z "$results" ]]; then
  echo "search returned nothing" >&2
  exit 1
fi

pass=0
fail=0
attempted=0

while IFS= read -r line; do
  [[ "$line" =~ ^[[:space:]]*[0-9]+[[:space:]] ]] || continue
  [[ "$pass" -ge "$COUNT" ]] && break
  id="$(awk '{print $1}' <<<"$line")"
  label="$(awk '{print $NF}' <<<"$line")"
  [[ "$label" =~ ^[0-9]+:[0-9][0-9]$ ]] || continue

  attempted=$((attempted + 1))
  api_secs="$(awk -F: '{print $1 * 60 + $2}' <<<"$label")"

  if ! url="$("$BIN" stream "$id" 2>/dev/null | sed -n 's/^stream: //p')"; then
    echo "  $id: skipped (unplayable at stream resolution)"
    continue
  fi
  if [[ -z "$url" ]]; then
    echo "  $id: skipped (no stream URL)"
    continue
  fi

  mpv_secs_raw="$(
    "$MPV" --no-video --no-config --ao=null --ytdl=no --length=1 \
      --term-playing-msg='DURATION=${duration}' "$url" 2>/dev/null \
      | sed -n 's/^DURATION=//p' | head -1
  )"

  if [[ -z "$mpv_secs_raw" ]]; then
    echo "  $id: FAIL (mpv could not decode the stream)"
    fail=$((fail + 1))
    continue
  fi
  # mpv may print "250.03" or "00:04:10" depending on the property formatter.
  mpv_secs="$(awk -F: '{ if (NF == 1) print $1; else { s = $NF + 0; m = $(NF - 1) + 0; h = (NF > 2) ? $(NF - 2) + 0 : 0; print h * 3600 + m * 60 + s } }' <<<"$mpv_secs_raw")"

  verdict="$(awk -v a="$api_secs" -v m="$mpv_secs" -v t="$TOLERANCE" \
    'BEGIN { d = a - m; if (d < 0) d = -d; print (d <= t) ? "PASS" : "FAIL" }')"
  delta="$(awk -v a="$api_secs" -v m="$mpv_secs" 'BEGIN { d = a - m; if (d < 0) d = -d; printf "%.2f", d }')"

  if [[ "$verdict" == "PASS" ]]; then
    printf '  %s: PASS  api=%ss mpv=%ss Δ=%ss\n' "$id" "$api_secs" "$mpv_secs" "$delta"
    pass=$((pass + 1))
  else
    printf '  %s: FAIL  api=%ss mpv=%ss Δ=%ss\n' "$id" "$api_secs" "$mpv_secs" "$delta"
    fail=$((fail + 1))
  fi
done <<<"$results"

echo "ad-free smoke: $pass/$COUNT verified, $fail failed, $attempted attempted (query: $QUERY)"
[[ "$fail" -eq 0 && "$pass" -ge "$COUNT" ]]
