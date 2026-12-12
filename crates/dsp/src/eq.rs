//! Channel equaliser: high-pass, 10-band graphic (ISO octaves), 4 parametric bands and
//! low-pass, in that order.
//!
//! [`Eq::set`] takes new settings at any time; frequencies, gains and Q glide to them and
//! sections fade in and out, so moving a control never clicks. Sections that do not change
//! the sound (disabled, or a bell or shelf at 0 dB) cost nothing.

use crate::biquad::{Biquad, Coefs};

/// Number of graphic bands.
pub const GRAPHIC_BANDS: usize = 10;
/// Centre frequencies of the graphic bands (ISO octaves).
pub const GRAPHIC_FREQS: [f32; GRAPHIC_BANDS] = [
    31.5, 63.0, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0,
];
/// Q of the graphic bands (one octave wide).
pub const GRAPHIC_Q: f32 = 1.41;
/// Graphic band range: ± this many dB.
pub const GRAPHIC_MAX_DB: f32 = 12.0;
/// Number of parametric bands.
pub const PARAM_BANDS: usize = 4;
/// Parametric band range: ± this many dB.
pub const PARAM_MAX_DB: f32 = 18.0;
/// Lowest frequency of any band or cut.
pub const MIN_FREQ: f32 = 20.0;
/// Highest frequency of any band or cut.
pub const MAX_FREQ: f32 = 20_000.0;
/// Narrowest-to-widest Q range of the parametric bands.
pub const MIN_Q: f32 = 0.1;
/// See [`MIN_Q`].
pub const MAX_Q: f32 = 10.0;
/// Q of the high- and low-pass filters (Butterworth, 12 dB/octave).
pub const CUT_Q: f32 = std::f32::consts::FRAC_1_SQRT_2;

const SECTIONS: usize = 2 + GRAPHIC_BANDS + PARAM_BANDS;
/// Parameters glide and coefficients are recomputed once per this many samples.
const CHUNK: usize = 32;
/// Time constant of the parameter glide.
const GLIDE_S: f32 = 0.02;
/// Fade time of a section switching on or off.
const FADE_S: f32 = 0.01;

/// Shape of a parametric band.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum Shape {
    /// Bell around the frequency.
    Peak,
    /// Everything below the frequency.
    LowShelf,
    /// Everything above the frequency.
    HighShelf,
}

/// One parametric band.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ParamBand {
    /// Off: the band does nothing.
    pub enabled: bool,
    /// Bell or shelf.
    pub shape: Shape,
    /// Centre (bell) or corner (shelf) frequency in Hz.
    pub freq: f32,
    /// Boost (positive) or cut in dB.
    pub gain_db: f32,
    /// Width: higher is narrower (for shelves: steepness, 0.7 is smooth).
    pub q: f32,
}

/// High- or low-pass filter.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Cut {
    /// Off: the filter does nothing.
    pub enabled: bool,
    /// Corner frequency in Hz (−3 dB).
    pub freq: f32,
}

/// Everything the user sets on an equaliser.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(default))]
pub struct EqSettings {
    /// Off: the whole equaliser is bypassed.
    pub enabled: bool,
    /// Removes rumble below its frequency.
    pub high_pass: Cut,
    /// Gains of the graphic bands in dB, at [`GRAPHIC_FREQS`].
    pub graphic: [f32; GRAPHIC_BANDS],
    /// Parametric bands.
    pub bands: [ParamBand; PARAM_BANDS],
    /// Removes hiss above its frequency.
    pub low_pass: Cut,
}

impl Default for EqSettings {
    /// Flat: everything at 0 dB, cuts off.
    fn default() -> Self {
        let band = |shape, freq, q| ParamBand {
            enabled: true,
            shape,
            freq,
            gain_db: 0.0,
            q,
        };
        EqSettings {
            enabled: true,
            high_pass: Cut {
                enabled: false,
                freq: 80.0,
            },
            graphic: [0.0; GRAPHIC_BANDS],
            bands: [
                band(Shape::LowShelf, 100.0, 0.7),
                band(Shape::Peak, 400.0, 1.0),
                band(Shape::Peak, 2000.0, 1.0),
                band(Shape::HighShelf, 8000.0, 0.7),
            ],
            low_pass: Cut {
                enabled: false,
                freq: 16000.0,
            },
        }
    }
}

