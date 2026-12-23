//! Window: transport and status at the top, the console (16 channel strips and the master)
//! in the middle and the equaliser of the selected strip at the bottom.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};

use crate::announce::{self, Announcer};
use eframe::egui::{self, Align2, Color32, FontId, Key, Pos2, Rect, RichText, Sense, Stroke, Vec2};
use engine::dsp::eq::{
    GRAPHIC_BANDS, GRAPHIC_FREQS, GRAPHIC_MAX_DB, MAX_FREQ, MAX_Q, MIN_FREQ, MIN_Q, PARAM_MAX_DB,
};
use engine::dsp::gate::{MAX_THRESHOLD_DB, MIN_THRESHOLD_DB};
use engine::dsp::{EqSettings, Shape, gain_to_db};
use engine::dsp::{compressor, delay, reverb};
use engine::{
    Command, Control, Effects, FADER_MAX_DB, FADER_MIN_DB, FX_BUSES, REVERB, Strip, TRACKS,
    TRIM_MAX_DB,
};

use crate::NetLink;
use crate::project::{self, Config};
use crate::session::{Punch, PunchRange, Region, Session, TEMPO_RANGE, Take};

mod timeline;

/// What the window shows besides the session and the engine status.
pub struct View {
    pub sample_rate: u32,
    pub created: bool,
    /// Source of each track, if any.
    pub labels: [Option<String>; TRACKS],
    pub connections: Vec<String>,
    pub rt_error: Option<String>,
}

const STRIP_W: f32 = 66.0;
const METER_W: f32 = 7.0;
/// Meter range, dBFS.
const METER_FLOOR: f32 = -60.0;
const METER_TOP: f32 = 6.0;
/// Meters fall this many dB per second.
const METER_FALL: f32 = 30.0;
/// Input level counted as clipping, and how long its light stays on.
const CLIP: f32 = 0.99;
const CLIP_HOLD: Duration = Duration::from_secs(2);
/// Mixer changes are saved this long after the last one.
const SAVE_AFTER: Duration = Duration::from_secs(2);
/// Seconds a punch-in recording starts before its range.
const PRE_ROLL_S: u64 = 2;
/// EQ curve range, dB.
const CURVE_DB: f32 = 18.0;

const RED: Color32 = Color32::from_rgb(220, 50, 50);
const DARK_RED: Color32 = Color32::from_rgb(110, 30, 30);
const YELLOW: Color32 = Color32::from_rgb(230, 190, 40);
const GREEN: Color32 = Color32::from_rgb(70, 190, 90);
const ORANGE: Color32 = Color32::from_rgb(240, 140, 40);
const BLUE: Color32 = Color32::from_rgb(90, 160, 240);
const PURPLE: Color32 = Color32::from_rgb(180, 130, 240);
const TEAL: Color32 = Color32::from_rgb(70, 200, 190);
/// Effect buses: name, one-letter tag on the strips' send controls, colour.
const FX: [(&str, &str, Color32); FX_BUSES] = [("Pogłos", "P", PURPLE), ("Echo", "E", TEAL)];
/// Effect changes reach the engine at most this often (a new reverb is built each time).
const FX_EVERY: Duration = Duration::from_millis(100);
const BAND_COLORS: [Color32; 4] = [
    Color32::from_rgb(240, 120, 120),
    Color32::from_rgb(240, 200, 90),
    Color32::from_rgb(110, 210, 130),
    Color32::from_rgb(120, 170, 250),
];

/// A take asked for or being recorded.
struct Pending {
    number: u32,
    tracks: Vec<usize>,
    asked: Instant,
    /// The engine confirmed the start.
    started: bool,
    /// A punch-in: its range and what it is laid over.
    punch: Option<Punch>,
}

/// A track name being edited.
struct Rename {
    track: usize,
    text: String,
    focus: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Console,
    Timeline,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Selected {
    Track(usize),
    Master,
    Effect(usize),
}

/// A meter level that falls slowly.
#[derive(Clone, Copy)]
struct Meter {
    db: f32,
}

impl Default for Meter {
    fn default() -> Self {
        Meter {
            db: f32::NEG_INFINITY,
        }
    }
}

impl Meter {
    fn update(&mut self, peak: f32, dt: f32) {
        let db = if peak > 0.0 {
            gain_to_db(peak)
        } else {
            f32::NEG_INFINITY
        };
        self.db = db.max(self.db.max(METER_FLOOR) - METER_FALL * dt);
    }
}

/// A network input and what its node told us.
struct Node {
    link: NetLink,
    hello: Option<netaudio::Hello>,
}

/// How often the track list goes to every node.
const TRACKS_EVERY: Duration = Duration::from_secs(1);

struct Gui<'a> {
    view: &'a View,
    nodes: Vec<Node>,
    control_stream: u32,
    control_seq: u32,
    /// Announces the session and sends the transport state (none if it could not start).
    announcer: Option<&'a Announcer>,
    last_tracks: Instant,
    control: &'a mut Control,
    session: &'a mut Session,
    dir: &'a Path,
    latency: &'a dyn Fn(usize) -> u32,
    armed: [bool; TRACKS],
    input: [Meter; TRACKS],
    post: [Meter; TRACKS],
    /// Compressor gain reduction shown per track, dB (falls slowly).
    comp: [f32; TRACKS],
    clip: [Option<Instant>; TRACKS],
    master: [Meter; 2],
    returns: [Meter; FX_BUSES],
    reduction: f32,
    take: Option<Pending>,
    /// Takes up to this number were complete when the window opened.
    playable_base: u32,
    /// Latest complete take the engine's clips were built with.
    written_seen: u32,
    /// Last take recorded in this run (0: none).
    last_recorded: u32,
    /// The "clear the session?" dialog is open.
    confirm_clear: bool,
    /// The track being renamed and the name typed so far.
    rename: Option<Rename>,
    /// Remembered projects, for the project menu.
    config: &'a Config,
    /// The new-project form, while it is open.
    project_form: Option<project::Form>,
    /// The project to open next (the program restarts with it).
    switch: &'a std::cell::RefCell<Option<PathBuf>>,
    /// What the window shows below the transport.
    mode: Mode,
    tl: timeline::State,
    /// The timeline changed while playing: play on from the same place with it.
    relocate: bool,

    /// The tracks' recordings changed: hand them to the engine again.
    clips_dirty: bool,
    /// Position being dragged on the timeline bar, seconds.
    seek: Option<f64>,
    message: String,
    selected: Selected,
    /// The console shows the sends to this musician's monitor mix (`None`: main mix).
    monitor_view: Option<usize>,
    /// Unsaved mixer changes, since.
    dirty: Option<Instant>,
    /// Effect settings not yet handed to the engine, and when they last were.
    fx_pending: bool,
    fx_sent: Instant,
    last_latency: Instant,
    last_frame: Instant,
    quitting: bool,
}

/// The window icon (X11; on Wayland the desktop uses the icon of `recorder.desktop`).
pub(crate) fn icon() -> egui::IconData {
    eframe::icon_data::from_png_bytes(include_bytes!("../assets/recorder-256.png"))
        .unwrap_or_default()
}

/// Runs the window until it is closed. `latency(i)` is the capture latency of local input
/// `i`. The session is saved when the window closes.
pub fn run(
    view: &View,
    links: Vec<NetLink>,
    control: &mut Control,
    session: &mut Session,
    (dir, config): (&Path, &Config),
    latency: &dyn Fn(usize) -> u32,
) -> Result<Option<PathBuf>> {
    let switch = std::cell::RefCell::new(None);
    let title = format!(
        "recorder - {}",
        dir.file_name().unwrap_or(dir.as_os_str()).to_string_lossy()
    );
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(title)
            .with_app_id("recorder")
            .with_inner_size([1400.0, 900.0])
            .with_min_inner_size([900.0, 640.0])
            .with_icon(icon()),
        ..Default::default()
    };
    let before = session.clone();
    let playable_base = session.takes.iter().map(|t| t.number).max().unwrap_or(0);
    let message = if view.created {
        format!(
            "Nowy projekt: przypisanie wejść w {}",
            dir.join(crate::session::FILE).display()
        )
    } else {
        String::new()
    };
    // Input `i` of the announcer is node `i`, so all of them or none.
    let inputs: Option<Vec<_>> = session
        .network
        .iter()
        .zip(&links)
        .map(|(net, link)| {
            Some(announce::Input {
                port: net.port,
                channels: net.channels as u8,
                stats: link.stats.clone(),
                peer: link.peer.clone(),
                socket: link.socket.try_clone().ok()?,
            })
        })
        .collect();
    let announcer = inputs.and_then(|inputs| {
        Announcer::start(
            &project::project_name(dir),
            view.sample_rate,
            control.status.clone(),
            inputs,
        )
    });
    if let Some(a) = &announcer {
        a.set_tempo(session.tempo.bpm, session.tempo.beats_per_bar);
    }
    let result = eframe::run_native(
        "recorder",
        options,
        Box::new(|cc| {
            cc.egui_ctx.set_visuals(egui::Visuals::dark());
            Ok(Box::new(Gui {
                view,
                nodes: links
                    .into_iter()
                    .map(|link| Node { link, hello: None })
                    .collect(),
                control_stream: netaudio::random_stream_id(),
                control_seq: 0,
                announcer: announcer.as_ref(),
                last_tracks: Instant::now() - TRACKS_EVERY,
                control,
                session: &mut *session,
                dir,
                latency,
                armed: [false; TRACKS],
                input: [Meter::default(); TRACKS],
                post: [Meter::default(); TRACKS],
                clip: [None; TRACKS],
                master: [Meter::default(); 2],
                comp: [0.0; TRACKS],
                returns: [Meter::default(); FX_BUSES],
                reduction: 0.0,
                take: None,
                playable_base,
                written_seen: 0,
                last_recorded: 0,
                confirm_clear: false,
                rename: None,
                config,
                project_form: None,
                switch: &switch,
                mode: Mode::Console,
                tl: timeline::State::new(),
                relocate: false,

                clips_dirty: false,
                seek: None,
                message,
                selected: Selected::Track(0),
                monitor_view: None,
                dirty: None,
                fx_pending: false,
                fx_sent: Instant::now(),
                last_latency: Instant::now() - Duration::from_secs(10),
                last_frame: Instant::now(),
                quitting: false,
            }))
        }),
    )
    .map_err(|e| anyhow!("nie udało się otworzyć okna: {e}"));
    if *session != before {
        session.save(dir)?;
    }
    result?;
    Ok(switch.take())
}

