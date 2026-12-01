check:
    cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace && cargo deny check

# Deterministic instruction-count benchmarks (gungraun/Callgrind). Needs valgrind and
# `cargo install --locked gungraun-runner --version 0.20.1`. See docs/performance.md.
bench:
    prlimit --core=1:1 -- nice -n 19 cargo bench -p flatfield-dsp

push: check
    git push origin main && git push github main