/// `x` limited to `lo..=hi`; `fallback` if it is not a number.
fn limit(x: f32, lo: f32, hi: f32, fallback: f32) -> f32 {
    if x.is_finite() {
        x.clamp(lo, hi)
    } else {
        fallback
    }
}

impl EqSettings {
    /// The settings with every value in its allowed range (non-numbers replaced by defaults).
    pub fn clamped(&self) -> EqSettings {
        let d = EqSettings::default();
        let cut = |c: Cut, d: Cut| Cut {
            enabled: c.enabled,
            freq: limit(c.freq, MIN_FREQ, MAX_FREQ, d.freq),
        };
        let mut s = *self;
        s.high_pass = cut(s.high_pass, d.high_pass);
        s.low_pass = cut(s.low_pass, d.low_pass);
        for g in s.graphic.iter_mut() {
            *g = limit(*g, -GRAPHIC_MAX_DB, GRAPHIC_MAX_DB, 0.0);
        }
        for (b, d) in s.bands.iter_mut().zip(d.bands) {
            b.freq = limit(b.freq, MIN_FREQ, MAX_FREQ, d.freq);
            b.gain_db = limit(b.gain_db, -PARAM_MAX_DB, PARAM_MAX_DB, 0.0);
            b.q = limit(b.q, MIN_Q, MAX_Q, d.q);
        }
        s
    }

    /// Whether the settings change the sound at all.
    pub fn is_flat(&self) -> bool {
        !self.clamped().specs().iter().any(Spec::active)
    }

    /// Gain of the whole equaliser at `freq`, in dB (for drawing its curve).
    pub fn response_db(&self, sample_rate: u32, freq: f32) -> f32 {
        let sr = sample_rate as f32;
        self.clamped()
            .specs()
            .iter()
            .filter(|s| s.active())
            .map(|s| 20.0 * s.coefs(sr).magnitude(sr, freq).log10())
            .sum()
    }

    fn specs(&self) -> [Spec; SECTIONS] {
        let on = self.enabled;
        let cut = |kind, c: Cut| Spec {
            kind,
            on: on && c.enabled,
            freq: c.freq,
            gain_db: 0.0,
            q: CUT_Q,
        };
        let mut specs = [cut(Kind::HighPass, self.high_pass); SECTIONS];
        for (k, &g) in self.graphic.iter().enumerate() {
            specs[1 + k] = Spec {
                kind: Kind::Peak,
                on,
                freq: GRAPHIC_FREQS[k],
                gain_db: g,
                q: GRAPHIC_Q,
            };
        }
        for (k, b) in self.bands.iter().enumerate() {
            specs[1 + GRAPHIC_BANDS + k] = Spec {
                kind: match b.shape {
                    Shape::Peak => Kind::Peak,
                    Shape::LowShelf => Kind::LowShelf,
                    Shape::HighShelf => Kind::HighShelf,
                },
                on: on && b.enabled,
                freq: b.freq,
                gain_db: b.gain_db,
                q: b.q,
            };
        }
        specs[SECTIONS - 1] = cut(Kind::LowPass, self.low_pass);
        specs
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    HighPass,
    LowPass,
    Peak,
    LowShelf,
    HighShelf,
}

/// One filter of the chain as it should sound.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Spec {
    kind: Kind,
    on: bool,
    freq: f32,
    gain_db: f32,
    q: f32,
}

impl Spec {
    fn coefs(&self, sr: f32) -> Coefs {
        match self.kind {
            Kind::HighPass => Coefs::high_pass(sr, self.freq, self.q),
            Kind::LowPass => Coefs::low_pass(sr, self.freq, self.q),
            Kind::Peak => Coefs::peak(sr, self.freq, self.q, self.gain_db),
            Kind::LowShelf => Coefs::low_shelf(sr, self.freq, self.q, self.gain_db),
            Kind::HighShelf => Coefs::high_shelf(sr, self.freq, self.q, self.gain_db),
        }
    }

    /// Whether the section changes the sound.
    fn active(&self) -> bool {
        let gain_shape = matches!(self.kind, Kind::Peak | Kind::LowShelf | Kind::HighShelf);
        self.on && !(gain_shape && self.gain_db == 0.0)
    }
}

