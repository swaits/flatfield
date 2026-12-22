//! Flatfield CLI: headless measure/analyze/export for scripting, CI and debugging.
//! Binary: `flatfield-cli`.

use flatfield_dsp::deconv::{FullIr, harmonic_irs, thd_vs_freq};
use flatfield_dsp::onset::{DEFAULT_THRESHOLD_DB, arrival_s};
use flatfield_dsp::response::{band_level_db, db, log_grid, response};
use flatfield_dsp::sim::{Nonlinearity, Rng, SimRig, SimSystem};
use flatfield_dsp::sweep::{Sweep, SweepParams};
use flatfield_dsp::timing::{self, RefParams, StimulusPlan, TimingConfig};
use std::process::ExitCode;

mod audio_cmds;

const USAGE: &str = audio_cmds::USAGE;

#[derive(Clone, Copy, Debug, PartialEq)]
enum SweepKind {
    Laptop,
    Room,
}

struct SimArgs {
    seed: u64,
    snr_db: f64,
    drift_ppm: f64,
    channels: usize,
    sweep: SweepKind,
}

fn parse_sim_args(args: &[String]) -> Result<SimArgs, String> {
    let mut out = SimArgs {
        seed: 1,
        snr_db: 60.0,
        drift_ppm: 0.0,
        channels: 1,
        sweep: SweepKind::Laptop,
    };
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let val = it.next().ok_or_else(|| format!("{flag} needs a value"))?;
        let bad = || format!("bad value for {flag}: {val}");
        match flag.as_str() {
            "--seed" => out.seed = val.parse().map_err(|_| bad())?,
            "--snr-db" => out.snr_db = val.parse().map_err(|_| bad())?,
            "--drift-ppm" => out.drift_ppm = val.parse().map_err(|_| bad())?,
            "--channels" => {
                out.channels = match val.as_str() {
                    "1" => 1,
                    "2" => 2,
                    _ => return Err(bad()),
                }
            }
            "--sweep" => {
                out.sweep = match val.as_str() {
                    "laptop" => SweepKind::Laptop,
                    "room" => SweepKind::Room,
                    _ => return Err(bad()),
                }
            }
            _ => return Err(format!("unknown option {flag}")),
        }
    }
    Ok(out)
}

/// Acoustic delays of the simulated channels (channel 0 also plays the timing reference).
const CHANNEL_DELAY_S: [f64; 2] = [4.0123e-3, 6.7891e-3];
const C2: f64 = 0.02;

fn channel_system(fs: f64, ch: usize) -> SimSystem {
    let mut s = SimSystem::laptop(fs);
    s.latency_s = CHANNEL_DELAY_S[ch];
    s.gain = [0.5, 0.4][ch];
    s.nonlinearity = Some(Nonlinearity { c2: C2, c3: 0.0 });
    s
}

