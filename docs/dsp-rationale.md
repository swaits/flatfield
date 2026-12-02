# DSP rationale

These notes explain the engineering defaults in the specification. They are not claims that one processing choice is optimal for every loudspeaker or room. The implementation is original Flatfield code based on the published signal-processing and psychoacoustic literature listed below, not on source code from existing measurement or correction products.

## Exponential sine sweep

An exponential sine sweep spends equal time per octave rather than per hertz, which matches the logarithmic frequency scale used for loudspeaker measurements. It also separates the linear response from harmonic distortion after deconvolution, instead of hiding both in one recording. Fade-in and fade-out reduce endpoint discontinuities, while the scenario-specific band limits avoid exciting small drivers and tweeters outside a useful range [1, 2].

## Inverse-filter deconvolution and harmonic separation

Deconvolution with the time-reversed, amplitude-compensated exponential sweep removes the stimulus from the recording and estimates the linear impulse response. The amplitude compensation accounts for the sweep's frequency-dependent energy; FFT convolution makes the operation practical for long captures. With an exponential sweep, harmonic responses map to distinct time offsets, so the harmonic impulse responses can be windowed separately for distortion-versus-frequency estimates [1, 2]. Flatfield's default inverse filter is the regularized frequency-domain form described next; the classic time-domain form remains available as an alternative.

## Regularized frequency-domain inverse

The time-domain inverse is an approximation: its exponential envelope matches the inverse spectrum inside the band, but near the band edges it leaves ripple, and holding that ripple below ±0.1 dB requires sweeping from roughly two octaves below the lowest frequency of interest, which a 50 Hz sweep cannot do. The default deconvolution therefore divides by the sweep's measured spectrum instead, tapered by a band target that is unity across the swept band and falls with a raised-cosine roll-off in log frequency over one octave below and a quarter octave above it [9]. Dividing by the actual spectrum removes the fade-in and band-edge ripple exactly, so the response is flat down to the sweep's low limit, and the inverse keeps the time-reversed sweep's phase, so harmonic responses still separate at their usual offsets. In band the regularization is held at −30 dB of the sweep's nominal power rather than zero, because exact division would also invert the sweep's fine in-band ripple and leave faint copies of each harmonic response inside its neighbours' windows; outside the band the regularization grows to the nominal band-edge power, capping the inverse's gain so noise and distortion products are never amplified into those windows.

## Onset-based timing and separate device clocks

The largest impulse-response peak is not necessarily the first arrival: crossover behavior, driver construction, and room energy can move it later. A threshold relative to the peak finds the initial onset more consistently, and interpolation reduces sample-quantization error in distance and delay estimates. A fixed acoustic timing reference handles playback latency and inter-channel arrival differences without assuming that a USB microphone and playback DAC share a clock; measured drift determines whether resampling is needed before phase-sensitive work [3, 5].

## Acoustic timing reference

Every capture opens and closes with a 10 ms chirp sweeping 2–16 kHz, played from a fixed reference channel while the measurement sweep plays from the channel under test; the band keeps the chirp clear of the sweep's low-frequency energy and of the roll-off of small tweeters. Each reference's arrival is detected by matched filtering the capture against the known chirp, with the correlation peak interpolated band-limited to a fraction of a sample [12]. Subtracting the reference arrival from the deconvolved onset cancels the OS latency, which is unknown but constant within one capture, and leaves the measured channel's acoustic delay relative to the reference channel; because every channel is measured against the same reference, the reference's own delay and any matched-filter bias cancel as well. The inter-channel delay is therefore simply the difference of two channels' onset times.

## Clock-drift estimation and correction

The two references travel the same acoustic path and are played a known number of playback samples apart, so the ratio of their measured spacing to the planned spacing estimates how much faster or slower the capture clock ran than the playback clock. The estimate belongs to one capture rather than to the session, because OS latency differs between captures, and the several-second spacing resolves it to a few hundredths of a part per million. When the estimated drift exceeds 10 ppm the capture is resampled onto the playback clock before deconvolution; below that threshold the drift accumulated over one capture is small enough to leave uncorrected.

## Windowed-sinc resampling

Fractional delays and rate changes use a windowed-sinc kernel with 64 taps per side and a Kaiser window of β = 12, which keeps interpolation band-limited so timing estimates and resampled captures are not colored [10, 11]. The Kaiser window is tabulated once and reused, so the kernel is cheap enough to apply over whole captures. The same kernel serves both directions of drift handling: the simulator stretches a capture to imitate a fast microphone clock, and the timing pipeline applies the inverse mapping to put a drifted capture back on the playback clock. It also refines the matched-filter peak, which is what makes reference arrivals fractional rather than quantized to whole samples.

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

## Level setting with periodic pink noise

