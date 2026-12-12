//! Low-latency, uncompressed audio over UDP for music sessions on a LAN.
//!
//! Protocol and design: `docs/PROTOCOL.md`. Everything that runs in an audio callback
//! ([`SendQueue::push`], [`Receiver::push`], [`Receiver::process`], [`PlayoutHistory`])
//! is allocation- and lock-free; sockets live in [`SendWorker`] / [`RecvWorker`] threads.

pub mod history;
pub mod interp;
pub mod net;
pub mod packet;
pub mod receiver;
pub mod stats;

pub use history::PlayoutHistory;
pub use net::{
    RecvWorker, SendQueue, SendWorker, SenderConfig, random_stream_id, receiver_link, sender,
    set_low_latency,
};
pub use packet::{AudioChunk, SampleFormat, UNKNOWN};
pub use receiver::{Playout, Receiver, ReceiverConfig};
pub use stats::{Stats, StatsSnapshot};

#[cfg(test)]
mod tests;
