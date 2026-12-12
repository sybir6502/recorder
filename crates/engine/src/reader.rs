//! Reader thread: streams the tracks' recordings (clips) from disk to the audio thread
//! while the transport plays.
//!
//! Every played track gets one sample queue that runs in step with the timeline: silence
//! before its clip starts and after it ends. A seek (play, locate) is a handshake, so
//! no stale samples are ever played: the engine sends a new generation and the position;
//! the reader opens the clips, publishes which tracks play and acknowledges; the engine
//! empties the queues and confirms; only then does the reader fill them from the new
//! position.

use std::fs::File;
use std::io::BufReader;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Acquire, Ordering::Release};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::{CROSSFADE, Clip, PlayShared, Seek, Segment, TRACKS, segment_gain};

/// Samples read per track at a time.
const CHUNK: usize = 4096;

type Wav = hound::WavReader<BufReader<File>>;

/// One segment being played: its file and the frame the file is positioned at.
struct Part {
    seg: Segment,
    wav: Wav,
    frames: u64,
    next: u64,
}

impl Part {
    fn open(seg: &Segment) -> Option<Part> {
        let wav = hound::WavReader::open(&seg.path).ok()?;
        let spec = wav.spec();
        if spec.channels != 1 || spec.sample_format != hound::SampleFormat::Float {
            return None;
        }
        Some(Part {
            frames: wav.duration() as u64,
            seg: seg.clone(),
            wav,
            next: 0,
        })
    }

    /// Adds this segment's sound for timeline frames `at..at + out.len()` to `out`.
    fn add(&mut self, at: u64, out: &mut [f32]) {
        let s = &self.seg;
        // Where it is heard (with the crossfades) and where the file has sound.
        let lo = (s.from as i64 - HALF).max(s.start).max(at as i64);
        let hi = self.end().min(at as i64 + out.len() as i64);
        if lo >= hi {
            return;
        }
        let frame = (lo - s.start) as u64;
        let (lo, hi) = (lo as u64, hi as u64);
        if frame != self.next {
            if self.wav.seek(frame as u32).is_err() {
                return;
            }
            self.next = frame;
        }
        let (from, to) = (s.from, s.to);
        let want = (hi - lo) as usize;
        let mut pos = lo;
        // `take` before reading: a sample pulled from the file must not be lost.
        for v in self.wav.samples::<f32>().take(want) {
            let v = v.ok().filter(|v| v.is_finite()).unwrap_or(0.0);
            out[(pos - at) as usize] += v * segment_gain(pos, from, to);
            pos += 1;
        }
        self.next = frame + (pos - lo);
    }
}

impl Part {
    /// Timeline frame after its last sound (the fade out, or the file's end).
    fn end(&self) -> i64 {
        let to = i64::try_from(self.seg.to).unwrap_or(i64::MAX);
        to.saturating_add(HALF)
            .min(self.seg.start + self.frames as i64)
    }
}

/// Half the crossfade, frames.
const HALF: i64 = (CROSSFADE / 2) as i64;

/// One played track: its segments, read in step with the timeline.
struct Source {
    parts: Vec<Part>,
    pos: u64,
}

impl Source {
    /// Opens `clip` for playback from timeline position `pos`; `None` if nothing of it
    /// can be played (missing or unreadable files).
    fn open(clip: &Clip, pos: u64) -> Option<Source> {
        let parts: Vec<Part> = clip.segments.iter().filter_map(Part::open).collect();
        (!parts.is_empty()).then_some(Source { parts, pos })
    }

    fn read(&mut self, out: &mut [f32]) {
        out.fill(0.0);
        let pos = self.pos as i64;
        // Parts already played are closed.
        self.parts.retain(|p| p.end() > pos);
        for p in self.parts.iter_mut() {
            p.add(self.pos, out);
        }
        self.pos += out.len() as u64;
    }
}

