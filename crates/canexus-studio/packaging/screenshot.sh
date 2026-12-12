#!/usr/bin/env bash
set -euo pipefail

app=$1
output=$2
preview_mode=${3:---preview}
theme=${4:-dark}
# Do not leave an old sidecar behind if capture or validation fails.
rm -f -- "${output%.png}.json"
args=("$preview_mode")
case "$theme" in
    light) args+=(--preview-light) ;;
    dark) ;;
    *) echo "Unsupported preview theme: $theme" >&2; exit 1 ;;
esac
app_log=$(mktemp)
"$app" "${args[@]}" > "$app_log" 2>&1 &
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
# Check the actual shell pixels, not merely the egui style object. The
# upper strip is dominated by the host clear color; text and controls occupy
# a small fraction. The old translucent-black Light background fails this.
shell_height=$(( height / 7 ))
bright_fraction=$(convert "$output" -crop "${width}x${shell_height}+0+0" +repage \
    -colorspace Gray -threshold 60% -format '%[fx:mean]' info:)
if ! awk -v theme="$theme" -v bright="$bright_fraction" 'BEGIN {
    exit !((theme == "light" && bright > 0.65) || (theme == "dark" && bright < 0.35))
}'; then
    echo "Unexpected $theme shell brightness: $bright_fraction" >&2
    exit 1
fi
# Record provenance only after the actual native screenshot passed the existing checks.
python3 "$(dirname "$0")/screenshot_evidence.py" -- "$app" "$output" "$preview_mode" "$theme"
echo "Captured ${width}x${height} $theme PNG at $output (shell bright fraction $bright_fraction)"
