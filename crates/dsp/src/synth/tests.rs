//! Synth building blocks: pitch, band limiting, filter responses, envelope timing;
//! processing runs inside `assert_no_alloc` (allocator from `crate::tests`).

use std::f32::consts::PI;

use assert_no_alloc::assert_no_alloc;

use super::*;
use crate::tests::{FS, SR, amplitude, db, peak, sine};

/// Half a second of an oscillator at `freq`, after the first half second.
fn osc_out(wave: Wave, width: f32, freq: f32) -> Vec<f32> {
    let mut o = Oscillator::new(wave);
    o.set_width(width);
    let mut y = vec![0.0; FS as usize];
    assert_no_alloc(|| y.iter_mut().for_each(|s| *s = o.tick(freq / SR)));
    y.split_off(FS as usize / 2)
}

/// Strongest alias of `y` (a tone at `f0`) relative to its fundamental, dB: the
/// harmonics above half the sample rate, folded back. Only aliases that land at least
/// 100 Hz from a real harmonic and below 16 kHz count.
fn worst_alias_db(y: &[f32], f0: f32) -> f32 {
    let fundamental = amplitude(y, f0);
    let nyquist = SR / 2.0;
    let mut worst = f32::MIN;
    let mut n = (nyquist / f0).ceil() as u32;
    while (n as f32) * f0 < 4.0 * SR {
        let f = n as f32 * f0;
        let folded = (f + nyquist).rem_euclid(SR) - nyquist;
        let alias = folded.abs();
        let off_harmonic = (alias / f0 - (alias / f0).round()).abs() * f0;
        if alias < 16_000.0 && off_harmonic > 100.0 {
            worst = worst.max(db(amplitude(y, alias) / fundamental));
        }
        n += 1;
    }
    worst
}

#[test]
fn oscillators_have_the_right_pitch_and_level() {
    let f = 440.0;
    let near = |a: f32, b: f32, what: &str| assert!((a - b).abs() < 0.01, "{what}: {a} vs {b}");
    near(amplitude(&osc_out(Wave::Sine, 0.5, f), f), 1.0, "sine");
    near(amplitude(&osc_out(Wave::Saw, 0.5, f), f), 2.0 / PI, "saw");
    near(
        amplitude(&osc_out(Wave::Pulse, 0.5, f), f),
        4.0 / PI,
        "square",
    );
    near(
        amplitude(&osc_out(Wave::Triangle, 0.5, f), f),
        8.0 / (PI * PI),
        "triangle",
    );
    // A square has no even harmonics; a 25 % pulse has a 2nd one.
    let square = osc_out(Wave::Pulse, 0.5, f);
    assert!(db(amplitude(&square, 2.0 * f) / amplitude(&square, f)) < -50.0);
    let narrow = osc_out(Wave::Pulse, 0.25, f);
    assert!(db(amplitude(&narrow, 2.0 * f) / amplitude(&narrow, f)) > -6.0);
    // No offset, whatever the width.
    for w in [0.1, 0.25, 0.5, 0.9] {
        let y = osc_out(Wave::Pulse, w, f);
        let mean = y.iter().sum::<f32>() / y.len() as f32;
        assert!(mean.abs() < 1e-3, "width {w}: mean {mean}");
    }
    assert!((note_to_hz(69.0) - 440.0).abs() < 1e-3);
    assert!((note_to_hz(60.0) - 261.6256).abs() < 1e-3);
    assert!((semitones_to_ratio(12.0) - 2.0).abs() < 1e-5);
}

#[test]
fn oscillators_alias_far_less_than_naive_ones() {
    // A high note whose harmonics fold back between its harmonics.
    let f0 = 2330.0;
    let naive: Vec<f32> = (0..FS as usize / 2)
        .map(|i| 2.0 * (i as f32 * f0 / SR).fract() - 1.0)
        .collect();
    let naive_alias = worst_alias_db(&naive, f0);
    for (wave, limit) in [
        (Wave::Saw, -34.0),
        (Wave::Pulse, -34.0),
        (Wave::Triangle, -60.0),
    ] {
        let a = worst_alias_db(&osc_out(wave, 0.5, f0), f0);
        println!("{wave:?}: worst alias {a:.1} dB (naive saw {naive_alias:.1} dB)");
        assert!(a < limit, "{wave:?}: {a} dB");
    }
    assert!(worst_alias_db(&osc_out(Wave::Saw, 0.5, f0), f0) < naive_alias - 10.0);
}

