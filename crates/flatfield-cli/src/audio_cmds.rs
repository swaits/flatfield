//! Hardware subcommands: `devices`, `record-noise`, `measure`.
//!
//! `measure` PLAYS SOUND. It clamps the requested level to the safety
//! ceiling, ramps up from silence, and stops immediately on Ctrl-C or Esc.

use flatfield_audio::safety::DEFAULT_CEILING_DBFS;
use flatfield_audio::{
    Backend, CpalBackend, PlayRecordRequest, RecordRequest, StopHandle, dbfs_to_linear,
    linear_to_dbfs, measure_meters, noise_floor,
};
use flatfield_dsp::deconv;
use flatfield_dsp::onset::{DEFAULT_THRESHOLD_DB, arrival_s};
use flatfield_dsp::sweep::{Sweep, SweepParams};
use std::process::ExitCode;

pub const USAGE: &str = "\
usage:
  flatfield-cli simulate [--seed N] [--snr-db X] [--drift-ppm X] [--channels 1|2] [--sweep laptop|room]
  flatfield-cli devices
  flatfield-cli record-noise --input NAME [--seconds 3] [--sample-rate 48000] [--allow-rate-mismatch]
  flatfield-cli measure --output NAME --input NAME [--channel N] [--level-dbfs -30]
                         [--sweep laptop] [--out capture.wav] [--sample-rate 48000]
                         [--ceiling-dbfs -10] [--allow-rate-mismatch]";

/// Minimal `--flag value` / `--bool-flag` parser shared by the subcommands.
struct Args(Vec<String>);

impl Args {
    fn get(&self, flag: &str) -> Option<&str> {
        self.0
            .windows(2)
            .find(|w| w[0] == flag)
            .map(|w| w[1].as_str())
    }

    fn has(&self, flag: &str) -> bool {
        self.0.iter().any(|a| a == flag)
    }

    fn parse<T: std::str::FromStr>(&self, flag: &str, default: T) -> Result<T, String> {
        match self.get(flag) {
            None => Ok(default),
            Some(v) => v.parse().map_err(|_| format!("bad value for {flag}: {v}")),
        }
    }

    fn require(&self, flag: &str) -> Result<String, String> {
        self.get(flag)
            .map(str::to_string)
            .ok_or_else(|| format!("missing required {flag} NAME"))
    }

    fn check_known(&self, valued: &[&str], bools: &[&str]) -> Result<(), String> {
        let mut iter = self.0.iter();
        while let Some(a) = iter.next() {
            if bools.contains(&a.as_str()) {
                continue;
            }
            if valued.contains(&a.as_str()) {
                iter.next().ok_or_else(|| format!("{a} needs a value"))?;
                continue;
            }
            return Err(format!("unknown option {a}"));
        }
        Ok(())
    }
}

fn fail(e: String) -> ExitCode {
    eprintln!("error: {e}");
    eprintln!("{USAGE}");
    ExitCode::from(2)
}

pub fn devices() -> ExitCode {
    let backend = CpalBackend::new();
    match backend.devices() {
        Ok(devs) => {
            if devs.is_empty() {
                println!("no audio devices found");
                return ExitCode::SUCCESS;
            }
            for d in &devs {
                let mut tags = Vec::new();
                if d.is_input {
                    tags.push("input");
                }
                if d.is_output {
                    tags.push("output");
                }
                if d.is_default_input {
                    tags.push("default-input");
                }
                if d.is_default_output {
                    tags.push("default-output");
                }
                if d.is_measurement_mic {
                    tags.push("UMIK measurement mic");
                }
                println!("{}  [{}]", d.name, tags.join(", "));
                if let Some(c) = &d.default_input_config {
                    println!(
                        "    in:  {} ch, {} Hz, {}",
                        c.channels, c.sample_rate, c.sample_format
                    );
                }
                if let Some(c) = &d.default_output_config {
                    println!(
                        "    out: {} ch, {} Hz, {}",
                        c.channels, c.sample_rate, c.sample_format
                    );
                }
                let rates: Vec<String> = d
                    .supported_sample_rates
                    .iter()
                    .map(u32::to_string)
                    .collect();
                println!(
                    "    rates: {}  max channels: {}",
                    if rates.is_empty() {
                        "?".into()
                    } else {
                        rates.join(", ")
                    },
                    d.max_channels
                );
            }
            ExitCode::SUCCESS
        }
        Err(e) => fail(e.to_string()),
    }
}

