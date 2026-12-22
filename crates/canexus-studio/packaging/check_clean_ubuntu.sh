#!/usr/bin/env bash
set -euo pipefail

# The official Docker library image. Shared CI runner addresses are often
# refused by the anonymous pull limits of a registry, so the image is pulled
# from the public ECR mirror or Docker Hub, whichever answers. The pinned
# digest makes both registries serve the identical image.
digest="sha256:562111b88caa79c71391c0c4d3c2114a7d5c35915c20561fd893cb1e07929e6b"
registries=(public.ecr.aws/docker/library docker.io/library)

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
host_ca_bundle=/etc/ssl/certs/ca-certificates.crt
if [[ ! -r "$host_ca_bundle" ]]; then
  echo "Host CA bundle is not readable: $host_ca_bundle" >&2
  exit 2
fi

package=$(realpath "$1")

image=""
for delay in 0 15 45; do
  sleep "$delay"
  for registry in "${registries[@]}"; do
    if timeout --foreground 120s docker pull --platform linux/amd64 "$registry/ubuntu@$digest"; then
      image="$registry/ubuntu@$digest"
      break 2
    fi
  done
done
if [[ -z "$image" ]]; then
  echo "No registry served the pinned Ubuntu image $digest" >&2
  exit 1
fi

# Allow slow Ubuntu mirrors to finish installing dependencies. The GUI
# smoke itself retains its independent 20-second deadline.
package_timeout_seconds=600
echo "Checking Ubuntu package in pinned image $image"
timeout --foreground "${package_timeout_seconds}s" docker run --rm --platform linux/amd64 \
  --mount "type=bind,source=$package,target=/tmp/canexus-studio.deb,readonly" \
  --mount "type=bind,source=$host_ca_bundle,target=/tmp/host-ca-certificates.crt,readonly" \
  "$image" bash -euo pipefail -c '
    for source in /etc/apt/sources.list /etc/apt/sources.list.d/*.list /etc/apt/sources.list.d/*.sources; do
      if [[ -f "$source" ]]; then
        sed -i \
          -e "s|http://archive.ubuntu.com/ubuntu|https://archive.ubuntu.com/ubuntu|g" \
          -e "s|http://security.ubuntu.com/ubuntu|https://security.ubuntu.com/ubuntu|g" \
          "$source"
      fi
    done
    apt_options=(-o Acquire::https::CaInfo=/tmp/host-ca-certificates.crt -o Acquire::https::Timeout=20 -o Acquire::Retries=1)
    apt-get "${apt_options[@]}" -o APT::Update::Error-Mode=any update
    DEBIAN_FRONTEND=noninteractive apt-get \
      "${apt_options[@]}" \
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
    if runuser --user canexus-smoke -- env \
      XDG_CACHE_HOME=/tmp/canexus-smoke-cache \
      LIBGL_ALWAYS_SOFTWARE=1 \
      xvfb-run --auto-servernum timeout 20 "$application" --smoke; then
      :
    else
      status=$?
      if [[ $status -eq 124 ]]; then
        echo "Unprivileged X11 application smoke exceeded its 20 second timeout" >&2
        exit 125
      fi
      exit "$status"
    fi
    echo "Clean Ubuntu package, notices and unprivileged X11 smoke passed"
  ' || {
    status=$?
    if [[ $status -eq 124 ]]; then
      echo "Clean Ubuntu package check exceeded its ${package_timeout_seconds} second timeout" >&2
    fi
    exit "$status"
  }
