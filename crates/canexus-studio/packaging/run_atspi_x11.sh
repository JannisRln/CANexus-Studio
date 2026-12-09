#!/usr/bin/env bash
set -euo pipefail

if [[ $# -ne 1 || ! -x "$1" ]]; then
  echo "Usage: $0 /path/to/canexus-studio" >&2
  exit 2
fi

app=$(realpath "$1")
script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)

for command in dbus-run-session gdbus python3; do
  if ! command -v "$command" >/dev/null 2>&1; then
    echo "Required X11 accessibility test command is unavailable: $command" >&2
    exit 2
  fi
done

if [[ -z "${DISPLAY:-}" ]]; then
  echo "DISPLAY is unset; run this script inside an X11 display such as xvfb-run" >&2
  exit 2
fi

unset WAYLAND_DISPLAY WAYLAND_SOCKET
export GSETTINGS_BACKEND=memory

dbus-run-session -- bash -euo pipefail -c '
  app=$1
  checker=$2
  app_log=$(mktemp)
  app_pid=
  cleanup() {
    if [[ -n "$app_pid" ]] && kill -0 "$app_pid" 2>/dev/null; then
      kill "$app_pid" 2>/dev/null || true
      wait "$app_pid" 2>/dev/null || true
    fi
    if [[ -s "$app_log" ]]; then
      cat "$app_log"
    fi
    rm -f "$app_log"
  }
  trap cleanup EXIT

  gdbus call --session --dest org.a11y.Bus --object-path /org/a11y/bus \
    --method org.a11y.Bus.GetAddress >/dev/null
  gdbus call --session --dest org.a11y.Bus --object-path /org/a11y/bus \
    --method org.freedesktop.DBus.Properties.Set org.a11y.Status IsEnabled "<true>" >/dev/null
  gdbus call --session --dest org.a11y.Bus --object-path /org/a11y/bus \
    --method org.freedesktop.DBus.Properties.Set org.a11y.Status ScreenReaderEnabled "<true>" >/dev/null

  "$app" --demo-workspace >"$app_log" 2>&1 &
  app_pid=$!
  python3 "$checker" --app-pid "$app_pid" --app-path "$app"
  kill "$app_pid" 2>/dev/null || true
  wait "$app_pid" 2>/dev/null || true
  app_pid=
' bash "$app" "$script_dir/check_atspi.py"
