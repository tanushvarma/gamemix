//! Short-Time Objective Intelligibility (Taal et al., 2010/2011), ported from pystoi 0.4.1
//! (`extended=False`), including its Octave-compatible resampler, so scores match pystoi.
//! Validated against pystoi golden values in `tests/stoi_golden.rs`
//! (fixtures from `scripts/gen_stoi_fixtures.py`).

use rustfft::num_complex::Complex64;
use rustfft::FftPlanner;

/// STOI internal sample rate.
pub const STOI_FS: u32 = 10_000;
const N_FRAME: usize = 256;
const HOP: usize = N_FRAME / 2;
const NFFT: usize = 512;
const NUM_BANDS: usize = 15;
const MIN_FREQ: f64 = 150.0;
/// Frames per intermediate-intelligibility segment.
const N_SEG: usize = 30;
const BETA_DB: f64 = -15.0;
const DYN_RANGE_DB: f64 = 40.0;
const EPS: f64 = f64::EPSILON;

/// Why STOI could not be computed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StoiError {
    /// Clean and degraded signals differ in length.
    #[error("clean has {clean} samples, degraded has {degraded}")]
    LengthMismatch {
        /// Clean length.
        clean: usize,
        /// Degraded length.
        degraded: usize,
    },
    /// Sample rate of zero.
    #[error("sample rate must be positive")]
    InvalidSampleRate,
    /// Sample rate outside [`MIN_FS`]`..=`[`MAX_FS`], or a resampling ratio to 10 kHz whose
    /// reduced factors exceed [`MAX_RESAMPLE_FACTOR`] (the filter would be unreasonably long).
    #[error("unsupported sample rate {fs} Hz for STOI resampling")]
    UnsupportedSampleRate {
        /// Requested rate.
        fs: u32,
    },
    /// Empty input.
    #[error("input is empty")]
    Empty,
    /// A NaN or infinite sample in an input.
    #[error("{signal} signal has a non-finite sample at index {index}")]
    NonFinite {
        /// `"clean"` or `"degraded"`.
        signal: &'static str,
        /// First offending index.
        index: usize,
    },
    /// Fewer than 30 non-silent STFT frames (pystoi returns 1e-5 with a warning here).
    #[error("only {frames} non-silent STFT frames; STOI needs at least 30")]
    TooShort {
        /// Frames available.
        frames: usize,
    },
}

/// Lowest supported input sample rate, Hz.
pub const MIN_FS: u32 = 1_000;
/// Highest supported input sample rate, Hz.
pub const MAX_FS: u32 = 768_000;
/// Largest reduced up/down factor [`resample_oct`] accepts. 44.1 kHz needs 441; the Kaiser
/// filter is about 72 taps per unit of factor, so this caps it near 72k taps.
pub const MAX_RESAMPLE_FACTOR: usize = 1_000;

