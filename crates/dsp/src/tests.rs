//! Filter responses, smooth changes, limiting; processing runs inside `assert_no_alloc`.

use std::f32::consts::PI;

use assert_no_alloc::assert_no_alloc;

use crate::eq::GRAPHIC_FREQS;
use crate::*;

#[global_allocator]
static ALLOC: assert_no_alloc::AllocDisabler = assert_no_alloc::AllocDisabler;

pub(crate) const FS: u32 = 48_000;
pub(crate) const SR: f32 = FS as f32;

pub(crate) fn db(x: f32) -> f32 {
    gain_to_db(x)
}

pub(crate) fn sine(freq: f32, amp: f32, n: usize) -> Vec<f32> {
    (0..n)
        .map(|i| amp * (2.0 * PI * freq * i as f32 / SR).sin())
        .collect()
}

/// Amplitude of the `freq` component of `x` (by correlation, exact for whole periods).
pub(crate) fn amplitude(x: &[f32], freq: f32) -> f32 {
    let (mut s, mut c) = (0.0f64, 0.0f64);
    for (i, &v) in x.iter().enumerate() {
        let ph = 2.0 * std::f64::consts::PI * freq as f64 * i as f64 / FS as f64;
        s += v as f64 * ph.sin();
        c += v as f64 * ph.cos();
    }
    (2.0 * (s * s + c * c).sqrt() / x.len() as f64) as f32
}

pub(crate) fn peak(x: &[f32]) -> f32 {
    x.iter().fold(0.0f32, |a, &b| a.max(b.abs()))
}

/// Level of a sine after an equaliser, in dB, measured once it has settled.
fn measured_db(eq: &mut Eq, freq: f32) -> f32 {
    eq.reset();
    let mut x = sine(freq, 0.1, FS as usize);
    assert_no_alloc(|| eq.process(&mut x));
    db(amplitude(&x[FS as usize / 2..], freq) / 0.1)
}

#[test]
fn cookbook_responses() {
    let near = |a: f32, b: f32| assert!((a - b).abs() < 0.05, "{a} vs {b}");
    near(
        db(Coefs::peak(SR, 1000.0, 1.0, 6.0).magnitude(SR, 1000.0)),
        6.0,
    );
    near(
        db(Coefs::peak(SR, 1000.0, 1.0, -9.0).magnitude(SR, 1000.0)),
        -9.0,
    );
    near(
        db(Coefs::low_pass(SR, 2000.0, eq::CUT_Q).magnitude(SR, 2000.0)),
        -3.01,
    );
    near(
        db(Coefs::high_pass(SR, 100.0, eq::CUT_Q).magnitude(SR, 100.0)),
        -3.01,
    );
    near(
        db(Coefs::low_shelf(SR, 200.0, 0.7, 6.0).magnitude(SR, 5.0)),
        6.0,
    );
    near(
        db(Coefs::low_shelf(SR, 200.0, 0.7, 6.0).magnitude(SR, 200.0)),
        3.0,
    );
    near(
        db(Coefs::high_shelf(SR, 4000.0, 0.7, -8.0).magnitude(SR, 23000.0)),
        -8.0,
    );
    // 12 dB/octave: two octaves below the corner is about 24 dB down.
    let hp = db(Coefs::high_pass(SR, 400.0, eq::CUT_Q).magnitude(SR, 100.0));
    assert!((-25.0..-23.0).contains(&hp), "{hp}");
}

#[test]
fn filtered_sine_matches_magnitude() {
    let c = Coefs::peak(SR, 3000.0, 2.0, 10.0);
    for f in [500.0, 3000.0, 6000.0] {
        let mut b = Biquad::new(c);
        let mut x = sine(f, 0.1, 24_000);
        b.process_buf(&mut x);
        let got = db(amplitude(&x[12_000..], f) / 0.1);
        let want = db(c.magnitude(SR, f));
        assert!((got - want).abs() < 0.05, "{f} Hz: {got} vs {want}");
    }
}

#[test]
fn default_eq_is_transparent() {
    let mut eq = Eq::new(FS);
    assert!(EqSettings::default().is_flat());
    let orig = sine(440.0, 0.5, 4096);
    let mut x = orig.clone();
    assert_no_alloc(|| eq.process(&mut x));
    assert_eq!(x, orig);
}

