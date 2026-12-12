//! Window: the connection, the two monitor faders ("mix" and "me") and the recorder's
//! tracks, which the musician can turn down in their own monitor mix.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use eframe::egui::{self, Color32, Pos2, Rect, RichText, Sense, Stroke, Vec2};
use netaudio::{Control, MAX_TRACKS, Stats, TRACK_ACTIVE, TRACK_OWN, Tracks, cut_code};

use crate::{Introducer, Monitor};

/// What the window works with.
pub struct Ui<'a> {
    pub node_name: String,
    pub sample_rate: u32,
    pub sending_to: Option<SocketAddr>,
    pub listen: SocketAddr,
    pub rx: Arc<Stats>,
    pub tx: Arc<Stats>,
    pub monitor: Arc<Monitor>,
    pub introducer: Introducer,
    pub messages: rtrb::Consumer<Control>,
    pub rt_warning: Option<String>,
    pub xruns: Arc<AtomicU64>,
    /// Housekeeping to run once a second (latency for `heard`).
    pub every_second: &'a mut dyn FnMut(),
}

const FADER_MIN_DB: f32 = -60.0;
const FADER_MAX_DB: f32 = 10.0;
/// Deepest cut of a single track before "off".
const MAX_CUT_DB: f32 = 30.0;
const METER_FLOOR: f32 = -60.0;
const METER_TOP: f32 = 6.0;
const METER_FALL: f32 = 30.0;
/// The recorder counts as gone when its track list has not come for this long.
const TRACKS_TIMEOUT: Duration = Duration::from_secs(4);

const GREEN: Color32 = Color32::from_rgb(70, 190, 90);
const YELLOW: Color32 = Color32::from_rgb(230, 190, 40);
const RED: Color32 = Color32::from_rgb(220, 50, 50);
const ORANGE: Color32 = Color32::from_rgb(240, 140, 40);

fn fader_gain(db: f32) -> f32 {
    if db > FADER_MIN_DB {
        10f32.powf(db.min(FADER_MAX_DB) / 20.0)
    } else {
        0.0
    }
}

struct App<'a> {
    ui: Ui<'a>,
    tracks: Option<(Tracks, Instant)>,
    /// Per track: cut in dB (positive) and whether it is off.
    cut_db: [f32; MAX_TRACKS],
    off: [bool; MAX_TRACKS],
    mix_db: f32,
    self_db: f32,
    mix_meter: f32,
    self_meter: f32,
    last_frame: Instant,
    last_second: Instant,
    prev_rx: netaudio::StatsSnapshot,
    rx_rate: u64,
}

pub fn run(ui: Ui) -> Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(format!("lanbridge - {}", ui.node_name))
            .with_app_id("lanbridge")
            .with_inner_size([620.0, 560.0])
            .with_min_inner_size([480.0, 420.0]),
        ..Default::default()
    };
    let prev_rx = ui.rx.snapshot();
    eframe::run_native(
        "lanbridge",
        options,
        Box::new(move |cc| {
            cc.egui_ctx.set_visuals(egui::Visuals::dark());
            Ok(Box::new(App {
                ui,
                tracks: None,
                cut_db: [0.0; MAX_TRACKS],
                off: [false; MAX_TRACKS],
                mix_db: 0.0,
                self_db: 0.0,
                mix_meter: f32::NEG_INFINITY,
                self_meter: f32::NEG_INFINITY,
                last_frame: Instant::now(),
                last_second: Instant::now(),
                prev_rx,
                rx_rate: 0,
            }))
        }),
    )
    .map_err(|e| anyhow!("nie udało się otworzyć okna: {e} (bez ekranu: --no-gui)"))
}