/// STOI of `degraded` against `clean`, both mono at `fs` Hz. In `[-1, 1]`, higher is better.
///
/// Inputs must be non-empty, equal-length and finite; `fs` must lie in
/// [`MIN_FS`]`..=`[`MAX_FS`] with a bounded resampling ratio to 10 kHz.
pub fn stoi(clean: &[f64], degraded: &[f64], fs: u32) -> Result<f64, StoiError> {
    if fs == 0 {
        return Err(StoiError::InvalidSampleRate);
    }
    if clean.len() != degraded.len() {
        return Err(StoiError::LengthMismatch {
            clean: clean.len(),
            degraded: degraded.len(),
        });
    }
    if clean.is_empty() {
        return Err(StoiError::Empty);
    }
    // NaN would otherwise vanish inside `f64::min` during clipping and yield a near-perfect
    // score.
    for (signal, v) in [("clean", clean), ("degraded", degraded)] {
        if let Some(index) = v.iter().position(|x| !x.is_finite()) {
            return Err(StoiError::NonFinite { signal, index });
        }
    }
    let (x, y) = if fs != STOI_FS {
        (
            resample_oct(clean, STOI_FS, fs)?,
            resample_oct(degraded, STOI_FS, fs)?,
        )
    } else {
        (clean.to_vec(), degraded.to_vec())
    };
    let (x, y) = remove_silent_frames(&x, &y);
    let xs = stft_mag2(&x);
    let ys = stft_mag2(&y);
    let frames = xs.len();
    if frames < N_SEG {
        return Err(StoiError::TooShort { frames });
    }
    let obm = third_octave_bins();
    let tob = |spec: &[Vec<f64>]| -> Vec<Vec<f64>> {
        obm.iter()
            .map(|&(lo, hi)| {
                spec.iter()
                    .map(|frame| frame[lo..hi].iter().sum::<f64>().sqrt())
                    .collect()
            })
            .collect()
    };
    let x_tob = tob(&xs);
    let y_tob = tob(&ys);

    let clip = 10f64.powf(-BETA_DB / 20.0);
    let norm = |v: &[f64]| v.iter().map(|a| a * a).sum::<f64>().sqrt();
    let mut d = 0.0;
    let segments = frames - N_SEG + 1;
    for m in N_SEG..=frames {
        for band in 0..NUM_BANDS {
            let xseg = &x_tob[band][m - N_SEG..m];
            let yseg = &y_tob[band][m - N_SEG..m];
            let alpha = norm(xseg) / (norm(yseg) + EPS);
            let mut yp: Vec<f64> = yseg
                .iter()
                .zip(xseg)
                .map(|(&yv, &xv)| (yv * alpha).min(xv * (1.0 + clip)))
                .collect();
            let mut xc = xseg.to_vec();
            let ym = yp.iter().sum::<f64>() / N_SEG as f64;
            let xm = xc.iter().sum::<f64>() / N_SEG as f64;
            yp.iter_mut().for_each(|v| *v -= ym);
            xc.iter_mut().for_each(|v| *v -= xm);
            let yn = norm(&yp) + EPS;
            let xn = norm(&xc) + EPS;
            d += yp
                .iter()
                .zip(&xc)
                .map(|(a, b)| (a / yn) * (b / xn))
                .sum::<f64>();
        }
    }
    Ok(d / (segments * NUM_BANDS) as f64)
}

/// `np.hanning(n + 2)[1:-1]` (MATLAB `hanning(n)`).
fn hanning(n: usize) -> Vec<f64> {
    let m = (n + 1) as f64;
    (1..=n)
        .map(|i| 0.5 - 0.5 * (std::f64::consts::TAU * i as f64 / m).cos())
        .collect()
}

/// pystoi `remove_silent_frames`: frames (Hann, 256/128) of the clean signal more than 40 dB
/// below its loudest frame are dropped from both signals, which are then overlap-added.
fn remove_silent_frames(x: &[f64], y: &[f64]) -> (Vec<f64>, Vec<f64>) {
    let w = hanning(N_FRAME);
    let starts: Vec<usize> = (0..x.len().saturating_sub(N_FRAME)).step_by(HOP).collect();
    let frame = |s: &[f64], i: usize| -> Vec<f64> {
        w.iter()
            .zip(&s[i..i + N_FRAME])
            .map(|(a, b)| a * b)
            .collect()
    };
    let energies: Vec<f64> = starts
        .iter()
        .map(|&i| {
            let f = frame(x, i);
            20.0 * (f.iter().map(|v| v * v).sum::<f64>().sqrt() + EPS).log10()
        })
        .collect();
    let max = energies.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let kept: Vec<usize> = starts
        .iter()
        .zip(&energies)
        .filter(|(_, &e)| max - DYN_RANGE_DB - e < 0.0)
        .map(|(&i, _)| i)
        .collect();
    let ola = |s: &[f64]| -> Vec<f64> {
        if kept.is_empty() {
            return Vec::new();
        }
        let mut out = vec![0.0; (kept.len() - 1) * HOP + N_FRAME];
        for (j, &i) in kept.iter().enumerate() {
            for (o, v) in out[j * HOP..j * HOP + N_FRAME].iter_mut().zip(frame(s, i)) {
                *o += v;
            }
        }
        out
    };
    (ola(x), ola(y))
}

