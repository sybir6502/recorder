//! Low-latency, uncompressed audio over UDP for music sessions on a LAN.
//!
//! Protocol and design: `docs/PROTOCOL.md`. Everything that runs in an audio callback
//! ([`SendQueue::push`], [`Receiver::push`], [`Receiver::process`], [`PlayoutHistory`])
//! is allocation- and lock-free; sockets live in [`SendWorker`] / [`RecvWorker`] threads,
//! which can run with real-time priority ([`rt`]).

pub mod conceal;
pub mod history;
pub mod interp;
pub mod net;
pub mod packet;
pub mod receiver;
pub mod rt;
pub mod stats;

pub use history::PlayoutHistory;
pub use net::{
    Peer, RecvWorker, SendQueue, SendWorker, SenderConfig, random_stream_id, receiver_link, sender,
    set_low_latency,
};
pub use packet::{
    AudioChunk, CUT_OFF, Control, Hello, MAX_TRACKS, Name, SampleFormat, TRACK_ACTIVE, TRACK_OWN,
    TrackInfo, Tracks, UNKNOWN, cut_code, encode_hello, encode_tracks,
};
pub use receiver::{Playout, Receiver, ReceiverConfig};
pub use rt::{Realtime, promote_current_thread};
pub use stats::{Stats, StatsSnapshot};

#[cfg(test)]
mod tests;
