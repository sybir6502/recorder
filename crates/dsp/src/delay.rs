//! Stereo echo (delay) for an effect bus: 100 % wet, feedback with damping, optional
//! ping-pong.
//!
//! Changing the time glides the read position (a short tape-like pitch bend instead of a
//! click). The feedback path is low-passed, so later echoes get darker, as on tape.

/// Shortest delay time, ms.
pub const MIN_TIME_MS: f32 = 10.0;
/// Longest delay time, ms (the buffer is sized for it).
pub const MAX_TIME_MS: f32 = 2000.0;
/// Highest feedback (each echo at most this times the previous one).
pub const MAX_FEEDBACK: f32 = 0.9;
/// Lowest damping cutoff, Hz.
pub const MIN_DAMPING_HZ: f32 = 500.0;
/// Highest damping cutoff, Hz.
pub const MAX_DAMPING_HZ: f32 = 20_000.0;
/// Time constant of a delay-time change.
const GLIDE_S: f32 = 0.08;

/// What the user sets.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(default))]
pub struct DelaySettings {
    /// Time between echoes, ms ([`MIN_TIME_MS`]..=[`MAX_TIME_MS`]).
    pub time_ms: f32,
    /// Level of each echo relative to the previous one, 0..=[`MAX_FEEDBACK`].
    pub feedback: f32,
    /// Low-pass cutoff in the feedback path, Hz.
    pub damping_hz: f32,
    /// Echoes alternate between left and right.
    pub ping_pong: bool,
}

impl Default for DelaySettings {
    fn default() -> Self {
        DelaySettings {
            time_ms: 350.0,
            feedback: 0.35,
            damping_hz: 6000.0,
            ping_pong: false,
        }
    }
}

impl DelaySettings {
    /// The settings with every value in range (non-finite values become defaults).
    pub fn clamped(&self) -> DelaySettings {
        let d = DelaySettings::default();
        let fix = |v: f32, def: f32, lo: f32, hi: f32| {
            if v.is_finite() { v.clamp(lo, hi) } else { def }
        };
        DelaySettings {
            time_ms: fix(self.time_ms, d.time_ms, MIN_TIME_MS, MAX_TIME_MS),
            feedback: fix(self.feedback, d.feedback, 0.0, MAX_FEEDBACK),
            damping_hz: fix(
                self.damping_hz,
                d.damping_hz,
                MIN_DAMPING_HZ,
                MAX_DAMPING_HZ,
            ),
            ping_pong: self.ping_pong,
        }
    }
}

/// A stereo delay line with feedback.
pub struct Delay {
    settings: DelaySettings,
    sample_rate: f32,
    lines: [Vec<f32>; 2],
    pos: usize,
    /// Current and target delay, samples.
    time: f32,
    target: f32,
    glide: f32,
    /// One-pole low-pass coefficient and state per channel (feedback path).
    damp: f32,
    lp: [f32; 2],
}

impl Delay {
    /// A delay with default settings; allocates its buffer.
    pub fn new(sample_rate: u32) -> Delay {
        let sr = sample_rate as f32;
        let len = (MAX_TIME_MS / 1000.0 * sr) as usize + 2;
        let mut d = Delay {
            settings: DelaySettings::default(),
            sample_rate: sr,
            lines: [vec![0.0; len], vec![0.0; len]],
            pos: 0,
            time: 0.0,
            target: 0.0,
            glide: 1.0 - (-1.0 / (GLIDE_S * sr)).exp(),
            damp: 1.0,
            lp: [0.0; 2],
        };
        d.set(&DelaySettings::default());
        d.time = d.target;
        d
    }

    /// Current settings (clamped).
    pub fn settings(&self) -> DelaySettings {
        self.settings
    }

    /// Applies new settings; the time glides, the rest applies at once.
    pub fn set(&mut self, settings: &DelaySettings) {
        let s = settings.clamped();
        self.settings = s;
        self.target = s.time_ms / 1000.0 * self.sample_rate;
        let w = std::f32::consts::TAU * s.damping_hz / self.sample_rate;
        self.damp = 1.0 - (-w).exp();
    }

    /// Clears the echoes.
    pub fn reset(&mut self) {
        for line in self.lines.iter_mut() {
            line.fill(0.0);
        }
        self.lp = [0.0; 2];
        self.time = self.target;
    }

    /// Replaces `l` and `r` (equal lengths) with their echoes.
    pub fn process(&mut self, l: &mut [f32], r: &mut [f32]) {
        let len = self.lines[0].len();
        let fb = self.settings.feedback;
        let ping_pong = self.settings.ping_pong;
        for (xl, xr) in l.iter_mut().zip(r.iter_mut()) {
            self.time += (self.target - self.time) * self.glide;
            // Read `time` samples back, linearly interpolated.
            let back = self.time.clamp(1.0, (len - 2) as f32);
            let whole = back as usize;
            let frac = back - whole as f32;
            let i0 = (self.pos + len - whole) % len;
            let i1 = (i0 + len - 1) % len;
            let read = |line: &[f32]| line[i0] + (line[i1] - line[i0]) * frac;
            let (yl, yr) = (read(&self.lines[0]), read(&self.lines[1]));
            self.lp[0] += (yl - self.lp[0]) * self.damp;
            self.lp[1] += (yr - self.lp[1]) * self.damp;
            let (fl, fr) = (self.lp[0] * fb, self.lp[1] * fb);
            let (wl, wr) = if ping_pong {
                (0.5 * (*xl + *xr) + fr, fl)
            } else {
                (*xl + fl, *xr + fr)
            };
            let ok = wl.is_finite() && wr.is_finite();
            self.lines[0][self.pos] = if ok { wl } else { 0.0 };
            self.lines[1][self.pos] = if ok { wr } else { 0.0 };
            if !ok {
                self.lp = [0.0; 2];
            }
            self.pos = (self.pos + 1) % len;
            *xl = yl;
            *xr = yr;
        }
    }
}
