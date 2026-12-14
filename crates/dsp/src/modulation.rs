//! Chorus and flanger: the signal mixed with a copy whose delay a slow sine (LFO) sweeps.
//!
//! The chorus sweeps around 15 ms, so the copy sounds like a second, slightly detuned
//! player. The flanger sweeps between about 0.5 and 5 ms with feedback, a comb filter
//! whose notches move up and down ("jet plane"). [`StereoChorus`] reads two copies swept in
//! opposite directions, one per side, as the classic synthesizer choruses do: a mono
//! source becomes wide stereo.

use std::f32::consts::TAU;

use crate::drive::fix;

/// Slowest sweep, Hz.
pub const MIN_RATE_HZ: f32 = 0.05;
/// Fastest sweep, Hz.
pub const MAX_RATE_HZ: f32 = 5.0;
/// Strongest flanger feedback (either sign).
pub const MAX_FEEDBACK: f32 = 0.9;

/// Chorus knobs.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(default))]
pub struct ChorusSettings {
    /// Sweep speed, Hz ([`MIN_RATE_HZ`]..=[`MAX_RATE_HZ`]).
    pub rate_hz: f32,
    /// Sweep width, 0..=1.
    pub depth: f32,
    /// Share of the delayed copy, 0 (dry) ..= 1 (copy only).
    pub mix: f32,
}

impl Default for ChorusSettings {
    fn default() -> Self {
        ChorusSettings {
            rate_hz: 0.8,
            depth: 0.5,
            mix: 0.5,
        }
    }
}

impl ChorusSettings {
    /// The settings with every value in range (non-finite values become defaults).
    pub fn clamped(&self) -> ChorusSettings {
        let d = ChorusSettings::default();
        ChorusSettings {
            rate_hz: fix(self.rate_hz, d.rate_hz, MIN_RATE_HZ, MAX_RATE_HZ),
            depth: fix(self.depth, d.depth, 0.0, 1.0),
            mix: fix(self.mix, d.mix, 0.0, 1.0),
        }
    }
}

/// Flanger knobs.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(default))]
pub struct FlangerSettings {
    /// Sweep speed, Hz ([`MIN_RATE_HZ`]..=[`MAX_RATE_HZ`]).
    pub rate_hz: f32,
    /// Sweep width, 0..=1.
    pub depth: f32,
    /// Feedback, −[`MAX_FEEDBACK`]..=[`MAX_FEEDBACK`]: stronger, more metallic.
    pub feedback: f32,
    /// Share of the delayed copy, 0..=1.
    pub mix: f32,
}

impl Default for FlangerSettings {
    fn default() -> Self {
        FlangerSettings {
            rate_hz: 0.25,
            depth: 0.7,
            feedback: 0.5,
            mix: 0.5,
        }
    }
}

impl FlangerSettings {
    /// The settings with every value in range (non-finite values become defaults).
    pub fn clamped(&self) -> FlangerSettings {
        let d = FlangerSettings::default();
        FlangerSettings {
            rate_hz: fix(self.rate_hz, d.rate_hz, MIN_RATE_HZ, MAX_RATE_HZ),
            depth: fix(self.depth, d.depth, 0.0, 1.0),
            feedback: fix(self.feedback, d.feedback, -MAX_FEEDBACK, MAX_FEEDBACK),
            mix: fix(self.mix, d.mix, 0.0, 1.0),
        }
    }
}

/// A delay line read at a fractional, moving position, with a sine LFO.
struct Sweep {
    line: Vec<f32>,
    pos: usize,
    phase: f32,
    sample_rate: f32,
}

impl Sweep {
    fn new(sample_rate: u32, longest_ms: f32) -> Sweep {
        let sr = sample_rate.max(1) as f32;
        Sweep {
            line: vec![0.0; (longest_ms / 1000.0 * sr) as usize + 4],
            pos: 0,
            phase: 0.0,
            sample_rate: sr,
        }
    }

    /// The LFO, 0..=1, advanced by one sample at `rate_hz`.
    #[inline]
    fn lfo(&mut self, rate_hz: f32) -> f32 {
        self.phase += rate_hz / self.sample_rate;
        if self.phase >= 1.0 {
            self.phase -= 1.0;
        }
        0.5 + 0.5 * (TAU * self.phase).sin()
    }

