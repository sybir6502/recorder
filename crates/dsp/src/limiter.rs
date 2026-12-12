//! Look-ahead peak limiter for a stereo bus.
//!
//! The signal is delayed by the look-ahead time, so the gain can come down before a peak
//! arrives: the output never exceeds the ceiling, without distortion from clipping. The
//! gain is the minimum of the needed gain over the look-ahead window, smoothed by a moving
//! average of the same length, and recovers with an exponential release.

/// Look-ahead and delay of the limiter.
pub const LOOKAHEAD_S: f32 = 0.0015;
/// Release time constant.
pub const RELEASE_S: f32 = 0.05;

/// A stereo-linked limiter.
pub struct Limiter {
    ceiling: f32,
    len: usize,
    pos: usize,
    delay: [Vec<f32>; 2],
    /// Gain each recent frame needs.
    needed: Vec<f32>,
    /// Released gain over the window, for the moving average.
    smooth: Vec<f32>,
    sum: f64,
    released: f32,
    release: f32,
    gain: f32,
}

impl Limiter {
    /// A limiter with a ceiling of −1 dBFS.
    pub fn new(sample_rate: u32) -> Limiter {
        let sr = sample_rate.max(1) as f32;
        let len = ((LOOKAHEAD_S * sr) as usize).max(2);
        Limiter {
            ceiling: crate::db_to_gain(-1.0),
            len,
            pos: 0,
            delay: [vec![0.0; len], vec![0.0; len]],
            needed: vec![1.0; len],
            smooth: vec![1.0; len],
            sum: len as f64,
            released: 1.0,
            release: (-1.0 / (RELEASE_S * sr)).exp(),
            gain: 1.0,
        }
    }

    /// Sets the highest output level in dBFS (−20..0).
    pub fn set_ceiling_db(&mut self, db: f32) {
        let db = if db.is_finite() {
            db.clamp(-20.0, 0.0)
        } else {
            -1.0
        };
        self.ceiling = crate::db_to_gain(db);
    }

    /// Delay the limiter adds, in frames.
    pub fn latency(&self) -> usize {
        self.len - 1
    }

    /// Gain applied to the last frame (1 = no limiting), for a reduction meter.
    pub fn gain(&self) -> f32 {
        self.gain
    }

    /// Limits a stereo pair of buffers in place (the shorter length is used).
    pub fn process(&mut self, left: &mut [f32], right: &mut [f32]) {
        for (l, r) in left.iter_mut().zip(right.iter_mut()) {
            let peak = l.abs().max(r.abs());
            let need = if peak > self.ceiling {
                self.ceiling / peak
            } else {
                1.0
            };
            let p = self.pos;
            self.needed[p] = need;
            let min = self.needed.iter().fold(1.0f32, |a, &b| a.min(b));
            self.released = if min < self.released {
                min
            } else {
                min + (self.released - min) * self.release
            };
            self.sum += (self.released - self.smooth[p]) as f64;
            self.smooth[p] = self.released;
            self.gain = (self.sum / self.len as f64).min(1.0) as f32;
            self.delay[0][p] = *l;
            self.delay[1][p] = *r;
            let oldest = (p + 1) % self.len;
            *l = self.delay[0][oldest] * self.gain;
            *r = self.delay[1][oldest] * self.gain;
            self.pos = oldest;
            if oldest == 0 {
                // Stops rounding errors in the running sum from building up.
                self.sum = self.smooth.iter().map(|&g| g as f64).sum();
            }
        }
    }
}