fn simulate(a: &SimArgs) -> Result<(), String> {
    let fs = 48_000.0;
    let params = match a.sweep {
        SweepKind::Laptop => SweepParams::laptop(fs),
        SweepKind::Room => SweepParams::room(fs),
    };
    let sweep = Sweep::new(params);
    let r = RefParams::default_at(fs);
    let reference = r.signal();
    let cfg = TimingConfig::default();
    let mut rng = Rng::new(a.seed);
    let rig_base = SimRig {
        channels: (0..a.channels).map(|c| channel_system(fs, c)).collect(),
        os_latency_s: 0.0,
        drift_ppm: a.drift_ppm,
        snr_db: Some(a.snr_db),
        seed: a.seed,
    };

    println!(
        "flatfield-cli simulate: laptop-ish speaker + desk/room, {} sweep {}–{} Hz, 2^18 samples @ 48 kHz",
        match a.sweep {
            SweepKind::Laptop => "laptop",
            SweepKind::Room => "room",
        },
        params.f1,
        params.f2
    );
    println!(
        "  seed {}, SNR {} dB, drift {} ppm, {} channel(s), timing reference on channel 0, \
         OS latency random per capture",
        a.seed, a.snr_db, a.drift_ppm, a.channels
    );

    let mut taus = Vec::new();
    for (ch, &true_delay) in CHANNEL_DELAY_S.iter().enumerate().take(a.channels) {
        let plan = StimulusPlan::new(a.channels, 0, ch, &sweep, &r, 1.5);
        let mut rig = rig_base.clone();
        rig.os_latency_s = 0.010 + 0.29 * rng.uniform();
        rig.seed = rng.next_u64();
        let capture = rig.run(&plan.render(&sweep, &reference), (0.4 * fs) as usize);
        let m = timing::analyze(&capture, &plan, &sweep, &reference, &cfg)
            .map_err(|e| format!("channel {ch}: {e}"))?;
        let sys = &rig.channels[ch];

        let f_lo = (params.f1 * 1.2).max(20.0);
        let grid = log_grid(f_lo, 20_000.0, 48);
        let got = response(&m.ir.samples, fs, m.ir.t0, &grid);
        let (mut max_err, mut at, mut sq) = (0.0f64, 0.0, 0.0);
        for (&f, &g) in grid.iter().zip(&got) {
            let e = db(g) - db(sys.true_response(f));
            sq += e * e;
            if e.abs() > max_err.abs() {
                max_err = e;
                at = f;
            }
        }
        let rms_err = (sq / grid.len() as f64).sqrt();
        let tau = arrival_s(&m.ir.samples, fs, m.ir.t0, DEFAULT_THRESHOLD_DB);
        taus.push(tau);
        let level = band_level_db(&m.ir.samples, fs, 500.0, 2_000.0);
        let fine: Vec<f64> = (0..=1500).map(|i| 500.0 + i as f64).collect();
        let true_level = 10.0
            * (fine
                .iter()
                .map(|&f| sys.true_response(f).norm_sqr())
                .sum::<f64>()
                / fine.len() as f64)
                .log10();
        // Harmonic windows sit relative to the deconvolution's zero; move it to the
        // reference-derived arrival so OS latency does not push them out of the window.
        let shifted = FullIr {
            zero_index: m.full.zero_index + (m.latency_s * fs).round() as usize,
            ..m.full.clone()
        };
        let harms = harmonic_irs(&shifted, &sweep, 5, 256);
        let thd = &thd_vs_freq(&m.ir, &harms, &sweep, &[1_000.0])[0];
        let h = |f| sys.true_response(f).norm();
        let expect_h2 = C2 * params.amplitude / 2.0 * h(2_000.0) / h(1_000.0);

        println!();
        println!(
            "  channel {ch}  (OS latency {:.3} ms, recovered latency + ref path {:.3} ms)",
            rig.os_latency_s * 1e3,
            m.latency_s * 1e3
        );
        println!("  {:<38} {:>12} {:>12}", "quantity", "recovered", "true");
        println!(
            "  {:<38} {:>12.4} {:>12.4}",
            "drift estimate (ppm)", m.drift_ppm, a.drift_ppm
        );
        println!(
            "  {:<38} {:>12} {:>12}",
            "  resampled to remove drift",
            if m.drift_corrected { "yes" } else { "no" },
            ""
        );
        println!(
            "  {:<38} {:>12.4} {:>12}",
            format!("max mag error {f_lo:.0} Hz–20 kHz (dB)"),
            max_err,
            "0"
        );
        println!("  {:<38} {:>12.1} {:>12}", "  at frequency (Hz)", at, "");
        println!(
            "  {:<38} {:>12.4} {:>12}",
            format!("RMS mag error {f_lo:.0} Hz–20 kHz (dB)"),
            rms_err,
            "0"
        );
        println!(
            "  {:<38} {:>12.4} {:>12.4}",
            "delay vs ref channel (ms)",
            tau * 1e3,
            (true_delay - CHANNEL_DELAY_S[0]) * 1e3
        );
        println!(
            "  {:<38} {:>12.4} {:>12.4}",
            "level 500 Hz–2 kHz (dB)", level, true_level
        );
        println!(
            "  {:<38} {:>12.3} {:>12.3}",
            "H2 @ 1 kHz (%)",
            thd.harmonics[0] * 100.0,
            expect_h2 * 100.0
        );
    }
    if taus.len() == 2 {
        let got = (taus[1] - taus[0]) * 1e3;
        let truth = (CHANNEL_DELAY_S[1] - CHANNEL_DELAY_S[0]) * 1e3;
        println!();
        println!(
            "  inter-channel delay 1−0: {got:.4} ms, true {truth:.4} ms, error {:+.4} ms (bar ±0.05 ms)",
            got - truth
        );
    }
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--help" | "-h") => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        Some("simulate") => match parse_sim_args(&args[1..]) {
            Ok(a) => match simulate(&a) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("simulate: {e}");
                    ExitCode::FAILURE
                }
            },
            Err(e) => {
                eprintln!("{e}\n{USAGE}");
                ExitCode::from(2)
            }
        },
        Some("devices") => audio_cmds::devices(),
        Some("record-noise") => audio_cmds::record_noise(&args[1..]),
        Some("measure") => audio_cmds::measure(&args[1..]),
        _ => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_flags() {
        let v: Vec<String> = ["--seed", "7", "--snr-db", "40", "--drift-ppm", "-12.5"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let a = parse_sim_args(&v).unwrap();
        assert_eq!((a.seed, a.snr_db, a.drift_ppm), (7, 40.0, -12.5));
        assert_eq!((a.channels, a.sweep), (1, SweepKind::Laptop));
        let v: Vec<String> = ["--channels", "2", "--sweep", "room"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let a = parse_sim_args(&v).unwrap();
        assert_eq!((a.channels, a.sweep), (2, SweepKind::Room));
        assert!(parse_sim_args(&["--channels".into(), "3".into()]).is_err());
        assert!(parse_sim_args(&["--sweep".into(), "car".into()]).is_err());
        assert!(parse_sim_args(&["--bogus".into(), "1".into()]).is_err());
        assert!(parse_sim_args(&["--seed".into()]).is_err());
    }
}
