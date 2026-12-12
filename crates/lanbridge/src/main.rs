//! lanbridge: a JACK client that sends its input ports to another machine and plays a
//! stream received from the network on its output ports. Makes any program a node of a
//! LAN session (connect it in qpwgraph).
//!
//! As a recorder's node it introduces itself by name and the musician sets their monitor:
//! "mix" (what the recorder sends) and "me" (their own inputs, heard locally without the
//! network delay), and can turn down single tracks of the mix (sent to the recorder).

mod gui;

use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::Parser;
use netaudio::net::now_ns;
use netaudio::{
    Hello, MAX_TRACKS, Name, PlayoutHistory, Receiver, ReceiverConfig, SampleFormat, SenderConfig,
    Stats, StatsSnapshot, UNKNOWN,
};

// In debug builds any allocation inside the audio callback aborts the program.
#[cfg(debug_assertions)]
#[global_allocator]
static ALLOC: assert_no_alloc::AllocDisabler = assert_no_alloc::AllocDisabler;

/// Most ports per direction.
const MAX_PORTS: usize = 16;

#[derive(Parser)]
#[command(version, about = "Mostek JACK ↔ sieć LAN (protokół netaudio)")]
struct Args {
    /// Twoja nazwa w recorderze i nazwa klienta JACK (domyślnie nazwa komputera;
    /// klient JACK nazywa się wtedy lanbridge).
    #[arg(long)]
    name: Option<String>,
    /// Wysyłaj wejścia na ten adres (host:port). Bez tego mostek tylko odbiera.
    #[arg(long)]
    send: Option<String>,
    /// Liczba wejść (kanałów wysyłanych).
    #[arg(long, default_value_t = 2)]
    inputs: usize,
    /// Adres, na którym mostek odbiera strumień.
    #[arg(long, default_value = "0.0.0.0:9500")]
    listen: SocketAddr,
    /// Liczba wyjść (kanałów odbieranych); 0 = bez odbioru.
    #[arg(long, default_value_t = 2)]
    outputs: usize,
    /// Zapas bufora odbioru na wahania sieci, ms (kabel: 2, Wi-Fi: 20-30). Bloki JACK
    /// obu stron mostek dolicza sam.
    #[arg(long, default_value_t = 2.0)]
    buffer_ms: f64,
    /// Format próbek: f32 albo s24.
    #[arg(long, default_value = "f32")]
    format: String,
    /// Opóźnienie wejście+wyjście tego komputera w próbkach (do pola `heard`);
    /// domyślnie wg JACK.
    #[arg(long)]
    latency: Option<u32>,
    /// Nie łącz portów ze sprzętem automatycznie.
    #[arg(long)]
    no_connect: bool,
    /// Bez okna: stan wypisywany w terminalu co sekundę.
    #[arg(long)]
    no_gui: bool,
    /// Bez okna i bez wypisywania stanu.
    #[arg(long)]
    quiet: bool,
}

/// Monitor levels the window sets and the audio thread reads (f32 bits), and meters the
/// audio thread fills (peaks since the last read).
pub struct Monitor {
    pub mix_gain: AtomicU32,
    pub self_gain: AtomicU32,
    pub mix_peak: AtomicU32,
    pub self_peak: AtomicU32,
}

impl Monitor {
    fn new() -> Monitor {
        Monitor {
            mix_gain: AtomicU32::new(1f32.to_bits()),
            self_gain: AtomicU32::new(1f32.to_bits()),
            mix_peak: AtomicU32::new(0),
            self_peak: AtomicU32::new(0),
        }
    }

    pub fn set(a: &AtomicU32, v: f32) {
        a.store(v.to_bits(), Relaxed);
    }

    fn get(a: &AtomicU32) -> f32 {
        f32::from_bits(a.load(Relaxed))
    }

    pub fn take_peak(a: &AtomicU32) -> f32 {
        f32::from_bits(a.swap(0, Relaxed))
    }

    fn note_peak(a: &AtomicU32, v: f32) {
        a.fetch_max(v.to_bits(), Relaxed);
    }
}

/// Introduces this node to the recorder: name and track cuts, once a second and at once
/// after a change.
pub struct Introducer {
    socket: UdpSocket,
    dest: Option<SocketAddr>,
    stream: u32,
    seq: u32,
    pub hello: Hello,
    last: Option<Instant>,
}

