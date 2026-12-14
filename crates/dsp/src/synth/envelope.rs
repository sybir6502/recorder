//! ADSR envelope generator (EG) with the curves of an analog one: each stage is a
//! capacitor charging towards a target, so attack is slightly convex and decay and
//! release fall exponentially.

use crate::drive::fix;

/// Attack aims this far above 1, so it reaches 1 in finite time with a gently bent curve.
const ATTACK_OVERSHOOT: f32 = 0.3;
/// Decay and release aim this far below their end, so they finish in finite time.
const DECAY_UNDERSHOOT: f32 = 0.0001;
/// Time constant of following sustain changes while a note is held, seconds.
const SUSTAIN_SMOOTH_S: f32 = 0.005;
/// Release time of a stolen voice, seconds.
pub const CHOKE_S: f32 = 0.004;

/// Shortest and longest attack, seconds.
pub const ATTACK_RANGE: (f32, f32) = (0.0005, 20.0);
/// Shortest and longest decay and release, seconds.
pub const DECAY_RANGE: (f32, f32) = (0.001, 30.0);

/// Envelope knobs.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(default))]
pub struct EnvelopeSettings {
    /// Time from 0 to full level, seconds ([`ATTACK_RANGE`]).
    pub attack_s: f32,
    /// Time a full fall would take (from 1 to silence), seconds ([`DECAY_RANGE`]).
    pub decay_s: f32,
    /// Level while the key is held, 0..=1.
    pub sustain: f32,
    /// Time from full level to silence after the key is released, seconds
    /// ([`DECAY_RANGE`]).
    pub release_s: f32,
}

impl Default for EnvelopeSettings {
    fn default() -> Self {
        EnvelopeSettings {
            attack_s: 0.005,
            decay_s: 0.3,
            sustain: 0.7,
            release_s: 0.3,
        }
    }
}

impl EnvelopeSettings {
    /// The settings with every value in range (non-finite values become defaults).
    pub fn clamped(&self) -> EnvelopeSettings {
        let d = EnvelopeSettings::default();
        EnvelopeSettings {
            attack_s: fix(self.attack_s, d.attack_s, ATTACK_RANGE.0, ATTACK_RANGE.1),
            decay_s: fix(self.decay_s, d.decay_s, DECAY_RANGE.0, DECAY_RANGE.1),
            sustain: fix(self.sustain, d.sustain, 0.0, 1.0),
            release_s: fix(self.release_s, d.release_s, DECAY_RANGE.0, DECAY_RANGE.1),
        }
    }
}

/// Where the envelope is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    /// Silent, finished.
    Idle,
    /// Rising after a key press.
    Attack,
    /// Falling to the sustain level.
    Decay,
    /// Holding while the key is down.
    Sustain,
    /// Falling to silence after the key is released.
    Release,
}

/// Multiplier per sample of a charge towards a target `ratio` beyond the end, so that
/// it covers the whole range in `seconds`.
fn coef(seconds: f32, sample_rate: f32, ratio: f32) -> f32 {
    let samples = (seconds * sample_rate).max(1.0);
    (-((1.0 + ratio) / ratio).ln() / samples).exp()
}

/// One ADSR envelope, output 0..=1.
#[derive(Clone, Copy, Debug)]
pub struct Envelope {
    settings: EnvelopeSettings,
    sample_rate: f32,
    stage: Stage,
    level: f32,
    attack: f32,
    decay: f32,
    release: f32,
    /// Release coefficient in use (the normal one or the choke).
    releasing: f32,
    choke: f32,
    sustain_smooth: f32,
}

impl Envelope {
    /// An idle envelope with default settings.
    pub fn new(sample_rate: u32) -> Envelope {
        let sr = sample_rate.max(1) as f32;
        let mut e = Envelope {
            settings: EnvelopeSettings::default(),
            sample_rate: sr,
            stage: Stage::Idle,
            level: 0.0,
            attack: 0.0,
            decay: 0.0,
            release: 0.0,
            releasing: 0.0,
            choke: coef(CHOKE_S, sr, DECAY_UNDERSHOOT),
            sustain_smooth: 1.0 - (-1.0 / (SUSTAIN_SMOOTH_S * sr)).exp(),
        };
        e.set(&EnvelopeSettings::default());
        e
    }

    /// Current settings (clamped).
    pub fn settings(&self) -> EnvelopeSettings {
        self.settings
    }

    /// Applies new settings; a running stage continues at its new speed.
    pub fn set(&mut self, settings: &EnvelopeSettings) {
        let s = settings.clamped();
        let sr = self.sample_rate;
        let was_normal_release = self.releasing == self.release;
        self.settings = s;
        self.attack = coef(s.attack_s, sr, ATTACK_OVERSHOOT);
        self.decay = coef(s.decay_s, sr, DECAY_UNDERSHOOT);
        self.release = coef(s.release_s, sr, DECAY_UNDERSHOOT);
        if was_normal_release {
            self.releasing = self.release;
        }
    }

    /// Key pressed: attack from the current level (a retriggered voice does not click).
    pub fn gate_on(&mut self) {
        self.stage = Stage::Attack;
    }

    /// Key released: release from the current level.
    pub fn gate_off(&mut self) {
        if self.stage != Stage::Idle {
            self.stage = Stage::Release;
            self.releasing = self.release;
        }
    }

    /// Fast release (a few milliseconds, [`CHOKE_S`]) for a voice about to be reused.
    pub fn choke(&mut self) {
        if self.stage != Stage::Idle {
            self.stage = Stage::Release;
            self.releasing = self.choke;
        }
    }

    /// Silence at once.
    pub fn reset(&mut self) {
        self.stage = Stage::Idle;
        self.level = 0.0;
    }

    /// Current stage.
    pub fn stage(&self) -> Stage {
        self.stage
    }

    /// Whether the envelope has finished (the voice is free).
    pub fn is_idle(&self) -> bool {
        self.stage == Stage::Idle
    }

    /// Current level, 0..=1.
    pub fn level(&self) -> f32 {
        self.level
    }

    /// Advances one sample and returns the level.
    #[inline]
    pub fn tick(&mut self) -> f32 {
        let sustain = self.settings.sustain;
        match self.stage {
            Stage::Idle => {}
            Stage::Attack => {
                let target = 1.0 + ATTACK_OVERSHOOT;
                self.level = target + (self.level - target) * self.attack;
                if self.level >= 1.0 {
                    self.level = 1.0;
                    self.stage = Stage::Decay;
                }
            }
            Stage::Decay => {
                let target = sustain - DECAY_UNDERSHOOT;
                self.level = target + (self.level - target) * self.decay;
                if self.level <= sustain {
                    self.level = sustain;
                    self.stage = Stage::Sustain;
                }
            }
            Stage::Sustain => self.level += (sustain - self.level) * self.sustain_smooth,
            Stage::Release => {
                let target = -DECAY_UNDERSHOOT;
                self.level = target + (self.level - target) * self.releasing;
                if self.level <= 0.0 {
                    self.level = 0.0;
                    self.stage = Stage::Idle;
                }
            }
        }
        self.level
    }

    /// Fills `out` with the next levels.
    pub fn process(&mut self, out: &mut [f32]) {
        out.iter_mut().for_each(|o| *o = self.tick());
    }
}
