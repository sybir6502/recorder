//! A thread that tells the network about the session, whatever the window does (a
//! minimized or hidden window is not redrawn on Wayland, so its loop cannot do this):
//! the announcement of the network inputs, broadcast once a second, and the transport
//! state and the tempo for the musicians streaming in.

use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use netaudio::{Announce, Name, Peer, Stats, Sync, Tempo, Transport};

/// How often the announcement goes out.
const ANNOUNCE_EVERY: Duration = Duration::from_secs(1);
/// How often the transport state goes to the musicians (and at once on a change).
const TRANSPORT_EVERY: Duration = Duration::from_millis(500);
/// An input counts as taken while packets came within this time.
const BUSY_FOR: Duration = Duration::from_secs(3);

/// A network input as the thread sees it.
pub struct Input {
    pub port: u16,
    pub channels: u8,
    pub stats: Arc<Stats>,
    pub peer: Arc<Peer>,
    /// The input's socket, for messages to whoever streams in.
    pub socket: UdpSocket,
}

/// The window's end: musicians' names to announce, and stopping the thread.
pub struct Announcer {
    names: Arc<Mutex<Vec<Name>>>,
    tempo: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Announcer {
    /// Starts the thread for project `name`; `None` when no socket could be made.
    pub fn start(
        name: &str,
        rate: u32,
        status: Arc<engine::Status>,
        inputs: Vec<Input>,
    ) -> Option<Announcer> {
        let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
        socket.set_broadcast(true).ok()?;
        let names = Arc::new(Mutex::new(vec![Name::EMPTY; inputs.len()]));
        let tempo = Arc::new(AtomicU64::new(pack(&Tempo::default())));
        let stop = Arc::new(AtomicBool::new(false));
        let mut state = State {
            name: Name::new(name),
            rate,
            status,
            inputs: inputs.into_iter().map(|i| (i, 0, None)).collect(),
            names: names.clone(),
            tempo: tempo.clone(),
            tempo_sent: None,
            socket,
            stream: netaudio::random_stream_id(),
            seq: 0,
            announced: None,
            transport: None,
        };
        let s = stop.clone();
        let thread = std::thread::Builder::new()
            .name("announce".into())
            .spawn(move || {
                while !s.load(Relaxed) {
                    state.tick(Instant::now());
                    std::thread::sleep(Duration::from_millis(50));
                }
            })
            .ok()?;
        Some(Announcer {
            names,
            tempo,
            stop,
            thread: Some(thread),
        })
    }

    /// The name of the musician on input `i`.
    pub fn set_name(&self, i: usize, name: Name) {
        if let Ok(mut names) = self.names.lock()
            && let Some(n) = names.get_mut(i)
        {
            *n = name;
        }
    }
}

impl Announcer {
    /// The session's tempo and metre; goes to the musicians at once.
    pub fn set_tempo(&self, bpm: f64, beats_per_bar: u8) {
        let t = Tempo::new(bpm, beats_per_bar, 0, 0);
        self.tempo.store(pack(&t), Relaxed);
    }
}

/// Tempo and metre in one atomic word (the grid starts at the timeline's start).
fn pack(t: &Tempo) -> u64 {
    ((t.bpm_milli as u64) << 8) | t.beats_per_bar as u64
}

fn unpack(word: u64, rate: u32) -> Tempo {
    Tempo::new((word >> 8) as f64 / 1000.0, (word & 0xFF) as u8, 0, rate)
}

impl Drop for Announcer {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct State {
    name: Name,
    rate: u32,
    status: Arc<engine::Status>,
    /// Inputs with their packet count and when it last grew.
    inputs: Vec<(Input, u64, Option<Instant>)>,
    names: Arc<Mutex<Vec<Name>>>,
    tempo: Arc<AtomicU64>,
    /// The tempo word sent last.
    tempo_sent: Option<u64>,
    socket: UdpSocket,
    stream: u32,
    seq: u32,
    announced: Option<Instant>,
    /// The transport state sent last, and when.
    transport: Option<(Transport, Instant)>,
}

impl State {
    fn tick(&mut self, now: Instant) {
        for (input, packets, last) in &mut self.inputs {
            let p = input.stats.packets.load(Relaxed);
            if p != *packets {
                *packets = p;
                *last = Some(now);
            }
        }
        let transport = self.transport_due(now);
        let tempo = self.tempo.load(Relaxed);
        // The tempo goes with the transport state, and at once when it changes.
        let tempo_due = transport.is_some() || self.tempo_sent != Some(tempo);
        let mut buf = [0u8; 64];
        if let Some(t) = transport {
            self.seq = self.seq.wrapping_add(1);
            let n = netaudio::encode_transport(self.stream, self.seq, &t, &mut buf);
            self.to_musicians(&buf[..n], now);
            // Where the timeline lies on the monitor mixes' clock, for nodes playing in
            // time (both read here: the offset only changes on a jump or an xrun).
            let offset = self.status.sync_offset.load(Relaxed);
            let sync = Sync {
                flags: t.flags,
                position: t.position,
                clock: t.position.wrapping_add(offset),
                rate: t.rate,
            };
            self.seq = self.seq.wrapping_add(1);
            let n = netaudio::encode_sync(self.stream, self.seq, &sync, &mut buf);
            self.to_musicians(&buf[..n], now);
        }
        if tempo_due {
            self.tempo_sent = Some(tempo);
            self.seq = self.seq.wrapping_add(1);
            let t = unpack(tempo, self.rate);
            let n = netaudio::encode_tempo(self.stream, self.seq, &t, &mut buf);
            self.to_musicians(&buf[..n], now);
        }
        if self
            .announced
            .is_none_or(|t| now.duration_since(t) >= ANNOUNCE_EVERY)
        {
            self.announced = Some(now);
            let a = self.announcement(now);
            self.seq = self.seq.wrapping_add(1);
            let mut buf = [0u8; netaudio::packet::MAX_DATAGRAM];
            let n = netaudio::encode_announce(self.stream, self.seq, &a, &mut buf);
            let to = SocketAddr::from(([255, 255, 255, 255], netaudio::DISCOVERY_PORT));
            let _ = self.socket.send_to(&buf[..n], to);
        }
    }

