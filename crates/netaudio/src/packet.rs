//! Wire format (see `docs/PROTOCOL.md`). Encoding and decoding never allocate.

pub const MAGIC: [u8; 2] = *b"NA";
pub const VERSION: u8 = 4;
/// Largest datagram we send: Ethernet MTU 1500 minus IPv4 (20) and UDP (8) headers.
pub const MAX_DATAGRAM: usize = 1472;
pub const HEADER_LEN: usize = 12;
pub const AUDIO_HEADER_LEN: usize = 40;
pub const MAX_PAYLOAD: usize = MAX_DATAGRAM - AUDIO_HEADER_LEN;
pub const MAX_FRAMES: usize = 1024;
pub const MAX_CHANNELS: usize = 64;
/// Most samples any valid audio packet can carry (s24 is the densest format).
pub const MAX_PACKET_SAMPLES: usize = MAX_PAYLOAD / 3;
/// `heard` value meaning "unknown".
pub const UNKNOWN: u64 = u64::MAX;

pub const FLAG_RETRANSMIT: u8 = 1;
/// Last packet of a sender block: tells receivers the sender's block size.
pub const FLAG_BLOCK_END: u8 = 2;

const KIND_AUDIO: u8 = 1;
const KIND_NACK: u8 = 2;
const KIND_PING: u8 = 3;
const KIND_PONG: u8 = 4;
const KIND_HELLO: u8 = 5;
const KIND_TRACKS: u8 = 6;
const KIND_ANNOUNCE: u8 = 7;
const KIND_TRANSPORT: u8 = 8;
const KIND_TEMPO: u8 = 9;
const KIND_SYNC: u8 = 10;
/// Length of a [`Tempo`] message.
const TEMPO_LEN: usize = 29;
const SYNC_LEN: usize = 33;

/// Slowest tempo a [`Tempo`] message may carry, thousandths of a BPM.
pub const MIN_TEMPO_MILLI: u32 = 20_000;
/// Fastest tempo, thousandths of a BPM.
pub const MAX_TEMPO_MILLI: u32 = 300_000;
/// Most beats in a bar.
pub const MAX_BEATS_PER_BAR: u8 = 16;

/// UDP port a recorder broadcasts its [`Announce`] to, about once a second.
pub const DISCOVERY_PORT: u16 = 9499;
/// Most network inputs an [`Announce`] lists.
pub const MAX_INPUTS: usize = 16;
/// [`InputInfo::flags`]: a stream is coming in on this input.
pub const INPUT_BUSY: u8 = 1;
/// [`Transport::flags`]: the recorder plays.
pub const TRANSPORT_PLAYING: u8 = 1;
/// [`Transport::flags`]: the recorder records.
pub const TRANSPORT_RECORDING: u8 = 2;

/// Longest name in control messages, bytes of UTF-8.
pub const NAME_LEN: usize = 24;
/// Most tracks a control message describes.
pub const MAX_TRACKS: usize = 32;
/// [`Hello::cuts`] value: the track is off in the monitor mix.
pub const CUT_OFF: u8 = 255;
/// [`TrackInfo::flags`]: the track has a source (an input or recordings), so it can sound.
pub const TRACK_ACTIVE: u8 = 1;
/// [`TrackInfo::flags`]: the track is the receiving node's own.
pub const TRACK_OWN: u8 = 2;

/// A short UTF-8 name of fixed capacity (plain data, no allocation).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Name {
    len: u8,
    bytes: [u8; NAME_LEN],
}

impl Name {
    pub const EMPTY: Name = Name {
        len: 0,
        bytes: [0; NAME_LEN],
    };

    /// `s` cut to [`NAME_LEN`] bytes at a character boundary.
    pub fn new(s: &str) -> Name {
        let mut end = s.len().min(NAME_LEN);
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        let mut n = Name::EMPTY;
        n.bytes[..end].copy_from_slice(&s.as_bytes()[..end]);
        n.len = end as u8;
        n
    }

    pub fn as_str(&self) -> &str {
        // Only `new` and `decode_name` (which checks UTF-8) fill it.
        std::str::from_utf8(&self.bytes[..self.len as usize]).unwrap_or("")
    }
}

impl std::fmt::Debug for Name {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.as_str().fmt(f)
    }
}

impl Default for Name {
    fn default() -> Self {
        Name::EMPTY
    }
}

/// Node → recorder, about once a second and on every change: who the node is and how it
/// wants its monitor mix changed. The musician can only turn tracks down.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hello {
    pub name: Name,
    /// Number of valid entries in `cuts`.
    pub count: u8,
    /// Per track (index 0 = track 1): turn it down by `cut / 2` dB in my monitor mix;
    /// [`CUT_OFF`] = silent.
    pub cuts: [u8; MAX_TRACKS],
}

