//! Audio-thread side: commands, mixer, meters and feeding the writer.

use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;

use crate::mix::{Buses, MONITORS, MasterState, StripState};
use crate::{Command, Config, GAP_MAX, Msg, Status, TRACKS, gap_marker, note};

/// Longest piece of a host block processed at once.
const CHUNK: usize = 8192;

#[derive(Clone, Copy, Default)]
struct Track {
    input: Option<usize>,
    armed: bool,
    rec: Option<Rec>,
}

/// A track being recorded.
#[derive(Clone, Copy)]
struct Rec {
    /// Captured frames still to drop: they belong before the take started.
    skip: u64,
    written: u64,
    /// Frames of the take, known once it stopped.
    total: Option<u64>,
    /// Frames the writer could not take yet, to be sent as a gap marker.
    gap: u64,
}

pub struct Engine {
    commands: rtrb::Consumer<Command>,
    msgs: rtrb::Producer<Msg>,
    rings: Vec<rtrb::Producer<f32>>,
    status: Arc<Status>,
    tracks: [Track; TRACKS],
    latency: Vec<u32>,
    /// Frames processed since the engine started.
    clock: u64,
    recording: bool,
    take: u32,
    take_start: u64,
    /// Sanitised copy of one input block.
    block: Vec<f32>,
    strips: Vec<StripState>,
    master: MasterState,
    buses: Buses,
    /// Limiters of the monitor mixes.
    monitor_limiters: Vec<dsp::Limiter>,
}

impl Engine {
    pub(crate) fn new(
        cfg: &Config,
        commands: rtrb::Consumer<Command>,
        msgs: rtrb::Producer<Msg>,
        rings: Vec<rtrb::Producer<f32>>,
        status: Arc<Status>,
    ) -> Engine {
        Engine {
            commands,
            msgs,
            rings,
            status,
            tracks: [Track::default(); TRACKS],
            latency: vec![0; cfg.inputs],
            clock: 0,
            recording: false,
            take: 0,
            take_start: 0,
            block: vec![0.0; CHUNK],
            strips: (0..TRACKS)
                .map(|_| StripState::new(cfg.sample_rate))
                .collect(),
            master: MasterState::new(cfg.sample_rate),
            buses: Buses::new(CHUNK),
            monitor_limiters: (0..MONITORS)
                .map(|_| dsp::Limiter::new(cfg.sample_rate))
                .collect(),
        }
    }

    /// Sets the latency of an input directly (see [`Command::Latency`]), from the audio
    /// thread, e.g. derived from a network stream's `heard`. Real-time safe.
    pub fn set_latency(&mut self, input: usize, frames: u32) {
        if let Some(l) = self.latency.get_mut(input) {
            *l = frames;
        }
    }

    /// Delay of the outputs behind the inputs, frames (the master limiter's look-ahead).
    pub fn output_latency(&self) -> usize {
        self.master.latency()
    }

    fn apply(&mut self, c: Command) {
        match c {
            Command::Assign { track, input } if track < TRACKS => {
                self.tracks[track].input = input.filter(|&i| i < self.latency.len());
            }
            Command::Arm { track, armed } if track < TRACKS => self.tracks[track].armed = armed,
            Command::Latency { input, frames } if input < self.latency.len() => {
                self.latency[input] = frames;
            }
            Command::Record => self.start_take(),
            Command::Stop => self.stop_take(),
            Command::Strip { track, strip } if track < TRACKS => {
                self.strips[track].set(&strip);
                let soloing = self.strips.iter().any(|s| s.settings.solo);
                for s in self.strips.iter_mut() {
                    s.audible(soloing);
                }
            }
            Command::Master(m) => self.master.set(&m),
            Command::Sends { monitor, gains } if monitor < MONITORS => {
                for (s, g) in self.strips.iter_mut().zip(gains) {
                    s.set_send(monitor, g);
                }
            }
            _ => {}
        }
    }

    fn start_take(&mut self) {
        if self.recording || self.tracks.iter().any(|t| t.rec.is_some()) {
            return;
        }
        let mut mask = 0u32;
        for (i, t) in self.tracks.iter().enumerate() {
            if t.armed && t.input.is_some() {
                mask |= 1 << i;
            }
        }
        let take = self.take + 1;
        if self.msgs.push(Msg::Start { take, tracks: mask }).is_err() {
            return;
        }
        self.take = take;
        self.take_start = self.clock;
        self.recording = true;
        for (i, t) in self.tracks.iter_mut().enumerate() {
            if mask & (1 << i) != 0 {
                let lat = t.input.map_or(0, |i| self.latency[i]);
                t.rec = Some(Rec {
                    skip: lat as u64,
                    written: 0,
                    total: None,
                    gap: 0,
                });
            }
        }
        self.status.take.store(take, Relaxed);
        self.status.position.store(0, Relaxed);
        self.status.recording.store(true, Relaxed);
    }

    fn stop_take(&mut self) {
        if !self.recording {
            return;
        }
        self.recording = false;
        let total = self.clock - self.take_start;
        for t in self.tracks.iter_mut() {
            if let Some(r) = t.rec.as_mut() {
                r.total = Some(total);
            }
        }
        self.status.recording.store(false, Relaxed);
    }

    /// Mixes all tracks with a source to the master outputs, updates the meters and records
    /// armed tracks. `inputs[i]` is input slot `i`; missing slots are silent. `outs[0]` and
    /// `outs[1]` get the left and right master channel (a single output gets both, mixed);
    /// further outputs are silent. Audio-thread safe: no allocation, locks or I/O.
    pub fn process(&mut self, inputs: &[&[f32]], outs: &mut [&mut [f32]], frames: usize) {
        self.process_with_monitors(inputs, outs, &mut [], frames);
    }

