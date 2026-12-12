//! A session: a directory with `session.json` (what goes to which track, the takes) and
//! the takes' WAV files.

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
    /// Per track 1-16: the take whose recording it plays (`null`: none). Missing: each
    /// track plays its latest recording.
    #[serde(default)]
    pub clips: Vec<Option<u32>>,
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
            clips: Vec::new(),
            mix: Vec::new(),
            master: Master::default(),
            effects: Effects::default(),
            monitors: Vec::new(),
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
            s.complete_clips();
            Ok((s, false))
        } else {
            std::fs::create_dir_all(dir).with_context(|| format!("{dir:?}"))?;
            let s = Session::default();
            s.save(dir)?;
            Ok((s, true))
        }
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

    /// Gives every track its recording: older session files (without `clips`) play each
    /// track's latest take; unknown take numbers are dropped.
    pub fn complete_clips(&mut self) {
        while self.clips.len() < TRACKS {
            let track = self.clips.len();
            let latest = self.track_takes(track).map(|t| t.number).max();
            self.clips.push(latest);
        }
        self.clips.truncate(TRACKS);
        for track in 0..TRACKS {
            if self.clip(track).is_none() {
                self.clips[track] = None;
            }
        }
    }

    /// Takes that recorded `track` (0-based), oldest first.
    pub fn track_takes(&self, track: usize) -> impl Iterator<Item = &Take> {
        self.takes
            .iter()
            .filter(move |t| t.tracks.contains(&(track + 1)))
    }

    /// The take `track` (0-based) plays, if any.
    pub fn clip(&self, track: usize) -> Option<&Take> {
        let number = self.clips.get(track).copied().flatten()?;
        self.track_takes(track).find(|t| t.number == number)
    }

    /// The tracks' recordings for the engine, from takes numbered up to `playable`
    /// (later ones may still be being written).
    pub fn engine_clips(&self, dir: &Path, playable: u32) -> Vec<Option<Clip>> {
        (0..TRACKS)
            .map(|track| {
                let take = self.clip(track).filter(|t| t.number <= playable)?;
                Some(Clip {
                    path: engine::track_file(&engine::take_dir(dir, take.number), track),
                    start: take.start,
                })
            })
            .collect()
    }

    /// End of the last recording on the timeline, frames.
    pub fn length(&self, sample_rate: u32) -> u64 {
        (0..TRACKS)
            .filter_map(|t| self.clip(t))
            .map(|t| t.start + (t.seconds * sample_rate as f64) as u64)
            .max()
            .unwrap_or(0)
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
        s.mix[4].eq.bands[2].gain_db = -4.5;
        s.effects.reverb.time_s = 3.2;
        s.effects.returns[engine::REVERB].fader_db = -4.0;
        s.mix[2].fx_db[engine::DELAY] = -10.0;
        s.mix[3].comp.enabled = true;
        s.mix[3].comp.ratio = 6.0;
        s.mix[2].gate.enabled = true;
        s.mix[2].gate.threshold_db = -38.0;
        s.master.fader_db = -2.0;
        s.takes.push(Take {
            number: 1,
            seconds: 12.5,
            tracks: vec![1, 3],
            start: 0,
        });
        s.complete_clips();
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
    fn tracks_play_their_chosen_recordings_on_the_timeline() {
        let take = |number, tracks: Vec<usize>, start| Take {
            number,
            seconds: 2.0,
            tracks,
            start,
        };
        let mut s = Session {
            takes: vec![
                take(1, vec![1, 2], 0),
                take(2, vec![3], 48_000),
                take(3, vec![1], 0),
            ],
            ..Session::default()
        };
        // An older file without `clips`: every track plays its latest recording.
        s.clips.clear();
        s.complete_clips();
        assert_eq!(&s.clips[..4], &[Some(3), Some(1), Some(2), None]);
        assert_eq!(s.length(48_000), 3 * 48_000);
        let dir = Path::new("/s");
        let clips = s.engine_clips(dir, 3);
        assert_eq!(
            clips[0].as_ref().unwrap().path,
            dir.join("take-003/track-01.wav")
        );
        assert_eq!(clips[2].as_ref().unwrap().start, 48_000);
        assert!(clips[3].is_none());
        // Take 3 is still being written: track 1 has nothing to play yet.
        assert!(s.engine_clips(dir, 2)[0].is_none());
        // Going back to an older recording; a take that did not record the track is refused.
        s.clips[0] = Some(1);
        s.clips[1] = Some(2);
        s.complete_clips();
        assert_eq!(&s.clips[..2], &[Some(1), None]);
    }
}
