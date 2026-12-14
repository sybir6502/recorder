//! Guitar drive pedals: clean boost, overdrive, distortion, fuzz and octave fuzz.
//!
//! Each is a filter before the clipper (it decides which frequencies distort first), a
//! clipper running at 4× the rate ([`crate::oversample`]), a tone control after it and an
//! output level. Every pedal has the same three knobs: drive, tone and level.
//!
//! - Boost: clean gain, no clipping; tone tilts the treble.
//! - Overdrive: soft clipping of the mids and treble with the clean signal blended in, so
//!   the bass stays tight (in the spirit of the classic green pedals).
//! - Distortion: hard clipping of the full range, much more gain.
//! - Fuzz: very high gain into a lopsided clipper, near a square wave.
//! - Octave fuzz: the signal is rectified before the fuzz, which adds the octave above.

use crate::oversample::Oversampler;
use crate::{Biquad, Coefs, db_to_gain};

/// Lowest output level, dB.
pub const MIN_LEVEL_DB: f32 = -30.0;
/// Highest output level, dB.
pub const MAX_LEVEL_DB: f32 = 12.0;
/// Time constant of knob changes.
const SMOOTH_S: f32 = 0.02;

/// Which pedal a [`Drive`] is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DriveKind {
    /// Clean boost.
    Boost,
    /// Soft clipping, clean signal blended in.
    Overdrive,
    /// Hard clipping.
    Distortion,
    /// Lopsided clipping at very high gain.
    Fuzz,
    /// Rectified fuzz: adds the octave above.
    OctaveFuzz,
}

impl DriveKind {
    /// Gain before the clipper at drive 0 and drive 1, dB.
    fn gain_range(self) -> (f32, f32) {
        match self {
            DriveKind::Boost => (0.0, 24.0),
            DriveKind::Overdrive => (6.0, 42.0),
            DriveKind::Distortion => (12.0, 50.0),
            DriveKind::Fuzz => (20.0, 60.0),
            DriveKind::OctaveFuzz => (10.0, 46.0),
        }
    }

    /// Output scaling at level 0 dB: clipped signals peak near 1, a guitar much lower.
    fn makeup(self) -> f32 {
        match self {
            DriveKind::Boost => 1.0,
            _ => 0.25,
        }
    }

    /// High-pass before the clipper, Hz.
    fn pre_hz(self) -> f32 {
        match self {
            DriveKind::Boost => 20.0,
            DriveKind::Overdrive => 600.0,
            DriveKind::Distortion => 90.0,
            DriveKind::Fuzz => 40.0,
            DriveKind::OctaveFuzz => 120.0,
        }
    }

    /// The clipper.
    #[inline]
    fn shape(self, s: f32) -> f32 {
        match self {
            DriveKind::Boost => s,
            DriveKind::Overdrive => s.tanh(),
            DriveKind::Distortion => {
                let c = s.clamp(-1.0, 1.0);
                1.5 * c - 0.5 * c * c * c
            }
            // The bias makes the wave lopsided: even harmonics, the "fuzzy" edge.
            DriveKind::Fuzz => (s + 0.3).tanh() - 0.3f32.tanh(),
            DriveKind::OctaveFuzz => (1.5 * (s.abs() + 0.25 * s) - 0.6).tanh(),
        }
    }
}

/// What the user sets; all knobs, same for every kind.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(default))]
pub struct DriveSettings {
    /// Amount of gain or clipping, 0..=1.
    pub drive: f32,
    /// Dark (0) to bright (1).
    pub tone: f32,
    /// Output level, dB ([`MIN_LEVEL_DB`]..=[`MAX_LEVEL_DB`]).
    pub level_db: f32,
}

impl Default for DriveSettings {
    fn default() -> Self {
        DriveSettings {
            drive: 0.5,
            tone: 0.5,
            level_db: 0.0,
        }
    }
}

