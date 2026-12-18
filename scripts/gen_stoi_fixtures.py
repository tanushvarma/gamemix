# /// script
# requires-python = ">=3.12"
# dependencies = ["pystoi==0.4.1", "numpy==2.5.5", "scipy==1.18.1"]
# ///
"""Generate pystoi golden values for the Rust STOI in dsp-eval.

Run once from the repo root (no global install needed):

    uv run scripts/gen_stoi_fixtures.py

Signals are synthetic and defined by closed-form formulas plus an integer LCG, so the Rust
test (crates/dsp-eval/tests/stoi_golden.rs) regenerates them bit-for-bit (up to libm ulps)
instead of committing audio. The fixture stores each case's parameters, energy checksums
of both signals (to prove the generators agree) and pystoi's score.
"""

import json
import math
import pathlib
import sys

import numpy as np
import pystoi
import scipy

OUT = pathlib.Path(__file__).resolve().parent.parent / "crates/dsp-eval/tests/fixtures/stoi_golden.json"


def lcg_noise(n, seed):
    """Uniform [-1, 1) from a 32-bit LCG (Numerical Recipes constants)."""
    state = seed & 0xFFFFFFFF
    out = np.empty(n)
    for i in range(n):
        state = (1664525 * state + 1013904223) & 0xFFFFFFFF
        out[i] = state / 2147483648.0 - 1.0
    return out


def clean(fs, n, seed):
    """Speech-like test signal: 10 harmonics of a 130 Hz voice with 3 Hz syllabic
    envelope (true silences between syllables) plus envelope-gated noise bursts."""
    noise = lcg_noise(n, seed)
    x = np.empty(n)
    for i in range(n):
        t = i / fs
        s = math.sin(2.0 * math.pi * 3.0 * t)
        env = s * s if s > 0.0 else 0.0
        v = 0.0
        for h in range(1, 11):
            f = 130.0 * h
            if f < fs / 2:
                v += math.sin(2.0 * math.pi * f * t + 0.7 * h) / h
        burst = 0.3 * noise[i] if math.sin(2.0 * math.pi * 1.5 * t) > 0.6 else 0.0
        x[i] = 0.25 * env * (v + burst)
    return x


def degrade(x, fs, kind, param, seed):
    n = len(x)
    if kind == "identity":
        return x.copy()
    if kind == "scale":
        return x * param
    if kind == "noise":  # white noise at SNR = param dB over the whole signal
        w = lcg_noise(n, seed)
        a = math.sqrt(np.sum(x * x) / np.sum(w * w) / 10.0 ** (param / 10.0))
        return x + a * w
    if kind == "duck":  # gain alternates 1 / param every 150 ms
        period = int(0.15 * fs)
        return np.array([x[i] * (1.0 if (i // period) % 2 == 0 else param) for i in range(n)])
    if kind == "onepole":  # y[n] = param * y[n-1] + (1 - param) * x[n]
        y = np.empty(n)
        prev = 0.0
        for i in range(n):
            prev = param * prev + (1.0 - param) * x[i]
            y[i] = prev
        return y
    raise ValueError(kind)


CASES = [
    # name, fs, seconds, kind, param
    ("identity_48k", 48000, 2.0, "identity", 0.0),
    ("scale_48k", 48000, 2.0, "scale", 0.5),
    ("noise_snr5_48k", 48000, 2.0, "noise", 5.0),
    ("noise_snr-5_48k", 48000, 2.0, "noise", -5.0),
    ("duck_-12dB_48k", 48000, 2.0, "duck", 0.25),
    ("onepole_48k", 48000, 2.0, "onepole", 0.9),
    ("noise_snr0_16k", 16000, 2.0, "noise", 0.0),
    ("noise_snr0_10k", 10000, 2.0, "noise", 0.0),
]


def main():
    cases = []
    for name, fs, seconds, kind, param in CASES:
        n = int(fs * seconds)
        x = clean(fs, n, 12345)
        y = degrade(x, fs, kind, param, 777)
        d = float(pystoi.stoi(x, y, fs, extended=False))
        cases.append(
            {
                "name": name,
                "fs": fs,
                "n": n,
                "clean_seed": 12345,
                "kind": kind,
                "param": param,
                "noise_seed": 777,
                "clean_energy": float(np.sum(x * x)),
                "degraded_energy": float(np.sum(y * y)),
                "stoi": d,
            }
        )
        print(f"{name:>18}: stoi={d:.6f}", file=sys.stderr)
    doc = {
        "generator": "scripts/gen_stoi_fixtures.py",
        "pystoi": pystoi.__version__ if hasattr(pystoi, "__version__") else "0.4.1",
        "numpy": np.__version__,
        "scipy": scipy.__version__,
        "cases": cases,
    }
    OUT.write_text(json.dumps(doc, indent=2) + "\n")
    print(f"wrote {OUT}", file=sys.stderr)


if __name__ == "__main__":
    main()
