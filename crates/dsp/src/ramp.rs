//! Click-free gain changes and panning.

/// A value that moves linearly to a new target over a fixed time.
#[derive(Clone, Copy, Debug)]
pub struct Ramp {
    value: f32,
    target: f32,
    step: f32,
    left: u32,
    frames: u32,
}

impl Ramp {
    /// Starts at `value`; later changes take `frames` samples.
    pub fn new(value: f32, frames: u32) -> Ramp {
        Ramp {
            value,
            target: value,
            step: 0.0,
            left: 0,
            frames: frames.max(1),
        }
    }

    /// A ramp whose changes take `seconds` at `sample_rate`.
    pub fn with_time(value: f32, sample_rate: u32, seconds: f32) -> Ramp {
        Ramp::new(value, (sample_rate as f32 * seconds) as u32)
    }

    /// Starts moving to `target`.
    pub fn set(&mut self, target: f32) {
        if target == self.target {
            return;
        }
        self.target = target;
        self.left = self.frames;
        self.step = (target - self.value) / self.frames as f32;
    }

    /// Jumps to `value` at once.
    pub fn jump(&mut self, value: f32) {
        self.value = value;
        self.target = value;
        self.left = 0;
    }

    /// The current value.
    pub fn value(&self) -> f32 {
        self.value
    }

    /// The value it is moving to.
    pub fn target(&self) -> f32 {
        self.target
    }

    /// Whether the value has reached its target.
    pub fn is_steady(&self) -> bool {
        self.left == 0
    }

    /// Advances one sample and returns the new value.
    #[inline]
    pub fn tick(&mut self) -> f32 {
        if self.left > 0 {
            self.left -= 1;
            self.value = if self.left == 0 {
                self.target
            } else {
                self.value + self.step
            };
        }
        self.value
    }

    /// Multiplies a buffer by the ramp, advancing it.
    pub fn apply(&mut self, buf: &mut [f32]) {
        if self.is_steady() {
            let g = self.value;
            if g != 1.0 {
                buf.iter_mut().for_each(|x| *x *= g);
            }
        } else {
            buf.iter_mut().for_each(|x| *x *= self.tick());
        }
    }
}

/// Left and right gains for a pan position from −1 (left) to 1 (right), constant power:
/// a centred source is 3 dB quieter on each side.
pub fn pan_gains(pan: f32) -> (f32, f32) {
    let p = if pan.is_finite() {
        pan.clamp(-1.0, 1.0)
    } else {
        0.0
    };
    let angle = (p + 1.0) * std::f32::consts::FRAC_PI_4;
    (angle.cos(), angle.sin())
}
