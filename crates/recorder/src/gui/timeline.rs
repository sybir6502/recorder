//! The timeline view: a row per track with its recordings as blocks, which can be moved,
//! trimmed, split, copied and cut (a rough edit before mixing).

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::mpsc;
use std::time::Instant;

use eframe::egui::{self, Color32, CursorIcon, Pos2, Rect, RichText, Sense, Stroke, Vec2};
use engine::{Command, TRACKS};

use super::{Gui, ORANGE, RED, clock_text};
use crate::session::{Label, PunchRange, Region};

const NAME_W: f32 = 120.0;
const RULER_H: f32 = 22.0;
/// Height of the bar numbers under the ruler, and the least space between them and
/// between grid lines, pixels.
const BARS_H: f32 = 14.0;
const NUMBER_PX: f64 = 40.0;
const LINE_PX: f64 = 14.0;
/// Row height a click on a track's name multiplies.
const TALL: f32 = 3.0;
/// Pixels at a block's edges that trim instead of moving.
const EDGE_PX: f32 = 6.0;
/// Samples per peak of the drawn waveforms.
const PEAK_STEP: usize = 32;
/// Closest zoom: frames per pixel.
const MIN_FRAMES_PER_PX: f64 = 4.0;
const YELLOW: Color32 = Color32::from_rgb(250, 210, 60);

/// Waveform overviews of the recordings, read in the background.
pub(super) struct Peaks {
    /// Per (take, track): `None` while being read (or unreadable).
    map: HashMap<(u32, usize), Option<Arc<Vec<f32>>>>,
    tx: mpsc::Sender<((u32, usize), Vec<f32>)>,
    rx: mpsc::Receiver<((u32, usize), Vec<f32>)>,
}

impl Peaks {
    fn new() -> Peaks {
        let (tx, rx) = mpsc::channel();
        Peaks {
            map: HashMap::new(),
            tx,
            rx,
        }
    }

    /// The overview of a take's track, starting to read it the first time.
    fn get(&mut self, dir: &std::path::Path, take: u32, track: usize) -> Option<Arc<Vec<f32>>> {
        while let Ok((key, peaks)) = self.rx.try_recv() {
            self.map.insert(key, Some(Arc::new(peaks)));
        }
        if let Some(p) = self.map.get(&(take, track)) {
            return p.clone();
        }
        self.map.insert((take, track), None);
        let path = engine::track_file(&engine::take_dir(dir, take), track);
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            if let Ok(p) = engine::read_peaks(&path, PEAK_STEP) {
                let _ = tx.send(((take, track), p));
            }
        });
        None
    }
}

/// What dragging a block does: move it, or move its start or end.
#[derive(Clone, Copy, PartialEq)]
enum Grip {
    Move,
    Start,
    End,
}

/// A block being dragged, by how many frames (moving: with its whole take?).
#[derive(Clone, Copy)]
struct Drag {
    track: usize,
    index: usize,
    grip: Grip,
    whole_take: bool,
    frames: i64,
}

/// A time range selected on consecutive tracks.
#[derive(Clone, Copy)]
struct Range {
    rows: (usize, usize),
    from: u64,
    to: u64,
}

impl Range {
    fn tracks(&self) -> std::ops::RangeInclusive<usize> {
        self.rows.0..=self.rows.1
    }

    fn contains(&self, track: usize, frame: u64) -> bool {
        self.tracks().contains(&track) && (self.from..self.to).contains(&frame)
    }
}

/// The label editor: an existing label (`index`) or a new one.
struct LabelEdit {
    index: Option<usize>,
    track: usize,
    at: u64,
    text: String,
    focus: bool,
}

/// The timeline view's state.
pub(super) struct State {
    peaks: Peaks,
    /// 1: the whole song fits.
    zoom: f32,
    /// Row height, and the tracks shown taller.
    height: f32,
    tall: [bool; TRACKS],
    drag: Option<Drag>,
    /// Where the background's menu was opened: track and frame.
    menu: Option<(usize, u64)>,
    /// The selected block (track, index) and the track to paste to.
    pub(super) sel: Option<(usize, usize)>,
    row: Option<usize>,
    /// Copied blocks.
    clip: Vec<(usize, Region)>,
    range: Option<Range>,
    /// Where a range selection started: track and frame.
    anchor: Option<(usize, u64)>,
    /// A label being dragged (index, frames) and the label being edited.
    label_drag: Option<(usize, i64)>,
    label_edit: Option<LabelEdit>,
    /// Horizontal scroll, and a new one to apply (after zooming).
    scroll: f32,
    scroll_to: Option<f32>,
}

impl State {
    pub fn new() -> State {
        State {
            peaks: Peaks::new(),
            zoom: 1.0,
            height: 44.0,
            tall: [false; TRACKS],
            drag: None,
            menu: None,
            sel: None,
            row: None,
            clip: Vec::new(),
            range: None,
            anchor: None,
            label_drag: None,
            label_edit: None,
            scroll: 0.0,
            scroll_to: None,
        }
    }
}

/// Colour of a take's blocks.
fn take_color(take: u32) -> Color32 {
    let hue = (take as f32 * 0.618_034).fract();
    egui::ecolor::Hsva::new(hue, 0.45, 0.45, 1.0).into()
}