#[test]
fn eq_sounds_like_its_curve() {
    let mut s = EqSettings::default();
    s.high_pass.enabled = true;
    s.high_pass.freq = 60.0;
    s.graphic[5] = 6.0; // 1 kHz
    s.graphic[9] = -4.0; // 16 kHz
    s.bands[2] = ParamBand {
        enabled: true,
        shape: Shape::Peak,
        freq: 3000.0,
        gain_db: -9.0,
        q: 3.0,
    };
    s.bands[0].gain_db = 4.0; // low shelf 100 Hz
    let mut eq = Eq::new(FS);
    eq.set(&s);
    assert!(!s.is_flat());
    for f in [40.0, 100.0, 700.0, 1000.0, 3000.0, 5000.0, 12000.0] {
        let got = measured_db(&mut eq, f);
        let want = s.response_db(FS, f);
        assert!((got - want).abs() < 0.1, "{f} Hz: {got} vs {want}");
    }
    // Bypassing the whole equaliser makes it flat.
    s.enabled = false;
    eq.set(&s);
    assert!(measured_db(&mut eq, 1000.0).abs() < 0.01);
    assert_eq!(s.response_db(FS, 1000.0), 0.0);
}

#[test]
fn graphic_bands_sit_on_their_frequencies() {
    let mut s = EqSettings::default();
    for (k, &f) in GRAPHIC_FREQS.iter().enumerate() {
        s.graphic = [0.0; 10];
        s.graphic[k] = 12.0;
        let r = s.response_db(FS, f);
        assert!((r - 12.0).abs() < 0.2, "{f} Hz: {r}");
    }
}

/// Largest second difference of a signal: a click shows up as a spike.
fn roughness(x: &[f32]) -> f32 {
    x.windows(3)
        .map(|w| (w[0] - 2.0 * w[1] + w[2]).abs())
        .fold(0.0, f32::max)
}

#[test]
fn changes_do_not_click() {
    let mut eq = Eq::new(FS);
    let mut x = sine(1000.0, 0.2, FS as usize);
    let mut s = EqSettings::default();
    let steps: [&dyn Fn(&mut EqSettings); 6] = [
        &|s| s.graphic[5] = 12.0,
        &|s| s.bands[1].freq = 1000.0,
        &|s| s.bands[1].gain_db = 18.0,
        &|s| s.bands[1].shape = Shape::HighShelf,
        &|s| s.high_pass.enabled = true,
        &|s| s.enabled = false,
    ];
    let chunk = x.len() / steps.len();
    assert_no_alloc(|| {
        for (k, step) in steps.iter().enumerate() {
            step(&mut s);
            eq.set(&s);
            for block in x[k * chunk..(k + 1) * chunk].chunks_mut(64) {
                eq.process(block);
            }
        }
    });
    // A sine of amplitude `a` curves by at most a·w² per sample.
    let w = 2.0 * PI * 1000.0 / SR;
    let limit = peak(&x) * w * w * 1.5;
    let r = roughness(&x);
    assert!(r < limit, "roughness {r}, limit {limit}");
    assert!(x.iter().all(|v| v.is_finite()));
}

#[test]
fn settings_are_clamped() {
    let mut s = EqSettings::default();
    s.graphic[0] = 40.0;
    s.bands[0].freq = f32::NAN;
    s.bands[1].q = 0.0;
    s.low_pass.freq = 1e9;
    let c = s.clamped();
    assert_eq!(c.graphic[0], eq::GRAPHIC_MAX_DB);
    assert_eq!(c.bands[0].freq, EqSettings::default().bands[0].freq);
    assert_eq!(c.bands[1].q, eq::MIN_Q);
    assert_eq!(c.low_pass.freq, eq::MAX_FREQ);
    let mut e = Eq::new(FS);
    e.set(&s);
    let mut x = sine(100.0, 0.5, 2048);
    e.process(&mut x);
    assert!(x.iter().all(|v| v.is_finite()));
}

