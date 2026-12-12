//! Simulated-network tests. Every audio-thread call runs inside `assert_no_alloc`.

use std::net::UdpSocket;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use assert_no_alloc::assert_no_alloc;

use crate::packet::{AudioChunk, AudioHeader, SampleFormat, UNKNOWN};
use crate::*;

#[global_allocator]
static ALLOC: assert_no_alloc::AllocDisabler = assert_no_alloc::AllocDisabler;

const FS: u32 = 48_000;
const BLOCK: usize = 64;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
}

fn signal(ch: usize, frame: f64) -> f32 {
    let f = [997.0, 2311.0][ch % 2];
    (0.5 * (2.0 * std::f64::consts::PI * f * frame / FS as f64).sin()) as f32
}

struct Net {
    /// Sender clock deviation (e.g. 100e-6 = sender runs 100 ppm fast).
    drift: f64,
    /// Fixed one-way delay and uniform jitter, seconds.
    delay: f64,
    jitter: f64,
    loss: f64,
    seconds: f64,
    stream: u32,
    /// Sender clock of its first frame.
    start: u64,
    /// Receiver callbacks wake up late by up to this many seconds (uniform).
    wakeup_jitter: f64,
    /// Sender block (one callback), the largest packet it is split into, receiver block.
    send_block: usize,
    packet: usize,
    recv_block: usize,
}

impl Default for Net {
    fn default() -> Self {
        Net {
            drift: 0.0,
            delay: 0.0003,
            jitter: 0.002,
            loss: 0.0,
            seconds: 20.0,
            stream: 7,
            start: 1_000_000,
            wakeup_jitter: 0.0,
            send_block: BLOCK,
            packet: BLOCK,
            recv_block: BLOCK,
        }
    }
}

struct Run {
    rx: Receiver,
    stats: Arc<Stats>,
    /// Worst error between output and the ideal signal at the reported position,
    /// after the given warm-up.
    worst_err: f32,
    underruns_after_warmup: u64,
    ratios: Vec<f64>,
    fills: Vec<f64>,
}

fn chunk(stream: u32, seq: u32, ts: u64, frames: usize, channels: usize) -> AudioChunk {
    let mut c = AudioChunk::EMPTY;
    c.header = AudioHeader {
        stream,
        seq,
        timestamp: ts,
        heard: UNKNOWN,
        rate: FS,
        frames: frames as u16,
        channels: channels as u8,
        ch_first: 0,
        ch_count: channels as u8,
        format: SampleFormat::F32,
        flags: 0,
    };
    for f in 0..frames {
        for ch in 0..channels {
            c.samples[f * channels + ch] = signal(ch, (ts + f as u64) as f64);
        }
    }
    c
}

