//! Which moment of a remote clock was playing at a given local frame. Lets a node stamp
//! its input with the position of the mix the musician was hearing (`heard`).

use crate::receiver::Playout;

const LEN: usize = 256;

#[derive(Clone, Copy)]
struct Entry {
    local: u64,
    playout: Option<Playout>,
}

/// Fixed-size history of per-block playout positions. Audio-thread safe (no allocation
/// after construction).
pub struct PlayoutHistory {
    entries: Box<[Entry; LEN]>,
    next: usize,
    len: usize,
}

impl Default for PlayoutHistory {
    fn default() -> Self {
        Self::new()
    }
}

impl PlayoutHistory {
    pub fn new() -> PlayoutHistory {
        PlayoutHistory {
            entries: Box::new(
                [Entry {
                    local: 0,
                    playout: None,
                }; LEN],
            ),
            next: 0,
            len: 0,
        }
    }

    /// Records the block that starts at local frame `local`. Blocks must come in order.
    pub fn record(&mut self, local: u64, playout: Option<Playout>) {
        self.entries[self.next] = Entry { local, playout };
        self.next = (self.next + 1) % LEN;
        self.len = (self.len + 1).min(LEN);
    }

    /// The remote position that was being played at local frame `local`, if known.
    pub fn remote_at(&self, local: u64) -> Option<f64> {
        for back in 1..=self.len {
            let e = &self.entries[(self.next + LEN - back) % LEN];
            if e.local <= local {
                let p = e.playout?;
                return Some(p.pos + (local - e.local) as f64 * p.ratio);
            }
        }
        None
    }

    /// `heard` for an input frame captured at local frame `local`, with `latency` frames
    /// of round-trip (output + input) latency: the musician played it while hearing what we
    /// output `latency` frames earlier. `packet::UNKNOWN` if not known (also before the
    /// remote clock's frame 0).
    pub fn heard(&self, local: u64, latency: u64) -> u64 {
        local
            .checked_sub(latency)
            .and_then(|t| self.remote_at(t))
            .filter(|p| *p >= 0.0)
            .map_or(crate::packet::UNKNOWN, |p| p.round() as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_local_frames_through_the_rate() {
        let mut h = PlayoutHistory::new();
        h.record(0, None);
        h.record(
            64,
            Some(Playout {
                pos: 1000.0,
                ratio: 1.5,
                heard: None,
            }),
        );
        h.record(
            128,
            Some(Playout {
                pos: 1096.0,
                ratio: 1.0,
                heard: None,
            }),
        );
        assert_eq!(h.remote_at(10), None);
        assert_eq!(h.remote_at(64), Some(1000.0));
        assert_eq!(h.remote_at(74), Some(1015.0));
        assert_eq!(h.remote_at(130), Some(1098.0));
        assert_eq!(h.heard(140, 10), 1098);
        assert_eq!(h.heard(5, 10), crate::packet::UNKNOWN);
    }

    #[test]
    fn forgets_old_blocks() {
        let mut h = PlayoutHistory::new();
        for b in 0..1000u64 {
            h.record(
                b * 64,
                Some(Playout {
                    pos: b as f64 * 64.0,
                    ratio: 1.0,
                    heard: None,
                }),
            );
        }
        assert_eq!(h.remote_at(999 * 64 + 3), Some(999.0 * 64.0 + 3.0));
        assert_eq!(h.remote_at(100), None);
    }
}
