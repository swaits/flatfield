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
        export DEBIAN_FRONTEND=noninteractive
        apt-get update -qq
        apt-get install -y --no-install-recommends dbus libglib2.0-bin mesa-vulkan-drivers xauth xdotool xvfb
        package=/out/flatfield_"$version"_$(dpkg --print-architecture).deb
        # Debian's container image normally drops documentation at install.
        install_package=(apt-get install -y --no-install-recommends
            '-oDpkg::Options::=--path-include=/usr/share/doc/flatfield/*' "$package")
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
export XDG_CONFIG_HOME=$scratch/config XDG_DATA_HOME=$scratch/data
export XDG_STATE_HOME=$scratch/state XDG_RUNTIME_DIR=$scratch/runtime
export PIPEWIRE_REMOTE=flatfield-smoke
mkdir -m 700 "$XDG_RUNTIME_DIR"
mkdir -p "$XDG_CONFIG_HOME/pipewire"
cat > "$XDG_CONFIG_HOME/pipewire/smoke.conf" <<'EOF'
context.properties = { core.daemon = true core.name = flatfield-smoke support.dbus = false }
context.spa-libs = { audio.convert.* = audioconvert/libspa-audioconvert support.* = support/libspa-support }
context.modules = [
    { name = libpipewire-module-profiler }
    { name = libpipewire-module-protocol-native }
    { name = libpipewire-module-metadata }
    { name = libpipewire-module-client-node }
    { name = libpipewire-module-access }
    { name = libpipewire-module-spa-node-factory }
    { name = libpipewire-module-adapter }
]
context.objects = [
    { factory = spa-node-factory args = { factory.name = support.node.driver node.name = Dummy-Driver priority.driver = 20000 } }
    { factory = adapter args = {
        factory.name = support.null-audio-sink node.name = smoke-null-sink
        media.class = Audio/Sink audio.position = [ FL FR ]
    } }
]
EOF
prlimit --core=1:1 -- pipewire -c smoke.conf > "$scratch/pipewire.log" 2>&1 &
server=$!
trap 'kill "$server" 2>/dev/null || true; wait "$server" 2>/dev/null || true; rm -rf "$scratch"' EXIT
for _ in {1..100}; do
    [[ -S "$XDG_RUNTIME_DIR/$PIPEWIRE_REMOTE" ]] && break
    sleep 0.1
done
if ! timeout 5 pw-cli info 0 >/dev/null; then
    cat "$scratch/pipewire.log" >&2
    exit 1
fi
pw-top --help | grep -F -- --batch-mode
session="$scratch/Packaging smoke test.flatfield"
cp /src/crates/flatfield-app/tests/fixtures/old_session_2spot.flatfield "$session"
gio info -a standard::content-type "$session" | grep -F "standard::content-type: $mime"
gio mime "$mime" | grep -F "$app_id.desktop"
gio mime "$mime" "$app_id.desktop"

prlimit --core=1:1 -- xvfb-run -a -s '-screen 0 1280x800x24' dbus-run-session -- \
    bash -euc '
    timeout 45 gio open "$1"
    window=$(timeout 45 xdotool search --limit 1 --sync --onlyvisible --name "^Flatfield$")
    pid=$(xdotool getwindowpid "$window")
    trap "kill $pid 2>/dev/null || true" EXIT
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
