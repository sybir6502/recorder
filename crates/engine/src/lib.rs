//! Recorder engine: tracks, transport, mixer and recording to WAV files. No JACK and
//! no UI: the host calls [`Engine::process`] from its audio callback, runs the [`Writer`]
//! thread, and drives both through a [`Control`] (commands in, [`Status`] out).
//!
//! Recording is aligned for input latency: a frame captured at engine time `t` on an input
//! with latency `L` belongs to the timeline at `t - L`, so a take's files start exactly at
//! the moment recording started.
//!
//! The mixer ([`Strip`] per track, [`Master`]) works on the live signal only: takes are
//! recorded dry, before trim, noise gate, compressor, equaliser and fader. Two effect buses (reverb,
//! delay) take sends from the tracks; see [`Effects`]. Enable the `serde` feature to store
//! mixer settings.

mod engine;
mod mix;
mod reader;
mod writer;

#[cfg(test)]
mod tests;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

pub use dsp;
pub use engine::Engine;
pub use mix::{
    DELAY, Effects, FADER_MAX_DB, FADER_MIN_DB, FX_BUSES, MAX_SEND, MONITORS, Master, REVERB,
    Return, Strip, TRIM_MAX_DB, fader_gain,
};

use dsp::{ReverbSettings, ReverbUnit};
pub use reader::{Reader, read_peaks};
pub use writer::{Writer, take_dir, track_file};

/// Number of tracks.
pub const TRACKS: usize = 16;
// Per-track flags are bits of a `u32`.
const _: () = assert!(TRACKS <= 32);

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Command {
    /// Track `track` takes its signal from input `input` (`None`: no source).
    Assign { track: usize, input: Option<usize> },
    /// Armed tracks with a source are recorded when recording starts.
    Arm { track: usize, armed: bool },
    /// Capture latency of an input, frames: what it delivers at time `t` was played at
    /// `t - frames`.
    Latency { input: usize, frames: u32 },
    /// Records the armed tracks from the current position (ignored while recording or
    /// while the last take is finishing). When stopped, playback starts first and the
    /// take begins once it runs.
    Record,
    /// Plays from the current position: tracks with a clip play it, armed tracks and
    /// tracks without a clip hear their input.
    Play,
    /// Stops playback and recording.
    Stop,
    /// Moves the position, frames on the timeline (stops a recording first).
    Locate(u64),
    /// Punch-in range `from..to` (timeline frames), or `None`. While recording, armed
    /// tracks with a recording play it outside the range and their input inside it
    /// (crossfaded at the edges, like the result will sound); they are recorded throughout.
    Punch(Option<(u64, u64)>),
    /// The next take gets this number (e.g. 1 after the session's takes were removed).
    /// Ignored while a take is being recorded.
    NextTake(u32),
    /// Mixer settings of a track.
    Strip { track: usize, strip: Strip },
    /// Mixer settings of the master bus.
    Master(Master),
    /// Linear gains (0 to [`MAX_SEND`]) of every track and every effect return in
    /// monitor mix `monitor`.
    Sends {
        monitor: usize,
        gains: [f32; TRACKS],
        returns: [f32; FX_BUSES],
    },
    /// Level of an effect return in the main mix (and before the monitor sends).
    Return { bus: usize, ret: Return },
    /// Delay bus settings. (The reverb is rebuilt instead: [`Control::set_effects`].)
    Delay(dsp::DelaySettings),
}

/// Frames of the crossfade at the edges of a punch-in (centred on the edge).
pub const CROSSFADE: u64 = 256;

/// A track's recording on the timeline: pieces of mono float WAV files, laid end to end
/// (a punch-in replaces a range of what lies below it). Silence where no piece plays.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Clip {
    pub segments: Vec<Segment>,
}

/// Part of a recording: file `path`, whose first frame lies at `start` on the timeline
/// (before 0 when only a later part of it is used), plays in `from..to` (timeline
/// frames; `to` = `u64::MAX`: to its end). Edges that meet
/// another segment are crossfaded over [`CROSSFADE`] frames, using the file around them.
#[derive(Clone, Debug, PartialEq)]
pub struct Segment {
    pub path: PathBuf,
    pub start: i64,
    pub from: u64,
    pub to: u64,
}

impl Clip {
    /// A whole file starting at `start`.
    pub fn whole(path: PathBuf, start: u64) -> Clip {
        Clip {
            segments: vec![Segment {
                path,
                start: start as i64,
                from: 0,
                to: u64::MAX,
            }],
        }
    }

    /// Lays file `path` (starting at `start`) over this clip in `from..to`: a punch-in.
    pub fn overlay(&mut self, path: PathBuf, start: i64, from: u64, to: u64) {
        if from >= to {
            return;
        }
        let mut out = Vec::with_capacity(self.segments.len() + 2);
        for s in self.segments.drain(..) {
            if s.from < from {
                out.push(Segment {
                    to: s.to.min(from),
                    ..s.clone()
                });
            }
            if s.to > to {
                out.push(Segment {
                    from: s.from.max(to),
                    ..s
                });
            }
        }
        out.push(Segment {
            path,
            start,
            from,
            to,
        });
        out.sort_by_key(|s| s.from);
        self.segments = out;
    }
}