/// pystoi `stft` (Hann 256, hop 128, rfft 512), returned as `|X|^2` per frame.
fn stft_mag2(x: &[f64]) -> Vec<Vec<f64>> {
    let w = hanning(N_FRAME);
    let fft = FftPlanner::<f64>::new().plan_fft_forward(NFFT);
    (0..x.len().saturating_sub(N_FRAME))
        .step_by(HOP)
        .map(|i| {
            let mut buf = vec![Complex64::new(0.0, 0.0); NFFT];
            for (k, b) in buf.iter_mut().take(N_FRAME).enumerate() {
                *b = Complex64::new(w[k] * x[i + k], 0.0);
            }
            fft.process(&mut buf);
            buf[..=NFFT / 2].iter().map(|c| c.norm_sqr()).collect()
        })
        .collect()
}

/// pystoi `thirdoct`: `[lo, hi)` FFT-bin range of each 1/3-octave band.
fn third_octave_bins() -> Vec<(usize, usize)> {
    let f: Vec<f64> = (0..=NFFT / 2)
        .map(|k| k as f64 * STOI_FS as f64 / NFFT as f64)
        .collect();
    let nearest = |target: f64| -> usize {
        let mut best = 0;
        for (i, &fi) in f.iter().enumerate() {
            if (fi - target).powi(2) < (f[best] - target).powi(2) {
                best = i;
            }
        }
        best
    };
    (0..NUM_BANDS)
        .map(|k| {
            let k = k as f64;
            let lo = MIN_FREQ * 2f64.powf((2.0 * k - 1.0) / 6.0);
            let hi = MIN_FREQ * 2f64.powf((2.0 * k + 1.0) / 6.0);
            (nearest(lo), nearest(hi))
        })
        .collect()
}

fn gcd(a: u64, b: u64) -> u64 {
    if b == 0 {
        a
    } else {
        gcd(b, a % b)
    }
}

/// Modified Bessel function of the first kind, order 0 (power series).
fn bessel_i0(x: f64) -> f64 {
    let q = x * x / 4.0;
    let (mut sum, mut term, mut k) = (1.0, 1.0, 0.0);
    loop {
        k += 1.0;
        term *= q / (k * k);
        sum += term;
        if term < sum * 1e-17 {
            return sum;
        }
    }
}

