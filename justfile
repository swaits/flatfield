# Share compiled crates across worktrees when sccache is installed (no-op otherwise);
# sccache needs incremental compilation off.
export RUSTC_WRAPPER := env_var_or_default("RUSTC_WRAPPER", `command -v sccache || true`)
export CARGO_INCREMENTAL := env_var_or_default("CARGO_INCREMENTAL", "0")

# Builds and tests run on idle CPU time only (Linux SCHED_IDLE), so they can never starve
# the audio server: measured 2026-12-02, builds at `nice` caused 5 output dropouts in 30 s
# of the level loop; paused builds gave 0; SCHED_IDLE builds gave 0-1 (docs/performance.md).
idle := `command -v chrt >/dev/null 2>&1 && echo "chrt --idle 0" || true`

check:
    {{idle}} sh -c 'cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings && "{{just_executable()}}" test && cargo deny check'

# Cargo runs test programs one after another, and many slow ones keep only 1-3 cores
# busy, so they run side by side here. Afterwards, one at a time: programs that assert
# time limits or look at this machine's sound server, and the two that record from real
# audio engines (under a loaded machine their recordings drop out and they fail).
# Every test `cargo test --workspace` runs, test programs side by side.
test jobs="4":
    #!/usr/bin/env bash
    set -euo pipefail
    out=$(mktemp -d)
    trap 'rm -rf "$out"' EXIT
    cargo test --workspace --no-run --message-format=json-render-diagnostics > "$out/build.json"
    # One line per test program: name, package folder, program.
    jq -r 'select(.reason == "compiler-artifact" and .profile.test and .executable != null)
        | "\(.target.name) \(.manifest_path | rtrimstr("/Cargo.toml")) \(.executable)"' \
        "$out/build.json" > "$out/programs"
    test -s "$out/programs" || { echo "no test programs found"; exit 1; }
    alone=" flatfield_app flatfield flatfield_audio pipewire_real pw_orphan rtkit_limit spot_timing frame_cost pipewire_devices real_device export_qc export_conv "
    # Run the named programs one after another, each as cargo would (in its package folder).
    run() {
        local name dir exe began log
        while read -r name dir exe; do
            [[ " $* " == *" $name "* ]] || continue
            log="$out/$(basename "$exe").log"
            began=$SECONDS
            if (cd "$dir" && CARGO_MANIFEST_DIR="$dir" "$exe" < /dev/null > "$log" 2>&1); then
                echo "$name: $((SECONDS - began)) s, $(grep '^test result:' "$log" | tail -1)"
            else
                { echo "FAILED: $name ($exe)"; cat "$log"; } | tee -a "$out/failed"
            fi
        done < "$out/programs"
    }
    # The side-by-side jobs, longest first (the order only affects the total time).
    first="every_button measure_loop curves sub_measure three_spots measure_flow close_mic chart_screens"
    names=$(cut -d' ' -f1 "$out/programs" | sort -u)
    rest=""
    for n in $names; do
        [[ "$alone $first " == *" $n "* ]] || rest+=" $n"
    done
    export out
    export -f run
    printf '%s\n' $first $rest \
        | xargs -d '\n' -P {{jobs}} -I NAMES bash -c 'run NAMES'
    run $alone
    if [ -e "$out/failed" ]; then
        grep '^FAILED:' "$out/failed"
        exit 1
    fi
    cargo test --workspace --doc

# Deterministic instruction-count benchmarks (gungraun/Callgrind). Needs valgrind and
# `cargo install --locked gungraun-runner --version 0.20.1`. See docs/performance.md.
bench:
    prlimit --core=1:1 -- nice -n 19 cargo bench -p flatfield-dsp

push: check
    git push origin main && git push github main