/// Gain of a segment playing in `from..to` at timeline frame `pos`: equal-power fades
/// over [`CROSSFADE`] frames centred on the edges (none at 0 and at `u64::MAX`).
pub fn segment_gain(pos: u64, from: u64, to: u64) -> f32 {
    let half = (CROSSFADE / 2) as f64;
    let ramp = |edge: u64| ((pos as f64 - edge as f64 + half) / CROSSFADE as f64).clamp(0.0, 1.0);
    let fade_in = if from == 0 { 1.0 } else { ramp(from) };
    let fade_out = if to == u64::MAX { 0.0 } else { ramp(to) };
    if fade_in <= 0.0 || fade_out >= 1.0 {
        return 0.0;
    }
    if fade_in >= 1.0 && fade_out <= 0.0 {
        return 1.0;
    }
    let x = std::f64::consts::FRAC_PI_2;
    ((fade_in * x).sin() * (fade_out * x).cos()) as f32
}

/// Playback state shared by the engine, the reader and the UI (see [`Reader`]).
#[derive(Default)]
struct PlayShared {
    /// Clips used from the next play or locate on.
    clips: Mutex<Vec<Option<Clip>>>,
    /// Some track has a clip; without one the transport starts at once.
    has_clips: AtomicBool,
    /// Generation the reader has seen (and the tracks it plays, `mask`).
    seek_ack: AtomicU32,
    mask: AtomicU32,
    /// Generation whose stale samples the engine has thrown away.
    drained: AtomicU32,
}

impl PlayShared {
    fn clips(&self) -> Vec<Option<Clip>> {
        self.clips.lock().map(|c| c.clone()).unwrap_or_default()
    }
}

/// A request to the reader: play from `pos` (`None`: stop).
#[derive(Clone, Copy, Debug)]
struct Seek {
    generation: u32,
    pos: Option<u64>,
}

/// A reverb built by the UI for effect set `set` (0 main, 1 monitors).
struct Swap {
    set: usize,
    unit: Box<ReverbUnit>,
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
    /// Number of the first take (continue after the takes already in `dir`).
    pub first_take: u32,
}

impl Config {
    pub fn new(sample_rate: u32, inputs: usize, dir: PathBuf) -> Config {
        Config {
            sample_rate,
            inputs,
            dir,
            // Two seconds: disk writes may stall for a while.
            buffer_frames: 2 * sample_rate as usize,
            first_take: 1,
        }
    }
}

/// State the engine and the writer publish for the UI. Lock-free.
#[derive(Default)]
pub struct Status {
    pub recording: AtomicBool,
    /// The transport moves (playing or recording).
    pub playing: AtomicBool,
    /// Transport position, frames on the timeline.
    pub timeline: AtomicU64,
    /// While the transport moves: the stream frame (host clock, see
    /// [`Engine::set_stream_clock`]) at which the mixes carry timeline frame 0, i.e.
    /// stream frame minus timeline position (wrapping; the output delay included), as of
    /// the last block. Nodes playing in time get it in the Sync message.
    pub sync_offset: AtomicU64,
    /// Timeline position where the current (or last) take starts.
    pub take_start: AtomicU64,
    /// Played frames the reader had not delivered in time (heard as silence).
    pub play_underruns: AtomicU64,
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
    /// Number of the latest take whose files are all complete (they can be played).
    pub last_take_written: AtomicU32,
    peaks: [AtomicU32; TRACKS],
    post_peaks: [AtomicU32; TRACKS],
    master_peaks: [AtomicU32; 2],
    /// Deepest limiter gain reduction, dB (positive).
    reduction: AtomicU32,
    /// Bit per track: its noise gate is on and closed.
    gates_closed: AtomicU32,
    return_peaks: [AtomicU32; FX_BUSES],
    comp_reductions: [AtomicU32; TRACKS],
}

impl Status {
    /// Peak level of a track's source (what is recorded) since the last call.
    pub fn take_peak(&self, track: usize) -> f32 {
        take(&self.peaks[track])
    }

    /// Peak level of a track after its fader since the last call.
    pub fn take_post_peak(&self, track: usize) -> f32 {
        take(&self.post_peaks[track])
    }

    /// Peak level of a master output channel (0 left, 1 right) since the last call.
    pub fn take_master_peak(&self, channel: usize) -> f32 {
        take(&self.master_peaks[channel])
    }

    /// Deepest gain reduction of the master limiter since the last call, dB (0 = none).
    pub fn take_reduction_db(&self) -> f32 {
        take(&self.reduction)
    }

    /// Deepest compressor gain reduction of a track since the last call, dB (0 = none).
    pub fn take_comp_reduction_db(&self, track: usize) -> f32 {
        take(&self.comp_reductions[track])
    }