fn simulate(net: Net, target: u32, warmup_s: f64) -> Run {
    let stats = Arc::new(Stats::default());
    let mut rx = Receiver::new(ReceiverConfig::new(2, FS, target), stats.clone());
    let mut rng = Rng(0x1234_5678_9abc_def1);
    // Packets: (arrival time, chunk).
    let sender_rate = FS as f64 * (1.0 + net.drift);
    let blocks = (net.seconds * sender_rate / net.send_block as f64) as usize;
    let mut packets: Vec<(f64, AudioChunk)> = Vec::new();
    let mut seq = 0;
    for m in 0..blocks {
        // A block is sent when its callback ends; all its packets leave together.
        let ready = (m + 1) as f64 * net.send_block as f64 / sender_rate;
        let mut f0 = 0;
        while f0 < net.send_block {
            let len = net.packet.min(net.send_block - f0);
            seq += 1;
            if rng.next() >= net.loss {
                let arrival = ready + net.delay + rng.next() * net.jitter;
                let ts = net.start + (m * net.send_block + f0) as u64;
                let mut c = chunk(net.stream, seq, ts, len, 2);
                c.arrival_ns = (arrival * 1e9) as u64;
                packets.push((arrival, c));
            }
            f0 += len;
        }
    }
    packets.sort_by(|a, b| a.0.total_cmp(&b.0));

    let block = net.recv_block;
    let mut l = vec![0.0f32; block];
    let mut r = vec![0.0f32; block];
    let mut next = 0;
    let mut worst_err = 0.0f32;
    let mut underruns_after_warmup = 0;
    let mut ratios = Vec::new();
    let mut fills = Vec::new();
    let out_blocks = (net.seconds * FS as f64 / block as f64) as usize;
    for k in 0..out_blocks {
        // The audio clock runs at `now`; the callback may wake up (and read the time) later.
        let now = (k * block) as f64 / FS as f64;
        let woke = now + rng.next() * net.wakeup_jitter;
        let warm = now >= warmup_s;
        let before = stats
            .underrun_frames
            .load(std::sync::atomic::Ordering::Relaxed);
        let mut playout = None;
        assert_no_alloc(|| {
            while next < packets.len() && packets[next].0 <= woke {
                rx.push(&packets[next].1);
                next += 1;
            }
            let mut outs: [&mut [f32]; 2] = [&mut l, &mut r];
            playout = rx.process(&mut outs, block, (woke * 1e9) as u64);
        });
        if warm {
            let after = stats
                .underrun_frames
                .load(std::sync::atomic::Ordering::Relaxed);
            underruns_after_warmup += after - before;
            if let Some(p) = playout {
                for i in 0..block {
                    let pos = p.pos + i as f64 * p.ratio;
                    worst_err = worst_err.max((l[i] - signal(0, pos)).abs());
                    worst_err = worst_err.max((r[i] - signal(1, pos)).abs());
                }
            }
            ratios.push(rx.ratio());
            fills.push(stats.fill.load(std::sync::atomic::Ordering::Relaxed) as f64);
        }
    }
    Run {
        rx,
        stats,
        worst_err,
        underruns_after_warmup,
        ratios,
        fills,
    }
}

fn range(v: &[f64]) -> (f64, f64) {
    v.iter()
        .fold((f64::MAX, f64::MIN), |(lo, hi), &x| (lo.min(x), hi.max(x)))
}

#[test]
fn plays_a_clean_stream_accurately() {
    let run = simulate(Net::default(), 256, 1.0);
    assert!(run.rx.is_running());
    assert_eq!(run.underruns_after_warmup, 0);
    assert!(run.worst_err < 2e-3, "error {}", run.worst_err);
    let s = run.stats.snapshot();
    assert_eq!((s.resyncs, s.late), (0, 0));
}

#[test]
fn locks_to_a_drifting_sender_clock() {
    for drift in [120e-6, -150e-6, 40e-6] {
        let run = simulate(
            Net {
                drift,
                seconds: 60.0,
                ..Net::default()
            },
            256,
            40.0,
        );
        let (lo, hi) = range(&run.ratios);
        let want = 1.0 + drift;
        assert!(
            // ±12 ppm is 0.02 cent of pitch wobble: inaudible.
            (lo - want).abs() < 12e-6 && (hi - want).abs() < 12e-6,
            "drift {drift}: ratio {lo}..{hi}"
        );
        let (flo, fhi) = range(&run.fills);
        assert!(
            flo > 256.0 - 24.0 && fhi < 256.0 + 24.0,
            "drift {drift}: fill {flo}..{fhi}"
        );
        assert_eq!(run.underruns_after_warmup, 0, "drift {drift}");
        assert_eq!(run.stats.snapshot().resyncs, 0);
        assert!(
            run.worst_err < 2e-3,
            "drift {drift}: error {}",
            run.worst_err
        );
    }
}

#[test]
fn callback_wakeup_jitter_does_not_disturb_the_lock() {
    let run = simulate(
        Net {
            drift: 80e-6,
            seconds: 60.0,
            wakeup_jitter: 0.001,
            ..Net::default()
        },
        256,
        40.0,
    );
    let (lo, hi) = range(&run.ratios);
    assert!(
        (lo - 1.0 - 80e-6).abs() < 12e-6 && (hi - 1.0 - 80e-6).abs() < 12e-6,
        "ratio {lo}..{hi}"
    );
    assert_eq!(run.underruns_after_warmup, 0);
}

#[test]
fn lost_packets_become_silence_without_resync() {
    let run = simulate(
        Net {
            loss: 0.01,
            ..Net::default()
        },
        256,
        1.0,
    );
    let s = run.stats.snapshot();
    assert_eq!(s.resyncs, 0);
    assert!(run.rx.is_running());
    // Only the missing packets' frames are wrong; everything else is still exact.
    assert!(run.worst_err > 0.1);
}

