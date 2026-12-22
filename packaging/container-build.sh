#!/usr/bin/env bash
set -euo pipefail

distro=$1
if [[ $distro == arch ]]; then
    pacman -Syu --noconfirm --needed alsa-lib cargo-about git python rust
else
    export DEBIAN_FRONTEND=noninteractive
    apt-get update -qq
    apt-get install -y --no-install-recommends dpkg-dev libasound2-dev pkg-config python3
fi
useradd -m -G root builder
export CARGO_HOME=/work/cargo CARGO_TARGET_DIR=/work/target
export PATH="$CARGO_HOME/bin:$PATH"
# In rootless Podman, container root maps to the caller. Share the build
# cache with the unprivileged builder through that group, keeping it owned
# and removable by the caller. Package files are copied out by root.
umask 002
mkdir -p "$CARGO_HOME" "$CARGO_TARGET_DIR" /work/packages
chmod g+rws "$CARGO_HOME" "$CARGO_TARGET_DIR" /work/packages
# Cargo may restore archive directory modes. Leave the caller able to remove
# the cache even when a build fails partway through extraction.
trap 'find /work -type d ! -group root -exec chgrp root {} +; find /work -type d ! -perm -g+w -exec chmod g+w {} +' EXIT
build_as_user() {
    runuser -u builder -- prlimit --core=1:1 -- "$@"
}

cd /src
if [[ $distro == deb ]]; then
    if ! command -v cargo-about >/dev/null; then
        build_as_user cargo install --locked --features cli --version 0.9.3 cargo-about
    fi
    build_as_user python3 packaging/linux.py deb /work/packages
    cp /work/packages/*.deb /out/
else
    # Simulate the upstream tag locally so makepkg exercises the public recipe's
    # source checkout, including when testing changes before a tag is pushed.
    stage=/tmp/flatfield-package
    install -d -o builder "$stage"
    build_as_user mkdir "$stage/source" "$stage/package"
    tar --exclude=.git --exclude=target -cf - . \
        | build_as_user tar -xf - -C "$stage/source"
    build_as_user git -C "$stage/source" init -q
    build_as_user git -C "$stage/source" add -A
    build_as_user git -C "$stage/source" -c user.name=Flatfield -c user.email=build@flatfield.invalid \
        commit -qm 'Package source'
    version=$(sed -n 's/^pkgver=//p' packaging/PKGBUILD)
    build_as_user git -C "$stage/source" tag "v$version"
    build_as_user cp packaging/PKGBUILD "$stage/package/"
    cd "$stage/package"
    export GIT_CONFIG_COUNT=2
    export GIT_CONFIG_KEY_0="url.file://$stage/source.insteadOf"
    export GIT_CONFIG_VALUE_0=https://github.com/swaits/flatfield.git
    export GIT_CONFIG_KEY_1=protocol.file.allow GIT_CONFIG_VALUE_1=always
    export PKGDEST=/work/packages
    # Runtime dependencies are checked by installing into the clean smoke image.
    build_as_user makepkg --nodeps --noconfirm --force
    cp /work/packages/*.pkg.tar.zst /out/
fi
