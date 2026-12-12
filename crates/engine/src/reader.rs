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

use crate::{Clip, PlayShared, Seek, TRACKS};

/// Samples read per track at a time.
const CHUNK: usize = 4096;

type Wav = hound::WavReader<BufReader<File>>;

/// One played track: silence until its clip starts, then the file, then silence.
struct Source {
    silence: u64,
    wav: Option<Wav>,
}

impl Source {
    /// Opens `clip` for playback from timeline position `pos`; `None` if it cannot be
    /// played (missing or unreadable file).
    fn open(clip: &Clip, pos: u64) -> Option<Source> {
        let mut wav = hound::WavReader::open(&clip.path).ok()?;
        let spec = wav.spec();
        if spec.channels != 1 || spec.sample_format != hound::SampleFormat::Float {
            return None;
        }
        let silence = clip.start.saturating_sub(pos);
        let offset = pos.saturating_sub(clip.start);
        let wav = if offset < wav.duration() as u64 {
            wav.seek(offset as u32).ok()?;
            Some(wav)
        } else {
            None
        };
        Some(Source { silence, wav })
    }

    fn read(&mut self, out: &mut [f32]) {
        let mut k = 0;
        while k < out.len() && self.silence > 0 {
            out[k] = 0.0;
            k += 1;
            self.silence -= 1;
        }
        if let Some(wav) = self.wav.as_mut() {
            // `take` before reading: a sample pulled from the file must not be lost.
            let want = out.len() - k;
            for s in wav.samples::<f32>().take(want) {
                out[k] = s.ok().filter(|v| v.is_finite()).unwrap_or(0.0);
                k += 1;
            }
            if k < out.len() {
                self.wav = None; // the end of the file
            }
        }
        out[k..].fill(0.0);
    }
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
