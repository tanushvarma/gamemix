//! Rust STOI vs pystoi 0.4.1 golden values (fixtures: `scripts/gen_stoi_fixtures.py`).
//! Signals are regenerated here from the same closed-form formulas; energy checksums prove
//! both generators agree before the scores are compared.

use std::f64::consts::PI;

use dsp_eval::stoi::stoi;

/// Agreement required with pystoi (brief allows 1e-3; the port is exact to ~1e-15, so a
/// tighter bound catches regressions while leaving room for cross-platform libm ulps).
const TOL: f64 = 1e-6;

fn lcg_noise(n: usize, seed: u64) -> Vec<f64> {
    let mut state = (seed & 0xFFFF_FFFF) as u32;
    (0..n)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            state as f64 / 2_147_483_648.0 - 1.0
        })
        .collect()
}

fn clean(fs: f64, n: usize, seed: u64) -> Vec<f64> {
    let noise = lcg_noise(n, seed);
    (0..n)
        .map(|i| {
            let t = i as f64 / fs;
            let s = (2.0 * PI * 3.0 * t).sin();
            let env = if s > 0.0 { s * s } else { 0.0 };
            let mut v = 0.0;
            for h in 1..=10 {
                let f = 130.0 * h as f64;
                if f < fs / 2.0 {
                    v += (2.0 * PI * f * t + 0.7 * h as f64).sin() / h as f64;
                }
            }
            let burst = if (2.0 * PI * 1.5 * t).sin() > 0.6 {
                0.3 * noise[i]
            } else {
                0.0
            };
            0.25 * env * (v + burst)
        })
        .collect()
}

fn degrade(x: &[f64], fs: f64, kind: &str, param: f64, seed: u64) -> Vec<f64> {
    let n = x.len();
    match kind {
        "identity" => x.to_vec(),
        "scale" => x.iter().map(|v| v * param).collect(),
        "noise" => {
            let w = lcg_noise(n, seed);
            let ex: f64 = x.iter().map(|v| v * v).sum();
            let ew: f64 = w.iter().map(|v| v * v).sum();
            let a = (ex / ew / 10f64.powf(param / 10.0)).sqrt();
            x.iter().zip(&w).map(|(v, w)| v + a * w).collect()
        }
        "duck" => {
            let period = (0.15 * fs) as usize;
            x.iter()
                .enumerate()
                .map(|(i, v)| {
                    if (i / period).is_multiple_of(2) {
                        *v
                    } else {
                        v * param
                    }
                })
                .collect()
        }
        "onepole" => {
            let mut prev = 0.0;
            x.iter()
                .map(|v| {
                    prev = param * prev + (1.0 - param) * v;
                    prev
                })
                .collect()
        }
        other => panic!("unknown fixture kind {other}"),
    }
}

fn energy(x: &[f64]) -> f64 {
    x.iter().map(|v| v * v).sum()
}

#[test]
fn rust_stoi_matches_pystoi_golden_values() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/stoi_golden.json"
    );
    let doc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let cases = doc["cases"].as_array().unwrap();
    assert!(cases.len() >= 8);
    let mut worst = 0.0f64;
    for c in cases {
        let name = c["name"].as_str().unwrap();
        let fs = c["fs"].as_u64().unwrap() as u32;
        let n = c["n"].as_u64().unwrap() as usize;
        let x = clean(fs as f64, n, c["clean_seed"].as_u64().unwrap());
        let y = degrade(
            &x,
            fs as f64,
            c["kind"].as_str().unwrap(),
            c["param"].as_f64().unwrap(),
            c["noise_seed"].as_u64().unwrap(),
        );
        for (sig, key) in [(&x, "clean_energy"), (&y, "degraded_energy")] {
            let want = c[key].as_f64().unwrap();
            assert!(
                (energy(sig) - want).abs() <= 1e-9 * want.max(1.0),
                "{name}: {key} {} != fixture {want} (generator drift)",
                energy(sig)
            );
        }
        let want = c["stoi"].as_f64().unwrap();
        let got = stoi(&x, &y, fs).unwrap();
        let err = (got - want).abs();
        worst = worst.max(err);
        eprintln!("{name:>18}: rust {got:.6} pystoi {want:.6} |err| {err:.2e}");
        assert!(err <= TOL, "{name}: rust {got} vs pystoi {want}");
    }
    eprintln!("worst |rust - pystoi| = {worst:.2e}");
}
