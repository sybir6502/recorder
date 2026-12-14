//! A guitar pedalboard: wah, drives, chorus, flanger and delay in a chain whose order the
//! player chooses, each pedal switched on and off without a click.
//!
//! Switching a pedal crossfades it in or out (10 ms). A new order fades the board out,
//! swaps and fades back in (5 ms each way). A pedal switched on from fully off starts
//! with empty filters and delay lines, so an old echo does not come back.

use crate::delay::{Delay, DelaySettings};
use crate::drive::{Drive, DriveKind, DriveSettings, fix};
use crate::modulation::{Chorus, ChorusSettings, Flanger, FlangerSettings};
use crate::ramp::Ramp;
use crate::wah::{Wah, WahSettings};

/// Number of pedals.
pub const PEDALS: usize = 9;
const SWITCH_S: f32 = 0.01;
const REORDER_S: f32 = 0.005;

/// One pedal of the board.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum Pedal {
    /// Wah-wah ([`Wah`]).
    Wah,
    /// Octave fuzz.
    OctaveFuzz,
    /// Fuzz.
    Fuzz,
    /// Clean boost.
    Boost,
    /// Overdrive.
    Overdrive,
    /// Distortion.
    Distortion,
    /// Chorus ([`Chorus`]).
    Chorus,
    /// Flanger ([`Flanger`]).
    Flanger,
    /// Echo ([`Delay`], blended with the dry signal).
    Delay,
}

impl Pedal {
    /// Every pedal, in the default order.
    pub const ALL: [Pedal; PEDALS] = [
        Pedal::Wah,
        Pedal::OctaveFuzz,
        Pedal::Fuzz,
        Pedal::Boost,
        Pedal::Overdrive,
        Pedal::Distortion,
        Pedal::Chorus,
        Pedal::Flanger,
        Pedal::Delay,
    ];

    /// Position in [`Pedal::ALL`] (the index into [`PedalboardSettings::on`]).
    pub fn index(self) -> usize {
        self as usize
    }

    fn drive(self) -> Option<(usize, DriveKind)> {
        Some(match self {
            Pedal::OctaveFuzz => (0, DriveKind::OctaveFuzz),
            Pedal::Fuzz => (1, DriveKind::Fuzz),
            Pedal::Boost => (2, DriveKind::Boost),
            Pedal::Overdrive => (3, DriveKind::Overdrive),
            Pedal::Distortion => (4, DriveKind::Distortion),
            _ => return None,
        })
    }
}

/// Everything the player sets, except the wah pedal's position.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(default))]
pub struct PedalboardSettings {
    /// The chain, first to last; every pedal once.
    pub order: [Pedal; PEDALS],
    /// Which pedals are on, by [`Pedal::index`].
    pub on: [bool; PEDALS],
    /// Wah filter.
    pub wah: WahSettings,
    /// Octave fuzz knobs.
    pub octave_fuzz: DriveSettings,
    /// Fuzz knobs.
    pub fuzz: DriveSettings,
    /// Boost knobs.
    pub boost: DriveSettings,
    /// Overdrive knobs.
    pub overdrive: DriveSettings,
    /// Distortion knobs.
    pub distortion: DriveSettings,
    /// Chorus knobs.
    pub chorus: ChorusSettings,
    /// Flanger knobs.
    pub flanger: FlangerSettings,
    /// Echo time, feedback and damping (ping-pong is ignored: the board is mono).
    pub delay: DelaySettings,
    /// Level of the echoes against the dry signal, 0..=1.
    pub delay_mix: f32,
}

impl Default for PedalboardSettings {
    fn default() -> Self {
        PedalboardSettings {
            order: Pedal::ALL,
            on: [false; PEDALS],
            wah: WahSettings::default(),
            octave_fuzz: DriveSettings::default(),
            fuzz: DriveSettings::default(),
            boost: DriveSettings {
                drive: 0.25,
                ..DriveSettings::default()
            },
            overdrive: DriveSettings::default(),
            distortion: DriveSettings::default(),
            chorus: ChorusSettings::default(),
            flanger: FlangerSettings::default(),
            delay: DelaySettings::default(),
            delay_mix: 0.4,
        }
    }
}

