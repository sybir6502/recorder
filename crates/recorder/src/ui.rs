//! Terminal interface: track list with sources, arming and meters; transport keys.

use std::io::{Write, stdout};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::style::{Color, Print, ResetColor, SetForegroundColor};
use crossterm::terminal::{self, ClearType};
use crossterm::{cursor, execute, queue};
use engine::{Command, Control, TRACKS};

use crate::NetView;
use crate::session::{Session, Take};

pub struct View {
    pub dir: PathBuf,
    pub sample_rate: u32,
    pub created: bool,
    /// Source of each track, if any.
    pub labels: [Option<String>; TRACKS],
    pub nets: Vec<NetView>,
    pub connections: Vec<String>,
    pub rt_error: Option<String>,
}

const METER: usize = 24;
const FLOOR_DB: f32 = -60.0;

struct Pending {
    number: u32,
    tracks: Vec<usize>,
    asked: Instant,
    /// The engine confirmed the start.
    started: bool,
}

struct State {
    selected: usize,
    armed: [bool; TRACKS],
    levels: [f32; TRACKS],
    /// Take asked for or being recorded.
    take: Option<Pending>,
    message: String,
}

/// Runs until the user quits. `latency(i)` is the capture latency of local input `i`.
pub fn run(
    view: &View,
    control: &mut Control,
    session: &mut Session,
    dir: &Path,
    latency: &dyn Fn(usize) -> u32,
) -> Result<()> {
    let mut out = stdout();
    terminal::enable_raw_mode()?;
    execute!(out, terminal::EnterAlternateScreen, cursor::Hide)?;
    let result = run_loop(view, control, session, dir, latency);
    let _ = execute!(out, cursor::Show, terminal::LeaveAlternateScreen);
    let _ = terminal::disable_raw_mode();
    result
}

fn run_loop(
    view: &View,
    control: &mut Control,
    session: &mut Session,
    dir: &Path,
    latency: &dyn Fn(usize) -> u32,
) -> Result<()> {
    let mut st = State {
        selected: 0,
        armed: [false; TRACKS],
        levels: [0.0; TRACKS],
        take: None,
        message: if view.created {
            format!(
                "Nowa sesja: ustawienia w {}",
                dir.join(crate::session::FILE).display()
            )
        } else {
            String::new()
        },
    };
    let mut last_latency = Instant::now() - Duration::from_secs(10);
    let mut quitting = false;
    loop {
        if last_latency.elapsed() >= Duration::from_secs(1) {
            last_latency = Instant::now();
            for i in 0..session.local.len() {
                control.send(Command::Latency {
                    input: i,
                    frames: latency(i),
                });
            }
        }
        let recording = control.status.recording.load(Relaxed);
        if let Some(t) = st.take.as_mut()
            && recording
            && control.status.take.load(Relaxed) == t.number
        {
            t.started = true;
        }
        match &st.take {
            Some(t) if t.started && !recording => {
                // The take ended: remember it in the session.
                let seconds =
                    control.status.position.load(Relaxed) as f64 / view.sample_rate as f64;
                let number = t.number;
                session.takes.push(Take {
                    number,
                    seconds,
                    tracks: t.tracks.clone(),
                });
                st.take = None;
                st.message = match session.save(dir) {
                    Ok(()) => format!("Podejście {number} zapisane ({seconds:.1} s)"),
                    Err(e) => format!("Błąd zapisu sesji: {e}"),
                };
            }
            // The engine did not start it (the last take was still finishing).
            Some(t) if !t.started && t.asked.elapsed() > Duration::from_millis(500) => {
                st.take = None;
                st.message = "Nagrywanie nie ruszyło - spróbuj jeszcze raz".into();
            }
            _ => {}
        }
        if quitting && st.take.is_none() {
            return Ok(());
        }
        for (k, level) in st.levels.iter_mut().enumerate() {
            *level = control.status.take_peak(k).max(*level * 0.8);
        }
        draw(view, control, session, &st)?;
        if !event::poll(Duration::from_millis(50))? {
            continue;
        }
        let Event::Key(KeyEvent {
            code,
            modifiers,
            kind: KeyEventKind::Press,
            ..
        }) = event::read()?
        else {
            continue;
        };
        let ctrl_c = modifiers.contains(KeyModifiers::CONTROL) && code == KeyCode::Char('c');
        match code {
            _ if ctrl_c => quitting = stop_for_quit(control, &st),
            KeyCode::Char('q') | KeyCode::Esc => quitting = stop_for_quit(control, &st),
            KeyCode::Up => st.selected = st.selected.saturating_sub(1),
            KeyCode::Down => st.selected = (st.selected + 1).min(TRACKS - 1),
            KeyCode::Char('a') | KeyCode::Enter => {
                let track = st.selected;
                toggle_arm(view, control, &mut st, track);
            }
            KeyCode::Char(c @ '0'..='9') => {
                let track = if c == '0' {
                    9
                } else {
                    c as usize - '1' as usize
                };
                st.selected = track;
                toggle_arm(view, control, &mut st, track);
            }
            KeyCode::Char('r') | KeyCode::Char(' ') => {
                if recording || st.take.is_some() {
                    control.send(Command::Stop);
                } else if st.armed.iter().any(|&a| a) {
                    control.send(Command::Record);
                    let number = control.status.take.load(Relaxed) + 1;
                    let tracks = (0..TRACKS)
                        .filter(|&k| st.armed[k])
                        .map(|k| k + 1)
                        .collect();
                    st.take = Some(Pending {
                        number,
                        tracks,
                        asked: Instant::now(),
                        started: false,
                    });
                    st.message.clear();
                } else {
                    st.message = "Najpierw uzbrój ścieżkę (a albo 1-9, 0)".into();
                }
            }
            _ => {}
        }
    }
}