    /// The sample written `ms` ago (linear interpolation).
    #[inline]
    fn read(&self, ms: f32) -> f32 {
        let len = self.line.len();
        let back = (ms / 1000.0 * self.sample_rate).clamp(1.0, (len - 2) as f32);
        let whole = back as usize;
        let frac = back - whole as f32;
        let i0 = (self.pos + len - whole) % len;
        let i1 = (i0 + len - 1) % len;
        self.line[i0] + (self.line[i1] - self.line[i0]) * frac
    }

    #[inline]
    fn write(&mut self, x: f32) {
        self.line[self.pos] = if x.is_finite() { x } else { 0.0 };
        self.pos = (self.pos + 1) % self.line.len();
    }

    fn reset(&mut self) {
        self.line.fill(0.0);
    }
}

/// A chorus for one channel.
pub struct Chorus {
    settings: ChorusSettings,
    sweep: Sweep,
}

impl Chorus {
    /// A chorus with default settings; allocates its buffer.
    pub fn new(sample_rate: u32) -> Chorus {
        Chorus {
            settings: ChorusSettings::default(),
            sweep: Sweep::new(sample_rate, 30.0),
        }
    }

    /// Current settings (clamped).
    pub fn settings(&self) -> ChorusSettings {
        self.settings
    }

    /// Applies new settings.
    pub fn set(&mut self, settings: &ChorusSettings) {
        self.settings = settings.clamped();
    }

    /// Clears the delay line.
    pub fn reset(&mut self) {
        self.sweep.reset();
    }

    /// Processes a buffer in place.
    pub fn process(&mut self, buf: &mut [f32]) {
        let s = self.settings;
        for x in buf.iter_mut() {
            let ms = 15.0 + s.depth * 8.0 * (self.sweep.lfo(s.rate_hz) - 0.5);
            let wet = self.sweep.read(ms);
            self.sweep.write(*x);
            *x += (wet - *x) * s.mix;
        }
    }
}

/// A chorus that makes stereo from mono: the left side hears one copy, the right side
/// another swept in the opposite direction.
pub struct StereoChorus {
    settings: ChorusSettings,
    sweep: Sweep,
}

impl StereoChorus {
    /// A stereo chorus with default settings; allocates its buffer.
    pub fn new(sample_rate: u32) -> StereoChorus {
        StereoChorus {
            settings: ChorusSettings::default(),
            sweep: Sweep::new(sample_rate, 30.0),
        }
    }

    /// Current settings (clamped).
    pub fn settings(&self) -> ChorusSettings {
        self.settings
    }

    /// Applies new settings.
    pub fn set(&mut self, settings: &ChorusSettings) {
        self.settings = settings.clamped();
    }

    /// Clears the delay line.
    pub fn reset(&mut self) {
        self.sweep.reset();
    }

    /// Processes a stereo pair in place (the shorter length is used). The copies are
    /// taken from the sum of both sides, each side keeps its own dry signal.
    pub fn process(&mut self, l: &mut [f32], r: &mut [f32]) {
        let s = self.settings;
        for (xl, xr) in l.iter_mut().zip(r.iter_mut()) {
            let sweep = s.depth * 8.0 * (self.sweep.lfo(s.rate_hz) - 0.5);
            let wet_l = self.sweep.read(15.0 + sweep);
            let wet_r = self.sweep.read(15.0 - sweep);
            self.sweep.write(0.5 * (*xl + *xr));
            *xl += (wet_l - *xl) * s.mix;
            *xr += (wet_r - *xr) * s.mix;
        }
    }
}

/// A flanger for one channel.
pub struct Flanger {
    settings: FlangerSettings,
    sweep: Sweep,
}

impl Flanger {
    /// A flanger with default settings; allocates its buffer.
    pub fn new(sample_rate: u32) -> Flanger {
        Flanger {
            settings: FlangerSettings::default(),
            sweep: Sweep::new(sample_rate, 10.0),
        }
    }

    /// Current settings (clamped).
    pub fn settings(&self) -> FlangerSettings {
        self.settings
    }

    /// Applies new settings.
    pub fn set(&mut self, settings: &FlangerSettings) {
        self.settings = settings.clamped();
    }

    /// Clears the delay line.
    pub fn reset(&mut self) {
        self.sweep.reset();
    }

    /// Processes a buffer in place.
    pub fn process(&mut self, buf: &mut [f32]) {
        let s = self.settings;
        for x in buf.iter_mut() {
            let ms = 0.5 + s.depth * 4.5 * self.sweep.lfo(s.rate_hz);
            let wet = self.sweep.read(ms);
            self.sweep.write(*x + wet * s.feedback);
            *x += (wet - *x) * s.mix;
        }
    }
}
