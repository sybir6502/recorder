//! Band-limited oscillators.
//!
//! The waveforms are computed "naively" from a phase that runs from 0 to 1, then each
//! jump (saw, pulse, sync) and each corner (triangle) is smoothed with a short polynomial
//! correction spread over the two samples around it: PolyBLEP for jumps, PolyBLAMP for
//! corners. That removes most of the aliasing a naive saw has, at a small fixed cost.
//!
//! The output is one sample late: the sample before an event is held back until the
//! event is known, so jumps that cannot be predicted (hard sync, frequency changes) are
//! corrected on both sides just like the regular ones.

use std::f32::consts::TAU;

use crate::drive::fix;

/// Highest frequency as a share of the sample rate (corrections need < 0.5).
pub const MAX_DT: f32 = 0.45;
/// Narrowest and widest pulse.
pub const MIN_WIDTH: f32 = 0.02;
/// See [`MIN_WIDTH`].
pub const MAX_WIDTH: f32 = 0.98;

/// Oscillator waveform.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum Wave {
    /// Pure tone.
    Sine,
    /// Soft, mostly odd harmonics.
    Triangle,
    /// All harmonics, the classic brass and string sound.
    #[default]
    Saw,
    /// Odd harmonics at width 0.5 (square), thinner and nasal as it narrows.
    Pulse,
}

/// Correction of a unit upward jump `tau` samples after it (negative: before it).
#[inline]
fn blep(tau: f32) -> f32 {
    if tau >= 0.0 {
        let a = 1.0 - tau;
        -0.5 * a * a
    } else {
        let a = 1.0 + tau;
        0.5 * a * a
    }
}

/// Correction of a corner where the slope rises by one per sample, `tau` samples away.
#[inline]
fn blamp(tau: f32) -> f32 {
    let a = 1.0 - tau.abs();
    a * a * a / 6.0
}

/// Corrections collected during one tick: for the new sample and for the held one.
#[derive(Default)]
struct Correction {
    now: f32,
    prev: f32,
}

impl Correction {
    /// A jump of `height`, `ago` samples (0..1) before the new sample.
    fn jump(&mut self, height: f32, ago: f32) {
        self.now += height * blep(ago);
        self.prev += height * blep(ago - 1.0);
    }

    /// A slope change of `delta` per sample, `ago` samples before the new sample.
    fn corner(&mut self, delta: f32, ago: f32) {
        self.now += delta * blamp(ago);
        self.prev += delta * blamp(ago - 1.0);
    }
}

/// One oscillator (a VCO).
#[derive(Clone, Copy, Debug)]
pub struct Oscillator {
    wave: Wave,
    width: f32,
    phase: f32,
    /// The previous sample, still open to corrections.
    held: f32,
    /// When the phase last wrapped (or was reset by sync): samples before the last output.
    wrapped: Option<f32>,
}

impl Oscillator {
    /// An oscillator at phase 0, pulse width 0.5.
    pub fn new(wave: Wave) -> Oscillator {
        Oscillator {
            wave,
            width: 0.5,
            phase: 0.0,
            held: 0.0,
            wrapped: None,
        }
    }

    /// Current waveform.
    pub fn wave(&self) -> Wave {
        self.wave
    }

    /// Changes the waveform (takes effect at once; change it while silent to avoid a click).
    pub fn set_wave(&mut self, wave: Wave) {
        self.wave = wave;
    }

    /// Pulse width, [`MIN_WIDTH`]..=[`MAX_WIDTH`] (0.5 = square). Smooth it when modulating.
    pub fn set_width(&mut self, width: f32) {
        self.width = fix(width, self.width, MIN_WIDTH, MAX_WIDTH);
    }

    /// Current phase, 0..1.
    pub fn phase(&self) -> f32 {
        self.phase
    }

    /// Moves the phase (0..1) without correcting the jump; for starting a note.
    pub fn set_phase(&mut self, phase: f32) {
        self.phase = if phase.is_finite() {
            phase.rem_euclid(1.0)
        } else {
            0.0
        };
    }

    /// Phase 0 and silence in the past.
    pub fn reset(&mut self) {
        self.phase = 0.0;
        self.held = 0.0;
        self.wrapped = None;
    }

    /// When the last tick crossed the end of a cycle (or was reset by sync), as samples
    /// before the sample it returned, 0..1; `None` if it did not. Feed it to a synced
    /// oscillator ([`Oscillator::tick_synced`]) or a [`SubOscillator`].
    pub fn wrapped(&self) -> Option<f32> {
        self.wrapped
    }

    /// Next sample, −1..1 (pulse: centred, without the offset a narrow pulse has).
    /// `dt` is the frequency divided by the sample rate; it can change every sample (FM,
    /// glide, vibrato) and is clamped to 0..=[`MAX_DT`].
    #[inline]
    pub fn tick(&mut self, dt: f32) -> f32 {
        self.tick_synced(dt, None)
    }