    /// Sends a message to every musician streaming in.
    fn to_musicians(&self, message: &[u8], now: Instant) {
        for (input, _, last) in &self.inputs {
            if busy(*last, now)
                && let Some(peer) = input.peer.get()
            {
                let _ = input.socket.send_to(message, peer);
            }
        }
    }

    /// The transport state, when it changed or is due again.
    fn transport_due(&mut self, now: Instant) -> Option<Transport> {
        let mut flags = 0;
        if self.status.playing.load(Relaxed) {
            flags |= netaudio::TRANSPORT_PLAYING;
        }
        if self.status.recording.load(Relaxed) {
            // Recording plays the timeline too.
            flags |= netaudio::TRANSPORT_RECORDING | netaudio::TRANSPORT_PLAYING;
        }
        let t = Transport {
            flags,
            position: self.status.timeline.load(Relaxed),
            rate: self.rate,
        };
        let due = self.transport.is_none_or(|(sent, when)| {
            sent.flags != t.flags || now.duration_since(when) >= TRANSPORT_EVERY
        });
        due.then(|| {
            self.transport = Some((t, now));
            t
        })
    }

    fn announcement(&self, now: Instant) -> Announce {
        let names = self.names.lock().map(|n| n.clone()).unwrap_or_default();
        let mut a = Announce {
            name: self.name,
            rate: self.rate,
            ..Announce::default()
        };
        for (k, (info, (input, _, last))) in a.inputs.iter_mut().zip(&self.inputs).enumerate() {
            info.port = input.port;
            info.channels = input.channels;
            if busy(*last, now) {
                info.flags |= netaudio::INPUT_BUSY;
                info.name = names.get(k).copied().unwrap_or_default();
            }
            a.count += 1;
        }
        a
    }
}

fn busy(last: Option<Instant>, now: Instant) -> bool {
    last.is_some_and(|t| now.duration_since(t) < BUSY_FOR)
}

#[cfg(test)]
mod tests {
    use super::*;
    use netaudio::packet::{Decoded, decode};
    use netaudio::{AudioChunk, Control};