#[test]
fn too_small_a_buffer_underruns_but_survives() {
    let run = simulate(
        Net {
            jitter: 0.004,
            ..Net::default()
        },
        64,
        1.0,
    );
    assert!(run.underruns_after_warmup > 0);
    assert!(run.rx.is_running());
}

#[test]
fn starts_over_on_a_new_stream_or_clock_jump() {
    let stats = Arc::new(Stats::default());
    let mut rx = Receiver::new(ReceiverConfig::new(1, FS, 128), stats.clone());
    let mut out = vec![0.0f32; BLOCK];
    // Each packet arrives right at the start of a block.
    let mut t = 0u64;
    let mut play = |rx: &mut Receiver, c: &AudioChunk| {
        t += (BLOCK as u64 * 1_000_000_000) / FS as u64;
        let mut c = *c;
        c.arrival_ns = t;
        assert_no_alloc(|| {
            rx.push(&c);
            rx.process(&mut [&mut out[..]], BLOCK, t)
        })
    };
    let p = play(&mut rx, &chunk(1, 0, 10_000, BLOCK, 1)).unwrap();
    assert!(
        (p.pos - (10_000 + BLOCK - 128 - interp::HALF) as f64).abs() < 1e-3,
        "{}",
        p.pos
    );
    // Far ahead: resync to it.
    let p = play(&mut rx, &chunk(1, 1, 900_000, BLOCK, 1)).unwrap();
    assert!(
        (p.pos - (900_000 + BLOCK - 128 - interp::HALF) as f64).abs() < 1e-3,
        "{}",
        p.pos
    );
    assert_eq!(stats.snapshot().resyncs, 1);
    // A new stream starts from scratch even with an older clock.
    let p = play(&mut rx, &chunk(2, 0, 50, BLOCK, 1)).unwrap();
    assert_eq!(p.pos, 0.0); // clamped at the beginning of the clock
    assert_eq!(stats.snapshot().stream, 2);
}

#[test]
fn goes_idle_when_the_sender_stops() {
    let stats = Arc::new(Stats::default());
    let mut rx = Receiver::new(ReceiverConfig::new(1, FS, 128), stats);
    let mut out = vec![1.0f32; BLOCK];
    rx.push(&chunk(1, 0, 0, BLOCK, 1));
    let mut idle_after = None;
    for k in 0..1000 {
        if assert_no_alloc(|| rx.process(&mut [&mut out[..]], BLOCK, 0)).is_none() {
            idle_after = Some(k);
            break;
        }
    }
    let k = idle_after.expect("never went idle");
    assert!((350..400).contains(&k), "{k}");
    assert!(out.iter().all(|&s| s == 0.0));
}

#[test]
fn late_packets_are_dropped() {
    let stats = Arc::new(Stats::default());
    let mut rx = Receiver::new(ReceiverConfig::new(1, FS, 128), stats.clone());
    let mut out = vec![0.0f32; BLOCK];
    rx.push(&chunk(1, 0, 10_000, BLOCK, 1));
    for _ in 0..10 {
        rx.process(&mut [&mut out[..]], BLOCK, 0);
    }
    rx.push(&chunk(1, 1, 9_000, BLOCK, 1));
    assert_eq!(stats.snapshot().late, 1);
}

