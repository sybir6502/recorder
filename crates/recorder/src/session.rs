//! A session: a directory with `session.json` (what goes to which track, the takes) and
//! the takes' WAV files.

use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use engine::{Clip, Effects, FADER_MIN_DB, FX_BUSES, Master, Strip, TRACKS, fader_gain};
use serde::{Deserialize, Serialize};

pub const FILE: &str = "session.json";

/// A JACK input port of the recorder, recorded on one track.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LocalInput {
    /// Track number, 1-16.
    pub track: usize,
    /// JACK port to connect at start (e.g. `system:capture_1`); none = the next physical
    /// capture port.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connect: Option<String>,
}

/// A UDP port the recorder listens on; its stream's channels go to consecutive tracks.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NetInput {
    pub port: u16,
    pub channels: usize,
    /// Track of the first channel, 1-16.
    pub first_track: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Take {
    pub number: u32,
    pub seconds: f64,
    /// Recorded tracks, 1-16.
    pub tracks: Vec<usize>,
    /// Where the take starts on the timeline, frames.
    #[serde(default)]
    pub start: u64,
    /// A punch-in: the take plays only in its range, over the recording below it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub punch: Option<Punch>,
}

/// Where a punch-in take plays and what it was laid over.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Punch {
    /// Range on the timeline, frames.
    pub from: u64,
    pub to: u64,
    /// Per recorded track (in the order of `Take::tracks`): the take it was laid over.
    #[serde(default)]
    pub over: Vec<Option<u32>>,
}

/// A take's recording of one track, placed on the timeline.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Region {
    pub take: u32,
    /// Timeline position of the recording's first frame (before 0 when only a later
    /// part of it is used and moved early).
    pub offset: i64,
    /// The part that plays, frames of the recording (`None`: all of it; a punch-in).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trim: Option<(u64, u64)>,
    /// The track (1-16) whose recording this is, when pasted to another track
    /// (`None`: the track it lies on).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<usize>,
}

impl Region {
    /// The track (0-based) whose file plays, for a block lying on `track`.
    pub fn file_track(&self, track: usize) -> usize {
        self.source.map_or(track, |s| s.saturating_sub(1))
    }
}

/// A text note at a place of a track, for editing.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Label {
    /// Track, 1-16.
    pub track: usize,
    /// Timeline position, frames.
    pub at: u64,
    pub text: String,
}

/// The session's tempo and metre, sent to the nodes (instruments follow it).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TempoSetting {
    /// Beats (quarter notes) per minute.
    pub bpm: f64,
    /// Beats in a bar.
    pub beats_per_bar: u8,
}

/// Slowest and fastest tempo, BPM (as the protocol carries it).
pub const TEMPO_RANGE: (f64, f64) = (
    netaudio::packet::MIN_TEMPO_MILLI as f64 / 1000.0,
    netaudio::packet::MAX_TEMPO_MILLI as f64 / 1000.0,
);

impl Default for TempoSetting {
    fn default() -> Self {
        TempoSetting {
            bpm: 120.0,
            beats_per_bar: 4,
        }
    }
}

impl TempoSetting {
    /// The setting within the allowed ranges (a non-number becomes 120 BPM).
    pub fn clamped(&self) -> TempoSetting {
        let t = netaudio::Tempo::new(self.bpm, self.beats_per_bar, 0, 0);
        TempoSetting {
            bpm: t.bpm(),
            beats_per_bar: t.beats_per_bar,
        }
    }

    /// Length of a beat, frames.
    fn beat_frames(&self, sample_rate: u32) -> f64 {
        sample_rate as f64 * 60.0 / self.bpm
    }

    /// Bar and beat (both from 1) at a timeline position; bar 1 starts at 0.
    pub fn bar_beat(&self, frame: u64, sample_rate: u32) -> (u64, u64) {
        // Half a frame more: a beat's rounded frame already belongs to it.
        let beat = ((frame as f64 + 0.5) / self.beat_frames(sample_rate)) as u64;
        let bar = self.beats_per_bar.max(1) as u64;
        (beat / bar + 1, beat % bar + 1)
    }

    /// The start of the bar nearest to a timeline position.
    pub fn nearest_bar(&self, frame: u64, sample_rate: u32) -> u64 {
        let bar = self.beat_frames(sample_rate) * self.beats_per_bar.max(1) as f64;
        ((frame as f64 / bar).round() * bar).round() as u64
    }

    /// Beats between grid lines at least `min_px` apart: 1, or 1, 2, 4, 8… bars.
    pub fn grid_step(&self, px_per_beat: f64, min_px: f64) -> u64 {
        if px_per_beat >= min_px {
            return 1;
        }
        let mut step = self.beats_per_bar.max(1) as u64;
        while step as f64 * px_per_beat < min_px && step < 1 << 32 {
            step *= 2;
        }
        step
    }
}

/// The bar grid in the window: whether it shows, and whether positions snap to bars.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GridSetting {
    pub show: bool,
    pub snap: bool,
}

impl Default for GridSetting {
    fn default() -> Self {
        GridSetting {
            show: true,
            snap: false,
        }
    }
}

/// The punch-in range set on the timeline (frames) and whether recording uses it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PunchRange {
    pub on: bool,
    pub from: u64,
    pub to: u64,
}

impl PunchRange {
    /// The range, when it is on and not empty.
    pub fn active(&self) -> Option<(u64, u64)> {
        (self.on && self.from < self.to).then_some((self.from, self.to))
    }
}

/// The engineer's corrections to a musician's monitor mix (the network input on `port`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MonitorMix {
    pub port: u16,
    /// Per track: send level in dB relative to the track's fader; `null` = default (0 dB,
    /// the musician's own tracks off).
    #[serde(default)]
    pub sends: Vec<Option<f32>>,
    /// Per effect return (reverb, delay): level in dB relative to its return fader;
    /// `null` = default (0 dB).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub returns: Vec<Option<f32>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Session {
    #[serde(default)]
    pub local: Vec<LocalInput>,
    #[serde(default)]
    pub network: Vec<NetInput>,
    /// Receive buffer margin for network jitter, ms.
    #[serde(default = "default_buffer_ms")]
    pub buffer_ms: f64,
    #[serde(default)]
    pub takes: Vec<Take>,
    /// Per track 1-16: the recordings on its timeline, bottom first (a later block
    /// covers an earlier one where they overlap). Missing: built from `clips` of older
    /// files, or each track's latest recording.
    #[serde(default)]
    pub lanes: Vec<Vec<Region>>,
    /// Older files: per track the take it played (read only, turned into `lanes`).
    #[serde(default, rename = "clips", skip_serializing)]
    old_clips: Vec<Option<u32>>,
    /// The punch-in range.
    #[serde(default)]
    pub punch: PunchRange,
    /// Text notes on the tracks.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<Label>,
    /// Per track 1-16: the original track (1-16) it is a copy of, for editing a recording without
    /// recording on it (a copy lies on a track without an input).
    #[serde(default, skip_serializing_if = "no_copies")]
    pub copy_of: Vec<Option<usize>>,
    /// Per track 1-16: a name given by the engineer (`None`: named after its input, its
    /// musician or the track it is a copy of).
    #[serde(default, skip_serializing_if = "no_names")]
    pub names: Vec<Option<String>>,
    /// Mixer settings of tracks 1-16 (missing: stereo network pairs panned apart).
    #[serde(default)]
    pub mix: Vec<Strip>,
    #[serde(default)]
    pub master: Master,
    /// Effect buses: reverb, delay and their returns.
    #[serde(default)]
    pub effects: Effects,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub monitors: Vec<MonitorMix>,
    /// Tempo and metre for the nodes.
    #[serde(default)]
    pub tempo: TempoSetting,
    /// The bar grid of the window.
    #[serde(default)]
    pub grid: GridSetting,
}