#[test]
fn hard_sync_locks_to_the_master() {
    let (fm, fs) = (200.0, 330.0);
    let mut master = Oscillator::new(Wave::Saw);
    let mut slave = Oscillator::new(Wave::Saw);
    let mut sub = SubOscillator::new(1);
    let n = FS as usize;
    let (mut y, mut s) = (vec![0.0; n], vec![0.0; n]);
    assert_no_alloc(|| {
        for (y, s) in y.iter_mut().zip(&mut s) {
            master.tick(fm / SR);
            *y = slave.tick_synced(fs / SR, master.wrapped());
            *s = sub.tick(master.wrapped());
        }
    });
    let y = &y[n / 2..];
    // Only harmonics of the master's pitch; the slave's own pitch is gone.
    assert!(amplitude(y, fm) > 0.2);
    assert!(db(amplitude(y, fs) / amplitude(y, fm)) < -40.0);
    assert!(peak(y) < 1.3);
    // The sub oscillator an octave below the master: a square at 100 Hz.
    let s = &s[n / 2..];
    assert!((amplitude(s, fm / 2.0) - 4.0 / PI).abs() < 0.01);
    assert!(amplitude(s, fm) < 0.01);
}

#[test]
fn sub_oscillator_follows_two_octaves_down() {
    let mut master = Oscillator::new(Wave::Pulse);
    let mut sub = SubOscillator::new(2);
    let f = 440.0;
    let mut y = vec![0.0; FS as usize];
    for s in y.iter_mut() {
        master.tick(f / SR);
        *s = sub.tick(master.wrapped());
    }
    let y = &y[FS as usize / 2..];
    assert!((amplitude(y, f / 4.0) - 4.0 / PI).abs() < 0.01);
    assert!(amplitude(y, f / 2.0) < 0.01);
}

#[test]
fn oscillators_survive_bad_input() {
    let mut o = Oscillator::new(Wave::Saw);
    let mut sub = SubOscillator::new(1);
    assert_no_alloc(|| {
        for dt in [f32::NAN, f32::INFINITY, -1.0, 0.0, 3.0, 0.01] {
            for sync in [None, Some(f32::NAN), Some(-5.0), Some(7.0), Some(0.5)] {
                let y = o.tick_synced(dt, sync);
                assert!(y.is_finite() && y.abs() < 3.0, "{dt} {sync:?}: {y}");
                assert!(sub.tick(o.wrapped()).is_finite());
            }
        }
    });
    o.set_width(f32::NAN);
    o.set_phase(f32::INFINITY);
    assert!((0.0..1.0).contains(&o.phase()));
}

/// Mean power of `x` after a band-pass at `freq` (Q about 1.4).
fn band_power(x: &[f32], freq: f32) -> f32 {
    let mut f = Svf::new(FS);
    f.set_mode(SvfMode::BandPass);
    let y: Vec<f32> = x.iter().map(|&s| f.process(s, freq, 0.7)).collect();
    y[FS as usize / 10..].iter().map(|v| v * v).sum::<f32>() / y.len() as f32
}

#[test]
fn white_noise_is_flat_and_pink_falls_per_octave() {
    let n = 4 * FS as usize;
    let mut white = Noise::new(NoiseColor::White, 1);
    let mut pink = Noise::new(NoiseColor::Pink, 1);
    let (mut w, mut p) = (vec![0.0; n], vec![0.0; n]);
    assert_no_alloc(|| {
        w.iter_mut().for_each(|s| *s = white.tick());
        p.iter_mut().for_each(|s| *s = pink.tick());
    });
    let mean = w.iter().sum::<f32>() / n as f32;
    let rms = (w.iter().map(|v| v * v).sum::<f32>() / n as f32).sqrt();
    assert!(
        mean.abs() < 0.01 && (rms - 0.577).abs() < 0.01,
        "{mean} {rms}"
    );
    assert!(peak(&p) < 1.5);
    // A constant-Q band six octaves higher is 64 times wider: +18 dB for white noise,
    // about the same for pink.
    let tilt = |x: &[f32]| 10.0 * (band_power(x, 6400.0) / band_power(x, 100.0)).log10();
    assert!((tilt(&w) - 18.06).abs() < 2.0, "white {}", tilt(&w));
    assert!(tilt(&p).abs() < 2.0, "pink {}", tilt(&p));
    // Different seeds, different noise.
    let mut other = Noise::new(NoiseColor::White, 2);
    assert!((0..100).any(|_| other.white() != white.white()));
}

