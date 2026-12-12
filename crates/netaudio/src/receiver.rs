//! Audio-thread side of receiving a stream: jitter buffer indexed by the sender's clock,
//! band-limited playback at an adjustable rate, and a PI loop that locks that rate to the
//! sender's clock by keeping the buffer fill constant.

use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;

use crate::interp::{HALF, SincTable, TAPS};
use crate::packet::{AudioChunk, FLAG_BLOCK_END};
use crate::stats::Stats;

#[derive(Clone, Copy, Debug)]
pub struct ReceiverConfig {
    /// Output channels; stream channels beyond these are dropped, missing ones are silent.
    pub channels: usize,
    pub sample_rate: u32,
    /// Frames kept buffered for network jitter. The receiver adds the sender's block (from
    /// the block-end flags) and its own block to it by itself: the buffer target is
    /// `margin + sender block + own block`, and the added latency about
    /// `target - sender block / 2 + HALF` frames.
    pub margin_frames: u32,
    /// Ring size in frames (rounded up to a power of two). Bounds how far ahead packets
    /// may be accepted.
    pub capacity: usize,
    /// Largest rate correction, parts per million.
    pub max_ppm: f64,
}

impl ReceiverConfig {
    pub fn new(channels: usize, sample_rate: u32, margin_frames: u32) -> ReceiverConfig {
        ReceiverConfig {
            channels,
            sample_rate,
            margin_frames,
            capacity: 16_384,
            max_ppm: 1000.0,
        }
    }
}

/// Where the receiver was in the sender's clock at the start of a block.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Playout {
    /// Sender clock of the first output frame of the block (negative before the sender's
    /// frame 0).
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
/// Internal positions are the sender's clock plus this offset, so that playback can start
/// before the sender's frame 0 (a sender clock that starts at zero is normal).
const BIAS: u64 = 1 << 32;
/// Without data for this long the receiver goes idle and restarts on the next packet.
const IDLE_SECONDS: f64 = 0.5;
/// Sender block estimate: the shortest of this many spans between block ends (a lost
/// block-end packet only makes one span longer).
const SPANS: usize = 8;
/// A target change by more than this fraction (the sender's or our block size changed,
/// e.g. PipeWire switched the quantum) places playback again instead of letting the slow
/// rate loop drift there.
const RETARGET: f64 = 0.25;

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
    /// Read position in the sender's clock (+ `BIAS`): integer and fractional part.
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
    /// Seconds left in which the read position is provisional (after `start_align`): it
    /// is moved so that the peak fill measured so far - what the rate loop holds - equals
    /// the target. Output is muted meanwhile.
    align_left: f64,
    align_peak: f64,
    /// Buffer target in frames: margin + sender block + our block.
    target: f64,
    recv_block: u32,
    /// Sender block estimate (0 = no block-end flags seen yet), the spans it comes from,
    /// and the end of the last block-end packet (0 = none).
    send_block: u32,
    spans: [u32; SPANS],
    span_next: usize,
    block_end: u64,
    /// Largest packet seen: a lower bound of the sender block while there are no
    /// block-end flags.
    largest_packet: u32,
    integ: f64,
    ratio: f64,
    kp: f64,
    ki: f64,
    stats: Arc<Stats>,
}

