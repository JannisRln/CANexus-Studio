#!/usr/bin/env bash
set -euo pipefail

app=$1
output=$2
preview_mode=${3:---preview}
app_log=$(mktemp)
"$app" "$preview_mode" > "$app_log" 2>&1 &
app_pid=$!

cleanup() {
    kill "$app_pid" 2>/dev/null || true
    wait "$app_pid" 2>/dev/null || true
    cat "$app_log"
    rm -f "$app_log"
}
trap cleanup EXIT

window=
for attempt in {1..200}; do
    kill -0 "$app_pid"
    if grep -Fxq 'CANexus Studio preview ready' "$app_log"; then
        window=$(xdotool search --all --onlyvisible --pid "$app_pid" --name '^CANexus Studio$' || true)
        if [[ -n "$window" ]]; then
            break
        fi
    fi
    sleep 0.1
done
if [[ ! "$window" =~ ^[0-9]+$ ]]; then
    echo 'Expected a single visible CANexus Studio window with live capture ready' >&2
    exit 1
fi

# The application publishes readiness during its UI update, before the frame is painted.
sleep 0.25
import -window "$window" "$output"
read -r format width height colors < <(identify -format '%m %w %h %k\n' "$output")
if [[ "$format" != PNG ]] || (( width < 740 || height < 420 || colors < 32 )); then
    echo "Unexpected screenshot: $format ${width}x${height}, $colors colors" >&2
    exit 1
fi
echo "Captured ${width}x${height} PNG at $output"