#[test]
fn drift_wanders_slowly_with_unit_spread() {
    let rate = 1000.0;
    let mut d = Drift::with_rate(rate, 7);
    let n = (600.0 * rate) as usize;
    let y: Vec<f32> = (0..n).map(|_| d.tick()).collect();
    let y = &y[(10.0 * rate) as usize..];
    let rms = (y.iter().map(|v| v * v).sum::<f32>() / y.len() as f32).sqrt();
    assert!((rms - 1.0).abs() < 0.3, "rms {rms}");
    let step = y
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0, f32::max);
    assert!(step < 0.01, "step {step}");
}

/// Level of a quiet sine through a filter, dB, once settled.
fn filter_db(mut f: impl FnMut(f32) -> f32, freq: f32) -> f32 {
    let x = sine(freq, 0.01, FS as usize);
    let mut y = vec![0.0; x.len()];
    assert_no_alloc(|| {
        for (y, &x) in y.iter_mut().zip(&x) {
            *y = f(x);
        }
    });
    db(amplitude(&y[FS as usize / 2..], freq) / 0.01)
}

#[test]
fn ladder_slopes_and_resonance() {
    let ladder = |mode, res: f32, freq| {
        let mut l = Ladder::new(FS);
        l.set_mode(mode);
        filter_db(move |x| l.process(x, 1000.0, res), freq)
    };
    let lp24 = LadderMode::LowPass24;
    let lp12 = LadderMode::LowPass12;
    assert!(ladder(lp24, 0.0, 100.0).abs() < 0.3);
    // Four one-poles at the cutoff: −12 dB; two octaves up: about −48 dB.
    assert!((ladder(lp24, 0.0, 1000.0) + 12.0).abs() < 0.5);
    assert!(ladder(lp24, 0.0, 4000.0) < -45.0);
    assert!((ladder(lp12, 0.0, 1000.0) + 6.0).abs() < 0.5);
    let lp12_4k = ladder(lp12, 0.0, 4000.0);
    assert!(lp12_4k < -20.0 && lp12_4k > -30.0, "{lp12_4k}");
    // Resonance: a peak at the cutoff, thinner bass (half the loss made up).
    assert!(ladder(lp24, 0.9, 1000.0) > 6.0);
    let bass = ladder(lp24, 0.9, 100.0);
    assert!(bass < -2.0 && bass > -6.0, "{bass}");
}

#[test]
fn ladder_self_oscillates_at_the_cutoff_and_stays_bounded() {
    let mut l = Ladder::new(FS);
    let n = 2 * FS as usize;
    let mut y = vec![0.0; n];
    assert_no_alloc(|| {
        for (i, y) in y.iter_mut().enumerate() {
            *y = l.process(if i == 0 { 0.1 } else { 0.0 }, 880.0, 1.0);
        }
    });
    let tail = &y[n / 2..];
    assert!(peak(tail) > 0.05 && peak(tail) < 2.0, "{}", peak(tail));
    let crossings = tail
        .windows(2)
        .filter(|w| w[0] < 0.0 && w[1] >= 0.0)
        .count() as f32;
    let freq = crossings / (tail.len() as f32 / SR);
    assert!((freq / 880.0 - 1.0).abs() < 0.05, "{freq} Hz");
    // Loud input saturates instead of blowing up.
    let mut l = Ladder::new(FS);
    l.set_drive(4.0);
    let loud = sine(110.0, 10.0, FS as usize);
    let out: Vec<f32> = loud.iter().map(|&x| l.process(x, 5000.0, 1.0)).collect();
    assert!(peak(&out) < 3.0, "{}", peak(&out));
}

#[test]
fn svf_modes() {
    let svf = |mode, freq| {
        let mut f = Svf::new(FS);
        f.set_mode(mode);
        filter_db(move |x| f.process(x, 1000.0, 0.0), freq)
    };
    // Q = 0.5 at no resonance: −6 dB at the cutoff.
    assert!((svf(SvfMode::LowPass, 1000.0) + 6.0).abs() < 0.3);
    assert!((svf(SvfMode::HighPass, 1000.0) + 6.0).abs() < 0.3);
    assert!(svf(SvfMode::BandPass, 1000.0).abs() < 0.3);
    assert!(svf(SvfMode::Notch, 1000.0) < -40.0);
    assert!(svf(SvfMode::LowPass, 8000.0) < -30.0);
    assert!(svf(SvfMode::HighPass, 125.0) < -30.0);
    assert!(svf(SvfMode::Notch, 100.0).abs() < 0.5);
    // Full resonance: Q = 20 (+26 dB) at the cutoff of the low-pass.
    let mut f = Svf::new(FS);
    let peak_db = filter_db(move |x| f.process(x, 1000.0, 1.0), 1000.0);
    assert!((peak_db - 26.0).abs() < 1.0, "{peak_db}");
}