fn stop_for_quit(control: &mut Control, st: &State) -> bool {
    if st.take.is_some() {
        control.send(Command::Stop);
    }
    true
}

fn toggle_arm(view: &View, control: &mut Control, st: &mut State, track: usize) {
    if view.labels[track].is_none() {
        st.message = format!("Ścieżka {} nie ma źródła (session.json)", track + 1);
        return;
    }
    if st.take.is_some() {
        st.message = "Uzbrajanie zmienia się po zatrzymaniu nagrywania".into();
        return;
    }
    st.armed[track] = !st.armed[track];
    control.send(Command::Arm {
        track,
        armed: st.armed[track],
    });
}

fn draw(view: &View, control: &Control, session: &Session, st: &State) -> Result<()> {
    let mut o = stdout();
    queue!(o, cursor::MoveTo(0, 0), terminal::Clear(ClearType::All))?;
    let s = &control.status;
    let line = |o: &mut std::io::Stdout, text: &str| -> Result<()> {
        queue!(o, Print(text), Print("\r\n"))?;
        Ok(())
    };
    line(
        &mut o,
        &format!(
            "recorder - sesja {}  ({} Hz, podejść: {})",
            view.dir.display(),
            view.sample_rate,
            session.takes.len()
        ),
    )?;
    if s.recording.load(Relaxed) {
        let secs = s.position.load(Relaxed) as f64 / view.sample_rate as f64;
        queue!(o, SetForegroundColor(Color::Red))?;
        line(
            &mut o,
            &format!(
                "● NAGRYWANIE  podejście {}  {:02}:{:04.1}",
                s.take.load(Relaxed),
                (secs / 60.0) as u32,
                secs % 60.0
            ),
        )?;
        queue!(o, ResetColor)?;
    } else {
        line(&mut o, "■ stop")?;
    }
    line(&mut o, "")?;
    for k in 0..TRACKS {
        let mark = if k == st.selected { '>' } else { ' ' };
        let arm = match (&view.labels[k], st.armed[k]) {
            (None, _) => "   ",
            (Some(_), true) => "[R]",
            (Some(_), false) => "[ ]",
        };
        let label = view.labels[k].as_deref().unwrap_or("-");
        queue!(o, Print(format!("{mark}{:>3} {arm} {label:<22} ", k + 1)))?;
        if view.labels[k].is_some() {
            let db = 20.0 * st.levels[k].max(1e-9).log10();
            let filled = (((db - FLOOR_DB) / -FLOOR_DB).clamp(0.0, 1.0) * METER as f32) as usize;
            let color = if db > -1.0 {
                Color::Red
            } else if db > -12.0 {
                Color::Yellow
            } else {
                Color::Green
            };
            queue!(
                o,
                SetForegroundColor(color),
                Print("█".repeat(filled)),
                ResetColor,
                Print("·".repeat(METER - filled)),
            )?;
            if db > FLOOR_DB {
                queue!(o, Print(format!(" {db:5.1} dB")))?;
            }
        }
        line(&mut o, "")?;
    }
    line(&mut o, "")?;
    for n in &view.nets {
        let r = n.stats.snapshot();
        let text = if r.stream == 0 {
            format!("sieć :{}  czekam na strumień", n.port)
        } else {
            let ms = |f: i64| f as f64 * 1000.0 / view.sample_rate as f64;
            format!(
                "sieć :{}  bufor {:.1} ms (cel {:.1}), zgubione {}, ukryte {} ramek",
                n.port,
                ms(r.fill),
                ms(r.target),
                r.lost,
                r.concealed_frames
            )
        };
        line(&mut o, &text)?;
    }
    let dropped = s.dropped.load(Relaxed);
    let errors = s.write_errors.load(Relaxed);
    if dropped + errors > 0 {
        queue!(o, SetForegroundColor(Color::Red))?;
        line(
            &mut o,
            &format!("! dysk nie nadąża: utracone ramki {dropped}, błędy zapisu {errors}"),
        )?;
        queue!(o, ResetColor)?;
    }
    if let Some(e) = &view.rt_error {
        line(
            &mut o,
            &format!(
                "uwaga: wątki sieciowe bez priorytetu czasu rzeczywistego ({e}); naprawa: \
                 sudo usermod -aG pipewire $USER i ponowne zalogowanie"
            ),
        )?;
    }
    for c in view.connections.iter().filter(|c| c.starts_with('!')) {
        line(&mut o, c)?;
    }
    line(&mut o, "")?;
    line(
        &mut o,
        "↑↓ wybór  a/Enter uzbrój  1-9,0 uzbrój ścieżkę  r/spacja nagrywanie/stop  q wyjście",
    )?;
    if !st.message.is_empty() {
        line(&mut o, &st.message)?;
    }
    o.flush()?;
    Ok(())
}
