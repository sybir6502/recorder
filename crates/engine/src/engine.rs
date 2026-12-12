//! Audio-thread side: commands, monitor mix, meters and feeding the writer.

use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;

use crate::{Command, Config, GAP_MAX, Msg, Status, TRACKS, gap_marker};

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
            block: vec![0.0; 8192],
        }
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

    /// Mixes all tracks with a source into every output (`outs[k][..frames]`), updates the
    /// meters and records armed tracks. `inputs[i]` is input slot `i`; missing slots are
    /// silent. Audio-thread safe: no allocation, locks or I/O.
    pub fn process(&mut self, inputs: &[&[f32]], outs: &mut [&mut [f32]], frames: usize) {
        while let Ok(c) = self.commands.pop() {
            self.apply(c);
        }
        for o in outs.iter_mut() {
            o[..frames].fill(0.0);
        }
        // Long host blocks are handled in pieces of the scratch size.
        let mut done = 0;
        while done < frames {
            let n = (frames - done).min(self.block.len());
            for track in 0..TRACKS {
                self.track_block(track, inputs, outs, done, n);
            }
            done += n;
        }
        self.clock += frames as u64;
        if self.recording {
            self.status
                .position
                .store(self.clock - self.take_start, Relaxed);
        }
    }

    fn track_block(
        &mut self,
        track: usize,
        inputs: &[&[f32]],
        outs: &mut [&mut [f32]],
        at: usize,
        n: usize,
    ) {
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
                for o in outs.iter_mut() {
                    for (y, &s) in o[at..at + n].iter_mut().zip(block.iter()) {
                        *y += s;
                    }
                }
            }
            None if t.rec.is_some() => block.fill(0.0),
            None => return,
        }
        let Some(mut r) = t.rec else {
            return;
        };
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