fn no_copies(copies: &[Option<usize>]) -> bool {
    copies.iter().all(Option::is_none)
}

fn no_names(names: &[Option<String>]) -> bool {
    names.iter().all(Option::is_none)
}

/// Longest track name, characters.
pub const NAME_MAX: usize = 40;

/// A track name as stored: trimmed, at most `NAME_MAX` characters, `None` when empty.
fn track_name(text: &str) -> Option<String> {
    let name: String = text.trim().chars().take(NAME_MAX).collect();
    let name = name.trim_end();
    (!name.is_empty()).then(|| name.to_string())
}

fn default_buffer_ms() -> f64 {
    2.0
}

impl Default for Session {
    /// Two local inputs on tracks 1-2, four stereo network inputs on ports 9501-9504 to
    /// tracks 3-10.
    fn default() -> Session {
        let mut s = Session {
            local: (1..=2)
                .map(|track| LocalInput {
                    track,
                    connect: None,
                })
                .collect(),
            network: (0..4)
                .map(|k| NetInput {
                    port: 9501 + k as u16,
                    channels: 2,
                    first_track: 3 + 2 * k,
                })
                .collect(),
            buffer_ms: default_buffer_ms(),
            takes: Vec::new(),
            lanes: vec![Vec::new(); TRACKS],
            old_clips: Vec::new(),
            punch: PunchRange::default(),
            labels: Vec::new(),
            copy_of: vec![None; TRACKS],
            names: vec![None; TRACKS],
            mix: Vec::new(),
            master: Master::default(),
            effects: Effects::default(),
            monitors: Vec::new(),
            tempo: TempoSetting::default(),
            grid: GridSetting::default(),
        };
        s.complete_mix();
        s
    }
}

/// What feeds a track.
#[derive(Clone, Debug, PartialEq)]
pub enum Source {
    Local { index: usize },
    Net { port: u16, channel: usize },
}

impl Session {
    /// Loads `dir/session.json`, or creates the directory and a default session.
    /// Returns the session and whether it was created.
    pub fn open(dir: &Path) -> Result<(Session, bool)> {
        let path = dir.join(FILE);
        if path.exists() {
            let text = std::fs::read_to_string(&path).with_context(|| format!("{path:?}"))?;
            let s: Session =
                serde_json::from_str(&text).with_context(|| format!("błąd w {path:?}"))?;
            let mut s = s;
            s.validate().with_context(|| format!("błąd w {path:?}"))?;
            s.complete_mix();
            s.complete_lanes();
            s.tempo = s.tempo.clamped();
            Ok((s, false))
        } else {
            std::fs::create_dir_all(dir).with_context(|| format!("{dir:?}"))?;
            let s = Session::default();
            s.save(dir)?;
            Ok((s, true))
        }
    }

    /// A fresh session with the same inputs: no takes, default mix, effects and
    /// monitor mixes.
    pub fn cleared(&self) -> Session {
        // Names of tracks with an input stay (they name the inputs); copies go.
        let slots = self.track_slots();
        let mut s = Session {
            local: self.local.clone(),
            network: self.network.clone(),
            buffer_ms: self.buffer_ms,
            tempo: self.tempo,
            grid: self.grid,
            mix: Vec::new(),
            names: (0..TRACKS)
                .map(|k| slots[k].and(self.names.get(k).cloned().flatten()))
                .collect(),
            ..Session::default()
        };
        s.complete_mix();
        s
    }

    /// Gives every track mixer settings; new stereo network tracks are panned left/right.
    pub fn complete_mix(&mut self) {
        let mut pans = [0.0f32; TRACKS];
        for n in self.network.iter().filter(|n| n.channels == 2) {
            pans[n.first_track - 1] = -1.0;
            pans[n.first_track] = 1.0;
        }
        while self.mix.len() < TRACKS {
            let pan = pans[self.mix.len()];
            self.mix.push(Strip {
                pan,
                ..Strip::default()
            });
        }
        self.mix.truncate(TRACKS);
    }

    /// Gives every track its timeline: older session files are converted (the takes
    /// they played, or each track's latest take); blocks of unknown takes are dropped.
    pub fn complete_lanes(&mut self) {
        if self.lanes.is_empty() {
            self.lanes = (0..TRACKS)
                .map(|track| {
                    self.legacy_layers(track)
                        .into_iter()
                        .map(|t| Region {
                            take: t.number,
                            offset: t.start as i64,
                            trim: t.punch.as_ref().map(|p| {
                                (p.from.saturating_sub(t.start), p.to.saturating_sub(t.start))
                            }),
                            source: None,
                        })
                        .collect()
                })
                .collect();
        }
        self.old_clips.clear();
        self.labels.retain(|l| (1..=TRACKS).contains(&l.track));
        self.lanes.resize(TRACKS, Vec::new());
        self.copy_of.resize(TRACKS, None);
        self.names.resize(TRACKS, None);
        for name in &mut self.names {
            *name = name.as_deref().and_then(track_name);
        }
        let slots = self.track_slots();
        for (track, of) in self.copy_of.iter_mut().enumerate() {
            if slots[track].is_some() || of.is_some_and(|o| !(1..=TRACKS).contains(&o)) {
                *of = None;
            }
        }
        for track in 0..TRACKS {
            let mut lane = std::mem::take(&mut self.lanes[track]);
            lane.retain(|r| {
                r.file_track(track) < TRACKS && self.take_of(r.file_track(track), r.take).is_some()
            });
            self.lanes[track] = lane;
        }
    }

    /// Names track `track` (0-based); an empty name removes it.
    pub fn set_name(&mut self, track: usize, text: &str) {
        if let Some(name) = self.names.get_mut(track) {
            *name = track_name(text);
        }
    }