/// Peak levels of a mono float WAV file for drawing: the largest magnitude of every
/// `step` samples. Reads the whole file; call it outside the audio thread.
pub fn read_peaks(path: &std::path::Path, step: usize) -> std::io::Result<Vec<f32>> {
    let mut wav = hound::WavReader::open(path).map_err(std::io::Error::other)?;
    let step = step.max(1);
    let mut out = Vec::with_capacity(wav.duration() as usize / step + 1);
    let mut peak = 0.0f32;
    for (k, v) in wav.samples::<f32>().enumerate() {
        let v = v.ok().filter(|v| v.is_finite()).unwrap_or(0.0);
        peak = peak.max(v.abs());
        if (k + 1).is_multiple_of(step) {
            out.push(peak);
            peak = 0.0;
        }
    }
    if !(wav.duration() as usize).is_multiple_of(step) {
        out.push(peak);
    }
    Ok(out)
}

/// The disk side of playback; run it in its own thread with [`Reader::spawn`].
pub struct Reader {
    shared: Arc<PlayShared>,
    seeks: rtrb::Consumer<Seek>,
    rings: Vec<rtrb::Producer<f32>>,
    sources: Vec<Option<Source>>,
}

impl Reader {
    pub(crate) fn new(
        shared: Arc<PlayShared>,
        seeks: rtrb::Consumer<Seek>,
        rings: Vec<rtrb::Producer<f32>>,
    ) -> Reader {
        Reader {
            shared,
            seeks,
            rings,
            sources: (0..TRACKS).map(|_| None).collect(),
        }
    }

    pub fn spawn(self, stop: Arc<AtomicBool>) -> std::io::Result<JoinHandle<()>> {
        thread::Builder::new()
            .name("engine-reader".into())
            .spawn(move || self.run(&stop))
    }

    fn run(mut self, stop: &AtomicBool) {
        let mut buf = vec![0.0f32; CHUNK];
        while !stop.load(Acquire) {
            let mut latest = None;
            while let Ok(s) = self.seeks.pop() {
                latest = Some(s);
            }
            if let Some(seek) = latest {
                self.seek(seek, stop);
                continue;
            }
            if !self.fill(&mut buf) {
                thread::sleep(Duration::from_millis(2));
            }
        }
    }

    fn seek(&mut self, seek: Seek, stop: &AtomicBool) {
        self.sources.iter_mut().for_each(|s| *s = None);
        let mut mask = 0u32;
        if let Some(pos) = seek.pos {
            let clips = self.shared.clips();
            for (t, clip) in clips.iter().enumerate() {
                self.sources[t] = clip.as_ref().and_then(|c| Source::open(c, pos));
                if self.sources[t].is_some() {
                    mask |= 1 << t;
                }
            }
        }
        self.shared.mask.store(mask, Release);
        self.shared.seek_ack.store(seek.generation, Release);
        if seek.pos.is_none() {
            return; // stopped: nothing to fill
        }
        // The engine empties the queues before we may fill them again.
        while self.shared.drained.load(Acquire) != seek.generation {
            if stop.load(Acquire) || !self.seeks.is_empty() {
                self.sources.iter_mut().for_each(|s| *s = None);
                return;
            }
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// Tops up the queues; `false` if there was nothing to do.
    fn fill(&mut self, buf: &mut [f32]) -> bool {
        let mut did = false;
        for (source, ring) in self.sources.iter_mut().zip(self.rings.iter_mut()) {
            let Some(source) = source.as_mut() else {
                continue;
            };
            while ring.slots() >= buf.len() {
                source.read(buf);
                if let Ok(mut chunk) = ring.write_chunk(buf.len()) {
                    let (a, b) = chunk.as_mut_slices();
                    a.copy_from_slice(&buf[..a.len()]);
                    b.copy_from_slice(&buf[a.len()..]);
                    chunk.commit_all();
                }
                did = true;
            }
        }
        did
    }
}