/// Moves `x` a fraction `k` of the way to `to`, logarithmically; snaps when close.
fn glide_log(x: f32, to: f32, k: f32) -> f32 {
    let d = (to / x).ln();
    if d.abs() < 1e-3 {
        to
    } else {
        x * (d * k).exp()
    }
}

fn glide_lin(x: f32, to: f32, k: f32) -> f32 {
    let d = to - x;
    if d.abs() < 0.01 { to } else { x + d * k }
}

#[derive(Clone, Copy)]
struct Section {
    filter: Biquad,
    /// Parameters the filter uses now.
    now: Spec,
    /// Parameters it glides to.
    target: Spec,
    /// Share of the filtered signal (0 = bypassed).
    wet: f32,
}

impl Section {
    /// Once per chunk: glides the parameters and returns the wanted wet level.
    fn step(&mut self, sr: f32, k: f32) -> f32 {
        let t = self.target;
        if self.now.kind != t.kind {
            // A different filter type: fade out, switch, then fade in.
            if self.wet == 0.0 {
                self.now = t;
                self.filter.reset();
                self.filter.coefs = t.coefs(sr);
            }
            return 0.0;
        }
        let want = if t.active() { 1.0 } else { 0.0 };
        if self.wet == 0.0 && want == 0.0 {
            // Silent anyway: jump, so it fades in at the right setting next time.
            self.now = t;
            return 0.0;
        }
        if self.now != t {
            let n = &mut self.now;
            n.on = t.on;
            n.freq = glide_log(n.freq, t.freq, k);
            n.q = glide_log(n.q, t.q, k);
            n.gain_db = glide_lin(n.gain_db, t.gain_db, k);
            self.filter.coefs = n.coefs(sr);
        }
        want
    }

    fn run(&mut self, buf: &mut [f32], want: f32, fade: f32) {
        if self.wet == 0.0 && want == 0.0 {
            self.filter.reset();
            return;
        }
        if self.wet == 1.0 && want == 1.0 {
            for x in buf.iter_mut() {
                *x = self.filter.process(*x);
            }
        } else {
            for x in buf.iter_mut() {
                self.wet = if want > self.wet {
                    (self.wet + fade).min(want)
                } else {
                    (self.wet - fade).max(want)
                };
                let y = self.filter.process(*x);
                *x += self.wet * (y - *x);
            }
        }
        self.filter.flush();
    }
}

/// An equaliser for one channel.
pub struct Eq {
    sample_rate: f32,
    settings: EqSettings,
    sections: [Section; SECTIONS],
    /// Glide fraction per chunk.
    glide: f32,
    /// Wet change per sample.
    fade: f32,
}

impl Eq {
    /// A flat equaliser.
    pub fn new(sample_rate: u32) -> Eq {
        let sr = sample_rate.max(1) as f32;
        let settings = EqSettings::default();
        let sections = settings.specs().map(|s| Section {
            filter: Biquad::new(s.coefs(sr)),
            now: s,
            target: s,
            wet: if s.active() { 1.0 } else { 0.0 },
        });
        Eq {
            sample_rate: sr,
            settings,
            sections,
            glide: 1.0 - (-(CHUNK as f32) / (GLIDE_S * sr)).exp(),
            fade: 1.0 / (FADE_S * sr),
        }
    }

    /// Current settings (clamped).
    pub fn settings(&self) -> EqSettings {
        self.settings
    }

    /// Glides to new settings. Real-time safe.
    pub fn set(&mut self, settings: &EqSettings) {
        self.settings = settings.clamped();
        for (sec, spec) in self.sections.iter_mut().zip(self.settings.specs()) {
            sec.target = spec;
        }
    }

    /// Jumps to the current settings and clears the filters (for a new signal).
    pub fn reset(&mut self) {
        let sr = self.sample_rate;
        for sec in self.sections.iter_mut() {
            sec.now = sec.target;
            sec.filter = Biquad::new(sec.now.coefs(sr));
            sec.wet = if sec.now.active() { 1.0 } else { 0.0 };
        }
    }

    /// Equalises a buffer in place. Real-time safe.
    pub fn process(&mut self, buf: &mut [f32]) {
        for chunk in buf.chunks_mut(CHUNK) {
            for sec in self.sections.iter_mut() {
                let want = sec.step(self.sample_rate, self.glide);
                sec.run(chunk, want, self.fade);
            }
        }
    }
}
