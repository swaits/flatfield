//! Hardware subcommands: `devices`, `record-noise`, `measure`.
//!
//! `measure` PLAYS SOUND. It clamps the requested level to the safety
//! ceiling, ramps up from silence, and stops immediately on Ctrl-C or Esc.

use flatfield_audio::device::resolve_device_name;
use flatfield_audio::safety::DEFAULT_CEILING_DBFS;
use flatfield_audio::spot::{
    DEFAULT_REPEATS, Phase, SpotChannel, SpotEvent, SpotRequest, measure_spot, verdict_line,
};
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
  flatfield-cli measure --output NAME --input NAME [--repeats 3] [--channel N] [--no-together]
                         [--start-delay 0] [--level-dbfs -30] [--sweep laptop]
                         [--out capture-prefix] [--sample-rate 48000]
                         [--ceiling-dbfs -10] [--allow-rate-mismatch]
    measures every output channel in turn (--repeats sweeps each, a spoiled sweep is
    re-taken), then all channels together; --channel N measures only channel N.\n\
    Both simulation presets use the same sweep band as measure; measure accepts laptop.";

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

    fn seconds(&self, flag: &str, default: f64) -> Result<f64, String> {
        let seconds = self.parse(flag, default)?;
        if std::time::Duration::try_from_secs_f64(seconds).is_err()
            || (flag == "--seconds" && seconds == 0.0)
        {
            return Err(format!("{flag} needs a valid duration in seconds"));
        }
        Ok(seconds)
    }

    fn levels(&self) -> Result<(f64, f64), String> {
        let ceiling = self.parse("--ceiling-dbfs", DEFAULT_CEILING_DBFS)?;
        if !ceiling.is_finite() || ceiling > DEFAULT_CEILING_DBFS {
            return Err(format!(
                "--ceiling-dbfs must be {DEFAULT_CEILING_DBFS} or lower"
            ));
        }
        let level = self.parse("--level-dbfs", -30.0_f64)?;
        if !level.is_finite() {
            return Err("--level-dbfs must be a finite number".into());
        }
        Ok((level, ceiling))
    }

    fn require(&self, flag: &str) -> Result<String, String> {
        self.get(flag)
            .map(str::to_string)
            .ok_or_else(|| format!("missing required {flag} NAME"))
    }

    fn check_known(&self, valued: &[&str], bools: &[&str]) -> Result<(), String> {
        let mut seen = std::collections::HashSet::new();
        let mut iter = self.0.iter();
        while let Some(a) = iter.next() {
            if bools.contains(&a.as_str()) {
                continue;
            }
            if valued.contains(&a.as_str()) {
                if !seen.insert(a) {
                    return Err(format!("{a} was given twice"));
                }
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
            a.seconds("--seconds", 3.0)?,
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
                "--repeats",
                "--start-delay",
                "--level-dbfs",
                "--sweep",
                "--out",
                "--sample-rate",
                "--ceiling-dbfs",
            ],
            &["--allow-rate-mismatch", "--no-together"],
        )?;
        let sweep_kind = a.get("--sweep").unwrap_or("laptop").to_string();
        if sweep_kind != "laptop" {
            return Err(format!(
                "only --sweep laptop is supported (got {sweep_kind:?})"
            ));
        }
        let repeats: usize = a.parse("--repeats", DEFAULT_REPEATS)?;
        if repeats == 0 {
            return Err("--repeats must be at least 1".into());
        }
        let (level_dbfs, ceiling_dbfs) = a.levels()?;
        Ok(MeasureArgs {
            output: a.require("--output")?,
            input: a.require("--input")?,
            channel: match a.get("--channel") {
                None => None,
                Some(_) => Some(a.parse("--channel", 0usize)?),
            },
            repeats,
            start_delay_s: a.seconds("--start-delay", 0.0)?,
            together: !a.has("--no-together"),
            level_dbfs,
            out: a.get("--out").map(str::to_string),
            sample_rate: a.parse("--sample-rate", 48_000)?,
            ceiling_dbfs,
            allow_rate_mismatch: a.has("--allow-rate-mismatch"),
        })
    })();
    let m = match parsed {
        Ok(v) => v,
        Err(e) => return fail(e),
    };

    // SPEC §11: the requested level is clamped to the hard ceiling, and
    // the SafetyProcessor in the playback path enforces it per-sample.
    let level = flatfield_audio::safety::playback_dbfs(m.level_dbfs, m.ceiling_dbfs);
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

    // Every channel of the output by default; one with --channel.
    let channels: Vec<usize> = match m.channel {
        Some(c) => vec![c],
        None => {
            let count = backend
                .devices()
                .ok()
                .and_then(|d| d.into_iter().find(|d| d.is_output && d.name == output))
                .map_or(1, |d| usize::from(d.max_channels).max(1));
            (0..count).collect()
        }
    };
    let names = channel_labels(channels.len());
    let spot_channels: Vec<SpotChannel> = channels
        .iter()
        .zip(names)
        .map(|(&index, label)| SpotChannel { index, label })
        .collect();

    let stop = StopHandle::new();
    let mut base = MeasureRequest::new(&output, &input);
    base.level_dbfs = level;
    base.ceiling_dbfs = m.ceiling_dbfs;
    base.sample_rate = m.sample_rate;
    base.preset = SweepPreset::Laptop;
    base.allow_rate_mismatch = m.allow_rate_mismatch;
    base.stop = stop;
    let mut req = SpotRequest::new(base, spot_channels);
    req.repeats = m.repeats;
    req.together = m.together;
    req.start_delay_s = m.start_delay_s;

    let sweep = req.base.preset.params(m.sample_rate.into(), 1.0);
    println!(
        "playing ESS sweeps {:.0} Hz–{:.0} kHz with timing ref at {level:.1} dBFS: {} channel(s) × {} sweep(s){}, recording from {:?} — Esc/Ctrl-C stops",
        sweep.f1,
        sweep.f2 / 1_000.0,
        req.channels.len(),
        req.repeats,
        if req.channels.len() > 1 && req.together {
            ", then all together"
        } else {
            ""
        },
        input
    );
    let (tx, rx) = std::sync::mpsc::channel();
    let printer = std::thread::spawn(move || {
        for e in rx {
            print_event(&e);
        }
    });
    let res = {
        let _raw = arm_stop_keys(req.base.stop.clone());
        measure_spot(&backend, &req, &tx)
    };
    drop(tx);
    let _ = printer.join();
    let res = match res {
        Ok(r) => r,
        Err(MeasureError::Stopped) => {
            println!("\nstopped by user");
            return ExitCode::SUCCESS;
        }
        Err(e) => return fail(e.to_string()),
    };

    for t in res.channels.iter().chain(res.together.as_ref()) {
        println!("{}:", t.label);
        for (i, (rep, take)) in t.combined.takes.iter().zip(&t.takes).enumerate() {
            println!(
                "  {}; peak {:.1} dBFS{}, drift {:+.2} ppm, arrival {:.3} ms",
                verdict_line(i, rep),
                take.peak_dbfs,
                if take.clipping { " (CLIPPING)" } else { "" },
                take.drift_ppm,
                take.arrival_s * 1e3
            );
            if let Some(prefix) = &m.out {
                let path = format!(
                    "{prefix}-{}-{}.wav",
                    t.label.to_ascii_lowercase().replace(' ', "-"),
                    i + 1
                );
                match write_wav(&path, &take.capture.samples, take.input_sample_rate) {
                    Ok(()) => println!("    raw capture written to {path}"),
                    Err(e) => return fail(e),
                }
            }
        }
        if t.combined.need_retake {
            println!("  warning: still too few clean sweeps after the re-take limit");
        }
    }
    ExitCode::SUCCESS
}