    /// A track (0-based) free for a copy: without an input, blocks, labels, a copy or a
    /// name.
    pub fn free_track(&self) -> Option<usize> {
        let slots = self.track_slots();
        (0..TRACKS).find(|&k| {
            slots[k].is_none()
                && self.lanes[k].is_empty()
                && self.copy_of[k].is_none()
                && self.names[k].is_none()
                && !self.labels.iter().any(|l| l.track == k + 1)
        })
    }

    /// Copies track `from` (0-based) to a free track: its blocks (playing the same
    /// files), labels, mixer settings and monitor sends. Returns the copy's track.
    pub fn duplicate_track(&mut self, from: usize) -> Option<usize> {
        if from >= TRACKS {
            return None;
        }
        let to = self.free_track()?;
        self.lanes[to] = self.lanes[from]
            .iter()
            .map(|r| Region {
                source: Some(r.file_track(from) + 1),
                ..*r
            })
            .collect();
        let labels: Vec<Label> = self
            .labels
            .iter()
            .filter(|l| l.track == from + 1)
            .map(|l| Label {
                track: to + 1,
                ..l.clone()
            })
            .collect();
        self.labels.extend(labels);
        self.mix[to] = self.mix[from];
        for m in &mut self.monitors {
            if let Some(&db) = m.sends.get(from) {
                if m.sends.len() < TRACKS {
                    m.sends.resize(TRACKS, None);
                }
                m.sends[to] = db;
            }
        }
        // A copy of a copy names the original track.
        self.copy_of[to] = Some(self.copy_of[from].unwrap_or(from + 1));
        Some(to)
    }

    /// Frees copy `track` (0-based): its blocks, labels, settings and monitor sends go
    /// (the recordings stay on disk). Returns whether it was a copy.
    pub fn remove_copy(&mut self, track: usize) -> bool {
        if self.copy_of.get(track).copied().flatten().is_none() {
            return false;
        }
        self.copy_of[track] = None;
        self.names[track] = None;
        self.lanes[track].clear();
        self.labels.retain(|l| l.track != track + 1);
        self.mix[track] = Strip::default();
        for m in &mut self.monitors {
            if let Some(db) = m.sends.get_mut(track) {
                *db = None;
            }
        }
        true
    }

    /// The takes an older file had `track` play, bottom first (its take and, for a
    /// punch-in, the takes below it).
    fn legacy_layers(&self, track: usize) -> Vec<&Take> {
        let latest = || self.track_takes(track).map(|t| t.number).max();
        let first = if self.old_clips.is_empty() {
            latest()
        } else {
            self.old_clips.get(track).copied().flatten()
        };
        let mut out = Vec::new();
        let mut take = first.and_then(|n| self.take_of(track, n));
        while let Some(t) = take {
            out.push(t);
            // Only older takes lie below (no loops from hand-edited files).
            let below = t.punch.as_ref().and_then(|p| {
                let i = t.tracks.iter().position(|&k| k == track + 1)?;
                p.over.get(i).copied().flatten()
            });
            take = below
                .filter(|&n| n < t.number)
                .and_then(|n| self.take_of(track, n));
        }
        out.reverse();
        out
    }

    /// Takes that recorded `track` (0-based), oldest first.
    pub fn track_takes(&self, track: usize) -> impl Iterator<Item = &Take> {
        self.takes
            .iter()
            .filter(move |t| t.tracks.contains(&(track + 1)))
    }

    /// Take `number`, if it recorded `track` (0-based).
    pub fn take_of(&self, track: usize, number: u32) -> Option<&Take> {
        self.track_takes(track).find(|t| t.number == number)
    }

    /// Frames of take `number` (0 if unknown).
    pub fn take_frames(&self, number: u32, sample_rate: u32) -> u64 {
        self.takes
            .iter()
            .find(|t| t.number == number)
            .map_or(0, |t| (t.seconds * sample_rate as f64).round() as u64)
    }

    /// Where a block plays on the timeline: `from..to`, frames.
    pub fn span(&self, r: &Region, sample_rate: u32) -> (u64, u64) {
        let (a, b) = r.trim.unwrap_or((0, self.take_frames(r.take, sample_rate)));
        let at = |f: u64| (r.offset + f as i64).max(0) as u64;
        (at(a), at(b))
    }

    /// Puts a new recording on top of a track's timeline.
    pub fn add_region(&mut self, track: usize, r: Region) {
        if let Some(lane) = self.lanes.get_mut(track) {
            lane.push(r);
        }
    }

    /// The part of a block inside `lo..hi` of the timeline, if any.
    pub fn part(&self, r: &Region, lo: u64, hi: u64, sample_rate: u32) -> Option<Region> {
        let (a, b) = self.span(r, sample_rate);
        let (a, b) = (a.max(lo), b.min(hi));
        (a < b).then(|| Region {
            trim: Some(((a as i64 - r.offset) as u64, (b as i64 - r.offset) as u64)),
            ..*r
        })
    }

    /// Splits a block in two at timeline frame `at` (inside it). `false` if outside.
    pub fn split_block(&mut self, track: usize, index: usize, at: u64, sample_rate: u32) -> bool {
        let Some(r) = self.lanes.get(track).and_then(|l| l.get(index)).copied() else {
            return false;
        };
        let (a, b) = self.span(&r, sample_rate);
        let (Some(left), Some(right)) = (
            self.part(&r, a, at, sample_rate),
            self.part(&r, at, b, sample_rate),
        ) else {
            return false;
        };
        self.lanes[track][index] = left;
        self.lanes[track].insert(index + 1, right);
        true
    }

    /// Splits every block of `tracks` that `at` falls inside.
    pub fn split_at(&mut self, tracks: RangeInclusive<usize>, at: u64, sample_rate: u32) {
        for k in tracks.filter(|&k| k < TRACKS) {
            let mut i = 0;
            while i < self.lanes[k].len() {
                if self.split_block(k, i, at, sample_rate) {
                    i += 1;
                }
                i += 1;
            }
        }
    }

    /// Removes `lo..hi` from the blocks of `tracks` (what lies around it stays).
    pub fn cut(&mut self, tracks: RangeInclusive<usize>, lo: u64, hi: u64, sample_rate: u32) {
        for k in tracks.filter(|&k| k < TRACKS) {
            let lane = std::mem::take(&mut self.lanes[k]);
            for r in lane {
                let (a, b) = self.span(&r, sample_rate);
                if b <= lo || a >= hi {
                    self.lanes[k].push(r);
                    continue;
                }
                let parts = [
                    self.part(&r, a, lo, sample_rate),
                    self.part(&r, hi, b, sample_rate),
                ];
                self.lanes[k].extend(parts.into_iter().flatten());
            }
        }
    }

    /// Keeps only `lo..hi` of the blocks of `tracks`.
    pub fn crop(&mut self, tracks: RangeInclusive<usize>, lo: u64, hi: u64, sample_rate: u32) {
        for k in tracks.filter(|&k| k < TRACKS) {
            let lane = std::mem::take(&mut self.lanes[k]);
            self.lanes[k] = lane
                .iter()
                .filter_map(|r| self.part(r, lo, hi, sample_rate))
                .collect();
        }
    }

