//! Allocation-free audio DSP shared by the recorder, the looper, gcompanion (guitar
//! pedals: [`pedalboard`]) and kcompanion (synthesizer building blocks: [`synth`]).
//!
//! Everything that processes samples (`process` methods, `Ramp::tick` and so on) is safe
//! for a real-time audio thread: no allocation, locks, I/O or panics. Constructors may
//! allocate (the reverb is rebuilt for new settings: see [`reverb`]). Settings are plain `Copy` structs, so they can be sent through lock-free
//! queues and applied with `set`; changes are smoothed, so they never click.
//!
//! No dependency on JACK or any UI.

#![warn(missing_docs)]

pub mod biquad;
pub mod compressor;
pub mod delay;
pub mod drive;
pub mod eq;
pub mod gate;
pub mod limiter;
pub mod modulation;
pub mod oversample;
pub mod pedalboard;
pub mod ramp;
pub mod reverb;
pub mod synth;
pub mod wah;

pub use biquad::{Biquad, Coefs};
pub use compressor::{Compressor, CompressorSettings};
pub use delay::{Delay, DelaySettings};
pub use drive::{Drive, DriveKind, DriveSettings};
pub use eq::{Cut, Eq, EqSettings, ParamBand, Shape};
pub use gate::{Gate, GateSettings};
pub use limiter::Limiter;
pub use modulation::{Chorus, ChorusSettings, Flanger, FlangerSettings, StereoChorus};
pub use pedalboard::{PEDALS, Pedal, Pedalboard, PedalboardSettings};
pub use ramp::{Ramp, pan_gains};
pub use reverb::{Reverb, ReverbSettings, ReverbUnit};
pub use wah::{Wah, WahSettings};

/// Converts decibels to a linear gain factor.
pub fn db_to_gain(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

/// Converts a linear gain factor to decibels (−∞ for 0).
pub fn gain_to_db(gain: f32) -> f32 {
    20.0 * gain.log10()
}

#[cfg(test)]
mod tests;