    /// Like [`Engine::process`], and renders the monitor mixes: `monitors[2m]` and
    /// `monitors[2m + 1]` get the left and right channel of mix `m` (mixes without
    /// buffers are skipped). Audio-thread safe.
    pub fn process_with_monitors(
        &mut self,
        inputs: &[&[f32]],
        outs: &mut [&mut [f32]],
        monitors: &mut [&mut [f32]],
        frames: usize,
    ) {
        while let Ok(c) = self.commands.pop() {
            self.apply(c);
        }
        for o in outs.iter_mut() {
            o[..frames].fill(0.0);
        }
        for o in monitors.iter_mut() {
            o[..frames].fill(0.0);
        }
        // Long host blocks are handled in pieces of the scratch size.
        let mut done = 0;
        while done < frames {
            let n = (frames - done).min(CHUNK);
            self.buses.clear(n);
            for track in 0..TRACKS {
                self.track_block(track, inputs, done, n);
            }
            self.master_block(outs, done, n);
            self.monitor_block(monitors, done, n);
            done += n;
        }
        self.clock += frames as u64;
        if self.recording {
            self.status
                .position
                .store(self.clock - self.take_start, Relaxed);
        }
    }

    fn monitor_block(&mut self, monitors: &mut [&mut [f32]], at: usize, n: usize) {
        for (m, pair) in monitors
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .enumerate()
            .take(MONITORS)
        {
            let [l, r] = &mut self.buses.monitors[m];
            let (l, r) = (&mut l[..n], &mut r[..n]);
            self.monitor_limiters[m].process(l, r);
            pair[0][at..at + n].copy_from_slice(l);
            pair[1][at..at + n].copy_from_slice(r);
        }
    }

    fn master_block(&mut self, outs: &mut [&mut [f32]], at: usize, n: usize) {
        let (l, r) = (&mut self.buses.main_l[..n], &mut self.buses.main_r[..n]);
        let gain = self.master.process(l, r);
        if gain < 1.0 {
            note(&self.status.reduction, -dsp::gain_to_db(gain));
        }
        let peak = |x: &[f32]| x.iter().fold(0.0f32, |a, &b| a.max(b.abs()));
        note(&self.status.master_peaks[0], peak(l));
        note(&self.status.master_peaks[1], peak(r));
        match outs {
            [] => {}
            [mono] => {
                for ((y, &a), &b) in mono[at..at + n].iter_mut().zip(l.iter()).zip(r.iter()) {
                    *y = 0.5 * (a + b);
                }
            }
            [left, right, ..] => {
                left[at..at + n].copy_from_slice(l);
                right[at..at + n].copy_from_slice(r);
            }
        }
    }

    fn track_block(&mut self, track: usize, inputs: &[&[f32]], at: usize, n: usize) {
        let t = self.tracks[track];
        let src = t
            .input
            .and_then(|i| inputs.get(i))
            .and_then(|x| x.get(at..at + n));
        let block = &mut self.block[..n];
        match src {
            Some(x) => {
                let mut peak = 0.0f32;
                for (d, &s) in block.iter_mut().zip(x) {
                    *d = if s.is_finite() { s } else { 0.0 };
                    peak = peak.max(d.abs());
                }
                self.status.note_peak(track, peak);
            }
            None if t.rec.is_some() => block.fill(0.0),
            None => return,
        }
        if let Some(r) = t.rec {
            self.record(track, r, n);
        }
        if src.is_some() {
            // Recording took the dry signal; now the block becomes the mix.
            let peak = self.strips[track].mix(&mut self.block, &mut self.buses, n);
            note(&self.status.post_peaks[track], peak);
            self.status
                .note_gate(track, self.strips[track].gate_closed());
        }
    }

    /// Records `self.block[..n]` for a track being recorded.
    fn record(&mut self, track: usize, mut r: Rec, n: usize) {
        let skip = r.skip.min(n as u64) as usize;
        r.skip -= skip as u64;
        let mut take = n - skip;
        if let Some(total) = r.total {
            take = take.min((total - r.written) as usize);
        }
        self.push(track, &mut r, skip, take);
        r.written += take as u64;
        self.tracks[track].rec = Some(r);
        if r.total == Some(r.written) {
            self.finish(track, r);
        }
    }

    /// Queues `self.block[from..from + n]` for the writer, or a gap if it has no room.
    fn push(&mut self, track: usize, r: &mut Rec, from: usize, n: usize) {
        let ring = &mut self.rings[track];
        while r.gap > 0 {
            let g = r.gap.min(GAP_MAX as u64);
            if ring.push(gap_marker(g as u32)).is_err() {
                break;
            }
            r.gap -= g;
        }
        if n == 0 {
            return;
        }
        if r.gap == 0
            && let Ok(mut chunk) = ring.write_chunk(n)
        {
            let (a, b) = chunk.as_mut_slices();
            let src = &self.block[from..from + n];
            a.copy_from_slice(&src[..a.len()]);
            b.copy_from_slice(&src[a.len()..]);
            chunk.commit_all();
        } else {
            r.gap += n as u64;
            self.status.dropped.fetch_add(n as u64, Relaxed);
        }
    }

    fn finish(&mut self, track: usize, mut r: Rec) {
        // A pending gap must reach the writer before the end does.
        if r.gap > 0 {
            self.push(track, &mut r, 0, 0);
            if r.gap > 0 {
                self.tracks[track].rec = Some(r);
                return;
            }
        }
        let end = Msg::End {
            track,
            frames: r.written,
        };
        if self.msgs.push(end).is_ok() {
            self.tracks[track].rec = None;
        } else {
            self.tracks[track].rec = Some(r);
        }
    }
}
