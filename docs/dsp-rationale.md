# DSP rationale

These notes explain the engineering defaults in the specification. They are not claims that one processing choice is optimal for every loudspeaker or room. The implementation is original Flatfield code based on the published signal-processing and psychoacoustic literature listed below, not on source code from existing measurement or correction products.

## Exponential sine sweep

An exponential sine sweep spends equal time per octave rather than per hertz, which matches the logarithmic frequency scale used for loudspeaker measurements. It also separates the linear response from harmonic distortion after deconvolution, instead of hiding both in one recording. Fade-in and fade-out reduce endpoint discontinuities, while the scenario-specific band limits avoid exciting small drivers and tweeters outside a useful range [1, 2].

## Inverse-filter deconvolution and harmonic separation

Deconvolution with the time-reversed, amplitude-compensated exponential sweep removes the stimulus from the recording and estimates the linear impulse response. The amplitude compensation accounts for the sweep's frequency-dependent energy; FFT convolution makes the operation practical for long captures. With an exponential sweep, harmonic responses map to distinct time offsets, so the harmonic impulse responses can be windowed separately for distortion-versus-frequency estimates [1, 2].

## Onset-based timing and separate device clocks

The largest impulse-response peak is not necessarily the first arrival: crossover behavior, driver construction, and room energy can move it later. A threshold relative to the peak finds the initial onset more consistently, and interpolation reduces sample-quantization error in distance and delay estimates. A fixed acoustic timing reference handles playback latency and inter-channel arrival differences without assuming that a USB microphone and playback DAC share a clock; measured drift determines whether resampling is needed before phase-sensitive work [3, 5].

## Frequency-dependent windowing

A fixed short window removes reflections at low frequencies only by also removing the frequency resolution needed to measure them, while a fixed long window includes unwanted late room energy at high frequencies. FDW instead holds the retained time approximately constant in cycles: about 15 cycles for rooms and 6 cycles for nearfield measurements, with a short pre-reference taper and a longer post-reference taper. Below the estimated Schroeder region, a fixed long window deliberately retains steady-state modal behavior because that is what bass correction must address; the time–frequency tradeoff is fundamental, so these defaults are compromises rather than universal constants [4, 5].

## Spatial power averaging and variance de-weighting

A correction should improve the listening area, not optimize one microphone position at the expense of its neighbors. After level normalization, averaging power across positions estimates the common magnitude response without allowing unrelated phase at different positions to cancel the result. Per-frequency variance identifies nulls and local reflection features that move from seat to seat, so those regions receive little optimizer weight instead of being treated as reliable loudspeaker errors [5, 8].

## Variable psychoacoustic smoothing

Fractional-octave smoothing is performed on power and only then converted to dB for display or optimization; averaging dB would give deep nulls disproportionate influence. Fine resolution in the bass preserves modal detail, while broader high-frequency smoothing suppresses measurement detail that is unstable with position and unlikely to justify narrow equalization. Flatfield's optimizer view transitions geometrically from 1/48 octave at and below 100 Hz to 1/6 octave at and above 10 kHz, using a smoothstep curve in log2 frequency to avoid abrupt bandwidth changes [5, 6].

## Minimum-phase base from the real cepstrum

For a desired magnitude correction, a minimum-phase realization supplies the smallest phase change consistent with that magnitude under the minimum-phase model. The real cepstrum provides a standard homomorphic construction: take the regularized log magnitude, transform to the cepstral domain, apply the causal minimum-phase lifter, and reconstruct phase. This is a base for the correction filter, not an assertion that the complete measured room is minimum phase; position-stable excess phase is handled separately [3, 5].

## No null-filling, bounded boost, and natural LF cutoff

A narrow acoustic null can result from destructive interference, so adding electrical gain may raise both direct and reflected sound without removing the cancellation. High spatial variance is therefore a reason to de-weight a dip, and boost is capped at 6 dB nearfield and 3 dB in rooms to limit headroom loss and driver stress. Below the loudspeaker's natural −6 dB cutoff the target follows its roll-off rather than demanding output the system cannot efficiently produce, and measured high distortion independently blocks boost [5].

## Clip-safe preamp and mostly-cut targets

Positive equalizer gain consumes digital headroom even when the average response looks reasonable. Anchoring the target to the measured mid-band makes cuts do most of the work, and the exported preamp then subtracts the largest positive gain of the complete correction plus a 0.5 dB margin. This provides static headroom for the correction as actually combined, including when several filters overlap, rather than treating each filter independently [3].

## Position-stable excess phase, latency, and pre-ringing

Minimum-phase equalization addresses the timing behavior tied to magnitude errors, but not an independent excess-phase error such as a crossover misalignment. Flatfield corrects only bands whose timing is consistent across measurement positions; reflection-driven timing is not inverted because it changes with location and cannot be repaired everywhere at once. Zero-latency exports stop at minimum phase, while larger budgets permit more correction, and time–frequency limits restrain pre-ringing because audibility depends on both frequency and duration rather than magnitude response alone [3, 5, 7].

## Multiple-subwoofer optimization

At low frequencies, room modes create large seat-to-seat level differences that a single-seat equalizer cannot solve. Independently adjusted subwoofers provide additional degrees of freedom: joint gain, delay, polarity, and equalization choices can reduce spatial variance before a shared equalizer shapes the combined response. Optimizing both the average response and its variation across seats follows the published multi-subwoofer approach and is preferable to equalizing each sub independently without considering their acoustic sum [5, 8].

## References

1. Angelo Farina, “Simultaneous Measurement of Impulse Response and Distortion with a Swept-Sine Technique,” *108th Audio Engineering Society Convention*, 2000.
2. Swen Müller and Paulo Massarani, “Transfer-Function Measurement with Sweeps,” *Journal of the Audio Engineering Society*, 49(6), 2001.
3. Alan V. Oppenheim and Ronald W. Schafer, *Discrete-Time Signal Processing*, 3rd edition, Pearson, 2010 (published August 2009, © 2010).
4. Dennis Gabor, “Theory of Communication. Part 1: The Analysis of Information,” *Journal of the Institution of Electrical Engineers – Part III: Radio and Communication Engineering*, 93(26), pp. 429–441, 1946. doi:10.1049/ji-3-2.1946.0074.
5. Floyd E. Toole, *Sound Reproduction: The Acoustics and Psychoacoustics of Loudspeakers and Rooms*, 3rd edition, Routledge, 2018 (© 2018; paperback released August 2017).
6. P. D. Hatziantoniou and J. N. Mourjopoulos, “Generalized Fractional-Octave Smoothing of Audio and Acoustic Responses,” *Journal of the Audio Engineering Society*, 48(4), 2000.
7. Jens Blauert and Peter Laws, “Group Delay Distortions in Electroacoustical Systems,” *Journal of the Acoustical Society of America*, 63(5), 1978.
8. Todd Welti and Allan Devantier, “Low-Frequency Optimization Using Multiple Subwoofers,” *Journal of the Audio Engineering Society*, 54(5), 2006.
