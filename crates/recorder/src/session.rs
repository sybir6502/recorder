//! A session: a directory with `session.json` (what goes to which track, the takes) and
//! the takes' WAV files.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use engine::{Master, Strip, TRACKS};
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
    /// Mixer settings of tracks 1-16 (missing: stereo network pairs panned apart).
    #[serde(default)]
    pub mix: Vec<Strip>,
    #[serde(default)]
    pub master: Master,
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
            mix: Vec::new(),
            master: Master::default(),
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

    /// Tracks fed by network input `net` (0-based).
    pub fn own_tracks(&self, net: usize) -> std::ops::Range<usize> {
        self.network
            .get(net)
            .map_or(0..0, |n| n.first_track - 1..n.first_track - 1 + n.channels)
    }

    /// Send gains of the monitor mix for network input `net`: the main mix without the
    /// musician's own tracks (they hear themselves locally).
    pub fn monitor_gains(&self, net: usize) -> [f32; TRACKS] {
        let own = self.own_tracks(net);
        std::array::from_fn(|t| if own.contains(&t) { 0.0 } else { 1.0 })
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
        s.master.fader_db = -2.0;
        s.takes.push(Take {
            number: 1,
            seconds: 12.5,
            tracks: vec![1, 3],
        });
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
            r#"{"mix":[{"fader_db":-3.0,"eq":{"graphic":[1,2,3,4,5,6,7,8,9,10]}}]}"#,
        )
        .unwrap();
        let (s, _) = Session::open(&dir).unwrap();
        assert_eq!(s.mix[0].fader_db, -3.0);
        assert_eq!(s.mix[0].eq.graphic[9], 10.0);
        assert_eq!(s.mix[0].eq.bands, engine::dsp::EqSettings::default().bands);
        assert_eq!(s.mix[1], Strip::default());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