impl DriveSettings {
    /// The settings with every value in range (non-finite values become defaults).
    pub fn clamped(&self) -> DriveSettings {
        let d = DriveSettings::default();
        DriveSettings {
            drive: fix(self.drive, d.drive, 0.0, 1.0),
            tone: fix(self.tone, d.tone, 0.0, 1.0),
            level_db: fix(self.level_db, d.level_db, MIN_LEVEL_DB, MAX_LEVEL_DB),
        }
    }
}

pub(crate) fn fix(v: f32, def: f32, lo: f32, hi: f32) -> f32 {
    if v.is_finite() { v.clamp(lo, hi) } else { def }
}

/// One drive pedal, one channel.
pub struct Drive {
    kind: DriveKind,
    settings: DriveSettings,
    sample_rate: f32,
    os: Oversampler,
    pre: Biquad,
    tone: Biquad,
    /// Removes the offset the lopsided clippers leave.
    dc: Biquad,
    /// Current and target gain before the clipper and after it (linear).
    gain: (f32, f32),
    level: (f32, f32),
    smooth: f32,
}

impl Drive {
    /// A pedal of `kind` with default settings.
    pub fn new(kind: DriveKind, sample_rate: u32) -> Drive {
        let sr = sample_rate.max(1) as f32;
        let mut d = Drive {
            kind,
            settings: DriveSettings::default(),
            sample_rate: sr,
            os: Oversampler::new(sample_rate),
            pre: Biquad::new(Coefs::high_pass(sr, kind.pre_hz(), 0.6)),
            tone: Biquad::default(),
            dc: Biquad::new(Coefs::high_pass(sr, 25.0, 0.707)),
            gain: (1.0, 1.0),
            level: (1.0, 1.0),
            smooth: 1.0 - (-1.0 / (SMOOTH_S * sr)).exp(),
        };
        d.set(&DriveSettings::default());
        d.gain.0 = d.gain.1;
        d.level.0 = d.level.1;
        d
    }

    /// Which pedal this is.
    pub fn kind(&self) -> DriveKind {
        self.kind
    }

    /// Current settings (clamped).
    pub fn settings(&self) -> DriveSettings {
        self.settings
    }

    /// Applies new settings; gains glide, the tone changes at once. No allocation.
    pub fn set(&mut self, settings: &DriveSettings) {
        let s = settings.clamped();
        self.settings = s;
        let (lo, hi) = self.kind.gain_range();
        self.gain.1 = db_to_gain(lo + (hi - lo) * s.drive);
        self.level.1 = db_to_gain(s.level_db) * self.kind.makeup();
        self.tone.coefs = match self.kind {
            // Tilt: −6 dB (dark) to +6 dB (bright) above 1.5 kHz.
            DriveKind::Boost => {
                Coefs::high_shelf(self.sample_rate, 1500.0, 0.707, 12.0 * s.tone - 6.0)
            }
            // Low-pass from 600 Hz to about 12 kHz.
            _ => Coefs::low_pass(self.sample_rate, 600.0 * 20f32.powf(s.tone), 0.707),
        };
    }

    /// Clears the filters.
    pub fn reset(&mut self) {
        self.os.reset();
        self.pre.reset();
        self.tone.reset();
        self.dc.reset();
        self.gain.0 = self.gain.1;
        self.level.0 = self.level.1;
    }

    /// Processes a buffer in place.
    pub fn process(&mut self, buf: &mut [f32]) {
        let kind = self.kind;
        for x in buf.iter_mut() {
            self.gain.0 += (self.gain.1 - self.gain.0) * self.smooth;
            self.level.0 += (self.level.1 - self.level.0) * self.smooth;
            let s = self.pre.process(*x) * self.gain.0;
            let y = match kind {
                DriveKind::Boost => s,
                // Clipped mids and treble on top of the clean signal.
                DriveKind::Overdrive => *x + self.os.process(s, |v| kind.shape(v)),
                _ => self.dc.process(self.os.process(s, |v| kind.shape(v))),
            };
            let y = self.tone.process(y) * self.level.0;
            *x = if y.is_finite() { y } else { 0.0 };
        }
        self.os.flush();
        self.pre.flush();
        self.tone.flush();
        self.dc.flush();
    }
}