/// A tick spacing (seconds) at least 70 px apart.
fn tick_step(px_per_s: f64) -> f64 {
    [
        0.001, 0.002, 0.005, 0.01, 0.02, 0.05, 0.1, 0.2, 0.5, 1.0, 2.0, 5.0, 10.0, 15.0, 30.0,
        60.0, 120.0, 300.0, 600.0,
    ]
    .into_iter()
    .find(|s| s * px_per_s >= 70.0)
    .unwrap_or(1200.0)
}

/// Time with milliseconds, for close zoom.
fn fine_text(secs: f64) -> String {
    let secs = secs.max(0.0);
    format!("{:02}:{:06.3}", (secs / 60.0) as u32, secs % 60.0)
}

/// A change of the timeline made in the view.
enum Edit {
    Move(Drag),
    Trim(Drag),
    Remove(usize, usize),
    Raise(usize, usize),
    Insert(usize, u32),
    /// A copy of a block right after it.
    Duplicate(usize, usize),
    /// The copied blocks at a position, on a track (a single block) or their own.
    Paste(Option<usize>, u64),
    /// A block split at a frame; every block of some tracks split at a frame.
    Split(usize, usize, u64),
    SplitAt(Range),
    Cut(Range),
    Crop(Range),
}

impl Gui<'_> {
    pub(super) fn timeline(&mut self, ui: &mut egui::Ui) {
        let sr = self.view.sample_rate;
        let srf = sr as f64;
        let now = self.control.status.timeline.load(Relaxed);
        let total_s = (self.session.length(sr) as f64 / srf * 1.2)
            .max(now as f64 / srf + 5.0)
            .max(30.0);
        let fit = ((ui.available_width() - NAME_W - 16.0).max(200.0) as f64) / total_s;
        let max_zoom = (srf / MIN_FRAMES_PER_PX / fit).max(1.0) as f32;
        let old_zoom = self.tl.zoom;
        ui.horizontal(|ui| {
            ui.add(
                egui::Slider::new(&mut self.tl.zoom, 1.0..=max_zoom)
                    .logarithmic(true)
                    .show_value(false)
                    .text("powiększenie"),
            );
            if ui
                .button("Całość")
                .on_hover_text("Cały utwór w oknie")
                .clicked()
            {
                self.tl.zoom = 1.0;
                self.tl.scroll_to = Some(0.0);
            }
            ui.add(
                egui::Slider::new(&mut self.tl.height, 24.0..=200.0)
                    .show_value(false)
                    .text("wysokość"),
            );
            ui.label(
                RichText::new(
                    "Ctrl+kółko: powiększ · nazwa ścieżki: wyższy wiersz · tło: kliknij = przejdź, \
                 przeciągnij = zaznacz fragment · blok: przeciągnij = przesuń (Shift: całe \
                 podejście), krawędź = przytnij · S: podziel · L: etykieta · Ctrl+C/V/D · \
                 Delete · prawy przycisk: menu",
                )
                .weak()
                .small(),
            );
        });
        if !ui.ctx().egui_wants_keyboard_input() {
            self.timeline_keys(ui.ctx(), now);
        }
        ui.separator();
        // Zoom around the mouse (Ctrl+wheel) or the playhead (the slider).
        let area = ui.available_rect_before_wrap();
        let x_view = area.left() + NAME_W;
        let wheel = ui.input(|i| i.zoom_delta());
        if wheel != 1.0 {
            self.tl.zoom = (self.tl.zoom * wheel).clamp(1.0, max_zoom);
        }
        self.tl.zoom = self.tl.zoom.clamp(1.0, max_zoom);
        if self.tl.zoom != old_zoom && self.tl.scroll_to.is_none() {
            let (old, new) = (fit * old_zoom as f64, fit * self.tl.zoom as f64);
            let playhead = x_view - self.tl.scroll + (now as f64 / srf * old) as f32;
            let mouse = ui.input(|i| i.pointer.hover_pos()).map(|p| p.x);
            let at = if wheel != 1.0 { mouse } else { None }
                .unwrap_or(playhead)
                .clamp(x_view, area.right());
            let t = (self.tl.scroll + at - x_view) as f64 / old;
            self.tl.scroll_to = Some(((t * new) as f32 - (at - x_view)).max(0.0));
        }
        let mut scroll = egui::ScrollArea::both().auto_shrink(false);
        if let Some(x) = self.tl.scroll_to.take() {
            scroll = scroll.horizontal_scroll_offset(x);
        }
        let pps = fit * self.tl.zoom as f64;
        let out = scroll.show(ui, |ui| self.timeline_body(ui, pps, total_s, now));
        self.label_dialog(ui.ctx());
        self.tl.scroll = out.state.clamped_offset().x;
    }

    fn timeline_body(&mut self, ui: &mut egui::Ui, pps: f64, total_s: f64, now: u64) {
        let sr = self.view.sample_rate;
        let srf = sr as f64;
        let status = self.control.status.clone();
        let recording = self.recording();
        let heights: Vec<f32> = (0..TRACKS)
            .map(|k| self.tl.height * if self.tl.tall[k] { TALL } else { 1.0 })
            .collect();
        let (tempo, grid) = (self.session.tempo, self.session.grid);
        let snap = |f: u64| {
            if grid.snap {
                tempo.nearest_bar(f, sr)
            } else {
                f
            }
        };
        let ruler_h = RULER_H + if grid.show { BARS_H } else { 0.0 };
        let mut tops = Vec::with_capacity(TRACKS);
        let mut bottom = ruler_h;
        for h in &heights {
            tops.push(bottom);
            bottom += h;
        }
        let size = Vec2::new(NAME_W + (total_s * pps) as f32, bottom);
        let (rect, bg) = ui.allocate_exact_size(size, Sense::click_and_drag());
        let clip = ui.clip_rect();
        let painter = ui.painter_at(rect);
        let x0 = rect.left() + NAME_W;
        let x = |f: u64| x0 + (f as f64 / srf * pps) as f32;
        let to_frames = |px: f32| (((px - x0) as f64 / pps) * srf).max(0.0) as u64;
        let row = |k: usize| {
            Rect::from_min_size(
                Pos2::new(rect.left(), rect.top() + tops[k]),
                Vec2::new(rect.width(), heights[k]),
            )
        };
        let row_at = |y: f32| (0..TRACKS).find(|&k| row(k).y_range().contains(y));
        for k in (1..TRACKS).step_by(2) {
            painter.rect_filled(row(k), 0.0, Color32::from_gray(32));
        }
        let p = self.session.punch;
        if p.from < p.to {
            let band =
                Rect::from_x_y_ranges(x(p.from)..=x(p.to), rect.top() + ruler_h..=rect.bottom());
            let c = if p.on { RED } else { Color32::GRAY };
            painter.rect_filled(band, 0.0, c.gamma_multiply(0.12));
        }
        // Blocks, bottom first (later ones cover earlier ones).
        let playable = self.playable();
        let mut action = None;
        let mut copy = None;
        let shift = ui.input(|i| i.modifiers.shift);
        for k in 0..TRACKS {
            let lane = self.session.lanes[k].clone();
            for (i, r) in lane.iter().enumerate() {
                let r = self.dragged(k, i, r);
                let (from, to) = self.session.span(&r, sr);
                let rr = row(k).shrink2(Vec2::new(0.0, 3.0));
                let block = Rect::from_x_y_ranges(x(from)..=x(to).max(x(from) + 2.0), rr.y_range());
                if !block.intersects(clip) {
                    continue;
                }
                let peaks = (r.take <= playable)
                    .then(|| self.tl.peaks.get(self.dir, r.take, r.file_track(k)))
                    .flatten();
                paint_block(&painter, block, clip, &r, peaks.as_deref(), pps, srf, x0);
                if self.tl.sel == Some((k, i)) {
                    painter.rect_stroke(
                        block,
                        3.0,
                        Stroke::new(2.0, YELLOW),
                        egui::StrokeKind::Inside,
                    );
                }
                let id = ui.scope_id().with(("block", k, i));
                let resp = ui.interact(block, id, Sense::click_and_drag());
                let grip_at = |pos: Pos2| {
                    if block.width() < 4.0 * EDGE_PX {
                        Grip::Move
                    } else if pos.x - block.left() < EDGE_PX {
                        Grip::Start
                    } else if block.right() - pos.x < EDGE_PX {
                        Grip::End
                    } else {
                        Grip::Move
                    }
                };
                if let Some(pos) = resp.hover_pos()
                    && grip_at(pos) != Grip::Move
                {
                    ui.ctx().set_cursor_icon(CursorIcon::ResizeHorizontal);
                }
                let resp = resp.on_hover_text(format!(
                    "podejście {}  ·  {} – {}",
                    r.take,
                    fine_text(from as f64 / srf),
                    fine_text(to as f64 / srf)
                ));
                if resp.clicked() || resp.drag_started() || resp.secondary_clicked() {
                    self.tl.sel = Some((k, i));
                    self.tl.row = Some(k);
                    self.tl.range = None;
                }
                if resp.secondary_clicked()
                    && let Some(pos) = resp.interact_pointer_pos()
                {
                    self.tl.menu = Some((k, to_frames(pos.x)));
                }
                if resp.drag_started() && !recording {
                    let pos = ui.input(|i| i.pointer.press_origin());
                    self.tl.drag = Some(Drag {
                        track: k,
                        index: i,
                        grip: pos.map_or(Grip::Move, grip_at),
                        whole_take: shift,
                        frames: 0,
                    });
                }
                if resp.dragged()
                    && let Some(d) = self.tl.drag.as_mut()
                    && (d.track, d.index) == (k, i)
                {
                    d.frames += (resp.drag_delta().x as f64 / pps * srf) as i64;
                }
                if resp.drag_stopped()
                    && let Some(d) = self.tl.drag.take()
                {
                    action = Some(match d.grip {
                        Grip::Move => Edit::Move(d),
                        _ => Edit::Trim(d),
                    });
                }
                resp.context_menu(|ui| {
                    ui.label(RichText::new(format!("Podejście {}", r.take)).weak());
                    if ui.button("Dodaj etykietę tutaj").clicked() {
                        let at = self.tl.menu.map_or(now, |(_, f)| f);
                        self.edit_label(None, k + 1, at);
                    }
                    if ui.button("Kopiuj (Ctrl+C)").clicked() {
                        copy = Some(vec![(k, i)]);
                    }
                    if ui
                        .button("Kopiuj całe podejście")
                        .on_hover_text("Wszystkie ścieżki tego podejścia, razem")
                        .clicked()
                    {
                        copy = Some(self.take_blocks(r.take));
                    }
                    if ui
                        .button("Powiel (Ctrl+D)")
                        .on_hover_text("Kopia zaraz za tym blokiem")
                        .clicked()
                    {
                        action = Some(Edit::Duplicate(k, i));
                    }
                    let inside = from < now && now < to;
                    if ui
                        .add_enabled(inside, egui::Button::new("Podziel w miejscu głowicy (S)"))
                        .clicked()
                    {
                        action = Some(Edit::Split(k, i, now));
                    }
                    ui.separator();
                    if ui
                        .button("Usuń z osi (Delete)")
                        .on_hover_text("Nagranie zostaje na dysku")
                        .clicked()
                    {
                        action = Some(Edit::Remove(k, i));
                    }
                    if ui.button("Na wierzch").clicked() {
                        action = Some(Edit::Raise(k, i));
                    }
                });
            }
        }
        // The take being recorded.
        if recording && let Some(t) = &self.take {
            let start = status.take_start.load(Relaxed);
            for &track in &t.tracks {
                let rr = row(track - 1).shrink2(Vec2::new(0.0, 3.0));
                let b = Rect::from_x_y_ranges(x(start)..=x(now).max(x(start) + 2.0), rr.y_range());
                painter.rect_filled(b, 3.0, RED.gamma_multiply(0.5));
            }
        }
        // The bar grid, over the blocks: beats faint, bars stronger.
        let px_per_beat = pps * 60.0 / tempo.bpm;
        let bar = tempo.beats_per_bar as u64;
        // Every `step`th beat in view.
        let beats = |step: u64| {
            let n = |px: f32| ((px - x0) as f64 / px_per_beat / step as f64).max(0.0);
            (n(clip.left()) as u64..=n(clip.right().min(rect.right())) as u64)
                .map(move |n| n * step)
        };
        let beat_x = |beat: u64| x0 + (beat as f64 * px_per_beat) as f32;
        if grid.show {
            for beat in beats(tempo.grid_step(px_per_beat, LINE_PX)) {
                let strength = if beat % bar == 0 { 0.25 } else { 0.09 };
                painter.line_segment(
                    [
                        Pos2::new(beat_x(beat), rect.top() + ruler_h),
                        Pos2::new(beat_x(beat), rect.bottom()),
                    ],
                    Stroke::new(1.0, Color32::WHITE.gamma_multiply(strength)),
                );
            }
        }
        // The selected range.
        if let Some(g) = self.tl.range {
            let band = Rect::from_x_y_ranges(
                x(g.from)..=x(g.to),
                row(g.rows.0).top()..=row(g.rows.1).bottom(),
            );
            painter.rect_filled(band, 0.0, Color32::WHITE.gamma_multiply(0.15));
            painter.rect_stroke(
                band,
                0.0,
                Stroke::new(1.0, YELLOW),
                egui::StrokeKind::Inside,
            );
        }
        // Labels: a square at their place; the text shows on hover.
        for (n, l) in self.session.labels.clone().iter().enumerate() {
            let k = l.track.wrapping_sub(1);
            if k >= TRACKS {
                continue;
            }
            let at = match self.tl.label_drag {
                Some((m, f)) if m == n => (l.at as i64 + f).max(0) as u64,
                _ => l.at,
            };
            let (lx, r) = (x(at), row(k));
            painter.line_segment(
                [Pos2::new(lx, r.top()), Pos2::new(lx, r.bottom())],
                Stroke::new(1.0, ORANGE.gamma_multiply(0.7)),
            );
            let sq = Rect::from_center_size(Pos2::new(lx, r.top() + 7.0), Vec2::splat(10.0));
            painter.rect_filled(sq, 2.0, ORANGE);
            painter.rect_stroke(
                sq,
                2.0,
                Stroke::new(1.0, Color32::BLACK),
                egui::StrokeKind::Inside,
            );
            let text = if l.text.trim().is_empty() {
                "(pusta etykieta)".to_string()
            } else {
                l.text.clone()
            };
            let resp = ui
                .interact(
                    sq.expand(3.0),
                    ui.scope_id().with(("label", n)),
                    Sense::click_and_drag(),
                )
                .on_hover_ui(|ui| {
                    ui.label(RichText::new(&text).strong());
                    ui.label(
                        RichText::new(format!(
                            "{}  ·  kliknij, żeby zmienić; przeciągnij, żeby przesunąć",
                            fine_text(l.at as f64 / srf)
                        ))
                        .weak()
                        .small(),
                    );
                });
            if resp.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            if resp.clicked() {
                self.edit_label(Some(n), l.track, l.at);
            }
            if resp.drag_started() {
                self.tl.label_drag = Some((n, 0));
            }
            if resp.dragged()
                && let Some((m, f)) = self.tl.label_drag.as_mut()
                && *m == n
            {
                *f += (resp.drag_delta().x as f64 / pps * srf) as i64;
            }
            if resp.drag_stopped()
                && let Some((m, f)) = self.tl.label_drag.take()
                && let Some(l) = self.session.labels.get_mut(m)
            {
                l.at = (l.at as i64 + f).max(0) as u64;
                self.dirty.get_or_insert_with(Instant::now);
            }
            resp.context_menu(|ui| {
                if ui.button("Edytuj…").clicked() {
                    self.edit_label(Some(n), l.track, l.at);
                }
                if ui.button("Usuń etykietę").clicked() {
                    self.session.labels.remove(n);
                    self.dirty.get_or_insert_with(Instant::now);
                    ui.close();
                }
            });
        }
        // Ruler and track names stay in view while scrolling.
        let top = rect.top().max(clip.top());
        let ruler = Rect::from_x_y_ranges(rect.x_range(), top..=top + ruler_h);
        painter.rect_filled(ruler, 0.0, Color32::from_gray(24));
        let step = tick_step(pps);
        let first = (((clip.left() - x0) as f64 / pps) / step).floor().max(0.0) as u64;
        let last = (((clip.right() - x0) as f64 / pps) / step).ceil() as u64;
        for n in first..=last {
            let s = n as f64 * step;
            let tx = x0 + (s * pps) as f32;
            painter.line_segment(
                [
                    Pos2::new(tx, top + RULER_H - 6.0),
                    Pos2::new(tx, top + RULER_H),
                ],
                Stroke::new(1.0, Color32::GRAY),
            );
            let text = if step < 0.1 {
                fine_text(s)
            } else {
                clock_text(s)
            };
            painter.text(
                Pos2::new(tx + 3.0, top + 2.0),
                egui::Align2::LEFT_TOP,
                text,
                egui::FontId::monospace(11.0),
                Color32::GRAY,
            );
        }
        if grid.show {
            for beat in beats(tempo.grid_step(px_per_beat, NUMBER_PX)) {
                let (bx, y) = (beat_x(beat), top + RULER_H);
                painter.line_segment(
                    [Pos2::new(bx, y), Pos2::new(bx, y + BARS_H)],
                    Stroke::new(1.0, Color32::GRAY),
                );
                let (text, color) = match (beat / bar + 1, beat % bar + 1) {
                    (n, 1) => (n.to_string(), Color32::LIGHT_GRAY),
                    (n, b) => (format!("{n}.{b}"), Color32::GRAY),
                };
                painter.text(
                    Pos2::new(bx + 3.0, y + 1.0),
                    egui::Align2::LEFT_TOP,
                    text,
                    egui::FontId::monospace(10.0),
                    color,
                );
            }
        }
        let left = rect.left().max(clip.left());
        for k in 0..TRACKS {
            let r = row(k);
            let name = Rect::from_x_y_ranges(left..=left + NAME_W - 4.0, r.y_range());
            painter.rect_filled(name, 0.0, Color32::from_gray(28));
            let label = self.track_title(k).unwrap_or_else(|| "–".into());
            // Long names end with "…" inside the name column.
            let mut job = egui::text::LayoutJob::simple_singleline(
                format!("{}  {label}", k + 1),
                egui::FontId::proportional(12.0),
                if self.armed[k] {
                    RED
                } else {
                    Color32::LIGHT_GRAY
                },
            );
            job.wrap = egui::text::TextWrapping::truncate_at_width(name.width() - 10.0);
            let galley = ui.fonts_mut(|f| f.layout_job(job));
            let pos = name.left_center() + Vec2::new(6.0, -galley.size().y / 2.0);
            painter.galley(pos, galley, Color32::LIGHT_GRAY);
            let resp = ui
                .interact(name, ui.scope_id().with(("name", k)), Sense::click())
                .on_hover_text(format!(
                    "{}\nKliknij: wyższy (albo z powrotem niższy) wiersz; prawy przycisk: nazwa, kopia ścieżki",
                    self.track_hover(k)
                ));
            if resp.double_clicked() {
                // The two clicks have toggled the height back.
                self.start_rename(k);
            } else if resp.clicked() {
                self.tl.tall[k] = !self.tl.tall[k];
            }
            resp.context_menu(|ui| self.track_menu(ui, k));
        }
        // Playhead.
        let ph = x(now);
        painter.line_segment(
            [Pos2::new(ph, top), Pos2::new(ph, rect.bottom())],
            Stroke::new(1.5, Color32::WHITE),
        );
        // Background: a click moves there, dragging selects a range.
        if bg.drag_started()
            && let Some(pos) = ui.input(|i| i.pointer.press_origin())
            && let Some(k) = row_at(pos.y)
        {
            self.tl.anchor = Some((k, to_frames(pos.x)));
            self.tl.sel = None;
        }
        if bg.dragged()
            && let Some((k0, f0)) = self.tl.anchor
            && let Some(pos) = bg.interact_pointer_pos()
        {
            let k1 =
                row_at(pos.y.clamp(row(0).top(), row(TRACKS - 1).bottom() - 1.0)).unwrap_or(k0);
            let (f0, f1) = (snap(f0), snap(to_frames(pos.x)));
            self.tl.range = Some(Range {
                rows: (k0.min(k1), k0.max(k1)),
                from: f0.min(f1),
                to: f0.max(f1),
            });
        }
        if bg.drag_stopped() {
            self.tl.anchor = None;
            if let Some(g) = self.tl.range
                && x(g.to) - x(g.from) < 3.0
            {
                self.tl.range = None;
            }
        }
        if bg.clicked()
            && let Some(pos) = bg.interact_pointer_pos()
        {
            self.tl.row = row_at(pos.y);
            self.tl.sel = None;
            self.tl.range = None;
            if pos.x > left + NAME_W {
                self.control.send(Command::Locate(snap(to_frames(pos.x))));
            }
        }
        if bg.secondary_clicked()
            && let Some(pos) = bg.interact_pointer_pos()
            && let Some(k) = row_at(pos.y)
        {
            self.tl.menu = Some((k, to_frames(pos.x)));
        }
        bg.context_menu(|ui| {
            let Some((k, at)) = self.tl.menu else {
                ui.close();
                return;
            };
            if let Some(g) = self.tl.range.filter(|g| g.contains(k, at)) {
                ui.label(
                    RichText::new(format!(
                        "Zaznaczenie {} – {}",
                        fine_text(g.from as f64 / srf),
                        fine_text(g.to as f64 / srf)
                    ))
                    .weak(),
                );
                if ui
                    .button("Przytnij do zaznaczenia")
                    .on_hover_text("Na zaznaczonych ścieżkach zostaje tylko zaznaczony fragment")
                    .clicked()
                {
                    action = Some(Edit::Crop(g));
                }
                if ui.button("Wytnij zaznaczony fragment (Delete)").clicked() {
                    action = Some(Edit::Cut(g));
                }
                if ui.button("Kopiuj (Ctrl+C)").clicked() {
                    self.copy_range(ui.ctx(), g);
                }
                if ui.button("Podziel na granicach").clicked() {
                    action = Some(Edit::SplitAt(g));
                }
                if ui
                    .button("Ustaw jako zakres wstawki")
                    .on_hover_text("Nagrywanie wstawki nagra dokładnie ten fragment")
                    .clicked()
                {
                    self.set_punch(PunchRange {
                        on: true,
                        from: g.from,
                        to: g.to,
                    });
                }
                return;
            }
            if ui.button("Dodaj etykietę tutaj").clicked() {
                self.edit_label(None, k + 1, at);
            }
            if !self.tl.clip.is_empty() {
                if ui.button("Wklej tutaj").clicked() {
                    action = Some(Edit::Paste(Some(k), at));
                }
                ui.separator();
            }
            ui.label(RichText::new(format!("Ścieżka {}: wstaw nagranie", k + 1)).weak());
            let takes: Vec<_> = self.session.track_takes(k).cloned().collect();
            if takes.is_empty() {
                ui.label("brak nagrań tej ścieżki");
            }
            for t in takes.iter().rev() {
                let text = format!(
                    "podejście {}  ·  od {}",
                    t.number,
                    clock_text(t.start as f64 / srf)
                );
                if ui.button(text).clicked() {
                    action = Some(Edit::Insert(k, t.number));
                }
            }
        });
        if let Some(blocks) = copy {
            self.copy_blocks(ui.ctx(), &blocks);
        }
        if let Some(a) = action {
            self.edit_timeline(a);
        }
    }

    /// A block as it looks while being dragged.
    fn dragged(&self, track: usize, index: usize, r: &Region) -> Region {
        let Some(d) = self.tl.drag else {
            return *r;
        };
        let this = (d.track, d.index) == (track, index);
        match d.grip {
            Grip::Move => {
                let take = self.session.lanes[d.track].get(d.index).map(|r| r.take);
                if this || d.whole_take && take == Some(r.take) {
                    // Not before the timeline's start (what shows of it).
                    let start = self.session.span(r, self.view.sample_rate).0;
                    Region {
                        offset: r.offset + d.frames.max(-(start as i64)),
                        ..*r
                    }
                } else {
                    *r
                }
            }
            _ if this => self.trimmed(r, d).unwrap_or(*r),
            _ => *r,
        }
    }

    /// A block with an edge dragged.
    fn trimmed(&self, r: &Region, d: Drag) -> Option<Region> {
        let sr = self.view.sample_rate;
        let (a, b) = self.session.span(r, sr);
        let (a, b) = match d.grip {
            Grip::Start => ((a as i64 + d.frames).clamp(0, b as i64 - 1) as u64, b),
            Grip::End => (a, (b as i64 + d.frames).max(a as i64 + 1) as u64),
            Grip::Move => (a, b),
        };
        self.session.with_edges(r, a, b, sr)
    }

    /// The blocks of a take on all tracks.
    fn take_blocks(&self, take: u32) -> Vec<(usize, usize)> {
        let lanes = &self.session.lanes;
        (0..lanes.len())
            .flat_map(|k| (0..lanes[k].len()).map(move |i| (k, i)))
            .filter(|&(k, i)| lanes[k][i].take == take)
            .collect()
    }

    fn copied(&mut self, ctx: &egui::Context) {
        if self.tl.clip.is_empty() {
            return;
        }
        // Something in the system clipboard, so that Ctrl+V reaches the window.
        ctx.copy_text("recorder: nagranie z osi czasu".into());
        self.message = match self.tl.clip.len() {
            1 => "Skopiowano blok - Ctrl+V wkleja w miejscu głowicy".into(),
            n => format!("Skopiowano bloki ({n}) - Ctrl+V wkleja w miejscu głowicy"),
        };
    }

    fn copy_blocks(&mut self, ctx: &egui::Context, blocks: &[(usize, usize)]) {
        self.tl.clip = self.session.copy_blocks(blocks);
        self.copied(ctx);
    }

    fn copy_range(&mut self, ctx: &egui::Context, g: Range) {
        let sr = self.view.sample_rate;
        self.tl.clip = self.session.copy_range(g.tracks(), g.from, g.to, sr);
        self.copied(ctx);
    }

    /// Keyboard shortcuts of the timeline (`now`: the playhead).
    fn timeline_keys(&mut self, ctx: &egui::Context, now: u64) {
        let (mut copy, mut paste, mut dup, mut delete, mut split, mut escape) =
            (false, false, false, false, false, false);
        let mut label = false;
        for e in ctx.input(|i| i.events.clone()) {
            match e {
                egui::Event::Copy => copy = true,
                egui::Event::Paste(_) => paste = true,
                egui::Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } => match key {
                    egui::Key::C if modifiers.command => copy = true,
                    egui::Key::V if modifiers.command => paste = true,
                    egui::Key::D if modifiers.command => dup = true,
                    egui::Key::S if !modifiers.command => split = true,
                    egui::Key::Delete | egui::Key::Backspace => delete = true,
                    egui::Key::Escape => escape = true,
                    egui::Key::L if !modifiers.command => label = true,
                    _ => {}
                },
                _ => {}
            }
        }
        let (sel, range) = (self.tl.sel, self.tl.range);
        if copy {
            match (range, sel) {
                (Some(g), _) => self.copy_range(ctx, g),
                (None, Some(b)) => self.copy_blocks(ctx, &[b]),
                _ => {}
            }
        }
        if paste && !self.tl.clip.is_empty() {
            self.edit_timeline(Edit::Paste(self.tl.row, now));
        }
        if dup && let Some((k, i)) = sel {
            self.edit_timeline(Edit::Duplicate(k, i));
        }
        if split {
            match (sel, self.tl.row) {
                (Some((k, i)), _) => self.edit_timeline(Edit::Split(k, i, now)),
                (None, Some(k)) => self.edit_timeline(Edit::SplitAt(Range {
                    rows: (k, k),
                    from: now,
                    to: now,
                })),
                _ => {}
            }
        }
        if delete {
            match (range, sel) {
                (Some(g), _) => self.edit_timeline(Edit::Cut(g)),
                (None, Some((k, i))) => self.edit_timeline(Edit::Remove(k, i)),
                _ => {}
            }
        }
        if escape {
            self.tl.sel = None;
            self.tl.range = None;
        }
        if label {
            match self.tl.sel.map(|(k, _)| k).or(self.tl.row) {
                Some(k) => self.edit_label(None, k + 1, now),
                None => self.message = "Kliknij ścieżkę, na której ma być etykieta".into(),
            }
        }
    }

    /// Opens the label editor for label `index` (`None`: a new one at `track`, `at`).
    fn edit_label(&mut self, index: Option<usize>, track: usize, at: u64) {
        let text = index
            .and_then(|n| self.session.labels.get(n))
            .map(|l| l.text.clone())
            .unwrap_or_default();
        self.tl.label_edit = Some(LabelEdit {
            index,
            track,
            at,
            text,
            focus: true,
        });
    }

    /// The label editor, when open.
    fn label_dialog(&mut self, ctx: &egui::Context) {
        let Some(e) = self.tl.label_edit.as_mut() else {
            return;
        };
        let srf = self.view.sample_rate as f64;
        let (mut save, mut delete, mut cancel) = (false, false, false);
        let modal = egui::Modal::new(egui::Id::unique("label-editor")).show(ctx, |ui| {
            ui.set_width(400.0);
            let what = if e.index.is_some() {
                "Etykieta"
            } else {
                "Nowa etykieta"
            };
            ui.heading(what);
            ui.label(
                RichText::new(format!(
                    "ścieżka {}  ·  {}",
                    e.track,
                    fine_text(e.at as f64 / srf)
                ))
                .weak(),
            );
            ui.add_space(6.0);
            let r = ui.add(
                egui::TextEdit::multiline(&mut e.text)
                    .desired_rows(3)
                    .desired_width(f32::INFINITY)
                    .hint_text("np. „wejście wokalu”, „do poprawki: fałsz w refrenie”"),
            );
            if std::mem::take(&mut e.focus) {
                r.request_focus();
            }
            if ui.input(|i| i.key_pressed(egui::Key::Enter) && i.modifiers.command) {
                save = true;
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui
                    .button(RichText::new("Zapisz").strong())
                    .on_hover_text("Ctrl+Enter")
                    .clicked()
                {
                    save = true;
                }
                if e.index.is_some() && ui.button("Usuń").clicked() {
                    delete = true;
                }
                if ui.button("Anuluj").clicked() {
                    cancel = true;
                }
            });
        });
        if modal.should_close() {
            cancel = true;
        }
        if !(save || delete || cancel) {
            return;
        }
        let Some(e) = self.tl.label_edit.take() else {
            return;
        };
        let labels = &mut self.session.labels;
        match (e.index, save, delete) {
            (Some(n), _, true) => {
                if n < labels.len() {
                    labels.remove(n);
                }
            }
            (Some(n), true, _) => {
                if let Some(l) = labels.get_mut(n) {
                    l.text = e.text;
                }
            }
            (None, true, _) if !e.text.trim().is_empty() => labels.push(Label {
                track: e.track,
                at: e.at,
                text: e.text,
            }),
            _ => return,
        }
        self.dirty.get_or_insert_with(Instant::now);
    }

    /// Applies a change of the timeline.
    fn edit_timeline(&mut self, edit: Edit) {
        if self.take.is_some() {
            self.message = "Oś czasu zmienia się po zatrzymaniu nagrywania".into();
            return;
        }
        let sr = self.view.sample_rate;
        match edit {
            Edit::Move(d) => self.move_blocks(d),
            Edit::Trim(d) => {
                let lane = &self.session.lanes[d.track];
                if let Some(r) = lane.get(d.index).and_then(|r| self.trimmed(r, d)) {
                    self.session.lanes[d.track][d.index] = r;
                }
            }
            Edit::Remove(k, i) => {
                if i < self.session.lanes[k].len() {
                    self.session.lanes[k].remove(i);
                }
                self.tl.sel = None;
            }
            Edit::Raise(k, i) => {
                let lane = &mut self.session.lanes[k];
                if i < lane.len() {
                    let r = lane.remove(i);
                    lane.push(r);
                    self.tl.sel = Some((k, lane.len() - 1));
                }
            }
            Edit::Insert(k, number) => {
                if let Some(t) = self.session.take_of(k, number) {
                    let r = Region {
                        take: number,
                        offset: t.start as i64,
                        trim: t.punch.as_ref().map(|p| {
                            (p.from.saturating_sub(t.start), p.to.saturating_sub(t.start))
                        }),
                        source: None,
                    };
                    self.session.add_region(k, r);
                }
            }
            Edit::Duplicate(k, i) => {
                self.tl.sel = self.session.duplicate(k, i, sr).map(|j| (k, j));
            }
            Edit::Paste(track, at) => {
                let placed = self.session.paste(&self.tl.clip, track, at, sr);
                self.tl.sel = placed.last().copied();
            }
            Edit::Split(k, i, at) => {
                if self.session.split_block(k, i, at, sr) {
                    self.tl.sel = Some((k, i + 1));
                } else {
                    self.message = "Głowica musi stać wewnątrz bloku".into();
                    return;
                }
            }
            Edit::SplitAt(g) => {
                self.session.split_at(g.tracks(), g.from, sr);
                if g.to > g.from {
                    self.session.split_at(g.tracks(), g.to, sr);
                }
                self.tl.sel = None;
            }
            Edit::Cut(g) => {
                self.session.cut(g.tracks(), g.from, g.to, sr);
                self.tl.sel = None;
                self.tl.range = None;
            }
            Edit::Crop(g) => {
                self.session.crop(g.tracks(), g.from, g.to, sr);
                self.tl.sel = None;
            }
        }
        self.clips_dirty = true;
        self.relocate = true;
        self.dirty.get_or_insert_with(Instant::now);
    }

    fn move_blocks(&mut self, d: Drag) {
        let Some(take) = self.session.lanes[d.track].get(d.index).map(|r| r.take) else {
            return;
        };
        let blocks = if d.whole_take {
            self.take_blocks(take)
        } else {
            vec![(d.track, d.index)]
        };
        let sr = self.view.sample_rate;
        self.session.move_blocks(&blocks, d.frames, sr);
    }
}