pub fn record_noise(args: &[String]) -> ExitCode {
    let a = Args(args.to_vec());
    let parsed = (|| -> Result<(String, f64, u32, bool), String> {
        a.check_known(
            &["--input", "--seconds", "--sample-rate"],
            &["--allow-rate-mismatch"],
        )?;
        Ok((
            a.require("--input")?,
            a.parse("--seconds", 3.0)?,
            a.parse("--sample-rate", 48_000)?,
            a.has("--allow-rate-mismatch"),
        ))
    })();
    let (input, seconds, rate, allow) = match parsed {
        Ok(v) => v,
        Err(e) => return fail(e),
    };

    let backend = CpalBackend::new();
    let mut req = RecordRequest::seconds(seconds, rate);
    req.allow_rate_mismatch = allow;
    println!("recording {seconds:.1} s from {input:?} (no output)…");
    match backend.record(&input, req) {
        Ok(cap) => {
            let m = measure_meters(&cap.samples);
            let nf = noise_floor(&cap.samples, cap.input_sample_rate as f64);
            println!("  negotiated input rate: {} Hz", cap.input_sample_rate);
            println!("  RMS:  {:.2} dBFS", m.rms_dbfs);
            println!(
                "  peak: {:.2} dBFS{}",
                m.peak_dbfs,
                if m.clipping { "  (CLIPPING)" } else { "" }
            );
            println!("  octave bands (RMS dBFS):");
            for (fc, db) in &nf.octave_bands {
                println!("    {fc:>6.0} Hz  {db:>7.2}");
            }
            ExitCode::SUCCESS
        }
        Err(e) => fail(e.to_string()),
    }
}

/// Put stdin in byte-at-a-time mode (unix, tty only) so Esc can be read
/// without Enter. Returns None off-unix or when stdin is not a tty;
/// Ctrl-C still works via the signal handler either way.
#[cfg(unix)]
struct RawStdin(libc::termios);

#[cfg(unix)]
impl RawStdin {
    fn enable() -> Option<Self> {
        unsafe {
            if libc::isatty(libc::STDIN_FILENO) == 0 {
                return None;
            }
            let mut orig: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(libc::STDIN_FILENO, &mut orig) != 0 {
                return None;
            }
            let mut raw = orig;
            raw.c_lflag &= !(libc::ICANON | libc::ECHO);
            raw.c_cc[libc::VMIN] = 1;
            raw.c_cc[libc::VTIME] = 0;
            if libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw) != 0 {
                return None;
            }
            Some(Self(orig))
        }
    }
}

#[cfg(unix)]
impl Drop for RawStdin {
    fn drop(&mut self) {
        unsafe {
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.0);
        }
    }
}

fn arm_stop_keys(stop: StopHandle) -> Option<RawStdin> {
    let s = stop.clone();
    let _ = ctrlc::set_handler(move || s.stop());
    #[cfg(unix)]
    {
        let raw = RawStdin::enable();
        if raw.is_some() {
            std::thread::spawn(move || {
                use std::io::Read;
                let mut stdin = std::io::stdin().lock();
                let mut byte = [0u8; 1];
                while stdin.read_exact(&mut byte).is_ok() {
                    // Esc or Ctrl-C byte.
                    if byte[0] == 0x1b || byte[0] == 0x03 {
                        stop.stop();
                        break;
                    }
                }
            });
        }
        raw
    }
    #[cfg(not(unix))]
    {
        let _ = stop;
        None
    }
}

#[cfg(not(unix))]
struct RawStdin;

