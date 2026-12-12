//! Band-limited fractional-position reader: polyphase windowed sinc (Kaiser window),
//! used to play a stream at a rate slightly different from the one it was recorded at.

/// Filter length. The read position needs `HALF` frames on each side of it.
pub const TAPS: usize = 32;
pub const HALF: usize = TAPS / 2;
const PHASES: usize = 256;
/// Cutoff relative to Nyquist; flat (< 0.1 dB) to about 20 kHz at 48 kHz.
const CUTOFF: f64 = 0.92;
const BETA: f64 = 8.0;

pub struct SincTable {
    /// `(PHASES + 1) × TAPS` coefficients; row `p` is for fractional offset `p / PHASES`.
    coef: Vec<f32>,
}

fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    let q = x * x / 4.0;
    for k in 1..50 {
        term *= q / (k * k) as f64;
        sum += term;
        if term < 1e-12 * sum {
            break;
        }
    }
    sum
}

impl Default for SincTable {
    fn default() -> Self {
        Self::new()
    }
}

impl SincTable {
    pub fn new() -> SincTable {
        let mut coef = vec![0.0f32; (PHASES + 1) * TAPS];
        let norm = bessel_i0(BETA);
        for p in 0..=PHASES {
            let frac = p as f64 / PHASES as f64;
            let row = &mut coef[p * TAPS..(p + 1) * TAPS];
            let mut sum = 0.0;
            for (k, c) in row.iter_mut().enumerate() {
                // Distance of tap k from the read position: tap 0 is frame `i - HALF + 1`.
                let d = k as f64 - (HALF as f64 - 1.0) - frac;
                let x = std::f64::consts::PI * CUTOFF * d;
                let sinc = if x.abs() < 1e-12 { 1.0 } else { x.sin() / x };
                let w = d / HALF as f64;
                let win = if w.abs() >= 1.0 {
                    0.0
                } else {
                    bessel_i0(BETA * (1.0 - w * w).sqrt()) / norm
                };
                let v = sinc * win;
                *c = v as f32;
                sum += v;
            }
            // Unity DC gain for every phase.
            for c in row.iter_mut() {
                *c = (*c as f64 / sum) as f32;
            }
        }
        SincTable { coef }
    }

    /// The `TAPS` weights for fractional offset `frac` (`0 <= frac < 1`), applied to frames
    /// `i - HALF + 1 ..= i + HALF`. Lets several channels share one coefficient lookup.
    #[inline]
    pub fn weights(&self, frac: f64, out: &mut [f32; TAPS]) {
        let pf = frac * PHASES as f64;
        let p = (pf as usize).min(PHASES - 1);
        let t = (pf - p as f64) as f32;
        let a = &self.coef[p * TAPS..(p + 1) * TAPS];
        let b = &self.coef[(p + 1) * TAPS..(p + 2) * TAPS];
        for k in 0..TAPS {
            out[k] = a[k] + (b[k] - a[k]) * t;
        }
    }

    /// Interpolates at `i + frac` (`0 <= frac < 1`). `at(j)` returns frame `j`'s sample;
    /// it is called for `j` in `i - HALF + 1 ..= i + HALF`.
    #[inline]
    pub fn interpolate(&self, i: u64, frac: f64, at: impl Fn(u64) -> f32) -> f32 {
        let pf = frac * PHASES as f64;
        let p = (pf as usize).min(PHASES - 1);
        let t = (pf - p as f64) as f32;
        let a = &self.coef[p * TAPS..(p + 1) * TAPS];
        let b = &self.coef[(p + 1) * TAPS..(p + 2) * TAPS];
        let first = i.wrapping_sub(HALF as u64 - 1);
        let mut acc = 0.0f32;
        for k in 0..TAPS {
            let c = a[k] + (b[k] - a[k]) * t;
            acc += c * at(first.wrapping_add(k as u64));
        }
        acc
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn err_db(freq: f64) -> f64 {
        let t = SincTable::new();
        let w = 2.0 * std::f64::consts::PI * freq / 48_000.0;
        let sig = |j: u64| (w * j as f64).sin() as f32;
        let mut worst = 0.0f64;
        for step in 0..1000 {
            let pos = 1000.0 + step as f64 * 0.731;
            let i = pos.floor() as u64;
            let got = t.interpolate(i, pos - i as f64, sig) as f64;
            worst = worst.max((got - (w * pos).sin()).abs());
        }
        20.0 * worst.log10()
    }

    #[test]
    fn interpolation_is_accurate_in_the_audio_band() {
        assert!(err_db(100.0) < -80.0, "{}", err_db(100.0));
        assert!(err_db(1000.0) < -80.0, "{}", err_db(1000.0));
        assert!(err_db(10_000.0) < -60.0, "{}", err_db(10_000.0));
        // Close to the top of the band the passband ripple is still under ~0.1 dB.
        assert!(err_db(18_000.0) < -35.0, "{}", err_db(18_000.0));
    }

    #[test]
    fn dc_passes_unchanged() {
        let t = SincTable::new();
        for f in [0.0, 0.25, 0.5, 0.999] {
            assert!((t.interpolate(100, f, |_| 0.5) - 0.5).abs() < 1e-6);
        }
    }
}
