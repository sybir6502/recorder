//! Second-order IIR filters from the RBJ Audio EQ Cookbook, in transposed direct form II.

use std::f64::consts::PI;

/// Normalised biquad coefficients (`a0` = 1).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Coefs {
    /// Feed-forward coefficient for `x[n]`.
    pub b0: f32,
    /// Feed-forward coefficient for `x[n-1]`.
    pub b1: f32,
    /// Feed-forward coefficient for `x[n-2]`.
    pub b2: f32,
    /// Feedback coefficient for `y[n-1]`.
    pub a1: f32,
    /// Feedback coefficient for `y[n-2]`.
    pub a2: f32,
}

/// `cos(w0)` and `alpha` for a frequency, kept safely below Nyquist.
fn prepare(sample_rate: f32, freq: f32, q: f32) -> (f64, f64) {
    let sr = sample_rate.max(1.0) as f64;
    let f = (freq as f64).clamp(1.0, 0.49 * sr);
    let w0 = 2.0 * PI * f / sr;
    let q = (q as f64).max(0.01);
    (w0.cos(), w0.sin() / (2.0 * q))
}

impl Coefs {
    /// Passes the signal unchanged.
    pub const IDENTITY: Coefs = Coefs {
        b0: 1.0,
        b1: 0.0,
        b2: 0.0,
        a1: 0.0,
        a2: 0.0,
    };

    fn norm(b0: f64, b1: f64, b2: f64, a0: f64, a1: f64, a2: f64) -> Coefs {
        Coefs {
            b0: (b0 / a0) as f32,
            b1: (b1 / a0) as f32,
            b2: (b2 / a0) as f32,
            a1: (a1 / a0) as f32,
            a2: (a2 / a0) as f32,
        }
    }

    /// Low-pass, 12 dB/octave; `q` = 0.707 gives a Butterworth response (−3 dB at `freq`).
    pub fn low_pass(sample_rate: f32, freq: f32, q: f32) -> Coefs {
        let (c, a) = prepare(sample_rate, freq, q);
        Coefs::norm(
            (1.0 - c) / 2.0,
            1.0 - c,
            (1.0 - c) / 2.0,
            1.0 + a,
            -2.0 * c,
            1.0 - a,
        )
    }

    /// High-pass, 12 dB/octave; `q` = 0.707 gives a Butterworth response.
    pub fn high_pass(sample_rate: f32, freq: f32, q: f32) -> Coefs {
        let (c, a) = prepare(sample_rate, freq, q);
        Coefs::norm(
            (1.0 + c) / 2.0,
            -(1.0 + c),
            (1.0 + c) / 2.0,
            1.0 + a,
            -2.0 * c,
            1.0 - a,
        )
    }

    /// Bell boosting or cutting `gain_db` at `freq`.
    pub fn peak(sample_rate: f32, freq: f32, q: f32, gain_db: f32) -> Coefs {
        let (c, a) = prepare(sample_rate, freq, q);
        let g = 10f64.powf(gain_db as f64 / 40.0);
        Coefs::norm(
            1.0 + a * g,
            -2.0 * c,
            1.0 - a * g,
            1.0 + a / g,
            -2.0 * c,
            1.0 - a / g,
        )
    }

    /// Shelf changing everything below `freq` by `gain_db` (half the gain at `freq`).
    pub fn low_shelf(sample_rate: f32, freq: f32, q: f32, gain_db: f32) -> Coefs {
        let (c, a) = prepare(sample_rate, freq, q);
        let g = 10f64.powf(gain_db as f64 / 40.0);
        let s = 2.0 * g.sqrt() * a;
        Coefs::norm(
            g * ((g + 1.0) - (g - 1.0) * c + s),
            2.0 * g * ((g - 1.0) - (g + 1.0) * c),
            g * ((g + 1.0) - (g - 1.0) * c - s),
            (g + 1.0) + (g - 1.0) * c + s,
            -2.0 * ((g - 1.0) + (g + 1.0) * c),
            (g + 1.0) + (g - 1.0) * c - s,
        )
    }

    /// Shelf changing everything above `freq` by `gain_db` (half the gain at `freq`).
    pub fn high_shelf(sample_rate: f32, freq: f32, q: f32, gain_db: f32) -> Coefs {
        let (c, a) = prepare(sample_rate, freq, q);
        let g = 10f64.powf(gain_db as f64 / 40.0);
        let s = 2.0 * g.sqrt() * a;
        Coefs::norm(
            g * ((g + 1.0) + (g - 1.0) * c + s),
            -2.0 * g * ((g - 1.0) + (g + 1.0) * c),
            g * ((g + 1.0) + (g - 1.0) * c - s),
            (g + 1.0) - (g - 1.0) * c + s,
            2.0 * ((g - 1.0) - (g + 1.0) * c),
            (g + 1.0) - (g - 1.0) * c - s,
        )
    }

    /// Gain of the filter at `freq` (linear, not dB).
    pub fn magnitude(&self, sample_rate: f32, freq: f32) -> f32 {
        let w = 2.0 * PI * freq as f64 / sample_rate as f64;
        let (c1, s1) = (w.cos(), -w.sin());
        let (c2, s2) = ((2.0 * w).cos(), -(2.0 * w).sin());
        let (b0, b1, b2) = (self.b0 as f64, self.b1 as f64, self.b2 as f64);
        let (a1, a2) = (self.a1 as f64, self.a2 as f64);
        let nr = b0 + b1 * c1 + b2 * c2;
        let ni = b1 * s1 + b2 * s2;
        let dr = 1.0 + a1 * c1 + a2 * c2;
        let di = a1 * s1 + a2 * s2;
        ((nr * nr + ni * ni) / (dr * dr + di * di)).sqrt() as f32
    }
}

/// A biquad filter with its state. Coefficients can change between samples.
#[derive(Clone, Copy, Debug)]
pub struct Biquad {
    /// Current coefficients.
    pub coefs: Coefs,
    s1: f32,
    s2: f32,
}

impl Default for Biquad {
    fn default() -> Self {
        Biquad::new(Coefs::IDENTITY)
    }
}

impl Biquad {
    /// A filter with empty state.
    pub fn new(coefs: Coefs) -> Biquad {
        Biquad {
            coefs,
            s1: 0.0,
            s2: 0.0,
        }
    }

    /// Filters one sample.
    #[inline]
    pub fn process(&mut self, x: f32) -> f32 {
        let c = &self.coefs;
        let y = c.b0 * x + self.s1;
        self.s1 = c.b1 * x - c.a1 * y + self.s2;
        self.s2 = c.b2 * x - c.a2 * y;
        y
    }

    /// Filters a buffer in place.
    pub fn process_buf(&mut self, buf: &mut [f32]) {
        for x in buf {
            *x = self.process(*x);
        }
        self.flush();
    }

    /// Clears the state (silence in the past).
    pub fn reset(&mut self) {
        self.s1 = 0.0;
        self.s2 = 0.0;
    }

    /// Zeroes a decayed state, so silence does not leave slow denormal numbers behind,
    /// and recovers from a state that is no longer finite.
    pub fn flush(&mut self) {
        if !(self.s1.abs() > 1e-20 || self.s2.abs() > 1e-20)
            || !(self.s1.is_finite() && self.s2.is_finite())
        {
            self.reset();
        }
    }
}