/// pystoi `resample_oct(x, p, q)`: Octave-style Kaiser-windowed sinc anti-aliasing filter,
/// applied like `scipy.signal.resample_poly(x, p, q, window=h / sum(h))`.
///
/// Errors on a zero rate, a rate outside [`MIN_FS`]`..=`[`MAX_FS`], or reduced factors above
/// [`MAX_RESAMPLE_FACTOR`], which bounds the filter length and the output size (at most
/// `MAX_FS / MIN_FS` times the input).
pub fn resample_oct(x: &[f64], p: u32, q: u32) -> Result<Vec<f64>, StoiError> {
    if p == 0 || q == 0 {
        return Err(StoiError::InvalidSampleRate);
    }
    for fs in [p, q] {
        if !(MIN_FS..=MAX_FS).contains(&fs) {
            return Err(StoiError::UnsupportedSampleRate { fs });
        }
    }
    let g = gcd(p as u64, q as u64);
    let (up, down) = ((p as u64 / g) as usize, (q as u64 / g) as usize);
    if up.max(down) > MAX_RESAMPLE_FACTOR {
        return Err(StoiError::UnsupportedSampleRate { fs: q });
    }
    if up == 1 && down == 1 {
        return Ok(x.to_vec());
    }
    // _resample_window_oct
    let stopband = 1.0 / (2.0 * up.max(down) as f64);
    let roll_off = stopband / 10.0;
    let rejection_db = 60.0; // -20 * log10_rejection(-3)
    let l = ((rejection_db - 8.0) / (28.714 * roll_off)).ceil() as i64;
    let beta = 0.1102 * (rejection_db - 8.7);
    let len = (2 * l + 1) as usize;
    let i0b = bessel_i0(beta);
    let alpha = (len - 1) as f64 / 2.0;
    let mut h: Vec<f64> = (0..len)
        .map(|n| {
            let t = n as f64 - l as f64;
            let arg = 2.0 * stopband * t;
            let sinc = if arg == 0.0 {
                1.0
            } else {
                (std::f64::consts::PI * arg).sin() / (std::f64::consts::PI * arg)
            };
            let r = (n as f64 - alpha) / alpha;
            let kaiser = bessel_i0(beta * (1.0 - r * r).max(0.0).sqrt()) / i0b;
            kaiser * 2.0 * up as f64 * stopband * sinc
        })
        .collect();
    // resample_oct normalises to unit sum; resample_poly then multiplies by `up`.
    let sum: f64 = h.iter().sum();
    h.iter_mut().for_each(|v| *v = *v / sum * up as f64);

    let half_len = (len - 1) / 2;
    let n_in = x.len();
    let n_out = (n_in * up).div_ceil(down);
    Ok((0..n_out)
        .map(|m| {
            // y[m] = sum_k h[k] xu[m*down + half_len - k], xu = x upsampled by zero insertion.
            let c = m * down + half_len;
            let mut acc = 0.0;
            let mut k = c % up;
            while k < len && k <= c {
                let idx = (c - k) / up;
                if idx < n_in {
                    acc += h[k] * x[idx];
                }
                k += up;
            }
            acc
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_finite_empty_and_absurd_rate_inputs_are_errors() {
        let x: Vec<f64> = (0..48_000).map(|i| (i as f64 * 0.37).sin()).collect();
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut y = x.clone();
            y[1_000] = bad;
            assert_eq!(
                stoi(&x, &y, 48_000),
                Err(StoiError::NonFinite {
                    signal: "degraded",
                    index: 1_000
                })
            );
            assert_eq!(
                stoi(&y, &x, 48_000),
                Err(StoiError::NonFinite {
                    signal: "clean",
                    index: 1_000
                })
            );
        }
        assert_eq!(stoi(&[], &[], 48_000), Err(StoiError::Empty));
        // 999_983 Hz is prime: the reduced ratio to 10 kHz would need a ~72M-tap filter.
        for fs in [999_983, 10, 4_000_000] {
            assert_eq!(
                stoi(&x, &x, fs),
                Err(StoiError::UnsupportedSampleRate { fs })
            );
        }
        // Supported rates still resample.
        for fs in [48_000, 44_100, 16_000] {
            assert!(resample_oct(&x, STOI_FS, fs).is_ok(), "{fs}");
        }
    }

    #[test]
    fn zero_sample_rate_is_an_error() {
        let x = vec![0.1; 48_000];
        assert_eq!(stoi(&x, &x, 0), Err(StoiError::InvalidSampleRate));
    }

    #[test]
    fn third_octave_bins_match_pystoi() {
        // pystoi thirdoct(10000, 512, 15, 150): first and last bands.
        let b = third_octave_bins();
        assert_eq!(b[0], (7, 9));
        assert_eq!(b[14], (174, 219));
    }

    #[test]
    fn bessel_i0_known_values() {
        assert!((bessel_i0(0.0) - 1.0).abs() < 1e-15);
        assert!((bessel_i0(1.0) - 1.266_065_877_752_008_4).abs() < 1e-14);
    }

    #[test]
    fn identical_signals_score_one_and_length_is_checked() {
        let x: Vec<f64> = (0..20_000)
            .map(|i| ((i as f64) * 0.05).sin() * ((i as f64) * 0.001).sin())
            .collect();
        assert!((stoi(&x, &x, STOI_FS).unwrap() - 1.0).abs() < 1e-9);
        assert!(stoi(&x, &x[1..], STOI_FS).is_err());
        assert!(matches!(
            stoi(&x[..2_000], &x[..2_000], STOI_FS),
            Err(StoiError::TooShort { .. })
        ));
    }
}