impl Introducer {
    pub fn tick(&mut self, changed: bool) {
        let due = self
            .last
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(1));
        let Some(dest) = self.dest else {
            return;
        };
        if !(changed || due) {
            return;
        }
        self.last = Some(Instant::now());
        self.seq = self.seq.wrapping_add(1);
        let mut buf = [0u8; netaudio::packet::MAX_DATAGRAM];
        let n = netaudio::encode_hello(self.stream, self.seq, &self.hello, &mut buf);
        let _ = self.socket.send_to(&buf[..n], dest);
    }
}

fn host_name() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "muzyk".into())
}

struct Notifications {
    xruns: Arc<AtomicU64>,
}

impl jack::NotificationHandler for Notifications {
    fn xrun(&mut self, _: &jack::Client) -> jack::Control {
        self.xruns.fetch_add(1, Relaxed);
        jack::Control::Continue
    }
}

fn main() -> Result<()> {
    let args = Args::parse();
    if args.inputs > MAX_PORTS || args.outputs > MAX_PORTS {
        bail!("najwyżej {MAX_PORTS} wejść i {MAX_PORTS} wyjść");
    }
    let format = match args.format.as_str() {
        "f32" => SampleFormat::F32,
        "s24" => SampleFormat::S24,
        f => bail!("nieznany format {f:?} (f32 albo s24)"),
    };
    let dest: Option<SocketAddr> = match &args.send {
        Some(a) => Some(
            std::net::ToSocketAddrs::to_socket_addrs(a)
                .with_context(|| format!("adres {a}"))?
                .next()
                .with_context(|| format!("adres {a} nic nie znaczy"))?,
        ),
        None => None,
    };
    let sending = dest.is_some() && args.inputs > 0;

    let node_name = args.name.clone().unwrap_or_else(host_name);
    let jack_name = args.name.clone().unwrap_or_else(|| "lanbridge".into());
    let (client, _) = jack::Client::new(&jack_name, jack::ClientOptions::NO_START_SERVER).context(
        "nie można połączyć się z serwerem JACK/PipeWire (spróbuj: pw-jack lanbridge ...)",
    )?;
    let sample_rate = client.sample_rate();
    let max_block = client.buffer_size() as usize;

    let in_ports = (1..=if sending { args.inputs } else { 0 })
        .map(|i| client.register_port(&format!("in_{i}"), jack::AudioIn::default()))
        .collect::<Result<Vec<_>, _>>()?;
    let mut out_ports = (1..=args.outputs)
        .map(|i| client.register_port(&format!("out_{i}"), jack::AudioOut::default()))
        .collect::<Result<Vec<_>, _>>()?;
    let in_names: Vec<String> = in_ports.iter().filter_map(|p| p.name().ok()).collect();
    let out_names: Vec<String> = out_ports.iter().filter_map(|p| p.name().ok()).collect();

    let socket = UdpSocket::bind(args.listen).with_context(|| format!("bind {}", args.listen))?;
    netaudio::set_low_latency(&socket);
    let stop = Arc::new(AtomicBool::new(false));
    let rx_stats = Arc::new(Stats::default());
    let tx_stats = Arc::new(Stats::default());
    let stream = netaudio::random_stream_id();
    let mut threads = Vec::new();
    // Network threads run just below the JACK audio thread (they feed it).
    // SAFETY: the client pointer is valid while `client` lives.
    let audio_prio = unsafe { jack::jack_sys::jack_client_real_time_priority(client.raw()) };
    let net_prio = (audio_prio - 5).clamp(1, 99) as u8;
    let mut rt_outcomes = Vec::new();

    let mut queue = match dest {
        Some(dest) if sending => {
            let (queue, worker) = netaudio::sender(
                SenderConfig {
                    stream,
                    channels: args.inputs,
                    sample_rate,
                    format,
                    max_block_frames: max_block,
                    dest,
                    ping_every: Some(Duration::from_secs(1)),
                },
                socket.try_clone()?,
                tx_stats.clone(),
            );
            let (handle, rt) = worker.spawn_realtime(stop.clone(), net_prio)?;
            threads.push(handle);
            rt_outcomes.push(rt);
            Some(queue)
        }
        _ => None,
    };
    let introducer = Introducer {
        socket: socket.try_clone()?,
        dest: dest.filter(|_| sending),
        stream,
        seq: 0,
        hello: Hello {
            name: Name::new(&node_name),
            count: 0,
            cuts: [0; MAX_TRACKS],
        },
        last: None,
    };
    // The receive thread also answers pings, takes pongs to our own and the recorder's
    // track list.
    let (messages_in, messages) = rtrb::RingBuffer::new(16);
    let (mut incoming, rworker) =
        netaudio::receiver_link(socket, sending.then_some(stream), rx_stats.clone());
    let (handle, rt) = rworker
        .with_messages(messages_in)
        .spawn_realtime(stop.clone(), net_prio)?;
    threads.push(handle);
    rt_outcomes.push(rt);

    let margin = (args.buffer_ms.max(0.0) * sample_rate as f64 / 1000.0).round() as u32;
    let mut receiver = Receiver::new(
        ReceiverConfig::new(args.outputs.max(1), sample_rate, margin),
        rx_stats.clone(),
    );
    let mut history = PlayoutHistory::new();
    let latency = Arc::new(AtomicU64::new(args.latency.unwrap_or(0) as u64));
    let rt_latency = latency.clone();
    // Local frame clock: JACK's frame time extended to 64 bits. It keeps running through
    // xruns, so lost cycles become gaps in the stream instead of shifting its clock.
    let mut clock: u64 = 0;
    let mut last: Option<(u32, u64)> = None; // frame time and length of the previous cycle
    let monitor = Arc::new(Monitor::new());
    let rt_monitor = monitor.clone();
    // Gains used at the end of the last block (they glide across a block).
    let (mut mix_was, mut self_was) = (1.0f32, 1.0f32);

    let process = jack::contrib::ClosureProcessHandler::new(
        move |_: &jack::Client, ps: &jack::ProcessScope| {
            let frames = ps.n_frames() as usize;
            let now = now_ns();
            let frame_time = ps.last_frame_time();
            let mut skipped = 0;
            if let Some((prev, prev_len)) = last {
                let delta = frame_time.wrapping_sub(prev) as u64;
                clock += delta;
                skipped = delta.saturating_sub(prev_len);
            }
            last = Some((frame_time, frames as u64));
            let mut it = out_ports.iter_mut();
            let mut outs: [&mut [f32]; MAX_PORTS] =
                std::array::from_fn(|_| it.next().map_or(&mut [][..], |p| p.as_mut_slice(ps)));
            let ins: [&[f32]; MAX_PORTS] =
                std::array::from_fn(|i| in_ports.get(i).map_or(&[][..], |p| p.as_slice(ps)));
            assert_no_alloc::assert_no_alloc(|| {
                while let Ok(chunk) = incoming.pop() {
                    receiver.push(&chunk);
                }
                let n_out = args.outputs;
                receiver.skip(skipped);
                let playout = if n_out > 0 {
                    receiver.process(&mut outs[..n_out], frames, now)
                } else {
                    None
                };
                // Monitor: the received mix and our own inputs, each at its level.
                let m = &rt_monitor;
                let (mix_to, self_to) = (Monitor::get(&m.mix_gain), Monitor::get(&m.self_gain));
                let n_in = if sending { args.inputs } else { 0 };
                let step = |from: f32, to: f32, k: usize| {
                    from + (to - from) * (k + 1) as f32 / frames as f32
                };
                let (mut mix_peak, mut self_peak) = (0.0f32, 0.0f32);
                for (c, out) in outs[..n_out].iter_mut().enumerate() {
                    let own = (n_in > 0).then(|| ins[c % n_in]);
                    for (k, y) in out[..frames].iter_mut().enumerate() {
                        let x = *y * step(mix_was, mix_to, k);
                        mix_peak = mix_peak.max(x.abs());
                        let me = own
                            .and_then(|i| i.get(k))
                            .map_or(0.0, |v| v * step(self_was, self_to, k));
                        self_peak = self_peak.max(me.abs());
                        *y = x + me;
                    }
                }
                Monitor::note_peak(&m.mix_peak, mix_peak);
                Monitor::note_peak(&m.self_peak, self_peak);
                (mix_was, self_was) = (mix_to, self_to);
                history.record(clock, playout);
                if let Some(q) = queue.as_mut() {
                    let heard = if playout.is_some() {
                        history.heard(clock, rt_latency.load(Relaxed))
                    } else {
                        UNKNOWN
                    };
                    q.push(clock, heard, &ins[..args.inputs], frames);
                }
            });
            jack::Control::Continue
        },
    );
    let xruns = Arc::new(AtomicU64::new(0));
    let active = client.activate_async(
        Notifications {
            xruns: xruns.clone(),
        },
        process,
    )?;

    if !args.no_connect {
        connect_hardware(active.as_client(), &in_names, &out_names);
    }

    let rt_warning = rt_outcomes.iter().find_map(|r| r.as_ref().err()).cloned();
    let mut every_second = || {
        if args.latency.is_none() {
            latency.store(
                jack_round_trip(active.as_client(), &in_names, &out_names) as u64,
                Relaxed,
            );
        }
    };
    if args.no_gui || args.quiet {
        terminal(TerminalArgs {
            args: &args,
            sample_rate,
            stream,
            format,
            dest: dest.filter(|_| sending),
            rt_outcomes: &rt_outcomes,
            rx_stats: &rx_stats,
            tx_stats: &tx_stats,
            xruns: &xruns,
            introducer,
            every_second: &mut every_second,
        });
    } else {
        gui::run(gui::Ui {
            node_name,
            sample_rate,
            sending_to: dest.filter(|_| sending),
            listen: args.listen,
            rx: rx_stats.clone(),
            tx: tx_stats.clone(),
            monitor: monitor.clone(),
            introducer,
            messages,
            rt_warning,
            xruns: xruns.clone(),
            every_second: &mut every_second,
        })?;
    }

    stop.store(true, Relaxed);
    drop(active);
    for t in threads {
        let _ = t.join();
    }
    Ok(())
}