impl Gui<'_> {
    fn recording(&self) -> bool {
        self.control.status.recording.load(Relaxed)
    }

    /// Name of a track: its node's name and channel once the node introduced itself,
    /// else where it comes from.
    fn track_label(&self, track: usize) -> Option<String> {
        for (i, node) in self.nodes.iter().enumerate() {
            let own = self.session.own_tracks(i);
            if own.contains(&track)
                && let Some(h) = &node.hello
                && !h.name.as_str().is_empty()
            {
                return Some(format!("{} {}", h.name.as_str(), track - own.start + 1));
            }
        }
        self.view.labels[track].clone()
    }

    /// What a track shows as its name: the name given to it, its input (or musician), or
    /// the track it is a copy of.
    fn track_title(&self, track: usize) -> Option<String> {
        if let Some(name) = self.session.names.get(track).cloned().flatten() {
            return Some(name);
        }
        self.track_label(track).or_else(|| {
            let of = self.session.copy_of.get(track).copied().flatten()?;
            Some(match self.session.names.get(of - 1).cloned().flatten() {
                Some(name) => format!("{name} (kopia)"),
                None => format!("kopia {of}"),
            })
        })
    }

    /// Hover text of a track's name: its name, where its sound comes from and how to
    /// rename it.
    fn track_hover(&self, track: usize) -> String {
        let title = self.track_title(track);
        let source = match (self.track_label(track), self.session.copy_of[track]) {
            (Some(l), _) => format!("wejście: {l}"),
            (None, Some(of)) => {
                format!("kopia ścieżki {of} - bez wejścia, więc się nie nagrywa")
            }
            (None, None) => "bez wejścia (session.json)".into(),
        };
        match title {
            Some(t) if self.session.names[track].is_some() => {
                format!("{t}\n{source}\nDwuklik: zmień nazwę")
            }
            _ => format!("{source}\nDwuklik: nadaj nazwę"),
        }
    }

    /// Opens project `dir` instead of this one: the session is saved and the program
    /// starts again with it.
    fn switch_project(&mut self, ctx: &egui::Context, dir: PathBuf) {
        if self.take.is_some() || self.recording() {
            self.message = "Najpierw zatrzymaj nagrywanie".into();
            return;
        }
        if dir == self.dir {
            return;
        }
        *self.switch.borrow_mut() = Some(dir);
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    /// The project menu: new, open, recent.
    fn project_menu(&mut self, ui: &mut egui::Ui) {
        if ui.button("Nowy projekt…").clicked() {
            self.project_form = Some(project::Form::new());
            ui.close();
        }
        if ui.button("Otwórz projekt…").clicked() {
            ui.close();
            if let Some(dir) = rfd::FileDialog::new()
                .set_title("Otwórz projekt (katalog z session.json)")
                .set_directory(self.dir.parent().unwrap_or(self.dir))
                .pick_folder()
            {
                if project::is_project(&dir) {
                    self.switch_project(ui.ctx(), dir);
                } else {
                    self.message = format!(
                        "{} nie jest projektem recordera (brak session.json)",
                        dir.display()
                    );
                }
            }
        }
        let recent: Vec<PathBuf> = self
            .config
            .recent_projects()
            .filter(|p| p.as_path() != self.dir)
            .cloned()
            .collect();
        if !recent.is_empty() {
            ui.separator();
            ui.label(RichText::new("Ostatnie").weak());
            for p in recent {
                if ui
                    .button(project::project_name(&p))
                    .on_hover_text(p.display().to_string())
                    .clicked()
                {
                    ui.close();
                    self.switch_project(ui.ctx(), p);
                }
            }
        }
    }

    /// The new-project form over the window.
    fn project_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut form) = self.project_form.take() else {
            return;
        };
        let mut choice = None;
        let mut cancel = false;
        let modal = egui::Modal::new(egui::Id::unique("new-project")).show(ctx, |ui| {
            ui.set_width(480.0);
            choice = form.ui(ui, self.config, Some(self.dir));
            ui.add_space(8.0);
            if ui.button("Anuluj").clicked() {
                cancel = true;
            }
        });
        if modal.should_close() {
            cancel = true;
        }
        match choice {
            Some(c) => match project::chosen_dir(c) {
                Ok(dir) => self.switch_project(ctx, dir),
                Err(e) => {
                    self.message = format!("Nie udało się utworzyć projektu: {e:#}");
                }
            },
            None if !cancel => self.project_form = Some(form),
            None => {}
        }
    }

    /// Opens the editor of a track's name.
    fn start_rename(&mut self, track: usize) {
        self.rename = Some(Rename {
            track,
            text: self.session.names[track].clone().unwrap_or_default(),
            focus: true,
        });
    }

    /// The editor of a track's name.
    fn rename_dialog(&mut self, ctx: &egui::Context) {
        let Some(e) = self.rename.as_mut() else {
            return;
        };
        let (mut save, mut cancel) = (false, false);
        let hint = self.view.labels[e.track]
            .clone()
            .unwrap_or_else(|| "np. „gitara solo”".into());
        let modal = egui::Modal::new(egui::Id::unique("track-name")).show(ctx, |ui| {
            ui.set_width(360.0);
            ui.heading(format!("Nazwa ścieżki {}", e.track + 1));
            ui.label(RichText::new("Pusta nazwa przywraca domyślną (wejście albo muzyk).").weak());
            ui.add_space(6.0);
            let r = ui.add(
                egui::TextEdit::singleline(&mut e.text)
                    .char_limit(crate::session::NAME_MAX)
                    .desired_width(f32::INFINITY)
                    .hint_text(hint),
            );
            if std::mem::take(&mut e.focus) {
                r.request_focus();
            }
            if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                save = true;
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui
                    .button(RichText::new("Zapisz").strong())
                    .on_hover_text("Enter")
                    .clicked()
                {
                    save = true;
                }
                if ui.button("Anuluj").clicked() {
                    cancel = true;
                }
            });
        });
        if modal.should_close() {
            cancel = true;
        }
        if save {
            if let Some(e) = self.rename.take() {
                self.session.set_name(e.track, &e.text);
                self.dirty.get_or_insert_with(Instant::now);
            }
        } else if cancel {
            self.rename = None;
        }
    }

    /// Copies a track with its blocks and settings to a free track.
    fn duplicate_track(&mut self, track: usize) {
        if self.take.is_some() {
            self.message = "Ścieżki kopiuje się po zatrzymaniu nagrywania".into();
            return;
        }
        match self.session.duplicate_track(track) {
            Some(to) => {
                self.message = format!(
                    "Ścieżka {} skopiowana na ścieżkę {} - kopię można edytować, ale nie nagrywać",
                    track + 1,
                    to + 1
                );
                self.track_changed(to);
            }
            None => {
                self.message =
                    "Brak wolnej ścieżki (bez wejścia, bloków i etykiet) na kopię".into();
            }
        }
    }

    /// Removes a copy of a track; the recordings stay on disk.
    fn remove_copy(&mut self, track: usize) {
        if self.take.is_some() {
            self.message = "Kopię usuwa się po zatrzymaniu nagrywania".into();
            return;
        }
        if self.session.remove_copy(track) {
            if self.tl.sel.is_some_and(|(k, _)| k == track) {
                self.tl.sel = None;
            }
            self.track_changed(track);
        }
    }

    /// Sends a track's changed settings, monitor sends and blocks to the engine.
    fn track_changed(&mut self, track: usize) {
        let strip = self.session.mix[track];
        self.control.send(Command::Strip { track, strip });
        for i in 0..self.nodes.len() {
            self.send_monitor(i);
        }
        self.clips_dirty = true;
        self.relocate = true;
        self.dirty.get_or_insert_with(Instant::now);
    }

    /// The track menu: copying the track, or removing a copy.
    fn track_menu(&mut self, ui: &mut egui::Ui, track: usize) {
        if ui.button("Zmień nazwę…").clicked() {
            self.start_rename(track);
            ui.close();
        }
        let filled = !self.session.lanes[track].is_empty();
        if ui
            .add_enabled(filled, egui::Button::new("Duplikuj ścieżkę"))
            .on_hover_text(
                "Kopia z blokami i ustawieniami na wolnej ścieżce - do edycji (np. harmonii), bez nagrywania",
            )
            .clicked()
        {
            self.duplicate_track(track);
            ui.close();
        }
        if self.session.copy_of[track].is_some()
            && ui
                .button("Usuń kopię")
                .on_hover_text("Zwalnia ścieżkę; nagrania zostają na dysku")
                .clicked()
        {
            self.remove_copy(track);
            ui.close();
        }
    }

    /// Monitor mix of node `i`: the session's sends times the musician's own cuts.
    fn send_monitor(&mut self, i: usize) {
        if i >= engine::MONITORS {
            return;
        }
        let mut gains = self.session.monitor_gains(i);
        if let Some(h) = &self.nodes[i].hello {
            for (t, g) in gains.iter_mut().enumerate() {
                *g *= h.gain(t);
            }
        }
        self.control.send(Command::Sends {
            monitor: i,
            gains,
            returns: self.session.monitor_return_gains(i),
        });
    }

    /// The session's tempo and metre, which the nodes follow.
    fn tempo_box(&mut self, ui: &mut egui::Ui) {
        let before = self.session.tempo;
        let t = &mut self.session.tempo;
        ui.vertical(|ui| {
            ui.add(
                egui::DragValue::new(&mut t.bpm)
                    .range(TEMPO_RANGE.0..=TEMPO_RANGE.1)
                    .speed(0.2)
                    .max_decimals(2)
                    .suffix(" BPM"),
            )
            .on_hover_text(
                "Tempo sesji: dostają je muzycy (np. LFO kcompanion idzie w tym tempie). \
                 Przeciągnij albo kliknij dwa razy i wpisz.",
            );
            ui.horizontal(|ui| {
                ui.label(RichText::new("metrum").small().weak());
                ui.add(
                    egui::DragValue::new(&mut t.beats_per_bar)
                        .range(1..=netaudio::packet::MAX_BEATS_PER_BAR)
                        .speed(0.05)
                        .suffix("/4"),
                )
                .on_hover_text("Ćwierćnut w takcie");
            });
        });
        if self.session.tempo != before {
            self.session.tempo = self.session.tempo.clamped();
            self.dirty.get_or_insert_with(Instant::now);
            if let Some(a) = self.announcer {
                a.set_tempo(self.session.tempo.bpm, self.session.tempo.beats_per_bar);
            }
        }
    }

    /// Control messages from the nodes, and our track list to them.
    fn talk_to_nodes(&mut self) {
        for i in 0..self.nodes.len() {
            let mut changed = false;
            while let Ok(m) = self.nodes[i].link.messages.pop() {
                if let netaudio::Control::Hello(h) = m
                    && self.nodes[i].hello != Some(h)
                {
                    self.nodes[i].hello = Some(h);
                    changed = true;
                }
            }
            if changed {
                self.send_monitor(i);
                if let (Some(a), Some(h)) = (self.announcer, self.nodes[i].hello) {
                    a.set_name(i, h.name);
                }
            }
        }
        if self.last_tracks.elapsed() < TRACKS_EVERY {
            return;
        }
        self.last_tracks = Instant::now();
        let mut buf = [0u8; 1500];
        for (i, node) in self.nodes.iter().enumerate() {
            let Some(peer) = node.link.peer.get() else {
                continue;
            };
            let own = self.session.own_tracks(i);
            let mut list = netaudio::Tracks {
                count: TRACKS as u8,
                ..Default::default()
            };
            for (t, info) in list.tracks[..TRACKS].iter_mut().enumerate() {
                info.name = netaudio::Name::new(&self.track_title(t).unwrap_or_default());
                if self.view.labels[t].is_some() || !self.session.lanes[t].is_empty() {
                    info.flags |= netaudio::TRACK_ACTIVE;
                }
                if own.contains(&t) {
                    info.flags |= netaudio::TRACK_OWN;
                }
            }
            self.control_seq = self.control_seq.wrapping_add(1);
            let n = netaudio::encode_tracks(self.control_stream, self.control_seq, &list, &mut buf);
            let _ = node.link.socket.send_to(&buf[..n], peer);
        }
    }

    /// Engine status: latencies, the take's progress, meters.
    fn poll(&mut self) {
        self.talk_to_nodes();
        if self.last_latency.elapsed() >= Duration::from_secs(1) {
            self.last_latency = Instant::now();
            for i in 0..self.session.local.len() {
                self.control.send(Command::Latency {
                    input: i,
                    frames: (self.latency)(i),
                });
            }
        }
        let recording = self.recording();
        let status = &self.control.status;
        if let Some(t) = self.take.as_mut()
            && recording
            && status.take.load(Relaxed) == t.number
        {
            t.started = true;
        }
        match &self.take {
            Some(t) if t.started && !recording => {
                // The take ended: remember it in the session.
                let seconds = status.position.load(Relaxed) as f64 / self.view.sample_rate as f64;
                let number = t.number;
                self.last_recorded = number;
                let tracks = t.tracks.clone();
                let start = status.take_start.load(Relaxed);
                let end = start + status.position.load(Relaxed);
                // A punch-in plays only where it was recorded.
                let punch = t.punch.clone().map(|p| Punch {
                    from: p.from.max(start),
                    to: p.to.min(end),
                    ..p
                });
                let missed = punch.as_ref().is_some_and(|p| p.from >= p.to);
                if !missed {
                    let trim = punch.as_ref().map(|p| (p.from - start, p.to - start));
                    for &track in &tracks {
                        let r = Region {
                            take: number,
                            offset: start as i64,
                            trim,
                            source: None,
                        };
                        self.session.add_region(track - 1, r);
                    }
                }
                let what = if punch.is_some() {
                    format!("Wstawka {number} zapisana")
                } else {
                    format!("Podejście {number} zapisane")
                };
                self.session.takes.push(Take {
                    number,
                    seconds,
                    tracks,
                    start,
                    punch,
                });
                self.clips_dirty = true;
                self.take = None;
                self.message = match self.session.save(self.dir) {
                    Ok(()) if missed => {
                        self.dirty = None;
                        format!(
                            "Nagrywanie skończyło się przed zakresem - podejście {number} nie gra"
                        )
                    }
                    Ok(()) => {
                        self.dirty = None;
                        format!("{what} ({seconds:.1} s)")
                    }
                    Err(e) => format!("Błąd zapisu sesji: {e}"),
                };
            }
            // The engine did not start it (the last take was still finishing).
            // (Starting waits for playback to cue, which takes a fraction of a second.)
            Some(t) if !t.started && t.asked.elapsed() > Duration::from_secs(5) => {
                self.take = None;
                self.message = "Nagrywanie nie ruszyło - spróbuj jeszcze raz".into();
            }
            _ => {}
        }
        // A punch-in stops shortly after its range.
        if let Some(p) = self.take.as_ref().and_then(|t| t.punch.as_ref())
            && recording
            && self.control.status.timeline.load(Relaxed) > p.to + self.view.sample_rate as u64 / 2
        {
            self.control.send(Command::Stop);
        }
        // New recordings play once the writer has finished their files.
        let written = self.control.status.last_take_written.load(Relaxed);
        if written != self.written_seen || self.clips_dirty {
            self.written_seen = written;
            self.clips_dirty = false;
            let playable = self.playable();
            self.control.set_clips(&self.session.engine_clips(
                self.dir,
                playable,
                self.view.sample_rate,
            ));
            // Play on with the changed timeline.
            if std::mem::take(&mut self.relocate) && self.playing() && !self.recording() {
                let pos = self.control.status.timeline.load(Relaxed);
                self.control.send(Command::Locate(pos));
            }
        }
        let status = &self.control.status;
        let now = Instant::now();
        let dt = (now - self.last_frame).as_secs_f32().min(0.5);
        self.last_frame = now;
        for k in 0..TRACKS {
            let peak = status.take_peak(k);
            if peak >= CLIP {
                self.clip[k] = Some(now);
            }
            self.input[k].update(peak, dt);
            self.post[k].update(status.take_post_peak(k), dt);
            let red = status.take_comp_reduction_db(k);
            self.comp[k] = red.max(self.comp[k] - METER_FALL * dt);
        }
        for (c, m) in self.master.iter_mut().enumerate() {
            m.update(status.take_master_peak(c), dt);
        }
        for (b, m) in self.returns.iter_mut().enumerate() {
            m.update(status.take_return_peak(b), dt);
        }
        let red = status.take_reduction_db();
        self.reduction = red.max(self.reduction - METER_FALL * dt);
        if self.fx_pending && self.fx_sent.elapsed() >= FX_EVERY {
            self.fx_sent = Instant::now();
            self.fx_pending = !self.control.set_effects(&self.session.effects);
        }
        if let Some(t) = self.dirty
            && t.elapsed() >= SAVE_AFTER
        {
            self.dirty = None;
            if let Err(e) = self.session.save(self.dir) {
                self.message = format!("Błąd zapisu sesji: {e}");
            }
        }
    }

    /// Takes up to this number are complete on disk.
    fn playable(&self) -> u32 {
        let written = self.control.status.last_take_written.load(Relaxed);
        self.playable_base.max(written)
    }

    fn playing(&self) -> bool {
        self.control.status.playing.load(Relaxed)
    }

    fn toggle_play(&mut self) {
        if self.playing() || self.recording() || self.take.is_some() {
            self.control.send(Command::Stop);
        } else {
            self.control.send(Command::Play);
        }
    }

    fn toggle_record(&mut self) {
        if self.recording() || self.take.is_some() {
            self.control.send(Command::Stop);
        } else if (0..TRACKS).any(|k| self.armed[k] && self.view.labels[k].is_some()) {
            // The engine records armed tracks that have a source.
            let tracks: Vec<usize> = (0..TRACKS)
                .filter(|&k| self.armed[k] && self.view.labels[k].is_some())
                .map(|k| k + 1)
                .collect();
            let punch = self.session.punch.active().map(|(from, to)| {
                // Start a little before the range, so the musician gets into it.
                let pos = self.control.status.timeline.load(Relaxed);
                if !self.playing() || pos + engine::CROSSFADE > from {
                    let pre_roll = PRE_ROLL_S * self.view.sample_rate as u64;
                    self.control
                        .send(Command::Locate(from.saturating_sub(pre_roll)));
                }
                Punch {
                    from,
                    to,
                    over: Vec::new(),
                }
            });
            self.control.send(Command::Record);
            let number = self.control.status.take.load(Relaxed) + 1;
            self.take = Some(Pending {
                number,
                tracks,
                asked: Instant::now(),
                started: false,
                punch,
            });
            self.message.clear();
        } else {
            self.message =
                "Najpierw uzbrój ścieżkę, która ma źródło (przycisk ● nad paskiem)".into();
        }
    }

    fn toggle_arm(&mut self, track: usize) {
        if self.take.is_some() {
            self.message = "Uzbrajanie zmienia się po zatrzymaniu nagrywania".into();
            return;
        }
        self.armed[track] = !self.armed[track];
        self.control.send(Command::Arm {
            track,
            armed: self.armed[track],
        });
    }

    fn set_strip(&mut self, track: usize, strip: Strip) {
        if self.session.mix[track] != strip {
            self.session.mix[track] = strip;
            self.control.send(Command::Strip { track, strip });
            self.dirty.get_or_insert_with(Instant::now);
        }
    }

    fn set_master(&mut self, master: engine::Master) {
        if self.session.master != master {
            self.session.master = master;
            self.control.send(Command::Master(master));
            self.dirty.get_or_insert_with(Instant::now);
        }
    }

    /// Starts the session over: the takes go to the trash, the mix, effects and monitor
    /// mixes back to their defaults; the inputs stay.
    fn clear_session(&mut self) {
        let status = self.control.status.clone();
        if self.take.is_some() || self.recording() {
            self.message = "Najpierw zatrzymaj nagrywanie".into();
            return;
        }
        if status.last_take_written.load(Relaxed) < self.last_recorded {
            self.message = "Poczekaj chwilę, nagranie jeszcze zapisuje się na dysk".into();
            return;
        }
        self.control.send(Command::Stop);
        // Every take directory, also ones the session does not list (e.g. after a crash).
        let mut dirs: Vec<std::path::PathBuf> = std::fs::read_dir(self.dir)
            .map(|d| {
                d.filter_map(|e| e.ok())
                    .filter(|e| e.file_name().to_string_lossy().starts_with("take-"))
                    .map(|e| e.path())
                    .collect()
            })
            .unwrap_or_default();
        dirs.sort();
        if !dirs.is_empty() {
            let trashed = std::process::Command::new("gio")
                .arg("trash")
                .args(&dirs)
                .status();
            if !trashed.is_ok_and(|s| s.success()) {
                self.message =
                    "Nie udało się przenieść nagrań do kosza - sesja została bez zmian".into();
                return;
            }
        }
        *self.session = self.session.cleared();
        for (track, &strip) in self.session.mix.iter().enumerate() {
            self.control.send(Command::Strip { track, strip });
        }
        self.control.send(Command::Master(self.session.master));
        self.control.send(Command::Punch(None));
        self.control.send(Command::NextTake(1));
        self.control.send(Command::Locate(0));
        self.fx_pending = true;
        for i in 0..self.nodes.len() {
            self.send_monitor(i);
        }
        status.last_take_written.store(0, Relaxed);
        self.playable_base = 0;
        self.written_seen = 0;
        self.tl = timeline::State::new();
        self.last_recorded = 0;
        self.clips_dirty = true;
        self.dirty = None;
        self.message = match self.session.save(self.dir) {
            Ok(()) if dirs.is_empty() => "Sesja wyczyszczona".into(),
            Ok(()) => format!("Sesja wyczyszczona - nagrania ({}) są w koszu", dirs.len()),
            Err(e) => format!("Błąd zapisu sesji: {e}"),
        };
    }

    /// The confirmation for [`App::clear_session`].
    fn clear_dialog(&mut self, ctx: &egui::Context) {
        if !self.confirm_clear {
            return;
        }
        let takes = self.session.takes.len();
        let modal = egui::Modal::new(egui::Id::unique("clear-session")).show(ctx, |ui| {
            ui.set_width(420.0);
            ui.heading("Wyczyścić sesję?");
            ui.add_space(6.0);
            ui.label(format!(
                "Wszystkie nagrania (podejść: {takes}) trafią do kosza, a miks, efekty, \
                 odsłuchy muzyków i zakres wstawki wrócą do ustawień domyślnych. \
                 Przypisanie wejść zostaje."
            ));
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                let clear = egui::Button::new(RichText::new("Wyczyść").strong()).fill(DARK_RED);
                if ui.add(clear).clicked() {
                    self.confirm_clear = false;
                    self.clear_session();
                }
                if ui.button("Anuluj").clicked() {
                    self.confirm_clear = false;
                }
            });
        });
        if modal.should_close() {
            self.confirm_clear = false;
        }
    }

    fn set_punch(&mut self, p: PunchRange) {
        if self.take.is_some() {
            self.message = "Zakres wstawki zmienia się po zatrzymaniu nagrywania".into();
            return;
        }
        if self.session.punch != p {
            self.session.punch = p;
            self.control.send(Command::Punch(p.active()));
            self.dirty.get_or_insert_with(Instant::now);
        }
    }

    /// Sets the start (`end` false) or the end of the punch-in range at the position.
    fn mark_punch(&mut self, end: bool) {
        let pos = self.control.status.timeline.load(Relaxed);
        let pos = self.session.snapped(pos, self.view.sample_rate);
        let mut p = self.session.punch;
        if end {
            p.to = pos;
        } else {
            p.from = pos;
        }
        p.on = true;
        self.set_punch(p);
    }

    /// The punch-in range: buttons that set its edges, and the switch.
    fn punch_bar(&mut self, ui: &mut egui::Ui) {
        let sr = self.view.sample_rate as f64;
        let p = self.session.punch;
        ui.horizontal(|ui| {
            ui.label("Wstawka:");
            if ui
                .button("Od tu (I)")
                .on_hover_text("I: początek zakresu w bieżącym miejscu")
                .clicked()
            {
                self.mark_punch(false);
            }
            if ui
                .button("Do tu (O)")
                .on_hover_text("O: koniec zakresu w bieżącym miejscu")
                .clicked()
            {
                self.mark_punch(true);
            }
            let range = format!(
                "{} – {}",
                clock_text(p.from as f64 / sr),
                clock_text(p.to as f64 / sr)
            );
            ui.add_enabled_ui(p.from < p.to, |ui| {
                let on = p.on && p.from < p.to;
                let text = RichText::new(range).monospace().color(if on {
                    Color32::WHITE
                } else {
                    Color32::GRAY
                });
                if ui
                    .add(egui::Button::new(text).selected(on))
                    .on_hover_text(
                        "Włączona: Nagrywaj zaczyna 2 s przed zakresem, a nowe nagranie \
                         zastępuje stare tylko w zakresie. Uzbrojone ścieżki słychać na \
                         żywo w zakresie, a poza nim ich dotychczasowe nagranie.",
                    )
                    .clicked()
                {
                    self.set_punch(PunchRange { on: !on, ..p });
                }
            });
            if p.from >= p.to && (p.from > 0 || p.to > 0) {
                ui.label(RichText::new("koniec musi być po początku").weak());
            }
            ui.add_space(16.0);
            let mut grid = self.session.grid;
            ui.toggle_value(&mut grid.show, "Siatka taktów")
                .on_hover_text("Takty i ćwierćnuty w tempie sesji; takt 1 zaczyna się w 0:00");
            ui.toggle_value(&mut grid.snap, "Przyciągaj do taktu")
                .on_hover_text(
                    "Przewijanie, zakres wstawki (I, O) i zaznaczanie fragmentu na osi czasu \
                     trafiają w początek najbliższego taktu",
                );
            if grid != self.session.grid {
                self.session.grid = grid;
                self.dirty.get_or_insert_with(Instant::now);
            }
        });
    }

    /// The position on the song: drag or click to move there.
    fn timeline_bar(&mut self, ui: &mut egui::Ui) {
        let sr = self.view.sample_rate as f64;
        let now = self.control.status.timeline.load(Relaxed) as f64 / sr;
        let length = self.session.length(self.view.sample_rate) as f64 / sr;
        let end = (length * 1.1).max(now).max(60.0);
        let rail = ui.horizontal(|ui| {
            ui.spacing_mut().slider_width = (ui.available_width() - 160.0).max(200.0);
            let mut v = self.seek.unwrap_or(now);
            let r = ui.add(egui::Slider::new(&mut v, 0.0..=end).show_value(false));
            let rail = r.rect.shrink2(Vec2::new(r.rect.height() / 2.0, 0.0));
            // The punch-in range under the handle.
            let p = self.session.punch;
            if p.from < p.to {
                let x = |f: u64| rail.left() + rail.width() * (f as f64 / sr / end) as f32;
                let band = Rect::from_x_y_ranges(
                    x(p.from)..=x(p.to).min(rail.right()),
                    rail.center().y - 3.0..=rail.center().y + 3.0,
                );
                let color = if p.on { RED } else { Color32::GRAY };
                ui.painter()
                    .rect_filled(band, 2.0, color.gamma_multiply(0.7));
            }
            ui.label(
                RichText::new(format!("utwór {}", clock_text(length)))
                    .monospace()
                    .weak(),
            );
            if r.dragged() {
                self.seek = Some(v);
            }
            if r.drag_stopped() || (r.changed() && !r.dragged()) {
                self.seek = None;
                let to = self.session.snapped((v * sr) as u64, self.view.sample_rate);
                self.control.send(Command::Locate(to));
            }
            rail
        });
        if self.session.grid.show {
            self.bar_scale(ui, rail.inner.x_range(), end);
        }
    }

    /// Bar lines and numbers under the timeline bar, which spans `end` seconds.
    fn bar_scale(&self, ui: &mut egui::Ui, rail: egui::Rangef, end: f64) {
        let t = self.session.tempo;
        let (strip, _) =
            ui.allocate_exact_size(Vec2::new(ui.available_width(), 13.0), Sense::hover());
        let px_per_beat = rail.span() as f64 / end * 60.0 / t.bpm;
        let bar = t.beats_per_bar as u64;
        let step = t.grid_step(px_per_beat, 6.0);
        // Numbers at bars only, and only where a line is.
        let numbers = t.grid_step(px_per_beat, 36.0).max(bar);
        let p = ui.painter();
        for beat in (0..=(end * t.bpm / 60.0) as u64).step_by(step as usize) {
            let x = rail.min + (beat as f64 * px_per_beat) as f32;
            let (h, gray) = match beat {
                b if b % numbers == 0 => (12.0, 150),
                b if b % bar == 0 => (6.0, 110),
                _ => (3.0, 75),
            };
            p.line_segment(
                [Pos2::new(x, strip.top()), Pos2::new(x, strip.top() + h)],
                Stroke::new(1.0, Color32::from_gray(gray)),
            );
            if beat % numbers == 0 {
                p.text(
                    Pos2::new(x + 3.0, strip.top() + 2.0),
                    Align2::LEFT_TOP,
                    beat / bar + 1,
                    FontId::monospace(10.0),
                    Color32::GRAY,
                );
            }
        }
    }

    fn set_effects(&mut self, effects: Effects) {
        if self.session.effects != effects {
            self.session.effects = effects;
            self.fx_pending = true;
            self.dirty.get_or_insert_with(Instant::now);
        }
    }

    fn transport(&mut self, ui: &mut egui::Ui) {
        let recording = self.recording();
        let status = self.control.status.clone();
        let playing = self.playing();
        ui.horizontal(|ui| {
            let small = |icon: Icon, hover: &str, ui: &mut egui::Ui| {
                let r = ui
                    .add(egui::Button::new("").min_size(Vec2::new(44.0, 40.0)))
                    .on_hover_text(hover);
                paint_icon(ui, icon, r.rect.center(), 8.0, Color32::WHITE);
                r.clicked()
            };
            if small(Icon::ToStart, "Na początek", ui) {
                self.control.send(Command::Locate(0));
            }
            let (icon, hover) = if playing || recording {
                (Icon::Square, "Stop (spacja)")
            } else {
                (Icon::Play, "Odtwarzaj (spacja)")
            };
            if small(icon, hover, ui) {
                self.toggle_play();
            }
            let (text, fill, icon) = if recording {
                ("Stop", RED, Icon::Square)
            } else if self.take.is_some() {
                ("…", DARK_RED, Icon::None)
            } else {
                ("Nagrywaj", DARK_RED, Icon::Circle)
            };
            let button =
                egui::Button::new(RichText::new(format!("    {text}")).size(20.0).strong())
                    .fill(fill)
                    .min_size(Vec2::new(150.0, 40.0));
            let r = ui.add(button).on_hover_text(
                "R: nagrywa uzbrojone ścieżki od bieżącego miejsca, przy odtwarzaniu reszty",
            );
            let at = Pos2::new(r.rect.left() + 24.0, r.rect.center().y);
            paint_icon(ui, icon, at, 8.0, Color32::WHITE);
            if r.clicked() {
                self.toggle_record();
            }
            ui.add_space(12.0);
            let pos = status.timeline.load(Relaxed);
            let secs = pos as f64 / self.view.sample_rate as f64;
            let color = if recording {
                RED
            } else if playing {
                Color32::WHITE
            } else {
                Color32::GRAY
            };
            ui.label(
                RichText::new(clock_text(secs))
                    .size(28.0)
                    .monospace()
                    .color(color),
            );
            let (bar, beat) = self.session.tempo.bar_beat(pos, self.view.sample_rate);
            ui.label(
                RichText::new(format!("takt {bar:>3}.{beat}"))
                    .size(16.0)
                    .monospace()
                    .color(color),
            )
            .on_hover_text("Takt i ćwierćnuta w tempie sesji");
            ui.add_space(12.0);
            ui.vertical(|ui| {
                if recording {
                    ui.label(
                        RichText::new(format!("podejście {}", status.take.load(Relaxed)))
                            .color(RED)
                            .strong(),
                    );
                } else {
                    ui.label(format!("podejść: {}", self.session.takes.len()));
                }
                ui.horizontal(|ui| {
                    ui.menu_button(
                        RichText::new(project::project_name(self.dir)).small(),
                        |ui| self.project_menu(ui),
                    )
                    .response
                    .on_hover_text(format!(
                        "Projekt: {}\nKliknij: nowy, otwórz, ostatnie",
                        self.dir.display()
                    ));
                    ui.label(
                        RichText::new(format!("{} Hz", self.view.sample_rate))
                            .small()
                            .weak(),
                    );
                    let r = ui
                        .small_button("Wyczyść…")
                        .on_hover_text("Zaczyna sesję od nowa: nagrania do kosza, miks domyślny");
                    if r.clicked() {
                        self.confirm_clear = true;
                    }
                });
            });
            ui.add_space(12.0);
            self.tempo_box(ui);
            ui.add_space(16.0);
            ui.vertical(|ui| {
                let dropped = status.dropped.load(Relaxed);
                let errors = status.write_errors.load(Relaxed);
                if dropped + errors > 0 {
                    ui.colored_label(
                        RED,
                        format!("Dysk nie nadąża: utracone ramki {dropped}, błędy zapisu {errors}"),
                    );
                }
                if let Some(e) = &self.view.rt_error {
                    ui.colored_label(ORANGE, "Wątki sieciowe bez priorytetu czasu rzeczywistego")
                        .on_hover_text(format!(
                            "{e}\nNaprawa: sudo usermod -aG pipewire $USER, potem wyloguj się \
                             i zaloguj ponownie."
                        ));
                }
                for c in self.view.connections.iter().filter(|c| c.starts_with('!')) {
                    ui.colored_label(ORANGE, c);
                }
                if !self.message.is_empty() {
                    ui.label(&self.message);
                }
            });
        });
        self.timeline_bar(ui);
        self.punch_bar(ui);
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(&mut self.mode, Mode::Console, "Konsola");
            ui.selectable_value(&mut self.mode, Mode::Timeline, "Oś czasu");
            ui.add_space(14.0);
            for n in &self.nodes {
                net_status(ui, n, self.view.sample_rate);
                ui.add_space(14.0);
            }
        });
    }

    /// Name of node `i` for the user: its own, or its port until it says.
    fn node_name(&self, i: usize) -> String {
        self.nodes[i]
            .hello
            .map(|h| h.name.as_str().to_string())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| format!(":{}", self.nodes[i].link.port))
    }

    fn console_switch(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            ui.label("Konsola:");
            if ui
                .selectable_label(self.monitor_view.is_none(), "Miks główny")
                .clicked()
            {
                self.monitor_view = None;
            }
            for i in 0..self.nodes.len().min(engine::MONITORS) {
                let text = format!("Odsłuch: {}", self.node_name(i));
                if ui
                    .selectable_label(self.monitor_view == Some(i), text)
                    .on_hover_text(
                        "Suwaki ustawiają, ile każdej ścieżki słyszy ten muzyk (względem \
                         suwaka głównego). Jego własne ścieżki są domyślnie wyłączone.",
                    )
                    .clicked()
                {
                    self.monitor_view = Some(i);
                }
            }
            if let Some(m) = self.monitor_view {
                ui.add_space(12.0);
                if ui
                    .button("Jak miks główny")
                    .on_hover_text("Cofnij wszystkie korekty tego odsłuchu")
                    .clicked()
                {
                    for t in 0..TRACKS {
                        self.session.set_send_db(m, t, None);
                    }
                    self.send_monitor(m);
                    self.dirty.get_or_insert_with(Instant::now);
                }
            }
        });
        ui.separator();
    }

    fn console(&mut self, ui: &mut egui::Ui) {
        self.console_switch(ui);
        egui::ScrollArea::horizontal()
            .auto_shrink(false)
            .show(ui, |ui| {
                ui.horizontal_top(|ui| {
                    for k in 0..TRACKS {
                        self.strip(ui, k);
                        ui.separator();
                    }
                });
            });
    }

    fn strip(&mut self, ui: &mut egui::Ui, k: usize) {
        let label = self.track_label(k);
        let title = self.track_title(k);
        let in_use = title.is_some() || !self.session.lanes[k].is_empty();
        let hover = self.track_hover(k);
        let mut menu = false;
        let mut send_change: Option<Option<f32>> = None;
        let mut s = self.session.mix[k];
        let selected = self.selected == Selected::Track(k);
        let height = ui.available_height();
        ui.allocate_ui_with_layout(
            Vec2::new(STRIP_W, height),
            egui::Layout::top_down(egui::Align::Center),
            |ui| {
                ui.set_width(STRIP_W);
                ui.add_enabled_ui(in_use, |ui| {
                    let number = ui
                        .add(
                            egui::Label::new(
                                RichText::new(format!("{}", k + 1)).size(18.0).strong(),
                            )
                            .sense(Sense::click()),
                        )
                        .on_hover_text("Prawy przycisk: nazwa, kopia ścieżki");
                    number.context_menu(|ui| {
                        menu = true;
                        self.track_menu(ui, k);
                    });
                    let named = self.session.names[k].is_some();
                    let name = ui
                        .add(
                            egui::Label::new(
                                RichText::new(title.as_deref().unwrap_or("brak źródła"))
                                    .small()
                                    .color(if named {
                                        Color32::WHITE
                                    } else {
                                        ui.visuals().text_color()
                                    }),
                            )
                            .truncate()
                            .sense(Sense::click()),
                        )
                        .on_hover_text(hover);
                    if name.double_clicked() {
                        self.start_rename(k);
                    }
                    name.context_menu(|ui| {
                        menu = true;
                        self.track_menu(ui, k);
                    });
                    let armed = self.armed[k];
                    let arm = egui::Button::new("")
                        .fill(if armed {
                            RED
                        } else {
                            ui.visuals().widgets.inactive.bg_fill
                        })
                        .min_size(Vec2::new(STRIP_W - 8.0, 24.0));
                    let r = ui
                        .add_enabled(label.is_some(), arm)
                        .on_hover_text("Uzbrój do nagrywania")
                        .on_disabled_hover_text("Ścieżka bez wejścia - nie nagrywa");
                    let color = if !ui.is_enabled() || label.is_none() {
                        Color32::from_gray(70)
                    } else if armed {
                        Color32::WHITE
                    } else {
                        RED
                    };
                    paint_icon(ui, Icon::Circle, r.rect.center(), 6.0, color);
                    if r.clicked() {
                        self.toggle_arm(k);
                    }
                    let clip = self.clip[k].is_some_and(|t| t.elapsed() < CLIP_HOLD);
                    input_meter(ui, self.input[k].db, clip);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 2.0;
                        ui.add(
                            egui::DragValue::new(&mut s.trim_db)
                                .range(-TRIM_MAX_DB..=TRIM_MAX_DB)
                                .speed(0.1)
                                .max_decimals(1)
                                .suffix(" dB"),
                        )
                        .on_hover_text("Wzmocnienie wejściowe (przed korektorem)");
                        ui.toggle_value(&mut s.invert, "Ø")
                            .on_hover_text("Odwrócenie fazy");
                    });
                    let closed = self.control.status.gate_closed(k);
                    gate_control(ui, &mut s.gate, closed);
                    comp_control(ui, &mut s.comp, self.comp[k]);
                    let eq_text = if s.eq.enabled && !s.eq.is_flat() {
                        RichText::new("EQ").color(BLUE).strong()
                    } else {
                        RichText::new("EQ")
                    };
                    if ui
                        .add_sized(
                            [STRIP_W - 8.0, 22.0],
                            egui::Button::selectable(selected, eq_text),
                        )
                        .on_hover_text("Pokaż korektor tej ścieżki")
                        .clicked()
                    {
                        self.selected = Selected::Track(k);
                    }
                    pan_control(ui, &mut s.pan);
                    fx_sends(ui, &mut s.fx_db);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        let m = egui::Button::new(RichText::new("M").strong())
                            .selected(s.mute)
                            .fill(if s.mute {
                                ORANGE
                            } else {
                                ui.visuals().widgets.inactive.bg_fill
                            })
                            .min_size(Vec2::new(32.0, 22.0));
                        if ui.add(m).on_hover_text("Wycisz").clicked() {
                            s.mute = !s.mute;
                        }
                        let so = egui::Button::new(RichText::new("S").strong())
                            .selected(s.solo)
                            .fill(if s.solo {
                                GREEN
                            } else {
                                ui.visuals().widgets.inactive.bg_fill
                            })
                            .min_size(Vec2::new(32.0, 22.0));
                        if ui.add(so).on_hover_text("Solo").clicked() {
                            s.solo = !s.solo;
                        }
                    });
                    match self.monitor_view {
                        None => {
                            if fader(ui, &mut s.fader_db, &[self.post[k].db], None) {
                                s.fader_db = 0.0;
                            }
                        }
                        Some(m) => {
                            let mut v = self.session.send_db(m, k);
                            let before = v;
                            let cut = self.nodes[m].hello.and_then(|h| {
                                let c = *h.cuts.get(k)?;
                                (k < h.count as usize && c != 0).then_some(c)
                            });
                            let note = match cut {
                                Some(netaudio::CUT_OFF) => "muzyk: wył.".to_string(),
                                Some(c) => format!("muzyk: −{:.1}", c as f32 / 2.0),
                                None => String::new(),
                            };
                            if fader(ui, &mut v, &[self.post[k].db], Some(&note)) {
                                send_change = Some(None);
                            } else if v != before {
                                send_change = Some(Some(v));
                            }
                        }
                    }
                });
            },
        );
        if menu {
            // The menu may have changed this track's settings.
            s = self.session.mix[k];
        }
        self.set_strip(k, s);
        if let (Some(m), Some(change)) = (self.monitor_view, send_change) {
            self.session.set_send_db(m, k, change);
            self.send_monitor(m);
            self.dirty.get_or_insert_with(Instant::now);
        }
    }

    /// Which recording a track plays: the current one, older takes, or none.
    fn master_strip(&mut self, ui: &mut egui::Ui) {
        let mut m = self.session.master;
        let selected = self.selected == Selected::Master;
        let height = ui.available_height();
        ui.allocate_ui_with_layout(
            Vec2::new(STRIP_W + 10.0, height),
            egui::Layout::top_down(egui::Align::Center),
            |ui| {
                ui.set_width(STRIP_W + 10.0);
                ui.label(RichText::new("Master").size(18.0).strong());
                ui.label(RichText::new("wyjścia out_L/R").small());
                ui.add_space(30.0);
                let red = self.reduction;
                let text = if red > 0.1 {
                    RichText::new(format!("limiter −{red:.1} dB")).color(ORANGE)
                } else {
                    RichText::new("limiter").weak()
                };
                ui.label(text)
                    .on_hover_text("Limiter chroni wyjścia: nic nie przekracza −1 dBFS");
                ui.add_space(30.0);
                let eq_text = if m.eq.enabled && !m.eq.is_flat() {
                    RichText::new("EQ").color(BLUE).strong()
                } else {
                    RichText::new("EQ")
                };
                if ui
                    .add_sized(
                        [STRIP_W - 8.0, 22.0],
                        egui::Button::selectable(selected, eq_text),
                    )
                    .on_hover_text("Pokaż korektor sumy")
                    .clicked()
                {
                    self.selected = Selected::Master;
                }
                ui.add_space(58.0);
                if fader(
                    ui,
                    &mut m.fader_db,
                    &[self.master[0].db, self.master[1].db],
                    None,
                ) {
                    m.fader_db = 0.0;
                }
            },
        );
        self.set_master(m);
    }

    fn eq_panel(&mut self, ui: &mut egui::Ui) {
        let (title, mut eq) = match self.selected {
            Selected::Track(k) => (
                format!(
                    "Korektor - ścieżka {}{}",
                    k + 1,
                    self.track_title(k)
                        .map(|l| format!(" ({l})"))
                        .unwrap_or_default()
                ),
                self.session.mix[k].eq,
            ),
            Selected::Master | Selected::Effect(_) => {
                ("Korektor - master".to_string(), self.session.master.eq)
            }
        };
        ui.horizontal(|ui| {
            ui.label(RichText::new(title).strong());
            ui.add_space(12.0);
            ui.checkbox(&mut eq.enabled, "włączony");
            if ui
                .button("Wyzeruj")
                .on_hover_text("Płaski korektor")
                .clicked()
            {
                eq = EqSettings::default();
            }
        });
        ui.add_space(4.0);
        let sr = self.view.sample_rate;
        ui.horizontal_top(|ui| {
            let h = ui.available_height().max(160.0);
            let w = (ui.available_width() * 0.42).max(320.0);
            curve(ui, &mut eq, sr, Vec2::new(w, h));
            ui.separator();
            graphic(ui, &mut eq, h);
            ui.separator();
            ui.vertical(|ui| parametric(ui, &mut eq));
        });
        match self.selected {
            Selected::Track(k) => {
                let mut s = self.session.mix[k];
                s.eq = eq;
                self.set_strip(k, s);
            }
            Selected::Master | Selected::Effect(_) => {
                let mut m = self.session.master;
                m.eq = eq;
                self.set_master(m);
            }
        }
    }

    /// The return of effect bus `b`: settings button, mute and level (in a monitor view:
    /// its level in that musician's mix).
    fn return_strip(&mut self, ui: &mut egui::Ui, b: usize) {
        let (name, _, color) = FX[b];
        let mut fx = self.session.effects;
        let selected = self.selected == Selected::Effect(b);
        let height = ui.available_height();
        let mut send_change: Option<Option<f32>> = None;
        ui.allocate_ui_with_layout(
            Vec2::new(STRIP_W, height),
            egui::Layout::top_down(egui::Align::Center),
            |ui| {
                ui.set_width(STRIP_W);
                ui.label(RichText::new(name).size(18.0).strong().color(color));
                ui.label(RichText::new("szyna efektu").small());
                ui.add_space(30.0);
                let ret = &mut fx.returns[b];
                let m = egui::Button::new(RichText::new("M").strong())
                    .fill(if ret.mute {
                        ORANGE
                    } else {
                        ui.visuals().widgets.inactive.bg_fill
                    })
                    .min_size(Vec2::new(32.0, 22.0));
                if ui.add(m).on_hover_text("Wycisz efekt").clicked() {
                    ret.mute = !ret.mute;
                }
                ui.add_space(26.0);
                if ui
                    .add_sized(
                        [STRIP_W - 8.0, 22.0],
                        egui::Button::selectable(selected, RichText::new("Ustaw").color(color)),
                    )
                    .on_hover_text(format!("Pokaż ustawienia: {name}"))
                    .clicked()
                {
                    self.selected = Selected::Effect(b);
                }
                ui.add_space(58.0);
                let meter = [self.returns[b].db];
                match self.monitor_view {
                    None => {
                        if fader(ui, &mut ret.fader_db, &meter, None) {
                            ret.fader_db = 0.0;
                        }
                    }
                    Some(m) => {
                        let mut v = self.session.return_db(m, b);
                        let before = v;
                        if fader(ui, &mut v, &meter, Some("")) {
                            send_change = Some(None);
                        } else if v != before {
                            send_change = Some(Some(v));
                        }
                    }
                }
            },
        );
        self.set_effects(fx);
        if let (Some(m), Some(change)) = (self.monitor_view, send_change) {
            self.session.set_return_db(m, b, change);
            self.send_monitor(m);
            self.dirty.get_or_insert_with(Instant::now);
        }
    }

    /// Settings of effect bus `b`.
    fn fx_panel(&mut self, ui: &mut egui::Ui, b: usize) {
        let (name, _, color) = FX[b];
        let mut fx = self.session.effects;
        ui.horizontal(|ui| {
            ui.label(RichText::new(name).strong().color(color));
            ui.add_space(12.0);
            if ui.button("Domyślne").clicked() {
                if b == REVERB {
                    fx.reverb = Default::default();
                } else {
                    fx.delay = Default::default();
                }
            }
        });
        ui.label(
            RichText::new(
                "Ścieżki wysyłają na efekt polami P (pogłos) i E (echo) pod panoramą; \
                 poziom powrotu ustawia suwak efektu obok mastera.",
            )
            .weak(),
        );
        ui.add_space(8.0);
        egui::Grid::new("fx")
            .num_columns(2)
            .spacing([16.0, 10.0])
            .show(ui, |ui| {
                ui.spacing_mut().slider_width = 360.0;
                if b == REVERB {
                    let r = &mut fx.reverb;
                    ui.label("Wielkość sali");
                    ui.add(
                        egui::Slider::new(&mut r.room_m, reverb::MIN_ROOM_M..=reverb::MAX_ROOM_M)
                            .suffix(" m")
                            .max_decimals(0),
                    );
                    ui.end_row();
                    ui.label("Czas pogłosu");
                    ui.add(
                        egui::Slider::new(&mut r.time_s, reverb::MIN_TIME_S..=reverb::MAX_TIME_S)
                            .logarithmic(true)
                            .suffix(" s")
                            .max_decimals(1),
                    )
                    .on_hover_text("Czas wybrzmienia do −60 dB");
                    ui.end_row();
                    ui.label("Tłumienie wysokich");
                    let mut pct = r.damping * 100.0;
                    ui.add(
                        egui::Slider::new(&mut pct, 0.0..=100.0)
                            .suffix(" %")
                            .max_decimals(0),
                    )
                    .on_hover_text("Więcej - ciemniejszy, łagodniejszy pogłos");
                    r.damping = pct / 100.0;
                    ui.end_row();
                } else {
                    let d = &mut fx.delay;
                    ui.label("Czas");
                    ui.add(
                        egui::Slider::new(&mut d.time_ms, delay::MIN_TIME_MS..=delay::MAX_TIME_MS)
                            .logarithmic(true)
                            .suffix(" ms")
                            .max_decimals(0),
                    )
                    .on_hover_text("Odstęp między powtórzeniami");
                    ui.end_row();
                    ui.label("Powtórzenia");
                    let mut pct = d.feedback * 100.0;
                    ui.add(
                        egui::Slider::new(&mut pct, 0.0..=delay::MAX_FEEDBACK * 100.0)
                            .suffix(" %")
                            .max_decimals(0),
                    )
                    .on_hover_text("Głośność każdego powtórzenia względem poprzedniego");
                    d.feedback = pct / 100.0;
                    ui.end_row();
                    ui.label("Barwa powtórzeń");
                    ui.add(
                        egui::Slider::new(
                            &mut d.damping_hz,
                            delay::MIN_DAMPING_HZ..=delay::MAX_DAMPING_HZ,
                        )
                        .logarithmic(true)
                        .suffix(" Hz")
                        .max_decimals(0),
                    )
                    .on_hover_text("Niżej - każde powtórzenie ciemniejsze, jak z taśmy");
                    ui.end_row();
                    ui.label("");
                    ui.checkbox(
                        &mut d.ping_pong,
                        "Ping-pong (powtórzenia na przemian L i P)",
                    );
                    ui.end_row();
                }
            });
        self.set_effects(fx);
    }
}

