//! Flatfield CLI: headless measure/analyze/export for scripting, CI and debugging.
//! Binary: `flatfield-cli`.

use flatfield_dsp::deconv::{self, harmonic_irs, thd_vs_freq};
use flatfield_dsp::onset::{DEFAULT_THRESHOLD_DB, arrival_s};
use flatfield_dsp::response::{band_level_db, db, log_grid, response};
use flatfield_dsp::sim::{Nonlinearity, SimSystem};
use flatfield_dsp::sweep::{Sweep, SweepParams};
use std::process::ExitCode;

mod audio_cmds;

const USAGE: &str = audio_cmds::USAGE;

struct SimArgs {
    seed: u64,
    snr_db: f64,
    drift_ppm: f64,
}

fn parse_sim_args(args: &[String]) -> Result<SimArgs, String> {
    let mut out = SimArgs {
        seed: 1,
        snr_db: 60.0,
        drift_ppm: 0.0,
    };
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let val = it.next().ok_or_else(|| format!("{flag} needs a value"))?;
        match flag.as_str() {
            "--seed" => {
                out.seed = val
                    .parse()
                    .map_err(|_| format!("bad value for {flag}: {val}"))?
            }
            "--snr-db" => {
                out.snr_db = val
                    .parse()
                    .map_err(|_| format!("bad value for {flag}: {val}"))?
            }
            "--drift-ppm" => {
                out.drift_ppm = val
                    .parse()
                    .map_err(|_| format!("bad value for {flag}: {val}"))?
            }
            _ => return Err(format!("unknown option {flag}")),
        }
    }
    Ok(out)
}

fn simulate(a: &SimArgs) {
    let fs = 48_000.0;
    let sweep = Sweep::new(SweepParams {
        f1: 5.0,
        f2: 24_000.0,
        len: 1 << 18,
        fs,
        fade_in: 12_000,
        fade_out: 2_400,
        amplitude: 0.5,
    });
    let mut sim = SimSystem::laptop(fs);
    sim.seed = a.seed;
    sim.snr_db = Some(a.snr_db);
    sim.drift_ppm = a.drift_ppm;
    let c2 = 0.02;
    sim.nonlinearity = Some(Nonlinearity { c2, c3: 0.0 });

    let capture = sim.run(&sweep.signal, fs as usize);
    let full = deconv::deconvolve(&capture, &sweep);
    let ir = deconv::linear_ir(&full, 12_000, 1 << 16);

    let grid = log_grid(20.0, 20_000.0, 48);
    let got = response(&ir.samples, fs, ir.t0, &grid);
    let (mut max_err, mut at, mut sq) = (0.0f64, 0.0, 0.0);
    for (&f, &g) in grid.iter().zip(&got) {
        let e = db(g) - db(sim.true_response(f));
        sq += e * e;
        if e.abs() > max_err.abs() {
            max_err = e;
            at = f;
        }
    }
    let rms_err = (sq / grid.len() as f64).sqrt();

    let delay = arrival_s(&ir.samples, fs, ir.t0, DEFAULT_THRESHOLD_DB);
    let level = band_level_db(&ir.samples, fs, 500.0, 2_000.0);
    // True band level, same definition: mean |H|² over 500 Hz–2 kHz on a fine grid.
    let fine: Vec<f64> = (0..=1500).map(|i| 500.0 + i as f64).collect();
    let true_level = 10.0
        * (fine
            .iter()
            .map(|&f| sim.true_response(f).norm_sqr())
            .sum::<f64>()
            / fine.len() as f64)
            .log10();

    let harms = harmonic_irs(&full, &sweep, 5, 256);
    let thd = &thd_vs_freq(&ir, &harms, &sweep, &[1_000.0])[0];
    // The harmonic passes the whole linear chain at 2 kHz, the fundamental at 1 kHz.
    let h = |f| sim.true_response(f).norm();
    let expect_h2 = c2 * sweep.params.amplitude / 2.0 * h(2_000.0) / h(1_000.0);

    println!(
        "flatfield-cli simulate: laptop-ish speaker + desk/room, 5 Hz–24 kHz sweep, 2^18 samples @ 48 kHz"
    );
    println!(
        "  seed {}, SNR {} dB, drift {} ppm",
        a.seed, a.snr_db, a.drift_ppm
    );
    println!();
    println!("  {:<34} {:>12} {:>12}", "quantity", "recovered", "true");
    println!(
        "  {:<34} {:>12.4} {:>12}",
        "max mag error 20 Hz–20 kHz (dB)", max_err, "0"
    );
    println!("  {:<34} {:>12.1} {:>12}", "  at frequency (Hz)", at, "");
    println!(
        "  {:<34} {:>12.4} {:>12}",
        "RMS mag error 20 Hz–20 kHz (dB)", rms_err, "0"
    );
    println!(
        "  {:<34} {:>12.4} {:>12.4}",
        "delay (ms)",
        delay * 1e3,
        sim.latency_s * 1e3
    );
    println!(
        "  {:<34} {:>12.4} {:>12.4}",
        "level 500 Hz–2 kHz (dB)", level, true_level
    );
    println!(
        "  {:<34} {:>12.3} {:>12.3}",
        "H2 @ 1 kHz (%)",
        thd.harmonics[0] * 100.0,
        expect_h2 * 100.0
    );
    println!(
        "  {:<34} {:>12.3} {:>12}",
        "THD @ 1 kHz (%)",
        thd.thd * 100.0,
        ""
    );
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("simulate") => match parse_sim_args(&args[1..]) {
            Ok(a) => {
                simulate(&a);
                ExitCode::SUCCESS
            }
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
        assert!(parse_sim_args(&["--bogus".into(), "1".into()]).is_err());
        assert!(parse_sim_args(&["--seed".into()]).is_err());
    }
}