#[test]
fn ramp_reaches_target() {
    let mut r = Ramp::new(1.0, 100);
    r.set(0.0);
    let mut buf = vec![1.0; 150];
    assert_no_alloc(|| r.apply(&mut buf));
    assert!(r.is_steady());
    assert_eq!(r.value(), 0.0);
    assert_eq!(buf[99], 0.0);
    assert!((buf[49] - 0.5).abs() < 1e-5);
    assert!(buf.windows(2).all(|w| w[1] <= w[0]));
}

#[test]
fn pan_is_constant_power() {
    let (l, r) = pan_gains(0.0);
    assert!((l - r).abs() < 1e-6 && (l * l + r * r - 1.0).abs() < 1e-6);
    let (l, r) = pan_gains(-1.0);
    assert!((l - 1.0).abs() < 1e-6 && r.abs() < 1e-6);
    let (l, r) = pan_gains(0.4);
    assert!(r > l && (l * l + r * r - 1.0).abs() < 1e-6);
    assert_eq!(pan_gains(f32::NAN), pan_gains(0.0));
}

#[test]
fn limiter_holds_the_ceiling() {
    let mut lim = Limiter::new(FS);
    let ceiling = db_to_gain(-1.0);
    // Quiet, then a loud burst with sharp transients, then quiet again.
    let mut l = sine(220.0, 0.3, FS as usize);
    for (i, v) in l.iter_mut().enumerate().skip(10_000).take(10_000) {
        *v *= if i % 997 == 0 { 30.0 } else { 6.0 };
    }
    let orig = l.clone();
    let mut r: Vec<f32> = l.iter().map(|v| -v).collect();
    assert_no_alloc(|| {
        for (a, b) in l.chunks_mut(128).zip(r.chunks_mut(128)) {
            lim.process(a, b);
        }
    });
    assert!(peak(&l) <= ceiling + 1e-6, "{}", peak(&l));
    assert!(peak(&r) <= ceiling + 1e-6);
    // Below the ceiling the signal passes untouched, only delayed.
    let lat = lim.latency();
    for i in 1000..9000 {
        assert!((l[i + lat] - orig[i]).abs() < 1e-6);
    }
    // The gain has recovered well after the burst.
    for i in 40_000..47_000 {
        assert!((l[i + lat] - orig[i]).abs() < 1e-4);
    }
}

#[test]
fn gate_runs_without_allocating() {
    let mut g = Gate::new(FS);
    g.set(GateSettings {
        enabled: true,
        threshold_db: -30.0,
    });
    let x = sine(100.0, 0.001, 1000);
    let mut sum = 0.0;
    assert_no_alloc(|| {
        for &v in &x {
            sum += g.process(v);
        }
    });
    assert!(sum.is_finite());
}

/// Runs a stereo processor over an impulse (left, right) and `n` frames of silence.
fn impulse_response(
    n: usize,
    l0: f32,
    r0: f32,
    f: impl FnOnce(&mut [f32], &mut [f32]),
) -> [Vec<f32>; 2] {
    let (mut l, mut r) = (vec![0.0; n], vec![0.0; n]);
    l[0] = l0;
    r[0] = r0;
    assert_no_alloc(|| f(&mut l, &mut r));
    [l, r]
}

fn energy(x: &[f32]) -> f32 {
    x.iter().map(|v| v * v).sum()
}

#[test]
fn delay_echoes_at_the_set_time_and_feeds_back() {
    let mut d = Delay::new(FS);
    d.set(&DelaySettings {
        time_ms: 100.0,
        feedback: 0.5,
        damping_hz: 20_000.0,
        ping_pong: false,
    });
    d.reset();
    let t = 4800;
    let [l, r] = impulse_response(4 * t, 1.0, 0.5, |l, r| d.process(l, r));
    // 100 % wet: nothing before the first echo, which is the input itself.
    assert!(l[..t].iter().all(|&v| v == 0.0));
    assert_eq!((l[t], r[t]), (1.0, 0.5));
    assert!(l[t + 1..2 * t - 1].iter().all(|&v| v == 0.0));
    // Each later echo carries the feedback; the damping spreads it but keeps its sum.
    let sum = |x: &[f32]| x.iter().sum::<f32>();
    assert!((sum(&l[2 * t - 2..2 * t + 50]) - 0.5).abs() < 1e-3);
    assert!((sum(&l[3 * t - 2..3 * t + 100]) - 0.25).abs() < 1e-3);
    assert!((sum(&r[2 * t - 2..2 * t + 50]) - 0.25).abs() < 1e-3);
}

