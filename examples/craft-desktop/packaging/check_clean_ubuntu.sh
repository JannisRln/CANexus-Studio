#!/usr/bin/env bash
set -euo pipefail

image="ubuntu@sha256:562111b88caa79c71391c0c4d3c2114a7d5c35915c20561fd893cb1e07929e6b"

if [[ $# -ne 1 || ! -f "$1" ]]; then
  echo "Usage: $0 /path/to/CANexus-Studio-linux-amd64.deb" >&2
  exit 2
fi
if ! command -v docker >/dev/null 2>&1; then
  echo "Docker is required to run the clean Ubuntu package smoke test" >&2
  exit 2
fi

package=$(realpath "$1")

docker run --rm --platform linux/amd64 \
  --mount "type=bind,source=$package,target=/tmp/canexus-studio.deb,readonly" \
  "$image" bash -euo pipefail -c '
    apt-get update
    DEBIAN_FRONTEND=noninteractive apt-get \
      -oDpkg::Options::=--path-include=/usr/share/doc/canexus-studio/* \
      install --yes --no-install-recommends /tmp/canexus-studio.deb xvfb xauth

    depends=$(dpkg-deb -f /tmp/canexus-studio.deb Depends)
    for library in libxcursor1 libxi6 libx11-xcb1; do
      case "$depends" in
        *"$library"*) ;;
        *) echo "Package metadata omits required X11 library: $library" >&2; exit 1 ;;
      esac
      dpkg-query --show "$library"
    done

    application=/usr/bin/canexus-studio
    notices=/usr/share/doc/canexus-studio/THIRD-PARTY.txt
    useradd --create-home --shell /bin/bash canexus-smoke
    runuser --user canexus-smoke -- test -x "$application"
    runuser --user canexus-smoke -- test -r "$notices"
    runuser --user canexus-smoke -- env \
      HOME=/home/canexus-smoke \
      XDG_CACHE_HOME=/tmp/canexus-smoke-cache \
      LIBGL_ALWAYS_SOFTWARE=1 \
      xvfb-run --auto-servernum timeout 20 "$application" --smoke
    echo "Clean Ubuntu package, notices and unprivileged X11 smoke passed"
  '
