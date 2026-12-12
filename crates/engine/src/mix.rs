//! Mixer: a channel strip per track, the master bus and the monitor mixes.
//!
//! Track: source → trim and polarity → noise gate → equaliser → fader (with mute and solo) → pan →
//! master. Master: equaliser → fader → limiter → outputs. Recording takes the source before
//! all of this, so the mix stays non-destructive. Every change glides (no clicks).
//!
//! Monitor mixes (one per musician): each track after its fader and pan (mute applies,
//! solo does not - it is only for the engineer's ears) times a send gain per mix, then a
//! limiter.

use dsp::{Eq, EqSettings, Gate, GateSettings, Limiter, Ramp, db_to_gain, pan_gains};

/// Fader position at or below which the channel is silent.
pub const FADER_MIN_DB: f32 = -60.0;
/// Highest fader position.
pub const FADER_MAX_DB: f32 = 10.0;
/// Trim range: ± this many dB.
pub const TRIM_MAX_DB: f32 = 24.0;
/// Time of a gain, pan, mute or solo change.
const RAMP_S: f32 = 0.01;
/// Number of monitor mixes.
pub const MONITORS: usize = 8;
/// Highest send gain (+10 dB).
pub const MAX_SEND: f32 = 3.162_277_7;

/// Mixer settings of one track.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(default))]
pub struct Strip {
    /// Input gain in dB, before the equaliser.
    pub trim_db: f32,
    /// Flips the polarity of the signal.
    pub invert: bool,
    /// Noise gate after the trim (threshold relative to the trimmed signal).
    pub gate: GateSettings,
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
            gate: GateSettings::default(),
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
    /// Fader with mute and solo (main mix).
    post: Ramp,
    /// Fader with mute only (monitor mixes).
    mon: Ramp,
    sends: [Ramp; MONITORS],
    left: Ramp,
    right: Ramp,
    gate: Gate,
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
            mon: ramp(fader_gain(s.fader_db)),
            sends: [ramp(0.0); MONITORS],
            left: ramp(l),
            right: ramp(r),
            gate: Gate::new(sample_rate),
            eq: Eq::new(sample_rate),
        }
    }

    pub fn set(&mut self, s: &Strip) {
        self.settings = *s;
        self.pre.set(trim_gain(s));
        self.gate.set(s.gate);
        self.eq.set(&s.eq);
        let (l, r) = pan_gains(s.pan);
        self.left.set(l);
        self.right.set(r);
    }

    /// Applies mute and solo; `soloing`: some track is soloed.
    pub fn audible(&mut self, soloing: bool) {
        let s = &self.settings;
        let on = !s.mute && (s.solo || !soloing);
        let fader = fader_gain(s.fader_db);
        self.post.set(if on { fader } else { 0.0 });
        self.mon.set(if s.mute { 0.0 } else { fader });
    }

    /// Whether the noise gate is on and currently silencing the track.
    pub fn gate_closed(&self) -> bool {
        !self.gate.is_open()
    }

    /// Sets the linear send gain of this track to monitor mix `m`.
    pub fn set_send(&mut self, m: usize, gain: f32) {
        let g = if gain.is_finite() {
            gain.clamp(0.0, MAX_SEND)
        } else {
            0.0
        };
        if let Some(r) = self.sends.get_mut(m) {
            r.set(g);
        }
    }

    /// Mixes `buf` (the track's source; overwritten) into the main bus and the monitor
    /// buses. Returns the post-fader peak.
    pub fn mix(&mut self, buf: &mut [f32], bus: &mut Buses, n: usize) -> f32 {
        let silent = |r: &Ramp| r.is_steady() && r.value() == 0.0;
        let main_on = !silent(&self.post);
        let mon_on = !silent(&self.mon) && !self.sends.iter().all(silent);
        if !main_on && !mon_on {
            return 0.0;
        }
        let buf = &mut buf[..n];
        self.pre.apply(buf);
        for x in buf.iter_mut() {
            *x = self.gate.process(*x);
        }
        self.eq.process(buf);
        let (pl, pr) = (&mut bus.pan_l[..n], &mut bus.pan_r[..n]);
        for (l, r) in pl.iter_mut().zip(pr.iter_mut()) {
            *l = self.left.tick();
            *r = self.right.tick();
        }
        let mut peak = 0.0f32;
        if main_on {
            let (ml, mr) = (&mut bus.main_l[..n], &mut bus.main_r[..n]);
            for k in 0..n {
                let y = buf[k] * self.post.tick();
                peak = peak.max(y.abs());
                ml[k] += y * pl[k];
                mr[k] += y * pr[k];
            }
        }
        if mon_on {
            let g = &mut bus.post[..n];
            for (g, &x) in g.iter_mut().zip(buf.iter()) {
                *g = x * self.mon.tick();
            }
            for (send, [ml, mr]) in self.sends.iter_mut().zip(bus.monitors.iter_mut()) {
                if silent(send) {
                    continue;
                }
                for k in 0..n {
                    let v = g[k] * send.tick();
                    ml[k] += v * pl[k];
                    mr[k] += v * pr[k];
                }
            }
        }
        peak
    }
}

/// Mix buses and scratch space for one chunk.
pub(crate) struct Buses {
    pub main_l: Vec<f32>,
    pub main_r: Vec<f32>,
    pub monitors: Vec<[Vec<f32>; 2]>,
    pan_l: Vec<f32>,
    pan_r: Vec<f32>,
    post: Vec<f32>,
}

impl Buses {
    pub fn new(frames: usize) -> Buses {
        let buf = || vec![0.0; frames];
        Buses {
            main_l: buf(),
            main_r: buf(),
            monitors: (0..MONITORS).map(|_| [buf(), buf()]).collect(),
            pan_l: buf(),
            pan_r: buf(),
            post: buf(),
        }
    }

    pub fn clear(&mut self, n: usize) {
        self.main_l[..n].fill(0.0);
        self.main_r[..n].fill(0.0);
        for [l, r] in self.monitors.iter_mut() {
            l[..n].fill(0.0);
            r[..n].fill(0.0);
        }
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