impl App<'_> {
    fn poll(&mut self) {
        while let Ok(m) = self.ui.messages.pop() {
            if let Control::Tracks(t) = m {
                self.tracks = Some((t, Instant::now()));
            }
        }
        if self
            .tracks
            .as_ref()
            .is_some_and(|(_, t)| t.elapsed() > TRACKS_TIMEOUT)
        {
            self.tracks = None;
        }
        if self.last_second.elapsed() >= Duration::from_secs(1) {
            self.last_second = Instant::now();
            (self.ui.every_second)();
            let rx = self.ui.rx.snapshot();
            self.rx_rate = rx.packets - self.prev_rx.packets;
            self.prev_rx = rx;
        }
        // The cuts the recorder should apply, sent at once when they change.
        let count = self.tracks.as_ref().map_or(0, |(t, _)| t.valid().len());
        let mut hello = self.ui.introducer.hello;
        hello.count = count as u8;
        for k in 0..MAX_TRACKS {
            hello.cuts[k] = if k >= count {
                0
            } else if self.off[k] {
                cut_code(None)
            } else {
                cut_code(Some(self.cut_db[k]))
            };
        }
        let changed = hello != self.ui.introducer.hello;
        self.ui.introducer.hello = hello;
        self.ui.introducer.tick(changed);

        let m = &self.ui.monitor;
        Monitor::set(&m.mix_gain, fader_gain(self.mix_db));
        Monitor::set(&m.self_gain, fader_gain(self.self_db));
        let now = Instant::now();
        let dt = (now - self.last_frame).as_secs_f32().min(0.5);
        self.last_frame = now;
        let fall = |level: &mut f32, peak: f32| {
            let db = if peak > 0.0 {
                20.0 * peak.log10()
            } else {
                f32::NEG_INFINITY
            };
            *level = db.max(level.max(METER_FLOOR) - METER_FALL * dt);
        };
        fall(&mut self.mix_meter, Monitor::take_peak(&m.mix_peak));
        fall(&mut self.self_meter, Monitor::take_peak(&m.self_peak));
    }

    fn status(&self, ui: &mut egui::Ui) {
        let rx = self.ui.rx.snapshot();
        let tx = self.ui.tx.snapshot();
        ui.label(RichText::new(&self.ui.node_name).size(22.0).strong());
        match self.ui.sending_to {
            Some(d) => {
                let rtt = if rx.rtt_us > 0 {
                    format!(", odpowiada po {:.1} ms", rx.rtt_us as f64 / 1000.0)
                } else {
                    ", jeszcze nie odpowiada".into()
                };
                ui.label(format!("Wysyłam do {d}{rtt}"));
                if tx.send_errors + tx.send_overflow > 0 {
                    ui.colored_label(
                        ORANGE,
                        format!(
                            "Problemy z wysyłaniem: błędy {}, przepełnienia {}",
                            tx.send_errors, tx.send_overflow
                        ),
                    );
                }
            }
            None => {
                ui.label("Nie wysyłam (uruchom z --send adres-recordera:port)");
            }
        }
        if rx.stream == 0 {
            ui.label(format!(
                "Miks: czekam na dźwięk (odbieram na {})",
                self.ui.listen
            ));
        } else {
            let ms = |f: i64| f as f64 * 1000.0 / self.ui.sample_rate as f64;
            let text = format!(
                "Miks: odbieram, bufor {:.1} ms, {} pakietów/s",
                ms(rx.target),
                self.rx_rate
            );
            if rx.concealed_frames + rx.lost > 0 {
                ui.colored_label(
                    ORANGE,
                    format!(
                        "{text}; zgubione pakiety {}, ukryte ramki {}",
                        rx.lost, rx.concealed_frames
                    ),
                );
            } else {
                ui.colored_label(GREEN, text);
            }
            if rx.rate != 0 && rx.rate != self.ui.sample_rate as u64 {
                ui.colored_label(
                    RED,
                    format!(
                        "Recorder ma {} Hz, a ten komputer {} Hz - ustaw tak samo",
                        rx.rate, self.ui.sample_rate
                    ),
                );
            }
        }
        let xruns = self.ui.xruns.load(Relaxed);
        if xruns > 0 {
            ui.colored_label(ORANGE, format!("Przerwy dźwięku (xrun): {xruns}"));
        }
        if let Some(e) = &self.ui.rt_warning {
            ui.colored_label(ORANGE, "Wątki sieciowe bez priorytetu czasu rzeczywistego")
                .on_hover_text(format!(
                    "{e}\nNaprawa: sudo usermod -aG pipewire $USER, potem wyloguj się i \
                     zaloguj ponownie."
                ));
        }
    }

    fn faders(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_top(|ui| {
            fader(
                ui,
                "Miks",
                "To, co przysyła recorder",
                &mut self.mix_db,
                self.mix_meter,
            );
            ui.add_space(16.0);
            fader(
                ui,
                "Ja",
                "Twoje wejścia, słyszane od razu (bez sieci).\nSłyszysz się podwójnie? \
                 Ściągnij ten suwak albo wyłącz direct monitor w interfejsie.",
                &mut self.self_db,
                self.self_meter,
            );
        });
    }

    fn track_list(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("Ścieżki w Twoim odsłuchu").strong());
        let Some((tracks, _)) = self.tracks.as_ref() else {
            ui.label(RichText::new("Czekam na listę ścieżek z recordera…").weak());
            return;
        };
        let tracks = *tracks;
        ui.label(
            RichText::new("Możesz tylko przyciszać; resztę ustawia realizator.")
                .small()
                .weak(),
        );
        if ui.button("Wszystko jak u realizatora").clicked() {
            self.cut_db = [0.0; MAX_TRACKS];
            self.off = [false; MAX_TRACKS];
        }
        ui.add_space(4.0);
        egui::ScrollArea::vertical()
            .auto_shrink(false)
            .show(ui, |ui| {
                egui::Grid::new("tracks")
                    .num_columns(3)
                    .spacing([10.0, 6.0])
                    .show(ui, |ui| {
                        for (k, t) in tracks.valid().iter().enumerate() {
                            if t.flags & TRACK_ACTIVE == 0 {
                                continue;
                            }
                            let name = if t.name.as_str().is_empty() {
                                format!("ścieżka {}", k + 1)
                            } else {
                                t.name.as_str().to_string()
                            };
                            ui.label(format!("{}", k + 1));
                            if t.flags & TRACK_OWN != 0 {
                                ui.label(RichText::new(name).weak());
                                ui.label(
                                    RichText::new("to Ty - słyszysz się suwakiem „Ja”")
                                        .small()
                                        .weak(),
                                );
                                ui.end_row();
                                continue;
                            }
                            ui.label(name);
                            ui.horizontal(|ui| {
                                ui.add_enabled_ui(!self.off[k], |ui| {
                                    let mut v = -self.cut_db[k];
                                    ui.spacing_mut().slider_width = 180.0;
                                    let r = ui
                                        .add(
                                            egui::Slider::new(&mut v, -MAX_CUT_DB..=0.0)
                                                .suffix(" dB")
                                                .fixed_decimals(1),
                                        )
                                        .on_hover_text("Przyciszenie (dwuklik: 0 dB)");
                                    if r.double_clicked() {
                                        v = 0.0;
                                    }
                                    self.cut_db[k] = (-v).clamp(0.0, MAX_CUT_DB);
                                });
                                ui.toggle_value(&mut self.off[k], "wył.")
                                    .on_hover_text("Wyłącz tę ścieżkę w moim odsłuchu");
                            });
                            ui.end_row();
                        }
                    });
            });
    }
}

