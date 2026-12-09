#!/usr/bin/env bash
set -euo pipefail

if [[ $# -lt 1 || $# -gt 2 ]]; then
  echo "Usage: $0 /path/to/canexus-studio [--floating-docking]" >&2
  exit 2
fi
if [[ ! -x "$1" ]]; then
  echo "Usage: $0 /path/to/canexus-studio [--floating-docking]" >&2
  exit 2
fi
if [[ $# -eq 2 && "$2" != "--floating-docking" ]]; then
  echo "Usage: $0 /path/to/canexus-studio [--floating-docking]" >&2
  exit 2
fi

app=$(realpath "$1")
floating_docking=false
if [[ $# -eq 2 ]]; then floating_docking=true; fi
script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
checker="$script_dir/check_atspi.py"
PATH="/usr/bin:$PATH"
export PATH

for command in dbus-run-session gdbus python3 timeout weston; do
  if ! command -v "$command" >/dev/null 2>&1; then
    echo "Required Wayland accessibility test command is unavailable: $command" >&2
    exit 2
  fi
done

unset DISPLAY WAYLAND_SOCKET AT_SPI_BUS_ADDRESS
export XDG_SESSION_TYPE=wayland
export GSETTINGS_BACKEND=memory
export LIBGL_ALWAYS_SOFTWARE=1
runtime_dir=$(mktemp -d)
test_data_dir=$(mktemp -d)
chmod 700 "$runtime_dir"
chmod 700 "$test_data_dir"
mkdir -p "$test_data_dir/state" "$test_data_dir/config" "$test_data_dir/cache"
export XDG_RUNTIME_DIR="$runtime_dir"
export XDG_STATE_HOME="$test_data_dir/state"
export XDG_CONFIG_HOME="$test_data_dir/config"
export XDG_CACHE_HOME="$test_data_dir/cache"
export WAYLAND_DISPLAY=canexus-wayland

if [[ "$floating_docking" == true ]]; then
  mkdir -p "$XDG_STATE_HOME/canexus-studio"
  cat > "$XDG_STATE_HOME/canexus-studio/workspace-layout.json" <<'JSON'
{"version":2,"root":{"kind":"tabs","panels":["trace"],"active":"trace"},"floating":[{"id":72831,"root":{"kind":"tabs","panels":["inspector"],"active":"inspector"},"rect":[80.0,80.0,480.0,360.0]}]}
JSON
fi

cleanup_runtime() {
  rm -rf -- "$runtime_dir" "$test_data_dir"
}
trap cleanup_runtime EXIT

dbus-run-session -- bash -euo pipefail -c '
  app=$1
  checker=$2
  runtime_dir=$3
  wayland_display=$4
  weston_log=$(mktemp)
  app_log=$(mktemp)
  compositor_pid=
  app_pid=

  stop_process() {
    local pid=$1
    if [[ -z "$pid" ]]; then return; fi
    if kill -0 "$pid" 2>/dev/null; then
      kill "$pid" 2>/dev/null || true
      for attempt in {1..50}; do
        if ! kill -0 "$pid" 2>/dev/null; then break; fi
        sleep 0.1
      done
      if kill -0 "$pid" 2>/dev/null; then
        kill -KILL "$pid" 2>/dev/null || true
      fi
    fi
    wait "$pid" 2>/dev/null || true
  }

  cleanup() {
    stop_process "$app_pid"
    stop_process "$compositor_pid"
    if [[ -s "$app_log" ]]; then cat "$app_log"; fi
    if [[ -s "$weston_log" ]]; then cat "$weston_log"; fi
    rm -f "$app_log" "$weston_log"
  }
  trap cleanup EXIT

  if [[ -n "${DISPLAY:-}" ]]; then
    echo "DISPLAY must be unset for the Wayland accessibility test" >&2
    exit 2
  fi
  weston --backend=headless-backend.so --renderer=gl --no-config \
    --socket="$wayland_display" --idle-time=0 >"$weston_log" 2>&1 &
  compositor_pid=$!
  for attempt in {1..50}; do
    if [[ -S "$runtime_dir/$wayland_display" ]]; then break; fi
    if ! kill -0 "$compositor_pid" 2>/dev/null; then
      cat "$weston_log" >&2
      exit 1
    fi
    sleep 0.1
  done
  if [[ ! -S "$runtime_dir/$wayland_display" ]]; then
    echo "Weston did not create its Wayland socket within 5 seconds" >&2
    cat "$weston_log" >&2
    exit 1
  fi

  timeout --signal=TERM --kill-after=2 10 gdbus call --session --dest org.a11y.Bus --object-path /org/a11y/bus \
    --method org.a11y.Bus.GetAddress >/dev/null
  timeout --signal=TERM --kill-after=2 10 gdbus call --session --dest org.a11y.Bus --object-path /org/a11y/bus \
    --method org.freedesktop.DBus.Properties.Set org.a11y.Status IsEnabled "<true>" >/dev/null
  timeout --signal=TERM --kill-after=2 10 gdbus call --session --dest org.a11y.Bus --object-path /org/a11y/bus \
    --method org.freedesktop.DBus.Properties.Set org.a11y.Status ScreenReaderEnabled "<true>" >/dev/null

  "$app" --demo-workspace >"$app_log" 2>&1 &
  app_pid=$!
  checker_args=(--app-pid "$app_pid" --app-path "$app")
  if [[ "$5" == true ]]; then checker_args+=(--floating-docking); fi
  timeout --signal=TERM --kill-after=5 60 python3 "$checker" "${checker_args[@]}"
  if [[ "$5" == true ]]; then
    layout_path="$XDG_STATE_HOME/canexus-studio/workspace-layout.json"
    saved_hash=$(sha256sum "$layout_path")
  fi
  stop_process "$app_pid"
  app_pid=
  if [[ "$5" == true ]]; then
    # Keep the private compositor and saved layout, but require a new process.
    if [[ "$(sha256sum "$layout_path")" != "$saved_hash" ]]; then
      echo "Saved layout changed on first process exit" >&2
      exit 1
    fi
    "$app" --demo-workspace >>"$app_log" 2>&1 &
    app_pid=$!
    timeout --signal=TERM --kill-after=5 60 python3 "$checker" \
      --app-pid "$app_pid" --app-path "$app" --floating-docking-restart
    stop_process "$app_pid"
    app_pid=
    if [[ "$(sha256sum "$layout_path")" != "$saved_hash" ]]; then
      echo "Saved layout changed during restart or redock" >&2
      exit 1
    fi
  fi
  echo "Wayland AT-SPI workflow passed"
' bash "$app" "$checker" "$XDG_RUNTIME_DIR" "$WAYLAND_DISPLAY" "$floating_docking"
