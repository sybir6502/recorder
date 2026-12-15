//! recorder: multitrack recorder for a band on a LAN. Records local JACK inputs and
//! network streams (lanbridge, looper) into a session directory and mixes them; operated
//! from its window.

mod announce;
mod gui;
mod project;
mod session;

use std::net::{SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use anyhow::{Context, Result, bail};
use clap::Parser;
use netaudio::net::now_ns;
use netaudio::{
    AudioChunk, Peer, Receiver, ReceiverConfig, SampleFormat, SendQueue, SenderConfig, Stats,
    UNKNOWN,
};

use session::{Session, Source};

// In debug builds any allocation inside the audio callback aborts the program.
#[cfg(debug_assertions)]
#[global_allocator]
static ALLOC: assert_no_alloc::AllocDisabler = assert_no_alloc::AllocDisabler;

/// Largest JACK block handled (PipeWire's maximum quantum).
const MAX_BLOCK: usize = 8192;
/// Most engine input slots.
const MAX_SLOTS: usize = 64;

#[derive(Parser)]
#[command(version, about = "Wielościeżkowy magnetofon dla zespołu w sieci LAN")]
struct Args {
    /// Katalog projektu (tworzony, jeśli nie istnieje; ustawienia w session.json).
    /// Bez niego: ostatni projekt albo okno tworzenia nowego.
    session: Option<PathBuf>,
    /// Nazwa klienta JACK.
    #[arg(long, default_value = "recorder")]
    name: String,
    /// Nie łącz portów ze sprzętem automatycznie.
    #[arg(long)]
    no_connect: bool,
}

/// Longest network latency accepted from a stream's `heard`; beyond it the stream is
/// recorded like a live input.
const MAX_HEARD_LATENCY_S: f64 = 2.0;

/// One UDP port: its receive thread's queue, the audio-thread receiver and the monitor
/// mix sent back to whoever streams to it.
struct NetSource {
    port: u16,
    incoming: rtrb::Consumer<AudioChunk>,
    receiver: Receiver,
    bufs: Vec<Vec<f32>>,
    /// Engine input slots of the stream's channels.
    slots: Vec<usize>,
    /// Sender of the monitor mix; none past `engine::MONITORS` ports.
    monitor: Option<SendQueue>,
    /// A stream is coming in (so someone hears the monitor mix).
    running: bool,
}

/// The UI's end of a network input: its counters, who streams to it, and the control
/// messages it sends.
pub struct NetLink {
    pub port: u16,
    pub stats: Arc<Stats>,
    pub peer: Arc<Peer>,
    /// For control messages to the peer.
    pub socket: UdpSocket,
    pub messages: rtrb::Consumer<netaudio::Control>,
}

fn main() -> Result<()> {
    let args = Args::parse();
    let mut config = project::Config::load();
    let dir = match args.session.clone().or_else(|| config.last_project()) {
        Some(dir) => dir,
        None => match project::choose(&config)? {
            // The window's event loop cannot start twice: run again with the project.
            Some(dir) => {
                remember(&mut config, &dir);
                return Err(project::restart(&dir, &args.name, args.no_connect));
            }
            None => return Ok(()),
        },
    };
    let session_dir = std::path::absolute(&dir).unwrap_or(dir);
    let (mut session, created) = Session::open(&session_dir)?;
    remember(&mut config, &session_dir);
    let slots = session.slots();
    if slots.len() > MAX_SLOTS {
        bail!("najwyżej {MAX_SLOTS} wejść");
    }

    let (client, _) = jack::Client::new(&args.name, jack::ClientOptions::NO_START_SERVER).context(
        "nie można połączyć się z serwerem JACK/PipeWire (spróbuj: pw-jack recorder ...)",
    )?;
    let sample_rate = client.sample_rate();
    // Network threads run just below the JACK audio thread (they feed it).
    // SAFETY: the client pointer is valid while `client` lives.
    let audio_prio = unsafe { jack::jack_sys::jack_client_real_time_priority(client.raw()) };
    let net_prio = (audio_prio - 5).clamp(1, 99) as u8;

    let in_ports = (1..=session.local.len())
        .map(|i| client.register_port(&format!("in_{i}"), jack::AudioIn::default()))
        .collect::<Result<Vec<_>, _>>()?;
    let mut out_ports = ["out_L", "out_R"]
        .iter()
        .map(|n| client.register_port(n, jack::AudioOut::default()))
        .collect::<Result<Vec<_>, _>>()?;
    let in_names: Vec<String> = in_ports.iter().filter_map(|p| p.name().ok()).collect();
    let out_names: Vec<String> = out_ports.iter().filter_map(|p| p.name().ok()).collect();

    let stop = Arc::new(AtomicBool::new(false));
    let mut threads = Vec::new();
    let mut rt_error = None;
    let mut sources = Vec::new();
    let mut links = Vec::new();
    for (index, n) in session.network.iter().enumerate() {
        let addr = SocketAddr::from(([0, 0, 0, 0], n.port));
        let socket = UdpSocket::bind(addr).with_context(|| format!("port {}", n.port))?;
        netaudio::set_low_latency(&socket);
        let stats = Arc::new(Stats::default());
        let peer = Arc::new(Peer::default());
        // The monitor mix goes back from the same port to wherever the stream comes from.
        let monitor = if index < engine::MONITORS {
            let cfg = SenderConfig {
                stream: netaudio::random_stream_id(),
                channels: 2,
                sample_rate,
                format: SampleFormat::F32,
                max_block_frames: MAX_BLOCK,
                dest: addr,
                ping_every: None,
            };
            let (queue, worker) = netaudio::sender(cfg, socket.try_clone()?, stats.clone());
            let (handle, rt) = worker
                .to_peer(peer.clone())
                .spawn_realtime(stop.clone(), net_prio)?;
            threads.push(handle);
            if let Err(e) = rt {
                rt_error = Some(e);
            }
            Some(queue)
        } else {
            None
        };
        let (mp, messages) = rtrb::RingBuffer::new(16);
        links.push(NetLink {
            port: n.port,
            stats: stats.clone(),
            peer: peer.clone(),
            socket: socket.try_clone()?,
            messages,
        });
        let (incoming, worker) = netaudio::receiver_link(socket, None, stats.clone());
        let (handle, rt) = worker
            .with_peer(peer.clone())
            .with_messages(mp)
            .spawn_realtime(stop.clone(), net_prio)?;
        threads.push(handle);
        if let Err(e) = rt {
            rt_error = Some(e);
        }
        let margin = (session.buffer_ms * sample_rate as f64 / 1000.0).round() as u32;
        sources.push(NetSource {
            port: n.port,
            incoming,
            receiver: Receiver::new(
                ReceiverConfig::new(n.channels, sample_rate, margin),
                stats.clone(),
            ),
            bufs: vec![vec![0.0; MAX_BLOCK]; n.channels],
            slots: slots
                .iter()
                .enumerate()
                .filter(|(_, s)| matches!(s, Source::Net { port, .. } if *port == n.port))
                .map(|(i, _)| i)
                .collect(),
            monitor,
            running: false,
        });
    }
    // Where each engine slot comes from: a local port, or (source, channel).
    let slot_map: Vec<(usize, usize)> = slots
        .iter()
        .map(|s| match s {
            Source::Local { index } => (usize::MAX, *index),
            Source::Net { port, channel } => (
                sources.iter().position(|n| n.port == *port).expect("port"),
                *channel,
            ),
        })
        .collect();

    let engine::Parts {
        mut engine,
        mut control,
        writer,
        reader,
    } = engine::new(engine::Config {
        // Continue the session's numbering: never overwrite an earlier take.
        first_take: session.takes.iter().map(|t| t.number).max().unwrap_or(0) + 1,
        ..engine::Config::new(sample_rate, slots.len(), session_dir.clone())
    });
    for (track, slot) in session.track_slots().iter().enumerate() {
        control.send(engine::Command::Assign {
            track,
            input: *slot,
        });
    }
    for (track, &strip) in session.mix.iter().enumerate() {
        control.send(engine::Command::Strip { track, strip });
    }
    control.send(engine::Command::Master(session.master));
    control.send(engine::Command::Punch(session.punch.active()));
    control.set_effects(&session.effects);
    for m in 0..session.network.len().min(engine::MONITORS) {
        control.send(engine::Command::Sends {
            monitor: m,
            gains: session.monitor_gains(m),
            returns: session.monitor_return_gains(m),
        });
    }

    threads.push(writer.spawn(stop.clone())?);
    threads.push(reader.spawn(stop.clone())?);
    let playable = session.takes.iter().map(|t| t.number).max().unwrap_or(0);
    control.set_clips(&session.engine_clips(&session_dir, playable, sample_rate));

    let mut last: Option<(u32, u64)> = None; // frame time and length of the previous cycle
    let mut clock = 0u64; // JACK frame time extended to 64 bits: the monitor mixes' clock
    let max_heard_latency = (MAX_HEARD_LATENCY_S * sample_rate as f64) as u64;
    let out_latency = engine.output_latency() as u64;
    // Monitor mix `m` (left, right) for network port `m`.
    let mut mon_bufs: Vec<[Vec<f32>; 2]> = (0..sources.len().min(engine::MONITORS))
        .map(|_| [vec![0.0; MAX_BLOCK], vec![0.0; MAX_BLOCK]])
        .collect();
    let process = jack::contrib::ClosureProcessHandler::new(
        move |_: &jack::Client, ps: &jack::ProcessScope| {
            let frames = ps.n_frames() as usize;
            let mut it = out_ports.iter_mut();
            let mut outs: [&mut [f32]; 2] =
                std::array::from_fn(|_| it.next().map_or(&mut [][..], |p| p.as_mut_slice(ps)));
            if frames > MAX_BLOCK {
                for o in outs.iter_mut() {
                    o.fill(0.0);
                }
                return jack::Control::Continue;
            }
            let now = now_ns();
            let frame_time = ps.last_frame_time();
            let skipped = last.map_or(0, |(prev, len)| {
                (frame_time.wrapping_sub(prev) as u64).saturating_sub(len)
            });
            clock = match last {
                Some((prev, _)) => clock + frame_time.wrapping_sub(prev) as u64,
                None => frame_time as u64,
            };
            last = Some((frame_time, frames as u64));
            let locals: [&[f32]; MAX_SLOTS] =
                std::array::from_fn(|i| in_ports.get(i).map_or(&[][..], |p| p.as_slice(ps)));
            assert_no_alloc::assert_no_alloc(|| {
                for s in sources.iter_mut() {
                    while let Ok(chunk) = s.incoming.pop() {
                        s.receiver.push(&chunk);
                    }
                    s.receiver.skip(skipped);
                    let n = s.bufs.len();
                    let mut it = s.bufs.iter_mut();
                    let mut bufs: [&mut [f32]; MAX_SLOTS] = std::array::from_fn(|_| {
                        it.next().map_or(&mut [][..], |b| &mut b[..frames])
                    });
                    let playout = s.receiver.process(&mut bufs[..n], frames, now);
                    s.running = playout.is_some();
                    // A musician who hears our monitor mix played this along with the mix
                    // frame `heard`; record it where that frame's material was mixed.
                    let latency = playout
                        .and_then(|p| p.heard)
                        .map(|h| (clock + out_latency) as f64 - h)
                        .filter(|l| *l >= 0.0 && *l <= max_heard_latency as f64)
                        .map_or(0, |l| l.round() as u32);
                    for &slot in &s.slots {
                        engine.set_latency(slot, latency);
                    }
                }
                let mut slot = slot_map.iter();
                let inputs: [&[f32]; MAX_SLOTS] = std::array::from_fn(|_| match slot.next() {
                    Some(&(usize::MAX, i)) => locals[i],
                    Some(&(src, ch)) => &sources[src].bufs[ch][..frames],
                    None => &[][..],
                });
                let n_mon = mon_bufs.len();
                let mut mon = mon_bufs.iter_mut();
                let mut pairs: [[&mut [f32]; 2]; engine::MONITORS] = std::array::from_fn(|_| {
                    mon.next().map_or([&mut [][..], &mut [][..]], |[l, r]| {
                        [&mut l[..frames], &mut r[..frames]]
                    })
                });
                let monitors = &mut pairs.as_flattened_mut()[..2 * n_mon];
                engine.set_stream_clock(clock);
                engine.process_with_monitors(
                    &inputs[..slot_map.len()],
                    &mut outs,
                    monitors,
                    frames,
                );
                for (s, [l, r]) in sources.iter_mut().zip(mon_bufs.iter()) {
                    if let Some(q) = s.monitor.as_mut()
                        && s.running
                    {
                        q.push(clock, UNKNOWN, &[&l[..frames], &r[..frames]], frames);
                    }
                }
            });
            jack::Control::Continue
        },
    );
    let active = client.activate_async((), process)?;
    let mut connections = Vec::new();
    if !args.no_connect {
        connect(
            active.as_client(),
            &session,
            &in_names,
            &out_names,
            &mut connections,
        );
    }

    // A local musician plays along with what comes out of the speakers, so their input
    // is aligned by the whole round trip: our output (limiter look-ahead and playback
    // latency) and the capture latency.
    let latency = |i: usize| {
        let client = active.as_client();
        let range = |name: Option<&String>, kind| {
            name.and_then(|n| client.port_by_name(n))
                .and_then(|p| p.get_latency_range(kind).ok())
                .map_or(0, |(_, max)| max)
        };
        range(in_names.get(i), jack::LatencyType::Capture)
            + range(out_names.first(), jack::LatencyType::Playback)
            + out_latency as u32
    };
    let view = gui::View {
        sample_rate,
        created,
        labels: {
            let t = session.track_slots();
            std::array::from_fn(|k| t[k].map(|s| slots[s].label()))
        },
        connections,
        rt_error,
    };
    let result = gui::run(
        &view,
        links,
        &mut control,
        &mut session,
        (&session_dir, &config),
        &|i| latency(i),
    );

    // The writer finishes what is queued before it stops.
    stop.store(true, Relaxed);
    drop(active);
    for t in threads {
        let _ = t.join();
    }
    match result? {
        Some(next) => {
            remember(&mut config, &next);
            Err(project::restart(&next, &args.name, args.no_connect))
        }
        None => Ok(()),
    }
}

/// Notes the project opened; the program works on without it.
fn remember(config: &mut project::Config, dir: &std::path::Path) {
    config.remember(dir);
    if let Err(e) = config.save() {
        eprintln!("nie zapisano konfiguracji: {e:#}");
    }
}

/// Connects local inputs (their `connect` port, else the next physical capture port) and
/// the monitor outputs to the first playback ports. Returns what was done, for the UI.
fn connect(
    client: &jack::Client,
    session: &Session,
    ins: &[String],
    outs: &[String],
    report: &mut Vec<String>,
) {
    let physical = |flag| client.ports(None, Some("audio"), flag | jack::PortFlags::IS_PHYSICAL);
    let mut capture = physical(jack::PortFlags::IS_OUTPUT).into_iter();
    let playback = physical(jack::PortFlags::IS_INPUT);
    let mut link = |src: &str, dst: &str| {
        report.push(match client.connect_ports_by_name(src, dst) {
            Ok(()) | Err(jack::Error::PortAlreadyConnected(..)) => format!("{src} → {dst}"),
            Err(e) => format!("! {src} → {dst}: {e}"),
        });
    };
    for (l, dst) in session.local.iter().zip(ins) {
        if let Some(src) = l.connect.clone().or_else(|| capture.next()) {
            link(&src, dst);
        }
    }
    for (src, dst) in outs.iter().zip(playback.iter()) {
        link(src, dst);
    }
}