impl eframe::App for App<'_> {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll();
        egui::Panel::top("status").show(ui, |ui| {
            ui.add_space(6.0);
            self.status(ui);
            ui.add_space(6.0);
        });
        egui::Panel::left("faders").resizable(false).show(ui, |ui| {
            ui.add_space(6.0);
            self.faders(ui);
        });
        egui::CentralPanel::default().show(ui, |ui| self.track_list(ui));
        ctx.request_repaint_after(Duration::from_millis(33));
    }
}

/// A vertical fader with its meter; double click sets 0 dB.
fn fader(ui: &mut egui::Ui, name: &str, help: &str, db: &mut f32, meter: f32) {
    ui.vertical(|ui| {
        ui.label(RichText::new(name).size(18.0).strong())
            .on_hover_text(help);
        let text = if *db <= FADER_MIN_DB {
            "−∞".to_string()
        } else {
            format!("{db:+.1} dB")
        };
        ui.label(RichText::new(text).monospace());
        let h = (ui.available_height() - 10.0).max(120.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().slider_width = h;
            let r = ui
                .add(
                    egui::Slider::new(db, FADER_MIN_DB..=FADER_MAX_DB)
                        .vertical()
                        .show_value(false),
                )
                .on_hover_text(help);
            if r.double_clicked() {
                *db = 0.0;
            }
            let (rect, _) = ui.allocate_exact_size(Vec2::new(10.0, h), Sense::hover());
            let p = ui.painter();
            p.rect_filled(rect, 2.0, Color32::from_gray(30));
            let pos = |d: f32| ((d - METER_FLOOR) / (METER_TOP - METER_FLOOR)).clamp(0.0, 1.0);
            let y = rect.bottom() - rect.height() * pos(meter);
            let color = if meter > -1.0 {
                RED
            } else if meter > -12.0 {
                YELLOW
            } else {
                GREEN
            };
            p.rect_filled(
                Rect::from_min_max(Pos2::new(rect.left(), y), rect.max),
                2.0,
                color,
            );
            let zero = rect.bottom() - rect.height() * pos(0.0);
            p.line_segment(
                [Pos2::new(rect.left(), zero), Pos2::new(rect.right(), zero)],
                Stroke::new(1.0, Color32::GRAY),
            );
        });
    });
}
