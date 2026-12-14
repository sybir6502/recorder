//! Low-frequency oscillator for vibrato, tremolo, filter sweeps and pulse-width modulation.

use std::f32::consts::TAU;

use super::noise::{Noise, NoiseColor};
use crate::drive::fix;

/// Slowest and fastest LFO, Hz.
pub const RATE_RANGE: (f32, f32) = (0.01, 50.0);
/// Longest fade-in, seconds.
pub const MAX_DELAY_S: f32 = 10.0;

/// LFO waveform.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum LfoShape {
    /// Smooth vibrato.
    #[default]
    Sine,
    /// Even sweep up and down.
    Triangle,
    /// Rises, then drops.
    SawUp,
    /// Drops, then rises.
    SawDown,
    /// Jumps between the extremes (trill).
    Square,
    /// A new random value each cycle, held (sample & hold).
    SampleHold,
    /// A new random value each cycle, glided to.
    Smooth,
}

/// LFO knobs.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(default))]
pub struct LfoSettings {
    /// Waveform.
    pub shape: LfoShape,
    /// Speed, Hz ([`RATE_RANGE`]); for tempo sync the program converts beats to hertz.
    pub rate_hz: f32,
    /// Fade-in after [`Lfo::retrigger`], seconds (0..=[`MAX_DELAY_S`]): vibrato that
    /// comes in only on held notes.
    pub delay_s: f32,
}

impl Default for LfoSettings {
    fn default() -> Self {
        LfoSettings {
            shape: LfoShape::Sine,
            rate_hz: 5.0,
            delay_s: 0.0,
        }
    }
}

impl LfoSettings {
    /// The settings with every value in range (non-finite values become defaults).
    pub fn clamped(&self) -> LfoSettings {
        let d = LfoSettings::default();
        LfoSettings {
            shape: self.shape,
            rate_hz: fix(self.rate_hz, d.rate_hz, RATE_RANGE.0, RATE_RANGE.1),
            delay_s: fix(self.delay_s, d.delay_s, 0.0, MAX_DELAY_S),
        }
    }
}

/// One LFO, output −1..=1. Free-running, or restarted per note with
/// [`Lfo::retrigger`] (key sync).
#[derive(Clone, Copy, Debug)]
pub struct Lfo {
    settings: LfoSettings,
    sample_rate: f32,
    phase: f32,
    dt: f32,
    fade: f32,
    fade_step: f32,
    noise: Noise,
    /// Random values: the one glided from and the current one.
    random: (f32, f32),
}

impl Lfo {
    /// A free-running LFO with default settings; `seed` makes its random shapes differ
    /// from other LFOs'.
    pub fn new(sample_rate: u32, seed: u32) -> Lfo {
        let mut lfo = Lfo {
            settings: LfoSettings::default(),
            sample_rate: sample_rate.max(1) as f32,
            phase: 0.0,
            dt: 0.0,
            fade: 1.0,
            fade_step: 1.0,
            noise: Noise::new(NoiseColor::White, seed),
            random: (0.0, 0.0),
        };
        lfo.set(&LfoSettings::default());
        lfo.random.1 = lfo.noise.white();
        lfo
    }

    /// Current settings (clamped).
    pub fn settings(&self) -> LfoSettings {
        self.settings
    }

    /// Applies new settings; the phase continues.
    pub fn set(&mut self, settings: &LfoSettings) {
        let s = settings.clamped();
        self.settings = s;
        self.dt = s.rate_hz / self.sample_rate;
        self.fade_step = if s.delay_s > 0.0 {
            1.0 / (s.delay_s * self.sample_rate)
        } else {
            1.0
        };
    }

    /// Restarts the cycle and the fade-in (at a new note).
    pub fn retrigger(&mut self) {
        self.phase = 0.0;
        self.fade = 0.0;
    }

    /// Current phase, 0..1.
    pub fn phase(&self) -> f32 {
        self.phase
    }

    /// Sets the phase (0..1), e.g. to spread the LFOs of several voices.
    pub fn set_phase(&mut self, phase: f32) {
        if phase.is_finite() {
            self.phase = phase.rem_euclid(1.0);
        }
    }

    /// Advances one sample and returns the value.
    #[inline]
    pub fn tick(&mut self) -> f32 {
        let p = self.phase;
        let y = match self.settings.shape {
            LfoShape::Sine => (TAU * p).sin(),
            // Starts at 0 going up, like the sine.
            LfoShape::Triangle => 1.0 - 4.0 * ((p + 0.25).rem_euclid(1.0) - 0.5).abs(),
            LfoShape::SawUp => 2.0 * p - 1.0,
            LfoShape::SawDown => 1.0 - 2.0 * p,
            LfoShape::Square => {
                if p < 0.5 {
                    1.0
                } else {
                    -1.0
                }
            }
            LfoShape::SampleHold => self.random.1,
            LfoShape::Smooth => {
                let t = 0.5 - 0.5 * (std::f32::consts::PI * p).cos();
                self.random.0 + (self.random.1 - self.random.0) * t
            }
        };
        self.phase += self.dt;
        if self.phase >= 1.0 {
            self.phase -= 1.0;
            self.random = (self.random.1, self.noise.white());
        }
        let y = y * self.fade;
        self.fade = (self.fade + self.fade_step).min(1.0);
        y
    }
}
