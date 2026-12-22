"""Rebuild the synthetic calibration, quiet-room WAV and schema-1 session.

Run with NumPy, SciPy and the flac CLI. Use the Rust tests described in README.md
to rebuild the two derived text fixtures after changing the session.
"""

import json
import struct
import subprocess
from pathlib import Path
from tempfile import TemporaryDirectory
from zipfile import ZIP_DEFLATED, ZIP_STORED, ZipFile, ZipInfo

import numpy as np
from scipy import signal

HERE = Path(__file__).resolve().parent
SERIAL = "8199999"  # Fictional UMIK-2 calibration serial.
FS = 48_000
RNG = np.random.default_rng(20261221)
# Full-scale RMS dB per third octave from a quiet room, rounded to 0.1 dB.
# The first bucket includes everything below the 15.625 Hz band's lower edge.
QUIET_DB = [
    -60.6,
    -67.1,
    -76.8,
    -77.1,
    -84.5,
    -85.7,
    -83.6,
    -81.6,
    -75.4,
    -71.2,
    -62.9,
    -69.5,
    -71.2,
    -73.7,
    -74.3,
    -76.5,
    -82.8,
    -82.6,
    -85.7,
    -82.8,
    -80.0,
    -81.8,
    -81.8,
    -85.7,
    -84.3,
    -85.4,
    -80.7,
    -88.4,
    -88.9,
    -90.0,
    -91.6,
    -95.0,
    -98.9,
    -107.5,
]


def quiet_noise():
    count = 2 * FS
    bins = np.fft.rfft(RNG.standard_normal(count))
    hz = np.fft.rfftfreq(count, 1 / FS)
    bands = np.maximum(-19, np.floor(0.5 + 3 * np.log2(np.maximum(1, hz) / 1000)))
    # Parseval's rule for a real signal: positive frequencies count twice.
    weights = np.full_like(hz, 2.0)
    weights[[0, -1]] = 1.0
    for band, db in enumerate(QUIET_DB, start=-19):
        use = bands == band
        rms = np.linalg.norm(bins[use] * np.sqrt(weights[use])) / count
        bins[use] *= 10 ** (db / 20) / rms
    return np.fft.irfft(bins)


def quiet_wav():
    pcm = quiet_noise().astype("<f4").tobytes()
    # A mono IEEE-float WAV with the legacy 44-byte header.
    header = struct.pack(
        "<4sI4s4sIHHIIHH4sI",
        b"RIFF",
        36 + len(pcm),
        b"WAVE",
        b"fmt ",
        16,
        3,
        1,
        FS,
        FS * 4,
        4,
        32,
        b"data",
        len(pcm),
    )
    return header + pcm


def calibration():
    hz = np.geomspace(10, 20_100, 615)
    x = np.log2(hz / 1000)
    db = 0.18 * np.sin(0.8 * x) - 0.025 * x**2
    rows = [f'"Sens Factor =-10.75dB, AGain =18dB, SERNO: {SERIAL}"']
    rows.extend(f"{f:.3f}\t{g:.4f}" for f, g in zip(hz, db, strict=True))
    return ("\r\n".join(rows) + "\r\n\r\n").encode("ascii")


def chirp(f_lo, f_hi, length):
    rate = length / np.log(f_hi / f_lo)
    return AMPLITUDE * np.sin(2 * np.pi * f_lo * rate / FS * np.expm1(np.arange(length) / rate))


AMPLITUDE = 10 ** (-11 / 20)
SWEEP = dict(
    f1_hz=50.0,
    f2_hz=20_000.0,
    len_samples=1 << 18,
    sample_rate_hz=float(FS),
    fade_in_samples=2400,
    fade_out_samples=96,
    amplitude=AMPLITUDE,
)
STIMULUS = dict(
    sweep=SWEEP,
    timing_ref=dict(
        f_lo_hz=2000.0,
        f_hi_hz=16_000.0,
        len_samples=480,
        sample_rate_hz=float(FS),
        amplitude=AMPLITUDE,
    ),
    lead_s=0.05,
    gap_s=0.25,
    tail_s=1.25,
    post_s=0.05,
    effective_level_dbfs=-11.0,
    ceiling_dbfs=-10.0,
)
DATE = "2000-01-01T00:00:00Z"
PRE_ROLL = 12_000
LATENCY = 600
CAPTURE_LEN = 380_704


