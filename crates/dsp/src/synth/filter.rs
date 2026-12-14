//! Voltage-controlled filters: cutoff and resonance are given every sample, so envelopes
//! and LFOs can sweep them without zipper noise.
//!
//! Both use the trapezoidal ("zero-delay feedback") form, which keeps the response of the
//! analog circuit up to high cutoffs and stays stable while the cutoff moves.

use std::f32::consts::PI;

use crate::drive::fix;

/// Lowest cutoff, Hz.
pub const MIN_CUTOFF_HZ: f32 = 5.0;
/// Highest cutoff as a share of the sample rate.
const MAX_CUTOFF: f32 = 0.45;
/// Ladder feedback at full resonance: a bit above 4, where it starts to oscillate.
const LADDER_MAX_K: f32 = 4.2;
/// Share of the bass the ladder loses at high resonance that is made up at its input.
const LADDER_MAKEUP: f32 = 0.5;
/// Smallest SVF damping (1 / Q): Q = 20 at full resonance.
const SVF_MIN_K: f32 = 0.05;

/// The prewarped integrator gain for a cutoff.
#[inline]
fn prewarp(cutoff_hz: f32, sample_rate: f32) -> f32 {
    let f = fix(cutoff_hz, 1000.0, MIN_CUTOFF_HZ, MAX_CUTOFF * sample_rate);
    (PI * f / sample_rate).tan()
}

/// Ladder output.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum LadderMode {
    /// 24 dB/octave: the full four-stage ladder.
    #[default]
    LowPass24,
    /// 12 dB/octave: taken after the second stage; brighter, still resonant.
    LowPass12,
}

/// A four-stage transistor-ladder low-pass (the classic 24 dB/octave synth filter).
///
/// The input of the ladder saturates (`tanh`), so loud input and high resonance
/// distort softly and the self-oscillation near full resonance stays bounded. Like the
/// original, resonance thins the bass; half of that loss is made up.
#[derive(Clone, Copy, Debug)]
pub struct Ladder {
    sample_rate: f32,
    mode: LadderMode,
    drive: f32,
    s: [f32; 4],
}

impl Ladder {
    /// A ladder for `sample_rate`, 24 dB/octave, drive 1.
    pub fn new(sample_rate: u32) -> Ladder {
        Ladder {
            sample_rate: sample_rate.max(1) as f32,
            mode: LadderMode::default(),
            drive: 1.0,
            s: [0.0; 4],
        }
    }

    /// Output slope.
    pub fn set_mode(&mut self, mode: LadderMode) {
        self.mode = mode;
    }

    /// Current output slope.
    pub fn mode(&self) -> LadderMode {
        self.mode
    }

    /// Input saturation, 0.1..=10: quiet signals pass at the same level, loud ones clip at
    /// about 1 / `drive`.
    pub fn set_drive(&mut self, drive: f32) {
        self.drive = fix(drive, 1.0, 0.1, 10.0);
    }

    /// Clears the filter.
    pub fn reset(&mut self) {
        self.s = [0.0; 4];
    }

    /// Clears tiny (denormal) states; call once a block.
    pub fn flush(&mut self) {
        if self.s.iter().all(|s| s.abs() < 1e-20) {
            self.s = [0.0; 4];
        }
    }

    /// Filters one sample. `resonance` 0..=1 (self-oscillates near 1).
    #[inline]
    pub fn process(&mut self, x: f32, cutoff_hz: f32, resonance: f32) -> f32 {
        let g = prewarp(cutoff_hz, self.sample_rate);
        let big_g = g / (1.0 + g);
        let k = LADDER_MAX_K * fix(resonance, 0.0, 0.0, 1.0);
        let x = if x.is_finite() { x } else { 0.0 } * (1.0 + LADDER_MAKEUP * k);
        // Each stage is y = G·in + s / (1 + g); solving the loop for the last stage:
        // y4 = (G⁴·u + S) with u = x − k·y4.
        let free = self.s.map(|s| s * (1.0 - big_g));
        let g2 = big_g * big_g;
        let sum = g2 * big_g * free[0] + g2 * free[1] + big_g * free[2] + free[3];
        let g4 = g2 * g2;
        let y4 = (g4 * x + sum) / (1.0 + k * g4);
        let d = self.drive;
        let mut v = ((x - k * y4) * d).tanh() / d;
        let mut out = [0.0; 4];
        for (s, o) in self.s.iter_mut().zip(&mut out) {
            let a = (v - *s) * big_g;
            v = a + *s;
            *s = v + a;
            *o = v;
        }
        let y = match self.mode {
            LadderMode::LowPass24 => out[3],
            LadderMode::LowPass12 => out[1],
        };
        if y.is_finite() {
            y
        } else {
            self.reset();
            0.0
        }
    }
}

/// State-variable filter output.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum SvfMode {
    /// 12 dB/octave low-pass.
    #[default]
    LowPass,
    /// Band-pass, peak level 1 (at the cutoff).
    BandPass,
    /// 12 dB/octave high-pass.
    HighPass,
    /// Band-reject: everything but the cutoff.
    Notch,
}

/// A 12 dB/octave state-variable filter (the smoother "two-pole" synth filter), linear,
/// with low-, band-, high-pass and notch outputs. Resonance up to Q = 20 rings strongly
/// but does not self-oscillate; the resonant peak is Q times louder than the input.
#[derive(Clone, Copy, Debug)]
pub struct Svf {
    sample_rate: f32,
    mode: SvfMode,
    ic1: f32,
    ic2: f32,
}

impl Svf {
    /// A low-pass for `sample_rate`.
    pub fn new(sample_rate: u32) -> Svf {
        Svf {
            sample_rate: sample_rate.max(1) as f32,
            mode: SvfMode::default(),
            ic1: 0.0,
            ic2: 0.0,
        }
    }

    /// Which output to use.
    pub fn set_mode(&mut self, mode: SvfMode) {
        self.mode = mode;
    }

    /// Current output.
    pub fn mode(&self) -> SvfMode {
        self.mode
    }

    /// Clears the filter.
    pub fn reset(&mut self) {
        self.ic1 = 0.0;
        self.ic2 = 0.0;
    }

    /// Clears tiny (denormal) states; call once a block.
    pub fn flush(&mut self) {
        if self.ic1.abs() < 1e-20 && self.ic2.abs() < 1e-20 {
            self.reset();
        }
    }

    /// Filters one sample. `resonance` 0..=1: 0 is Q = 0.5 (no peak), 1 is Q = 20.
    #[inline]
    pub fn process(&mut self, x: f32, cutoff_hz: f32, resonance: f32) -> f32 {
        let x = if x.is_finite() { x } else { 0.0 };
        let g = prewarp(cutoff_hz, self.sample_rate);
        let k = 2.0 - (2.0 - SVF_MIN_K) * fix(resonance, 0.0, 0.0, 1.0);
        let a1 = 1.0 / (1.0 + g * (g + k));
        let a2 = g * a1;
        let a3 = g * a2;
        let v3 = x - self.ic2;
        let band = a1 * self.ic1 + a2 * v3;
        let low = self.ic2 + a2 * self.ic1 + a3 * v3;
        self.ic1 = 2.0 * band - self.ic1;
        self.ic2 = 2.0 * low - self.ic2;
        let y = match self.mode {
            SvfMode::LowPass => low,
            SvfMode::BandPass => k * band,
            SvfMode::HighPass => x - k * band - low,
            SvfMode::Notch => x - k * band,
        };
        if y.is_finite() {
            y
        } else {
            self.reset();
            0.0
        }
    }
}