impl Hello {
    /// Linear gain of a cut (1 for tracks beyond `count`).
    pub fn gain(&self, track: usize) -> f32 {
        match self.cuts.get(track) {
            _ if track >= self.count as usize => 1.0,
            Some(&CUT_OFF) => 0.0,
            Some(&c) => 10f32.powf(-(c as f32) / 40.0),
            None => 1.0,
        }
    }
}

/// A cut in dB (0 or more) as a [`Hello::cuts`] value, `None` = off.
pub fn cut_code(db: Option<f32>) -> u8 {
    match db {
        Some(d) if d.is_finite() => (d.max(0.0) * 2.0).round().min(254.0) as u8,
        _ => CUT_OFF,
    }
}

/// One track in a [`Tracks`] message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct TrackInfo {
    pub name: Name,
    /// [`TRACK_ACTIVE`], [`TRACK_OWN`].
    pub flags: u8,
}

/// Recorder → node, about once a second: the tracks of the session, for the node's list
/// of what it can turn down.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tracks {
    pub count: u8,
    pub tracks: [TrackInfo; MAX_TRACKS],
}

impl Default for Tracks {
    fn default() -> Self {
        Tracks {
            count: 0,
            tracks: [TrackInfo::default(); MAX_TRACKS],
        }
    }
}

impl Tracks {
    pub fn valid(&self) -> &[TrackInfo] {
        &self.tracks[..(self.count as usize).min(MAX_TRACKS)]
    }
}

/// One network input of a recorder, in an [`Announce`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct InputInfo {
    /// UDP port a node streams to.
    pub port: u16,
    /// Channels (tracks) the input takes.
    pub channels: u8,
    /// [`INPUT_BUSY`].
    pub flags: u8,
    /// Who streams to it (empty when free or not yet known).
    pub name: Name,
}

/// Recorder → broadcast on [`DISCOVERY_PORT`], about once a second: the session and its
/// network inputs, so nodes find the recorder and a free input by themselves. The
/// recorder's address is the datagram's source address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Announce {
    /// The session's (project's) name.
    pub name: Name,
    pub rate: u32,
    pub count: u8,
    pub inputs: [InputInfo; MAX_INPUTS],
}

impl Default for Announce {
    fn default() -> Self {
        Announce {
            name: Name::EMPTY,
            rate: 0,
            count: 0,
            inputs: [InputInfo::default(); MAX_INPUTS],
        }
    }
}

impl Announce {
    pub fn valid(&self) -> &[InputInfo] {
        &self.inputs[..(self.count as usize).min(MAX_INPUTS)]
    }
}

/// Recorder → node, on every change and a few times a second: what the transport does,
/// for the musician's recording light and clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Transport {
    /// [`TRANSPORT_PLAYING`], [`TRANSPORT_RECORDING`].
    pub flags: u8,
    /// Position on the timeline, frames.
    pub position: u64,
    pub rate: u32,
}

impl Transport {
    pub fn playing(&self) -> bool {
        self.flags & TRANSPORT_PLAYING != 0
    }

    pub fn recording(&self) -> bool {
        self.flags & TRANSPORT_RECORDING != 0
    }

