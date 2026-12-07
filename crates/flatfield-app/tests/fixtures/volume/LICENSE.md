# Volume-proof music fixtures

Three-second excerpts used only as test signals by `tests/volume_proof.rs`.
Each was cut, resampled to 48 kHz and written as 16-bit stereo WAV with ffmpeg
from the Wikimedia Commons file named below (fetched 2026-12-07).

| File | Source (Wikimedia Commons) | Excerpt | Licence |
|---|---|---|---|
| `music_komiku_good_bass.wav` | `File:Komiku - 06 - A good bass for gambling.ogg` by Komiku (Free Music Archive, album *It's time for adventure vol. 3*) | 30.0–33.0 s | CC0 1.0 Public Domain Dedication |
| `music_bauchamp_booty_bass.wav` | `File:Bauchamp - 125 booty bass.ogg` by Bauchamp (Free Music Archive, *Loop Mania Sampler Pack*) | 0.2–3.2 s | CC0 1.0 Public Domain Dedication |
| `music_grieg_mountain_king.wav` | `File:Musopen - In the Hall Of The Mountain King.ogg`, Edvard Grieg, performed by the Musopen Symphony Orchestra | 110.0–113.0 s | Public domain (composition and Musopen recording) |

CC0: https://creativecommons.org/publicdomain/zero/1.0/

The `*.json` presets in this folder are synthetic EasyEffects presets written
for the proof's own sanity tests (no licence restrictions; part of this repo).
