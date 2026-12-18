//! Interaural cues: ILD (broadband energy ratio) and ITD (band-limited GCC-PHAT with
//! continuous sub-sample peak refinement). See docs/metrics.md.

use rustfft::num_complex::Complex64;
use rustfft::FftPlanner;
use serde::{Deserialize, Serialize};

/// Interaural level difference `10 log10(E_L / E_R)` in dB (positive = louder on the left).
/// `None` if either channel is silent or holds a non-finite sample.
pub fn ild_db(left: &[f64], right: &[f64]) -> Option<f64> {
    if !all_finite(left) || !all_finite(right) {
        return None;
    }
    let el: f64 = left.iter().map(|v| v * v).sum();
    let er: f64 = right.iter().map(|v| v * v).sum();
    (el > 0.0 && er > 0.0).then(|| 10.0 * (el / er).log10())
}

/// GCC-PHAT settings.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ItdConfig {
    /// Lowest frequency used, Hz.
    pub band_lo_hz: f64,
    /// Highest frequency used, Hz.
    pub band_hi_hz: f64,
    /// Search range +-, microseconds (physiological ITD is below ~700 us).
    pub max_itd_us: f64,
    /// Tukey taper applied to both channels before the FFT, as the fraction of the window
    /// that is tapered (0 = rectangular, 1 = Hann). Suppresses the edge-truncation terms
    /// that otherwise bias the peak by up to a few us on short or periodic windows.
    pub taper: f64,
}

impl Default for ItdConfig {
    fn default() -> Self {
        Self {
            band_lo_hz: 200.0,
            band_hi_hz: 1_500.0,
            max_itd_us: 1_000.0,
            taper: 0.2,
        }
    }
}

/// Interaural time difference in microseconds: positive when the right channel lags the left
/// (source on the left). `None` if the band holds no energy in either channel, if either
/// channel holds a non-finite sample, or if the refined (continuous) correlation peak sits on
/// the `+-max_itd_us` limit (the true peak may lie outside it, so any value would be biased
/// toward the limit). The limit applies to the refined peak, not to the integer lag: a
/// 15.6 us peak inside a 20 us limit is accepted even though its nearest integer lag (1
/// sample = 20.8 us at 48 kHz) lies outside the limit.
///
/// Method: both channels are Tukey-tapered ([`ItdConfig::taper`]); linear (zero-padded) cross-spectrum `conj(L) R`, PHAT-weighted (unit magnitude)
/// and restricted to `[band_lo_hz, band_hi_hz]`; integer-lag peak from its inverse FFT within
/// `+-max_itd_us`; then the continuous band-limited correlation
/// `c(tau) = sum_k Re(P_k exp(j 2 pi k tau / N))` is maximised by golden-section search on
/// `[peak - 1, peak + 1]` samples clipped to `+-max_itd_us`, which is exact for a pure
/// fractional delay rather than a parabolic approximation.
pub fn itd_us(left: &[f64], right: &[f64], sample_rate: u32, cfg: &ItdConfig) -> Option<f64> {
    let n = left.len().min(right.len());
    if n < 2 || !all_finite(&left[..n]) || !all_finite(&right[..n]) {
        return None;
    }
    let nfft = (2 * n).next_power_of_two();
    let mut planner = FftPlanner::<f64>::new();
    let fwd = planner.plan_fft_forward(nfft);
    let w = tukey(n, cfg.taper);
    let to_spec = |x: &[f64]| {
        let mut buf: Vec<Complex64> = x[..n]
            .iter()
            .zip(&w)
            .map(|(&v, &w)| Complex64::new(v * w, 0.0))
            .collect();
        buf.resize(nfft, Complex64::new(0.0, 0.0));
        fwd.process(&mut buf);
        buf
    };
    let xl = to_spec(left);
    let xr = to_spec(right);

    let sr = sample_rate as f64;
    let k_lo = ((cfg.band_lo_hz / sr * nfft as f64).ceil() as usize).max(1);
    let k_hi = ((cfg.band_hi_hz / sr * nfft as f64).floor() as usize).min(nfft / 2 - 1);
    if k_lo > k_hi {
        return None;
    }
    let cross: Vec<Complex64> = (k_lo..=k_hi).map(|k| xl[k].conj() * xr[k]).collect();
    let peak_mag = cross.iter().map(|c| c.norm()).fold(0.0, f64::max);
    if peak_mag <= 0.0 {
        return None;
    }
    // PHAT: unit magnitude. Bins more than 120 dB (magnitude 1e-6) below the strongest band
    // bin carry only rounding noise and leakage; whitening would amplify them to full weight,
    // so they are dropped instead.
    let floor = peak_mag * PHAT_FLOOR;
    let phat: Vec<(usize, Complex64)> = cross
        .iter()
        .enumerate()
        .filter(|(_, c)| c.norm() > floor)
        .map(|(i, c)| (k_lo + i, c / c.norm()))
        .collect();

    // Integer-lag correlation via inverse FFT of the (Hermitian-extended) band spectrum.
    let mut spec = vec![Complex64::new(0.0, 0.0); nfft];
    for &(k, p) in &phat {
        spec[k] = p;
        spec[nfft - k] = p.conj();
    }
    planner.plan_fft_inverse(nfft).process(&mut spec);
    // Continuous limit in samples. The integer search extends one lag past it so that a peak
    // just inside the limit whose nearest integer lag lies outside is still found; a best
    // integer lag on that extended edge means the true peak is beyond the limit.
    let lim = cfg.max_itd_us * 1e-6 * sr;
    if !(lim.is_finite() && lim > 0.0) {
        return None;
    }
    let max_lag = (lim.ceil() as usize + 1).min(n - 1);
    let lag_at = |lag: isize| {
        let idx = if lag >= 0 {
            lag as usize
        } else {
            nfft - (-lag) as usize
        };
        spec[idx].re
    };
    let mut best = 0isize;
    for lag in -(max_lag as isize)..=(max_lag as isize) {
        if lag_at(lag) > lag_at(best) {
            best = lag;
        }
    }

    if best.unsigned_abs() == max_lag {
        return None;
    }

    // Continuous refinement on the exact band-limited correlation.
    let corr = |tau: f64| -> f64 {
        let w = std::f64::consts::TAU * tau / nfft as f64;
        phat.iter()
            .map(|&(k, p)| {
                let (s, c) = (w * k as f64).sin_cos();
                p.re * c - p.im * s
            })
            .sum()
    };
    let (mut a, mut b) = ((best as f64 - 1.0).max(-lim), (best as f64 + 1.0).min(lim));
    if a >= b {
        return None;
    }
    let g = (5f64.sqrt() - 1.0) / 2.0;
    let mut c = b - g * (b - a);
    let mut d = a + g * (b - a);
    let (mut fc, mut fd) = (corr(c), corr(d));
    while b - a > 1e-7 {
        if fc > fd {
            b = d;
            d = c;
            fd = fc;
            c = b - g * (b - a);
            fc = corr(c);
        } else {
            a = c;
            c = d;
            fc = fd;
            d = a + g * (b - a);
            fd = corr(d);
        }
    }
    let tau = 0.5 * (a + b);
    // A maximum pinned to the limit is a peak outside the search range.
    if lim - tau.abs() < LIMIT_TOL_SAMPLES {
        return None;
    }
    Some(tau / sr * 1e6)
}

