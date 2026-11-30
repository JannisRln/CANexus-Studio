#!/usr/bin/env bash
set -euo pipefail

image="ubuntu@sha256:562111b88caa79c71391c0c4d3c2114a7d5c35915c20561fd893cb1e07929e6b"

if [[ $# -ne 1 || ! -f "$1" ]]; then
  echo "Usage: $0 /path/to/CANexus-Studio-linux-amd64.deb" >&2
  exit 2
fi
for command in docker realpath timeout; do
  if ! command -v "$command" >/dev/null 2>&1; then
    echo "Required clean Ubuntu package test command is unavailable: $command" >&2
    exit 2
  fi
done

if [[ ! -r "$1" ]]; then
  echo "Package file is not readable: $1" >&2
  exit 2
fi

package=$(realpath "$1")

echo "Checking Ubuntu package in pinned image $image"
timeout --foreground 240s docker run --rm --platform linux/amd64 \
  --mount "type=bind,source=$package,target=/tmp/canexus-studio.deb,readonly" \
  "$image" bash -euo pipefail -c '
    apt-get -o APT::Update::Error-Mode=any update
    DEBIAN_FRONTEND=noninteractive apt-get \
      -oDpkg::Options::=--path-include=/usr/share/doc/canexus-studio/* \
      install --yes --no-install-recommends /tmp/canexus-studio.deb xvfb xauth

    depends=$(dpkg-deb -f /tmp/canexus-studio.deb Depends | tr "," "\n" | awk "{print \$1}")
    for library in libxcursor1 libxi6 libx11-xcb1; do
      if ! grep -Fxq "$library" <<< "$depends"; then
        echo "Package metadata omits required X11 library: $library" >&2
        exit 1
      fi
      dpkg-query --show "$library"
    done

    application=/usr/bin/canexus-studio
    notices=/usr/share/doc/canexus-studio/THIRD-PARTY.txt
    useradd --create-home --shell /bin/bash canexus-smoke
    runuser --user canexus-smoke -- test -x "$application"
    runuser --user canexus-smoke -- test -r "$notices"
    runuser --user canexus-smoke -- env \
      XDG_CACHE_HOME=/tmp/canexus-smoke-cache \
      LIBGL_ALWAYS_SOFTWARE=1 \
      xvfb-run --auto-servernum timeout 20 "$application" --smoke
    echo "Clean Ubuntu package, notices and unprivileged X11 smoke passed"
  ' || {
    status=$?
    if [[ $status -eq 124 ]]; then
      echo "Clean Ubuntu package check exceeded its 240 second timeout" >&2
    fi
    exit "$status"
  }