impl eframe::App for Gui<'_> {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll();

        if !ctx.egui_wants_keyboard_input() {
            if ctx.input(|i| i.key_pressed(Key::Space)) {
                self.toggle_play();
            }
            if ctx.input(|i| i.key_pressed(Key::R)) {
                self.toggle_record();
            }
            if ctx.input(|i| i.key_pressed(Key::I)) {
                self.mark_punch(false);
            }
            if ctx.input(|i| i.key_pressed(Key::O)) {
                self.mark_punch(true);
            }
        }
        // Closing while recording stops the take first and closes once it is saved.
        if ctx.input(|i| i.viewport().close_requested()) && self.take.is_some() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.control.send(Command::Stop);
            self.quitting = true;
            self.message = "Kończę nagrywanie przed zamknięciem…".into();
        }
        if self.quitting && self.take.is_none() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }

        self.clear_dialog(&ctx);
        self.rename_dialog(&ctx);
        self.project_dialog(&ctx);
        egui::Panel::top("transport").show(ui, |ui| {
            ui.add_space(6.0);
            self.transport(ui);
            ui.add_space(4.0);
        });
        if self.mode == Mode::Timeline {
            egui::CentralPanel::default().show(ui, |ui| self.timeline(ui));
            ctx.request_repaint_after(Duration::from_millis(33));
            return;
        }
        egui::Panel::bottom("eq")
            .resizable(true)
            .default_size(300.0)
            .min_size(220.0)
            .show(ui, |ui| {
                ui.add_space(6.0);
                match self.selected {
                    Selected::Effect(b) => self.fx_panel(ui, b),
                    _ => self.eq_panel(ui),
                }
            });
        egui::Panel::right("master")
            .resizable(false)
            .show(ui, |ui| {
                ui.horizontal_top(|ui| {
                    for b in 0..FX_BUSES {
                        self.return_strip(ui, b);
                        ui.separator();
                    }
                    self.master_strip(ui);
                });
            });
        egui::CentralPanel::default().show(ui, |ui| self.console(ui));

        ctx.request_repaint_after(Duration::from_millis(33));
    }
}

