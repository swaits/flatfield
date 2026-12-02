# Share compiled crates across worktrees when sccache is installed (no-op otherwise);
# sccache needs incremental compilation off.
export RUSTC_WRAPPER := env_var_or_default("RUSTC_WRAPPER", `command -v sccache || true`)
export CARGO_INCREMENTAL := env_var_or_default("CARGO_INCREMENTAL", "0")

# Builds and tests run on idle CPU time only (Linux SCHED_IDLE), so they can never starve
# the audio server: measured 2026-12-02, builds at `nice` caused 5 output dropouts in 30 s
# of the level loop; paused builds gave 0; SCHED_IDLE builds gave 0-1 (docs/performance.md).
idle := `command -v chrt >/dev/null 2>&1 && echo "chrt --idle 0" || true`

check:
    {{idle}} sh -c 'cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace && cargo deny check'

# Deterministic instruction-count benchmarks (gungraun/Callgrind). Needs valgrind and
# `cargo install --locked gungraun-runner --version 0.20.1`. See docs/performance.md.
bench:
    prlimit --core=1:1 -- nice -n 19 cargo bench -p flatfield-dsp

push: check
    git push origin main && git push github main
