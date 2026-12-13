//! Projects (session directories): the last and recent ones remembered in the user's
//! configuration, the form that creates or opens one, and restarting the program with
//! another project.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use eframe::egui::{self, RichText};
use serde::{Deserialize, Serialize};

use crate::session::FILE;

/// Most projects listed as recent.
const RECENT: usize = 8;

/// What the program remembers between runs (`~/.config/recorder/config.json`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Config {
    /// The project opened last.
    #[serde(default)]
    pub last: Option<PathBuf>,
    /// Recently opened projects, latest first.
    #[serde(default)]
    pub recent: Vec<PathBuf>,
}

impl Config {
    fn path() -> Option<PathBuf> {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| home().map(|h| h.join(".config")))?;
        Some(base.join("recorder").join("config.json"))
    }

    /// The saved configuration; empty when there is none (or it cannot be read).
    pub fn load() -> Config {
        Config::path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> Result<()> {
        let path = Config::path().ok_or_else(|| anyhow!("brak katalogu domowego"))?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("{dir:?}"))?;
        }
        let text = serde_json::to_string_pretty(self)?;
        std::fs::write(&path, text).with_context(|| format!("{path:?}"))
    }

    /// Notes `dir` as the project opened last.
    pub fn remember(&mut self, dir: &Path) {
        let dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        self.recent.retain(|p| *p != dir);
        self.recent.insert(0, dir.clone());
        self.recent.truncate(RECENT);
        self.last = Some(dir);
    }

    /// The last project, if it is still there.
    pub fn last_project(&self) -> Option<PathBuf> {
        self.last.clone().filter(|p| is_project(p))
    }

    /// Recent projects that are still there.
    pub fn recent_projects(&self) -> impl Iterator<Item = &PathBuf> {
        self.recent.iter().filter(|p| is_project(p))
    }
}

/// Whether `dir` holds a recorder project.
pub fn is_project(dir: &Path) -> bool {
    dir.join(FILE).is_file()
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

/// A project's name for showing: its directory's name.
pub fn project_name(dir: &Path) -> String {
    dir.file_name()
        .unwrap_or(dir.as_os_str())
        .to_string_lossy()
        .into_owned()
}

/// Where a new project of `name` goes in `parent`, or why it cannot.
pub fn new_project_dir(parent: &Path, name: &str) -> Result<PathBuf, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("Podaj nazwę projektu".into());
    }
    if name.contains('/') || name == "." || name == ".." {
        return Err("Nazwa nie może zawierać „/”".into());
    }
    if !parent.is_absolute() {
        return Err("Miejsce musi być pełną ścieżką (np. /home/…)".into());
    }
    let dir = parent.join(name);
    if is_project(&dir) {
        return Err("Taki projekt już istnieje - otwórz go".into());
    }
    if dir.exists() {
        let empty = std::fs::read_dir(&dir).is_ok_and(|mut d| d.next().is_none());
        if !dir.is_dir() || !empty {
            return Err("W tym miejscu jest już coś o tej nazwie".into());
        }
    }
    Ok(dir)
}

/// The user's choice in the project form.
pub enum Choice {
    /// Create a new project in this (not yet existing or empty) directory.
    Create(PathBuf),
    Open(PathBuf),
}

/// The form for a new project, with opening an existing one.
pub struct Form {
    name: String,
    parent: String,
    focus: bool,
    error: Option<String>,
}

impl Form {
    pub fn new() -> Form {
        let parent = home()
            .map(|h| h.join("Nagrania"))
            .unwrap_or_else(|| PathBuf::from("/"));
        let name = (1..)
            .map(|n| format!("projekt-{n}"))
            .find(|n| !parent.join(n).exists())
            .unwrap_or_default();
        Form {
            name,
            parent: parent.display().to_string(),
            focus: true,
            error: None,
        }
    }