/// Status of one network input: a light and the receive buffer.
fn net_status(ui: &mut egui::Ui, node: &Node, sample_rate: u32) {
    let n = &node.link;
    let r = n.stats.snapshot();
    let name = node
        .hello
        .map(|h| format!(" {}", h.name.as_str()))
        .unwrap_or_default();
    let (color, text) = if r.stream == 0 {
        (Color32::DARK_GRAY, format!(":{}{name}  czekam", n.port))
    } else {
        let ms = |f: i64| f as f64 * 1000.0 / sample_rate as f64;
        let color = if r.lost + r.concealed_frames > 0 {
            ORANGE
        } else {
            GREEN
        };
        (
            color,
            format!(
                ":{}{name}  bufor {:.1} ms (cel {:.1})  zgubione {}  ukryte {}",
                n.port,
                ms(r.fill),
                ms(r.target),
                r.lost,
                r.concealed_frames
            ),
        )
    };
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
    paint_icon(ui, Icon::Circle, rect.center(), 4.0, color);
    ui.label(RichText::new(text).small());
}

#[derive(Clone, Copy)]
enum Icon {
    None,
    Circle,
    Square,
    Play,
    ToStart,
}

/// Time as minutes, seconds and tenths.
fn clock_text(secs: f64) -> String {
    let secs = secs.max(0.0);
    format!("{:02}:{:04.1}", (secs / 60.0) as u32, secs % 60.0)
}

