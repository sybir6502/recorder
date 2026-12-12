//! Audio-thread side of receiving a stream: jitter buffer indexed by the sender's clock,
//! band-limited playback at an adjustable rate, and a PI loop that locks that rate to the
//! sender's clock by keeping the buffer fill constant.

use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;

use crate::interp::{HALF, SincTable, TAPS};
use crate::packet::AudioChunk;
use crate::stats::Stats;

#[derive(Clone, Copy, Debug)]
pub struct ReceiverConfig {
    /// Output channels; stream channels beyond these are dropped, missing ones are silent.
    pub channels: usize,
    pub sample_rate: u32,
    /// Safety margin for network jitter, frames. The receiver adds the sender's largest
    /// packet and its own block size to it (see [`Receiver::target`]), so the buffer never
    /// runs dry between packets whatever the periods at both ends.
    pub target_frames: u32,
    /// Ring size in frames (rounded up to a power of two). Bounds how far ahead packets
    /// may be accepted.
    pub capacity: usize,
    /// Largest rate correction, parts per million.
    pub max_ppm: f64,
}

impl ReceiverConfig {
    pub fn new(channels: usize, sample_rate: u32, target_frames: u32) -> ReceiverConfig {
        ReceiverConfig {
            channels,
            sample_rate,
            target_frames,
            capacity: 16_384,
            max_ppm: 1000.0,
        }
    }
}

/// Where the receiver was in the sender's clock at the start of a block.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Playout {
    /// Sender clock of the first output frame of the block.
    pub pos: f64,
    /// Sender frames per output frame.
    pub ratio: f64,
}

/// Fill smoothing time constant, seconds.
const FILL_TAU: f64 = 0.2;
/// The fill is measured when packets arrive (not at block boundaries, where the phase
/// between sender and receiver periods would add a slow sawtooth), as its maximum over
/// this window: jitter only ever delays packets, so the least-delayed ones show the
/// sender's true timing.
const PEAK_WINDOW: f64 = 0.25;
/// PI loop natural frequency (Hz) and damping. Slow enough that network jitter does not
/// modulate pitch, fast enough to absorb a 100 ppm clock difference within seconds.
const LOOP_HZ: f64 = 0.05;
const DAMPING: f64 = 0.8;
/// Without data for this long the receiver goes idle and restarts on the next packet.
const IDLE_SECONDS: f64 = 0.5;

/// Delay-locked loop that turns jittery callback wake-up times into a smooth time base
/// for audio blocks (F. Adriaensen, "Using a DLL to filter time"). A callback that wakes
/// late, or a burst of catch-up callbacks, must not look like the buffer filling up.
struct BlockClock {
    /// Filtered time of the current block and the next one, ns.
    t0: f64,
    t1: f64,
    /// Filtered block period, ns.
    period: f64,
    frames: usize,
    b: f64,
    c: f64,
    valid: bool,
}

/// Bandwidth of the block clock filter, Hz.
const CLOCK_HZ: f64 = 0.1;

impl BlockClock {
    fn new() -> BlockClock {
        BlockClock {
            t0: 0.0,
            t1: 0.0,
            period: 0.0,
            frames: 0,
            b: 0.0,
            c: 0.0,
            valid: false,
        }
    }

    /// Filtered time of the block that starts now.
    fn tick(&mut self, now_ns: u64, frames: usize, sample_rate: u32) -> f64 {
        let now = now_ns as f64;
        let nominal = frames as f64 * 1e9 / sample_rate as f64;
        // (Re)start on the first block, a block-size change, or a big jump (suspend).
        if !self.valid || frames != self.frames || (now - self.t1).abs() > 0.05e9 {
            let w = 2.0 * std::f64::consts::PI * CLOCK_HZ * nominal * 1e-9;
            self.b = std::f64::consts::SQRT_2 * w;
            self.c = w * w;
            self.frames = frames;
            self.period = nominal;
            self.t0 = now;
            self.t1 = now + nominal;
            self.valid = true;
            return now;
        }
        let e = now - self.t1;
        self.t0 = self.t1;
        self.t1 += self.b * e + self.period;
        self.period += self.c * e;
        self.t0
    }
}

