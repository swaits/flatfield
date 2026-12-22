#!/usr/bin/env bash
# Build a tagged-source Arch package or a Debian 13 package, then optionally
# exercise that package in a second container with no build tools or audio devices.
set -euo pipefail

distro=${1:-}
action=${2:-build}
case "$action" in
    build|smoke|both) ;;
    *) echo 'Expected build, smoke or both' >&2; exit 2 ;;
esac
case "$distro" in
    all)
        bash "$0" arch "$action" & arch_job=$!
        bash "$0" deb "$action" & deb_job=$!
        trap 'kill "$arch_job" "$deb_job" 2>/dev/null || true' INT TERM
        status=0
        wait "$arch_job" || status=1
        wait "$deb_job" || status=1
        exit "$status"
        ;;
    arch) build_image=${FLATFIELD_ARCH_IMAGE:-docker.io/library/archlinux:base-devel}
          smoke_image=${FLATFIELD_ARCH_SMOKE_IMAGE:-docker.io/library/archlinux:base} ;;
    deb) build_image=${FLATFIELD_DEBIAN_BUILD_IMAGE:-docker.io/library/rust:1-trixie}
         smoke_image=${FLATFIELD_DEBIAN_IMAGE:-docker.io/library/debian:trixie-slim} ;;
    *) echo 'Usage: packaging/containers.sh arch|deb|all [build|smoke|both]' >&2; exit 2 ;;
esac

source_dir=$(pwd -P)
work_dir=$source_dir/target/packaging/$distro
out_dir=$source_dir/target/dist
mkdir -p "$work_dir" "$out_dir"

if [[ $action != smoke ]]; then
    podman run --rm --user 0 \
        -v "$source_dir:/src:ro" -v "$work_dir:/work" -v "$out_dir:/out" \
        -e CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-3}" "$build_image" \
        bash /src/packaging/container-build.sh "$distro"
fi
if [[ $action != build ]]; then
    podman run --rm -v "$source_dir:/src:ro" -v "$out_dir:/out:ro" "$smoke_image" \
        bash /src/packaging/smoke.sh "$distro"
fi