/// Draws a symbol (the default fonts have no ● or ■).
/// Sends of a track to the effect buses: one small value per bus, "–" when off.
fn fx_sends(ui: &mut egui::Ui, fx_db: &mut [f32; FX_BUSES]) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 2.0;
        ui.spacing_mut().interact_size.x = 31.0;
        for (b, db) in fx_db.iter_mut().enumerate() {
            let (name, tag, color) = FX[b];
            let on = *db > FADER_MIN_DB;
            let r = ui
                .add(
                    egui::DragValue::new(db)
                        .range(FADER_MIN_DB..=FADER_MAX_DB)
                        .speed(0.5)
                        .custom_formatter(move |v, _| {
                            if v <= FADER_MIN_DB as f64 {
                                format!("{tag} –")
                            } else {
                                format!("{tag}{v:.0}")
                            }
                        })
                        .custom_parser(|t| {
                            let t = t.trim().trim_start_matches(['P', 'E', 'p', 'e']).trim();
                            t.replace('−', "-").parse().ok()
                        }),
                )
                .on_hover_text(format!(
                    "Wysyłka na: {name} (dB po suwaku). Przeciągnij w górę, by włączyć; \
                     dwuklik wyłącza."
                ));
            if on {
                ui.painter().rect_stroke(
                    r.rect,
                    3.0,
                    Stroke::new(1.0, color),
                    egui::StrokeKind::Inside,
                );
            }
            if r.double_clicked() {
                *db = FADER_MIN_DB;
            }
        }
    });
}