/// Draws a block with its waveform (`peaks` of the whole recording).
#[allow(clippy::too_many_arguments)]
fn paint_block(
    painter: &egui::Painter,
    block: Rect,
    clip: Rect,
    r: &Region,
    peaks: Option<&Vec<f32>>,
    pps: f64,
    srf: f64,
    x0: f32,
) {
    let color = take_color(r.take);
    painter.rect_filled(block, 3.0, color);
    if let Some(peaks) = peaks {
        let wave = color.gamma_multiply(2.2);
        let mid = block.center().y;
        let half = block.height() / 2.0 - 3.0;
        let frames_per_px = srf / pps;
        let left = block.left().max(clip.left()).floor() as i32;
        let right = block.right().min(clip.right()).ceil() as i32;
        for px in left..right {
            let t0 = ((px as f32 - x0) as f64 / pps * srf).max(0.0);
            let f0 = t0 - r.offset as f64;
            if f0 < 0.0 {
                continue;
            }
            let a = f0 as usize / PEAK_STEP;
            let b = ((f0 + frames_per_px) as usize / PEAK_STEP).max(a + 1);
            let peak = peaks
                .get(a..b.min(peaks.len()))
                .map_or(0.0, |s| s.iter().fold(0.0f32, |m, &v| m.max(v)));
            if peak > 0.0 {
                let h = (peak.min(1.0) * half).max(0.5);
                painter.line_segment(
                    [Pos2::new(px as f32, mid - h), Pos2::new(px as f32, mid + h)],
                    Stroke::new(1.0, wave),
                );
            }
        }
    }
    painter.rect_stroke(
        block,
        3.0,
        Stroke::new(1.0, Color32::from_gray(160)),
        egui::StrokeKind::Inside,
    );
    let label = match r.source {
        Some(s) => format!("{} · ze ścieżki {s}", r.take),
        None => format!("{}", r.take),
    };
    painter.text(
        block.left_top() + Vec2::new(4.0, 2.0),
        egui::Align2::LEFT_TOP,
        label,
        egui::FontId::proportional(11.0),
        Color32::WHITE,
    );
}