    /// Copies `lo..hi` of the blocks of `tracks` for [`Session::paste`].
    pub fn copy_range(
        &self,
        tracks: RangeInclusive<usize>,
        lo: u64,
        hi: u64,
        sample_rate: u32,
    ) -> Vec<(usize, Region)> {
        let mut out = Vec::new();
        for k in tracks.filter(|&k| k < TRACKS) {
            for r in &self.lanes[k] {
                if let Some(mut p) = self.part(r, lo, hi, sample_rate) {
                    p.source = Some(r.file_track(k) + 1);
                    out.push((k, p));
                }
            }
        }
        out
    }

    /// A block with its edges moved to timeline frames `from..to`, within its recording
    /// (`None` if nothing would be left).
    pub fn with_edges(&self, r: &Region, from: u64, to: u64, sample_rate: u32) -> Option<Region> {
        let len = self.take_frames(r.take, sample_rate);
        let a = ((from as i64 - r.offset).max(0) as u64).min(len);
        let b = ((to as i64 - r.offset).max(0) as u64).min(len);
        (a < b).then_some(Region {
            trim: Some((a, b)),
            ..*r
        })
    }

    /// Copies blocks (`(track, index)`) for [`Session::paste`].
    pub fn copy_blocks(&self, blocks: &[(usize, usize)]) -> Vec<(usize, Region)> {
        blocks
            .iter()
            .filter_map(|&(k, i)| {
                let mut r = *self.lanes.get(k)?.get(i)?;
                r.source = Some(r.file_track(k) + 1);
                Some((k, r))
            })
            .collect()
    }

    /// Lays copied blocks on top of the timeline so that the earliest starts at `at`. A
    /// single block goes to `track` (if given), several keep their tracks. Returns where
    /// the new blocks lie.
    pub fn paste(
        &mut self,
        blocks: &[(usize, Region)],
        track: Option<usize>,
        at: u64,
        sample_rate: u32,
    ) -> Vec<(usize, usize)> {
        let Some(first) = blocks
            .iter()
            .map(|(_, r)| self.span(r, sample_rate).0)
            .min()
        else {
            return Vec::new();
        };
        let mut placed = Vec::new();
        for &(k, mut r) in blocks {
            let k = if blocks.len() == 1 {
                track.unwrap_or(k)
            } else {
                k
            };
            if k >= TRACKS {
                continue;
            }
            // Its start moves from `first` or later to `at` or later: never before 0.
            r.offset += at as i64 - first as i64;
            if r.source == Some(k + 1) {
                r.source = None;
            }
            self.add_region(k, r);
            placed.push((k, self.lanes[k].len() - 1));
        }
        placed
    }

    /// Moves blocks (`(track, index)`) by `frames`; they keep their distance, and what
    /// shows of them stays at or after the timeline's start.
    pub fn move_blocks(&mut self, blocks: &[(usize, usize)], frames: i64, sample_rate: u32) {
        let lowest = blocks
            .iter()
            .filter_map(|&(k, i)| self.lanes.get(k)?.get(i))
            .map(|r| self.span(r, sample_rate).0)
            .min()
            .unwrap_or(0);
        let shift = frames.max(-(lowest as i64));
        for &(k, i) in blocks {
            if let Some(r) = self.lanes.get_mut(k).and_then(|l| l.get_mut(i)) {
                r.offset += shift;
            }
        }
    }

    /// Repeats a block right after itself; returns where the copy lies.
    pub fn duplicate(&mut self, track: usize, index: usize, sample_rate: u32) -> Option<usize> {
        let r = *self.lanes.get(track)?.get(index)?;
        let (from, to) = self.span(&r, sample_rate);
        self.add_region(
            track,
            Region {
                offset: r.offset + (to - from) as i64,
                ..r
            },
        );
        Some(self.lanes[track].len() - 1)
    }

    /// The tracks' recordings for the engine, from takes numbered up to `playable`
    /// (later ones may still be being written).
    pub fn engine_clips(&self, dir: &Path, playable: u32, sample_rate: u32) -> Vec<Option<Clip>> {
        (0..TRACKS)
            .map(|track| {
                // Pieces of one recording that follow each other (a split block) play as
                // one, without a crossfade.
                let mut pieces: Vec<(u32, usize, i64, u64, u64)> = Vec::new();
                for r in self.lanes.get(track).into_iter().flatten() {
                    if r.take > playable {
                        continue;
                    }
                    let (from, to) = self.span(r, sample_rate);
                    let file = r.file_track(track);
                    match pieces.last_mut() {
                        Some(p) if (p.0, p.1, p.2, p.4) == (r.take, file, r.offset, from) => {
                            p.4 = to;
                        }
                        _ => pieces.push((r.take, file, r.offset, from, to)),
                    }
                }
                let mut clip = Clip::default();
                for (take, file, offset, from, to) in pieces {
                    let path = engine::track_file(&engine::take_dir(dir, take), file);
                    clip.overlay(path, offset, from, to);
                }
                (!clip.segments.is_empty()).then_some(clip)
            })
            .collect()
    }

    /// End of the last recording on the timeline, frames.
    pub fn length(&self, sample_rate: u32) -> u64 {
        self.lanes
            .iter()
            .flatten()
            .map(|r| self.span(r, sample_rate).1)
            .max()
            .unwrap_or(0)
    }

    /// A timeline position moved to the nearest bar, when snapping is on.
    pub fn snapped(&self, frame: u64, sample_rate: u32) -> u64 {
        if self.grid.snap {
            self.tempo.nearest_bar(frame, sample_rate)
        } else {
            frame
        }
    }

    /// Tracks fed by network input `net` (0-based).
    pub fn own_tracks(&self, net: usize) -> std::ops::Range<usize> {
        self.network
            .get(net)
            .map_or(0..0, |n| n.first_track - 1..n.first_track - 1 + n.channels)
    }

    /// Send level of `track` in the monitor mix of network input `net`, dB relative to the
    /// track's fader (at or below `FADER_MIN_DB`: off).
    pub fn send_db(&self, net: usize, track: usize) -> f32 {
        let set = self
            .monitor(net)
            .and_then(|m| m.sends.get(track).copied().flatten());
        set.unwrap_or(if self.own_tracks(net).contains(&track) {
            FADER_MIN_DB
        } else {
            0.0
        })
    }

    /// The engineer's corrections to the monitor mix of network input `net`, if any.
    fn monitor(&self, net: usize) -> Option<&MonitorMix> {
        let port = self.network.get(net)?.port;
        self.monitors.iter().find(|m| m.port == port)
    }

    /// Level of effect return `bus` in the monitor mix of network input `net`, dB relative
    /// to the return's fader (default 0 dB).
    pub fn return_db(&self, net: usize, bus: usize) -> f32 {
        self.monitor(net)
            .and_then(|m| m.returns.get(bus).copied().flatten())
            .unwrap_or(0.0)
    }

