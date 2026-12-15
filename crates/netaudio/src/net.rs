//! Network threads. The audio thread only touches the lock-free queues on its side:
//! [`SendQueue`] for outgoing blocks and an `rtrb::Consumer<AudioChunk>` for incoming
//! packets (fed to a [`crate::Receiver`]).

use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle, Thread};
use std::time::{Duration, Instant};

use crate::packet::{
    self, AudioChunk, AudioHeader, Control, Decoded, MAX_DATAGRAM, SampleFormat, UNKNOWN,
};
use crate::rt::Realtime;
use crate::stats::Stats;

/// Nanoseconds of a process-wide monotonic clock (for ping round trips).
pub fn now_ns() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    EPOCH.get_or_init(Instant::now).elapsed().as_nanos() as u64
}

/// A stream id that differs between runs (not cryptographic).
pub fn random_stream_id() -> u32 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos()),
    );
    h.write_u32(std::process::id());
    (h.finish() as u32).max(1)
}

/// Marks the socket's traffic as low-latency (DSCP EF) so switches and the kernel can
/// prioritise it. Best effort.
pub fn set_low_latency(socket: &UdpSocket) {
    let s = socket2::SockRef::from(socket);
    let _ = s.set_tos_v4(0xB8);
    let _ = s.set_send_buffer_size(1 << 20);
    let _ = s.set_recv_buffer_size(1 << 20);
}

/// The address of the other end of a connection, learned from its packets: a receiver
/// that follows a stream notes where it comes from ([`RecvWorker::with_peer`]), and a
/// sender can answer there ([`SendWorker::to_peer`]). Lock-free; IPv4 only.
#[derive(Debug, Default)]
pub struct Peer(AtomicU64);

const PEER_SET: u64 = 1 << 48;

impl Peer {
    /// The last address noted, if any.
    pub fn get(&self) -> Option<SocketAddr> {
        let v = self.0.load(Relaxed);
        (v & PEER_SET != 0).then(|| {
            let ip = Ipv4Addr::from(((v >> 16) & 0xFFFF_FFFF) as u32);
            SocketAddr::V4(SocketAddrV4::new(ip, v as u16))
        })
    }

    /// Notes an address (IPv6 addresses are ignored).
    pub fn set(&self, addr: SocketAddr) {
        if let SocketAddr::V4(a) = addr {
            let v = PEER_SET | (u32::from(*a.ip()) as u64) << 16 | a.port() as u64;
            self.0.store(v, Relaxed);
        }
    }

    /// Forgets the address.
    pub fn clear(&self) {
        self.0.store(0, Relaxed);
    }
}

#[derive(Clone, Copy, Debug)]
pub struct SenderConfig {
    pub stream: u32,
    pub channels: usize,
    pub sample_rate: u32,
    pub format: SampleFormat,
    /// Largest block the audio thread will push (JACK's maximum buffer size).
    pub max_block_frames: usize,
    /// Where packets go (unless the worker follows a [`Peer`]).
    pub dest: SocketAddr,
    /// Send a ping this often to measure the round trip (`None` = never).
    pub ping_every: Option<Duration>,
}

#[derive(Clone, Copy)]
struct BlockMeta {
    timestamp: u64,
    heard: u64,
    frames: u32,
}

/// Audio-thread end of a sender.
pub struct SendQueue {
    channels: usize,
    samples: rtrb::Producer<f32>,
    meta: rtrb::Producer<BlockMeta>,
    worker: Arc<OnceLock<Thread>>,
    stats: Arc<Stats>,
}

