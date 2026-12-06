# The in-room reading dropped the first arrival (2026-12-06)

## What was wrong

The in-room reading (`flatfield_dsp::fdw`, frequency-dependent window) faded in over the
10 % of the window before `ref_index`. Every caller passes `ir.t0`, the timing reference:
the cross-correlation peak of a 2–16 kHz chirp played on the same speaker, so it sits on
the impulse's peak. A speaker's first sound arrives before its peak. At 2.8 kHz the
6-cycle window is 2.14 ms and its fade-in 0.21 ms, so a first arrival 0.14–0.22 ms early
was nearly removed and the later arrivals cancelled into a false null.

The room-free reading (`gate`) starts 0.5 ms before the onset and kept it, which is why
the two disagreed on the laptop.

## Measured on the owner's session (`2026-12-06 06-28 Laptop`, combined IR per spot)

Times relative to `ir.t0`. Levels are absolute dB at 2.8 kHz (no smoothing); "band min"
is the deepest point in 2.3–3.2 kHz. 6 cycles is the setting every in-room curve uses
(`FdwParams::nearfield`).

| spot | speaker | onset ms | peak ms | in-room old | in-room new | room-free | band min old / new / room-free |
|---|---|---|---|---|---|---|---|
| 1 | Left | −0.206 | −0.060 | −36.3 | −34.9 | −33.9 | −47.3 / −35.2 / −35.7 |
| 1 | Right | −0.136 | −0.091 | −35.8 | −30.5 | −29.0 | −43.3 / −33.5 / −33.6 |
| 1 | Together | −0.156 | +0.163 | −31.0 | −37.1 | −36.0 | −31.0 / −41.2 / −49.9 |
| 2 | Left | −0.138 | +0.003 | −39.3 | −33.0 | −33.1 | −41.9 / −34.8 / −34.4 |
| 2 | Right | −0.144 | +0.000 | −36.1 | −30.4 | −30.0 | −36.4 / −30.9 / −32.4 |
| 2 | Together | −0.223 | +0.087 | −30.1 | −41.7 | −36.4 | −32.1 / −46.0 / −49.2 |
| 3 | Left | −0.208 | −0.061 | −39.9 | −32.8 | −32.2 | −62.0 / −34.4 / −35.6 |
| 3 | Right | −0.156 | −0.109 | −39.8 | −30.4 | −29.3 | −47.8 / −34.9 / −36.2 |
| 3 | Together | −0.157 | −0.015 | −35.5 | −25.7 | −24.5 | −37.3 / −28.4 / −29.2 |

- Confirmed: in every IR the onset (−12 dB, `onset::onset_index`) is 0.14–0.22 ms before
  `t0`, and `t0` is within 0.11 ms of the peak for each single speaker.
- Old: in-room 2.4–10.6 dB below room-free at 2.8 kHz for single speakers; band minima up
  to 26 dB deeper (−62.0 vs −35.6).
- New: single speakers within −1.5 to +0.1 dB of room-free at 2.8 kHz; band minima at most
  0.4 dB deeper than room-free (spot 2 Left). "Together" plays both speakers, whose
  arrivals differ, so the two readings differ for real there.

## Fix

The fade-in now ends at the first arrival: the onset (`onset::onset_index_bridged`, the
same reference the gate starts from) of the sound within 1 ms of `ref_index`, never later
than it. The weight is one from there through `ref_index`, and the decay is unchanged.
With no sound leading the reference the window is exactly the old one. Phase stays
referenced to `ref_index`. One function changed (`fdw_response_with_params`), so every
in-room reading (Measure's curves, Review, export, the target's `position_db`) gets it.

`window_energy` (noise through the window) does not know the IR, so it leaves out the
unit-weight lead: on the owner's IRs 7–11 samples, about +1 dB of window energy at
2.8 kHz and less below; the too-quiet marking is that much optimistic at the top.

## Test

`crates/flatfield-dsp/tests/first_arrival.rs`: a first arrival (0.5) 0.25 ms before the
peak (1.0, at `t0`) and a bounce (0.9) half a period of 2.8 kHz after the peak. Old code:
in-room −18.49 dB vs anechoic truth −6.40 dB (fails). New: −6.43 dB (6 cycles), −6.41 dB
(15 cycles); deepest reading below the truth in 2.3–3.2 kHz 0.12 dB.

## What it changes in a correction (not laptop)

Review's solve on the in-room curves, old vs new code, correction response on the 48/oct
grid:

| setup | channel | largest change | where | old → new |
|---|---|---|---|---|
| synthetic stereo pair (2-way, tweeter 0.2 ms ahead of the peak, desk and wall bounces, 3 spots) | Left | 2.44 dB | 2.27 kHz | −4.49 → −6.92 |
| same | Right | 2.43 dB | 2.27 kHz | −4.56 → −6.99 |
| owner's session read in-room (as a desktop would be) | Left | 2.98 dB | 2.58 kHz | −3.49 → −0.50 |
| same | Right | 2.14 dB | 2.62 kHz | −4.69 → −2.55 |

Overall level moved by at most 0.44 dB (median of the difference). Every change of more
than 1 dB is in 1.8–4 kHz, the band where a 0.1–0.25 ms lead turns into a false null.
