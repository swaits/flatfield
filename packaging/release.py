"""Prepare a local release or explicitly publish its verified tag to GitHub."""

import argparse
from concurrent.futures import ThreadPoolExecutor
import json
from pathlib import Path
import platform
import re
import shutil
import subprocess
import tempfile
import time
import tomllib


ROOT = Path(__file__).resolve().parent.parent
REPO = "swaits/flatfield"


def run(*args, cwd=ROOT):
    subprocess.run(args, cwd=cwd, check=True)


def output(*args, cwd=ROOT):
    return subprocess.check_output(args, cwd=cwd, text=True).strip()


def version_from(manifest):
    return tomllib.loads(manifest)["workspace"]["package"]["version"]


def validate_version(version):
    if not re.fullmatch(r"(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)", version):
        raise ValueError("Use MAJOR.MINOR.PATCH for the Arch, Debian and desktop packages.")
    return tuple(map(int, version.split(".")))


def changelog_entry(version):
    previous = output("git", "describe", "--tags", "--match", "v[0-9]*", "--abbrev=0")
    subjects = output("git", "log", "--no-merges", "--format=- %s (%h)", f"{previous}..HEAD")
    return f"## {version}\n\n{subjects or '- Packaging release.'}\n"


def package_commands():
    system = platform.system()
    if system == "Linux":
        return [["bash", "packaging/containers.sh", distro, "both"] for distro in ("arch", "deb")]
    if system in ("Darwin", "Windows"):
        return [["bash", "packaging/native.sh"]]
    raise ValueError(f"Flatfield does not package on {system}.")


def prepare(version, dry_run):
    if output("git", "status", "--porcelain"):
        raise ValueError("Commit or stash your changes before preparing a release.")
    manifest = (ROOT / "Cargo.toml").read_text(encoding="utf-8")
    current = version_from(manifest)
    if validate_version(version) <= validate_version(current):
        raise ValueError(f"Choose a version newer than {current}.")
    tag = f"v{version}"
    if output("git", "tag", "--list", tag):
        raise ValueError(f"The tag {tag} already exists.")
    branch = output("git", "symbolic-ref", "--short", "HEAD")
    before = output("git", "rev-parse", "HEAD")
    entry = changelog_entry(version)
    commands = package_commands()
    if dry_run:
        print(f"Release {tag} on {branch} ({before[:12]})\n\n{entry}")
        print("Would update Cargo.toml, Cargo.lock, packaging/PKGBUILD and CHANGELOG.md.")
        print("Would run just check, then build and verify the native packages:")
        for command in commands:
            print(" ", " ".join(command))
        print(f"Would create a local release commit and tag {tag}.")
        return

    (ROOT / "target").mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(dir=ROOT / "target", prefix="release-") as scratch:
        stage = Path(scratch) / "tree"
        run("git", "worktree", "add", "--detach", str(stage), before)
        try:
            version_entries = (
                r'(?m)^(version = "|flatfield-[\w-]+ = \{ path = "crates/[^"]+", version = ")'
                rf'{re.escape(current)}"'
            )
            (stage / "Cargo.toml").write_text(
                re.sub(version_entries, lambda match: f'{match[1]}{version}"', manifest),
                encoding="utf-8",
            )
            pkgbuild = stage / "packaging/PKGBUILD"
            pkgbuild.write_text(
                re.sub(r"^pkgver=.*$", f"pkgver={version}", pkgbuild.read_text(), flags=re.M),
                encoding="utf-8",
            )
            changelog = stage / "CHANGELOG.md"
            _, notes = changelog.read_text(encoding="utf-8").split("\n\n", 1)
            changelog.write_text(f"# Changelog\n\n{entry}\n{notes}", encoding="utf-8")
            run("cargo", "update", "--workspace", cwd=stage)
            run("just", "check", cwd=stage)
            with ThreadPoolExecutor(max_workers=len(commands)) as pool:
                list(pool.map(lambda command: run(*command, cwd=stage), commands))
            run("git", "add", "Cargo.toml", "Cargo.lock", "CHANGELOG.md", "packaging/PKGBUILD", cwd=stage)
            run("git", "commit", "-m", f"Release Flatfield {version}", cwd=stage)
            release = output("git", "rev-parse", "HEAD", cwd=stage)
            if output("git", "rev-parse", "HEAD") != before or output("git", "status", "--porcelain"):
                raise ValueError("The checkout changed while building. Prepare the release again from a clean tree.")
            dist = ROOT / "target/dist"
            dist.mkdir(parents=True, exist_ok=True)
            for artifact in (stage / "target/dist").iterdir():
                shutil.copy2(artifact, dist)
            run("git", "merge", "--ff-only", release)
            run("git", "tag", "-a", tag, "-m", f"Flatfield {version}")
        finally:
            run("git", "worktree", "remove", "--force", str(stage))
    print(f"Prepared {tag}. Packages are in {dist}.")


def publish(version):
    validate_version(version)
    tag = f"v{version}"
    ref = f"refs/tags/{tag}"
    commit = output("git", "rev-parse", f"{ref}^{{commit}}")
    if version_from(output("git", "show", f"{ref}:Cargo.toml")) != version:
        raise ValueError(f"The workspace version at {tag} does not match the tag.")
    run("git", "push", "github", ref)

    # The tag event can take time to register. Once visible, let GitHub CLI
    # wait for the workflow so a failed package cannot publish a partial draft.
    for _ in range(36):
        jobs = json.loads(output(
            "gh", "run", "list", "--repo", REPO, "--workflow", "desktop.yml", "--commit", commit,
            "--event", "push", "--json", "databaseId,headBranch",
        ))
        matching = next((job for job in jobs if job["headBranch"] == tag), None)
        if matching:
            run("gh", "run", "watch", str(matching["databaseId"]), "--repo", REPO, "--exit-status")
            break
        time.sleep(5)
    else:
        raise ValueError(f"GitHub has not registered a desktop package run for {tag}.")
    run("gh", "release", "edit", tag, "--repo", REPO, "--draft=false")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    release_parser = commands.add_parser("release")
    release_parser.add_argument("version")
    release_parser.add_argument("--dry-run", action="store_true")
    commands.add_parser("publish").add_argument("version")
    args = parser.parse_args()
    try:
        if args.command == "release":
            prepare(args.version, args.dry_run)
        else:
            publish(args.version)
    except (ValueError, subprocess.CalledProcessError) as error:
        parser.exit(1, f"{error}\n")