impl SendQueue {
    /// Queues one block: `inputs[c][..frames]` for each stream channel (missing channels are
    /// sent as silence). Returns `false` if the queue was full (block dropped).
    /// Audio-thread safe.
    pub fn push(&mut self, timestamp: u64, heard: u64, inputs: &[&[f32]], frames: usize) -> bool {
        let n = frames * self.channels;
        if frames == 0 || self.meta.slots() == 0 || self.samples.slots() < n {
            Stats::add(&self.stats.send_overflow, 1);
            return false;
        }
        let Ok(mut chunk) = self.samples.write_chunk(n) else {
            return false;
        };
        let (a, b) = chunk.as_mut_slices();
        let channels = self.channels;
        let src = (0..frames).flat_map(|f| {
            (0..channels).map(move |c| inputs.get(c).and_then(|i| i.get(f)).copied())
        });
        for (d, s) in a.iter_mut().chain(b.iter_mut()).zip(src) {
            *d = s.unwrap_or(0.0);
        }
        chunk.commit_all();
        let _ = self.meta.push(BlockMeta {
            timestamp,
            heard,
            frames: frames as u32,
        });
        if let Some(t) = self.worker.get() {
            t.unpark();
        }
        true
    }
}

/// Network-thread end of a sender: packetizes queued blocks and sends them.
pub struct SendWorker {
    cfg: SenderConfig,
    socket: UdpSocket,
    samples: rtrb::Consumer<f32>,
    meta: rtrb::Consumer<BlockMeta>,
    worker: Arc<OnceLock<Thread>>,
    stats: Arc<Stats>,
    peer: Option<Arc<Peer>>,
    seq: u32,
    block: Vec<f32>,
    packet: Vec<f32>,
    buf: Vec<u8>,
}

pub fn sender(cfg: SenderConfig, socket: UdpSocket, stats: Arc<Stats>) -> (SendQueue, SendWorker) {
    // About a quarter of a second of buffering between the threads.
    let blocks = (cfg.sample_rate as usize / 4 / cfg.max_block_frames.max(1)).max(16);
    let (sp, sc) = rtrb::RingBuffer::new(blocks * cfg.max_block_frames * cfg.channels);
    let (mp, mc) = rtrb::RingBuffer::new(blocks);
    let worker = Arc::new(OnceLock::new());
    (
        SendQueue {
            channels: cfg.channels,
            samples: sp,
            meta: mp,
            worker: worker.clone(),
            stats: stats.clone(),
        },
        SendWorker {
            cfg,
            socket,
            samples: sc,
            meta: mc,
            worker,
            stats,
            peer: None,
            seq: 0,
            block: Vec::new(),
            packet: Vec::new(),
            buf: vec![0; MAX_DATAGRAM],
        },
    )
}

/// Starts `body` in a new thread that first asks for real-time priority (see
/// [`crate::rt`]); waits for that outcome.
fn spawn_realtime(
    name: &str,
    priority: u8,
    body: impl FnOnce() + Send + 'static,
) -> std::io::Result<(JoinHandle<()>, Result<Realtime, String>)> {
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = thread::Builder::new().name(name.into()).spawn(move || {
        let _ = tx.send(crate::rt::promote_current_thread(priority));
        body();
    })?;
    let outcome = rx
        .recv()
        .unwrap_or_else(|_| Err("thread ended early".into()));
    Ok((handle, outcome))
}

impl SendWorker {
    pub fn spawn(self, stop: Arc<AtomicBool>) -> std::io::Result<JoinHandle<()>> {
        thread::Builder::new()
            .name("netaudio-send".into())
            .spawn(move || self.run(&stop))
    }

    /// Like [`SendWorker::spawn`], but the thread asks for real-time priority first (it
    /// runs either way). Use a priority below the audio thread's.
    pub fn spawn_realtime(
        self,
        stop: Arc<AtomicBool>,
        priority: u8,
    ) -> std::io::Result<(JoinHandle<()>, Result<Realtime, String>)> {
        spawn_realtime("netaudio-send", priority, move || self.run(&stop))
    }

    /// Sends to the address `peer` holds instead of `SenderConfig::dest`; while it holds
    /// none, blocks are dropped. Use it to answer whoever sends to a [`RecvWorker`] that
    /// notes its peer.
    pub fn to_peer(mut self, peer: Arc<Peer>) -> Self {
        self.peer = Some(peer);
        self
    }

    fn dest(&self) -> Option<SocketAddr> {
        match &self.peer {
            Some(p) => p.get(),
            None => Some(self.cfg.dest),
        }
    }