    /// Like [`Oscillator::tick`], with hard sync: `sync` is the master's
    /// [`Oscillator::wrapped`] from the same sample; the phase restarts at that moment.
    #[inline]
    pub fn tick_synced(&mut self, dt: f32, sync: Option<f32>) -> f32 {
        let dt = fix(dt, 0.0, 0.0, MAX_DT);
        let mut c = Correction::default();
        self.wrapped = None;
        match sync {
            Some(ago) if ago.is_finite() && dt > 0.0 => {
                let ago = ago.clamp(0.0, 0.999_999);
                // Up to the reset, then from phase 0 for the rest of the sample.
                let before = self.segment(self.phase, dt * (1.0 - ago), ago, dt, &mut c);
                let jump = self.value(0.0) - self.value(before);
                c.jump(jump, ago);
                c.corner(self.slope(0.0, dt) - self.slope(before, dt), ago);
                self.phase = self.segment(0.0, dt * ago, 0.0, dt, &mut c);
                if self.wrapped.is_none() {
                    self.wrapped = Some(ago);
                }
            }
            _ => self.phase = self.segment(self.phase, dt, 0.0, dt, &mut c),
        }
        let new = self.value(self.phase) + c.now;
        let out = self.held + c.prev;
        self.held = if new.is_finite() { new } else { 0.0 };
        out
    }

    /// Advances from `from` by `len` (< 1), ending `end_ago` samples before the new
    /// sample; corrects the events on the way. Returns the new phase.
    fn segment(&mut self, from: f32, len: f32, end_ago: f32, dt: f32, c: &mut Correction) -> f32 {
        let to = from + len;
        // An event at phase `at` (0..1) is crossed at `at` or `at + 1`.
        let crossed = |at: f32| -> Option<f32> {
            [at, at + 1.0]
                .into_iter()
                .find(|&e| from < e && e <= to)
                .map(|e| end_ago + (to - e) / dt)
        };
        let wrap = crossed(0.0);
        match self.wave {
            Wave::Sine => {}
            Wave::Saw => {
                if let Some(ago) = wrap {
                    c.jump(-2.0, ago);
                }
            }
            Wave::Pulse => {
                if let Some(ago) = wrap {
                    c.jump(2.0, ago);
                }
                if let Some(ago) = crossed(self.width) {
                    c.jump(-2.0, ago);
                }
            }
            Wave::Triangle => {
                if let Some(ago) = wrap {
                    c.corner(8.0 * dt, ago);
                }
                if let Some(ago) = crossed(0.5) {
                    c.corner(-8.0 * dt, ago);
                }
            }
        }
        if let Some(ago) = wrap {
            self.wrapped = Some(ago);
        }
        if to >= 1.0 { to - 1.0 } else { to }
    }

    /// The naive waveform at phase `p`.
    #[inline]
    fn value(&self, p: f32) -> f32 {
        match self.wave {
            Wave::Sine => (TAU * p).sin(),
            Wave::Triangle => {
                if p < 0.5 {
                    4.0 * p - 1.0
                } else {
                    3.0 - 4.0 * p
                }
            }
            Wave::Saw => 2.0 * p - 1.0,
            // Minus the mean (2w − 1), as an AC-coupled analog output.
            Wave::Pulse => (if p < self.width { 1.0 } else { -1.0 }) - (2.0 * self.width - 1.0),
        }
    }

    /// Slope of the naive waveform at phase `p`, per sample.
    fn slope(&self, p: f32, dt: f32) -> f32 {
        match self.wave {
            Wave::Sine => TAU * dt * (TAU * p).cos(),
            Wave::Triangle => {
                if p < 0.5 {
                    4.0 * dt
                } else {
                    -4.0 * dt
                }
            }
            Wave::Saw => 2.0 * dt,
            Wave::Pulse => 0.0,
        }
    }
}

/// A square one or two octaves below an [`Oscillator`]: it flips on the master's cycles,
/// so it follows its pitch, glide and sync exactly. Output is one sample late, like the
/// master's, so the two stay aligned.
#[derive(Clone, Copy, Debug)]
pub struct SubOscillator {
    octaves: u8,
    cycles: u8,
    high: bool,
    held: f32,
}

impl SubOscillator {
    /// A sub oscillator `octaves` (1 or 2) below its master.
    pub fn new(octaves: u8) -> SubOscillator {
        SubOscillator {
            octaves: octaves.clamp(1, 2),
            cycles: 0,
            high: true,
            held: 0.0,
        }
    }

    /// One or two octaves down.
    pub fn set_octaves(&mut self, octaves: u8) {
        self.octaves = octaves.clamp(1, 2);
    }

    /// How many octaves down.
    pub fn octaves(&self) -> u8 {
        self.octaves
    }

    /// Starts a cycle (high half), in step with a master that starts at phase 0.
    pub fn reset(&mut self) {
        self.cycles = 0;
        self.high = true;
        self.held = 0.0;
    }

    /// Next sample, ±1; `master_wrapped` is the master's [`Oscillator::wrapped`] after its
    /// tick for the same sample.
    #[inline]
    pub fn tick(&mut self, master_wrapped: Option<f32>) -> f32 {
        let mut c = Correction::default();
        if let Some(ago) = master_wrapped.filter(|a| a.is_finite()) {
            let ago = ago.clamp(0.0, 0.999_999);
            self.cycles = self.cycles.wrapping_add(1);
            if self.cycles.is_multiple_of(self.octaves) {
                self.high = !self.high;
                c.jump(if self.high { 2.0 } else { -2.0 }, ago);
            }
        }
        let new = (if self.high { 1.0 } else { -1.0 }) + c.now;
        let out = self.held + c.prev;
        self.held = new;
        out
    }
}