    /// Draws the form; returns what the user chose.
    pub fn ui(
        &mut self,
        ui: &mut egui::Ui,
        config: &Config,
        current: Option<&Path>,
    ) -> Option<Choice> {
        let mut choice = None;
        ui.heading("Nowy projekt");
        ui.label(
            RichText::new("Projekt to katalog z nagraniami i ustawieniami (session.json).").weak(),
        );
        ui.add_space(8.0);
        egui::Grid::new("new-project")
            .num_columns(2)
            .spacing([8.0, 6.0])
            .show(ui, |ui| {
                ui.label("Nazwa");
                let r = ui.add(egui::TextEdit::singleline(&mut self.name).desired_width(320.0));
                if std::mem::take(&mut self.focus) {
                    r.request_focus();
                }
                if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    choice = self.create();
                }
                ui.end_row();
                ui.label("Miejsce");
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.parent).desired_width(240.0));
                    if ui.button("Wybierz…").clicked()
                        && let Some(dir) = rfd::FileDialog::new()
                            .set_title("Gdzie utworzyć projekt")
                            .set_directory(&self.parent)
                            .pick_folder()
                    {
                        self.parent = dir.display().to_string();
                    }
                });
                ui.end_row();
            });
        let target = new_project_dir(Path::new(self.parent.trim()), &self.name);
        match &target {
            Ok(dir) => ui.label(RichText::new(dir.display().to_string()).small().weak()),
            Err(e) => ui.label(
                RichText::new(e)
                    .small()
                    .color(egui::Color32::from_rgb(230, 160, 60)),
            ),
        };
        ui.add_space(6.0);
        if ui
            .add_enabled(
                target.is_ok(),
                egui::Button::new(RichText::new("Utwórz").strong()),
            )
            .clicked()
        {
            choice = self.create();
        }
        if let Some(e) = &self.error {
            ui.colored_label(egui::Color32::from_rgb(230, 80, 70), e);
        }
        ui.add_space(10.0);
        ui.separator();
        ui.heading("Otwórz projekt");
        if ui.button("Otwórz istniejący…").clicked() {
            choice = self.pick_existing();
        }
        let recent: Vec<&PathBuf> = config
            .recent_projects()
            .filter(|p| Some(p.as_path()) != current)
            .collect();
        if !recent.is_empty() {
            ui.add_space(4.0);
            ui.label(RichText::new("Ostatnie:").weak());
            for p in recent {
                if ui
                    .button(project_name(p))
                    .on_hover_text(p.display().to_string())
                    .clicked()
                {
                    choice = Some(Choice::Open(p.clone()));
                }
            }
        }
        choice
    }

    fn create(&mut self) -> Option<Choice> {
        match new_project_dir(Path::new(self.parent.trim()), &self.name) {
            Ok(dir) => Some(Choice::Create(dir)),
            Err(e) => {
                self.error = Some(e);
                None
            }
        }
    }

    fn pick_existing(&mut self) -> Option<Choice> {
        let dir = rfd::FileDialog::new()
            .set_title("Otwórz projekt (katalog z session.json)")
            .set_directory(&self.parent)
            .pick_folder()?;
        if is_project(&dir) {
            Some(Choice::Open(dir))
        } else {
            self.error = Some(format!(
                "{} nie jest projektem recordera (brak {FILE}) - utwórz w nim nowy albo wybierz inny",
                dir.display()
            ));
            None
        }
    }
}

/// The directory a choice leads to; a new project's directory is created.
pub fn chosen_dir(choice: Choice) -> Result<PathBuf> {
    match choice {
        Choice::Open(dir) => Ok(dir),
        Choice::Create(dir) => {
            std::fs::create_dir_all(&dir).with_context(|| format!("{dir:?}"))?;
            Ok(dir)
        }
    }
}

