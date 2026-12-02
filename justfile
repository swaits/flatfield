# Share compiled crates across worktrees when sccache is installed (no-op otherwise);
# sccache needs incremental compilation off.
export RUSTC_WRAPPER := env_var_or_default("RUSTC_WRAPPER", `command -v sccache || true`)
export CARGO_INCREMENTAL := env_var_or_default("CARGO_INCREMENTAL", "0")

check:
    cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace && cargo deny check

# Deterministic instruction-count benchmarks (gungraun/Callgrind). Needs valgrind and
# `cargo install --locked gungraun-runner --version 0.20.1`. See docs/performance.md.
bench:
    prlimit --core=1:1 -- nice -n 19 cargo bench -p flatfield-dsp

push: check
    git push origin main && git push github main