#[test]
fn ping_pong_alternates_sides() {
    let mut d = Delay::new(FS);
    d.set(&DelaySettings {
        time_ms: 50.0,
        feedback: 0.5,
        ping_pong: true,
        ..DelaySettings::default()
    });
    d.reset();
    let t = 2400;
    let [l, r] = impulse_response(4 * t, 1.0, 1.0, |l, r| d.process(l, r));
    // Sum of an echo (the damping spreads it over a few samples).
    let echo = |x: &[f32], k: usize| x[k * t - 2..k * t + 200].iter().sum::<f32>();
    // Mono input starts on the left, then bounces right, left, …
    assert!((echo(&l, 1) - 1.0).abs() < 1e-3 && echo(&r, 1) == 0.0);
    assert!((echo(&r, 2) - 0.5).abs() < 1e-3 && echo(&l, 2) == 0.0);
    assert!((echo(&l, 3) - 0.25).abs() < 1e-3 && echo(&r, 3) == 0.0);
}

#[test]
fn delay_time_changes_glide_and_bad_input_is_dropped() {
    let mut d = Delay::new(FS);
    d.set(&DelaySettings {
        feedback: 0.9,
        ..DelaySettings::default()
    });
    let mut l = sine(300.0, 0.5, 48_000);
    let mut r = l.clone();
    l[100] = f32::NAN;
    assert_no_alloc(|| {
        for (k, (cl, cr)) in l.chunks_mut(256).zip(r.chunks_mut(256)).enumerate() {
            let time_ms = if k % 20 < 10 { 30.0 } else { 900.0 };
            d.set(&DelaySettings {
                time_ms,
                feedback: 0.9,
                ..DelaySettings::default()
            });
            d.process(cl, cr);
        }
    });
    assert!(
        l.iter()
            .chain(r.iter())
            .all(|v| v.is_finite() && v.abs() < 10.0)
    );
    // Out-of-range settings are clamped.
    d.set(&DelaySettings {
        time_ms: 1e9,
        feedback: 7.0,
        damping_hz: f32::NAN,
        ping_pong: false,
    });
    let s = d.settings();
    assert_eq!(
        (s.time_ms, s.feedback),
        (delay::MAX_TIME_MS, delay::MAX_FEEDBACK)
    );
    assert_eq!(s.damping_hz, DelaySettings::default().damping_hz);
}

#[test]
fn reverb_tail_decays_and_swaps_without_allocating() {
    let settings = ReverbSettings {
        time_s: 1.0,
        ..ReverbSettings::default()
    };
    let mut rv = Reverb::new(FS, &settings);
    let n = 2 * FS as usize;
    let [l, r] = impulse_response(n, 1.0, 1.0, |l, r| rv.process(l, r));
    let at = |x: &[f32], s: f32| energy(&x[(s * SR) as usize..((s + 0.1) * SR) as usize]);
    assert!(
        at(&l, 0.1) > 0.0 && at(&r, 0.1) > 0.0,
        "a tail on both sides"
    );
    // About 1 s to −60 dB: 0.5 s later the tail is roughly 30 dB (1000×) weaker.
    let drop_db = 10.0 * (at(&l, 0.1) / at(&l, 0.6)).log10();
    assert!((15.0..50.0).contains(&drop_db), "{drop_db} dB");
    assert!(l.iter().chain(r.iter()).all(|v| v.is_finite()));

    // A new unit takes over without allocating; the old one comes back after its fade.
    let unit = ReverbUnit::new(
        FS,
        &ReverbSettings {
            time_s: 3.0,
            ..settings
        },
    );
    let mut back = None;
    let mut done = None;
    let (mut l, mut r) = (sine(200.0, 0.3, FS as usize), vec![0.0; FS as usize]);
    assert_no_alloc(|| {
        back = rv.swap(unit);
        for (cl, cr) in l.chunks_mut(512).zip(r.chunks_mut(512)) {
            rv.process(cl, cr);
            if let Some(u) = rv.finished() {
                done = Some(u);
            }
        }
    });
    assert!(back.is_none(), "nothing was fading before");
    assert_eq!(done.map(|u| u.settings().time_s), Some(1.0));
    assert_eq!(rv.settings().time_s, 3.0);
    assert!(l.iter().chain(r.iter()).all(|v| v.is_finite()));
}

