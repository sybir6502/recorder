//! 4× oversampling for waveshapers. A clipper makes harmonics far above half the sample
//! rate; at the normal rate they fold back as inharmonic noise (aliasing). Here the
//! signal is shaped at four times the rate and low-passed before it comes back down.
//!
//! Both filters are 8th-order Butterworth low-passes (four biquads), so the delay they
//! add is a few samples.

use std::f64::consts::PI;

use crate::{Biquad, Coefs};

/// How many times faster the shaper runs.
pub const FACTOR: usize = 4;
/// Biquads per filter (filter order / 2).
const SECTIONS: usize = 4;

/// An upsampler and a downsampler around a shaping function, for one channel.
#[derive(Clone, Copy, Debug)]
pub struct Oversampler {
    up: [Biquad; SECTIONS],
    down: [Biquad; SECTIONS],
}

impl Oversampler {
    /// Filters for `sample_rate` (the rate outside the oversampler).
    pub fn new(sample_rate: u32) -> Oversampler {
        let base = sample_rate.max(1) as f32;
        let cutoff = (0.42 * base).min(20_000.0);
        let fast = base * FACTOR as f32;
        let filter = || {
            std::array::from_fn(|k| {
                // Butterworth pole pairs: Q = 1 / (2 cos((2k + 1) π / 2N)).
                let n = 2 * SECTIONS;
                let q = 1.0 / (2.0 * (PI * (2 * k + 1) as f64 / (2 * n) as f64).cos());
                Biquad::new(Coefs::low_pass(fast, cutoff, q as f32))
            })
        };
        Oversampler {
            up: filter(),
            down: filter(),
        }
    }

    /// Runs `shape` at the higher rate on one sample, returns the shaped sample.
    #[inline]
    pub fn process(&mut self, x: f32, mut shape: impl FnMut(f32) -> f32) -> f32 {
        let mut y = 0.0;
        for i in 0..FACTOR {
            // Zero stuffing: the gain makes up for the zeros.
            let s = if i == 0 { x * FACTOR as f32 } else { 0.0 };
            let s = self.up.iter_mut().fold(s, |s, f| f.process(s));
            let s = shape(s);
            y = self.down.iter_mut().fold(s, |s, f| f.process(s));
        }
        y
    }

    /// Clears tiny or broken filter states; call once a block.
    pub fn flush(&mut self) {
        self.up
            .iter_mut()
            .chain(&mut self.down)
            .for_each(Biquad::flush);
    }

    /// Clears the filters (silence in the past).
    pub fn reset(&mut self) {
        self.up
            .iter_mut()
            .chain(&mut self.down)
            .for_each(Biquad::reset);
    }
}
