//! Filter responses, smooth changes, limiting; processing runs inside `assert_no_alloc`.

use std::f32::consts::PI;

use assert_no_alloc::assert_no_alloc;

use crate::eq::GRAPHIC_FREQS;
use crate::*;

#[global_allocator]
static ALLOC: assert_no_alloc::AllocDisabler = assert_no_alloc::AllocDisabler;

const FS: u32 = 48_000;
const SR: f32 = FS as f32;

fn db(x: f32) -> f32 {
    gain_to_db(x)
}

fn sine(freq: f32, amp: f32, n: usize) -> Vec<f32> {
    (0..n)
        .map(|i| amp * (2.0 * PI * freq * i as f32 / SR).sin())
        .collect()
}

/// Amplitude of the `freq` component of `x` (by correlation, exact for whole periods).
fn amplitude(x: &[f32], freq: f32) -> f32 {
    let (mut s, mut c) = (0.0f64, 0.0f64);
    for (i, &v) in x.iter().enumerate() {
        let ph = 2.0 * std::f64::consts::PI * freq as f64 * i as f64 / FS as f64;
        s += v as f64 * ph.sin();
        c += v as f64 * ph.cos();
    }
    (2.0 * (s * s + c * c).sqrt() / x.len() as f64) as f32
}

fn peak(x: &[f32]) -> f32 {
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