#[test]
#[ignore = "timing; run with --ignored --nocapture"]
fn effects_cost() {
    let mut rv = Reverb::new(FS, &ReverbSettings::default());
    let mut d = Delay::new(FS);
    let mut l = sine(200.0, 0.3, FS as usize * 10);
    let mut r = l.clone();
    let t = std::time::Instant::now();
    rv.process(&mut l, &mut r);
    let reverb = t.elapsed().as_secs_f32() / 10.0;
    let t = std::time::Instant::now();
    d.process(&mut l, &mut r);
    let delay = t.elapsed().as_secs_f32() / 10.0;
    println!(
        "CPU per second of audio: reverb {:.1}%, delay {:.2}%",
        reverb * 100.0,
        delay * 100.0
    );
}

#[test]
fn compressor_follows_its_curve_with_automatic_makeup() {
    let s = CompressorSettings {
        enabled: true,
        threshold_db: -20.0,
        ratio: 4.0,
    };
    // Static curve: nothing well below the threshold, 3/4 of the excess above the knee.
    assert_eq!(s.reduction_db(-30.0), 0.0);
    assert!((s.reduction_db(-8.0) - 9.0).abs() < 1e-4);
    assert!(
        s.reduction_db(-20.0) > 0.0 && s.reduction_db(-20.0) < 1.0,
        "soft knee"
    );
    assert!((s.makeup_db() - 7.5).abs() < 1e-4);

    let mut c = Compressor::new(FS);
    c.set(&s);
    // A steady sine at −8 dB peak settles 9 dB down, then +7.5 dB make-up: −9.5 dB.
    let mut x = sine(1000.0, db_to_gain(-8.0), FS as usize);
    let mut deepest = 0.0;
    assert_no_alloc(|| deepest = c.process(&mut x));
    let tail = &x[x.len() - 4800..];
    let out_db = db(amplitude(tail, 1000.0));
    // The detector follows the waveform within each cycle, so the sine is reduced a little
    // less than a constant level would be.
    assert!((-10.5..-8.5).contains(&out_db), "{out_db}");
    assert!((8.0..9.5).contains(&deepest), "{deepest}");
    // Quiet material only gets the make-up gain once the release is over.
    let mut q = sine(1000.0, db_to_gain(-40.0), FS as usize);
    c.process(&mut q);
    let q_db = db(amplitude(&q[q.len() - 4800..], 1000.0));
    assert!((q_db - (-40.0 + 7.5)).abs() < 0.2, "{q_db}");
    assert!(c.reduction_db() < 0.1);
}

#[test]
fn disabled_compressor_is_transparent_and_settings_are_clamped() {
    let mut c = Compressor::new(FS);
    let mut x = sine(500.0, 0.9, 1000);
    let orig = x.clone();
    assert_eq!(c.process(&mut x), 0.0);
    assert_eq!(x, orig);
    c.set(&CompressorSettings {
        enabled: true,
        threshold_db: f32::NAN,
        ratio: 100.0,
    });
    let s = c.settings();
    assert_eq!((s.threshold_db, s.ratio), (-20.0, compressor::MAX_RATIO));
    let mut bad = vec![f32::NAN, f32::INFINITY, 0.5];
    c.process(&mut bad);
    assert!(c.reduction_db().is_finite());
}

// Guitar pedals.

/// Level of `freq` in a drive's output for a sine in, dB relative to the input sine.
fn drive_out(kind: DriveKind, s: DriveSettings, freq: f32, amp: f32) -> Vec<f32> {
    let mut d = Drive::new(kind, FS);
    d.set(&s);
    d.reset();
    let mut x = sine(freq, amp, FS as usize);
    assert_no_alloc(|| {
        for block in x.chunks_mut(128) {
            d.process(block);
        }
    });
    x.split_off(FS as usize / 2)
}