    pub fn run(mut self, stop: &AtomicBool) {
        let _ = self.worker.set(thread::current());
        let mut last_ping = Instant::now() - Duration::from_secs(3600);
        let mut ping_seq = 0u32;
        while !stop.load(Relaxed) {
            let mut busy = false;
            while let Ok(meta) = self.meta.pop() {
                busy = true;
                self.send_block(meta);
            }
            if let Some(every) = self.cfg.ping_every
                && last_ping.elapsed() >= every
            {
                last_ping = Instant::now();
                ping_seq = ping_seq.wrapping_add(1);
                let n = packet::encode_ping(self.cfg.stream, ping_seq, now_ns(), &mut self.buf);
                if let Some(dest) = self.dest() {
                    let _ = self.socket.send_to(&self.buf[..n], dest);
                }
            }
            if !busy {
                thread::park_timeout(Duration::from_millis(5));
            }
        }
    }

    fn send_block(&mut self, meta: BlockMeta) {
        let channels = self.cfg.channels;
        let frames = meta.frames as usize;
        let n = frames * channels;
        self.block.clear();
        if let Ok(chunk) = self.samples.read_chunk(n) {
            let (a, b) = chunk.as_slices();
            self.block.extend_from_slice(a);
            self.block.extend_from_slice(b);
            chunk.commit_all();
        } else {
            return;
        }
        let Some(dest) = self.dest() else {
            return;
        };
        let max = self.cfg.format.max_samples();
        // As many channels per packet as fit with the whole block; if even one channel
        // does not fit, split the block in time too.
        let group = (max / frames).clamp(1, channels);
        let span = frames.min(max / group);
        let mut f0 = 0;
        while f0 < frames {
            let fl = span.min(frames - f0);
            let mut c0 = 0;
            while c0 < channels {
                let cl = group.min(channels - c0);
                self.packet.clear();
                for f in f0..f0 + fl {
                    self.packet
                        .extend_from_slice(&self.block[f * channels + c0..][..cl]);
                }
                let heard = if f0 == 0 || meta.heard == UNKNOWN {
                    meta.heard
                } else {
                    meta.heard + f0 as u64
                };
                let h = AudioHeader {
                    stream: self.cfg.stream,
                    seq: self.seq,
                    timestamp: meta.timestamp + f0 as u64,
                    heard,
                    rate: self.cfg.sample_rate,
                    frames: fl as u16,
                    channels: channels as u8,
                    ch_first: c0 as u8,
                    ch_count: cl as u8,
                    format: self.cfg.format,
                    flags: if f0 + fl == frames && c0 + cl == channels {
                        packet::FLAG_BLOCK_END
                    } else {
                        0
                    },
                };
                self.seq = self.seq.wrapping_add(1);
                if let Some(len) = packet::encode_audio(&h, &self.packet, &mut self.buf) {
                    match self.socket.send_to(&self.buf[..len], dest) {
                        Ok(_) => Stats::add(&self.stats.sent_packets, 1),
                        Err(_) => Stats::add(&self.stats.send_errors, 1),
                    }
                }
                c0 += cl;
            }
            f0 += fl;
        }
    }
}

/// Network-thread end of a receiver: decodes datagrams, follows one stream, answers pings.
pub struct RecvWorker {
    socket: UdpSocket,
    out: rtrb::Producer<AudioChunk>,
    stats: Arc<Stats>,
    /// Pongs carrying this id are answers to our own pings.
    own_stream: Option<u32>,
    /// Silence after which another stream may take over.
    takeover: Duration,
    peer: Option<Arc<Peer>>,
    messages: Option<rtrb::Producer<Control>>,
}

pub fn receiver_link(
    socket: UdpSocket,
    own_stream: Option<u32>,
    stats: Arc<Stats>,
) -> (rtrb::Consumer<AudioChunk>, RecvWorker) {
    let (p, c) = rtrb::RingBuffer::new(512);
    (
        c,
        RecvWorker {
            socket,
            out: p,
            stats,
            own_stream,
            takeover: Duration::from_secs(1),
            peer: None,
            messages: None,
        },
    )
}

