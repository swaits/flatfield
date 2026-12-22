#!/usr/bin/env bash
set -euo pipefail

case "${OSTYPE:-}" in
    darwin*)
        case "$(uname -m)" in
            arm64) suffix=Apple-Silicon ;;
            x86_64) suffix=Intel ;;
            *) exit 1 ;;
        esac
        export MACOSX_DEPLOYMENT_TARGET=13.0
        python_command=python3
        package=Flatfield-macOS-$suffix
        ;;
    msys*|cygwin*)
        export CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS='-C target-feature=+crt-static'
        python_command=python
        package=Flatfield-Windows-x64
        ;;
    *) echo 'Run the native zip build on macOS or Windows.' >&2; exit 1 ;;
esac

export CARGO_BUILD_TARGET=$(rustc -vV | sed -n 's/^host: //p' | tr -d '\r')
mkdir -p target/dist
"$python_command" packaging/desktop.py "target/dist/$package"