pub struct Receiver {
    cfg: ReceiverConfig,
    clock: BlockClock,
    table: SincTable,
    ring: Vec<f32>,
    mask: u64,
    running: bool,
    stream: u32,
    /// Read position in the sender's clock: integer and fractional part.
    pos_i: u64,
    pos_f: f64,
    /// One past the newest frame received.
    newest: u64,
    fill_avg: f64,
    /// Rolling maximum of the fill: current and previous window segment.
    peak_cur: f64,
    peak_prev: f64,
    peak_left: f64,
    /// Largest `end - arrival time` (in frames) among packets pushed since the last block.
    arrival_max: f64,
    integ: f64,
    ratio: f64,
    kp: f64,
    ki: f64,
    stats: Arc<Stats>,
    /// Largest sender block of the current stream and our last block size, frames.
    max_packet: u64,
    block: u64,
}

impl Receiver {
    pub fn new(cfg: ReceiverConfig, stats: Arc<Stats>) -> Receiver {
        let cap = cfg
            .capacity
            .max(4 * (cfg.target_frames as usize + TAPS))
            .next_power_of_two();
        let wn = 2.0 * std::f64::consts::PI * LOOP_HZ;
        let fs = cfg.sample_rate as f64;
        Receiver {
            cfg: ReceiverConfig {
                capacity: cap,
                ..cfg
            },
            table: SincTable::new(),
            clock: BlockClock::new(),
            ring: vec![0.0; cap * cfg.channels],
            mask: cap as u64 - 1,
            running: false,
            stream: 0,
            pos_i: 0,
            pos_f: 0.0,
            newest: 0,
            fill_avg: 0.0,
            peak_cur: f64::MIN,
            peak_prev: f64::MIN,
            peak_left: PEAK_WINDOW,
            arrival_max: f64::MIN,
            integ: 0.0,
            ratio: 1.0,
            kp: 2.0 * DAMPING * wn / fs,
            ki: wn * wn / fs,
            stats,
            max_packet: 0,
            block: 0,
        }
    }

    pub fn config(&self) -> &ReceiverConfig {
        &self.cfg
    }

    pub fn is_running(&self) -> bool {
        self.running
    }

    /// Buffer the rate control holds: the jitter margin plus the sender's largest packet
    /// plus our own block, frames. Added latency ≈ `target - packet / 2 + HALF`.
    pub fn target(&self) -> u64 {
        self.cfg.target_frames as u64 + self.max_packet + self.block
    }

    /// Current playback rate (sender frames per output frame).
    pub fn ratio(&self) -> f64 {
        self.ratio
    }

    fn fill(&self) -> f64 {
        self.newest as f64 - (self.pos_i as f64 + self.pos_f) - HALF as f64
    }

    /// Lowest frame the interpolator still reads.
    fn horizon(&self) -> u64 {
        self.pos_i.saturating_sub(HALF as u64 - 1)
    }

    fn clear_ring(&mut self) {
        self.ring.fill(0.0);
    }

    /// Restarts playback so that the buffer holds exactly the target, ending at `end`.
    fn sync_to(&mut self, end: u64) {
        self.newest = end;
        self.pos_i = end.saturating_sub(HALF as u64 + self.target());
        self.pos_f = 0.0;
        self.fill_avg = self.target() as f64;
        self.peak_cur = f64::MIN;
        self.peak_prev = f64::MIN;
        self.peak_left = PEAK_WINDOW;
        self.arrival_max = f64::MIN;
    }

