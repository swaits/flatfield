"""Build and stage a native Flatfield Linux package."""

import argparse
import os
from pathlib import Path
import platform
import shutil
import subprocess
import tempfile
import tomllib

from desktop import licenses, run


def build():
    env = os.environ | {
        "CARGO_PROFILE_RELEASE_DEBUG": "line-tables-only",
        "CARGO_PROFILE_RELEASE_STRIP": "none",
    }
    subprocess.run(
        ["cargo", "build", "--locked", "--release", "-p", "flatfield-app", "--bin", "flatfield"],
        env=env, check=True,
    )


def stage(root, docs):
    data = Path("crates/flatfield-app/assets")
    app_id = "com.swaits.flatfield"
    binary = Path(os.environ.get("CARGO_TARGET_DIR", "target")) / "release/flatfield"
    files = {
        binary: "usr/bin/flatfield",
        data / "Flatfield.png": f"usr/share/icons/hicolor/512x512/apps/{app_id}.png",
        Path(f"packaging/{app_id}.desktop"): f"usr/share/applications/{app_id}.desktop",
        Path(f"packaging/{app_id}.xml"): f"usr/share/mime/packages/{app_id}.xml",
    }
    for source, relative in files.items():
        destination = root / relative
        destination.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy(source, destination)

    docs = root / docs
    docs.mkdir(parents=True)
    licenses(docs, f"{platform.machine()}-unknown-linux-gnu")


def deb(output):
    architecture = subprocess.check_output(["dpkg", "--print-architecture"], text=True).strip()
    with Path("Cargo.toml").open("rb") as manifest:
        version = tomllib.load(manifest)["workspace"]["package"]["version"]
    build()
    with tempfile.TemporaryDirectory() as directory:
        base = Path(directory)
        root = base / "flatfield"
        stage(root, "usr/share/doc/flatfield")
        (base / "debian").mkdir()
        (base / "debian/control").write_text(
            f"Source: flatfield\n\nPackage: flatfield\nArchitecture: {architecture}\n",
            encoding="utf-8",
        )
        result = subprocess.check_output(
            ["dpkg-shlibdeps", "-O", "flatfield/usr/bin/flatfield"], cwd=base, text=True,
        )
        libraries = result.strip().removeprefix("shlibs:Depends=")
        (root / "DEBIAN").mkdir()
        (root / "DEBIAN/control").write_text(
            f"Package: flatfield\nVersion: {version}\nArchitecture: {architecture}\n"
            "Section: sound\nPriority: optional\nMaintainer: Flatfield <swaits@users.noreply.github.com>\n"
            "Homepage: https://github.com/swaits/flatfield\n"
            f"Depends: {libraries}, coreutils, desktop-file-utils, libegl1, libvulkan1, "
            "libwayland-client0, libwayland-cursor0, libwayland-egl1, libx11-6, libx11-xcb1, "
            "libxcursor1, libxi6, libxkbcommon-x11-0, pipewire-alsa, "
            "pipewire-bin, shared-mime-info, util-linux, xdg-desktop-portal\n"
            "Recommends: mesa-vulkan-drivers, xdg-desktop-portal-gtk\n"
            "Description: Measure and correct speakers\n"
            " Flatfield measures your speakers and exports correction for your sound system.\n",
            encoding="utf-8",
        )
        docs = root / "usr/share/doc/flatfield"
        (docs / "LICENSE.txt").rename(docs / "copyright")
        output.mkdir(parents=True, exist_ok=True)
        run("dpkg-deb", "--root-owner-group", "--build", root,
            output / f"flatfield_{version}_{architecture}.deb")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("build")
    stage_parser = commands.add_parser("stage")
    stage_parser.add_argument("root", type=Path)
    stage_parser.add_argument("docs")
    deb_parser = commands.add_parser("deb")
    deb_parser.add_argument("output", type=Path)
    args = parser.parse_args()
    if args.command == "build":
        build()
    elif args.command == "stage":
        stage(args.root, args.docs)
    else:
        deb(args.output)
