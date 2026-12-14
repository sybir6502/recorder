//! Noise generator and the slow pitch drift of analog oscillators.

/// Noise colour.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum NoiseColor {
    /// Equal energy per hertz: bright hiss.
    #[default]
    White,
    /// Equal energy per octave (−3 dB/octave): darker, like rain or surf.
    Pink,
}

/// A noise source: a fast pseudo-random generator (xorshift), deterministic for a seed,
/// so voices given different seeds are uncorrelated.
#[derive(Clone, Copy, Debug)]
pub struct Noise {
    color: NoiseColor,
    state: u32,
    pink: [f32; 7],
}

impl Noise {
    /// A generator; `seed` 0 is replaced by a fixed non-zero value.
    pub fn new(color: NoiseColor, seed: u32) -> Noise {
        Noise {
            color,
            state: if seed == 0 { 0x9E37_79B9 } else { seed },
            pink: [0.0; 7],
        }
    }

    /// Current colour.
    pub fn color(&self) -> NoiseColor {
        self.color
    }

    /// Changes the colour.
    pub fn set_color(&mut self, color: NoiseColor) {
        self.color = color;
    }

    /// Uniform white noise, −1..1.
    #[inline]
    pub fn white(&mut self) -> f32 {
        let mut x = self.state;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.state = x;
        // The top 24 bits as a fraction, mapped to −1..1.
        (x >> 8) as f32 * (2.0 / 16_777_216.0) - 1.0
    }

    /// Next sample, roughly −1..1.
    #[inline]
    pub fn tick(&mut self) -> f32 {
        let w = self.white();
        match self.color {
            NoiseColor::White => w,
            NoiseColor::Pink => {
                // Paul Kellet's filter: parallel one-poles spread over the audio band.
                let b = &mut self.pink;
                b[0] = 0.99886 * b[0] + w * 0.055_517_9;
                b[1] = 0.99332 * b[1] + w * 0.075_075_9;
                b[2] = 0.96900 * b[2] + w * 0.153_852;
                b[3] = 0.86650 * b[3] + w * 0.310_485_6;
                b[4] = 0.55000 * b[4] + w * 0.532_952_2;
                b[5] = -0.7616 * b[5] - w * 0.016_898;
                let y = b[..6].iter().sum::<f32>() + b[6] + w * 0.5362;
                b[6] = w * 0.115_926;
                y * 0.15
            }
        }
    }
}

/// Corner of the drift's random wander, Hz: it changes over seconds.
const DRIFT_HZ: f32 = 0.3;

/// Slow random wander for an oscillator's pitch: low-passed noise scaled to a standard
/// deviation of 1. Multiply by a depth in cents (a few cents sounds analog, not out of
/// tune) and add to the pitch. Give each voice its own seed.
#[derive(Clone, Copy, Debug)]
pub struct Drift {
    noise: Noise,
    coef: f32,
    scale: f32,
    state: [f32; 2],
}

impl Drift {
    /// Drift at `sample_rate`, ticked once a sample.
    pub fn new(sample_rate: u32, seed: u32) -> Drift {
        Drift::with_rate(sample_rate as f32, seed)
    }

    /// Drift ticked `rate` times a second (for example once per block of a voice).
    pub fn with_rate(rate: f32, seed: u32) -> Drift {
        let rate = if rate.is_finite() {
            rate.max(1.0)
        } else {
            48_000.0
        };
        let coef = 1.0 - (-std::f32::consts::TAU * DRIFT_HZ / rate).exp();
        // Two one-poles in series: impulse response c²(n + 1)pⁿ for p = 1 − c, so the
        // variance gain is c⁴(1 + p²) / (1 − p²)³ = c(1 + p²) / (1 + p)³ (about c / 4).
        // White noise in −1..1 has variance 1/3.
        let p = 1.0 - coef;
        let gain = coef * (1.0 + p * p) / (1.0 + p).powi(3);
        Drift {
            noise: Noise::new(NoiseColor::White, seed),
            coef,
            scale: 1.0 / (gain / 3.0).sqrt(),
            state: [0.0; 2],
        }
    }

    /// Next value, about −3..3 (standard deviation 1).
    #[inline]
    pub fn tick(&mut self) -> f32 {
        let w = self.noise.white();
        self.state[0] += (w - self.state[0]) * self.coef;
        self.state[1] += (self.state[0] - self.state[1]) * self.coef;
        self.state[1] * self.scale
    }
}
