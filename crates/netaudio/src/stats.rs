//! Counters shared between the audio thread, network threads and the UI. Lock-free.

use std::sync::atomic::{AtomicI64, AtomicU64, Ordering::Relaxed};

#[derive(Default)]
pub struct Stats {
    // Network receive thread.
    pub packets: AtomicU64,
    pub bytes: AtomicU64,
    /// Sequence gaps (packets that never came, as far as the receive thread knows).
    pub lost: AtomicU64,
    /// Packets that arrived out of order or twice.
    pub reordered: AtomicU64,
    pub malformed: AtomicU64,
    /// Packets dropped because the audio-thread queue was full.
    pub queue_full: AtomicU64,
    /// Last measured round trip, microseconds (0 = none yet).
    pub rtt_us: AtomicU64,
    // Network send thread / sending audio thread.
    pub sent_packets: AtomicU64,
    pub send_errors: AtomicU64,
    /// Blocks the audio thread could not queue for sending.
    pub send_overflow: AtomicU64,
    // Receiving audio thread.
    /// Packets that came after their frames had already been played.
    pub late: AtomicU64,
    pub resyncs: AtomicU64,
    /// Output frames played while the buffer had no data for them.
    pub underrun_frames: AtomicU64,
    /// Stream frames filled in by loss concealment (lost, late or not yet arrived).
    pub concealed_frames: AtomicU64,
    /// Smoothed buffer fill, frames.
    pub fill: AtomicI64,
    /// Buffer target: jitter margin + sender block + receiver block, frames.
    pub target: AtomicI64,
    /// Playback rate deviation, parts per billion (sender clock vs. ours).
    pub ratio_ppb: AtomicI64,
    /// Current stream id (0 = idle).
    pub stream: AtomicU64,
    /// Nominal sample rate of the last received packet.
    pub rate: AtomicU64,
}

/// A plain copy of [`Stats`] for display.
#[derive(Clone, Copy, Debug, Default)]
pub struct StatsSnapshot {
    pub packets: u64,
    pub bytes: u64,
    pub lost: u64,
    pub reordered: u64,
    pub malformed: u64,
    pub queue_full: u64,
    pub rtt_us: u64,
    pub sent_packets: u64,
    pub send_errors: u64,
    pub send_overflow: u64,
    pub late: u64,
    pub resyncs: u64,
    pub underrun_frames: u64,
    pub concealed_frames: u64,
    pub fill: i64,
    pub target: i64,
    pub ratio_ppb: i64,
    pub stream: u64,
    pub rate: u64,
}

impl Stats {
    pub fn snapshot(&self) -> StatsSnapshot {
        StatsSnapshot {
            packets: self.packets.load(Relaxed),
            bytes: self.bytes.load(Relaxed),
            lost: self.lost.load(Relaxed),
            reordered: self.reordered.load(Relaxed),
            malformed: self.malformed.load(Relaxed),
            queue_full: self.queue_full.load(Relaxed),
            rtt_us: self.rtt_us.load(Relaxed),
            sent_packets: self.sent_packets.load(Relaxed),
            send_errors: self.send_errors.load(Relaxed),
            send_overflow: self.send_overflow.load(Relaxed),
            late: self.late.load(Relaxed),
            resyncs: self.resyncs.load(Relaxed),
            underrun_frames: self.underrun_frames.load(Relaxed),
            concealed_frames: self.concealed_frames.load(Relaxed),
            fill: self.fill.load(Relaxed),
            target: self.target.load(Relaxed),
            ratio_ppb: self.ratio_ppb.load(Relaxed),
            stream: self.stream.load(Relaxed),
            rate: self.rate.load(Relaxed),
        }
    }

    pub(crate) fn add(c: &AtomicU64, n: u64) {
        c.fetch_add(n, Relaxed);
    }
}