    /// Peak level of an effect return in the main mix since the last call.
    pub fn take_return_peak(&self, bus: usize) -> f32 {
        take(&self.return_peaks[bus])
    }

    /// Whether a track's noise gate is on and silencing it (as of the last audio block).
    pub fn gate_closed(&self, track: usize) -> bool {
        self.gates_closed.load(Relaxed) & (1 << track) != 0
    }

    fn note_gate(&self, track: usize, closed: bool) {
        if closed {
            self.gates_closed.fetch_or(1 << track, Relaxed);
        } else {
            self.gates_closed.fetch_and(!(1 << track), Relaxed);
        }
    }

    fn note_peak(&self, track: usize, peak: f32) {
        note(&self.peaks[track], peak);
    }
}

fn take(a: &AtomicU32) -> f32 {
    f32::from_bits(a.swap(0, Relaxed))
}

/// Keeps the larger of a stored and a new non-negative value.
fn note(a: &AtomicU32, value: f32) {
    // Non-negative floats order like their bit patterns.
    a.fetch_max(value.to_bits(), Relaxed);
}

/// The UI's end: sends commands, reads the status.
pub struct Control {
    commands: rtrb::Producer<Command>,
    pub status: Arc<Status>,
    sample_rate: u32,
    reverbs: rtrb::Producer<Swap>,
    trash: rtrb::Consumer<Box<ReverbUnit>>,
    /// Reverb settings last handed to the engine.
    reverb: Option<ReverbSettings>,
    play: Arc<PlayShared>,
}

impl Control {
    /// Queues a command for the next audio block. `false` if the queue is full.
    pub fn send(&mut self, c: Command) -> bool {
        self.commands.push(c).is_ok()
    }

    /// Sets the tracks' recordings (index = track; `None`: no recording). They are used
    /// from the next play or locate on.
    pub fn set_clips(&mut self, clips: &[Option<Clip>]) {
        if let Ok(mut c) = self.play.clips.lock() {
            c.clear();
            c.extend(clips.iter().take(TRACKS).cloned());
            c.resize(TRACKS, None);
            self.play
                .has_clips
                .store(c.iter().any(Option::is_some), Relaxed);
        }
    }

    /// Applies the effect bus settings: queues the delay and return commands and, when
    /// the reverb settings changed, builds new reverbs here (it allocates) and hands them
    /// to the engine. `false` if a queue was full (call again later).
    pub fn set_effects(&mut self, e: &Effects) -> bool {
        // Reverbs the engine is done with are freed here, outside the audio thread.
        while self.trash.pop().is_ok() {}
        let mut ok = self.send(Command::Delay(e.delay));
        for (bus, &ret) in e.returns.iter().enumerate() {
            ok &= self.send(Command::Return { bus, ret });
        }
        let reverb = e.reverb.clamped();
        if self.reverb != Some(reverb) {
            if self.reverbs.slots() >= 2 {
                for set in 0..2 {
                    let unit = ReverbUnit::new(self.sample_rate, &reverb);
                    let _ = self.reverbs.push(Swap { set, unit });
                }
                self.reverb = Some(reverb);
            } else {
                ok = false;
            }
        }
        ok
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

/// Created parts of the engine: the audio thread's [`Engine`], the UI's [`Control`] and
/// the disk threads ([`Writer`] records, [`Reader`] plays), each run in its own thread.
pub struct Parts {
    pub engine: Engine,
    pub control: Control,
    pub writer: Writer,
    pub reader: Reader,
}

/// Seconds of playback queued per track.
const PLAY_QUEUE_S: usize = 2;

/// Creates the engine and its threads' parts.
pub fn new(cfg: Config) -> Parts {
    let status = Arc::new(Status::default());
    let (cp, cc) = rtrb::RingBuffer::new(256);
    let (mp, mc) = rtrb::RingBuffer::new(256);
    let (rp, rc) = rtrb::RingBuffer::new(8);
    let (tp, tc) = rtrb::RingBuffer::new(32);
    let (sp, sc) = rtrb::RingBuffer::new(16);
    let (play_in, play_out): (Vec<_>, Vec<_>) = (0..TRACKS)
        .map(|_| rtrb::RingBuffer::new(PLAY_QUEUE_S * cfg.sample_rate as usize))
        .unzip();
    let play = Arc::new(PlayShared::default());
    let (producers, consumers): (Vec<_>, Vec<_>) = (0..TRACKS)
        .map(|_| rtrb::RingBuffer::new(cfg.buffer_frames.max(1)))
        .unzip();
    Parts {
        engine: Engine::new(
            &cfg,
            cc,
            mp,
            producers,
            status.clone(),
            (rc, tp),
            engine::Playback::new(play.clone(), sp, play_out),
        ),
        control: Control {
            commands: cp,
            status: status.clone(),
            sample_rate: cfg.sample_rate,
            reverbs: rp,
            trash: tc,
            reverb: Some(ReverbSettings::default().clamped()),
            play: play.clone(),
        },
        writer: Writer::new(&cfg, mc, consumers, status),
        reader: Reader::new(play, sc, play_in),
    }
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