pub fn measure(args: &[String]) -> ExitCode {
    let a = Args(args.to_vec());
    let parsed = (|| -> Result<MeasureArgs, String> {
        a.check_known(
            &[
                "--output",
                "--input",
                "--channel",
                "--level-dbfs",
                "--sweep",
                "--out",
                "--sample-rate",
                "--ceiling-dbfs",
            ],
            &["--allow-rate-mismatch"],
        )?;
        let sweep_kind = a.get("--sweep").unwrap_or("laptop").to_string();
        if sweep_kind != "laptop" {
            return Err(format!(
                "only --sweep laptop is supported (got {sweep_kind:?})"
            ));
        }
        Ok(MeasureArgs {
            output: a.require("--output")?,
            input: a.require("--input")?,
            channel: a.parse("--channel", 0usize)?,
            level_dbfs: a.parse("--level-dbfs", -30.0)?,
            out: a.get("--out").map(str::to_string),
            sample_rate: a.parse("--sample-rate", 48_000)?,
            ceiling_dbfs: a.parse("--ceiling-dbfs", DEFAULT_CEILING_DBFS)?,
            allow_rate_mismatch: a.has("--allow-rate-mismatch"),
        })
    })();
    let m = match parsed {
        Ok(v) => v,
        Err(e) => return fail(e),
    };

    // SPEC §11: the requested level is clamped to the hard ceiling, and
    // the SafetyProcessor in the playback path enforces it per-sample.
    let level = m.level_dbfs.min(m.ceiling_dbfs);
    if level < m.level_dbfs {
        eprintln!(
            "warning: --level-dbfs {} clamped to ceiling {} dBFS",
            m.level_dbfs, m.ceiling_dbfs
        );
    }
    // Laptop sweep (SPEC §5.1): 50 Hz–20 kHz at 48 kHz, 2^18 samples.
    let sweep = Sweep::new(SweepParams {
        f1: 50.0,
        f2: 20_000.0,
        len: 1 << 18,
        fs: m.sample_rate as f64,
        fade_in: 12_000,
        fade_out: 2_400,
        amplitude: dbfs_to_linear(level),
    });

    let stop = StopHandle::new();
    let raw = arm_stop_keys(stop.clone());
    let mut req = PlayRecordRequest::new(sweep.signal.clone(), m.sample_rate);
    req.output_channel = m.channel;
    req.ceiling_dbfs = m.ceiling_dbfs;
    req.allow_rate_mismatch = m.allow_rate_mismatch;
    req.stop = stop;

    println!(
        "playing ESS sweep 50 Hz–20 kHz at {level:.1} dBFS on {:?} channel {}, recording from {:?} — Esc/Ctrl-C stops",
        m.output, m.channel, m.input
    );
    let backend = CpalBackend::new();
    let cap = backend.play_record(&m.output, &m.input, req);
    drop(raw);
    let cap = match cap {
        Ok(c) => c,
        Err(e) => return fail(e.to_string()),
    };
    if cap.stopped {
        println!("stopped by user");
    }
    println!(
        "  negotiated rates: in {} Hz, out {} Hz",
        cap.input_sample_rate, cap.output_sample_rate
    );
    let meters = measure_meters(&cap.samples);
    println!(
        "  capture peak: {:.2} dBFS{}",
        meters.peak_dbfs,
        if meters.clipping {
            "  (CLIPPING — re-take at a lower level)"
        } else {
            ""
        }
    );

    if let Some(path) = &m.out {
        match write_wav(path, &cap.samples, cap.input_sample_rate) {
            Ok(()) => println!("  raw capture written to {path}"),
            Err(e) => return fail(e),
        }
    }

    // Deconvolve and report arrival + SNR estimate.
    let trimmed = cap.trimmed_to_playback().to_vec();
    let full = deconv::deconvolve(&trimmed, &sweep);
    let ir = deconv::linear_ir(&full, 12_000, 1 << 16);
    let arrival = arrival_s(&ir.samples, ir.fs, ir.t0, DEFAULT_THRESHOLD_DB);
    println!("  arrival time: {:.3} ms", arrival * 1e3);
    println!("  SNR estimate: {:.1} dB", snr_estimate_db(&ir.samples));
    ExitCode::SUCCESS
}

struct MeasureArgs {
    output: String,
    input: String,
    channel: usize,
    level_dbfs: f64,
    out: Option<String>,
    sample_rate: u32,
    ceiling_dbfs: f64,
    allow_rate_mismatch: bool,
}

/// Crude in-band SNR: IR peak vs the quietest of 8 IR segments (excluding
/// the segment holding the peak), in dB.
fn snr_estimate_db(ir: &[f64]) -> f64 {
    if ir.is_empty() {
        return 0.0;
    }
    let peak = ir.iter().fold(0.0f64, |m, s| m.max(s.abs()));
    let seg = (ir.len() / 8).max(1);
    let peak_seg = ir.iter().position(|s| s.abs() >= peak).unwrap_or(0) / seg;
    let mut noise = f64::INFINITY;
    for (i, chunk) in ir.chunks(seg).enumerate() {
        if i == peak_seg {
            continue;
        }
        let rms = (chunk.iter().map(|s| s * s).sum::<f64>() / chunk.len() as f64).sqrt();
        noise = noise.min(rms);
    }
    if !noise.is_finite() || noise <= 0.0 {
        return linear_to_dbfs(peak) + 120.0;
    }
    20.0 * (peak / noise).log10()
}

fn write_wav(path: &str, samples: &[f64], sample_rate: u32) -> Result<(), String> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut w = hound::WavWriter::create(path, spec).map_err(|e| e.to_string())?;
    for &s in samples {
        w.write_sample(s as f32).map_err(|e| e.to_string())?;
    }
    w.finalize().map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_parser() {
        let a = Args(vec![
            "--input".into(),
            "UMIK".into(),
            "--allow-rate-mismatch".into(),
        ]);
        assert_eq!(a.require("--input").unwrap(), "UMIK");
        assert!(a.has("--allow-rate-mismatch"));
        assert!(
            a.check_known(&["--input"], &["--allow-rate-mismatch"])
                .is_ok()
        );
        assert!(a.check_known(&[], &[]).is_err());
    }

    #[test]
    fn snr_estimate_on_impulse() {
        let mut ir = vec![0.001; 8000];
        ir[4500] = 1.0;
        let snr = snr_estimate_db(&ir);
        assert!(snr > 55.0 && snr < 65.0, "{snr}");
    }
}
