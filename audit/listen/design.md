# Listen Design (Budget: <= 1,300 lines net, tests included)

## Architecture
- **Audio playback (`crates/flatfield-audio/src/listen.rs`)**: new file, zero edits to `level.rs`, `measure.rs`, `safety.rs`, or `pipewire.rs`.
  - `ListenControls` (atomics: `corrected`, `pos_frames`, `seek_to`) + `ListenMixer` (runs dry & wet stereo buffers in lockstep, 25 ms equal-sum raised-cosine crossfade `(1-w)*dry + w*wet`, per-channel `SafetyProcessor` 10 ms fade-in / hard peak ceiling / 5 ms stop fade).
  - `Backend::play_listen` (serialized by `Exclusive`, so never overlaps sweeps/Level); implemented in `cpal_backend.rs` (low-latency PipeWire ALSA stream: 256-frame period / 1024-frame buffer, 2 ms stop poll + immediate `pcm.drop()` for <60 ms silence; `pw-dump --monitor` sink watcher stops on dropped sink or volume/mute change; cpal fallback) and `fake.rs`.
- **Preparation & DSP (`crates/flatfield-app/src/listen/mod.rs`)**:
  - `prepare_program` takes `&ReadyToMeasure` (compile-time proof of valid checked level; no sound without it).
  - Applies Export's exact correction (`quantize_correction` with PipeWire/Convolver profile, `with_output_gain`, `high_pass_specs`, `flatfield_dsp::biquad::Cascade::from_specs`/`process`, integer-sample `delay_ms`) at the device's real rate — reuses existing DSP/Export code directly.
  - Loudness match: `flatfield_dsp::lufs::integrated` on both dry and wet before playing; turns only the louder side down (`match_*_db <= 0`). Common attenuation caps peak and integrated loudness to `min(ready.digital_dbfs(), DEFAULT_CEILING_DBFS)` (minus any ear-limit margin), never exceeding full scale or checked level.
- **Built-in sound & song decoder (`crates/flatfield-app/src/listen/audio.rs`)**:
  - Licence-free built-ins: 8 s stereo synthesized music passage + 6 s stereo shaped pink noise (seamless loops).
  - "Choose a song" via `symphonia` 0.5.5 (`mp3`, `pcm`, `wav`, `flac`; pure Rust, no C deps): packet-by-packet downmix (mono/stereo/5.1) + streaming Catmull-Rom resample (8–192 kHz -> device rate), capped at 60 s (~23 MB/side f32) for bounded memory on 2-hour files; damaged/zero-length/silent files return one plain message.
- **Review UI (`crates/flatfield-app/src/listen/panel.rs`)**:
  - Added to Review via one call in `views/chrome/mod.rs::draw_review_screen` (`self.draw_listen_panel(ui, ctx, tokens, compact);`).
  - Source buttons, large "Without correction / With correction" switch (Space toggles), Stop, seekable position bar, level-required notice, and EasyEffects/filter-chain double-correction warning.
  - Stops on Stop/Esc, leaving Review, device disconnect, volume change, sweep start, or app exit (`on_exit`).

## Line Budget Estimate
| File | Est. lines |
|---|---|
| `Cargo.toml` + `crates/flatfield-app/Cargo.toml` (`symphonia`) | 4 |
| `crates/flatfield-audio/src/listen.rs` + `lib`/`backend`/`cpal`/`fake` hooks | 275 |
| `crates/flatfield-app/src/listen/{mod,audio,panel}.rs` | 480 |
| `crates/flatfield-app/src/{app,views/chrome}` wiring | 45 |
| `crates/flatfield-app/tests/listen.rs` + `crates/flatfield-audio/tests/listen_pipewire.rs` | 420 |
| **Total** | **1,224 / 1,300** |

Fits the 1,300-line net budget with 76 lines of headroom.