#[test]
fn filters_survive_bad_input_and_sweeps() {
    let mut l = Ladder::new(FS);
    let mut s = Svf::new(FS);
    let mut o = Oscillator::new(Wave::Saw);
    assert_no_alloc(|| {
        for i in 0..FS as usize {
            let x = o.tick(110.0 / SR);
            // A fast sweep over the whole range.
            let cutoff = 20.0 * 1000f32.powf(0.5 + 0.5 * (i as f32 * 0.01).sin());
            let a = l.process(x, cutoff, 0.95);
            let b = s.process(x, cutoff, 0.95);
            assert!(a.abs() < 5.0 && b.is_finite() && b.abs() < 100.0, "{a} {b}");
        }
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert!(l.process(bad, 1000.0, 0.5).is_finite());
            assert!(l.process(0.5, bad, bad).is_finite());
            assert!(s.process(bad, 1000.0, 0.5).is_finite());
            assert!(s.process(0.5, bad, bad).is_finite());
        }
        l.flush();
        s.flush();
    });
}

#[test]
fn envelope_follows_its_times() {
    let mut e = Envelope::new(FS);
    let s = EnvelopeSettings {
        attack_s: 0.01,
        decay_s: 0.1,
        sustain: 0.5,
        release_s: 0.2,
    };
    e.set(&s);
    assert!(e.is_idle() && e.tick() == 0.0);
    let ms = |m: f32| (m * SR / 1000.0) as usize;
    let mut levels = vec![0.0; ms(1000.0)];
    assert_no_alloc(|| {
        e.gate_on();
        e.process(&mut levels);
    });
    // Attack: reaches 1 after 10 ms, rising all the way and faster at the start.
    let top = levels.iter().position(|&l| l >= 1.0).unwrap();
    assert!(top.abs_diff(ms(10.0)) <= 1, "{top}");
    assert!(levels[..top].windows(2).all(|w| w[1] > w[0]));
    assert!(levels[ms(5.0)] > 0.5);
    // Decay: then down to the sustain level, which holds.
    assert!(levels[ms(50.0)] < 0.6 && levels[ms(50.0)] > 0.5);
    assert_eq!(e.stage(), Stage::Sustain);
    assert_eq!(e.level(), 0.5);
    // Release: silent within its time, after an exponential fall.
    e.gate_off();
    let mut release = vec![0.0; ms(200.0)];
    e.process(&mut release);
    assert!(e.is_idle(), "{}", e.level());
    assert!(release[ms(50.0)] < 0.25);
    // Retrigger during release: no jump.
    e.gate_on();
    e.process(&mut levels[..ms(5.0)]);
    e.gate_off();
    let before = e.level();
    let next = e.tick();
    assert!(next <= before && before - next < 0.01);
    e.gate_on();
    let from = e.level();
    assert!((e.tick() - from).abs() < 0.05);
    // A stolen voice is silent within a few milliseconds.
    e.choke();
    let mut choke = vec![0.0; ms(1000.0 * envelope::CHOKE_S) + 2];
    e.process(&mut choke);
    assert!(e.is_idle());
}

#[test]
fn envelope_settings_are_clamped_and_sustain_follows_the_knob() {
    let bad = EnvelopeSettings {
        attack_s: f32::NAN,
        decay_s: -3.0,
        sustain: 7.0,
        release_s: f32::INFINITY,
    }
    .clamped();
    assert_eq!(bad.attack_s, EnvelopeSettings::default().attack_s);
    assert_eq!(bad.decay_s, envelope::DECAY_RANGE.0);
    assert_eq!(bad.sustain, 1.0);
    assert_eq!(bad.release_s, EnvelopeSettings::default().release_s);
    let mut e = Envelope::new(FS);
    e.gate_on();
    for _ in 0..FS {
        e.tick();
    }
    e.set(&EnvelopeSettings {
        sustain: 0.2,
        ..EnvelopeSettings::default()
    });
    let first = e.tick();
    assert!(first > 0.65, "no jump: {first}");
    for _ in 0..FS / 10 {
        e.tick();
    }
    assert!((e.level() - 0.2).abs() < 1e-3);
}

