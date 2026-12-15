//! Audio-thread side: commands, mixer, meters and feeding the writer.

use std::sync::Arc;
use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};

use crate::mix::{Buses, FX_BUSES, FxSet, MONITORS, MasterState, ReturnState, StripState};
use crate::{Command, Config, GAP_MAX, Msg, Status, TRACKS, gap_marker, note};
use crate::{PlayShared, ReverbUnit, Seek, Swap, segment_gain};

/// Longest piece of a host block processed at once.
const CHUNK: usize = 8192;
/// Playback queued per track before the transport moves, seconds.
const PREFILL_S: f32 = 0.25;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Transport {
    Stopped,
    /// Waiting for the reader: first its acknowledgement of the seek, then enough
    /// samples. `record`: a take starts once playback runs.
    Cueing {
        record: bool,
        acked: bool,
    },
    Playing,
}

/// The audio thread's end of playback (see [`crate::Reader`]).
pub(crate) struct Playback {
    shared: Arc<PlayShared>,
    seeks: rtrb::Producer<Seek>,
    rings: Vec<rtrb::Consumer<f32>>,
    generation: u32,
    /// A seek that did not fit in the queue yet.
    pending: Option<Seek>,
    /// Tracks the reader plays (bit per track).
    mask: u32,
    state: Transport,
}

impl Playback {
    pub fn new(
        shared: Arc<PlayShared>,
        seeks: rtrb::Producer<Seek>,
        rings: Vec<rtrb::Consumer<f32>>,
    ) -> Playback {
        Playback {
            shared,
            seeks,
            rings,
            generation: 0,
            pending: None,
            mask: 0,
            state: Transport::Stopped,
        }
    }

    fn request(&mut self, pos: Option<u64>) {
        self.generation = self.generation.wrapping_add(1);
        self.pending = Some(Seek {
            generation: self.generation,
            pos,
        });
        self.flush();
    }

    fn flush(&mut self) {
        if let Some(s) = self.pending
            && self.seeks.push(s).is_ok()
        {
            self.pending = None;
        }
    }

    fn plays(&self, track: usize) -> bool {
        self.state == Transport::Playing && self.mask & (1 << track) != 0
    }

    /// Reads a track's next samples into `out`; returns how many were missing.
    fn read(&mut self, track: usize, out: &mut [f32]) -> usize {
        let ring = &mut self.rings[track];
        let n = ring.slots().min(out.len());
        if let Ok(chunk) = ring.read_chunk(n) {
            let (a, b) = chunk.as_slices();
            out[..a.len()].copy_from_slice(a);
            out[a.len()..n].copy_from_slice(b);
            chunk.commit_all();
        }
        out[n..].fill(0.0);
        out.len() - n
    }

    /// Drops a track's next `n` samples (it plays its input instead).
    fn skip(&mut self, track: usize, n: usize) {
        let ring = &mut self.rings[track];
        let n = ring.slots().min(n);
        if let Ok(chunk) = ring.read_chunk(n) {
            chunk.commit_all();
        }
    }
}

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
    /// A track's recording, for armed tracks in a punch-in.
    clip_block: Vec<f32>,
    punch: Option<(u64, u64)>,
    strips: Vec<StripState>,
    master: MasterState,
    buses: Buses,
    /// Limiters of the monitor mixes.
    monitor_limiters: Vec<dsp::Limiter>,
    /// Effects of the main mix (0) and of the monitor mixes (1).
    fx: Vec<FxSet>,
    returns: Vec<ReturnState>,
    /// New reverbs from the UI, and old ones going back to be dropped there.
    reverbs: rtrb::Consumer<Swap>,
    trash: rtrb::Producer<Box<ReverbUnit>>,
    play: Playback,
    /// Transport position, frames on the timeline.
    position: u64,
    /// The host's stream clock at the start of the next block.
    stream_clock: u64,
    prefill: usize,
}

