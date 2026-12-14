//! Wah-wah: a resonant band-pass whose frequency follows a pedal position, 0 (heel,
//! dark) to 1 (toe, bright). The position usually comes from an expression pedal over
//! MIDI; it is smoothed, so the steps of a 7-bit controller are not heard.
//!
//! The filter is a state-variable filter in trapezoidal form, which stays stable and
//! clean while its frequency moves every sample.

use std::f32::consts::PI;

use crate::drive::fix;

/// Time constant of position changes.
const SMOOTH_S: f32 = 0.01;
/// Gain of the resonant peak (the band-pass alone sounds thin).
const PEAK_GAIN: f32 = 2.0;

/// What the user sets (the position is separate: see [`Wah::set_position`]).
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(default))]
pub struct WahSettings {
    /// Frequency with the pedal back (heel down), Hz, 200..=1000.
    pub low_hz: f32,
    /// Frequency with the pedal forward (toe down), Hz, 1000..=5000.
    pub high_hz: f32,
    /// Sharpness of the peak, 1..=12.
    pub q: f32,
}

impl Default for WahSettings {
    fn default() -> Self {
        WahSettings {
            low_hz: 400.0,
            high_hz: 2200.0,
            q: 5.0,
        }
    }
}

impl WahSettings {
    /// The settings with every value in range (non-finite values become defaults).
    pub fn clamped(&self) -> WahSettings {
        let d = WahSettings::default();
        WahSettings {
            low_hz: fix(self.low_hz, d.low_hz, 200.0, 1000.0),
            high_hz: fix(self.high_hz, d.high_hz, 1000.0, 5000.0),
            q: fix(self.q, d.q, 1.0, 12.0),
        }
    }
}

/// A wah for one channel.
pub struct Wah {
    settings: WahSettings,
    sample_rate: f32,
    /// Smoothed and target position.
    position: (f32, f32),
    smooth: f32,
    ic1: f32,
    ic2: f32,
}

impl Wah {
    /// A wah with default settings, the pedal half way.
    pub fn new(sample_rate: u32) -> Wah {
        let sr = sample_rate.max(1) as f32;
        Wah {
            settings: WahSettings::default(),
            sample_rate: sr,
            position: (0.5, 0.5),
            smooth: 1.0 - (-1.0 / (SMOOTH_S * sr)).exp(),
            ic1: 0.0,
            ic2: 0.0,
        }
    }

    /// Current settings (clamped).
    pub fn settings(&self) -> WahSettings {
        self.settings
    }

    /// Applies new settings.
    pub fn set(&mut self, settings: &WahSettings) {
        self.settings = settings.clamped();
    }

    /// Moves the pedal: 0 = heel down, 1 = toe down.
    pub fn set_position(&mut self, position: f32) {
        self.position.1 = fix(position, self.position.1, 0.0, 1.0);
    }

    /// The pedal position the filter is moving to.
    pub fn position(&self) -> f32 {
        self.position.1
    }

    /// Clears the filter.
    pub fn reset(&mut self) {
        self.ic1 = 0.0;
        self.ic2 = 0.0;
        self.position.0 = self.position.1;
    }

    /// Processes a buffer in place.
    pub fn process(&mut self, buf: &mut [f32]) {
        let s = self.settings;
        let k = 1.0 / s.q;
        let ratio = s.high_hz / s.low_hz;
        let nyquist = 0.45 * self.sample_rate;
        for x in buf.iter_mut() {
            self.position.0 += (self.position.1 - self.position.0) * self.smooth;
            let f = (s.low_hz * ratio.powf(self.position.0)).min(nyquist);
            let g = (PI * f / self.sample_rate).tan();
            let a1 = 1.0 / (1.0 + g * (g + k));
            let a2 = g * a1;
            let a3 = g * a2;
            let v3 = *x - self.ic2;
            let v1 = a1 * self.ic1 + a2 * v3;
            let v2 = self.ic2 + a2 * self.ic1 + a3 * v3;
            self.ic1 = 2.0 * v1 - self.ic1;
            self.ic2 = 2.0 * v2 - self.ic2;
            // k·v1 is the band-pass with a peak of 1.
            let y = k * v1 * PEAK_GAIN;
            *x = if y.is_finite() { y } else { 0.0 };
        }
        if !(self.ic1.is_finite() && self.ic2.is_finite())
            || (self.ic1.abs() < 1e-20 && self.ic2.abs() < 1e-20)
        {
            self.ic1 = 0.0;
            self.ic2 = 0.0;
        }
    }
}
