//! The timeline view: a row per track with its recordings as blocks, which can be moved
//! (a rough edit before mixing).

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::mpsc;

use eframe::egui::{self, Color32, Pos2, Rect, RichText, Sense, Stroke, Vec2};
use engine::{Command, TRACKS};

use super::{Gui, RED, clock_text};
use crate::session::Region;

const ROW_H: f32 = 44.0;
const NAME_W: f32 = 120.0;
const RULER_H: f32 = 22.0;
/// Samples per peak of the drawn waveforms.
const PEAK_STEP: usize = 256;

/// Waveform overviews of the recordings, read in the background.
pub(super) struct Peaks {
    /// Per (take, track): `None` while being read (or unreadable).
    map: HashMap<(u32, usize), Option<Arc<Vec<f32>>>>,
    tx: mpsc::Sender<((u32, usize), Vec<f32>)>,
    rx: mpsc::Receiver<((u32, usize), Vec<f32>)>,
}

impl Peaks {
    pub fn new() -> Peaks {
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

/// A block being dragged: by how many frames, and whether its whole take moves.
#[derive(Clone, Copy)]
pub(super) struct Drag {
    track: usize,
    index: usize,
    whole_take: bool,
    frames: i64,
}

/// Colour of a take's blocks.
fn take_color(take: u32) -> Color32 {
    let hue = (take as f32 * 0.618_034).fract();
    egui::ecolor::Hsva::new(hue, 0.45, 0.45, 1.0).into()
}

/// A tick spacing (seconds) at least 70 px apart.
fn tick_step(px_per_s: f64) -> f64 {
    [
        0.5, 1.0, 2.0, 5.0, 10.0, 15.0, 30.0, 60.0, 120.0, 300.0, 600.0,
    ]
    .into_iter()
    .find(|s| s * px_per_s >= 70.0)
    .unwrap_or(1200.0)
}

impl Gui<'_> {
    pub(super) fn timeline(&mut self, ui: &mut egui::Ui) {
        let sr = self.view.sample_rate;
        let srf = sr as f64;
        let status = self.control.status.clone();
        let now = status.timeline.load(Relaxed);
        let recording = self.recording();
        let total_s = (self.session.length(sr) as f64 / srf * 1.2)
            .max(now as f64 / srf + 5.0)
            .max(30.0);
        ui.horizontal(|ui| {
            ui.add(
                egui::Slider::new(&mut self.tl_zoom, 1.0..=64.0)
                    .logarithmic(true)
                    .show_value(false)
                    .text("powiększenie"),
            );
            ui.label(
                RichText::new(
                    "Przeciągnij blok, żeby go przesunąć (z Shift całe podejście) · \
                     Ctrl+C / Ctrl+V: kopiuj i wklej w miejscu głowicy, na klikniętą \
                     ścieżkę · Ctrl+D: powiel · prawy przycisk: menu",
                )
                .weak(),
            );
        });
        if !ui.ctx().egui_wants_keyboard_input() {
            self.timeline_keys(ui.ctx(), now);
        }
        let zoom = ui.input(|i| i.zoom_delta());
        if zoom != 1.0 {
            self.tl_zoom = (self.tl_zoom * zoom).clamp(1.0, 64.0);
        }
        ui.separator();
        egui::ScrollArea::both().auto_shrink(false).show(ui, |ui| {
            let fit = ((ui.available_width() - NAME_W).max(200.0) as f64) / total_s;
            let pps = fit * self.tl_zoom as f64;
            let size = Vec2::new(
                NAME_W + (total_s * pps) as f32,
                RULER_H + ROW_H * TRACKS as f32,
            );
            let (rect, bg) = ui.allocate_exact_size(size, Sense::click());
            let clip = ui.clip_rect();
            let painter = ui.painter_at(rect);
            let x0 = rect.left() + NAME_W;
            let x = |f: u64| x0 + (f as f64 / srf * pps) as f32;
            let to_frames = |px: f32| (((px - x0) as f64 / pps) * srf).max(0.0) as u64;
            let row = |k: usize| {
                Rect::from_min_size(
                    Pos2::new(rect.left(), rect.top() + RULER_H + ROW_H * k as f32),
                    Vec2::new(rect.width(), ROW_H),
                )
            };
            // Rows and the punch-in range.
            for k in 0..TRACKS {
                if k % 2 == 1 {
                    painter.rect_filled(row(k), 0.0, Color32::from_gray(32));
                }
            }
            let p = self.session.punch;
            if p.from < p.to {
                let band = Rect::from_x_y_ranges(
                    x(p.from)..=x(p.to),
                    rect.top() + RULER_H..=rect.bottom(),
                );
                let c = if p.on { RED } else { Color32::GRAY };
                painter.rect_filled(band, 0.0, c.gamma_multiply(0.12));
            }
            // Blocks, bottom first (later ones cover earlier ones).
            let playable = self.playable();
            let mut action = None;
            let mut copy = None;
            for k in 0..TRACKS {
                let lane = self.session.lanes[k].clone();
                for (i, r) in lane.iter().enumerate() {
                    let mut r = *r;
                    if let Some(d) = self.drag
                        && (d.track == k && d.index == i
                            || d.whole_take && self.session.lanes[d.track][d.index].take == r.take)
                    {
                        r.offset = (r.offset as i64 + d.frames).max(0) as u64;
                    }
                    let (from, to) = self.session.span(&r, sr);
                    let rr = row(k).shrink2(Vec2::new(0.0, 3.0));
                    let block =
                        Rect::from_x_y_ranges(x(from)..=x(to).max(x(from) + 2.0), rr.y_range());
                    let peaks = (r.take <= playable)
                        .then(|| self.peaks.get(self.dir, r.take, r.file_track(k)))
                        .flatten();
                    paint_block(&painter, block, clip, &r, peaks.as_deref(), pps, srf, x0);
                    if self.tl_sel == Some((k, i)) {
                        let yellow = Color32::from_rgb(250, 210, 60);
                        painter.rect_stroke(
                            block,
                            3.0,
                            Stroke::new(2.0, yellow),
                            egui::StrokeKind::Inside,
                        );
                    }
                    let resp = ui
                        .interact(
                            block,
                            ui.scope_id().with(("block", k, i)),
                            Sense::click_and_drag(),
                        )
                        .on_hover_text(format!(
                            "podejście {}  ·  {} – {}",
                            r.take,
                            clock_text(from as f64 / srf),
                            clock_text(to as f64 / srf)
                        ));
                    if resp.clicked() || resp.drag_started() || resp.secondary_clicked() {
                        self.tl_sel = Some((k, i));
                        self.tl_row = Some(k);
                    }
                    if resp.drag_started() && !recording {
                        self.drag = Some(Drag {
                            track: k,
                            index: i,
                            whole_take: ui.input(|i| i.modifiers.shift),
                            frames: 0,
                        });
                    }
                    if resp.dragged()
                        && let Some(d) = self.drag.as_mut()
                        && d.track == k
                        && d.index == i
                    {
                        d.frames += (resp.drag_delta().x as f64 / pps * srf) as i64;
                    }
                    if resp.drag_stopped()
                        && let Some(d) = self.drag.take()
                    {
                        action = Some(Edit::Move(d));
                    }
                    resp.context_menu(|ui| {
                        ui.label(RichText::new(format!("Podejście {}", r.take)).weak());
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
                    let b =
                        Rect::from_x_y_ranges(x(start)..=x(now).max(x(start) + 2.0), rr.y_range());
                    painter.rect_filled(b, 3.0, RED.gamma_multiply(0.5));
                }
            }
            // Ruler and track names stay in view while scrolling.
            let top = rect.top().max(clip.top());
            let ruler = Rect::from_x_y_ranges(rect.x_range(), top..=top + RULER_H);
            painter.rect_filled(ruler, 0.0, Color32::from_gray(24));
            let step = tick_step(pps);
            let mut s = 0.0;
            while s <= total_s {
                let tx = x0 + (s * pps) as f32;
                painter.line_segment(
                    [
                        Pos2::new(tx, top + RULER_H - 6.0),
                        Pos2::new(tx, top + RULER_H),
                    ],
                    Stroke::new(1.0, Color32::GRAY),
                );
                painter.text(
                    Pos2::new(tx + 3.0, top + 2.0),
                    egui::Align2::LEFT_TOP,
                    clock_text(s),
                    egui::FontId::monospace(11.0),
                    Color32::GRAY,
                );
                s += step;
            }
            let left = rect.left().max(clip.left());
            for k in 0..TRACKS {
                let r = row(k);
                let name = Rect::from_x_y_ranges(left..=left + NAME_W - 4.0, r.y_range());
                painter.rect_filled(name, 0.0, Color32::from_gray(28));
                let label = self.track_label(k).unwrap_or_else(|| "–".into());
                painter.text(
                    name.left_center() + Vec2::new(6.0, 0.0),
                    egui::Align2::LEFT_CENTER,
                    format!("{}  {label}", k + 1),
                    egui::FontId::proportional(12.0),
                    if self.armed[k] {
                        RED
                    } else {
                        Color32::LIGHT_GRAY
                    },
                );
            }
            // Playhead.
            let ph = x(now);
            painter.line_segment(
                [Pos2::new(ph, top), Pos2::new(ph, rect.bottom())],
                Stroke::new(1.5, Color32::WHITE),
            );
            // Background: a click moves there; the right button offers this track's takes.
            if bg.secondary_clicked()
                && let Some(pos) = bg.interact_pointer_pos()
            {
                self.tl_menu = Some((
                    ((pos.y - rect.top() - RULER_H) / ROW_H).floor().max(0.0) as usize,
                    to_frames(pos.x),
                ));
            }
            if bg.clicked()
                && let Some(pos) = bg.interact_pointer_pos()
            {
                let k = ((pos.y - rect.top() - RULER_H) / ROW_H).floor();
                self.tl_row = (k >= 0.0 && (k as usize) < TRACKS).then_some(k as usize);
                self.tl_sel = None;
                if pos.x > left + NAME_W {
                    self.control.send(Command::Locate(to_frames(pos.x)));
                }
            }
            bg.context_menu(|ui| {
                let Some((k, _)) = self.tl_menu.filter(|(k, _)| *k < TRACKS) else {
                    ui.close();
                    return;
                };
                if !self.tl_clip.is_empty() {
                    let at = self.tl_menu.map_or(0, |(_, f)| f);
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
        });
    }

    /// The blocks of a take on all tracks.
    fn take_blocks(&self, take: u32) -> Vec<(usize, usize)> {
        let lanes = &self.session.lanes;
        (0..lanes.len())
            .flat_map(|k| (0..lanes[k].len()).map(move |i| (k, i)))
            .filter(|&(k, i)| lanes[k][i].take == take)
            .collect()
    }

    fn copy_blocks(&mut self, ctx: &egui::Context, blocks: &[(usize, usize)]) {
        self.tl_clip = self.session.copy_blocks(blocks);
        if !self.tl_clip.is_empty() {
            // Something in the system clipboard, so that Ctrl+V reaches the window.
            ctx.copy_text("recorder: nagranie z osi czasu".into());
            self.message = match self.tl_clip.len() {
                1 => "Skopiowano blok - Ctrl+V wkleja w miejscu głowicy".into(),
                n => format!("Skopiowano bloki ({n}) - Ctrl+V wkleja w miejscu głowicy"),
            };
        }
    }

    /// Keyboard shortcuts of the timeline (`now`: the playhead).
    fn timeline_keys(&mut self, ctx: &egui::Context, now: u64) {
        let (mut copy, mut paste, mut dup, mut delete) = (false, false, false, false);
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
                    egui::Key::Delete | egui::Key::Backspace => delete = true,
                    _ => {}
                },
                _ => {}
            }
        }
        let sel = self.tl_sel;
        if copy && let Some(b) = sel {
            self.copy_blocks(ctx, &[b]);
        }
        if paste && !self.tl_clip.is_empty() {
            self.edit_timeline(Edit::Paste(self.tl_row, now));
        }
        if dup && let Some((k, i)) = sel {
            self.edit_timeline(Edit::Duplicate(k, i));
        }
        if delete && let Some((k, i)) = sel {
            self.edit_timeline(Edit::Remove(k, i));
        }
    }

    /// Applies a change of the timeline.
    fn edit_timeline(&mut self, edit: Edit) {
        if self.take.is_some() {
            self.message = "Oś czasu zmienia się po zatrzymaniu nagrywania".into();
            return;
        }
        let lanes = &mut self.session.lanes;
        match edit {
            Edit::Move(d) => {
                let Some(take) = lanes
                    .get(d.track)
                    .and_then(|l| l.get(d.index))
                    .map(|r| r.take)
                else {
                    return;
                };
                let moves = |t: usize, i: usize, r: &Region| {
                    (t == d.track && i == d.index) || (d.whole_take && r.take == take)
                };
                // Blocks moved together keep their distance, also at the start.
                let lowest = lanes
                    .iter()
                    .enumerate()
                    .flat_map(|(t, l)| l.iter().enumerate().map(move |(i, r)| (t, i, r)))
                    .filter(|(t, i, r)| moves(*t, *i, r))
                    .map(|(_, _, r)| r.offset)
                    .min()
                    .unwrap_or(0);
                let shift = d.frames.max(-(lowest as i64));
                for (t, lane) in lanes.iter_mut().enumerate() {
                    for (i, r) in lane.iter_mut().enumerate() {
                        if moves(t, i, r) {
                            r.offset = (r.offset as i64 + shift) as u64;
                        }
                    }
                }
            }
            Edit::Remove(k, i) => {
                if i < lanes[k].len() {
                    lanes[k].remove(i);
                }
                self.tl_sel = None;
            }
            Edit::Raise(k, i) => {
                if i < lanes[k].len() {
                    let r = lanes[k].remove(i);
                    lanes[k].push(r);
                    self.tl_sel = Some((k, lanes[k].len() - 1));
                }
            }
            Edit::Duplicate(k, i) => {
                let sr = self.view.sample_rate;
                self.tl_sel = self.session.duplicate(k, i, sr).map(|j| (k, j));
            }
            Edit::Paste(track, at) => {
                let sr = self.view.sample_rate;
                let placed = self.session.paste(&self.tl_clip, track, at, sr);
                self.tl_sel = placed.last().copied();
            }
            Edit::Insert(k, number) => {
                if let Some(t) = self.session.take_of(k, number) {
                    let r = Region {
                        take: number,
                        offset: t.start,
                        trim: t.punch.as_ref().map(|p| {
                            (p.from.saturating_sub(t.start), p.to.saturating_sub(t.start))
                        }),
                        source: None,
                    };
                    self.session.add_region(k, r);
                }
            }
        }
        self.clips_dirty = true;
        self.relocate = true;
        self.dirty.get_or_insert_with(Instant::now);
    }
}

use std::time::Instant;

/// A change of the timeline made in the view.
enum Edit {
    Move(Drag),
    Remove(usize, usize),
    Raise(usize, usize),
    Insert(usize, u32),
    /// A copy of a block right after it.
    Duplicate(usize, usize),
    /// The copied blocks at a position, on a track (a single block) or their own.
    Paste(Option<usize>, u64),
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
    let label = match r.trim {
        Some(_) => format!("{} wstawka", r.take),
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