struct TerminalArgs<'a> {
    args: &'a Args,
    sample_rate: u32,
    stream: u32,
    format: SampleFormat,
    dest: Option<SocketAddr>,
    rt_outcomes: &'a [Result<netaudio::Realtime, String>],
    rx_stats: &'a Stats,
    tx_stats: &'a Stats,
    xruns: &'a AtomicU64,
    introducer: Introducer,
    every_second: &'a mut dyn FnMut(),
}

/// Without a window: prints the setup and a status line every second until Ctrl+C.
fn terminal(t: TerminalArgs) {
    let (args, sample_rate, stream, format) = (t.args, t.sample_rate, t.stream, t.format);
    println!(
        "lanbridge: {sample_rate} Hz, strumień {stream:08x}, nazwa {}",
        t.introducer.hello.name.as_str()
    );
    match t.dest {
        Some(d) => println!("  wysyłam {} kanałów ({:?}) do {d}", args.inputs, format),
        _ => println!("  nie wysyłam (brak --send)"),
    }
    if args.outputs > 0 {
        println!(
            "  odbieram na {} → {} wyjść, zapas na wahania sieci {} ms",
            args.listen, args.outputs, args.buffer_ms
        );
    }
    match t.rt_outcomes.iter().find_map(|r| r.as_ref().err()) {
        None => {
            let how = match t.rt_outcomes.first() {
                Some(Ok(netaudio::Realtime::RtKit(p))) => format!("{p}, przez rtkit"),
                Some(Ok(netaudio::Realtime::Direct(p))) => p.to_string(),
                _ => String::new(),
            };
            println!("  wątki sieciowe: priorytet czasu rzeczywistego ({how})");
        }
        Some(e) => {
            println!(
                "  uwaga: wątki sieciowe bez priorytetu czasu rzeczywistego - możliwe \
                 pojedyncze trzaski.\n  Naprawa: sudo usermod -aG pipewire $USER, potem \
                 wyloguj się i zaloguj ponownie. ({e})"
            );
        }
    }
    println!("  Ctrl+C kończy.");

    install_signal_handlers();
    let mut introducer = t.introducer;
    let mut prev_rx = t.rx_stats.snapshot();
    let mut prev_tx = t.tx_stats.snapshot();
    while !INTERRUPTED.load(Relaxed) {
        std::thread::sleep(Duration::from_secs(1));
        (t.every_second)();
        introducer.tick(false);
        let rx = t.rx_stats.snapshot();
        let tx = t.tx_stats.snapshot();
        if !args.quiet {
            println!(
                "{}",
                status_line(&rx, &prev_rx, &tx, &prev_tx, sample_rate, t.xruns)
            );
        }
        prev_rx = rx;
        prev_tx = tx;
    }
}