def playback():
    sweep = chirp(SWEEP["f1_hz"], SWEEP["f2_hz"], SWEEP["len_samples"])
    for edge, length in [
        (sweep, SWEEP["fade_in_samples"]),
        (sweep[::-1], SWEEP["fade_out_samples"]),
    ]:
        edge[:length] *= (1 - np.cos(np.pi * np.arange(length) / length)) / 2
    timing = STIMULUS["timing_ref"]
    n_ref = timing["len_samples"]
    ref = chirp(timing["f_lo_hz"], timing["f_hi_hz"], n_ref) * np.hanning(n_ref)

    def silence(which):
        return np.zeros(round(FS * STIMULUS[which]))

    return np.concatenate(
        [silence("lead_s"), ref, silence("gap_s"), sweep, silence("tail_s"), ref, silence("post_s")]
    )


def speaker(played, spot, channel):
    """Small speaker roll-off, one narrow dip and a broad presence peak."""
    filtered = signal.sosfilt(
        signal.butter(3, [100, 15_000 - 500 * channel], btype="bandpass", fs=FS, output="sos"),
        played,
    )
    for f, gain, q in [(395 + spot * 4, -10, 4.5), (2200 + channel * 300, 5, 0.85)]:
        a = 10 ** (gain / 40)
        w = 2 * np.pi * f / FS
        alpha = np.sin(w) / (2 * q)
        filtered = signal.lfilter(
            [1 + alpha * a, -2 * np.cos(w), 1 - alpha * a],
            [1 + alpha / a, -2 * np.cos(w), 1 - alpha / a],
            filtered,
        )
    return (0.6 - 0.04 * abs(spot - 1 - channel)) * filtered


def flac(samples):
    # Store 14-bit values in the original 24-bit mono FLAC container.
    pcm = np.rint(np.clip(samples, -1, 8191 / 8192) * 8192).astype(np.int32)
    pcm = (pcm << 10).astype("<i4", copy=False)
    raw = pcm.view(np.uint8).reshape(-1, 4)[:, :3].tobytes()
    # A seekable output lets the encoder write the final sample count and MD5.
    with TemporaryDirectory() as temp:
        output = Path(temp) / "capture.flac"
        subprocess.run(
            [
                "flac",
                "--silent",
                "--force-raw-format",
                "--endian=little",
                "--sign=signed",
                "--channels=1",
                "--bps=24",
                f"--sample-rate={FS}",
                f"--input-size={len(raw)}",
                "--output-name",
                str(output),
                "-",
            ],
            input=raw,
            check=True,
        )
        return output.read_bytes()


def capture_entry(file, kind, label, channels, take, *, spot=None, timing=None, spoiled=False):
    meta = dict(file=file, kind=kind)
    if spot is not None:
        meta["spot_index"] = spot
    meta.update(target_label=label, channels_played=channels)
    if channels:
        meta["ref_channel"] = channels[0]
    meta.update(
        input_channel=0,
        take=take,
        input_sample_rate_hz=FS,
        output_sample_rate_hz=FS,
        playback_start_sample=PRE_ROLL if channels else 0,
    )
    if timing is not None:
        meta.update(stimulus=STIMULUS, timing=timing)
    meta["spoiled"] = spoiled
    if spoiled:
        meta["spoiled_reason"] = "synthetic noise above the other sweeps"
    meta["recorded_at"] = DATE
    return meta


