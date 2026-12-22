#!/usr/bin/env bash
set -euo pipefail

distro=$1
version=$(sed -n 's/^pkgver=//p' /src/packaging/PKGBUILD)
app_id=com.swaits.flatfield
mime=application/vnd.swaits.flatfield
case "$distro" in
    arch)
        pacman -Syu --noconfirm --needed dbus glib2 vulkan-swrast xorg-server-xvfb xorg-xauth xdotool
        package=(/out/flatfield-"$version"-*-x86_64.pkg.tar.zst)
        install_package=(pacman -U --noconfirm "${package[0]}")
        remove_package=(pacman -R --noconfirm flatfield)
        notice=/usr/share/licenses/flatfield/THIRD-PARTY.txt
        ;;
    deb)
        apt-get update -qq
        apt-get install -y --no-install-recommends dbus libglib2.0-bin mesa-vulkan-drivers xauth xdotool xvfb
        package=/out/flatfield_"$version"_$(dpkg --print-architecture).deb
        install_package=(apt-get install -y --no-install-recommends "$package")
        remove_package=(apt-get purge -y flatfield)
        notice=/usr/share/doc/flatfield/THIRD-PARTY.txt
        ;;
esac

command -v flatfield && exit 1
began=$(date +%s%3N)
"${install_package[@]}"
test "$(flatfield --version)" = "Flatfield $version"
desktop=/usr/share/applications/$app_id.desktop
icon=/usr/share/icons/hicolor/512x512/apps/$app_id.png
association=/usr/share/mime/packages/$app_id.xml
desktop-file-validate "$desktop"
test -s "$icon"
test -s "$association"
grep -q 'wgpu' "$notice"

scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
export XDG_CONFIG_HOME=$scratch/config XDG_DATA_HOME=$scratch/data
export XDG_STATE_HOME=$scratch/state XDG_RUNTIME_DIR=$scratch/runtime
export FLATFIELD_FAKE_AUDIO=1 WINIT_UNIX_BACKEND=x11
mkdir -m 700 "$XDG_RUNTIME_DIR"
session="$scratch/Packaging smoke test.flatfield"
cp /src/crates/flatfield-app/tests/fixtures/old_session_2spot.flatfield "$session"
gio info -a standard::content-type "$session" | grep -F "standard::content-type: $mime"
gio mime "$mime" | grep -F "$app_id.desktop"
gio mime "$mime" "$app_id.desktop"

prlimit --core=1:1 -- xvfb-run -a -s '-screen 0 1280x800x24' dbus-run-session -- \
    bash -euc '
    timeout 45 gio open "$1"
    trap "pkill -x flatfield || true" EXIT
    timeout 45 xdotool search --sync --onlyvisible --name "^Flatfield$" >/dev/null
    echo "$2 install to first visible window: $(( $(date +%s%3N) - $3 )) ms"
    recent="$XDG_DATA_HOME/flatfield/recent.json"
    for _ in {1..450}; do
        if grep -Fq -- "$1" "$recent" 2>/dev/null; then
            echo "$2 opened the session: $(( $(date +%s%3N) - $3 )) ms from install"
            exit 0
        fi
        sleep 0.1
    done
    echo "Flatfield never recorded opening $1" >&2
    exit 1
' _ "$session" "$distro" "$began"

"${remove_package[@]}"
test ! -e /usr/bin/flatfield
test ! -e "$desktop"
test ! -e "$icon"
test ! -e "$association"
test ! -e "$notice"
echo "$distro package uninstalled cleanly ($(stat -c %s "${package[0]}") bytes downloaded package)"