#[test]
fn clean_boost_is_transparent_at_zero_drive() {
    let s = DriveSettings {
        drive: 0.0,
        tone: 0.5,
        level_db: 0.0,
    };
    let y = drive_out(DriveKind::Boost, s, 1000.0, 0.3);
    let g = db(amplitude(&y, 1000.0) / 0.3);
    assert!(g.abs() < 0.2, "{g} dB");
    let s = DriveSettings { drive: 1.0, ..s };
    let g = db(amplitude(&drive_out(DriveKind::Boost, s, 1000.0, 0.01), 1000.0) / 0.01);
    assert!((g - 24.0).abs() < 0.5, "{g} dB");
}

#[test]
fn drives_add_harmonics_without_aliasing() {
    let s = DriveSettings {
        drive: 0.8,
        ..DriveSettings::default()
    };
    for kind in [
        DriveKind::Overdrive,
        DriveKind::Distortion,
        DriveKind::Fuzz,
        DriveKind::OctaveFuzz,
    ] {
        let y = drive_out(kind, s, 1000.0, 0.2);
        let fundamental = amplitude(&y, 1000.0);
        let harmonics = amplitude(&y, 2000.0).max(amplitude(&y, 3000.0));
        assert!(
            harmonics > 0.1 * fundamental,
            "{kind:?}: {harmonics} vs {fundamental}"
        );
        assert!(peak(&y) < 2.0, "{kind:?}: peak {}", peak(&y));
        // The highest note of a guitar (E6, rounded to fit the window): its harmonics
        // above half the sample rate must not come back between the harmonics.
        let f0 = 1320.0;
        let y = drive_out(kind, s, f0, 0.3);
        let reference = (1..8)
            .map(|n| amplitude(&y, f0 * n as f32))
            .fold(0.0, f32::max);
        for k in 0..17 {
            let between = f0 * (k as f32 + 0.5);
            let a = db(amplitude(&y, between) / reference);
            assert!(a < -50.0, "{kind:?}: {a} dB at {between} Hz");
        }
    }
}

#[test]
fn octave_fuzz_adds_the_octave() {
    let s = DriveSettings {
        drive: 0.3,
        ..DriveSettings::default()
    };
    let octave = |kind| {
        let y = drive_out(kind, s, 440.0, 0.2);
        amplitude(&y, 880.0) / amplitude(&y, 440.0)
    };
    assert!(
        octave(DriveKind::OctaveFuzz) > 3.0 * octave(DriveKind::Fuzz),
        "{} vs {}",
        octave(DriveKind::OctaveFuzz),
        octave(DriveKind::Fuzz)
    );
}

#[test]
fn wah_follows_the_pedal() {
    let level = |position: f32, freq: f32| {
        let mut w = Wah::new(FS);
        w.set_position(position);
        w.reset();
        let mut x = sine(freq, 0.1, FS as usize / 2);
        assert_no_alloc(|| w.process(&mut x));
        db(amplitude(&x[FS as usize / 4..], freq) / 0.1)
    };
    // Heel down: the peak (+6 dB) is low; toe down: high.
    assert!((level(0.0, 400.0) - 6.0).abs() < 0.5);
    assert!((level(1.0, 2200.0) - 6.0).abs() < 0.5);
    assert!(level(0.0, 2200.0) < -6.0);
    assert!(level(1.0, 400.0) < -6.0);
}

#[test]
fn modulations_stay_bounded_and_dry_at_zero_mix() {
    let x = sine(440.0, 0.5, FS as usize);
    let mut c = Chorus::new(FS);
    let mut f = Flanger::new(FS);
    f.set(&FlangerSettings {
        feedback: 0.9,
        depth: 1.0,
        rate_hz: 5.0,
        mix: 0.5,
    });
    let (mut a, mut b) = (x.clone(), x.clone());
    assert_no_alloc(|| {
        c.process(&mut a);
        f.process(&mut b);
    });
    assert!(a.iter().chain(&b).all(|v| v.is_finite() && v.abs() < 3.0));
    assert!(a != x && b != x);
    c.set(&ChorusSettings {
        mix: 0.0,
        ..ChorusSettings::default()
    });
    let mut a = x.clone();
    c.process(&mut a);
    assert_eq!(a, x);
}