    #[test]
    fn inputs_are_announced_without_the_window() {
        let listener = UdpSocket::bind("127.0.0.1:0").unwrap();
        listener
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let musician = listener.local_addr().unwrap();
        let status = Arc::new(engine::Status::default());
        let stats = Arc::new(Stats::default());
        let peer = Arc::new(Peer::default());
        peer.set(musician);
        let input = Input {
            port: 9501,
            channels: 2,
            stats: stats.clone(),
            peer,
            socket: UdpSocket::bind("127.0.0.1:0").unwrap(),
        };
        let mut s = State {
            name: Name::new("Próba"),
            rate: 48_000,
            status: status.clone(),
            inputs: vec![(input, 0, None)],
            names: Arc::new(Mutex::new(vec![Name::new("Ania")])),
            tempo: Arc::new(AtomicU64::new(pack(&Tempo::new(96.5, 3, 0, 0)))),
            tempo_sent: None,
            socket: UdpSocket::bind("127.0.0.1:0").unwrap(),
            stream: 1,
            seq: 0,
            announced: None,
            transport: None,
        };
        let t0 = Instant::now();
        // Nobody streams: the input is free.
        s.tick(t0);
        let a = s.announcement(t0);
        assert_eq!((a.count, a.inputs[0].port, a.inputs[0].flags), (1, 9501, 0));
        // Packets come: the input is taken by Ania, who gets the transport state.
        stats.packets.store(10, Relaxed);
        status.recording.store(true, Relaxed);
        status.timeline.store(48_000, Relaxed);
        status.sync_offset.store(1_000_000, Relaxed);
        s.tick(t0 + Duration::from_millis(100));
        let a = s.announcement(t0 + Duration::from_millis(100));
        assert_eq!(a.inputs[0].flags, netaudio::INPUT_BUSY);
        assert_eq!(a.inputs[0].name.as_str(), "Ania");
        let mut buf = [0u8; 2048];
        let mut chunk = Box::new(AudioChunk::EMPTY);
        let (n, _) = listener.recv_from(&mut buf).unwrap();
        match decode(&buf[..n], &mut chunk) {
            Ok(Decoded::Control(Control::Transport(t))) => {
                assert!(t.recording() && t.playing());
                assert_eq!(t.seconds(), 1.0);
            }
            other => panic!("expected the transport, got {other:?}"),
        }
        // Then where the timeline lies on the monitor mix's clock.
        let (n, _) = listener.recv_from(&mut buf).unwrap();
        match decode(&buf[..n], &mut chunk) {
            Ok(Decoded::Control(Control::Sync(t))) => {
                assert!(t.recording() && t.playing());
                assert_eq!((t.position, t.clock), (48_000, 1_048_000));
            }
            other => panic!("expected the sync, got {other:?}"),
        }
        // Then the tempo.
        let (n, _) = listener.recv_from(&mut buf).unwrap();
        match decode(&buf[..n], &mut chunk) {
            Ok(Decoded::Control(Control::Tempo(t))) => {
                assert_eq!((t.bpm(), t.beats_per_bar, t.rate), (96.5, 3, 48_000));
            }
            other => panic!("expected the tempo, got {other:?}"),
        }
        // A new tempo goes out at once, without waiting for the transport.
        s.tempo.store(pack(&Tempo::new(140.0, 4, 0, 0)), Relaxed);
        s.tick(t0 + Duration::from_millis(150));
        let (n, _) = listener.recv_from(&mut buf).unwrap();
        match decode(&buf[..n], &mut chunk) {
            Ok(Decoded::Control(Control::Tempo(t))) => assert_eq!(t.bpm(), 140.0),
            other => panic!("expected the new tempo, got {other:?}"),
        }
        // Silence for a while frees it again.
        let later = t0 + BUSY_FOR * 2;
        s.tick(later);
        assert_eq!(s.announcement(later).inputs[0].flags, 0);
    }
}