The level step plays a single continuous loop of pink noise (power per hertz proportional to 1/f, fixed random phases, band-limited to roughly 35 Hz to 20 kHz) and reads the microphone with overlapping FFT frames. The loop is exactly one analysis-FFT long, so it is periodic over the frame: the Hann-windowed frames see no leakage from the signal itself, the wrap from the last sample to the first is as smooth as any other step (no click, no gap), and every frame carries energy in every octave band at once. That is what allows about ten readings per second with no dead time between per-band tones. Band powers are summed from the FFT bins, smoothed with a short exponential average, and expressed as the level a full-level sine would reach in that band, because that is what the sweep in Measure delivers; room noise is subtracted before and added back after that scaling so the noise floor keeps its true meaning. Pink noise has equal energy per octave, which suits octave-band reading (octave bands as in ISO 266 preferred frequencies).

## Repeated sweeps and the per-frequency median

Each channel is swept three times at every spot, and the three results are combined so that a noise during one sweep (a door, a dog, a cough) cannot spoil the measurement. Three steps:

- **Spotting a spoiled sweep.** With an exponential sweep, a short broadband noise in the recording does not stay short after deconvolution: each of its frequencies lands at a different time offset, so it spreads across the deconvolved result, including the parts of the linear impulse response that should be silent [1, 2]. Each sweep is scored by the mean power in two such parts, the lead-in from the start of the window to 50 ms before the onset, and the last quarter of the window, after the decay; both lie clear of the harmonic responses, which arrive several hundred milliseconds before the linear one. A sweep is left out when its score is more than 6 dB above the lower median of the other sweeps' scores. 6 dB is far above the run-to-run spread of stationary room noise (under 0.5 dB in the synthetic harness), and above the 4.8 dB at which adding a noisier sweep to a plain average of two starts to make the average worse (noise powers P and 3P average to P). A left-out sweep is measured again automatically, up to three extra sweeps per channel, so the median is never taken over two or more spoiled sweeps.
- **Alignment.** Every kept sweep is shifted, by a phase rotation in the frequency domain (exact to a fraction of a sample), so that its onset sits at the median onset of the kept sweeps.
- **Per-frequency median.** At every frequency bin the sweeps are ordered by magnitude and the middle one is taken, complex value and all: the magnitude is the median, and the phase comes from the sweep that holds it. A complex median has no single natural definition (the median of real and imaginary parts separately depends on the rotation of the axes), so the magnitude, which the correction is built from, decides. One sweep that is far off at some frequencies, for a reason the noise score missed, cannot move the result there [13]. With two sweeps the bin is their coherent mean; with one, that sweep.

The median buys robustness at a cost in noise. In the synthetic harness (noise only, three sweeps) it lowers the noise by 0.7 dB in the complex response and 1.6 dB in magnitude-error power relative to one sweep, while a coherent mean of three would lower it by about 4.8 dB and the mean of two lowers it by 3.0 dB. The median's lower efficiency for Gaussian noise is the textbook trade for its resistance to outliers [13]. With a bark in one of three sweeps the combined magnitude stays within 0.02 dB of the true response from 100 Hz to 16 kHz, where a plain average of the three is off by 2.2 dB.

## References

1. Angelo Farina, “Simultaneous Measurement of Impulse Response and Distortion with a Swept-Sine Technique,” *108th Audio Engineering Society Convention*, 2000.
2. Swen Müller and Paulo Massarani, “Transfer-Function Measurement with Sweeps,” *Journal of the Audio Engineering Society*, 49(6), 2001.
3. Alan V. Oppenheim and Ronald W. Schafer, *Discrete-Time Signal Processing*, 3rd edition, Pearson, 2010 (published August 2009, © 2010).
4. Dennis Gabor, “Theory of Communication. Part 1: The Analysis of Information,” *Journal of the Institution of Electrical Engineers – Part III: Radio and Communication Engineering*, 93(26), pp. 429–441, 1946. doi:10.1049/ji-3-2.1946.0074.
5. Floyd E. Toole, *Sound Reproduction: The Acoustics and Psychoacoustics of Loudspeakers and Rooms*, 3rd edition, Routledge, 2018 (© 2018; paperback released August 2017).
6. P. D. Hatziantoniou and J. N. Mourjopoulos, “Generalized Fractional-Octave Smoothing of Audio and Acoustic Responses,” *Journal of the Audio Engineering Society*, 48(4), 2000.
7. Jens Blauert and Peter Laws, “Group Delay Distortions in Electroacoustical Systems,” *Journal of the Acoustical Society of America*, 63(5), 1978.
8. Todd Welti and Allan Devantier, “Low-Frequency Optimization Using Multiple Subwoofers,” *Journal of the Audio Engineering Society*, 54(5), 2006.
9. O. Kirkeby and P. A. Nelson, "Digital Filter Design for Inversion Problems in Sound Reproduction," J. Audio Eng. Soc. 47(7/8), 1999.
10. J. F. Kaiser, "Nonrecursive Digital Filter Design Using the I0-sinh Window Function," Proc. IEEE ISCAS, 1974.
11. J. O. Smith and P. Gossett, "A Flexible Sampling-Rate Conversion Method," Proc. IEEE ICASSP, 1984.
12. G. L. Turin, "An Introduction to Matched Filters," IRE Trans. Information Theory, 1960.
13. Peter J. Huber, *Robust Statistics*, Wiley, 1981.