def old_session(cal):
    entries = []
    audio = {}
    noise_file = "noise-floor-take1.flac"
    entries.append(capture_entry(noise_file, "noise_floor", "Noise floor", [], 1))
    audio[noise_file] = flac(quiet_noise()[:28_800])
    played = playback()
    for spot in (1, 2):
        left, right = (speaker(played, spot, ch) for ch in range(2))
        for name, label, channels, acoustic in [
            ("left", "Left", [0], left),
            ("right", "Right", [1], right),
            ("together", "All together", [0, 1], left + right),
        ]:
            kind = "channel_sweep" if len(channels) == 1 else "together_sweep"
            extra = spot == 2 and name == "left"
            for take in range(1, 5 if extra else 4):
                file = f"spot{spot:02}-{name}-take{take}.flac"
                spoiled = extra and take == 2
                start = PRE_ROLL + LATENCY
                recorded = np.pad(acoustic, (start, CAPTURE_LEN - start - len(played)))
                recorded += RNG.standard_normal(recorded.size) * (0.015 if spoiled else 5e-5)
                observation = dict(
                    drift_ppm=0.0,
                    drift_corrected=False,
                    latency_s=LATENCY / FS,
                    arrival_s=0.0,
                    snr_db=22.0 if spoiled else 70.0,
                    peak_dbfs=float(20 * np.log10(np.max(np.abs(recorded)))),
                    clipping=False,
                )
                entries.append(
                    capture_entry(
                        file,
                        kind,
                        label,
                        channels,
                        take,
                        spot=spot,
                        timing=observation,
                        spoiled=spoiled,
                    )
                )
                audio[file] = flac(recorded)

    def device(name, device_id):
        return dict(plain_name=name, technical_id=device_id, actual_sample_rate_hz=FS, channels=2)

    manifest = dict(
        schema_version=1,
        app_version="0.0.1",
        created_at=DATE,
        updated_at=DATE,
        scenario="laptop",
        channel_layout=dict(
            name="Stereo",
            channels=[
                dict(index=i, id=name.lower(), label=name)
                for i, name in enumerate(["Left", "Right"])
            ],
        ),
        devices=dict(
            output=device("Built-in speakers", "front:CARD=TestStereo,DEV=0"),
            input=device("UMIK-2 measurement microphone", "front:CARD=UMIK2,DEV=0"),
        ),
        level=dict(
            digital_dbfs=-11.0,
            target_spl=70.0,
            measured_spl=70.0,
            band_centers_hz=[63, 125, 250, 500, 1000, 2000, 4000, 8000, 16000],
            noise_floor_spl=[25.0, 26.0, 30.0, 24.0, 20.0, 20.0, 17.0, 12.0, 9.0],
        ),
        spots=[
            dict(index=i, label=label, weight=weight, offset_cm=[0.0, 0.0, 0.0])
            for i, label, weight in [
                (1, "mic at your left ear", 1.0),
                (2, "mic at your right ear", 1.0),
                (3, "mic where the middle of your head is, facing the screen", 0.5),
            ]
        ],
        calibration=dict(
            mic_model="UMIK-2",
            serial=SERIAL,
            active_orientation="0deg",
            zero_deg_original_name=f"{SERIAL}.txt",
        ),
        notes="",
        captures=entries,
    )
    # Match the schema-1 archive layout and store the raw captures as FLAC.
    files = [
        ("manifest.json", json.dumps(manifest, indent=2) + "\n", ZIP_DEFLATED),
        ("decisions.json", "{}\n", ZIP_DEFLATED),
        ("captures/", "", ZIP_STORED),
        *((f"captures/{file}", data, ZIP_STORED) for file, data in audio.items()),
        ("calibration/", "", ZIP_STORED),
        ("calibration/cal-0deg.txt", cal, ZIP_DEFLATED),
        ("exports/", "", ZIP_STORED),
        ("verify/", "", ZIP_STORED),
    ]
    with ZipFile(HERE / "old_session_2spot.flatfield", "w") as archive:
        for file, data, compression in files:
            entry = ZipInfo(file)
            if entry.is_dir():
                entry.external_attr = (0o40755 << 16) | 0x10
            archive.writestr(entry, data, compression)


if __name__ == "__main__":
    (HERE / "quiet_room_umik2_48k.wav").write_bytes(quiet_wav())
    cal = calibration()
    (HERE / f"umik2_{SERIAL}.txt").write_bytes(cal)
    old_session(cal)
