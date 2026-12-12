//! Mixer: a channel strip per track and the master bus.
//!
//! Track: source → trim and polarity → equaliser → fader (with mute and solo) → pan →
//! master. Master: equaliser → fader → limiter → outputs. Recording takes the source before
//! all of this, so the mix stays non-destructive. Every change glides (no clicks).

use dsp::{Eq, EqSettings, Limiter, Ramp, db_to_gain, pan_gains};

/// Fader position at or below which the channel is silent.
pub const FADER_MIN_DB: f32 = -60.0;
/// Highest fader position.
pub const FADER_MAX_DB: f32 = 10.0;
/// Trim range: ± this many dB.
pub const TRIM_MAX_DB: f32 = 24.0;
/// Time of a gain, pan, mute or solo change.
const RAMP_S: f32 = 0.01;

/// Mixer settings of one track.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(default))]
pub struct Strip {
    /// Input gain in dB, before the equaliser.
    pub trim_db: f32,
    /// Flips the polarity of the signal.
    pub invert: bool,
    /// Channel equaliser.
    pub eq: EqSettings,
    /// Fader in dB; at or below [`FADER_MIN_DB`] the track is silent.
    pub fader_db: f32,
    /// −1 left … 1 right.
    pub pan: f32,
    /// Silences the track.
    pub mute: bool,
    /// When any track is soloed, only soloed tracks are heard.
    pub solo: bool,
}

impl Default for Strip {
    fn default() -> Self {
        Strip {
            trim_db: 0.0,
            invert: false,
            eq: EqSettings::default(),
            fader_db: 0.0,
            pan: 0.0,
            mute: false,
            solo: false,
        }
    }
}

/// Mixer settings of the master bus. A limiter at −1 dBFS always protects the outputs.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(default))]
pub struct Master {
    /// Equaliser applied to both channels.
    pub eq: EqSettings,
    /// Fader in dB; at or below [`FADER_MIN_DB`] the outputs are silent.
    pub fader_db: f32,
}

impl Default for Master {
    fn default() -> Self {
        Master {
            eq: EqSettings::default(),
            fader_db: 0.0,
        }
    }
}

/// Linear gain of a fader position.
pub fn fader_gain(db: f32) -> f32 {
    if db.is_finite() && db > FADER_MIN_DB {
        db_to_gain(db.min(FADER_MAX_DB))
    } else {
        0.0
    }
}

fn trim_gain(s: &Strip) -> f32 {
    let db = if s.trim_db.is_finite() {
        s.trim_db.clamp(-TRIM_MAX_DB, TRIM_MAX_DB)
    } else {
        0.0
    };
    let g = db_to_gain(db);
    if s.invert { -g } else { g }
}

/// A track's mixer state on the audio thread.
pub(crate) struct StripState {
    pub settings: Strip,
    pre: Ramp,
    post: Ramp,
    left: Ramp,
    right: Ramp,
    eq: Eq,
}

impl StripState {
    pub fn new(sample_rate: u32) -> StripState {
        let ramp = |v| Ramp::with_time(v, sample_rate, RAMP_S);
        let s = Strip::default();
        let (l, r) = pan_gains(s.pan);
        StripState {
            settings: s,
            pre: ramp(trim_gain(&s)),
            post: ramp(fader_gain(s.fader_db)),
            left: ramp(l),
            right: ramp(r),
            eq: Eq::new(sample_rate),
        }
    }

    pub fn set(&mut self, s: &Strip) {
        self.settings = *s;
        self.pre.set(trim_gain(s));
        self.eq.set(&s.eq);
        let (l, r) = pan_gains(s.pan);
        self.left.set(l);
        self.right.set(r);
    }

    /// Applies mute and solo; `soloing`: some track is soloed.
    pub fn audible(&mut self, soloing: bool) {
        let s = &self.settings;
        let on = !s.mute && (s.solo || !soloing);
        self.post.set(if on { fader_gain(s.fader_db) } else { 0.0 });
    }

    /// Mixes `buf` (the track's source; overwritten) into the bus. Returns the post-fader
    /// peak.
    pub fn mix(&mut self, buf: &mut [f32], bus_l: &mut [f32], bus_r: &mut [f32]) -> f32 {
        if self.post.is_steady() && self.post.value() == 0.0 {
            return 0.0;
        }
        self.pre.apply(buf);
        self.eq.process(buf);
        self.post.apply(buf);
        let mut peak = 0.0f32;
        for ((&x, l), r) in buf.iter().zip(bus_l.iter_mut()).zip(bus_r.iter_mut()) {
            peak = peak.max(x.abs());
            *l += x * self.left.tick();
            *r += x * self.right.tick();
        }
        peak
    }
}

/// The master bus on the audio thread.
pub(crate) struct MasterState {
    eq: [Eq; 2],
    fader: Ramp,
    limiter: Limiter,
}

impl MasterState {
    pub fn new(sample_rate: u32) -> MasterState {
        MasterState {
            eq: [Eq::new(sample_rate), Eq::new(sample_rate)],
            fader: Ramp::with_time(1.0, sample_rate, RAMP_S),
            limiter: Limiter::new(sample_rate),
        }
    }

    pub fn set(&mut self, m: &Master) {
        for eq in self.eq.iter_mut() {
            eq.set(&m.eq);
        }
        self.fader.set(fader_gain(m.fader_db));
    }

    /// Processes the bus in place; returns the limiter gain.
    pub fn process(&mut self, l: &mut [f32], r: &mut [f32]) -> f32 {
        self.eq[0].process(l);
        self.eq[1].process(r);
        for (a, b) in l.iter_mut().zip(r.iter_mut()) {
            let g = self.fader.tick();
            *a *= g;
            *b *= g;
        }
        self.limiter.process(l, r);
        self.limiter.gain()
    }

    pub fn latency(&self) -> usize {
        self.limiter.latency()
    }
}
