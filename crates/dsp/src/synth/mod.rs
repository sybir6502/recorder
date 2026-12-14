//! Building blocks of a subtractive ("analog") synthesizer voice: oscillators, sub
//! oscillator, noise, filters, envelope and LFO. A voice (in the synth program, not here)
//! wires them together and runs them one sample at a time, so every modulation can change
//! every sample.
//!
//! - [`Oscillator`]: sine, triangle, saw and pulse with pulse width, hard sync and
//!   per-sample frequency (FM), band-limited with polynomial corrections (PolyBLEP and
//!   PolyBLAMP) so high notes do not alias.
//! - [`SubOscillator`]: a square one or two octaves below an oscillator, driven by its cycles.
//! - [`Noise`]: white or pink; [`Drift`]: the slow random pitch wander of analog oscillators.
//! - [`Ladder`]: 24 dB/octave transistor-ladder low-pass with saturation and
//!   self-oscillation; [`Svf`]: 12 dB/octave state-variable filter (low, band, high, notch).
//! - [`Envelope`]: ADSR with RC-like (exponential) curves.
//! - [`Lfo`]: sine, triangle, saws, square, sample & hold, smooth random; fade-in delay.
//!
//! Like the rest of the crate, all `tick`/`process` methods are allocation-free and never
//! panic; non-finite inputs are replaced or reset the state.

pub mod envelope;
pub mod filter;
pub mod lfo;
pub mod noise;
pub mod osc;

pub use envelope::{Envelope, EnvelopeSettings, Stage};
pub use filter::{Ladder, LadderMode, Svf, SvfMode};
pub use lfo::{Lfo, LfoSettings, LfoShape};
pub use noise::{Drift, Noise, NoiseColor};
pub use osc::{Oscillator, SubOscillator, Wave};

/// Frequency of a MIDI note number (69 = A4 = 440 Hz); fractional notes are allowed
/// (pitch bend, detune, glide).
pub fn note_to_hz(note: f32) -> f32 {
    440.0 * semitones_to_ratio(note - 69.0)
}

/// Frequency ratio of an interval in semitones (12 = an octave = 2).
pub fn semitones_to_ratio(semitones: f32) -> f32 {
    (semitones * (std::f32::consts::LN_2 / 12.0)).exp()
}

#[cfg(test)]
mod tests;