/// Distance from the `+-max_itd_us` limit (samples) within which a refined peak counts as
/// pinned to it. Well above the 1e-7 golden-section tolerance, far below any real offset.
const LIMIT_TOL_SAMPLES: f64 = 1e-5;

/// Relative magnitude below which PHAT bins are dropped (see [`itd_us`]).
const PHAT_FLOOR: f64 = 1e-6;

fn all_finite(x: &[f64]) -> bool {
    x.iter().all(|v| v.is_finite())
}

/// Tukey window of length `n` with tapered fraction `alpha` (clamped to `[0, 1]`).
fn tukey(n: usize, alpha: f64) -> Vec<f64> {
    let alpha = alpha.clamp(0.0, 1.0);
    let ramp = alpha * (n.saturating_sub(1)) as f64 / 2.0;
    (0..n)
        .map(|i| {
            let edge = (i.min(n - 1 - i)) as f64;
            if ramp <= 0.0 || edge >= ramp {
                1.0
            } else {
                0.5 - 0.5 * (std::f64::consts::PI * edge / ramp).cos()
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ild_sign_and_silence() {
        assert!((ild_db(&[2.0, 2.0], &[1.0, 1.0]).unwrap() - 6.0206).abs() < 1e-3);
        assert_eq!(ild_db(&[0.0], &[1.0]), None);
    }

    #[test]
    fn itd_integer_delay_and_silence() {
        // Right = left delayed by 5 samples -> +104.17 us.
        let x: Vec<f64> = (0..4_800)
            .map(|i| ((i * 7919 % 1000) as f64 / 500.0) - 1.0)
            .collect();
        let mut r = vec![0.0; 5];
        r.extend_from_slice(&x[..x.len() - 5]);
        let itd = itd_us(&x, &r, 48_000, &ItdConfig::default()).unwrap();
        assert!((itd - 5.0 / 48_000.0 * 1e6).abs() < 1.0, "{itd}");
        let itd = itd_us(&r, &x, 48_000, &ItdConfig::default()).unwrap();
        assert!((itd + 5.0 / 48_000.0 * 1e6).abs() < 1.0, "{itd}");
        assert_eq!(
            itd_us(&[0.0; 100], &[0.0; 100], 48_000, &ItdConfig::default()),
            None
        );
    }

    #[test]
    fn non_finite_input_and_edge_peaks_give_none() {
        let x: Vec<f64> = (0..4_800)
            .map(|i| ((i * 7919 % 1000) as f64 / 500.0) - 1.0)
            .collect();
        let cfg = ItdConfig::default();
        let mut bad = x.clone();
        bad[100] = f64::NAN;
        assert_eq!(itd_us(&bad, &x, 48_000, &cfg), None);
        bad[100] = f64::INFINITY;
        assert_eq!(itd_us(&x, &bad, 48_000, &cfg), None);
        assert_eq!(ild_db(&bad, &x), None);
        // A 60-sample (1250 us) delay against a 200 us search range: the peak lands on the
        // range edge, which must be reported as unmeasurable, not as ~200 us.
        let mut r = vec![0.0; 60];
        r.extend_from_slice(&x[..x.len() - 60]);
        let narrow = ItdConfig {
            max_itd_us: 200.0,
            ..cfg
        };
        assert_eq!(itd_us(&x, &r, 48_000, &narrow), None);
        assert!(itd_us(
            &x,
            &r,
            48_000,
            &ItdConfig {
                max_itd_us: 2_000.0,
                ..cfg
            }
        )
        .is_some());
    }
}
