//! Hardware subcommands: `devices`, `record-noise`, `measure`.
//!
//! `measure` PLAYS SOUND. It clamps the requested level to the safety
//! ceiling, ramps up from silence, and stops immediately on Ctrl-C or Esc.

use flatfield_audio::device::resolve_device_name;
use flatfield_audio::safety::DEFAULT_CEILING_DBFS;
use flatfield_audio::{
    Backend, CpalBackend, MeasureError, MeasureRequest, RecordRequest, StopHandle, SweepPreset,
    measure_meters, noise_floor,
};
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
    let input = match resolve_device_name(&input, true) {
        Ok(name) => name,
        Err(e) => return fail(e.to_string()),
    };
    println!("using input: {input}");
    println!("recording {seconds:.1} s (no output)…");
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

    let backend = CpalBackend::new();
    let output = match resolve_device_name(&m.output, false) {
        Ok(name) => name,
        Err(e) => return fail(e.to_string()),
    };
    let input = match resolve_device_name(&m.input, true) {
        Ok(name) => name,
        Err(e) => return fail(e.to_string()),
    };
    println!("using output: {output}");
    println!("using input: {input}");

    let stop = StopHandle::new();
    let raw = arm_stop_keys(stop.clone());
    let mut req = MeasureRequest::new(&output, &input);
    req.output_channel = m.channel;
    req.ref_channel = m.channel;
    req.level_dbfs = level;
    req.ceiling_dbfs = m.ceiling_dbfs;
    req.sample_rate = m.sample_rate;
    req.preset = SweepPreset::Laptop;
    req.allow_rate_mismatch = m.allow_rate_mismatch;
    req.stop = stop;

    println!(
        "playing ESS sweep 50 Hz–20 kHz with timing ref at {level:.1} dBFS on {:?} channel {}, recording from {:?} — Esc/Ctrl-C stops",
        output, m.channel, input
    );
    let res = flatfield_audio::measure(&backend, req);
    drop(raw);
    let res = match res {
        Ok(r) => r,
        Err(MeasureError::Stopped) => {
            println!("stopped by user");
            return ExitCode::SUCCESS;
        }
        Err(e) => return fail(e.to_string()),
    };
    println!(
        "  negotiated rates: in {} Hz, out {} Hz",
        res.input_sample_rate, res.output_sample_rate
    );
    println!(
        "  capture peak: {:.2} dBFS{}",
        res.peak_dbfs,
        if res.clipping {
            "  (CLIPPING — re-take at a lower level)"
        } else {
            ""
        }
    );

    if let Some(path) = &m.out {
        match write_wav(path, &res.capture.samples, res.input_sample_rate) {
            Ok(()) => println!("  raw capture written to {path}"),
            Err(e) => return fail(e),
        }
    }

    println!(
        "  clock drift: {:+.2} ppm{}",
        res.drift_ppm,
        if res.drift_corrected {
            " (resampled)"
        } else {
            ""
        }
    );
    println!("  arrival time: {:.3} ms", res.arrival_s * 1e3);
    println!("  SNR estimate: {:.1} dB", res.snr_db);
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
}
