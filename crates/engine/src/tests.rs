//! Offline tests: the audio side runs inside `assert_no_alloc`, the writer in a thread.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use assert_no_alloc::assert_no_alloc;

use crate::*;

#[global_allocator]
static ALLOC: assert_no_alloc::AllocDisabler = assert_no_alloc::AllocDisabler;

const FS: u32 = 48_000;
const BLOCK: usize = 64;

fn temp_dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("engine-test-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

/// Input `i` at engine frame `t`: distinct for every input and frame, exact in f32.
fn value(i: usize, t: u64) -> f32 {
    (i as u64 * 1_000_000 + t + 1) as f32
}

struct Rig {
    engine: Engine,
    control: Control,
    reader: Option<Reader>,
    clock: u64,
    ins: Vec<Vec<f32>>,
    out: Vec<f32>,
}

impl Rig {
    fn new(cfg: Config) -> (Rig, Writer) {
        let inputs = cfg.inputs;
        let Parts {
            engine,
            control,
            writer,
            reader,
        } = new(cfg);
        let rig = Rig {
            engine,
            control,
            reader: Some(reader),
            clock: 0,
            ins: vec![vec![0.0; BLOCK]; inputs],
            out: vec![0.0; BLOCK],
        };
        (rig, writer)
    }

    fn blocks(&mut self, n: usize) {
        for _ in 0..n {
            for (i, buf) in self.ins.iter_mut().enumerate() {
                for (k, x) in buf.iter_mut().enumerate() {
                    *x = value(i, self.clock + k as u64);
                }
            }
            let ins: Vec<&[f32]> = self.ins.iter().map(|v| &v[..]).collect();
            let out = &mut self.out;
            let engine = &mut self.engine;
            assert_no_alloc(|| engine.process(&ins, &mut [&mut out[..]], BLOCK));
            self.clock += BLOCK as u64;
        }
    }

    fn send(&mut self, c: Command) {
        assert!(self.control.send(c));
    }
}

/// The engine, its control and writer; the reader is dropped (no playback).
fn parts(cfg: Config) -> (Engine, Control, Writer) {
    let p = new(cfg);
    (p.engine, p.control, p.writer)
}

fn read(path: &std::path::Path) -> Vec<f32> {
    let mut r = hound::WavReader::open(path).unwrap_or_else(|e| panic!("{path:?}: {e}"));
    assert_eq!(r.spec().sample_rate, FS);
    r.samples::<f32>().map(|s| s.unwrap()).collect()
}

/// Runs `f` with the writer in its own thread, then lets it finish.
fn with_writer(writer: Writer, f: impl FnOnce()) {
    let stop = Arc::new(AtomicBool::new(false));
    let h = writer.spawn(stop.clone()).unwrap();
    f();
    stop.store(true, Relaxed);
    h.join().unwrap();
}

#[test]
fn records_armed_tracks_aligned_for_input_latency() {
    let dir = temp_dir("aligned");
    let (mut rig, writer) = Rig::new(Config::new(FS, 2, dir.clone()));
    with_writer(writer, || {
        rig.send(Command::Assign {
            track: 0,
            input: Some(0),
        });
        rig.send(Command::Assign {
            track: 1,
            input: Some(1),
        });
        rig.send(Command::Arm {
            track: 0,
            armed: true,
        });
        rig.send(Command::Latency {
            input: 0,
            frames: 100,
        });
        // The mix must not touch what is recorded.
        let mut strip = Strip {
            trim_db: -12.0,
            invert: true,
            fader_db: FADER_MIN_DB,
            ..Strip::default()
        };
        strip.eq.graphic[3] = 9.0;
        rig.send(Command::Strip { track: 0, strip });
        rig.blocks(10);
        let start = rig.clock;
        rig.send(Command::Record);
        rig.blocks(50);
        assert!(rig.control.status.recording.load(Relaxed));
        assert_eq!(rig.control.status.position.load(Relaxed), 50 * BLOCK as u64);
        rig.send(Command::Stop);
        // The last 100 frames of the take are captured after it stopped.
        rig.blocks(3);
        let take = take_dir(&dir, 1);
        let got = loop {
            if rig.control.status.takes_written.load(Relaxed) == 1 {
                break read(&track_file(&take, 0));
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        assert_eq!(got.len(), 50 * BLOCK);
        for (i, &x) in got.iter().enumerate() {
            // Played at start + i, captured 100 frames later.
            assert_eq!(x, value(0, start + 100 + i as u64), "frame {i}");
        }
        assert!(!track_file(&take, 1).exists(), "unarmed track recorded");
    });
    assert_eq!(rig.control.status.dropped.load(Relaxed), 0);
    assert_eq!(rig.control.status.write_errors.load(Relaxed), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_take_shorter_than_the_latency_is_still_complete() {
    let dir = temp_dir("short");
    let (mut rig, writer) = Rig::new(Config::new(FS, 1, dir.clone()));
    with_writer(writer, || {
        rig.send(Command::Assign {
            track: 3,
            input: Some(0),
        });
        rig.send(Command::Arm {
            track: 3,
            armed: true,
        });
        rig.send(Command::Latency {
            input: 0,
            frames: 300,
        });
        rig.blocks(1);
        let start = rig.clock;
        rig.send(Command::Record);
        rig.blocks(2);
        rig.send(Command::Stop);
        rig.blocks(10);
        // A new take starts only once the last one is complete.
        rig.send(Command::Record);
        rig.blocks(1);
        rig.send(Command::Stop);
        rig.blocks(10);
        while rig.control.status.takes_written.load(Relaxed) < 2 {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let first = read(&track_file(&take_dir(&dir, 1), 3));
        assert_eq!(first.len(), 2 * BLOCK);
        assert_eq!(first[0], value(0, start + 300));
        assert_eq!(*first.last().unwrap(), value(0, start + 300 + 127));
    });
    assert_eq!(rig.control.status.take.load(Relaxed), 2);
    assert_eq!(read(&track_file(&take_dir(&dir, 2), 3)).len(), BLOCK);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The writer stalls (here: is not running yet) longer than the buffer lasts: the lost
/// frames become silence in place and the rest stays where it belongs on the timeline.
#[test]
fn a_stalled_writer_loses_frames_but_not_alignment() {
    let dir = temp_dir("stall");
    let mut cfg = Config::new(FS, 1, dir.clone());
    cfg.buffer_frames = 10 * BLOCK;
    let (mut rig, writer) = Rig::new(cfg);
    rig.send(Command::Assign {
        track: 0,
        input: Some(0),
    });
    rig.send(Command::Arm {
        track: 0,
        armed: true,
    });
    let start = rig.clock;
    rig.send(Command::Record);
    rig.blocks(30); // the queue holds 10 blocks
    let dropped = rig.control.status.dropped.load(Relaxed);
    assert_eq!(dropped, 20 * BLOCK as u64);
    with_writer(writer, || {
        for _ in 0..20 {
            rig.blocks(5);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        rig.send(Command::Stop);
        rig.blocks(2);
        while rig.control.status.takes_written.load(Relaxed) == 0 {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    });
    let got = read(&track_file(&take_dir(&dir, 1), 0));
    assert_eq!(got.len(), 130 * BLOCK);
    // The writer may have fallen behind again later.
    let zeros = got.iter().filter(|&&x| x == 0.0).count() as u64;
    assert_eq!(zeros, rig.control.status.dropped.load(Relaxed));
    for (i, &x) in got.iter().enumerate() {
        assert!(
            x == 0.0 || x == value(0, start + i as u64),
            "frame {i}: {x}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Runs an engine with constant inputs for `blocks` blocks; returns the last left and right
/// output samples.
fn run_const(engine: &mut Engine, values: &[f32], blocks: usize) -> (f32, f32) {
    let ins: Vec<Vec<f32>> = values.iter().map(|&v| vec![v; BLOCK]).collect();
    let ins: Vec<&[f32]> = ins.iter().map(|v| &v[..]).collect();
    let (mut l, mut r) = (vec![0.0; BLOCK], vec![0.0; BLOCK]);
    for _ in 0..blocks {
        assert_no_alloc(|| engine.process(&ins, &mut [&mut l[..], &mut r[..]], BLOCK));
    }
    (l[BLOCK - 1], r[BLOCK - 1])
}

#[track_caller]
fn near(a: f32, b: f32) {
    assert!((a - b).abs() < 1e-4, "{a} vs {b}");
}

#[test]
fn mixes_sources_and_meters_peaks() {
    let (mut engine, mut control, _writer) = parts(Config::new(FS, 3, temp_dir("mix")));
    for (track, input) in [(0, 0), (5, 2), (6, 7)] {
        // Input 7 does not exist: ignored.
        control.send(Command::Assign {
            track,
            input: Some(input),
        });
    }
    let (l, r) = run_const(&mut engine, &[0.1, 0.5, 0.2], 10);
    // Centred tracks are 3 dB down on each side.
    let centre = std::f32::consts::FRAC_1_SQRT_2;
    near(l, 0.3 * centre);
    near(r, 0.3 * centre);
    let s = &control.status;
    assert_eq!(s.take_peak(0), 0.1);
    assert_eq!(s.take_peak(5), 0.2);
    assert_eq!(s.take_peak(0), 0.0, "peak resets when read");
    assert_eq!(s.take_peak(1), 0.0);
    assert_eq!(s.take_post_peak(5), 0.2);
    near(s.take_master_peak(0), 0.3 * centre);
    assert_eq!(s.take_reduction_db(), 0.0);
}

#[test]
fn mixer_pans_fades_mutes_solos_and_limits() {
    let (mut engine, mut control, _writer) = parts(Config::new(FS, 2, temp_dir("mixer")));
    let mut strips = [Strip::default(); 2];
    let send = |control: &mut Control, strips: &[Strip; 2]| {
        for (track, &strip) in strips.iter().enumerate() {
            assert!(control.send(Command::Strip { track, strip }));
        }
    };
    for k in 0..2 {
        control.send(Command::Assign {
            track: k,
            input: Some(k),
        });
    }
    strips[0].pan = -1.0;
    strips[1].pan = 1.0;
    strips[1].fader_db = -6.0;
    send(&mut control, &strips);
    let (l, r) = run_const(&mut engine, &[0.1, 0.2], 50);
    near(l, 0.1);
    near(r, 0.2 * db_gain(-6.0));
    // The meter holds the peak since it was read, which includes the fader moving down.
    control.status.take_post_peak(1);
    run_const(&mut engine, &[0.1, 0.2], 1);
    near(control.status.take_post_peak(1), 0.2 * db_gain(-6.0));

    strips[0].mute = true;
    send(&mut control, &strips);
    let (l, r) = run_const(&mut engine, &[0.1, 0.2], 50);
    near(l, 0.0);
    near(r, 0.2 * db_gain(-6.0));

    strips[0].mute = false;
    strips[0].solo = true;
    send(&mut control, &strips);
    let (l, r) = run_const(&mut engine, &[0.1, 0.2], 50);
    near(l, 0.1);
    near(r, 0.0);

    // Trim, polarity and the master fader.
    strips[0].solo = false;
    strips[0].trim_db = 6.0;
    strips[0].invert = true;
    send(&mut control, &strips);
    control.send(Command::Master(Master {
        fader_db: -6.0,
        ..Master::default()
    }));
    let (l, _) = run_const(&mut engine, &[0.1, 0.2], 50);
    near(l, -0.1);

    // Far too loud: the limiter keeps the outputs at −1 dBFS.
    strips[1].trim_db = 24.0;
    strips[1].fader_db = 10.0;
    send(&mut control, &strips);
    control.send(Command::Master(Master::default()));
    control.status.take_reduction_db();
    let (_, r) = run_const(&mut engine, &[0.1, 0.5], 50);
    assert!(r.abs() <= db_gain(-1.0) + 1e-6, "{r}");
    assert!(control.status.take_reduction_db() > 20.0);
    assert!(control.status.take_master_peak(1) <= db_gain(-1.0) + 1e-6);
}

#[test]
fn noise_gate_silences_the_mix_but_not_the_source() {
    let (mut engine, mut control, _writer) = parts(Config::new(FS, 1, temp_dir("gate")));
    control.send(Command::Assign {
        track: 0,
        input: Some(0),
    });
    let mut strip = Strip {
        pan: -1.0,
        gate: dsp::GateSettings {
            enabled: true,
            threshold_db: -40.0,
        },
        ..Strip::default()
    };
    control.send(Command::Strip { track: 0, strip });
    // Hum at −50 dB: muted after the hold and release (0.23 s).
    let (l, _) = run_const(&mut engine, &[0.003], 200);
    assert_eq!(l, 0.0);
    assert!(control.status.gate_closed(0));
    // The source (what is recorded) is untouched.
    control.status.take_peak(0);
    run_const(&mut engine, &[0.003], 1);
    assert_eq!(control.status.take_peak(0), 0.003);
    // A loud note opens it at once.
    let (l, _) = run_const(&mut engine, &[0.5], 2);
    near(l, 0.5);
    assert!(!control.status.gate_closed(0));
    // The threshold applies after the trim: +24 dB lifts the hum above it.
    strip.trim_db = 24.0;
    control.send(Command::Strip { track: 0, strip });
    let (l, _) = run_const(&mut engine, &[0.003], 200);
    near(l, 0.003 * db_gain(24.0));
    // Off: everything passes.
    strip.trim_db = 0.0;
    strip.gate.enabled = false;
    control.send(Command::Strip { track: 0, strip });
    let (l, _) = run_const(&mut engine, &[0.003], 200);
    near(l, 0.003);
    assert!(!control.status.gate_closed(0));
}

fn db_gain(db: f32) -> f32 {
    dsp::db_to_gain(db)
}

#[test]
fn non_finite_input_is_silenced() {
    let (mut engine, mut control, _writer) = parts(Config::new(FS, 1, temp_dir("nan")));
    control.send(Command::Assign {
        track: 0,
        input: Some(0),
    });
    let input = [f32::NAN, f32::INFINITY, 0.5, -0.25];
    let mut out = [1.0f32; 4];
    engine.process(&[&input], &mut [&mut out], 4);
    assert!(out.iter().all(|x| x.is_finite()));
    assert_eq!(control.status.take_peak(0), 0.5);
    let (l, _) = run_const(&mut engine, &[f32::NAN], 10);
    assert_eq!(l, 0.0);
}

/// Runs with constant inputs and two monitor mixes; returns the last frame of the main
/// left channel and of the monitors' left and right channels.
fn run_monitors(engine: &mut Engine, values: &[f32], blocks: usize) -> (f32, [[f32; 2]; 2]) {
    let ins: Vec<Vec<f32>> = values.iter().map(|&v| vec![v; BLOCK]).collect();
    let ins: Vec<&[f32]> = ins.iter().map(|v| &v[..]).collect();
    let mut bufs = vec![vec![0.0f32; BLOCK]; 6];
    for _ in 0..blocks {
        let [l, r, a, b, c, d] = &mut bufs[..] else {
            unreachable!()
        };
        assert_no_alloc(|| {
            engine.process_with_monitors(
                &ins,
                &mut [&mut l[..], &mut r[..]],
                &mut [&mut a[..], &mut b[..], &mut c[..], &mut d[..]],
                BLOCK,
            )
        });
    }
    let last = |k: usize| bufs[k][BLOCK - 1];
    (last(0), [[last(2), last(3)], [last(4), last(5)]])
}

#[test]
fn monitor_mixes_follow_sends_and_mute_but_not_solo() {
    let (mut engine, mut control, _writer) = parts(Config::new(FS, 2, temp_dir("monitors")));
    let mut strips = [Strip::default(); 2];
    strips[0].pan = -1.0;
    strips[1].pan = 1.0;
    let send_strips = |control: &mut Control, strips: &[Strip; 2]| {
        for (track, &strip) in strips.iter().enumerate() {
            assert!(control.send(Command::Strip { track, strip }));
        }
    };
    for k in 0..2 {
        control.send(Command::Assign {
            track: k,
            input: Some(k),
        });
    }
    send_strips(&mut control, &strips);
    let mut gains = [0.0; TRACKS];
    gains[0] = 1.0;
    control.send(Command::Sends {
        monitor: 0,
        gains,
        returns: [0.0; FX_BUSES],
    });
    gains = [0.0; TRACKS];
    gains[0] = 0.5;
    gains[1] = 1.0;
    control.send(Command::Sends {
        monitor: 1,
        gains,
        returns: [0.0; FX_BUSES],
    });
    let (_, m) = run_monitors(&mut engine, &[0.1, 0.2], 50);
    near(m[0][0], 0.1);
    near(m[0][1], 0.0);
    near(m[1][0], 0.05);
    near(m[1][1], 0.2);

    // Solo is for the engineer only; mute and the fader reach the monitors too.
    strips[1].solo = true;
    send_strips(&mut control, &strips);
    let (main_l, m) = run_monitors(&mut engine, &[0.1, 0.2], 50);
    near(main_l, 0.0);
    near(m[1][0], 0.05);
    strips[1].solo = false;
    strips[0].mute = true;
    strips[1].fader_db = -6.0;
    send_strips(&mut control, &strips);
    let (_, m) = run_monitors(&mut engine, &[0.1, 0.2], 50);
    near(m[0][0], 0.0);
    near(m[1][0], 0.0);
    near(m[1][1], 0.2 * db_gain(-6.0));

    // A monitor mix never exceeds −1 dBFS either.
    gains = [0.0; TRACKS];
    gains[1] = MAX_SEND;
    control.send(Command::Sends {
        monitor: 1,
        gains,
        returns: [0.0; FX_BUSES],
    });
    strips[1].fader_db = FADER_MAX_DB;
    strips[1].trim_db = 24.0;
    send_strips(&mut control, &strips);
    let (_, m) = run_monitors(&mut engine, &[0.1, 0.5], 50);
    assert!(m[1][1] <= db_gain(-1.0) + 1e-6, "{}", m[1][1]);
}

#[test]
fn effect_buses_take_sends_and_return_to_the_mixes() {
    let (mut engine, mut control, _writer) = parts(Config::new(FS, 2, temp_dir("fx")));
    for k in 0..2 {
        control.send(Command::Assign {
            track: k,
            input: Some(k),
        });
    }
    let mut strips = [
        Strip {
            pan: -1.0,
            ..Strip::default()
        },
        Strip {
            pan: 1.0,
            ..Strip::default()
        },
    ];
    strips[0].fx_db[DELAY] = -6.0;
    let send_strips = |control: &mut Control, strips: &[Strip; 2]| {
        for (track, &strip) in strips.iter().enumerate() {
            assert!(control.send(Command::Strip { track, strip }));
        }
    };
    send_strips(&mut control, &strips);
    let mut fx = Effects::default();
    // 10 ms, a single echo: a constant input comes back as the same constant.
    fx.delay.time_ms = 10.0;
    fx.delay.feedback = 0.0;
    assert!(control.set_effects(&fx));
    let echo = 0.1 * db_gain(-6.0);
    // The delay time glides from its default (350 ms) to 10 ms first.
    let (l, _) = run_const(&mut engine, &[0.1, 0.0], 800);
    near(l, 0.1 + echo);
    near(control.status.take_return_peak(DELAY), echo);

    // The return fader and mute.
    fx.returns[DELAY].fader_db = -6.0;
    control.set_effects(&fx);
    let (l, _) = run_const(&mut engine, &[0.1, 0.0], 50);
    near(l, 0.1 + echo * db_gain(-6.0));
    fx.returns[DELAY] = Return {
        mute: true,
        ..Return::default()
    };
    control.set_effects(&fx);
    let (l, _) = run_const(&mut engine, &[0.1, 0.0], 50);
    near(l, 0.1);
    fx.returns[DELAY] = Return::default();
    control.set_effects(&fx);

    // Monitor mix 0 gets only the delay return; solo on track 2 silences track 1 and its
    // echo in the main mix, but not in the monitor mix.
    control.send(Command::Sends {
        monitor: 0,
        gains: [0.0; TRACKS],
        returns: [0.0, 1.0],
    });
    strips[1].solo = true;
    send_strips(&mut control, &strips);
    // The monitors' own delay starts now and glides to 10 ms as well.
    let (l, m) = run_monitors(&mut engine, &[0.1, 0.0], 800);
    near(l, 0.0);
    near(m[0][0], echo);
    near(m[0][1], 0.0);

    // The reverb: a new one is swapped in on the audio thread without allocating
    // (run_monitors checks), and it answers a sine on both sides.
    strips[1].solo = false;
    strips[0].fx_db = [0.0, FADER_MIN_DB];
    send_strips(&mut control, &strips);
    fx.reverb.time_s = 2.5;
    assert!(control.set_effects(&fx));
    let ins: Vec<f32> = (0..BLOCK * 200)
        .map(|i| 0.1 * (i as f32 * 0.13).sin())
        .collect();
    let silence = vec![0.0f32; BLOCK];
    let (mut l, mut r) = (vec![0.0f32; BLOCK], vec![0.0f32; BLOCK]);
    let mut right = 0.0f32;
    for chunk in ins.chunks(BLOCK) {
        assert_no_alloc(|| {
            engine.process(&[chunk, &silence], &mut [&mut l[..], &mut r[..]], BLOCK)
        });
        right = right.max(r.iter().fold(0.0, |a, &b| a.max(b.abs())));
    }
    assert!(right > 1e-3, "reverb reaches the right side: {right}");
    assert!(l.iter().chain(r.iter()).all(|v| v.is_finite()));
}

#[test]
fn compressor_works_on_the_mix_and_reports_its_reduction() {
    let (mut engine, mut control, _writer) = parts(Config::new(FS, 1, temp_dir("comp")));
    control.send(Command::Assign {
        track: 0,
        input: Some(0),
    });
    let mut strip = Strip {
        pan: -1.0,
        comp: dsp::CompressorSettings {
            enabled: true,
            threshold_db: -20.0,
            ratio: 4.0,
        },
        ..Strip::default()
    };
    control.send(Command::Strip { track: 0, strip });
    // A constant −8 dBFS: 9 dB of reduction, 7.5 dB of make-up.
    let x = db_gain(-8.0);
    let (l, _) = run_const(&mut engine, &[x], 200);
    near(l, db_gain(-8.0 - 9.0 + 7.5));
    let red = control.status.take_comp_reduction_db(0);
    assert!((8.9..9.1).contains(&red), "{red}");
    // The source (what is recorded) is untouched.
    control.status.take_peak(0);
    run_const(&mut engine, &[x], 1);
    near(control.status.take_peak(0), x);
    // Off: no reduction, no make-up.
    strip.comp.enabled = false;
    control.send(Command::Strip { track: 0, strip });
    let (l, _) = run_const(&mut engine, &[x], 50);
    near(l, x);
    control.status.take_comp_reduction_db(0);
    run_const(&mut engine, &[x], 1);
    assert_eq!(control.status.take_comp_reduction_db(0), 0.0);
}

/// Writes a mono float WAV file.
fn write_wav(path: &std::path::Path, samples: &[f32]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: FS,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut w = hound::WavWriter::create(path, spec).unwrap();
    for &s in samples {
        w.write_sample(s).unwrap();
    }
    w.finalize().unwrap();
}

/// Runs the reader in a thread for the duration of `f`.
fn with_reader(reader: Reader, f: impl FnOnce()) {
    let stop = Arc::new(AtomicBool::new(false));
    let h = reader.spawn(stop.clone()).unwrap();
    f();
    stop.store(true, Relaxed);
    h.join().unwrap();
}

#[test]
fn plays_clips_on_the_timeline_and_locates() {
    let dir = temp_dir("play");
    let Parts {
        mut engine,
        mut control,
        reader,
        ..
    } = new(Config::new(FS, 0, dir.clone()));
    // A recognisable, quiet signal (the limiter leaves it alone) starting at frame 1000.
    let clip: Vec<f32> = (0..20_000).map(|k| (k % 997) as f32 * 1e-4).collect();
    let path = dir.join("clip.wav");
    write_wav(&path, &clip);
    let start = 1000u64;
    let mut clips = vec![None; TRACKS];
    clips[0] = Some(Clip::whole(path.clone(), start));
    control.set_clips(&clips);
    control.send(Command::Strip {
        track: 0,
        strip: Strip {
            pan: -1.0,
            ..Strip::default()
        },
    });
    let lat = engine.output_latency() as u64;
    let expected = |p: u64| {
        p.checked_sub(start)
            .and_then(|i| clip.get(i as usize).copied())
            .unwrap_or(0.0)
    };
    let (mut l, mut r) = (vec![0.0f32; BLOCK], vec![0.0f32; BLOCK]);
    let status = control.status.clone();
    // Plays from `from` and checks `blocks` blocks of the left output.
    let mut play = |engine: &mut Engine, control: &mut Control, from: u64, blocks: usize| {
        control.send(Command::Locate(from));
        control.send(Command::Play);
        let mut checked = 0;
        for i in 0..20_000u64 {
            let before = status.timeline.load(Relaxed);
            // Any host clock: the output carries timeline frame `p` at `p + offset`.
            let clock = 7_000_000 + i * BLOCK as u64;
            engine.set_stream_clock(clock);
            assert_no_alloc(|| engine.process(&[], &mut [&mut l[..], &mut r[..]], BLOCK));
            if status.timeline.load(Relaxed) != before + BLOCK as u64 {
                // Still cueing: the reader fills the queue meanwhile.
                std::thread::sleep(std::time::Duration::from_micros(200));
                continue;
            }
            let offset = status.sync_offset.load(Relaxed);
            assert_eq!(offset, clock + lat - before);
            for (k, &y) in l.iter().enumerate() {
                // The master limiter delays the output by `lat`.
                let p = before + k as u64;
                // The same material by the stream clock and the sync offset.
                assert_eq!((clock + k as u64).wrapping_sub(offset), p.wrapping_sub(lat));
                if p >= from + lat {
                    assert!((y - expected(p - lat)).abs() < 1e-6, "at {p}: {y}");
                }
            }
            checked += 1;
            if checked == blocks {
                return;
            }
        }
        panic!("playback did not start");
    };
    with_reader(reader, || {
        play(&mut engine, &mut control, 0, 400);
        assert!(status.playing.load(Relaxed));
        // Locating while playing continues from the new place, also past the clip's end.
        play(&mut engine, &mut control, 15_000, 200);
        play(&mut engine, &mut control, 30_000, 20);
        control.send(Command::Stop);
        let (mut a, mut b) = (vec![0.0f32; BLOCK], vec![0.0f32; BLOCK]);
        assert_no_alloc(|| engine.process(&[], &mut [&mut a[..], &mut b[..]], BLOCK));
        assert!(!status.playing.load(Relaxed));
    });
    assert_eq!(status.play_underruns.load(Relaxed), 0);
}

#[test]
fn overdub_records_new_tracks_from_where_playback_starts() {
    let dir = temp_dir("overdub");
    let (mut rig, writer) = Rig::new(Config::new(FS, 2, dir.clone()));
    let reader = rig.reader.take().unwrap();
    for k in 0..2 {
        rig.send(Command::Assign {
            track: k,
            input: Some(k),
        });
    }
    let status = rig.control.status.clone();
    with_writer(writer, || {
        with_reader(reader, || {
            // Take 1: track 1 alone (nothing to play, so it starts at once).
            rig.send(Command::Arm {
                track: 0,
                armed: true,
            });
            rig.send(Command::Record);
            rig.blocks(100);
            rig.send(Command::Stop);
            rig.blocks(5);
            while status.takes_written.load(Relaxed) < 1 {
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            // Take 2: track 1 plays its recording, track 2 is recorded from frame 3200.
            let mut clips = vec![None; TRACKS];
            clips[0] = Some(Clip::whole(track_file(&take_dir(&dir, 1), 0), 0));
            rig.control.set_clips(&clips);
            rig.send(Command::Arm {
                track: 0,
                armed: false,
            });
            rig.send(Command::Arm {
                track: 1,
                armed: true,
            });
            rig.send(Command::Locate(3200));
            rig.send(Command::Record);
            let mut started = None;
            for _ in 0..20_000 {
                let clock = rig.clock;
                rig.blocks(1);
                if status.recording.load(Relaxed) {
                    started = Some(clock);
                    break;
                }
                std::thread::sleep(std::time::Duration::from_micros(200));
            }
            let started = started.expect("recording did not start");
            assert_eq!(status.take_start.load(Relaxed), 3200);
            assert!(status.playing.load(Relaxed));
            rig.blocks(50);
            rig.send(Command::Stop);
            rig.blocks(5);
            while status.takes_written.load(Relaxed) < 2 {
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            // The new file starts exactly when playback reached frame 3200.
            let take2 = read(&track_file(&take_dir(&dir, 2), 1));
            assert_eq!(take2.len(), 50 * BLOCK + BLOCK);
            for (k, &v) in take2.iter().enumerate() {
                assert_eq!(v, value(1, started + k as u64));
            }
            assert!(!take_dir(&dir, 2).join("track-01.wav").exists());
        });
    });
    assert_eq!(status.play_underruns.load(Relaxed), 0);
}

#[test]
fn numbering_continues_after_earlier_takes() {
    let dir = temp_dir("numbering");
    let (mut rig, writer) = Rig::new(Config {
        first_take: 7,
        ..Config::new(FS, 1, dir.clone())
    });
    assert_eq!(rig.control.status.take.load(Relaxed), 6);
    rig.send(Command::Assign {
        track: 0,
        input: Some(0),
    });
    rig.send(Command::Arm {
        track: 0,
        armed: true,
    });
    with_writer(writer, || {
        rig.send(Command::Record);
        rig.blocks(10);
        rig.send(Command::Stop);
        rig.blocks(2);
        while rig.control.status.takes_written.load(Relaxed) == 0 {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    });
    assert_eq!(rig.control.status.last_take_written.load(Relaxed), 7);
    assert_eq!(read(&track_file(&take_dir(&dir, 7), 0)).len(), 10 * BLOCK);
    assert!(!take_dir(&dir, 1).exists());
    // After the session was cleared, numbering starts again.
    rig.send(Command::NextTake(1));
    rig.blocks(1);
    assert_eq!(rig.control.status.take.load(Relaxed), 0);
}

#[test]
fn punch_ins_replace_a_range_of_the_recording_below() {
    let base = Clip::whole("a".into(), 0);
    let mut c = base.clone();
    c.overlay("b".into(), 50, 100, 200);
    c.overlay("c".into(), 150, 180, 300);
    let got: Vec<_> = c
        .segments
        .iter()
        .map(|s| (s.path.to_str().unwrap(), s.start, s.from, s.to))
        .collect();
    assert_eq!(
        got,
        [
            ("a", 0, 0, 100),
            ("b", 50, 100, 180),
            ("c", 150, 180, 300),
            ("a", 0, 300, u64::MAX)
        ]
    );
    // The crossfades keep the power: what fades out and what fades in.
    for pos in 0..400 {
        let out = segment_gain(pos, 0, 200);
        let inn = segment_gain(pos, 200, u64::MAX);
        assert!((out * out + inn * inn - 1.0).abs() < 1e-5, "{pos}");
    }
    assert_eq!(segment_gain(200 - CROSSFADE / 2, 0, 200), 1.0);
    assert_eq!(segment_gain(200 + CROSSFADE / 2, 0, 200), 0.0);
    assert_eq!(segment_gain(10, 0, 200), 1.0);
}

/// Plays (or records: `start`) from 0 until `frames` timeline frames went by; the left output by timeline frame
/// (the limiter's delay taken out).
fn play_left(
    engine: &mut Engine,
    control: &mut Control,
    inputs: &[&[f32]],
    start: Command,
    frames: u64,
) -> Vec<f32> {
    let lat = engine.output_latency();
    let status = control.status.clone();
    control.send(Command::Locate(0));
    control.send(start);
    let mut out = Vec::new();
    let (mut l, mut r) = (vec![0.0f32; BLOCK], vec![0.0f32; BLOCK]);
    for _ in 0..20_000 {
        let before = status.timeline.load(Relaxed);
        assert_no_alloc(|| engine.process(inputs, &mut [&mut l[..], &mut r[..]], BLOCK));
        // Only blocks that played on from where the last one ended (not the locate).
        if status.timeline.load(Relaxed) != before + BLOCK as u64 {
            std::thread::sleep(std::time::Duration::from_micros(200));
            continue;
        }
        out.extend_from_slice(&l);
        if out.len() as u64 >= frames + lat as u64 {
            control.send(Command::Stop);
            return out[lat..].to_vec();
        }
    }
    panic!("playback did not start");
}

#[test]
fn plays_punch_ins_over_the_recording_with_crossfades() {
    let dir = temp_dir("punch");
    let Parts {
        mut engine,
        mut control,
        reader,
        ..
    } = new(Config::new(FS, 0, dir.clone()));
    let (a, b) = (0.01f32, 0.02f32);
    write_wav(&dir.join("a.wav"), &[a; 20_000]);
    // The punch-in take was recorded from 3000 (pre-roll) to 12000.
    write_wav(&dir.join("b.wav"), &[b; 9000]);
    let mut clip = Clip::whole(dir.join("a.wav"), 0);
    clip.overlay(dir.join("b.wav"), 3000, 5000, 9000);
    let mut clips = vec![None; TRACKS];
    clips[0] = Some(clip);
    control.set_clips(&clips);
    control.send(Command::Strip {
        track: 0,
        strip: Strip {
            pan: -1.0,
            ..Strip::default()
        },
    });
    with_reader(reader, || {
        let out = play_left(&mut engine, &mut control, &[], Command::Play, 16_000);
        for (p, &y) in out.iter().enumerate().take(16_000).skip(2048) {
            // (The first frames: the pan glides to the left.)
            let p = p as u64;
            let ga = segment_gain(p, 0, 5000) + segment_gain(p, 9000, u64::MAX);
            let want = a * ga + b * segment_gain(p, 5000, 9000);
            assert!((y - want).abs() < 1e-6, "at {p}: {y} != {want}");
        }
        assert!((out[4000] - a).abs() < 1e-6 && (out[7000] - b).abs() < 1e-6);
        assert!((out[12_000] - a).abs() < 1e-6);
    });
    assert_eq!(control.status.play_underruns.load(Relaxed), 0);
}

#[test]
fn armed_tracks_hear_their_recording_around_the_punch_in() {
    let dir = temp_dir("punch-monitor");
    let Parts {
        mut engine,
        mut control,
        reader,
        ..
    } = new(Config::new(FS, 1, dir.clone()));
    let (a, live) = (0.01f32, 0.03f32);
    write_wav(&dir.join("a.wav"), &[a; 20_000]);
    let mut clips = vec![None; TRACKS];
    clips[0] = Some(Clip::whole(dir.join("a.wav"), 0));
    control.set_clips(&clips);
    control.send(Command::Assign {
        track: 0,
        input: Some(0),
    });
    control.send(Command::Arm {
        track: 0,
        armed: true,
    });
    control.send(Command::Strip {
        track: 0,
        strip: Strip {
            pan: -1.0,
            ..Strip::default()
        },
    });
    control.send(Command::Punch(Some((4096, 8192))));
    let input = vec![live; BLOCK];
    with_reader(reader, || {
        // Just playing, the armed track plays its recording, like a tape machine.
        let out = play_left(
            &mut engine,
            &mut control,
            &[&input[..]],
            Command::Play,
            12_000,
        );
        for (p, &y) in out.iter().enumerate().take(12_000).skip(2048) {
            assert!((y - a).abs() < 1e-6, "at {p}: {y}");
        }
        // Recording: its input in the range, its recording around it.
        let out = play_left(
            &mut engine,
            &mut control,
            &[&input[..]],
            Command::Record,
            12_000,
        );
        for (p, &y) in out.iter().enumerate().take(12_000).skip(2048) {
            // (The first frames: the pan glides to the left.)
            let p = p as u64;
            let ga = segment_gain(p, 0, 4096) + segment_gain(p, 8192, u64::MAX);
            let want = a * ga + live * segment_gain(p, 4096, 8192);
            assert!((y - want).abs() < 1e-6, "at {p}: {y} != {want}");
        }
    });
}

#[test]
fn reads_peaks_for_drawing() {
    let dir = temp_dir("peaks");
    let x: Vec<f32> = (0..1000)
        .map(|k| if k == 450 { -0.8 } else { 0.1 })
        .collect();
    write_wav(&dir.join("p.wav"), &x);
    let p = read_peaks(&dir.join("p.wav"), 256).unwrap();
    assert_eq!(p, [0.1, 0.8, 0.1, 0.1]);
}

#[test]
fn plays_a_segment_whose_file_starts_before_the_timeline() {
    let dir = temp_dir("negative-start");
    let Parts {
        mut engine,
        mut control,
        reader,
        ..
    } = new(Config::new(FS, 0, dir.clone()));
    let x: Vec<f32> = (0..20_000).map(|k| (k % 997) as f32 * 1e-4).collect();
    write_wav(&dir.join("x.wav"), &x);
    // Only the part from frame 6000 of the file is used, moved to the timeline's 4000.
    let mut clip = Clip::default();
    clip.overlay(dir.join("x.wav"), -2000, 4000, 9000);
    let mut clips = vec![None; TRACKS];
    clips[0] = Some(clip);
    control.set_clips(&clips);
    control.send(Command::Strip {
        track: 0,
        strip: Strip {
            pan: -1.0,
            ..Strip::default()
        },
    });
    with_reader(reader, || {
        let out = play_left(&mut engine, &mut control, &[], Command::Play, 12_000);
        for (p, &y) in out.iter().enumerate().take(12_000).skip(2048) {
            let want = x[p + 2000] * segment_gain(p as u64, 4000, 9000);
            assert!((y - want).abs() < 1e-6, "at {p}: {y} != {want}");
        }
    });
    assert_eq!(control.status.play_underruns.load(Relaxed), 0);
}
