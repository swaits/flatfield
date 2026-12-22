#!/usr/bin/env bash
# Usage: private-pipewire.sh /absolute/path/to/pipewire_real-<hash>
set -euo pipefail
dir=$(mktemp -d /tmp/flatfield-audio.XXXXXXXX)
trap 'kill "${wp:-}" "${pw:-}" 2>/dev/null || true; wait; rm -rf "$dir"' EXIT
mkdir -p "$dir"/{pipewire,wireplumber/wireplumber.conf.d}
cat >"$dir/pipewire/pipewire.conf" <<'EOF'
context.properties = { core.daemon = true core.name = flatfield-qc support.dbus = false default.clock.rate = 48000 }
context.spa-libs = { audio.convert.* = audioconvert/libspa-audioconvert support.* = support/libspa-support }
context.modules = [
    { name = libpipewire-module-profiler }
    { name = libpipewire-module-protocol-native }
    { name = libpipewire-module-metadata }
    { name = libpipewire-module-spa-node-factory }
    { name = libpipewire-module-client-node }
    { name = libpipewire-module-access }
    { name = libpipewire-module-adapter }
    { name = libpipewire-module-link-factory }
    { name = libpipewire-module-session-manager }
]
context.objects = [
    { factory = spa-node-factory args = { factory.name = support.node.driver node.name = Dummy-Driver priority.driver = 20000 } }
    { factory = adapter args = { factory.name = support.null-audio-sink node.name = qc_null_source media.class = Audio/Source/Virtual audio.position = [ FL FR ] } }
    { factory = adapter args = { factory.name = support.null-audio-sink node.name = qc_null_sink media.class = Audio/Sink audio.position = [ FL FR ] } }
]
EOF
cat >"$dir/wireplumber/wireplumber.conf.d/private.conf" <<'EOF'
wireplumber.profiles = {
  headless = {
    inherits = [ policy, mixin.systemwide-session, mixin.stateless ]
    support.dbus = disabled
    monitor.alsa = disabled
    monitor.bluez = disabled
    monitor.v4l2 = disabled
    monitor.libcamera = disabled
  }
}
EOF
run=(env -i PATH=/usr/bin:/bin HOME="$dir" XDG_CONFIG_HOME="$dir" XDG_RUNTIME_DIR="$dir"
    XDG_DATA_HOME="$dir" XDG_STATE_HOME="$dir" PIPEWIRE_RUNTIME_DIR="$dir"
    PIPEWIRE_CORE=flatfield-qc PIPEWIRE_REMOTE=flatfield-qc)
"${run[@]}" pipewire -c pipewire.conf &
pw=$!
for _ in {1..100}; do [[ -S "$dir/flatfield-qc" ]] && break; sleep 0.05; done
"${run[@]}" wireplumber -p headless &
wp=$!
for _ in {1..100}; do "${run[@]}" pw-link -o | grep -q qc_null_sink:monitor_FL && break; sleep 0.05; done
timeout 120 "${run[@]}" "$1" --ignored --exact private_microphone --nocapture