impl Engine {
    pub(crate) fn new(
        cfg: &Config,
        commands: rtrb::Consumer<Command>,
        msgs: rtrb::Producer<Msg>,
        rings: Vec<rtrb::Producer<f32>>,
        status: Arc<Status>,
        (reverbs, trash): (rtrb::Consumer<Swap>, rtrb::Producer<Box<ReverbUnit>>),
        play: Playback,
    ) -> Engine {
        status.take.store(cfg.first_take.max(1) - 1, Relaxed);
        Engine {
            commands,
            msgs,
            rings,
            status,
            tracks: [Track::default(); TRACKS],
            latency: vec![0; cfg.inputs],
            clock: 0,
            recording: false,
            take: cfg.first_take.max(1) - 1,
            take_start: 0,
            block: vec![0.0; CHUNK],
            clip_block: vec![0.0; CHUNK],
            punch: None,
            strips: (0..TRACKS)
                .map(|_| StripState::new(cfg.sample_rate))
                .collect(),
            master: MasterState::new(cfg.sample_rate),
            buses: Buses::new(CHUNK),
            monitor_limiters: (0..MONITORS)
                .map(|_| dsp::Limiter::new(cfg.sample_rate))
                .collect(),
            fx: (0..2).map(|_| FxSet::new(cfg.sample_rate)).collect(),
            returns: (0..FX_BUSES)
                .map(|_| ReturnState::new(cfg.sample_rate))
                .collect(),
            reverbs,
            trash,
            play,
            position: 0,
            stream_clock: 0,
            prefill: (PREFILL_S * cfg.sample_rate as f32) as usize,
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
            Command::Record => match self.play.state {
                _ if !self.can_start_take() => {}
                Transport::Playing => self.start_take(),
                Transport::Stopped => self.cue(true),
                Transport::Cueing { acked, .. } => {
                    self.play.state = Transport::Cueing {
                        record: true,
                        acked,
                    }
                }
            },
            Command::Play if self.play.state == Transport::Stopped => self.cue(false),
            Command::Stop => {
                self.stop_take();
                if self.play.state != Transport::Stopped {
                    self.play.request(None);
                    self.play.state = Transport::Stopped;
                    self.status.playing.store(false, Relaxed);
                }
            }
            Command::Locate(pos) => {
                self.stop_take();
                self.position = pos;
                self.status.timeline.store(pos, Relaxed);
                if self.play.state != Transport::Stopped {
                    self.status.playing.store(false, Relaxed);
                    self.cue(false);
                }
            }
            Command::Punch(p) => self.punch = p.filter(|(from, to)| from < to),
            Command::NextTake(n) if self.can_start_take() => {
                self.take = n.max(1) - 1;
                self.status.take.store(self.take, Relaxed);
            }
            Command::Strip { track, strip } if track < TRACKS => {
                self.strips[track].set(&strip);
                let soloing = self.strips.iter().any(|s| s.settings.solo);
                for s in self.strips.iter_mut() {
                    s.audible(soloing);
                }
            }
            Command::Master(m) => self.master.set(&m),
            Command::Sends {
                monitor,
                gains,
                returns,
            } if monitor < MONITORS => {
                for (s, g) in self.strips.iter_mut().zip(gains) {
                    s.set_send(monitor, g);
                }
                for (r, g) in self.returns.iter_mut().zip(returns) {
                    r.set_send(monitor, g);
                }
            }
            Command::Return { bus, ret } if bus < FX_BUSES => self.returns[bus].set(&ret),
            Command::Delay(d) => {
                for set in self.fx.iter_mut() {
                    set.delay.set(&d);
                }
            }
            _ => {}
        }
    }

    fn can_start_take(&self) -> bool {
        !self.recording && self.tracks.iter().all(|t| t.rec.is_none())
    }

    /// Starts playback from the current position (once the reader is ready).
    fn cue(&mut self, record: bool) {
        self.play.request(Some(self.position));
        if !self.play.shared.has_clips.load(Relaxed) {
            // Nothing to play: no need to wait for the reader.
            self.play.mask = 0;
            self.start_playing(record);
            return;
        }
        self.play.state = Transport::Cueing {
            record,
            acked: false,
        };
    }

    fn start_playing(&mut self, record: bool) {
        self.play.state = Transport::Playing;
        self.status.playing.store(true, Relaxed);
        if record {
            self.start_take();
        }
    }

    /// Advances cueing: takes the reader's acknowledgement, empties the queues of stale
    /// samples, and starts playing once every played track has enough queued.
    fn advance_cue(&mut self) {
        self.play.flush();
        let Transport::Cueing { record, acked } = self.play.state else {
            return;
        };
        let shared = self.play.shared.clone();
        if !acked {
            if self.play.pending.is_some() || shared.seek_ack.load(Acquire) != self.play.generation
            {
                return;
            }
            for ring in self.play.rings.iter_mut() {
                if let Ok(chunk) = ring.read_chunk(ring.slots()) {
                    chunk.commit_all();
                }
            }
            self.play.mask = shared.mask.load(Acquire);
            shared.drained.store(self.play.generation, Release);
            self.play.state = Transport::Cueing {
                record,
                acked: true,
            };
            return;
        }
        let ready = self.play.rings.iter().enumerate().all(|(t, ring)| {
            self.play.mask & (1 << t) == 0
                || ring.slots() >= self.prefill.min(ring.buffer().capacity())
        });
        if ready {
            self.start_playing(record);
        }
    }