fn status_line(
    rx: &StatsSnapshot,
    prx: &StatsSnapshot,
    tx: &StatsSnapshot,
    ptx: &StatsSnapshot,
    sample_rate: u32,
    xruns: &AtomicU64,
) -> String {
    let ms = |frames: i64| frames as f64 * 1000.0 / sample_rate as f64;
    let mut s = String::new();
    if rx.stream != 0 {
        s += &format!(
            "odbiór {:08x}: {} pak/s {:.1} Mbit/s, bufor {:.1} ms (cel {:.1}), \
             zegar {:+.1} ppm, zgubione {}, spóźnione {}, braki {} ramek, ukryte {} ramek, \
             resync {}",
            rx.stream,
            rx.packets - prx.packets,
            (rx.bytes - prx.bytes) as f64 * 8e-6,
            ms(rx.fill),
            ms(rx.target),
            rx.ratio_ppb as f64 / 1000.0,
            rx.lost,
            rx.late,
            rx.underrun_frames,
            rx.concealed_frames,
            rx.resyncs,
        );
        if rx.rate != 0 && rx.rate != sample_rate as u64 {
            s += &format!(" ! nadawca ma {} Hz, a my {sample_rate} Hz", rx.rate);
        }
    } else {
        s += "odbiór: czekam na strumień";
    }
    if tx.sent_packets > 0 || ptx.sent_packets > 0 {
        s += &format!(" | nadawanie: {} pak/s", tx.sent_packets - ptx.sent_packets);
        // Pongs to our pings arrive on the receive thread.
        if rx.rtt_us > 0 {
            s += &format!(", rtt {:.2} ms", rx.rtt_us as f64 / 1000.0);
        }
        if tx.send_overflow + tx.send_errors > 0 {
            s += &format!(
                ", przepełnienia {}, błędy {}",
                tx.send_overflow, tx.send_errors
            );
        }
    }
    let x = xruns.load(Relaxed);
    if x > 0 {
        s += &format!(" | xrun {x}");
    }
    s
}