/// Compressor: an on/off button, threshold and ratio, and a bar showing the gain
/// reduction (up to 20 dB).
fn comp_control(ui: &mut egui::Ui, comp: &mut engine::dsp::CompressorSettings, reduction: f32) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 1.0;
        ui.spacing_mut().interact_size.x = 22.0;
        let (fill, text) = if comp.enabled {
            (ORANGE, Color32::BLACK)
        } else {
            (ui.visuals().widgets.inactive.bg_fill, Color32::GRAY)
        };
        let button = egui::Button::new(RichText::new("C").strong().color(text))
            .fill(fill)
            .min_size(Vec2::new(18.0, 20.0));
        if ui
            .add(button)
            .on_hover_text(
                "Kompresor: ścisza sygnał powyżej progu, wyrównując głośne i ciche fragmenty. \
                 Obok próg (dBFS) i stosunek. Pasek pod spodem pokazuje ściszenie. \
                 Nie wpływa na nagranie.",
            )
            .clicked()
        {
            comp.enabled = !comp.enabled;
        }
        ui.add_enabled_ui(comp.enabled, |ui| {
            ui.add(
                egui::DragValue::new(&mut comp.threshold_db)
                    .range(compressor::MIN_THRESHOLD_DB..=compressor::MAX_THRESHOLD_DB)
                    .speed(0.2)
                    .max_decimals(0),
            )
            .on_hover_text("Próg kompresora, dBFS");
            ui.add(
                egui::DragValue::new(&mut comp.ratio)
                    .range(compressor::MIN_RATIO..=compressor::MAX_RATIO)
                    .speed(0.05)
                    .custom_formatter(|v, _| format!("{v:.0}:1"))
                    .custom_parser(|t| t.trim().trim_end_matches(":1").parse().ok()),
            )
            .on_hover_text("Stosunek: 4:1 - 4 dB ponad progiem dają 1 dB");
        });
    });
    let (rect, _) = ui.allocate_exact_size(Vec2::new(STRIP_W - 8.0, 3.0), Sense::hover());
    ui.painter().rect_filled(rect, 1.0, Color32::from_gray(35));
    if comp.enabled && reduction > 0.05 {
        let w = rect.width() * (reduction / 20.0).min(1.0);
        let bar = Rect::from_min_max(Pos2::new(rect.max.x - w, rect.min.y), rect.max);
        ui.painter().rect_filled(bar, 1.0, ORANGE);
    }
}