impl PedalboardSettings {
    /// The settings with every value in range; an order that is not every pedal once
    /// becomes the default order.
    pub fn clamped(&self) -> PedalboardSettings {
        let d = PedalboardSettings::default();
        let complete = Pedal::ALL.iter().all(|p| self.order.contains(p));
        PedalboardSettings {
            order: if complete { self.order } else { d.order },
            on: self.on,
            wah: self.wah.clamped(),
            octave_fuzz: self.octave_fuzz.clamped(),
            fuzz: self.fuzz.clamped(),
            boost: self.boost.clamped(),
            overdrive: self.overdrive.clamped(),
            distortion: self.distortion.clamped(),
            chorus: self.chorus.clamped(),
            flanger: self.flanger.clamped(),
            delay: DelaySettings {
                ping_pong: false,
                ..self.delay.clamped()
            },
            delay_mix: fix(self.delay_mix, d.delay_mix, 0.0, 1.0),
        }
    }

    /// Knobs of a drive pedal.
    pub fn drive(&self, pedal: Pedal) -> Option<&DriveSettings> {
        Some(match pedal {
            Pedal::OctaveFuzz => &self.octave_fuzz,
            Pedal::Fuzz => &self.fuzz,
            Pedal::Boost => &self.boost,
            Pedal::Overdrive => &self.overdrive,
            Pedal::Distortion => &self.distortion,
            _ => return None,
        })
    }

    /// Knobs of a drive pedal, to change them.
    pub fn drive_mut(&mut self, pedal: Pedal) -> Option<&mut DriveSettings> {
        Some(match pedal {
            Pedal::OctaveFuzz => &mut self.octave_fuzz,
            Pedal::Fuzz => &mut self.fuzz,
            Pedal::Boost => &mut self.boost,
            Pedal::Overdrive => &mut self.overdrive,
            Pedal::Distortion => &mut self.distortion,
            _ => return None,
        })
    }
}

/// The pedals of one mono channel.
pub struct Pedalboard {
    settings: PedalboardSettings,
    /// The order playing now (it changes once the board has faded out).
    order: [Pedal; PEDALS],
    wah: Wah,
    drives: [Drive; 5],
    chorus: Chorus,
    flanger: Flanger,
    delay: Delay,
    /// How much of each pedal is heard, by [`Pedal::index`].
    mixes: [Ramp; PEDALS],
    fade: Ramp,
    dry: Vec<f32>,
    left: Vec<f32>,
    right: Vec<f32>,
}

impl Pedalboard {
    /// A board with every pedal off. Allocates; `process` takes buffers of any length,
    /// in pieces of `max_block`.
    pub fn new(sample_rate: u32, max_block: usize) -> Pedalboard {
        let block = max_block.max(1);
        let drive = |kind| Drive::new(kind, sample_rate);
        let mut board = Pedalboard {
            settings: PedalboardSettings::default(),
            order: Pedal::ALL,
            wah: Wah::new(sample_rate),
            drives: [
                drive(DriveKind::OctaveFuzz),
                drive(DriveKind::Fuzz),
                drive(DriveKind::Boost),
                drive(DriveKind::Overdrive),
                drive(DriveKind::Distortion),
            ],
            chorus: Chorus::new(sample_rate),
            flanger: Flanger::new(sample_rate),
            delay: Delay::new(sample_rate),
            mixes: [Ramp::with_time(0.0, sample_rate, SWITCH_S); PEDALS],
            fade: Ramp::with_time(1.0, sample_rate, REORDER_S),
            dry: vec![0.0; block],
            left: vec![0.0; block],
            right: vec![0.0; block],
        };
        board.set(&PedalboardSettings::default());
        board
    }