impl RecvWorker {
    /// Notes in `peer` the address the followed stream comes from.
    pub fn with_peer(mut self, peer: Arc<Peer>) -> Self {
        self.peer = Some(peer);
        self
    }

    /// Passes control messages ([`Control::Hello`], [`Control::Tracks`],
    /// [`Control::Transport`], [`Control::Announce`]) to the other end
    /// of `queue` (dropped while it is full). Make it a few messages deep.
    pub fn with_messages(mut self, queue: rtrb::Producer<Control>) -> Self {
        self.messages = Some(queue);
        self
    }

    pub fn spawn(self, stop: Arc<AtomicBool>) -> std::io::Result<JoinHandle<()>> {
        thread::Builder::new()
            .name("netaudio-recv".into())
            .spawn(move || self.run(&stop))
    }

    /// Like [`RecvWorker::spawn`], but the thread asks for real-time priority first (it
    /// runs either way). Use a priority below the audio thread's.
    pub fn spawn_realtime(
        self,
        stop: Arc<AtomicBool>,
        priority: u8,
    ) -> std::io::Result<(JoinHandle<()>, Result<Realtime, String>)> {
        spawn_realtime("netaudio-recv", priority, move || self.run(&stop))
    }

    pub fn run(mut self, stop: &AtomicBool) {
        let _ = self
            .socket
            .set_read_timeout(Some(Duration::from_millis(100)));
        let mut buf = vec![0u8; 65_536];
        let mut chunk = Box::new(AudioChunk::EMPTY);
        let mut current: Option<(u32, u32, Instant)> = None; // stream, next seq, last seen
        while !stop.load(Relaxed) {
            let (len, from) = match self.socket.recv_from(&mut buf) {
                Ok(r) => r,
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    continue;
                }
                Err(_) => continue, // e.g. ICMP port unreachable reported on Linux
            };
            match packet::decode(&buf[..len], &mut chunk) {
                Ok(Decoded::Audio) => {
                    let h = chunk.header;
                    let now = Instant::now();
                    match &mut current {
                        Some((s, next, seen)) if *s == h.stream => {
                            let d = h.seq.wrapping_sub(*next) as i32;
                            if d >= 0 {
                                Stats::add(&self.stats.lost, d as u64);
                                *next = h.seq.wrapping_add(1);
                            } else {
                                Stats::add(&self.stats.reordered, 1);
                            }
                            *seen = now;
                        }
                        Some((_, _, seen)) if now - *seen < self.takeover => continue,
                        _ => current = Some((h.stream, h.seq.wrapping_add(1), now)),
                    }
                    chunk.arrival_ns = now_ns();
                    if let Some(p) = &self.peer {
                        p.set(from);
                    }
                    self.stats.rate.store(h.rate as u64, Relaxed);
                    Stats::add(&self.stats.packets, 1);
                    Stats::add(&self.stats.bytes, len as u64);
                    if self.out.push(*chunk).is_err() {
                        Stats::add(&self.stats.queue_full, 1);
                    }
                }
                Ok(Decoded::Control(Control::Ping { stream, seq, sent })) => {
                    let mut b = [0u8; 32];
                    let n = packet::encode_pong(stream, seq, sent, &mut b);
                    let _ = self.socket.send_to(&b[..n], from);
                }
                Ok(Decoded::Control(Control::Pong { stream, sent, .. })) => {
                    if self.own_stream == Some(stream) {
                        let rtt = now_ns().saturating_sub(sent) / 1000;
                        self.stats.rtt_us.store(rtt.max(1), Relaxed);
                    }
                }
                Ok(Decoded::Control(
                    m @ (Control::Hello(_)
                    | Control::Tracks(_)
                    | Control::Announce(_)
                    | Control::Transport(_)
                    | Control::Tempo(_)
                    | Control::Sync(_)),
                )) => {
                    if let Some(q) = self.messages.as_mut() {
                        let _ = q.push(m);
                    }
                }
                Ok(Decoded::Ignored) => {}
                Err(_) => Stats::add(&self.stats.malformed, 1),
            }
        }
    }
}