impl Receiver {
    pub fn new(cfg: ReceiverConfig, stats: Arc<Stats>) -> Receiver {
        let cap = cfg
            .capacity
            .max(4 * (cfg.margin_frames as usize + TAPS))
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
            align_left: 0.0,
            align_peak: f64::MIN,
            target: cfg.margin_frames as f64,
            recv_block: 0,
            send_block: 0,
            spans: [0; SPANS],
            span_next: 0,
            block_end: 0,
            largest_packet: 0,
            integ: 0.0,
            ratio: 1.0,
            kp: 2.0 * DAMPING * wn / fs,
            ki: wn * wn / fs,
            stats,
        }
    }

    pub fn config(&self) -> &ReceiverConfig {
        &self.cfg
    }

    pub fn is_running(&self) -> bool {
        self.running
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

    /// The target the block sizes call for now.
    fn wanted_target(&self) -> f64 {
        // Until block ends are seen, guess the sender uses a block like ours (the usual
        // setup); a larger packet proves it bigger.
        let send = if self.send_block > 0 {
            self.send_block
        } else {
            self.largest_packet.max(self.recv_block)
        };
        self.cfg.margin_frames as f64 + send as f64 + self.recv_block as f64
    }

    /// Restarts playback at the target behind `end`. The position is provisional: the rest
    /// of the sender's block may still arrive (possibly after the next audio block) and
    /// that block starts later, so `process` places it from the measured fill.
    fn sync_to(&mut self, end: u64) {
        self.newest = end;
        self.target = self.wanted_target();
        self.pos_i = end.saturating_sub(HALF as u64 + self.target as u64);
        self.pos_f = 0.0;
        self.arrival_max = f64::MIN;
        self.block_end = 0;
        self.start_align();
    }

    /// Mutes the output for one measurement window while `process` places playback.
    fn start_align(&mut self) {
        self.align_left = PEAK_WINDOW;
        self.align_peak = f64::MIN;
        self.fill_avg = self.target;
        self.peak_cur = f64::MIN;
        self.peak_prev = f64::MIN;
        self.peak_left = PEAK_WINDOW;
    }

    /// Moves the read position by `shift` frames (either way), clearing what falls behind.
    fn shift_pos(&mut self, shift: f64) {
        let old_horizon = self.horizon();
        let adv = self.pos_f + shift;
        let whole = adv.floor();
        self.pos_f = adv - whole;
        self.pos_i = self.pos_i.saturating_add_signed(whole as i64);
        if self.pos_i == 0 {
            self.pos_f = self.pos_f.max(0.0);
        }
        self.clear_between(old_horizon, self.horizon());
    }

    /// Learns the sender's block size from the spans between block-end packets.
    fn note_block_end(&mut self, end: u64) {
        if self.block_end != 0 && end > self.block_end {
            let span = end - self.block_end;
            if span <= self.cfg.capacity as u64 / 4 {
                self.spans[self.span_next] = span as u32;
                self.span_next = (self.span_next + 1) % SPANS;
                self.send_block = self
                    .spans
                    .iter()
                    .copied()
                    .filter(|&s| s > 0)
                    .min()
                    .unwrap_or(0);
            }
        }
        self.block_end = self.block_end.max(end);
    }

    /// Takes one decoded packet. Audio-thread safe.
    pub fn push(&mut self, chunk: &AudioChunk) {
        let h = &chunk.header;
        let frames = h.frames as u64;
        let Some(ts) = h.timestamp.checked_add(BIAS) else {
            return;
        };
        let Some(end) = ts.checked_add(frames) else {
            return;
        };
        if self.running && h.stream != self.stream {
            // A new sender (or a restarted one): forget the old clock entirely.
            self.running = false;
            self.integ = 0.0;
        }
        if !self.running {
            self.clear_ring();
            self.stream = h.stream;
            self.running = true;
            self.send_block = 0;
            self.spans = [0; SPANS];
            self.largest_packet = 0;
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
                // While playback is being placed (output muted) this is not a loss.
                if self.align_left <= 0.0 {
                    Stats::add(&self.stats.late, 1);
                }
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
        self.largest_packet = self.largest_packet.max(h.frames as u32);
        if h.flags & FLAG_BLOCK_END != 0 {
            self.note_block_end(end);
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
        if !self.running {
            for o in outs.iter_mut() {
                o[..frames].fill(0.0);
            }
            return None;
        }
        let fs = self.cfg.sample_rate as f64;
        let dt = frames as f64 / fs;
        self.recv_block = frames as u32;
        let wanted = self.wanted_target();
        if self.align_left <= 0.0 && (wanted - self.target).abs() > RETARGET * self.target {
            self.target = wanted;
            Stats::add(&self.stats.resyncs, 1);
            self.start_align();
        }
        self.target = wanted;
        let target = wanted;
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
            if self.align_left > 0.0 {
                self.align_peak = self.align_peak.max(m);
            } else {
                self.peak_cur = self.peak_cur.max(m);
            }
            self.arrival_max = f64::MIN;
        }
        let aligning = self.align_left > 0.0;
        if aligning {
            // Place playback so that the peak fill so far is exactly the target (also
            // when the target changes: the sender's block is learned meanwhile).
            if self.align_peak > f64::MIN {
                self.shift_pos(self.align_peak - target);
                self.align_peak = target;
            }
            self.fill_avg = target;
            self.align_left -= dt;
            if self.align_left <= 0.0 {
                // Hand over to the rate loop, which starts from the placed fill.
                self.peak_cur = self.align_peak;
                self.peak_left = PEAK_WINDOW;
            }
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
        let threshold = target.max(128.0);
        if !aligning && fill >= 0.0 && (self.fill_avg - target).abs() > threshold {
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
        self.stats.target.store(target.round() as i64, Relaxed);
        self.stats
            .ratio_ppb
            .store(((self.ratio - 1.0) * 1e9).round() as i64, Relaxed);
        let start = Playout {
            pos: (self.pos_i as f64 - BIAS as f64) + self.pos_f,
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
        let silent = if aligning { 0 } else { used };
        for out in outs.iter_mut().skip(silent) {
            out[..frames].fill(0.0);
        }
        if underrun > 0 && !aligning {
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