#[test]
fn stereo_chorus_widens_mono_and_is_dry_at_zero_mix() {
    let x = sine(440.0, 0.5, FS as usize);
    let mut c = StereoChorus::new(FS);
    c.set(&ChorusSettings {
        mix: 1.0,
        depth: 1.0,
        rate_hz: 1.0,
    });
    let (mut l, mut r) = (x.clone(), x.clone());
    assert_no_alloc(|| c.process(&mut l, &mut r));
    assert!(
        l.iter()
            .chain(&r)
            .all(|v| v.is_finite() && v.abs() <= 0.5001)
    );
    // The sides differ (opposite sweeps), but each keeps the level of the source.
    let diff = l
        .iter()
        .zip(&r)
        .map(|(a, b)| (a - b).abs())
        .fold(0.0, f32::max);
    assert!(diff > 0.05, "{diff}");
    let tail = (FS / 2) as usize;
    assert!((peak(&l[tail..]) - 0.5).abs() < 0.02);
    assert!((peak(&r[tail..]) - 0.5).abs() < 0.02);
    c.set(&ChorusSettings {
        mix: 0.0,
        ..ChorusSettings::default()
    });
    let (mut l, mut r) = (x.clone(), x.clone());
    c.process(&mut l, &mut r);
    assert_eq!((l, r), (x.clone(), x));
}

#[test]
fn pedalboard_off_is_transparent_and_switches_without_clicks() {
    let mut board = Pedalboard::new(FS, 256);
    let x = sine(220.0, 0.2, FS as usize);
    let mut y = x.clone();
    // Longer than a block: processed in pieces.
    assert_no_alloc(|| board.process(&mut y));
    assert_eq!(y, x);

    let mut s = PedalboardSettings::default();
    let mut y = x.clone();
    let steps: [&dyn Fn(&mut PedalboardSettings); 6] = [
        &|s| s.on[Pedal::Chorus.index()] = true,
        &|s| s.on[Pedal::Delay.index()] = true,
        &|s| s.on[Pedal::Wah.index()] = true,
        &|s| s.order.reverse(),
        &|s| s.on[Pedal::Wah.index()] = false,
        &|s| s.on = [false; PEDALS],
    ];
    let chunk = y.len() / steps.len();
    assert_no_alloc(|| {
        for (k, step) in steps.iter().enumerate() {
            step(&mut s);
            board.set(&s);
            for block in y[k * chunk..(k + 1) * chunk].chunks_mut(64) {
                board.process(block);
            }
        }
    });
    assert!(y.iter().all(|v| v.is_finite()));
    // No step of the signal: a click would be a jump far beyond a sample-to-sample change
    // of the input.
    let jump = y
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0, f32::max);
    let w = 2.0 * PI * 220.0 / SR;
    assert!(jump < 0.2 * w * 4.0, "jump {jump}");
    assert_eq!(board.settings().order[0], Pedal::Delay);
}

#[test]
fn pedalboard_settings_are_clamped() {
    let mut s = PedalboardSettings::default();
    s.order[0] = Pedal::Delay;
    s.delay_mix = f32::NAN;
    s.fuzz.drive = 9.0;
    s.delay.ping_pong = true;
    let c = s.clamped();
    assert_eq!(c.order, Pedal::ALL);
    assert_eq!(c.delay_mix, PedalboardSettings::default().delay_mix);
    assert_eq!(c.fuzz.drive, 1.0);
    assert!(!c.delay.ping_pong);
}

#[test]
#[ignore = "timing; run with --ignored --nocapture"]
fn pedalboard_cost() {
    let mut board = Pedalboard::new(FS, 256);
    board.set(&PedalboardSettings {
        on: [true; PEDALS],
        ..PedalboardSettings::default()
    });
    let mut x = sine(200.0, 0.3, FS as usize * 10);
    let t = std::time::Instant::now();
    board.process(&mut x);
    let cost = t.elapsed().as_secs_f32() / 10.0;
    println!(
        "CPU per second of audio, every pedal on: {:.1}%",
        cost * 100.0
    );
}
