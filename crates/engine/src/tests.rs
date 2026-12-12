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
    clock: u64,
    ins: Vec<Vec<f32>>,
    out: Vec<f32>,
}

impl Rig {
    fn new(cfg: Config) -> (Rig, Writer) {
        let inputs = cfg.inputs;
        let (engine, control, writer) = new(cfg);
        let rig = Rig {
            engine,
            control,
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

#[test]
fn mixes_sources_and_meters_peaks() {
    let (mut rig, _writer) = Rig::new(Config::new(FS, 3, temp_dir("mix")));
    rig.send(Command::Assign {
        track: 0,
        input: Some(0),
    });
    rig.send(Command::Assign {
        track: 5,
        input: Some(2),
    });
    rig.send(Command::Assign {
        track: 6,
        input: Some(7),
    }); // no such input: ignored
    rig.blocks(1);
    for (k, &y) in rig.out.iter().enumerate() {
        assert_eq!(y, value(0, k as u64) + value(2, k as u64));
    }
    let s = &rig.control.status;
    assert_eq!(s.take_peak(0), value(0, BLOCK as u64 - 1));
    assert_eq!(s.take_peak(5), value(2, BLOCK as u64 - 1));
    assert_eq!(s.take_peak(0), 0.0, "peak resets when read");
    assert_eq!(s.take_peak(1), 0.0);
}

#[test]
fn non_finite_input_is_silenced() {
    let (mut engine, mut control, _writer) = new(Config::new(FS, 1, temp_dir("nan")));
    control.send(Command::Assign {
        track: 0,
        input: Some(0),
    });
    let input = [f32::NAN, f32::INFINITY, 0.5, -0.25];
    let mut out = [1.0f32; 4];
    engine.process(&[&input], &mut [&mut out], 4);
    assert_eq!(out, [0.0, 0.0, 0.5, -0.25]);
    assert_eq!(control.status.take_peak(0), 0.5);
}
