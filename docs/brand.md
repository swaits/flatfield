# Flatfield — Brand

## Name

**Flatfield** (one word, capital F only). In code and files it is all lowercase: `flatfield`.

Named after **flat-field correction**: how cameras, scanners and telescopes calibrate a sensor. You measure the sensor against a known, even reference and then correct every pixel so the result is true. Flatfield does the same for speakers: measure against a calibrated mic, then correct so what you hear is true. It also reads plainly as "a flat (even) sound field."

## Positioning

A precise, honest speaker correction tool that anyone can use in ten minutes. It's simple for consumers, and every number holds up for professionals.

- **Tagline:** *Make your speakers tell the truth.*
- **Alternates:** *Measure once. Sound right everywhere.* · *Hear what's really there.*
- **One-liner:** Flatfield measures your speakers with a calibrated mic and builds the correction for whatever EQ you already use: laptop, desk, living room, home theater or car.

## Voice

Calm, plain, confident. Short sentences. Everyday words first, with the technical term second (or in Advanced).

- Do: "Your correction is active and doing what we expected." / "We can't fix this dip with EQ. Here's why, and what will."
- Don't: hype ("studio-grade magic!"), fear, jargon on the main path, or claims the measurement doesn't support.
- Honest by default: when physics limits the result (reflections, a 3-band head unit), say so.

## Visual identity

Uses the UI tokens in `docs/ui-tokens.md`: **graphite** surfaces with a single **amber** accent.

- **Mark:** a rounded square holding a fine grid. Across it runs one curve that starts jagged on the left and becomes a flat, straight amber line on the right. That's "before → after" in one glyph. A simpler variant for 16–32 px sizes is the rounded square with a single horizontal amber line.
- **Wordmark:** "flatfield" in lowercase Inter Semibold, with tight but not cramped letter-spacing. The mark sits to the left of it.
- **Colors:** graphite `#171619`, amber `#F5B52E`, off-white `#F4F2EE`. On light backgrounds the amber is `#B7790F`.
- **App icon:** the mark on graphite, with amber for the flat line and muted gray for the jagged part and the grid. No gradients, glow or 3D, matching the app UI.
- **Never:** waveforms bouncing like a music visualizer, speaker-cone clip art, headphones, rainbow EQ bars.

## Naming conventions

| Thing | Name |
|---|---|
| App / binary | `flatfield` |
| Crates | `flatfield-dsp`, `flatfield-audio`, `flatfield-cal`, `flatfield-export`, `flatfield-session`, `flatfield-app`, `flatfield-cli` |
| Session file | `*.flatfield` (zip container, SPEC §5.5) |
| Config / data dirs | `flatfield` (XDG on Linux, platform equivalents elsewhere) |
| Repos | `github.com/swaits/flatfield`, `git.swaits.com/swaits/flatfield` |
| Export folder default | `~/Flatfield/<session name>/` |

## Availability (checked 2026-12-01)

- crates.io: `flatfield`, `flatfield-dsp`, `flatfield-app` are free.
- GitHub: `swaits/flatfield` is free. The `flatfield` user handle is taken (inactive since 2017).
- Domains (DNS lookup only, not a registrar check): `flatfield.app`, `.audio`, `.dev`, `.io` show no registration; `flatfield.com` is registered.
- No audio product named Flatfield found in a web search. A formal trademark search is still needed before any commercial use.
