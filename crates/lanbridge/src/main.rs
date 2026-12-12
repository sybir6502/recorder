//! lanbridge: a JACK client that sends its input ports to another machine and plays a
//! stream received from the network on its output ports. Makes any program a node of a
//! LAN session (connect it in qpwgraph).

use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::Parser;
use netaudio::net::now_ns;
use netaudio::{
    PlayoutHistory, Receiver, ReceiverConfig, SampleFormat, SenderConfig, Stats, StatsSnapshot,
    UNKNOWN,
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
    /// Nazwa klienta JACK.
    #[arg(long, default_value = "lanbridge")]
    name: String,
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
    /// Nie wypisuj statystyk co sekundę.
    #[arg(long)]
    quiet: bool,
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

    let (client, _) = jack::Client::new(&args.name, jack::ClientOptions::NO_START_SERVER).context(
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
    // The receive thread also answers pings and takes pongs to our own.
    let (mut incoming, rworker) =
        netaudio::receiver_link(socket, sending.then_some(stream), rx_stats.clone());
    let (handle, rt) = rworker.spawn_realtime(stop.clone(), net_prio)?;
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

    println!("lanbridge: {sample_rate} Hz, strumień {stream:08x}");
    match dest {
        Some(d) if sending => println!("  wysyłam {} kanałów ({:?}) do {d}", args.inputs, format),
        _ => println!("  nie wysyłam (brak --send)"),
    }
    if args.outputs > 0 {
        println!(
            "  odbieram na {} → {} wyjść, zapas na wahania sieci {} ms",
            args.listen, args.outputs, args.buffer_ms
        );
    }
    match rt_outcomes.iter().find_map(|r| r.as_ref().err()) {
        None => {
            let how = match rt_outcomes.first() {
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
    let mut prev_rx = rx_stats.snapshot();
    let mut prev_tx = tx_stats.snapshot();
    while !INTERRUPTED.load(Relaxed) {
        std::thread::sleep(Duration::from_secs(1));
        if args.latency.is_none() {
            latency.store(
                jack_round_trip(active.as_client(), &in_names, &out_names) as u64,
                Relaxed,
            );
        }
        let rx = rx_stats.snapshot();
        let tx = tx_stats.snapshot();
        if !args.quiet {
            println!(
                "{}",
                status_line(&rx, &prev_rx, &tx, &prev_tx, sample_rate, &xruns)
            );
        }
        prev_rx = rx;
        prev_tx = tx;
    }

    stop.store(true, Relaxed);
    drop(active);
    for t in threads {
        let _ = t.join();
    }
    Ok(())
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