/// Connects inputs from and outputs to the first physical ports.
fn connect_hardware(client: &jack::Client, ins: &[String], outs: &[String]) {
    let physical = |flag| client.ports(None, Some("audio"), flag | jack::PortFlags::IS_PHYSICAL);
    let capture = physical(jack::PortFlags::IS_OUTPUT);
    let playback = physical(jack::PortFlags::IS_INPUT);
    for (src, dst) in capture.iter().zip(ins) {
        report(client.connect_ports_by_name(src, dst), src, dst);
    }
    if !playback.is_empty() {
        for (src, dst) in outs.iter().zip(playback.iter().cycle()) {
            report(client.connect_ports_by_name(src, dst), src, dst);
        }
    }
}

fn report(r: Result<(), jack::Error>, src: &str, dst: &str) {
    match r {
        Ok(()) | Err(jack::Error::PortAlreadyConnected(..)) => println!("  {src} → {dst}"),
        Err(e) => println!("  ! {src} → {dst}: {e}"),
    }
}

/// Capture latency of our first input + playback latency of our first output, as JACK
/// reports them for whatever is connected now.
fn jack_round_trip(client: &jack::Client, ins: &[String], outs: &[String]) -> u32 {
    let latency = |name: Option<&String>, kind| {
        name.and_then(|n| client.port_by_name(n))
            .and_then(|p| p.get_latency_range(kind).ok())
            .map_or(0, |(_, max)| max)
    };
    latency(ins.first(), jack::LatencyType::Capture)
        + latency(outs.first(), jack::LatencyType::Playback)
}

static INTERRUPTED: AtomicBool = AtomicBool::new(false);

/// Makes SIGINT/SIGTERM set [`INTERRUPTED`] (async-signal-safe: one atomic store).
fn install_signal_handlers() {
    extern "C" fn handle(_: i32) {
        INTERRUPTED.store(true, Relaxed);
    }
    unsafe extern "C" {
        fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
    }
    // SAFETY: the handler only performs an atomic store.
    unsafe {
        signal(2, handle);
        signal(15, handle);
    }
}