/// Plain channel names: "Left"/"Right" for two, "Channel N" otherwise.
fn channel_labels(n: usize) -> Vec<String> {
    if n == 2 {
        vec!["Left".into(), "Right".into()]
    } else {
        (1..=n).map(|i| format!("Channel {i}")).collect()
    }
}

/// One compact live line, overwritten in place; verdicts and re-takes get their own line.
fn print_event(e: &SpotEvent) {
    use std::io::Write as _;
    let tail = format!(
        "{:3.0}% · {:.0} s left",
        e.overall * 100.0,
        e.total_remaining_s
    );
    let level = e
        .input_peak_dbfs
        .map_or(String::new(), |p| format!(" · mic {p:.0} dBFS"));
    let line = match &e.phase {
        Phase::Plan { sweeps, total_s } => {
            println!("{sweeps} sweeps planned, about {total_s:.0} s");
            return;
        }
        Phase::StartDelay { remaining_s } => format!("starting in {remaining_s:.0} s"),
        Phase::TimingChirp => format!("{} sweep {}/{}: timing chirp", e.target, e.repeat, e.of),
        Phase::Sweep {
            freq_hz,
            remaining_s,
            ..
        } => format!(
            "{} sweep {}/{}: {:>6.0} Hz, {remaining_s:.1} s",
            e.target, e.repeat, e.of, freq_hz
        ),
        Phase::Analyzing => format!("{}: analysing", e.target),
        Phase::Verdicts(takes) => {
            print!("\r\x1b[K");
            for (i, t) in takes.iter().enumerate() {
                println!("  {} {}", e.target, verdict_line(i, t));
            }
            return;
        }
        Phase::Retake { reason } => {
            println!("\r\x1b[K  {}: {reason}", e.target);
            return;
        }
        Phase::Done => {
            println!("\r\x1b[Kdone");
            return;
        }
    };
    print!("\r\x1b[K{line}{level} · {tail}");
    let _ = std::io::stdout().flush();
}

struct MeasureArgs {
    output: String,
    input: String,
    channel: Option<usize>,
    repeats: usize,
    start_delay_s: f64,
    together: bool,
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
    fn measure_cannot_raise_the_app_ceiling() {
        let parse = |value: &str| Args(vec!["--ceiling-dbfs".into(), value.into()]).levels();
        for value in ["0", "-9.99", "NaN", "inf", "-inf"] {
            assert!(parse(value).is_err(), "{value}");
        }
        let level = Args(vec!["--level-dbfs".into(), "NaN".into()]);
        assert!(level.levels().is_err());
        let flag = "--ceiling-dbfs";
        let dup = Args([flag, "-20", flag, "0"].map(String::from).into());
        assert!(dup.check_known(&[flag], &[]).is_err());
        assert_eq!(parse("-10").unwrap(), (-30.0, -10.0));
        assert_eq!(parse("-30").unwrap(), (-30.0, -30.0));
    }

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