    /// The position in seconds (0 with an unknown rate).
    pub fn seconds(&self) -> f64 {
        if self.rate == 0 {
            0.0
        } else {
            self.position as f64 / self.rate as f64
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SampleFormat {
    F32,
    S24,
}

impl SampleFormat {
    pub fn bytes(self) -> usize {
        match self {
            SampleFormat::F32 => 4,
            SampleFormat::S24 => 3,
        }
    }

    /// Most samples of this format one packet can carry.
    pub fn max_samples(self) -> usize {
        MAX_PAYLOAD / self.bytes()
    }

    fn code(self) -> u8 {
        match self {
            SampleFormat::F32 => 0,
            SampleFormat::S24 => 1,
        }
    }

    fn from_code(c: u8) -> Option<SampleFormat> {
        match c {
            0 => Some(SampleFormat::F32),
            1 => Some(SampleFormat::S24),
            _ => None,
        }
    }
}

/// Metadata of one audio packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioHeader {
    pub stream: u32,
    pub seq: u32,
    pub timestamp: u64,
    pub heard: u64,
    pub rate: u32,
    pub frames: u16,
    pub channels: u8,
    pub ch_first: u8,
    pub ch_count: u8,
    pub format: SampleFormat,
    pub flags: u8,
}

/// A decoded audio packet: header plus samples converted to f32, interleaved
/// (`frames × ch_count`). Plain data, so it can travel through a ring buffer to the
/// audio thread.
#[derive(Clone, Copy)]
pub struct AudioChunk {
    pub header: AudioHeader,
    /// When the datagram arrived (`net::now_ns`); not part of the wire format.
    pub arrival_ns: u64,
    pub samples: [f32; MAX_PACKET_SAMPLES],
}

impl AudioChunk {
    pub const EMPTY: AudioChunk = AudioChunk {
        header: AudioHeader {
            stream: 0,
            seq: 0,
            timestamp: 0,
            heard: UNKNOWN,
            rate: 0,
            frames: 0,
            channels: 0,
            ch_first: 0,
            ch_count: 0,
            format: SampleFormat::F32,
            flags: 0,
        },
        arrival_ns: 0,
        samples: [0.0; MAX_PACKET_SAMPLES],
    };

    /// The valid samples.
    pub fn data(&self) -> &[f32] {
        &self.samples[..self.header.frames as usize * self.header.ch_count as usize]
    }
}

// Plain data on purpose: it travels through lock-free queues without allocating.
#[allow(clippy::large_enum_variant)]
/// Recorder → node, with the transport state: the session's tempo and metre, for
/// instruments that follow it (an LFO or an echo in time, later the looper).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tempo {
    /// Beats per minute × 1000 ([`MIN_TEMPO_MILLI`]..=[`MAX_TEMPO_MILLI`]).
    pub bpm_milli: u32,
    /// Beats in a bar, 1..=[`MAX_BEATS_PER_BAR`] (the beat is a quarter note).
    pub beats_per_bar: u8,
    /// Timeline position where bar 1 starts, frames (the grid runs from there).
    pub origin: u64,
    /// Sample rate of `origin`, Hz.
    pub rate: u32,
}

impl Tempo {
    /// A tempo in BPM, rounded to thousandths and clamped to the allowed range.
    pub fn new(bpm: f64, beats_per_bar: u8, origin: u64, rate: u32) -> Tempo {
        let milli = if bpm.is_finite() {
            (bpm * 1000.0).round() as i64
        } else {
            120_000
        };
        Tempo {
            bpm_milli: milli.clamp(MIN_TEMPO_MILLI as i64, MAX_TEMPO_MILLI as i64) as u32,
            beats_per_bar: beats_per_bar.clamp(1, MAX_BEATS_PER_BAR),
            origin,
            rate,
        }
    }

    /// Beats per minute.
    pub fn bpm(&self) -> f64 {
        self.bpm_milli as f64 / 1000.0
    }
}

/// Recorder → node, with the transport state: which timeline position the monitor mix
/// sent to this node carries at a frame of its stream clock. A node playing in time
/// (a drum machine) places its notes on the timeline with it, to the sample: timeline
/// position = `position` + (stream frame − `clock`) while the transport moves.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Sync {
    /// [`TRANSPORT_PLAYING`], [`TRANSPORT_RECORDING`] (as in [`Transport`]).
    pub flags: u8,
    /// Timeline position, frames, at stream frame `clock`.
    pub position: u64,
    /// Frame of the monitor mix's stream clock (the `frame` of its audio packets).
    pub clock: u64,
    pub rate: u32,
}

impl Sync {
    pub fn playing(&self) -> bool {
        self.flags & TRANSPORT_PLAYING != 0
    }

    pub fn recording(&self) -> bool {
        self.flags & TRANSPORT_RECORDING != 0
    }

    /// The timeline position at stream frame `frame` (while the transport moves).
    pub fn position_at(&self, frame: f64) -> f64 {
        self.position as f64 + (frame - self.clock as f64)
    }
}