#[test]
fn lfo_shapes_rate_and_fade_in() {
    let mut lfo = Lfo::new(FS, 3);
    for shape in [
        LfoShape::Sine,
        LfoShape::Triangle,
        LfoShape::SawUp,
        LfoShape::SawDown,
        LfoShape::Square,
        LfoShape::SampleHold,
        LfoShape::Smooth,
    ] {
        lfo.set(&LfoSettings {
            shape,
            rate_hz: 4.0,
            delay_s: 0.0,
        });
        lfo.retrigger();
        let mut y = vec![0.0; FS as usize];
        assert_no_alloc(|| y.iter_mut().for_each(|s| *s = lfo.tick()));
        assert!(peak(&y) <= 1.0, "{shape:?}");
        // Period of 4 Hz: 12 000 samples.
        let period = FS as usize / 4;
        // Rounding may move a jump by a sample.
        let repeats = y[..period]
            .iter()
            .zip(&y[period..])
            .filter(|(a, b)| (*a - *b).abs() > 1e-3)
            .count()
            <= 2;
        let random = matches!(shape, LfoShape::SampleHold | LfoShape::Smooth);
        assert_eq!(repeats, !random, "{shape:?}");
        if !random {
            assert!(peak(&y) > 0.99, "{shape:?}");
        }
    }
    // The sine and the triangle start at 0 going up.
    for shape in [LfoShape::Sine, LfoShape::Triangle] {
        lfo.set(&LfoSettings {
            shape,
            ..LfoSettings::default()
        });
        lfo.retrigger();
        let (a, b) = (lfo.tick(), lfo.tick());
        assert!(a.abs() < 1e-3 && b > a, "{shape:?}");
    }
    // Sample & hold: steps once a cycle.
    lfo.set(&LfoSettings {
        shape: LfoShape::SampleHold,
        rate_hz: 10.0,
        delay_s: 0.0,
    });
    lfo.retrigger();
    let y: Vec<f32> = (0..FS).map(|_| lfo.tick()).collect();
    let steps = y.windows(2).filter(|w| w[0] != w[1]).count();
    assert!((9..=10).contains(&steps), "{steps}");
    // Fade-in: silent at the start, full after the delay.
    lfo.set(&LfoSettings {
        shape: LfoShape::Square,
        rate_hz: 5.0,
        delay_s: 0.5,
    });
    lfo.retrigger();
    let y: Vec<f32> = (0..FS).map(|_| lfo.tick()).collect();
    assert!(y[0].abs() < 1e-3 && (y[FS as usize / 4].abs() - 0.5).abs() < 0.01);
    assert!(y[FS as usize * 3 / 4].abs() > 0.999);
    // Bad settings fall back into range.
    let s = LfoSettings {
        rate_hz: f32::NAN,
        delay_s: 99.0,
        ..LfoSettings::default()
    }
    .clamped();
    assert_eq!(s.rate_hz, LfoSettings::default().rate_hz);
    assert_eq!(s.delay_s, lfo::MAX_DELAY_S);
}

#[test]
#[ignore = "timing; run with --ignored --nocapture"]
fn synth_voice_cost() {
    // A full voice: three oscillators (one synced), sub, noise, ladder, two envelopes,
    // LFO, drift; 16 of them for one second.
    let voices = 16;
    let mut oscs: Vec<[Oscillator; 3]> = (0..voices)
        .map(|_| [Oscillator::new(Wave::Saw); 3])
        .collect();
    let mut subs = vec![SubOscillator::new(1); voices];
    let mut noise = vec![Noise::new(NoiseColor::Pink, 1); voices];
    let mut ladders = vec![Ladder::new(FS); voices];
    let mut envs = vec![Envelope::new(FS); 2 * voices];
    let mut lfos = vec![Lfo::new(FS, 1); voices];
    let mut drifts = vec![Drift::new(FS, 1); voices];
    envs.iter_mut().for_each(Envelope::gate_on);
    let mut out = vec![0.0f32; FS as usize];
    let t = std::time::Instant::now();
    for v in 0..voices {
        let f = note_to_hz(48.0 + v as f32) / SR;
        for o in out.iter_mut() {
            let pitch = f * (1.0 + 0.001 * drifts[v].tick() + 0.003 * lfos[v].tick());
            let [a, b, c] = &mut oscs[v];
            let mut x = a.tick(pitch);
            x += b.tick_synced(pitch * 1.5, a.wrapped());
            x += c.tick(pitch * 1.003);
            x += subs[v].tick(a.wrapped()) + 0.1 * noise[v].tick();
            let cutoff = 200.0 + 4000.0 * envs[2 * v].tick();
            *o += ladders[v].process(x, cutoff, 0.5) * envs[2 * v + 1].tick();
        }
    }
    let cost = t.elapsed().as_secs_f32();
    println!(
        "CPU per second of audio, {voices} voices: {:.1}% ({:.2}% per voice)",
        cost * 100.0,
        cost * 100.0 / voices as f32
    );
    assert!(out.iter().all(|v| v.is_finite()));
}