    /// Sets (`Some`) or resets to the default (`None`) a send of a monitor mix.
    pub fn set_send_db(&mut self, net: usize, track: usize, db: Option<f32>) {
        self.edit_monitor(net, |m| {
            if m.sends.len() < TRACKS {
                m.sends.resize(TRACKS, None);
            }
            m.sends[track] = db;
        });
    }

    /// Sets (`Some`) or resets (`None`) the level of an effect return in a monitor mix.
    pub fn set_return_db(&mut self, net: usize, bus: usize, db: Option<f32>) {
        self.edit_monitor(net, |m| {
            if m.returns.len() < FX_BUSES {
                m.returns.resize(FX_BUSES, None);
            }
            m.returns[bus] = db;
        });
    }

    fn edit_monitor(&mut self, net: usize, edit: impl FnOnce(&mut MonitorMix)) {
        let Some(port) = self.network.get(net).map(|n| n.port) else {
            return;
        };
        let i = match self.monitors.iter().position(|m| m.port == port) {
            Some(i) => i,
            None => {
                self.monitors.push(MonitorMix {
                    port,
                    sends: Vec::new(),
                    returns: Vec::new(),
                });
                self.monitors.len() - 1
            }
        };
        let m = &mut self.monitors[i];
        edit(m);
        if m.returns.iter().all(Option::is_none) {
            m.returns.clear();
        }
        // Nothing set any more: drop the entry.
        if m.sends.iter().all(Option::is_none) && m.returns.is_empty() {
            self.monitors.remove(i);
        }
    }

    /// Send gains of the monitor mix for network input `net`: by default the main mix
    /// without the musician's own tracks (they hear themselves locally).
    pub fn monitor_gains(&self, net: usize) -> [f32; TRACKS] {
        std::array::from_fn(|t| fader_gain(self.send_db(net, t)))
    }

    /// Effect return gains of the monitor mix for network input `net`.
    pub fn monitor_return_gains(&self, net: usize) -> [f32; FX_BUSES] {
        std::array::from_fn(|b| fader_gain(self.return_db(net, b)))
    }

    pub fn save(&self, dir: &Path) -> Result<()> {
        let path = dir.join(FILE);
        let tmp: PathBuf = dir.join(format!("{FILE}.tmp"));
        std::fs::write(&tmp, serde_json::to_string_pretty(self)? + "\n")
            .with_context(|| format!("{tmp:?}"))?;
        std::fs::rename(&tmp, &path).with_context(|| format!("{path:?}"))?;
        Ok(())
    }

    /// Every track used at most once, tracks 1-16, unique ports.
    pub fn validate(&self) -> Result<()> {
        let mut used = [false; TRACKS];
        let mut claim = |track: usize, what: &str| -> Result<()> {
            if !(1..=TRACKS).contains(&track) {
                bail!("{what}: ścieżka {track} poza zakresem 1-{TRACKS}");
            }
            if std::mem::replace(&mut used[track - 1], true) {
                bail!("{what}: ścieżka {track} jest już zajęta");
            }
            Ok(())
        };
        for (i, l) in self.local.iter().enumerate() {
            claim(l.track, &format!("wejście lokalne {}", i + 1))?;
        }
        for (i, n) in self.network.iter().enumerate() {
            if n.channels == 0 {
                bail!("port {}: 0 kanałów", n.port);
            }
            if self.network[..i].iter().any(|m| m.port == n.port) {
                bail!("port {} podany dwa razy", n.port);
            }
            for c in 0..n.channels {
                claim(n.first_track + c, &format!("port {}", n.port))?;
            }
        }
        if !(0.0..=1000.0).contains(&self.buffer_ms) {
            bail!("buffer_ms poza zakresem 0-1000");
        }
        Ok(())
    }

    /// The engine's input slots: local inputs first, then every network channel.
    pub fn slots(&self) -> Vec<Source> {
        let local = (0..self.local.len()).map(|index| Source::Local { index });
        let net = self.network.iter().flat_map(|n| {
            (0..n.channels).map(move |channel| Source::Net {
                port: n.port,
                channel,
            })
        });
        local.chain(net).collect()
    }

    /// For each track (0-based), the input slot that feeds it.
    pub fn track_slots(&self) -> [Option<usize>; TRACKS] {
        let mut tracks = [None; TRACKS];
        let mut slot = 0;
        for l in &self.local {
            tracks[l.track - 1] = Some(slot);
            slot += 1;
        }
        for n in &self.network {
            for c in 0..n.channels {
                tracks[n.first_track - 1 + c] = Some(slot);
                slot += 1;
            }
        }
        tracks
    }
}