impl Default for Tempo {
    /// 120 BPM in 4/4 from the start of the timeline.
    fn default() -> Self {
        Tempo::new(120.0, 4, 0, 48_000)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
// Messages travel through lock-free queues by value: a box would allocate.
#[allow(clippy::large_enum_variant)]
pub enum Control {
    Ping { stream: u32, seq: u32, sent: u64 },
    Pong { stream: u32, seq: u32, sent: u64 },
    Hello(Hello),
    Tracks(Tracks),
    Announce(Announce),
    Transport(Transport),
    Tempo(Tempo),
    Sync(Sync),
}

#[derive(Debug, PartialEq, Eq)]
pub enum DecodeError {
    TooShort,
    BadMagic,
    BadVersion(u8),
    BadKind(u8),
    BadHeader,
    BadLength,
}

/// What a datagram turned out to be. Audio is decoded in place into a caller's chunk.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, PartialEq, Eq)]
pub enum Decoded {
    Audio,
    Control(Control),
    /// A valid packet kind this build does not handle yet (e.g. Nack).
    Ignored,
}

fn put_header(buf: &mut [u8], kind: u8, stream: u32, seq: u32) {
    buf[0..2].copy_from_slice(&MAGIC);
    buf[2] = VERSION;
    buf[3] = kind;
    buf[4..8].copy_from_slice(&stream.to_le_bytes());
    buf[8..12].copy_from_slice(&seq.to_le_bytes());
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[at..at + 8]);
    u64::from_le_bytes(a)
}

/// Encodes an audio packet. `samples` are interleaved `frames × ch_count`.
/// Returns the datagram length, or `None` if it does not fit `buf` / the limits.
pub fn encode_audio(h: &AudioHeader, samples: &[f32], buf: &mut [u8]) -> Option<usize> {
    let n = h.frames as usize * h.ch_count as usize;
    let len = AUDIO_HEADER_LEN + n * h.format.bytes();
    if samples.len() != n
        || len > buf.len()
        || len > MAX_DATAGRAM
        || !valid_layout(h.frames, h.channels, h.ch_first, h.ch_count)
    {
        return None;
    }
    put_header(buf, KIND_AUDIO, h.stream, h.seq);
    buf[12..20].copy_from_slice(&h.timestamp.to_le_bytes());
    buf[20..28].copy_from_slice(&h.heard.to_le_bytes());
    buf[28..32].copy_from_slice(&h.rate.to_le_bytes());
    buf[32..34].copy_from_slice(&h.frames.to_le_bytes());
    buf[34] = h.channels;
    buf[35] = h.ch_first;
    buf[36] = h.ch_count;
    buf[37] = h.format.code();
    buf[38] = h.flags;
    buf[39] = 0;
    let out = &mut buf[AUDIO_HEADER_LEN..len];
    match h.format {
        SampleFormat::F32 => {
            for (d, s) in out.as_chunks_mut::<4>().0.iter_mut().zip(samples) {
                *d = s.to_le_bytes();
            }
        }
        SampleFormat::S24 => {
            for (d, s) in out.as_chunks_mut::<3>().0.iter_mut().zip(samples) {
                let v = (s.clamp(-1.0, 1.0) * 8_388_607.0).round() as i32;
                d.copy_from_slice(&v.to_le_bytes()[..3]);
            }
        }
    }
    Some(len)
}

fn valid_layout(frames: u16, channels: u8, ch_first: u8, ch_count: u8) -> bool {
    let frames = frames as usize;
    let channels = channels as usize;
    (1..=MAX_FRAMES).contains(&frames)
        && (1..=MAX_CHANNELS).contains(&channels)
        && ch_count >= 1
        && ch_first as usize + ch_count as usize <= channels
}

pub fn encode_ping(stream: u32, seq: u32, sent: u64, buf: &mut [u8]) -> usize {
    put_header(buf, KIND_PING, stream, seq);
    buf[12..20].copy_from_slice(&sent.to_le_bytes());
    20
}

pub fn encode_pong(stream: u32, seq: u32, sent: u64, buf: &mut [u8]) -> usize {
    put_header(buf, KIND_PONG, stream, seq);
    buf[12..20].copy_from_slice(&sent.to_le_bytes());
    20
}

fn put_name(buf: &mut [u8], at: usize, n: &Name) -> usize {
    buf[at] = n.len;
    buf[at + 1..at + 1 + NAME_LEN].copy_from_slice(&n.bytes);
    at + 1 + NAME_LEN
}

fn get_name(b: &[u8], at: usize) -> Result<Name, DecodeError> {
    let len = b[at] as usize;
    if len > NAME_LEN {
        return Err(DecodeError::BadHeader);
    }
    let mut n = Name::EMPTY;
    n.bytes.copy_from_slice(&b[at + 1..at + 1 + NAME_LEN]);
    std::str::from_utf8(&n.bytes[..len]).map_err(|_| DecodeError::BadHeader)?;
    n.bytes[len..].fill(0);
    n.len = len as u8;
    Ok(n)
}

/// Encodes a [`Hello`]. `buf` needs [`MAX_DATAGRAM`] bytes.
pub fn encode_hello(stream: u32, seq: u32, h: &Hello, buf: &mut [u8]) -> usize {
    put_header(buf, KIND_HELLO, stream, seq);
    let at = put_name(buf, HEADER_LEN, &h.name);
    let count = (h.count as usize).min(MAX_TRACKS);
    buf[at] = count as u8;
    buf[at + 1..at + 1 + count].copy_from_slice(&h.cuts[..count]);
    at + 1 + count
}

/// Encodes a [`Tracks`] message. `buf` needs [`MAX_DATAGRAM`] bytes.
pub fn encode_tracks(stream: u32, seq: u32, t: &Tracks, buf: &mut [u8]) -> usize {
    put_header(buf, KIND_TRACKS, stream, seq);
    let tracks = t.valid();
    buf[HEADER_LEN] = tracks.len() as u8;
    let mut at = HEADER_LEN + 1;
    for tr in tracks {
        buf[at] = tr.flags;
        at = put_name(buf, at + 1, &tr.name);
    }
    at
}

/// Encodes an [`Announce`]. `buf` needs [`MAX_DATAGRAM`] bytes.
pub fn encode_announce(stream: u32, seq: u32, a: &Announce, buf: &mut [u8]) -> usize {
    put_header(buf, KIND_ANNOUNCE, stream, seq);
    let mut at = put_name(buf, HEADER_LEN, &a.name);
    buf[at..at + 4].copy_from_slice(&a.rate.to_le_bytes());
    let inputs = a.valid();
    buf[at + 4] = inputs.len() as u8;
    at += 5;
    for i in inputs {
        buf[at..at + 2].copy_from_slice(&i.port.to_le_bytes());
        buf[at + 2] = i.channels;
        buf[at + 3] = i.flags;
        at = put_name(buf, at + 4, &i.name);
    }
    at
}

/// Encodes a [`Transport`] message.
pub fn encode_transport(stream: u32, seq: u32, t: &Transport, buf: &mut [u8]) -> usize {
    put_header(buf, KIND_TRANSPORT, stream, seq);
    buf[12] = t.flags;
    buf[13..21].copy_from_slice(&t.position.to_le_bytes());
    buf[21..25].copy_from_slice(&t.rate.to_le_bytes());
    25
}

/// Encodes a [`Tempo`] message.
pub fn encode_tempo(stream: u32, seq: u32, t: &Tempo, buf: &mut [u8]) -> usize {
    put_header(buf, KIND_TEMPO, stream, seq);
    buf[12..16].copy_from_slice(&t.bpm_milli.to_le_bytes());
    buf[16] = t.beats_per_bar;
    buf[17..25].copy_from_slice(&t.origin.to_le_bytes());
    buf[25..29].copy_from_slice(&t.rate.to_le_bytes());
    TEMPO_LEN
}

/// Encodes a [`Sync`] message.
pub fn encode_sync(stream: u32, seq: u32, t: &Sync, buf: &mut [u8]) -> usize {
    put_header(buf, KIND_SYNC, stream, seq);
    buf[12] = t.flags;
    buf[13..21].copy_from_slice(&t.position.to_le_bytes());
    buf[21..29].copy_from_slice(&t.clock.to_le_bytes());
    buf[29..33].copy_from_slice(&t.rate.to_le_bytes());
    SYNC_LEN
}

/// Decodes a datagram. Audio goes into `chunk` (samples converted to f32); anything
/// malformed is rejected without touching more than the chunk.
pub fn decode(b: &[u8], chunk: &mut AudioChunk) -> Result<Decoded, DecodeError> {
    if b.len() < HEADER_LEN {
        return Err(DecodeError::TooShort);
    }
    if b[0..2] != MAGIC {
        return Err(DecodeError::BadMagic);
    }
    if b[2] != VERSION {
        return Err(DecodeError::BadVersion(b[2]));
    }
    let stream = u32_at(b, 4);
    let seq = u32_at(b, 8);
    match b[3] {
        KIND_AUDIO => {
            if b.len() < AUDIO_HEADER_LEN {
                return Err(DecodeError::TooShort);
            }
            let format = SampleFormat::from_code(b[37]).ok_or(DecodeError::BadHeader)?;
            let h = AudioHeader {
                stream,
                seq,
                timestamp: u64_at(b, 12),
                heard: u64_at(b, 20),
                rate: u32_at(b, 28),
                frames: u16::from_le_bytes([b[32], b[33]]),
                channels: b[34],
                ch_first: b[35],
                ch_count: b[36],
                format,
                flags: b[38],
            };
            if !valid_layout(h.frames, h.channels, h.ch_first, h.ch_count) {
                return Err(DecodeError::BadHeader);
            }
            let n = h.frames as usize * h.ch_count as usize;
            let payload = &b[AUDIO_HEADER_LEN..];
            if payload.len() != n * format.bytes() || n > MAX_PACKET_SAMPLES {
                return Err(DecodeError::BadLength);
            }
            match format {
                SampleFormat::F32 => {
                    for (d, s) in chunk.samples[..n]
                        .iter_mut()
                        .zip(payload.as_chunks::<4>().0)
                    {
                        let v = f32::from_le_bytes(*s);
                        // NaN/inf from the network must not reach the mixer.
                        *d = if v.is_finite() { v } else { 0.0 };
                    }
                }
                SampleFormat::S24 => {
                    for (d, s) in chunk.samples[..n]
                        .iter_mut()
                        .zip(payload.as_chunks::<3>().0)
                    {
                        let [b0, b1, b2] = *s;
                        let v = i32::from_le_bytes([0, b0, b1, b2]) >> 8;
                        *d = v as f32 / 8_388_607.0;
                    }
                }
            }
            chunk.header = h;
            Ok(Decoded::Audio)
        }
        KIND_PING | KIND_PONG => {
            if b.len() < 20 {
                return Err(DecodeError::TooShort);
            }
            let sent = u64_at(b, 12);
            Ok(Decoded::Control(if b[3] == KIND_PING {
                Control::Ping { stream, seq, sent }
            } else {
                Control::Pong { stream, seq, sent }
            }))
        }
        KIND_HELLO => {
            let at = HEADER_LEN + 1 + NAME_LEN;
            if b.len() < at + 1 {
                return Err(DecodeError::TooShort);
            }
            let name = get_name(b, HEADER_LEN)?;
            let count = b[at] as usize;
            if count > MAX_TRACKS || b.len() != at + 1 + count {
                return Err(DecodeError::BadLength);
            }
            let mut cuts = [0u8; MAX_TRACKS];
            cuts[..count].copy_from_slice(&b[at + 1..]);
            Ok(Decoded::Control(Control::Hello(Hello {
                name,
                count: count as u8,
                cuts,
            })))
        }
        KIND_TRACKS => {
            if b.len() < HEADER_LEN + 1 {
                return Err(DecodeError::TooShort);
            }
            let count = b[HEADER_LEN] as usize;
            let entry = 2 + NAME_LEN;
            if count > MAX_TRACKS || b.len() != HEADER_LEN + 1 + count * entry {
                return Err(DecodeError::BadLength);
            }
            let mut t = Tracks {
                count: count as u8,
                ..Tracks::default()
            };
            for (k, tr) in t.tracks[..count].iter_mut().enumerate() {
                let at = HEADER_LEN + 1 + k * entry;
                tr.flags = b[at];
                tr.name = get_name(b, at + 1)?;
            }
            Ok(Decoded::Control(Control::Tracks(t)))
        }
        KIND_ANNOUNCE => {
            let head = HEADER_LEN + 1 + NAME_LEN + 5;
            if b.len() < head {
                return Err(DecodeError::TooShort);
            }
            let name = get_name(b, HEADER_LEN)?;
            let at = HEADER_LEN + 1 + NAME_LEN;
            let count = b[at + 4] as usize;
            let entry = 4 + 1 + NAME_LEN;
            if count > MAX_INPUTS || b.len() != head + count * entry {
                return Err(DecodeError::BadLength);
            }
            let mut a = Announce {
                name,
                rate: u32_at(b, at),
                count: count as u8,
                ..Announce::default()
            };
            for (k, i) in a.inputs[..count].iter_mut().enumerate() {
                let at = head + k * entry;
                i.port = u16::from_le_bytes([b[at], b[at + 1]]);
                i.channels = b[at + 2];
                i.flags = b[at + 3];
                i.name = get_name(b, at + 4)?;
            }
            Ok(Decoded::Control(Control::Announce(a)))
        }
        KIND_TRANSPORT => {
            if b.len() != 25 {
                return Err(DecodeError::BadLength);
            }
            Ok(Decoded::Control(Control::Transport(Transport {
                flags: b[12],
                position: u64_at(b, 13),
                rate: u32_at(b, 21),
            })))
        }
        KIND_TEMPO => {
            if b.len() != TEMPO_LEN {
                return Err(DecodeError::BadLength);
            }
            let t = Tempo {
                bpm_milli: u32_at(b, 12),
                beats_per_bar: b[16],
                origin: u64_at(b, 17),
                rate: u32_at(b, 25),
            };
            if !(MIN_TEMPO_MILLI..=MAX_TEMPO_MILLI).contains(&t.bpm_milli)
                || !(1..=MAX_BEATS_PER_BAR).contains(&t.beats_per_bar)
            {
                return Err(DecodeError::BadHeader);
            }
            Ok(Decoded::Control(Control::Tempo(t)))
        }
        KIND_SYNC => {
            if b.len() != SYNC_LEN {
                return Err(DecodeError::BadLength);
            }
            Ok(Decoded::Control(Control::Sync(Sync {
                flags: b[12],
                position: u64_at(b, 13),
                clock: u64_at(b, 21),
                rate: u32_at(b, 29),
            })))
        }
        KIND_NACK => Ok(Decoded::Ignored),
        k => Err(DecodeError::BadKind(k)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(format: SampleFormat, frames: u16, ch_count: u8) -> AudioHeader {
        AudioHeader {
            stream: 0xDEAD_BEEF,
            seq: 7,
            timestamp: 1 << 40,
            heard: 12345,
            rate: 48_000,
            frames,
            channels: 8,
            ch_first: 2,
            ch_count,
            format,
            flags: 0,
        }
    }

    #[test]
    fn f32_roundtrip_is_exact() {
        let h = header(SampleFormat::F32, 64, 5);
        let samples: Vec<f32> = (0..320).map(|i| (i as f32 * 0.01).sin()).collect();
        let mut buf = [0u8; MAX_DATAGRAM];
        let len = encode_audio(&h, &samples, &mut buf).unwrap();
        assert_eq!(len, 40 + 320 * 4);
        let mut c = Box::new(AudioChunk::EMPTY);
        assert_eq!(decode(&buf[..len], &mut c), Ok(Decoded::Audio));
        assert_eq!(c.header, h);
        assert_eq!(c.data(), &samples[..]);
    }

    #[test]
    fn s24_roundtrip_is_close() {
        let h = header(SampleFormat::S24, 64, 6);
        let samples: Vec<f32> = (0..384).map(|i| (i as f32 * 0.37).sin() * 0.9).collect();
        let mut buf = [0u8; MAX_DATAGRAM];
        let len = encode_audio(&h, &samples, &mut buf).unwrap();
        let mut c = Box::new(AudioChunk::EMPTY);
        decode(&buf[..len], &mut c).unwrap();
        for (a, b) in c.data().iter().zip(&samples) {
            assert!((a - b).abs() < 1.0 / 8_000_000.0);
        }
        // Full scale and negative extremes survive the sign extension.
        let h = AudioHeader {
            frames: 1,
            ch_count: 3,
            ..h
        };
        let len = encode_audio(&h, &[1.0, -1.0, -2.0], &mut buf).unwrap();
        decode(&buf[..len], &mut c).unwrap();
        assert_eq!(c.data(), &[1.0, -1.0, -1.0]);
    }

    #[test]
    fn oversized_and_invalid_packets_are_refused() {
        let mut buf = [0u8; 4096];
        let big = vec![0.0; 64 * 8];
        assert!(encode_audio(&header(SampleFormat::F32, 64, 8), &big, &mut buf).is_none());
        let bad = AudioHeader {
            ch_first: 7,
            ..header(SampleFormat::F32, 4, 2)
        };
        assert!(encode_audio(&bad, &[0.0; 8], &mut buf).is_none());
    }

    #[test]
    fn decoder_rejects_garbage() {
        let mut c = Box::new(AudioChunk::EMPTY);
        let h = header(SampleFormat::F32, 4, 2);
        let mut buf = [0u8; MAX_DATAGRAM];
        let len = encode_audio(&h, &[0.5; 8], &mut buf).unwrap();
        assert_eq!(decode(&buf[..len - 1], &mut c), Err(DecodeError::BadLength));
        assert_eq!(decode(&buf[..5], &mut c), Err(DecodeError::TooShort));
        let mut b = buf;
        b[0] = b'X';
        assert_eq!(decode(&b[..len], &mut c), Err(DecodeError::BadMagic));
        let mut b = buf;
        b[35] = 7; // ch_first + ch_count > channels
        assert_eq!(decode(&b[..len], &mut c), Err(DecodeError::BadHeader));
        let mut b = buf;
        b[40..44].copy_from_slice(&f32::NAN.to_le_bytes());
        decode(&b[..len], &mut c).unwrap();
        assert_eq!(c.data()[0], 0.0);
        // Every truncation of a valid packet is either an error or never panics.
        for l in 0..len {
            let _ = decode(&buf[..l], &mut c);
        }
    }

    #[test]
    fn ping_pong_roundtrip() {
        let mut buf = [0u8; 64];
        let mut c = Box::new(AudioChunk::EMPTY);
        let n = encode_ping(1, 2, 3, &mut buf);
        assert_eq!(
            decode(&buf[..n], &mut c),
            Ok(Decoded::Control(Control::Ping {
                stream: 1,
                seq: 2,
                sent: 3
            }))
        );
        let n = encode_pong(1, 2, 3, &mut buf);
        assert_eq!(
            decode(&buf[..n], &mut c),
            Ok(Decoded::Control(Control::Pong {
                stream: 1,
                seq: 2,
                sent: 3
            }))
        );
    }

    #[test]
    fn control_messages_round_trip() {
        let mut buf = [0u8; MAX_DATAGRAM];
        let mut chunk = AudioChunk::EMPTY;
        let mut hello = Hello {
            name: Name::new("Gitara Ząbek"),
            count: 5,
            cuts: [0; MAX_TRACKS],
        };
        hello.cuts[1] = cut_code(Some(6.0));
        hello.cuts[4] = cut_code(None);
        let n = encode_hello(9, 1, &hello, &mut buf);
        assert_eq!(
            decode(&buf[..n], &mut chunk),
            Ok(Decoded::Control(Control::Hello(hello)))
        );
        assert_eq!(hello.gain(0), 1.0);
        assert!((hello.gain(1) - 0.501).abs() < 0.001);
        assert_eq!(hello.gain(4), 0.0);
        assert_eq!(hello.gain(20), 1.0);

        let mut t = Tracks {
            count: 3,
            ..Tracks::default()
        };
        t.tracks[0] = TrackInfo {
            name: Name::new("wokal"),
            flags: TRACK_ACTIVE,
        };
        t.tracks[2] = TrackInfo {
            name: Name::new("ja"),
            flags: TRACK_ACTIVE | TRACK_OWN,
        };
        let n = encode_tracks(9, 2, &t, &mut buf);
        assert_eq!(
            decode(&buf[..n], &mut chunk),
            Ok(Decoded::Control(Control::Tracks(t)))
        );
        // Damaged messages are rejected.
        assert!(decode(&buf[..n - 1], &mut chunk).is_err());
        buf[HEADER_LEN] = 40;
        assert!(decode(&buf[..n], &mut chunk).is_err());
        let n = encode_hello(9, 1, &hello, &mut buf);
        buf[HEADER_LEN] = 30; // name longer than the field
        assert!(decode(&buf[..n], &mut chunk).is_err());
        buf[HEADER_LEN] = 2;
        buf[HEADER_LEN + 1] = 0xFF; // not UTF-8
        assert!(decode(&buf[..n], &mut chunk).is_err());
    }

    #[test]
    fn announcements_and_transport_round_trip() {
        let mut buf = [0u8; MAX_DATAGRAM];
        let mut chunk = AudioChunk::EMPTY;
        let mut a = Announce {
            name: Name::new("Próba środa"),
            rate: 48_000,
            count: 2,
            ..Announce::default()
        };
        a.inputs[0] = InputInfo {
            port: 9501,
            channels: 2,
            flags: INPUT_BUSY,
            name: Name::new("Ania"),
        };
        a.inputs[1] = InputInfo {
            port: 9502,
            channels: 2,
            flags: 0,
            name: Name::EMPTY,
        };
        let n = encode_announce(5, 1, &a, &mut buf);
        assert_eq!(
            decode(&buf[..n], &mut chunk),
            Ok(Decoded::Control(Control::Announce(a)))
        );
        assert!(decode(&buf[..n - 1], &mut chunk).is_err());
        // A full list fits a datagram.
        a.count = MAX_INPUTS as u8;
        let n = encode_announce(5, 2, &a, &mut buf);
        assert!(n <= MAX_DATAGRAM);
        assert_eq!(
            decode(&buf[..n], &mut chunk),
            Ok(Decoded::Control(Control::Announce(a)))
        );
        buf[HEADER_LEN + 1 + NAME_LEN + 4] = MAX_INPUTS as u8 + 1;
        assert!(decode(&buf[..n], &mut chunk).is_err());

        let t = Transport {
            flags: TRANSPORT_PLAYING | TRANSPORT_RECORDING,
            position: 96_000,
            rate: 48_000,
        };
        let n = encode_transport(5, 3, &t, &mut buf);
        assert_eq!(
            decode(&buf[..n], &mut chunk),
            Ok(Decoded::Control(Control::Transport(t)))
        );
        assert!(t.playing() && t.recording());
        assert_eq!(t.seconds(), 2.0);
        assert!(decode(&buf[..n + 1], &mut chunk).is_err());

        let t = Sync {
            flags: TRANSPORT_PLAYING,
            position: 480_000,
            clock: 1 << 40,
            rate: 48_000,
        };
        let n = encode_sync(5, 5, &t, &mut buf);
        assert_eq!(n, SYNC_LEN);
        assert_eq!(
            decode(&buf[..n], &mut chunk),
            Ok(Decoded::Control(Control::Sync(t)))
        );
        assert!(t.playing() && !t.recording());
        assert_eq!(t.position_at((1u64 << 40) as f64 + 100.0), 480_100.0);
        assert!(decode(&buf[..n - 1], &mut chunk).is_err());

        let t = Tempo::new(133.3333, 3, 4800, 48_000);
        assert_eq!((t.bpm_milli, t.beats_per_bar), (133_333, 3));
        let n = encode_tempo(5, 4, &t, &mut buf);
        assert_eq!(
            decode(&buf[..n], &mut chunk),
            Ok(Decoded::Control(Control::Tempo(t)))
        );
        assert!(decode(&buf[..n - 1], &mut chunk).is_err());
        // Out-of-range values are refused, out-of-range settings clamped.
        let mut bad = buf;
        bad[12..16].copy_from_slice(&5_000_000u32.to_le_bytes());
        assert!(decode(&bad[..n], &mut chunk).is_err());
        let mut bad = buf;
        bad[16] = 0;
        assert!(decode(&bad[..n], &mut chunk).is_err());
        assert_eq!(Tempo::new(f64::NAN, 99, 0, 1).bpm(), 120.0);
        assert_eq!(Tempo::new(1e9, 0, 0, 1).beats_per_bar, 1);
        assert_eq!(Tempo::new(1e9, 0, 0, 1).bpm_milli, MAX_TEMPO_MILLI);
        // Older versions are refused.
        buf[2] = 3;
        assert_eq!(
            decode(&buf[..n], &mut chunk),
            Err(DecodeError::BadVersion(3))
        );
    }

    #[test]
    fn names_are_cut_at_character_boundaries() {
        let n = Name::new("ąąąąąąąąąąąąąąąąąąąą"); // 40 bytes
        assert_eq!(n.as_str().len(), 24);
        assert_eq!(n.as_str(), "ąąąąąąąąąąąą");
        assert_eq!(Name::new("bas").as_str(), "bas");
    }
}