/// Real sockets on localhost: 16 channels in blocks too big for one datagram are split
/// into channel groups and time slices, and arrive intact.
#[test]
fn sockets_carry_large_blocks_split_into_packets() {
    for (format, frames) in [(SampleFormat::F32, 256), (SampleFormat::S24, 64)] {
        let rx_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let tx_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let dest = rx_sock.local_addr().unwrap();
        let tx_stats = Arc::new(Stats::default());
        let rx_stats = Arc::new(Stats::default());
        let channels = 16;
        let (mut queue, worker) = sender(
            SenderConfig {
                stream: 99,
                channels,
                sample_rate: FS,
                format,
                max_block_frames: frames,
                dest,
                ping_every: Some(Duration::from_millis(10)),
            },
            tx_sock.try_clone().unwrap(),
            tx_stats.clone(),
        );
        let (mut incoming, rworker) = receiver_link(rx_sock, None, rx_stats.clone());
        // Answers our pings with pongs.
        let (_, pong_worker) = receiver_link(tx_sock, Some(99), tx_stats.clone());
        let stop = Arc::new(AtomicBool::new(false));
        let threads = [
            worker.spawn(stop.clone()).unwrap(),
            rworker.spawn(stop.clone()).unwrap(),
            pong_worker.spawn(stop.clone()).unwrap(),
        ];
        let data: Vec<Vec<f32>> = (0..channels)
            .map(|c| {
                (0..frames)
                    .map(|f| (c * 1000 + f) as f32 / 65_536.0)
                    .collect()
            })
            .collect();
        let inputs: Vec<&[f32]> = data.iter().map(|v| &v[..]).collect();
        assert!(assert_no_alloc(|| queue.push(5000, 42, &inputs, frames)));

        // Reassemble what arrived.
        let mut got = vec![vec![f32::NAN; frames]; channels];
        let mut heard = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while got.iter().flatten().any(|s| s.is_nan()) && std::time::Instant::now() < deadline {
            while let Ok(c) = incoming.pop() {
                let h = c.header;
                assert_eq!((h.stream, h.channels as usize), (99, channels));
                heard.push((h.timestamp, h.heard));
                let cc = h.ch_count as usize;
                for f in 0..h.frames as usize {
                    for k in 0..cc {
                        got[h.ch_first as usize + k][(h.timestamp - 5000) as usize + f] =
                            c.samples[f * cc + k];
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        for (g, d) in got.iter().zip(&data) {
            for (a, b) in g.iter().zip(d) {
                assert!((a - b).abs() < 1e-6, "{format:?}: {a} vs {b}");
            }
        }
        // `heard` follows the time slice.
        for (ts, h) in heard {
            assert_eq!(h - 42, ts - 5000);
        }
        let wait = std::time::Instant::now() + Duration::from_secs(2);
        while tx_stats.snapshot().rtt_us == 0 && std::time::Instant::now() < wait {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(tx_stats.snapshot().rtt_us > 0, "no pong");
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        for t in threads {
            t.join().unwrap();
        }
        let s = rx_stats.snapshot();
        assert_eq!((s.lost, s.malformed), (0, 0));
    }
}

#[test]
fn skipped_cycles_advance_playback() {
    let stats = Arc::new(Stats::default());
    let mut rx = Receiver::new(ReceiverConfig::new(1, FS, 128), stats);
    let mut out = vec![0.0f32; BLOCK];
    rx.push(&chunk(1, 0, 10_000, BLOCK, 1));
    let a = rx.process(&mut [&mut out[..]], BLOCK, 0).unwrap();
    assert_no_alloc(|| rx.skip(3 * BLOCK as u64));
    let b = rx.process(&mut [&mut out[..]], BLOCK, 0).unwrap();
    assert_eq!(b.pos - a.pos, (4 * BLOCK) as f64);
}

/// Large blocks split into several packets, at every phase between the sender's and
/// the receiver's callbacks: the start must not leave an offset the slow rate loop
/// would need many seconds to remove (it used to sit at the ppm limit).
#[test]
fn large_blocks_lock_at_any_phase() {
    for (blk, target) in [(128usize, 480u32), (1024, 2400)] {
        for phase in [0.0, 0.25, 0.5, 0.75, 0.99] {
            let run = simulate(
                Net {
                    send_block: blk,
                    packet: 170.min(blk),
                    recv_block: blk,
                    jitter: 0.0002,
                    delay: 0.0001 + phase * blk as f64 / FS as f64,
                    seconds: 10.0,
                    ..Net::default()
                },
                target,
                2.0,
            );
            let s = run.stats.snapshot();
            let (lo, hi) = range(&run.ratios);
            let (flo, fhi) = range(&run.fills);
            let ctx = format!("block {blk}, phase {phase}");
            assert_eq!(run.underruns_after_warmup, 0, "{ctx}");
            assert_eq!((s.late, s.resyncs), (0, 0), "{ctx}");
            assert!(
                lo > 1.0 - 50e-6 && hi < 1.0 + 50e-6,
                "{ctx}: ratio {lo}..{hi}"
            );
            assert!(
                flo >= target as f64 - 10.0 && fhi <= target as f64 + 10.0,
                "{ctx}: fill {flo}..{fhi}"
            );
        }
    }
}
