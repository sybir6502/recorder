//! Compressor for a channel: turns the signal down by `ratio` above a threshold, so loud
//! and quiet passages sit closer together.
//!
//! Feed-forward, level detected in dB per sample with a soft knee; the gain reduction
//! rises with a fixed attack and falls with a fixed release. Make-up gain is automatic
//! (half of the reduction a full-scale signal would get), so switching it on keeps the
//! loudness roughly the same. Only the threshold and the ratio are set by the user.

use crate::db_to_gain;

/// Lowest accepted threshold, dBFS.
pub const MIN_THRESHOLD_DB: f32 = -60.0;
/// Highest accepted threshold, dBFS.
pub const MAX_THRESHOLD_DB: f32 = 0.0;
/// Lowest ratio (1 = no compression).
pub const MIN_RATIO: f32 = 1.0;
/// Highest ratio (close to a limiter).
pub const MAX_RATIO: f32 = 20.0;
const ATTACK_S: f32 = 0.010;
const RELEASE_S: f32 = 0.150;
/// Width of the soft knee, dB.
const KNEE_DB: f32 = 6.0;
/// Level treated as silence by the detector.
const FLOOR_DB: f32 = -120.0;

/// What the user sets.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(default))]
pub struct CompressorSettings {
    /// Off: the compressor passes everything unchanged.
    pub enabled: bool,
    /// Level above which compression starts, dBFS.
    pub threshold_db: f32,
    /// Input dB above the threshold per output dB (4 = 4:1).
    pub ratio: f32,
}

impl Default for CompressorSettings {
    fn default() -> Self {
        CompressorSettings {
            enabled: false,
            threshold_db: -20.0,
            ratio: 4.0,
        }
    }
}

impl CompressorSettings {
    /// The settings with every value in range (non-finite values become defaults).
    pub fn clamped(&self) -> CompressorSettings {
        let d = CompressorSettings::default();
        let fix = |v: f32, def: f32, lo: f32, hi: f32| {
            if v.is_finite() { v.clamp(lo, hi) } else { def }
        };
        CompressorSettings {
            enabled: self.enabled,
            threshold_db: fix(
                self.threshold_db,
                d.threshold_db,
                MIN_THRESHOLD_DB,
                MAX_THRESHOLD_DB,
            ),
            ratio: fix(self.ratio, d.ratio, MIN_RATIO, MAX_RATIO),
        }
    }

    /// Static gain reduction for a steady input level, dB (positive).
    pub fn reduction_db(&self, level_db: f32) -> f32 {
        curve(&self.clamped(), level_db)
    }

    /// Automatic make-up gain, dB.
    pub fn makeup_db(&self) -> f32 {
        0.5 * self.reduction_db(0.0)
    }
}

/// Gain reduction of clamped settings `s` at `level_db`.
#[inline]
fn curve(s: &CompressorSettings, level_db: f32) -> f32 {
    let over = level_db - s.threshold_db;
    let slope = 1.0 - 1.0 / s.ratio;
    if 2.0 * over <= -KNEE_DB {
        0.0
    } else if 2.0 * over >= KNEE_DB {
        over * slope
    } else {
        let x = over + KNEE_DB / 2.0;
        slope * x * x / (2.0 * KNEE_DB)
    }
}

/// A compressor for one channel.
pub struct Compressor {
    settings: CompressorSettings,
    makeup: f32,
    /// Smoothed gain reduction, dB.
    reduction: f32,
    attack: f32,
    release: f32,
}

impl Compressor {
    /// A disabled compressor with default settings.
    pub fn new(sample_rate: u32) -> Compressor {
        let coef = |s: f32| 1.0 - (-1.0 / (s * sample_rate as f32)).exp();
        Compressor {
            settings: CompressorSettings::default(),
            makeup: 1.0,
            reduction: 0.0,
            attack: coef(ATTACK_S),
            release: coef(RELEASE_S),
        }
    }

    /// Current settings (clamped).
    pub fn settings(&self) -> CompressorSettings {
        self.settings
    }

    /// Applies new settings (the reduction follows with the attack and release times).
    pub fn set(&mut self, settings: &CompressorSettings) {
        self.settings = settings.clamped();
        self.makeup = db_to_gain(self.settings.makeup_db());
    }

    /// Current gain reduction, dB (0 when off), without the make-up gain.
    pub fn reduction_db(&self) -> f32 {
        if self.settings.enabled {
            self.reduction
        } else {
            0.0
        }
    }

    /// Compresses `buf` in place. Returns the deepest gain reduction in it, dB.
    pub fn process(&mut self, buf: &mut [f32]) -> f32 {
        if !self.settings.enabled {
            self.reduction = 0.0;
            return 0.0;
        }
        let s = self.settings;
        let mut deepest = 0.0f32;
        for x in buf.iter_mut() {
            let level = 20.0 * x.abs().max(1e-6).log10();
            let target = curve(&s, level.max(FLOOR_DB));
            let coef = if target > self.reduction {
                self.attack
            } else {
                self.release
            };
            self.reduction += (target - self.reduction) * coef;
            if !self.reduction.is_finite() {
                self.reduction = 0.0;
            }
            deepest = deepest.max(self.reduction);
            *x *= db_to_gain(-self.reduction) * self.makeup;
        }
        deepest
    }
}
