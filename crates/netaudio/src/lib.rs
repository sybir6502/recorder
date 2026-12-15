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
    Announce, AudioChunk, CUT_OFF, Control, DISCOVERY_PORT, Hello, INPUT_BUSY, InputInfo,
    MAX_INPUTS, MAX_TRACKS, Name, SampleFormat, Sync, TRACK_ACTIVE, TRACK_OWN, TRANSPORT_PLAYING,
    TRANSPORT_RECORDING, Tempo, TrackInfo, Tracks, Transport, UNKNOWN, cut_code, encode_announce,
    encode_hello, encode_sync, encode_tempo, encode_tracks, encode_transport,
};
pub use receiver::{Playout, Receiver, ReceiverConfig};
pub use rt::{Realtime, promote_current_thread};
pub use stats::{Stats, StatsSnapshot};

#[cfg(test)]
mod tests;