    /// Current settings (clamped).
    pub fn settings(&self) -> &PedalboardSettings {
        &self.settings
    }

    /// Applies new settings. No allocation: safe in the audio thread.
    pub fn set(&mut self, settings: &PedalboardSettings) {
        let s = settings.clamped();
        for p in Pedal::ALL {
            let i = p.index();
            let m = &mut self.mixes[i];
            if s.on[i] && m.is_steady() && m.value() == 0.0 {
                self.reset_pedal(p);
            }
            self.mixes[i].set(if s.on[i] { 1.0 } else { 0.0 });
        }
        self.wah.set(&s.wah);
        for p in Pedal::ALL {
            if let (Some((d, _)), Some(knobs)) = (p.drive(), s.drive(p)) {
                self.drives[d].set(knobs);
            }
        }
        self.chorus.set(&s.chorus);
        self.flanger.set(&s.flanger);
        self.delay.set(&s.delay);
        if s.order != self.order {
            self.fade.set(0.0);
        }
        self.settings = s;
    }

    /// Moves the wah pedal: 0 = heel down, 1 = toe down.
    pub fn set_wah_position(&mut self, position: f32) {
        self.wah.set_position(position);
    }

    /// The wah pedal's position.
    pub fn wah_position(&self) -> f32 {
        self.wah.position()
    }

    /// Clears every filter and delay line.
    pub fn reset(&mut self) {
        for p in Pedal::ALL {
            self.reset_pedal(p);
        }
    }

    fn reset_pedal(&mut self, p: Pedal) {
        match p {
            Pedal::Wah => self.wah.reset(),
            Pedal::Chorus => self.chorus.reset(),
            Pedal::Flanger => self.flanger.reset(),
            Pedal::Delay => self.delay.reset(),
            _ => {
                if let Some((d, _)) = p.drive() {
                    self.drives[d].reset();
                }
            }
        }
    }

    /// Runs `buf` through the chain, in place.
    pub fn process(&mut self, buf: &mut [f32]) {
        let block = self.dry.len();
        for piece in buf.chunks_mut(block) {
            self.process_piece(piece);
        }
    }

    fn process_piece(&mut self, buf: &mut [f32]) {
        let n = buf.len();
        for k in 0..PEDALS {
            let p = self.order[k];
            let m = self.mixes[p.index()];
            if m.is_steady() && m.value() == 0.0 {
                continue;
            }
            let blend = !m.is_steady() || m.value() != 1.0;
            if blend {
                self.dry[..n].copy_from_slice(buf);
            }
            self.run(p, buf);
            if blend {
                let ramp = &mut self.mixes[p.index()];
                for (y, d) in buf.iter_mut().zip(&self.dry[..n]) {
                    *y = d + (*y - d) * ramp.tick();
                }
            }
        }
        if !self.fade.is_steady() || self.fade.value() != 1.0 {
            self.fade.apply(buf);
            if self.fade.is_steady() && self.fade.value() == 0.0 {
                self.order = self.settings.order;
                self.fade.set(1.0);
            }
        }
        for x in buf.iter_mut() {
            if !x.is_finite() {
                *x = 0.0;
            }
        }
    }

    fn run(&mut self, p: Pedal, buf: &mut [f32]) {
        match p {
            Pedal::Wah => self.wah.process(buf),
            Pedal::Chorus => self.chorus.process(buf),
            Pedal::Flanger => self.flanger.process(buf),
            Pedal::Delay => {
                let n = buf.len();
                let (l, r) = (&mut self.left[..n], &mut self.right[..n]);
                l.copy_from_slice(buf);
                r.copy_from_slice(buf);
                self.delay.process(l, r);
                let mix = self.settings.delay_mix;
                for ((y, a), b) in buf.iter_mut().zip(l.iter()).zip(r.iter()) {
                    *y += mix * 0.5 * (a + b);
                }
            }
            _ => {
                if let Some((d, _)) = p.drive() {
                    self.drives[d].process(buf);
                }
            }
        }
    }
}
