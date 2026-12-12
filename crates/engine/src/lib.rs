//! Recorder engine: tracks, transport, monitor mix and recording to WAV files. No JACK and
//! no UI: the host calls [`Engine::process`] from its audio callback, runs the [`Writer`]
//! thread, and drives both through a [`Control`] (commands in, [`Status`] out).
//!
//! Recording is aligned for input latency: a frame captured at engine time `t` on an input
//! with latency `L` belongs to the timeline at `t - L`, so a take's files start exactly at
//! the moment recording started.

mod engine;
mod writer;

#[cfg(test)]
mod tests;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};

pub use engine::Engine;
pub use writer::{Writer, take_dir, track_file};

/// Number of tracks.
pub const TRACKS: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    /// Track `track` takes its signal from input `input` (`None`: no source).
    Assign {
        track: usize,
        input: Option<usize>,
    },
    /// Armed tracks with a source are recorded when recording starts.
    Arm {
        track: usize,
        armed: bool,
    },
    /// Capture latency of an input, frames: what it delivers at time `t` was played at
    /// `t - frames`.
    Latency {
        input: usize,
        frames: u32,
    },
    /// Starts a new take (ignored while recording or while the last take is finishing).
    Record,
    Stop,
}

#[derive(Clone, Debug)]
pub struct Config {
    pub sample_rate: u32,
    /// Number of input slots the host passes to `process`.
    pub inputs: usize,
    /// Takes go to `dir/take-NNN/track-NN.wav`.
    pub dir: PathBuf,
    /// Per-track buffer between the audio thread and the writer, frames.
    pub buffer_frames: usize,
}

impl Config {
    pub fn new(sample_rate: u32, inputs: usize, dir: PathBuf) -> Config {
        Config {
            sample_rate,
            inputs,
            dir,
            // Two seconds: disk writes may stall for a while.
            buffer_frames: 2 * sample_rate as usize,
        }
    }
}

/// State the engine and the writer publish for the UI. Lock-free.
#[derive(Default)]
pub struct Status {
    pub recording: AtomicBool,
    /// Number of the current (or last) take, 0 = none yet.
    pub take: AtomicU32,
    /// Frames since the current take started.
    pub position: AtomicU64,
    /// Recorded frames lost because the writer fell behind (written as silence).
    pub dropped: AtomicU64,
    /// Files the writer could not create or write.
    pub write_errors: AtomicU64,
    /// Takes whose files are all complete.
    pub takes_written: AtomicU32,
    peaks: [AtomicU32; TRACKS],
}

impl Status {
    /// Peak level of a track's source since the last call.
    pub fn take_peak(&self, track: usize) -> f32 {
        f32::from_bits(self.peaks[track].swap(0, Relaxed))
    }

    fn note_peak(&self, track: usize, peak: f32) {
        // Non-negative floats order like their bit patterns.
        self.peaks[track].fetch_max(peak.to_bits(), Relaxed);
    }
}

/// The UI's end: sends commands, reads the status.
pub struct Control {
    commands: rtrb::Producer<Command>,
    pub status: Arc<Status>,
}

impl Control {
    /// Queues a command for the next audio block. `false` if the queue is full.
    pub fn send(&mut self, c: Command) -> bool {
        self.commands.push(c).is_ok()
    }
}

/// A message from the audio thread to the writer.
#[derive(Clone, Copy, Debug)]
enum Msg {
    /// A take starts; `tracks` is a bit mask of the recorded tracks.
    Start { take: u32, tracks: u32 },
    /// A track's part of the take is complete after `frames` frames.
    End { track: usize, frames: u64 },
}

/// Creates the engine (for the audio thread), its control (for the UI) and the writer
/// (for its own thread).
pub fn new(cfg: Config) -> (Engine, Control, Writer) {
    let status = Arc::new(Status::default());
    let (cp, cc) = rtrb::RingBuffer::new(256);
    let (mp, mc) = rtrb::RingBuffer::new(256);
    let (producers, consumers): (Vec<_>, Vec<_>) = (0..TRACKS)
        .map(|_| rtrb::RingBuffer::new(cfg.buffer_frames.max(1)))
        .unzip();
    (
        Engine::new(&cfg, cc, mp, producers, status.clone()),
        Control {
            commands: cp,
            status: status.clone(),
        },
        Writer::new(&cfg, mc, consumers, status),
    )
}

/// Silence of `n` frames in a track's sample queue, in order with the samples (inputs are
/// sanitised, so a NaN is never audio).
const GAP_MAX: u32 = (1 << 22) - 1;

fn gap_marker(n: u32) -> f32 {
    f32::from_bits(0x7FC0_0000 | n.min(GAP_MAX))
}

fn gap_len(x: f32) -> Option<u32> {
    x.is_nan().then(|| x.to_bits() & GAP_MAX)
}
