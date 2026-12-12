//! Writer thread: turns the audio thread's sample queues into WAV files (32-bit float,
//! one per track and take). The header is refreshed every second, so a crash loses at
//! most that much of a take.

use std::collections::VecDeque;
use std::fs::File;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::{Config, Msg, Status, TRACKS, gap_len};

type Wav = hound::WavWriter<BufWriter<File>>;

/// One track's file of one take.
struct Part {
    take: u32,
    wav: Option<Wav>,
    written: u64,
    /// Frames the audio thread sent for this part, once it ended.
    total: Option<u64>,
}

pub struct Writer {
    dir: PathBuf,
    sample_rate: u32,
    msgs: rtrb::Consumer<Msg>,
    rings: Vec<rtrb::Consumer<f32>>,
    status: Arc<Status>,
    /// Per track: parts in the order their samples arrive.
    parts: Vec<VecDeque<Part>>,
    /// Takes still being written, with the tracks not finished yet.
    takes: Vec<(u32, u32)>,
}

impl Writer {
    pub(crate) fn new(
        cfg: &Config,
        msgs: rtrb::Consumer<Msg>,
        rings: Vec<rtrb::Consumer<f32>>,
        status: Arc<Status>,
    ) -> Writer {
        Writer {
            dir: cfg.dir.clone(),
            sample_rate: cfg.sample_rate,
            msgs,
            rings,
            status,
            parts: (0..TRACKS).map(|_| VecDeque::new()).collect(),
            takes: Vec::new(),
        }
    }

    pub fn spawn(self, stop: Arc<AtomicBool>) -> std::io::Result<JoinHandle<()>> {
        thread::Builder::new()
            .name("engine-writer".into())
            .spawn(move || self.run(&stop))
    }

    /// Writes until `stop` is set and everything queued so far is on disk.
    pub fn run(mut self, stop: &AtomicBool) {
        let mut last_flush = Instant::now();
        loop {
            let stopping = stop.load(Relaxed);
            let busy = self.step();
            if last_flush.elapsed() >= Duration::from_secs(1) {
                last_flush = Instant::now();
                self.flush();
            }
            if stopping && !busy {
                break;
            }
            if !busy {
                thread::sleep(Duration::from_millis(10));
            }
        }
        // Whatever never ended (the host stopped mid-take) is closed as it is.
        for track in 0..TRACKS {
            while let Some(p) = self.parts[track].pop_front() {
                self.close(track, p);
            }
        }
    }

    /// Handles queued messages and samples; `true` if there was anything to do.
    fn step(&mut self) -> bool {
        let mut busy = false;
        while let Ok(m) = self.msgs.pop() {
            busy = true;
            match m {
                Msg::Start { take, tracks } => {
                    if tracks != 0 {
                        self.takes.push((take, tracks));
                    }
                    for track in (0..TRACKS).filter(|t| tracks & (1 << t) != 0) {
                        let wav = self.create(take, track);
                        self.parts[track].push_back(Part {
                            take,
                            wav,
                            written: 0,
                            total: None,
                        });
                    }
                }
                Msg::End { track, frames } => {
                    if let Some(p) = self.parts[track].iter_mut().find(|p| p.total.is_none()) {
                        p.total = Some(frames);
                    }
                }
            }
        }
        for track in 0..TRACKS {
            busy |= self.drain(track);
        }
        busy
    }

    /// Moves a track's queued samples into its current part; closes parts that are done.
    fn drain(&mut self, track: usize) -> bool {
        let mut busy = false;
        loop {
            let Some(part) = self.parts[track].front_mut() else {
                // Samples without a part (cannot happen: Start comes first) are dropped.
                let n = self.rings[track].slots();
                if let Ok(c) = self.rings[track].read_chunk(n) {
                    c.commit_all();
                }
                return busy || n > 0;
            };
            if part.total == Some(part.written) {
                let p = self.parts[track].pop_front().expect("front exists");
                self.close(track, p);
                busy = true;
                continue;
            }
            let ring = &mut self.rings[track];
            let mut want = ring.slots();
            if want == 0 {
                return busy;
            }
            if let Some(total) = part.total {
                // Never past this part's end: the next take's samples may follow.
                want = want.min((total - part.written) as usize);
            }
            let Ok(chunk) = ring.read_chunk(want) else {
                return busy;
            };
            busy = true;
            let (a, b) = chunk.as_slices();
            let mut frames = 0u64;
            let mut failed = false;
            for &x in a.iter().chain(b) {
                let (value, n) = match gap_len(x) {
                    Some(n) => (0.0, n as u64),
                    None => (x, 1),
                };
                if let Some(w) = part.wav.as_mut() {
                    for _ in 0..n {
                        failed |= w.write_sample(value).is_err();
                    }
                }
                frames += n;
            }
            chunk.commit_all();
            part.written += frames;
            if failed {
                part.wav = None;
                self.status.write_errors.fetch_add(1, Relaxed);
            }
        }
    }

    fn create(&self, take: u32, track: usize) -> Option<Wav> {
        let dir = take_dir(&self.dir, take);
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: self.sample_rate,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        let wav = std::fs::create_dir_all(&dir)
            .ok()
            .and_then(|_| hound::WavWriter::create(track_file(&dir, track), spec).ok());
        if wav.is_none() {
            self.status.write_errors.fetch_add(1, Relaxed);
        }
        wav
    }

    fn close(&mut self, track: usize, part: Part) {
        if let Some(w) = part.wav
            && w.finalize().is_err()
        {
            self.status.write_errors.fetch_add(1, Relaxed);
        }
        if let Some(i) = self.takes.iter().position(|&(t, _)| t == part.take) {
            self.takes[i].1 &= !(1 << track);
            if self.takes[i].1 == 0 {
                self.takes.remove(i);
                self.status.last_take_written.fetch_max(part.take, Relaxed);
                self.status.takes_written.fetch_add(1, Relaxed);
            }
        }
    }

    fn flush(&mut self) {
        for part in self.parts.iter_mut().flat_map(|q| q.iter_mut()) {
            if let Some(w) = part.wav.as_mut()
                && w.flush().is_err()
            {
                part.wav = None;
                self.status.write_errors.fetch_add(1, Relaxed);
            }
        }
    }
}

/// Directory of a take's files.
pub fn take_dir(dir: &Path, take: u32) -> PathBuf {
    dir.join(format!("take-{take:03}"))
}

/// File of one track (0-based) in a take directory.
pub fn track_file(take_dir: &Path, track: usize) -> PathBuf {
    take_dir.join(format!("track-{:02}.wav", track + 1))
}