impl Source {
    pub fn label(&self) -> String {
        match self {
            Source::Local { index } => format!("wejście {}", index + 1),
            Source::Net { port, channel } => format!("sieć :{port} kanał {}", channel + 1),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_session_maps_inputs_to_tracks() {
        let s = Session::default();
        s.validate().unwrap();
        let slots = s.slots();
        assert_eq!(slots.len(), 10);
        let t = s.track_slots();
        assert_eq!(t[0], Some(0));
        assert_eq!(slots[t[0].unwrap()], Source::Local { index: 0 });
        assert_eq!(
            slots[t[3].unwrap()],
            Source::Net {
                port: 9501,
                channel: 1
            }
        );
        assert_eq!(
            slots[t[9].unwrap()],
            Source::Net {
                port: 9504,
                channel: 1
            }
        );
        assert_eq!(t[10..], [None; 6]);
        // Stereo network pairs are panned apart, local inputs centred.
        assert_eq!((s.mix[0].pan, s.mix[2].pan, s.mix[3].pan), (0.0, -1.0, 1.0));
    }

    #[test]
    fn rejects_overlapping_or_out_of_range_tracks() {
        let mut s = Session::default();
        s.network[0].first_track = 2; // tracks 2-3, but 2 is local
        assert!(s.validate().unwrap_err().to_string().contains("zajęta"));
        let mut s = Session::default();
        s.network[3].first_track = 16; // tracks 16-17
        assert!(
            s.validate()
                .unwrap_err()
                .to_string()
                .contains("poza zakresem")
        );
        let mut s = Session::default();
        s.network[1].port = 9501;
        assert!(s.validate().is_err());
    }

    #[test]
    fn opens_creates_and_round_trips() {
        let dir = std::env::temp_dir().join(format!("recorder-session-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (mut s, created) = Session::open(&dir).unwrap();
        assert!(created);
        assert!(s.lanes.len() == TRACKS && s.lanes.iter().all(Vec::is_empty));
        s.mix[4].eq.bands[2].gain_db = -4.5;
        s.effects.reverb.time_s = 3.2;
        s.effects.returns[engine::REVERB].fader_db = -4.0;
        s.mix[2].fx_db[engine::DELAY] = -10.0;
        s.mix[3].comp.enabled = true;
        s.mix[3].comp.ratio = 6.0;
        s.mix[2].gate.enabled = true;
        s.mix[2].gate.threshold_db = -38.0;
        s.master.fader_db = -2.0;
        s.labels.push(Label {
            track: 2,
            at: 96_000,
            text: "wejście wokalu".into(),
        });
        s.takes.push(Take {
            number: 1,
            seconds: 12.5,
            tracks: vec![1, 3],
            start: 0,
            punch: None,
        });
        s.add_region(
            0,
            Region {
                take: 1,
                offset: 0,
                trim: None,
                source: None,
            },
        );
        s.save(&dir).unwrap();
        let (again, created) = Session::open(&dir).unwrap();
        assert!(!created);
        assert_eq!(again, s);
        // Hand-written files may leave out the optional parts.
        std::fs::write(
            dir.join(FILE),
            r#"{"network":[{"port":9600,"channels":1,"first_track":16}]}"#,
        )
        .unwrap();
        let (s, _) = Session::open(&dir).unwrap();
        assert_eq!((s.local.len(), s.buffer_ms), (0, 2.0));
        assert_eq!(s.mix.len(), TRACKS);
        // A partial mixer entry keeps the defaults for the rest.
        std::fs::write(
            dir.join(FILE),
            r#"{"mix":[{"fader_db":-3.0,"eq":{"graphic":[1,2,3,4,5,6,7,8,9,10]},"gate":{"enabled":true}}]}"#,
        )
        .unwrap();
        let (s, _) = Session::open(&dir).unwrap();
        assert_eq!(s.mix[0].fader_db, -3.0);
        assert_eq!(s.mix[0].eq.graphic[9], 10.0);
        assert_eq!(s.mix[0].eq.bands, engine::dsp::EqSettings::default().bands);
        assert!(s.mix[0].gate.enabled);
        assert_eq!(
            s.mix[0].gate.threshold_db,
            engine::dsp::gate::DEFAULT_THRESHOLD_DB
        );
        assert_eq!(s.mix[1], Strip::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn monitor_mixes_default_to_the_main_mix_without_own_tracks() {
        let mut s = Session::default();
        // Port 9502 feeds tracks 5-6.
        let g = s.monitor_gains(1);
        assert_eq!((g[0], g[3], g[4], g[5], g[6]), (1.0, 1.0, 0.0, 0.0, 1.0));
        s.set_send_db(1, 0, Some(-6.0));
        s.set_send_db(1, 4, Some(0.0)); // the musician wants to hear themselves too
        let g = s.monitor_gains(1);
        assert!((g[0] - 0.501).abs() < 0.001);
        assert_eq!((g[4], g[5]), (1.0, 0.0));
        // Other mixes are untouched; settings follow the port, not the list position.
        assert_eq!(s.monitor_gains(0)[0], 1.0);
        s.network.swap(0, 1);
        assert!((s.monitor_gains(0)[0] - 0.501).abs() < 0.001);
        s.set_send_db(0, 0, None);
        s.set_send_db(0, 4, None);
        assert!(s.monitors.is_empty());
        // Effect returns: 0 dB by default, corrected per mix.
        assert_eq!(s.monitor_return_gains(0), [1.0, 1.0]);
        s.set_return_db(0, engine::DELAY, Some(FADER_MIN_DB));
        assert_eq!(s.monitor_return_gains(0), [1.0, 0.0]);
        assert_eq!(s.monitors[0].sends, vec![None; 0]);
        s.set_return_db(0, engine::DELAY, None);
        assert!(s.monitors.is_empty());
    }

    #[test]
    fn tracks_play_their_blocks_on_the_timeline() {
        let take = |number, tracks: Vec<usize>, start| Take {
            number,
            seconds: 2.0,
            tracks,
            start,
            punch: None,
        };
        let mut s = Session {
            takes: vec![
                take(1, vec![1, 2], 0),
                take(2, vec![3], 48_000),
                take(3, vec![1], 0),
            ],
            lanes: Vec::new(),
            ..Session::default()
        };
        // An older file without `clips`: every track plays its latest recording.
        s.complete_lanes();
        let numbers = |s: &Session, t: usize| s.lanes[t].iter().map(|r| r.take).collect::<Vec<_>>();
        assert_eq!(numbers(&s, 0), [3]);
        assert_eq!(numbers(&s, 1), [1]);
        assert_eq!(numbers(&s, 2), [2]);
        assert!(s.lanes[3].is_empty());
        assert_eq!(s.length(48_000), 3 * 48_000);
        let dir = Path::new("/s");
        let clips = s.engine_clips(dir, 3, 48_000);
        let seg = |c: &Option<Clip>| c.as_ref().unwrap().segments[0].clone();
        assert_eq!(seg(&clips[0]).path, dir.join("take-003/track-01.wav"));
        assert_eq!(seg(&clips[2]).start, 48_000);
        assert_eq!((seg(&clips[2]).from, seg(&clips[2]).to), (48_000, 144_000));
        assert!(clips[3].is_none());
        // Take 3 is still being written: track 1 has nothing to play yet.
        assert!(s.engine_clips(dir, 2, 48_000)[0].is_none());
        // A second block later on the track, moved by the user: both play.
        s.add_region(
            0,
            Region {
                take: 1,
                offset: 200_000,
                trim: None,
                source: None,
            },
        );
        let c = s.engine_clips(dir, 3, 48_000)[0].clone().unwrap();
        let got: Vec<_> = c.segments.iter().map(|g| (g.start, g.from, g.to)).collect();
        assert_eq!(got, [(0, 0, 96_000), (200_000, 200_000, 296_000)]);
        // A punch-in on top replaces only its range.
        s.takes.push(take(4, vec![1], 20_000));
        s.add_region(
            0,
            Region {
                take: 4,
                offset: 20_000,
                trim: Some((10_000, 40_000)),
                source: None,
            },
        );
        let c = s.engine_clips(dir, 4, 48_000)[0].clone().unwrap();
        let got: Vec<_> = c.segments.iter().map(|g| (g.from, g.to)).collect();
        assert_eq!(
            got,
            [
                (0, 30_000),
                (30_000, 60_000),
                (60_000, 96_000),
                (200_000, 296_000)
            ]
        );
        // Blocks of takes that did not record the track are dropped.
        s.lanes[1].push(Region {
            take: 2,
            offset: 0,
            trim: None,
            source: None,
        });
        for track in [2, 0, 17] {
            s.labels.push(Label {
                track,
                at: 0,
                text: "x".into(),
            });
        }
        s.complete_lanes();
        assert_eq!(numbers(&s, 1), [1]);
        // Labels of tracks that do not exist (hand-edited files) are dropped.
        assert_eq!(s.labels.len(), 1);
        // Clearing keeps the inputs only.
        let c = s.cleared();
        assert!(c.takes.is_empty() && c.lanes.iter().all(Vec::is_empty));
        assert!(c.labels.is_empty());
        assert_eq!((c.local.len(), c.network.len()), (2, 4));
        assert_eq!(c.mix.len(), TRACKS);
    }

    #[test]
    fn blocks_are_copied_pasted_and_duplicated() {
        let mut s = Session {
            takes: vec![Take {
                number: 1,
                seconds: 1.0,
                tracks: vec![1, 2],
                start: 0,
                punch: None,
            }],
            ..Session::default()
        };
        for k in 0..2 {
            s.add_region(
                k,
                Region {
                    take: 1,
                    offset: 1000,
                    ..Region::default()
                },
            );
        }
        let sr = 48_000;
        // Duplicating puts the copy right after the block.
        assert_eq!(s.duplicate(0, 0, sr), Some(1));
        assert_eq!(s.span(&s.lanes[0][1], sr), (49_000, 97_000));
        // A block pasted to another track still plays its own file.
        let clip = s.copy_blocks(&[(0, 0)]);
        assert_eq!(s.paste(&clip, Some(4), 100_000, sr), [(4, 0)]);
        assert_eq!(s.lanes[4][0].source, Some(1));
        assert_eq!(s.span(&s.lanes[4][0], sr), (100_000, 148_000));
        let c = s.engine_clips(Path::new("/s"), 1, sr);
        let seg = &c[4].as_ref().unwrap().segments[0];
        assert_eq!(seg.path, Path::new("/s/take-001/track-01.wav"));
        // A whole take keeps its tracks and their distance.
        let both = s.copy_blocks(&[(0, 0), (1, 0)]);
        assert_eq!(s.paste(&both, Some(7), 200_000, sr), [(0, 2), (1, 1)]);
        assert_eq!(s.lanes[1][1].source, None);
        assert_eq!(s.span(&s.lanes[1][1], sr).0, 200_000);
        // It survives saving (the source is kept) and checking.
        s.complete_lanes();
        assert_eq!(s.lanes[4].len(), 1);
    }

    #[test]
    fn blocks_are_split_cut_cropped_and_trimmed() {
        let sr = 48_000;
        let mut s = Session {
            takes: vec![Take {
                number: 1,
                seconds: 1.0,
                tracks: vec![1, 2],
                start: 0,
                punch: None,
            }],
            ..Session::default()
        };
        let block = Region {
            take: 1,
            offset: 1000,
            ..Region::default()
        };
        s.add_region(0, block);
        s.add_region(1, block);
        let spans =
            |s: &Session, k: usize| s.lanes[k].iter().map(|r| s.span(r, sr)).collect::<Vec<_>>();
        // A split block plays as before: one piece for the engine.
        assert!(s.split_block(0, 0, 10_000, sr));
        assert!(!s.split_block(0, 0, 20_000, sr));
        assert_eq!(spans(&s, 0), [(1000, 10_000), (10_000, 49_000)]);
        let c = s.engine_clips(Path::new("/s"), 1, sr);
        let segs = &c[0].as_ref().unwrap().segments;
        assert_eq!(segs.len(), 1);
        assert_eq!((segs[0].from, segs[0].to), (1000, 49_000));
        // Cutting a range out of both tracks leaves what is around it.
        s.cut(0..=1, 20_000, 30_000, sr);
        assert_eq!(
            spans(&s, 0),
            [(1000, 10_000), (10_000, 20_000), (30_000, 49_000)]
        );
        assert_eq!(spans(&s, 1), [(1000, 20_000), (30_000, 49_000)]);
        // Copying a range takes the parts inside it.
        let parts = s.copy_range(1..=1, 15_000, 35_000, sr);
        let got: Vec<_> = parts.iter().map(|(k, r)| (*k, s.span(r, sr))).collect();
        assert_eq!(got, [(1, (15_000, 20_000)), (1, (30_000, 35_000))]);
        // Cropping keeps only the range; the rows outside are left alone.
        s.crop(1..=1, 5000, 40_000, sr);
        assert_eq!(spans(&s, 1), [(5000, 20_000), (30_000, 40_000)]);
        assert_eq!(s.lanes[0].len(), 3);
        // Dragging the edges trims, but not past the recording.
        let r = s.with_edges(&s.lanes[1][0], 0, 25_000, sr).unwrap();
        assert_eq!(s.span(&r, sr), (1000, 25_000));
        assert!(s.with_edges(&r, 60_000, 70_000, sr).is_none());
        // Splitting at a point splits every block there.
        s.split_at(0..=1, 35_000, sr);
        assert_eq!(spans(&s, 1)[1..], [(30_000, 35_000), (35_000, 40_000)]);
    }

    #[test]
    fn a_block_with_its_start_cut_off_moves_to_the_timelines_start() {
        let sr = 48_000;
        let mut s = Session {
            takes: vec![Take {
                number: 1,
                seconds: 1.0,
                tracks: vec![1],
                start: 0,
                punch: None,
            }],
            ..Session::default()
        };
        s.add_region(
            0,
            Region {
                take: 1,
                ..Region::default()
            },
        );
        // Select the beginning, split there and delete it.
        s.split_at(0..=0, 20_000, sr);
        s.lanes[0].remove(0);
        assert_eq!(s.span(&s.lanes[0][0], sr), (20_000, 48_000));
        // The rest moves earlier, as far as the timeline's start.
        s.move_blocks(&[(0, 0)], -15_000, sr);
        assert_eq!(s.span(&s.lanes[0][0], sr), (5000, 33_000));
        s.move_blocks(&[(0, 0)], -1_000_000, sr);
        assert_eq!(s.span(&s.lanes[0][0], sr), (0, 28_000));
        assert_eq!(s.lanes[0][0].offset, -20_000);
        // The engine plays the file from its frame 20000 at the timeline's start.
        let c = s.engine_clips(Path::new("/s"), 1, sr);
        let seg = &c[0].as_ref().unwrap().segments[0];
        assert_eq!((seg.start, seg.from, seg.to), (-20_000, 0, 28_000));
        // It survives saving.
        let json = serde_json::to_string(&s).unwrap();
        let again: Session = serde_json::from_str(&json).unwrap();
        assert_eq!(again.lanes[0][0].offset, -20_000);
    }

    #[test]
    fn older_files_with_clips_and_punch_ins_become_blocks() {
        let json = r#"{"takes":[
            {"number":1,"seconds":2.0,"tracks":[1],"start":0},
            {"number":2,"seconds":2.0,"tracks":[1],"start":0,
             "punch":{"from":30000,"to":60000,"over":[1]}}],
            "clips":[2,null]}"#;
        let mut s: Session = serde_json::from_str(json).unwrap();
        s.complete_lanes();
        assert_eq!(
            s.lanes[0],
            [
                Region {
                    take: 1,
                    offset: 0,
                    trim: None,
                    source: None
                },
                Region {
                    take: 2,
                    offset: 0,
                    trim: Some((30_000, 60_000)),
                    source: None
                }
            ]
        );
        assert!(!serde_json::to_string(&s).unwrap().contains("\"clips\""));
    }

    #[test]
    fn a_track_is_copied_to_a_free_track_and_the_copy_removed() {
        let mut s = Session {
            takes: vec![Take {
                number: 1,
                seconds: 1.0,
                tracks: vec![3],
                start: 0,
                punch: None,
            }],
            ..Session::default()
        };
        s.add_region(
            2,
            Region {
                take: 1,
                offset: 500,
                ..Region::default()
            },
        );
        s.labels.push(Label {
            track: 3,
            at: 700,
            text: "refren".into(),
        });
        s.mix[2].pan = -0.5;
        s.set_send_db(0, 2, Some(-6.0));
        // Tracks 1-10 have inputs: the copy goes to track 11 and plays track 3's file.
        assert_eq!(s.duplicate_track(2), Some(10));
        assert_eq!(s.copy_of[10], Some(3));
        assert_eq!(s.lanes[10][0].source, Some(3));
        assert_eq!(s.lanes[10][0].offset, 500);
        assert_eq!(s.mix[10].pan, -0.5);
        assert_eq!(s.send_db(0, 10), -6.0);
        assert!(s.labels.iter().any(|l| l.track == 11 && l.text == "refren"));
        let c = s.engine_clips(Path::new("/s"), 1, 48_000);
        assert_eq!(c[10], c[2]);
        // A copy of the copy still plays track 3's recording.
        assert_eq!(s.duplicate_track(10), Some(11));
        assert_eq!(s.lanes[11][0].source, Some(3));
        assert_eq!(s.copy_of[11], Some(3));
        // The copy survives saving.
        let json = serde_json::to_string(&s).unwrap();
        let mut again: Session = serde_json::from_str(&json).unwrap();
        again.complete_lanes();
        assert_eq!(again.copy_of[10], Some(3));
        // Removing it frees the track; the original stays.
        assert!(s.remove_copy(10));
        assert!(s.lanes[10].is_empty() && s.copy_of[10].is_none());
        assert!(!s.labels.iter().any(|l| l.track == 11));
        assert_eq!(s.mix[10], Strip::default());
        assert_eq!(s.send_db(0, 10), 0.0);
        assert_eq!(s.lanes[2].len(), 1);
        assert!(!s.remove_copy(2));
        // Without free tracks there is no copy.
        for _ in 0..TRACKS {
            s.duplicate_track(2);
        }
        assert_eq!(s.duplicate_track(2), None);
        assert!(s.copy_of[10..].iter().all(Option::is_some));
        // A session without copies does not mention them.
        assert!(
            !serde_json::to_string(&Session::default())
                .unwrap()
                .contains("copy_of")
        );
    }

    #[test]
    fn bars_follow_the_tempo() {
        const SR: u32 = 48_000;
        let t = |bpm, beats_per_bar| TempoSetting { bpm, beats_per_bar };
        // 120 BPM in 4/4: a beat is 24000 frames, a bar 96000.
        let four = t(120.0, 4);
        assert_eq!(four.bar_beat(0, SR), (1, 1));
        assert_eq!(four.bar_beat(23_999, SR), (1, 1));
        assert_eq!(four.bar_beat(24_000, SR), (1, 2));
        assert_eq!(four.bar_beat(96_000 * 16 + 48_000, SR), (17, 3));
        assert_eq!(four.nearest_bar(47_999, SR), 0);
        assert_eq!(four.nearest_bar(48_001, SR), 96_000);
        // Bars between frames: a snapped position is the first beat of its bar and stays.
        for t in [t(133.333, 3), t(97.31, 7), t(300.0, 1), t(20.0, 16)] {
            for bar in 0..2000u64 {
                let start = bar as f64 * t.beats_per_bar as f64 * 60.0 / t.bpm * SR as f64;
                let at = t.nearest_bar(start as u64 + 100, SR);
                assert_eq!(at, start.round() as u64);
                assert_eq!(t.bar_beat(at, SR), (bar + 1, 1));
                assert_eq!(t.nearest_bar(at, SR), at);
            }
        }
        // Lines thin out: beats, bars, then 2, 4, 8… bars.
        let steps = [10.0, 9.0, 2.5, 2.0, 1.0, 0.3].map(|px| four.grid_step(px, 10.0));
        assert_eq!(steps, [1, 4, 4, 8, 16, 64]);
        assert_eq!(t(120.0, 3).grid_step(2.0, 10.0), 6);
    }

    #[test]
    fn snapping_is_a_session_setting() {
        // Sessions from before the grid show it and do not snap.
        let mut s: Session = serde_json::from_str("{}").unwrap();
        assert!(s.grid.show && !s.grid.snap);
        assert_eq!(s.snapped(90_000, 48_000), 90_000);
        s.grid.snap = true;
        assert_eq!(s.snapped(90_000, 48_000), 96_000);
        let again: Session = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(again.grid, s.grid);
        assert_eq!(s.cleared().grid, s.grid);
    }

    #[test]
    fn tracks_are_named() {
        let mut s = Session::default();
        s.set_name(0, "  Wokal Ani  ");
        s.set_name(1, &"x".repeat(100));
        s.set_name(12, "pusta");
        assert_eq!(s.names[0].as_deref(), Some("Wokal Ani"));
        assert_eq!(
            s.names[1].as_ref().map(|n| n.chars().count()),
            Some(NAME_MAX)
        );
        // An empty name brings back the default one.
        s.set_name(1, "   ");
        assert_eq!(s.names[1], None);
        // A named track without an input is not free for a copy.
        assert_eq!(s.free_track(), Some(10));
        s.set_name(10, "chórki");
        assert_eq!(s.free_track(), Some(11));
        // Names survive saving; hand-edited ones are tidied.
        let json = serde_json::to_string(&s).unwrap();
        let mut again: Session = serde_json::from_str(&json).unwrap();
        again.complete_lanes();
        assert_eq!(again.names, s.names);
        let mut odd: Session = serde_json::from_str(r#"{"names":[" ", " Bas "]}"#).unwrap();
        // Sessions from before the tempo get 120 BPM in 4/4.
        assert_eq!(odd.tempo, TempoSetting::default());
        odd.complete_lanes();
        assert_eq!(odd.names[..2], [None, Some("Bas".into())]);
        assert_eq!(odd.names.len(), TRACKS);
        // Clearing keeps the names of inputs only.
        let c = s.cleared();
        assert_eq!(c.names[0].as_deref(), Some("Wokal Ani"));
        assert_eq!(c.names[10], None);
        assert!(
            !serde_json::to_string(&Session::default())
                .unwrap()
                .contains("names")
        );
    }
}
