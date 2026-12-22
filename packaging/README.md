# Flatfield packages

Linux packages support x86-64 Arch and Debian 13. Install the matching release file with `sudo pacman -U ./flatfield-…pkg.tar.zst` or `sudo apt install ./flatfield_…_amd64.deb`. Start Flatfield from the application menu or open a `.flatfield` file from your file manager. You can also run `flatfield -- /path/to/session.flatfield`.

Flatfield checks that sound goes directly to your devices. On PipeWire it needs the ALSA integration and `pw-dump`, `pw-cli` and `pw-top` with batch mode. The packages install these tools. Start PipeWire and WirePlumber in your desktop session. Direct hardware ALSA devices also work on systems without a running sound server.

`PKGBUILD` builds the matching Git tag and can be submitted with `makepkg --printsrcinfo` output when that release is available. The repository's one-command clean-container checks are `bash packaging/containers.sh arch both` and `bash packaging/containers.sh deb both`. Each builds a package, installs it in a fresh container, opens a session through its desktop association on a private X display and removes the package. Outputs are in `target/dist`.

`just release VERSION --dry-run` previews the new version and changelog. `just release VERSION` checks and builds in an isolated checkout, then creates a local release commit and tag. Local packages are in `target/dist`. On macOS and Windows, local ZIP builds need `cargo-about` on `PATH`. The GitHub tag workflow builds and tests packages for all three platforms and attaches them to a draft. `just publish VERSION` explicitly pushes the tag and waits for the draft before publishing it.