    /// Takes one decoded packet. Audio-thread safe.
    pub fn push(&mut self, chunk: &AudioChunk) {
        let h = &chunk.header;
        let frames = h.frames as u64;
        let ts = h.timestamp;
        let Some(end) = ts.checked_add(frames) else {
            return;
        };
        if self.running && h.stream != self.stream {
            // A new sender (or a restarted one): forget the old clock entirely.
            self.running = false;
            self.integ = 0.0;
        }
        if !self.running || h.stream != self.stream {
            self.max_packet = 0;
        }
        // The sender's whole block (it may come split into several packets).
        let block = (h.block as u64).max(frames);
        if block > self.max_packet && block <= crate::packet::MAX_FRAMES as u64 {
            // A bigger packet than any so far: the buffer must hold one more of them.
            let grow = block - self.max_packet;
            self.max_packet = block;
            if self.running {
                self.pos_i = self.pos_i.saturating_sub(grow);
            }
        }
        if !self.running {
            self.clear_ring();
            self.stream = h.stream;
            self.running = true;
            self.sync_to(end);
            self.stats.stream.store(h.stream as u64, Relaxed);
        }
        let cap = self.cfg.capacity as u64;
        let horizon = self.horizon();
        if end <= horizon {
            if horizon - end > cap {
                // The sender's clock jumped backwards: start over at the new position.
                Stats::add(&self.stats.resyncs, 1);
                self.clear_ring();
                self.sync_to(end);
            } else {
                Stats::add(&self.stats.late, 1);
                return;
            }
        } else if end > horizon + cap {
            // Too far ahead to buffer: we fell behind or the sender jumped forward.
            Stats::add(&self.stats.resyncs, 1);
            self.clear_ring();
            self.sync_to(end);
        }
        let horizon = self.horizon();
        let channels = self.cfg.channels;
        let cc = h.ch_count as usize;
        let first = h.ch_first as usize;
        let data = chunk.data();
        for f in ts.max(horizon)..end {
            let src = &data[(f - ts) as usize * cc..][..cc];
            let base = (f & self.mask) as usize * channels;
            for (c, &s) in src.iter().enumerate() {
                let ch = first + c;
                if ch < channels {
                    self.ring[base + ch] = s;
                }
            }
        }
        if end > self.newest {
            self.newest = end;
        }
        let fs = self.cfg.sample_rate as f64;
        self.arrival_max = self
            .arrival_max
            .max(end as f64 - chunk.arrival_ns as f64 * fs * 1e-9);
    }