/// Noise gate: an on/off button that lights green while the gate passes sound and dims
/// while it silences the track, and the threshold.
fn gate_control(ui: &mut egui::Ui, gate: &mut engine::dsp::GateSettings, closed: bool) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 2.0;
        let (fill, text) = match (gate.enabled, closed) {
            (false, _) => (ui.visuals().widgets.inactive.bg_fill, Color32::GRAY),
            (true, false) => (GREEN, Color32::BLACK),
            (true, true) => (Color32::from_rgb(40, 70, 45), Color32::from_gray(160)),
        };
        let button = egui::Button::new(RichText::new("G").strong().color(text))
            .fill(fill)
            .min_size(Vec2::new(20.0, 20.0));
        if ui
            .add(button)
            .on_hover_text(
                "Bramka szumów: wycisza ścieżkę, gdy sygnał jest cichszy niż próg \
                 (szum, przesłuchy między frazami). Zielona - przepuszcza, ciemna - wycisza. \
                 Nie wpływa na nagranie.",
            )
            .clicked()
        {
            gate.enabled = !gate.enabled;
        }
        ui.add_enabled(
            gate.enabled,
            egui::DragValue::new(&mut gate.threshold_db)
                .range(MIN_THRESHOLD_DB..=MAX_THRESHOLD_DB)
                .speed(0.2)
                .max_decimals(0)
                .suffix(" dB"),
        )
        .on_hover_text("Próg bramki (po wzmocnieniu wejściowym)");
    });
}

fn paint_icon(ui: &egui::Ui, icon: Icon, at: Pos2, radius: f32, color: Color32) {
    match icon {
        Icon::None => {}
        Icon::Circle => {
            ui.painter().circle_filled(at, radius, color);
        }
        Icon::Square => {
            ui.painter().rect_filled(
                Rect::from_center_size(at, Vec2::splat(radius * 1.8)),
                1.0,
                color,
            );
        }
        Icon::Play => {
            let r = radius;
            let points = vec![
                at + Vec2::new(-0.7 * r, -r),
                at + Vec2::new(r, 0.0),
                at + Vec2::new(-0.7 * r, r),
            ];
            ui.painter()
                .add(egui::Shape::convex_polygon(points, color, Stroke::NONE));
        }
        Icon::ToStart => {
            let r = radius;
            ui.painter().rect_filled(
                Rect::from_min_max(at + Vec2::new(-r, -r), at + Vec2::new(-0.6 * r, r)),
                0.0,
                color,
            );
            let points = vec![
                at + Vec2::new(r, -r),
                at + Vec2::new(r, r),
                at + Vec2::new(-0.5 * r, 0.0),
            ];
            ui.painter()
                .add(egui::Shape::convex_polygon(points, color, Stroke::NONE));
        }
    }
}

/// Fraction of a meter's height for a level.
fn meter_pos(db: f32) -> f32 {
    ((db - METER_FLOOR) / (METER_TOP - METER_FLOOR)).clamp(0.0, 1.0)
}

fn level_color(db: f32) -> Color32 {
    if db > -1.0 {
        RED
    } else if db > -12.0 {
        YELLOW
    } else {
        GREEN
    }
}

/// Horizontal input meter with a clip light: what is being recorded.
fn input_meter(ui: &mut egui::Ui, db: f32, clip: bool) {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(STRIP_W - 8.0, 8.0), Sense::hover());
    let p = ui.painter();
    let bar = Rect::from_min_max(rect.min, Pos2::new(rect.right() - 10.0, rect.bottom()));
    p.rect_filled(bar, 2.0, Color32::from_gray(30));
    let x = bar.left() + bar.width() * meter_pos(db);
    p.rect_filled(
        Rect::from_min_max(bar.min, Pos2::new(x, bar.bottom())),
        2.0,
        level_color(db),
    );
    let light = Rect::from_min_max(Pos2::new(rect.right() - 7.0, rect.top()), rect.max);
    p.rect_filled(light, 2.0, if clip { RED } else { Color32::from_gray(45) });
    resp.on_hover_text(if db > METER_FLOOR {
        format!("Wejście (nagrywane): {db:.1} dBFS")
    } else {
        "Wejście (nagrywane): cisza".into()
    });
}

/// Pan slider; double click centres.
fn pan_control(ui: &mut egui::Ui, pan: &mut f32) {
    ui.spacing_mut().slider_width = STRIP_W - 8.0;
    let r = ui
        .add(egui::Slider::new(pan, -1.0..=1.0).show_value(false))
        .on_hover_text("Panorama (dwuklik: środek)");
    if r.double_clicked() {
        *pan = 0.0;
    }
    let text = match (*pan * 100.0).round() as i32 {
        0 => "C".to_string(),
        p if p < 0 => format!("L{}", -p),
        p => format!("R{p}"),
    };
    ui.label(RichText::new(text).small());
}

/// Vertical fader with its meters. `send`: it sets a send to a monitor mix (drawn in
/// another colour), with a note under the value. Returns whether it was double-clicked
/// (reset).
fn fader(ui: &mut egui::Ui, db: &mut f32, meters: &[f32], send: Option<&str>) -> bool {
    let text = if *db <= FADER_MIN_DB {
        "−∞".to_string()
    } else {
        format!("{db:+.1}")
    };
    match send {
        None => {
            ui.label(RichText::new(text).monospace());
        }
        Some(note) => {
            ui.label(RichText::new(text).monospace().color(BLUE));
            ui.label(RichText::new(note).small().color(ORANGE));
        }
    }
    let hint = if send.is_some() {
        "Wysyłka do odsłuchu (dwuklik: jak w miksie głównym)"
    } else {
        "Suwak (dwuklik: 0 dB)"
    };
    let mut reset = false;
    let h = (ui.available_height() - 8.0).max(80.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 3.0;
        ui.spacing_mut().slider_width = h;
        let r = ui
            .add(
                egui::Slider::new(db, FADER_MIN_DB..=FADER_MAX_DB)
                    .vertical()
                    .show_value(false),
            )
            .on_hover_text(hint);
        reset = r.double_clicked();
        for &m in meters {
            let (rect, _) = ui.allocate_exact_size(Vec2::new(METER_W, h), Sense::hover());
            let p = ui.painter();
            p.rect_filled(rect, 2.0, Color32::from_gray(30));
            let y = rect.bottom() - rect.height() * meter_pos(m);
            p.rect_filled(
                Rect::from_min_max(Pos2::new(rect.left(), y), rect.max),
                2.0,
                level_color(m),
            );
            let zero = rect.bottom() - rect.height() * meter_pos(0.0);
            p.line_segment(
                [Pos2::new(rect.left(), zero), Pos2::new(rect.right(), zero)],
                Stroke::new(1.0, Color32::GRAY),
            );
        }
    });
    reset
}