/// A window with only the project form, when there is no project to open. Returns the
/// chosen directory (`None`: the window was closed).
pub fn choose(config: &Config) -> Result<Option<PathBuf>> {
    use std::cell::RefCell;
    use std::rc::Rc;
    let chosen: Rc<RefCell<Option<PathBuf>>> = Rc::default();
    let out = chosen.clone();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("recorder - projekt")
            .with_app_id("recorder")
            .with_inner_size([520.0, 480.0])
            .with_icon(crate::gui::icon()),
        ..Default::default()
    };
    let config = config.clone();
    let mut form = Form::new();
    let mut error: Option<String> = None;
    eframe::run_ui_native("recorder", options, move |ui, _frame| {
        ui.ctx().set_visuals(egui::Visuals::dark());
        egui::CentralPanel::default().show(ui, |ui| {
            if let Some(choice) = form.ui(ui, &config, None) {
                match chosen_dir(choice) {
                    Ok(dir) => {
                        *out.borrow_mut() = Some(dir);
                        ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                    Err(e) => error = Some(format!("{e:#}")),
                }
            }
            if let Some(e) = &error {
                ui.colored_label(egui::Color32::from_rgb(230, 80, 70), e);
            }
        });
    })
    .map_err(|e| anyhow!("nie udało się otworzyć okna: {e}"))?;
    Ok(chosen.take())
}

/// Runs the program again with project `dir` and the other options of this run. Returns
/// only on failure.
pub fn restart(dir: &Path, jack_name: &str, no_connect: bool) -> anyhow::Error {
    use std::os::unix::process::CommandExt;
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => return anyhow!("nie mogę uruchomić programu ponownie: {e}"),
    };
    let mut cmd = std::process::Command::new(exe);
    cmd.arg(dir).arg("--name").arg(jack_name);
    if no_connect {
        cmd.arg("--no-connect");
    }
    anyhow!("nie mogę uruchomić programu ponownie: {}", cmd.exec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_projects_are_remembered_latest_first() {
        let mut c = Config::default();
        for n in 0..10 {
            c.remember(Path::new(&format!("/nonexistent/p{n}")));
        }
        c.remember(Path::new("/nonexistent/p5"));
        assert_eq!(c.last.as_deref(), Some(Path::new("/nonexistent/p5")));
        assert_eq!(c.recent.len(), RECENT);
        assert_eq!(c.recent[0], Path::new("/nonexistent/p5"));
        assert_eq!(c.recent.iter().filter(|p| p.ends_with("p5")).count(), 1);
        // Projects that are gone are not offered.
        assert_eq!(c.last_project(), None);
        assert_eq!(c.recent_projects().count(), 0);
        let json = serde_json::to_string(&c).unwrap();
        assert_eq!(serde_json::from_str::<Config>(&json).unwrap(), c);
    }

    #[test]
    fn new_projects_need_a_name_and_a_free_place() {
        let base =
            std::env::temp_dir().join(format!("recorder-project-test-{}", std::process::id()));
        std::fs::create_dir_all(base.join("full")).unwrap();
        std::fs::write(base.join("full/x"), "").unwrap();
        std::fs::create_dir_all(base.join("empty")).unwrap();
        std::fs::create_dir_all(base.join("old")).unwrap();
        std::fs::write(base.join("old").join(FILE), "{}").unwrap();
        assert_eq!(new_project_dir(&base, " nowy "), Ok(base.join("nowy")));
        assert_eq!(new_project_dir(&base, "empty"), Ok(base.join("empty")));
        assert!(new_project_dir(&base, "").is_err());
        assert!(new_project_dir(&base, "a/b").is_err());
        assert!(new_project_dir(&base, "..").is_err());
        assert!(new_project_dir(&base, "full").is_err());
        assert!(new_project_dir(&base, "old").is_err());
        assert!(new_project_dir(Path::new("wzgledna"), "nowy").is_err());
        assert!(is_project(&base.join("old")) && !is_project(&base.join("empty")));
        std::fs::remove_dir_all(&base).unwrap();
    }
}
