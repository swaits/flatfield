check:
    cargo fmt --all --check
    cargo clippy --locked --workspace --all-targets -- -D warnings
    "{{just_executable()}}" test
    cargo deny check

# Cargo runs test programs one after another, and many slow ones keep only 1-3 cores
# busy, so they run side by side here. Afterwards, one at a time: programs that assert
# time limits or look at this machine's sound server, and the two that record from real
# audio engines (under a loaded machine their recordings drop out and they fail).
# Every test `cargo test --workspace` runs, test programs side by side.
# Missing audio engines print SKIP locally. FLATFIELD_REQUIRE_ENGINES=1 makes them
# failures, as in CI and just push. Set CAMILLADSP_BIN if CamillaDSP isn't on PATH.
test jobs="4":
    #!/usr/bin/env bash
    set -euo pipefail
    out=$(mktemp -d)
    trap 'rm -rf "$out"' EXIT
    cargo test --locked --workspace --no-run --message-format=json-render-diagnostics > "$out/build.json"
    # Every folder a test makes goes with this one, also when a test fails or is killed.
    mkdir "$out/t"
    export TMPDIR="$out/t"
    # One line per test program: name, package folder, program.
    jq -r 'select(.reason == "compiler-artifact" and .profile.test and .executable != null)
        | [.target.name, (.manifest_path | rtrimstr("/Cargo.toml")), .executable] | @tsv' \
        "$out/build.json" > "$out/programs"
    test -s "$out/programs" || { echo "no test programs found"; exit 1; }
    alone=" flatfield_app flatfield flatfield_audio pipewire_real pw_orphan rtkit_limit spot_timing frame_cost pipewire_devices real_device "
    # The 100 ms Stop check and live recordings also need their own test thread.
    serial=" measure_flow export_qc export_conv "
    # A program stuck for 40 minutes (the longest takes 10) fails instead of holding up the
    # rest for ever. Macs have no `timeout`.
    limit=""
    ! command -v timeout > /dev/null || limit="timeout -k 10 40m"
    # Run the named programs one after another, each as cargo would (in its package folder).
    run() {
        local name dir exe began log
        while IFS=$'\t' read -r name dir exe; do
            [[ " $1 " == *" $name "* ]] || continue
            log="$out/$(basename "$exe").log"
            began=$SECONDS
            # pw_orphan prints its skips through libtest. Surface them along with the export engines.
            if (cd "$dir" && CARGO_MANIFEST_DIR="$dir" $limit "$exe" --show-output < /dev/null > "$log" 2>&1) &&
                ! { [[ "${FLATFIELD_REQUIRE_ENGINES:-0}" == 1 ]] && grep -q '^SKIPPED:' "$log"; }; then
                grep -oE 'SKIP(PED)?:? .+' "$log" || true
                echo "$name: $((SECONDS - began)) s, $(grep '^test result:' "$log" | tail -1)"
            else
                { echo "FAILED: $name ($exe)"; cat "$log"; } | tee -a "$out/failed"
            fi
        done < "$out/programs"
    }
    # The side-by-side jobs, longest first (the order only affects the total time).
    first=(close_mic volume_proof workflow measurement chart_screens owner_session)
    rest=()
    while read -r n; do
        [[ "$alone $serial ${first[*]} " == *" $n "* ]] || rest+=("$n")
    done < <(cut -f1 "$out/programs" | sort -u)
    export out limit
    export -f run
    # Each harness defaults to all CPUs. Share them among simultaneous programs.
    jobs={{jobs}}
    cpus=$(getconf _NPROCESSORS_ONLN)
    threads=$((jobs > 0 ? (cpus + jobs - 1) / jobs : 1))
    printf '%s\0' "${first[@]}" "${rest[@]}" \
        | RUST_TEST_THREADS="${RUST_TEST_THREADS:-$threads}" xargs -0 -P "$jobs" -n1 bash -c 'run "$1"' _
    run "$alone"
    RUST_TEST_THREADS=1 run "$serial"
    if [ -e "$out/failed" ]; then
        grep '^FAILED:' "$out/failed"
        exit 1
    fi
    cargo test --locked --workspace --doc

# Deterministic instruction-count benchmarks (gungraun/Callgrind). Needs valgrind and
# `cargo install --locked gungraun-runner --version 0.20.1`. See docs/performance.md.
bench:
    prlimit --core=1:1 -- nice -n 19 cargo bench -p flatfield-dsp

push:
    FLATFIELD_REQUIRE_ENGINES=1 "{{just_executable()}}" check
    git push origin main && git push github main

release version *flags:
    python3 packaging/release.py release {{quote(version)}} {{flags}}

publish version:
    python3 packaging/release.py publish {{quote(version)}}

# Listen on a private sound server: how fast Stop is, and 60 s without a gap (about 3 minutes).
listen-real:
    #!/usr/bin/env bash
    set -euo pipefail
    bin=$(cargo test -p flatfield-audio --test listen_pipewire --no-run --message-format=json | jq -r 'select(.target.name? == "listen_pipewire") | .executable // empty' | tail -1)
    for t in listen_stop_under_100ms_idle_and_loaded listen_60s_uninterrupted_idle_and_loaded; do
        crates/flatfield-audio/tests/private-pipewire.sh "$PWD/${bin#"$PWD"/}" "$t"
    done