/// Frequency ↔ x on a logarithmic axis.
fn freq_to_x(rect: Rect, f: f32) -> f32 {
    let t = (f / MIN_FREQ).ln() / (MAX_FREQ / MIN_FREQ).ln();
    rect.left() + t * rect.width()
}

fn x_to_freq(rect: Rect, x: f32) -> f32 {
    let t = ((x - rect.left()) / rect.width()).clamp(0.0, 1.0);
    MIN_FREQ * (MAX_FREQ / MIN_FREQ).powf(t)
}

fn db_to_y(rect: Rect, db: f32) -> f32 {
    rect.center().y - db / CURVE_DB * rect.height() / 2.0
}

fn y_to_db(rect: Rect, y: f32) -> f32 {
    (rect.center().y - y) / (rect.height() / 2.0) * CURVE_DB
}

/// The response curve with draggable handles: bands 1-4 (drag: frequency and gain, wheel:
/// width) and the high- and low-pass filters (drag: frequency).
fn curve(ui: &mut egui::Ui, eq: &mut EqSettings, sample_rate: u32, size: Vec2) {
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let p = ui.painter_at(rect);
    p.rect_filled(rect, 4.0, Color32::from_gray(22));
    let grid = Stroke::new(1.0, Color32::from_gray(45));
    let font = FontId::proportional(10.0);
    for (f, name) in [
        (50.0, "50"),
        (100.0, "100"),
        (200.0, "200"),
        (500.0, "500"),
        (1000.0, "1k"),
        (2000.0, "2k"),
        (5000.0, "5k"),
        (10000.0, "10k"),
    ] {
        let x = freq_to_x(rect, f);
        p.line_segment(
            [Pos2::new(x, rect.top()), Pos2::new(x, rect.bottom())],
            grid,
        );
        p.text(
            Pos2::new(x + 2.0, rect.bottom() - 2.0),
            Align2::LEFT_BOTTOM,
            name,
            font.clone(),
            Color32::GRAY,
        );
    }
    for db in [-12.0, -6.0, 0.0, 6.0, 12.0] {
        let y = db_to_y(rect, db);
        let stroke = if db == 0.0 {
            Stroke::new(1.0, Color32::from_gray(80))
        } else {
            grid
        };
        p.line_segment(
            [Pos2::new(rect.left(), y), Pos2::new(rect.right(), y)],
            stroke,
        );
        p.text(
            Pos2::new(rect.left() + 2.0, y - 1.0),
            Align2::LEFT_BOTTOM,
            format!("{db:+}"),
            font.clone(),
            Color32::GRAY,
        );
    }
    let points: Vec<Pos2> = (0..=240)
        .map(|i| {
            let x = rect.left() + rect.width() * i as f32 / 240.0;
            let db = eq.response_db(sample_rate, x_to_freq(rect, x));
            Pos2::new(x, db_to_y(rect, db.clamp(-CURVE_DB * 1.2, CURVE_DB * 1.2)))
        })
        .collect();
    let color = if eq.enabled {
        Color32::from_rgb(230, 230, 230)
    } else {
        Color32::from_gray(90)
    };
    p.line(points, Stroke::new(2.0, color));

    // Handles of the cut filters, on the 0 dB line.
    let cuts = [("HP", eq.high_pass), ("LP", eq.low_pass)];
    for (i, (name, cut)) in cuts.into_iter().enumerate() {
        let pos = Pos2::new(freq_to_x(rect, cut.freq), db_to_y(rect, 0.0));
        let id = ui.make_persistent_id(("cut", i));
        let r = ui.interact(
            Rect::from_center_size(pos, Vec2::splat(18.0)),
            id,
            Sense::click_and_drag(),
        );
        let c = if cut.enabled {
            Color32::WHITE
        } else {
            Color32::from_gray(90)
        };
        p.rect_stroke(
            Rect::from_center_size(pos, Vec2::splat(12.0)),
            2.0,
            Stroke::new(1.5, c),
            egui::StrokeKind::Middle,
        );
        p.text(
            pos + Vec2::new(0.0, -10.0),
            Align2::CENTER_BOTTOM,
            name,
            font.clone(),
            c,
        );
        let target = if i == 0 {
            &mut eq.high_pass
        } else {
            &mut eq.low_pass
        };
        if r.dragged() {
            target.enabled = true;
            target.freq = x_to_freq(rect, pos.x + r.drag_delta().x);
        }
        if r.double_clicked() {
            target.enabled = !target.enabled;
        }
        r.on_hover_text(format!(
            "{} {:.0} Hz (przeciągnij; dwuklik: włącz/wyłącz)",
            if i == 0 {
                "Górnoprzepustowy"
            } else {
                "Dolnoprzepustowy"
            },
            target.freq
        ));
    }

    for (k, band) in eq.bands.iter_mut().enumerate() {
        let pos = Pos2::new(freq_to_x(rect, band.freq), db_to_y(rect, band.gain_db));
        let id = ui.make_persistent_id(("band", k));
        let r = ui.interact(
            Rect::from_center_size(pos, Vec2::splat(20.0)),
            id,
            Sense::click_and_drag(),
        );
        let c = if band.enabled {
            BAND_COLORS[k]
        } else {
            Color32::from_gray(90)
        };
        p.circle_filled(pos, if r.hovered() || r.dragged() { 9.0 } else { 7.0 }, c);
        p.text(
            pos,
            Align2::CENTER_CENTER,
            format!("{}", k + 1),
            font.clone(),
            Color32::BLACK,
        );
        if r.dragged() {
            band.enabled = true;
            band.freq = x_to_freq(rect, pos.x + r.drag_delta().x);
            band.gain_db =
                y_to_db(rect, pos.y + r.drag_delta().y).clamp(-PARAM_MAX_DB, PARAM_MAX_DB);
        }
        if r.double_clicked() {
            band.gain_db = 0.0;
        }
        if r.hovered() {
            let scroll = ui.input(|i| i.smooth_scroll_delta.y);
            if scroll != 0.0 {
                band.q = (band.q * (scroll * 0.005).exp()).clamp(MIN_Q, MAX_Q);
            }
        }
        r.on_hover_text(format!(
            "Pasmo {}: {:.0} Hz, {:+.1} dB, Q {:.2}\nprzeciągnij: częstotliwość i wzmocnienie, \
             kółko: szerokość, dwuklik: 0 dB",
            k + 1,
            band.freq,
            band.gain_db,
            band.q
        ));
    }
}

/// Graphic equaliser: ten vertical sliders.
fn graphic(ui: &mut egui::Ui, eq: &mut EqSettings, height: f32) {
    ui.vertical(|ui| {
        ui.label(RichText::new("Graficzny").small());
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            ui.spacing_mut().slider_width = (height - 60.0).max(80.0);
            for k in 0..GRAPHIC_BANDS {
                ui.vertical(|ui| {
                    ui.set_width(30.0);
                    let g = &mut eq.graphic[k];
                    ui.label(RichText::new(format!("{:+.0}", g)).small().monospace());
                    let r = ui
                        .add(
                            egui::Slider::new(g, -GRAPHIC_MAX_DB..=GRAPHIC_MAX_DB)
                                .vertical()
                                .show_value(false),
                        )
                        .on_hover_text("dwuklik: 0 dB");
                    if r.double_clicked() {
                        *g = 0.0;
                    }
                    let f = GRAPHIC_FREQS[k];
                    let name = if f >= 1000.0 {
                        format!("{}k", f / 1000.0)
                    } else {
                        format!("{}", f.round())
                    };
                    ui.label(RichText::new(name).small());
                });
            }
        });
    });
}

/// Parametric bands and the cut filters as numbers.
fn parametric(ui: &mut egui::Ui, eq: &mut EqSettings) {
    ui.label(RichText::new("Parametryczny").small());
    egui::Grid::new("bands")
        .num_columns(6)
        .spacing([8.0, 6.0])
        .show(ui, |ui| {
            ui.label("");
            ui.label("");
            ui.label(RichText::new("kształt").small());
            ui.label(RichText::new("Hz").small());
            ui.label(RichText::new("dB").small());
            ui.label(RichText::new("Q").small());
            ui.end_row();
            for (k, b) in eq.bands.iter_mut().enumerate() {
                ui.label(
                    RichText::new(format!("{}", k + 1))
                        .color(BAND_COLORS[k])
                        .strong(),
                );
                ui.checkbox(&mut b.enabled, "");
                egui::ComboBox::from_id_salt(("shape", k))
                    .width(100.0)
                    .selected_text(shape_name(b.shape))
                    .show_ui(ui, |ui| {
                        for s in [Shape::LowShelf, Shape::Peak, Shape::HighShelf] {
                            ui.selectable_value(&mut b.shape, s, shape_name(s));
                        }
                    });
                ui.add(freq_value(&mut b.freq));
                ui.add(
                    egui::DragValue::new(&mut b.gain_db)
                        .range(-PARAM_MAX_DB..=PARAM_MAX_DB)
                        .speed(0.1)
                        .max_decimals(1),
                );
                ui.add(
                    egui::DragValue::new(&mut b.q)
                        .range(MIN_Q..=MAX_Q)
                        .speed(0.01)
                        .max_decimals(2),
                );
                ui.end_row();
            }
            for (name, cut) in [("HP", &mut eq.high_pass), ("LP", &mut eq.low_pass)] {
                ui.label(RichText::new(name).strong());
                ui.checkbox(&mut cut.enabled, "");
                ui.label(RichText::new("12 dB/okt.").small());
                ui.add(freq_value(&mut cut.freq));
                ui.end_row();
            }
        });
}

fn freq_value(f: &mut f32) -> egui::DragValue<'_> {
    let speed = (*f * 0.01).max(0.5);
    egui::DragValue::new(f)
        .range(MIN_FREQ..=MAX_FREQ)
        .speed(speed)
        .max_decimals(0)
}

fn shape_name(s: Shape) -> &'static str {
    match s {
        Shape::Peak => "dzwon",
        Shape::LowShelf => "półka dolna",
        Shape::HighShelf => "półka górna",
    }
}
