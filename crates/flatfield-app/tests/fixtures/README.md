# Synthetic microphone and legacy session fixtures

`python crates/flatfield-app/tests/fixtures/generate.py` writes the calibration,
quiet-room WAV, and schema-1 session. The generator uses NumPy, SciPy and the
`flac` command to synthesize every sample.

The quiet-room WAV uses a fixed seed and rounded third-octave band powers.
The session uses artificial speaker responses, a 50 Hz sweep start, two measured
spots, and a noisy take followed by a retake. It preserves the old ZIP layout
and 24-bit mono FLACs. The calibration serial is fictional.

Run these commands from the workspace root after changing the legacy
session or intentionally changing the analysis. They regenerate the sampled
correction and the per-spot response curves.

```sh
FLATFIELD_REWRITE_EXPECTED=1 prlimit --core=1:1 -- cargo test -p flatfield-app --test measurement old_session_opens_and_solves_like_before
prlimit --core=1:1 -- cargo test -p flatfield-app --test export_qc -- --ignored regenerate_fixture
```
