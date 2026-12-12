//! Noise gate for an input: silences it below a threshold so the microphone does not
//! record room noise between phrases.
//!
//! Opens immediately when the signal exceeds the threshold (1 ms fade-in), stays open for a
//! hold time after the last loud sample and then fades out. Closing uses a threshold 6 dB
//! lower (hysteresis), so a decaying note does not flutter the gate.
//!
//! Moved here from the looper; behaviour is unchanged.

const ATTACK_SECONDS: f32 = 0.001;
const HOLD_SECONDS: f32 = 0.15;
const RELEASE_SECONDS: f32 = 0.08;
const HYSTERESIS: f32 = 0.5; // -6 dB

/// Threshold of a new gate.
pub const DEFAULT_THRESHOLD_DB: f32 = -45.0;
/// Lowest accepted threshold.
pub const MIN_THRESHOLD_DB: f32 = -80.0;
/// Highest accepted threshold.
pub const MAX_THRESHOLD_DB: f32 = -10.0;

/// What the user sets.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(default))]
pub struct GateSettings {
    /// Off: the gate passes everything.
    pub enabled: bool,
    /// Opening level in dBFS, clamped to `MIN_THRESHOLD_DB..=MAX_THRESHOLD_DB`.
    pub threshold_db: f32,
}

impl Default for GateSettings {
    fn default() -> Self {
        GateSettings {
            enabled: false,
            threshold_db: DEFAULT_THRESHOLD_DB,
        }
    }
}

/// A noise gate for one channel.
pub struct Gate {
    settings: GateSettings,
    open_level: f32,
    close_level: f32,
    gain: f32,
    attack_step: f32,
    release_step: f32,
    hold: u32,
    held: u32,
    open: bool,
}

impl Gate {
    /// A disabled gate with the default threshold.
    pub fn new(sample_rate: u32) -> Self {
        let sr = sample_rate as f32;
        let mut gate = Gate {
            settings: GateSettings::default(),
            open_level: 0.0,
            close_level: 0.0,
            gain: 1.0,
            attack_step: 1.0 / (ATTACK_SECONDS * sr),
            release_step: 1.0 / (RELEASE_SECONDS * sr),
            hold: (HOLD_SECONDS * sr) as u32,
            held: 0,
            open: true,
        };
        gate.set(GateSettings::default());
        gate
    }

    /// Current settings (threshold clamped).
    pub fn settings(&self) -> GateSettings {
        self.settings
    }

    /// Applies new settings.
    pub fn set(&mut self, settings: GateSettings) {
        let db = settings
            .threshold_db
            .clamp(MIN_THRESHOLD_DB, MAX_THRESHOLD_DB);
        self.settings = GateSettings {
            enabled: settings.enabled,
            threshold_db: db,
        };
        self.open_level = crate::db_to_gain(db);
        self.close_level = self.open_level * HYSTERESIS;
    }

    /// Whether the gate currently lets sound through (always true when disabled).
    pub fn is_open(&self) -> bool {
        !self.settings.enabled || self.open
    }

    /// Gates one sample.
    #[inline]
    pub fn process(&mut self, x: f32) -> f32 {
        if !self.settings.enabled {
            self.gain = 1.0;
            self.open = true;
            return x;
        }
        let level = x.abs();
        if level >= self.open_level || (self.open && level >= self.close_level) {
            self.open = true;
            self.held = 0;
        } else if self.open {
            self.held += 1;
            if self.held >= self.hold {
                self.open = false;
            }
        }
        self.gain = if self.open {
            (self.gain + self.attack_step).min(1.0)
        } else {
            (self.gain - self.release_step).max(0.0)
        };
        x * self.gain
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mutes_noise_and_passes_loud_sound() {
        let sr = 48_000;
        let mut g = Gate::new(sr);
        g.set(GateSettings {
            enabled: true,
            threshold_db: -40.0, // 0.01
        });
        // Quiet noise for 0.5 s: fully muted after the release.
        let mut last = 0.0;
        for i in 0..24_000 {
            last = g.process(if i % 2 == 0 { 0.003 } else { -0.003 });
        }
        assert_eq!(last, 0.0);
        assert!(!g.is_open());
        // A loud note opens it within the 1 ms attack.
        let out: Vec<f32> = (0..100).map(|_| g.process(0.5)).collect();
        assert!(g.is_open());
        assert_eq!(out[60], 0.5);
        // Decaying to -45 dB (between the close and open levels) keeps it open.
        for _ in 0..24_000 {
            assert!(g.process(0.0056) > 0.0);
        }
    }

    #[test]
    fn disabled_gate_is_transparent() {
        let mut g = Gate::new(48_000);
        assert_eq!(g.process(0.0001), 0.0001);
    }
}
