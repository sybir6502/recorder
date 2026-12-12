//! Stereo reverb for an effect bus (100 % wet), built on the `fundsp` hybrid FDN reverb.
//!
//! `fundsp` fixes the room size, decay time and damping when the reverb is built, and
//! building allocates. So a change works in two steps: build a [`ReverbUnit`] outside the
//! audio thread, then hand it over with [`Reverb::swap`]. The new unit takes the input at
//! once while the old one's tail fades out; units that are done come back from `swap`
//! and [`Reverb::finished`], to be dropped outside the audio thread too.

use fundsp::audiounit::AudioUnit;

/// Smallest room, m.
pub const MIN_ROOM_M: f32 = 10.0;
/// Largest room, m.
pub const MAX_ROOM_M: f32 = 30.0;
/// Shortest decay time (to −60 dB), s.
pub const MIN_TIME_S: f32 = 0.3;
/// Longest decay time, s.
pub const MAX_TIME_S: f32 = 8.0;
/// How long the old tail keeps sounding after a swap.
const FADE_S: f32 = 0.3;

/// What the user sets.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(default))]
pub struct ReverbSettings {
    /// Room size, m ([`MIN_ROOM_M`]..=[`MAX_ROOM_M`]).
    pub room_m: f32,
    /// Decay time to −60 dB, s ([`MIN_TIME_S`]..=[`MAX_TIME_S`]).
    pub time_s: f32,
    /// High-frequency damping, 0 (bright) to 1 (dark).
    pub damping: f32,
}

impl Default for ReverbSettings {
    fn default() -> Self {
        ReverbSettings {
            room_m: 20.0,
            time_s: 1.8,
            damping: 0.5,
        }
    }
}

impl ReverbSettings {
    /// The settings with every value in range (non-finite values become defaults).
    pub fn clamped(&self) -> ReverbSettings {
        let d = ReverbSettings::default();
        let fix = |v: f32, def: f32, lo: f32, hi: f32| {
            if v.is_finite() { v.clamp(lo, hi) } else { def }
        };
        ReverbSettings {
            room_m: fix(self.room_m, d.room_m, MIN_ROOM_M, MAX_ROOM_M),
            time_s: fix(self.time_s, d.time_s, MIN_TIME_S, MAX_TIME_S),
            damping: fix(self.damping, d.damping, 0.0, 1.0),
        }
    }
}

/// A built reverb with fixed settings. Building allocates; processing does not.
pub struct ReverbUnit {
    unit: Box<dyn AudioUnit>,
    settings: ReverbSettings,
}

impl ReverbUnit {
    /// Builds a reverb (allocates: call outside the audio thread).
    pub fn new(sample_rate: u32, settings: &ReverbSettings) -> Box<ReverbUnit> {
        let s = settings.clamped();
        let mut unit: Box<dyn AudioUnit> = Box::new(fundsp::prelude32::reverb_stereo(
            s.room_m, s.time_s, s.damping,
        ));
        unit.set_sample_rate(sample_rate as f64);
        unit.allocate();
        Box::new(ReverbUnit { unit, settings: s })
    }

    /// The settings it was built with (clamped).
    pub fn settings(&self) -> ReverbSettings {
        self.settings
    }

    #[inline]
    fn tick(&mut self, l: f32, r: f32) -> (f32, f32) {
        let mut out = [0.0f32; 2];
        self.unit.tick(&[l, r], &mut out);
        (out[0], out[1])
    }
}

/// A stereo reverb whose settings change by swapping units (see the module docs).
pub struct Reverb {
    current: Box<ReverbUnit>,
    fading: Option<Box<ReverbUnit>>,
    fade: f32,
    fade_step: f32,
}

impl Reverb {
    /// A reverb with the given settings (allocates).
    pub fn new(sample_rate: u32, settings: &ReverbSettings) -> Reverb {
        Reverb {
            current: ReverbUnit::new(sample_rate, settings),
            fading: None,
            fade: 0.0,
            fade_step: 1.0 / (FADE_S * sample_rate as f32),
        }
    }

    /// Settings of the unit taking the input.
    pub fn settings(&self) -> ReverbSettings {
        self.current.settings
    }

    /// Makes `unit` take the input; the current one fades out. Returns a unit to drop
    /// outside the audio thread (one still fading from an earlier swap), if any.
    pub fn swap(&mut self, unit: Box<ReverbUnit>) -> Option<Box<ReverbUnit>> {
        let old = std::mem::replace(&mut self.current, unit);
        self.fade = 1.0;
        self.fading.replace(old)
    }

    /// The faded-out unit, once its fade is over (drop it outside the audio thread).
    pub fn finished(&mut self) -> Option<Box<ReverbUnit>> {
        if self.fade <= 0.0 {
            self.fading.take()
        } else {
            None
        }
    }

    /// Replaces `l` and `r` (equal lengths) with their reverb.
    pub fn process(&mut self, l: &mut [f32], r: &mut [f32]) {
        for (xl, xr) in l.iter_mut().zip(r.iter_mut()) {
            let (mut yl, mut yr) = self.current.tick(*xl, *xr);
            if let Some(old) = self.fading.as_mut()
                && self.fade > 0.0
            {
                let (ol, or) = old.tick(0.0, 0.0);
                yl += ol * self.fade;
                yr += or * self.fade;
                self.fade -= self.fade_step;
            }
            if !(yl.is_finite() && yr.is_finite()) {
                self.current.unit.reset();
                (yl, yr) = (0.0, 0.0);
            }
            *xl = yl;
            *xr = yr;
        }
    }
}