    fn start_take(&mut self) {
        if !self.can_start_take() {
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
        self.status.take_start.store(self.position, Relaxed);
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

    /// The host's stream clock (the frame its monitor mixes are sent with) at the start
    /// of the next block; call before each block to publish [`Status::sync_offset`].
    pub fn set_stream_clock(&mut self, clock: u64) {
        self.stream_clock = clock;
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
        self.take_reverbs();
        self.advance_cue();
        if self.play.state == Transport::Playing {
            // The output limiters delay the mixes, so timeline frame `p` leaves at
            // stream frame `p + offset`.
            let latency = self.output_latency() as u64;
            let offset = self
                .stream_clock
                .wrapping_add(latency)
                .wrapping_sub(self.position);
            self.status.sync_offset.store(offset, Relaxed);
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
            let mon = !monitors.is_empty();
            for track in 0..TRACKS {
                self.track_block(track, inputs, done, n, mon);
            }
            self.fx_block(n, mon);
            self.master_block(outs, done, n);
            self.monitor_block(monitors, done, n);
            done += n;
        }
        self.clock += frames as u64;
        if self.play.state == Transport::Playing {
            self.position += frames as u64;
            self.status.timeline.store(self.position, Relaxed);
        }
        if self.recording {
            self.status
                .position
                .store(self.clock - self.take_start, Relaxed);
        }
    }

    /// Swaps in new reverbs and sends finished ones back to the UI thread.
    fn take_reverbs(&mut self) {
        while let Ok(Swap { set, unit }) = self.reverbs.pop() {
            if let Some(old) = self.fx.get_mut(set).and_then(|f| f.swap_reverb(unit)) {
                self.discard(old);
            }
        }
        for i in 0..self.fx.len() {
            if let Some(old) = self.fx[i].reverb.finished() {
                self.discard(old);
            }
        }
    }

    fn discard(&mut self, unit: Box<ReverbUnit>) {
        if let Err(rtrb::PushError::Full(unit)) = self.trash.push(unit) {
            // Freeing here would block; a leak of one reverb is the lesser evil.
            std::mem::forget(unit);
        }
    }

    /// Runs the effects and adds their returns to the master and the monitor mixes.
    fn fx_block(&mut self, n: usize, monitors: bool) {
        self.fx[0].process(&mut self.buses.fx_main, n);
        if monitors {
            self.fx[1].process(&mut self.buses.fx_mon, n);
        }
        for (b, ret) in self.returns.iter_mut().enumerate() {
            let peak = ret.mix(b, &mut self.buses, n, monitors);
            note(&self.status.return_peaks[b], peak);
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

    fn track_block(&mut self, track: usize, inputs: &[&[f32]], at: usize, n: usize, mon: bool) {
        let t = self.tracks[track];
        // While playing, a track with a clip plays it, like a tape machine: an armed one
        // hears its input only while it is recorded (its clip's samples are then dropped
        // to stay in step; in a punch-in it still hears its clip around the range).
        let clip = self.play.plays(track);
        let live = t.armed && self.recording;
        let punch = self.punch.filter(|_| clip && live);
        if clip && live {
            match punch {
                Some(_) => {
                    let missing = self.play.read(track, &mut self.clip_block[..n]);
                    self.status
                        .play_underruns
                        .fetch_add(missing as u64, Relaxed);
                }
                None => self.play.skip(track, n),
            }
        }
        let from_clip = clip && !live;
        let src = t
            .input
            .and_then(|i| inputs.get(i))
            .and_then(|x| x.get(at..at + n));
        let block = &mut self.block[..n];
        if from_clip {
            let missing = self.play.read(track, block);
            if missing > 0 {
                self.status
                    .play_underruns
                    .fetch_add(missing as u64, Relaxed);
            }
        } else if let Some(x) = src {
            for (d, &s) in block.iter_mut().zip(x) {
                *d = if s.is_finite() { s } else { 0.0 };
            }
        } else if t.rec.is_some() {
            block.fill(0.0);
        } else {
            return;
        }
        let audible = from_clip || src.is_some();
        if audible {
            let peak = block.iter().fold(0.0f32, |a, &b| a.max(b.abs()));
            self.status.note_peak(track, peak);
        }
        if let Some(r) = t.rec {
            self.record(track, r, n);
        }
        if let Some((from, to)) = punch
            && src.is_some()
        {
            let at = self.position + at as u64;
            let clip = &self.clip_block[..n];
            for (i, (d, &c)) in self.block[..n].iter_mut().zip(clip).enumerate() {
                let pos = at + i as u64;
                let live = segment_gain(pos, from, to);
                let below = segment_gain(pos, 0, from) + segment_gain(pos, to, u64::MAX);
                *d = *d * live + c * below;
            }
        }
        if audible {
            // Recording took the dry signal; now the block becomes the mix.
            let peak = self.strips[track].mix(&mut self.block, &mut self.buses, n, mon);
            note(&self.status.post_peaks[track], peak);
            self.status
                .note_gate(track, self.strips[track].gate_closed());
            note(
                &self.status.comp_reductions[track],
                self.strips[track].reduction,
            );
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
