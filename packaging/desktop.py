"""Bundle the native Flatfield build. Run from the workspace root on the target OS."""

import json
import os
from pathlib import Path
import plistlib
import shutil
import struct
import subprocess
import sys
import tempfile
import zipfile


def run(*args):
    subprocess.run(args, check=True)


def licenses(folder, target):
    shutil.copyfile("LICENSE", folder / "LICENSE.txt")
    for font in ("Inter", "JetBrainsMono"):
        shutil.copy(Path("crates/flatfield-app/assets/fonts") / f"OFL-{font}.txt", folder)
    run("cargo-about", "about", "generate", "--locked", "--fail", "--target", target,
        "--manifest-path", "crates/flatfield-app/Cargo.toml", "--config", "packaging/about.toml",
        "--output-file", folder / "THIRD-PARTY.txt", "packaging/third-party.hbs")


def macos(stage, binary, archive, version, target):
    app = stage / "Flatfield.app"
    contents = app / "Contents"
    resources = contents / "Resources"
    resources.mkdir(parents=True)
    (contents / "MacOS").mkdir()
    shutil.copy(binary, contents / "MacOS/Flatfield")
    symbols = binary.with_suffix(".dSYM")
    if symbols.is_dir():
        shutil.copytree(symbols, resources / "Flatfield.dSYM")
    licenses(resources, target)
    iconset = stage / "Flatfield.iconset"
    iconset.mkdir()
    for size in (16, 32, 128, 256, 512):
        for scale in (1, 2):
            suffix = "@2x" if scale == 2 else ""
            icon = iconset / f"icon_{size}x{size}{suffix}.png"
            pixels = str(size * scale)
            run("sips", "-z", pixels, pixels, "crates/flatfield-app/assets/Flatfield.png",
                "--out", icon)
    run("iconutil", "-c", "icns", iconset, "-o", resources / "Flatfield.icns")
    info = {
        "CFBundleName": "Flatfield",
        "CFBundleExecutable": "Flatfield",
        "CFBundleIconFile": "Flatfield.icns",
        "CFBundleIdentifier": "com.swaits.flatfield",
        "CFBundlePackageType": "APPL",
        "CFBundleInfoDictionaryVersion": "6.0",
        "CFBundleShortVersionString": version,
        "CFBundleVersion": version,
        "LSMinimumSystemVersion": os.environ["MACOSX_DEPLOYMENT_TARGET"],
        "NSHighResolutionCapable": True,
        "NSMicrophoneUsageDescription": "Flatfield uses your microphone to measure your speakers and room.",
    }
    (contents / "Info.plist").write_bytes(plistlib.dumps(info))
    run("plutil", "-lint", contents / "Info.plist")
    run("codesign", "--force", "--sign", "-", "--timestamp=none", app)
    run("ditto", "-c", "-k", "--keepParent", app, archive)
    unpacked = stage / "extracted"
    run("ditto", "-x", "-k", archive, unpacked)
    result = unpacked / app.name
    run("codesign", "--verify", "--strict", "--verbose=2", result)
    exe = result / "Contents/MacOS/Flatfield"
    run("lipo", exe, "-verify_arch", os.uname().machine)
    return exe


def windows(stage, binary, archive, target):
    with zipfile.ZipFile(archive, "w", zipfile.ZIP_DEFLATED) as package:
        package.write(binary, "Flatfield.exe")
        symbols = binary.with_suffix(".pdb")
        if symbols.is_file():
            package.write(symbols, "Flatfield.pdb")
        licenses(stage, target)
        for path in stage.glob("*.txt"):
            package.write(path, path.name)
    with zipfile.ZipFile(archive) as package:
        package.extractall(stage / "extracted")
    exe = stage / "extracted/Flatfield.exe"
    with exe.open("rb") as f:
        f.seek(0x3C)
        pe = struct.unpack("<I", f.read(4))[0]
        f.seek(pe)
        if f.read(6) != b"PE\0\0\x64\x86":
            raise RuntimeError("Expected an x64 Windows executable")
        f.seek(pe + 24 + 68)
        if struct.unpack("<H", f.read(2))[0] != 2:
            raise RuntimeError("Expected a Windows GUI application")
    return exe


def main():
    archive = Path(sys.argv[1] + ".zip").resolve()
    target = os.environ["CARGO_BUILD_TARGET"]
    os.environ["CARGO_PROFILE_RELEASE_DEBUG"] = "line-tables-only"
    os.environ["CARGO_PROFILE_RELEASE_STRIP"] = "none"
    if f"host: {target}" not in subprocess.check_output(["rustc", "-vV"], text=True):
        raise RuntimeError(f"Run this build natively on {target}")
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--format-version=1", "--locked", "--no-deps"]))
    version = next(p["version"] for p in metadata["packages"] if p["name"] == "flatfield-app")
    output = Path(metadata["target_directory"]) / target / "release"
    build = ["cargo", "rustc", "--locked", "--release", "-p", "flatfield-app", "--bin", "flatfield"]
    with tempfile.TemporaryDirectory() as tmp:
        stage = Path(tmp)
        if sys.platform == "win32":
            kits = Path(os.environ["ProgramFiles(x86)"]) / "Windows Kits/10/bin"
            rc = max(kits.glob("*/x64/rc.exe"))
            resource = stage / "Flatfield.res"
            script = stage / "Flatfield.rc"
            shutil.copyfile("packaging/Flatfield.ico", stage / "Flatfield.ico")
            script.write_text('1 ICON "Flatfield.ico"\n', encoding="ascii")
            subprocess.run([rc, "/nologo", "/fo", resource.name, script.name], cwd=stage, check=True)
            run(*build, "--", "-C", f"link-arg={resource}")
            exe = windows(stage, output / "flatfield.exe", archive, target)
        elif sys.platform == "darwin":
            run(*build)
            exe = macos(stage, output / "flatfield", archive, version, target)
        else:
            raise RuntimeError("Expected macOS or Windows")
        result = subprocess.check_output([exe, "--version"], text=True, timeout=20)
        if result.strip() != f"Flatfield {version}":
            raise RuntimeError(f"Unexpected version from the extracted application: {result!r}")


if __name__ == "__main__":
    main()