    /// Renders `outs[c][..frames]` for every output channel. `now_ns` is the time of the
    /// block on the clock that stamped `AudioChunk::arrival_ns` (`net::now_ns`).
    /// Returns where the block started in the sender's clock, or `None` while idle
    /// (outputs silent). Audio-thread safe.
    pub fn process(
        &mut self,
        outs: &mut [&mut [f32]],
        frames: usize,
        now_ns: u64,
    ) -> Option<Playout> {
        // The block clock keeps running while idle so it is settled when a stream starts.
        let now = self.clock.tick(now_ns, frames, self.cfg.sample_rate);
        if frames as u64 > self.block {
            // Bigger blocks need a bigger buffer: back off the read position once.
            let grow = frames as u64 - self.block;
            self.block = frames as u64;
            if self.running {
                self.pos_i = self.pos_i.saturating_sub(grow);
            }
        }
        if !self.running {
            for o in outs.iter_mut() {
                o[..frames].fill(0.0);
            }
            return None;
        }
        let fs = self.cfg.sample_rate as f64;
        let dt = frames as f64 / fs;
        let target = self.target() as f64;
        let fill = self.fill();

        if fill < -IDLE_SECONDS * fs {
            self.running = false;
            self.stats.stream.store(0, Relaxed);
            for o in outs.iter_mut() {
                o[..frames].fill(0.0);
            }
            return None;
        }

        // Rate control.
        if self.arrival_max > f64::MIN {
            // Fill right after the packet arrived: what it brought minus where playback
            // was at that moment.
            let pos = self.pos_i as f64 + self.pos_f;
            let m = self.arrival_max + now * fs * 1e-9 - pos - HALF as f64;
            self.peak_cur = self.peak_cur.max(m);
            self.arrival_max = f64::MIN;
        }
        self.peak_left -= dt;
        if self.peak_left <= 0.0 {
            self.peak_prev = self.peak_cur;
            self.peak_cur = f64::MIN;
            self.peak_left += PEAK_WINDOW;
        }
        let peak = self.peak_cur.max(self.peak_prev);
        if peak > f64::MIN {
            self.fill_avg += (peak - self.fill_avg) * (1.0 - (-dt / FILL_TAU).exp());
        }
        let threshold = (self.cfg.target_frames as u64 + self.max_packet).max(128) as f64;
        if fill >= 0.0 && (self.fill_avg - target).abs() > threshold {
            // Persistently far off (a stall, an xrun at either end): jump instead of
            // slowly pulling the rate for many seconds.
            Stats::add(&self.stats.resyncs, 1);
            let end = self.newest;
            let old_horizon = self.horizon();
            self.sync_to(end);
            self.clear_between(old_horizon, self.horizon());
        }
        let err = (self.fill_avg - target).clamp(-threshold, threshold);
        let max = self.cfg.max_ppm * 1e-6;
        self.integ = (self.integ + self.ki * err * dt).clamp(-max, max);
        self.ratio = 1.0 + (self.kp * err + self.integ).clamp(-max, max);
        self.stats.fill.store(self.fill_avg.round() as i64, Relaxed);
        self.stats
            .ratio_ppb
            .store(((self.ratio - 1.0) * 1e9).round() as i64, Relaxed);
        let start = Playout {
            pos: self.pos_i as f64 + self.pos_f,
            ratio: self.ratio,
        };

        // Playback.
        let channels = self.cfg.channels;
        let used = outs.len().min(channels);
        let mut underrun = 0u64;
        let mut weights = [0.0f32; TAPS];
        for k in 0..frames {
            if self.pos_i + HALF as u64 > self.newest {
                underrun += 1;
            }
            self.table.weights(self.pos_f, &mut weights);
            let first = self.pos_i.wrapping_sub(HALF as u64 - 1);
            for (c, out) in outs.iter_mut().enumerate().take(used) {
                let mut acc = 0.0f32;
                for (t, w) in weights.iter().enumerate() {
                    let idx = (first.wrapping_add(t as u64) & self.mask) as usize;
                    acc += w * self.ring[idx * channels + c];
                }
                out[k] = acc;
            }
            let old_horizon = self.horizon();
            self.pos_f += self.ratio;
            let whole = self.pos_f.floor();
            self.pos_f -= whole;
            self.pos_i += whole as u64;
            // Frames behind the interpolator are never read again: clear them so a late
            // packet or the next lap of the ring cannot replay stale audio.
            self.clear_between(old_horizon, self.horizon());
        }
        for out in outs.iter_mut().skip(used) {
            out[..frames].fill(0.0);
        }
        if underrun > 0 {
            Stats::add(&self.stats.underrun_frames, underrun);
        }
        Some(start)
    }

    /// Advances playback by `frames` output frames without rendering them: the host lost
    /// that many frames (an xrun) and the stream must stay in step with real time.
    /// Audio-thread safe.
    pub fn skip(&mut self, frames: u64) {
        if !self.running || frames == 0 {
            return;
        }
        let old_horizon = self.horizon();
        let adv = self.pos_f + frames as f64 * self.ratio;
        let whole = adv.floor();
        self.pos_f = adv - whole;
        self.pos_i += whole as u64;
        self.clear_between(old_horizon, self.horizon());
    }

    fn clear_between(&mut self, from: u64, to: u64) {
        let channels = self.cfg.channels;
        let n = to.saturating_sub(from).min(self.cfg.capacity as u64);
        for f in from..from + n {
            let base = (f & self.mask) as usize * channels;
            self.ring[base..base + channels].fill(0.0);
        }
    }
}
