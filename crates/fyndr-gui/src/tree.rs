use crate::{explorer, file_drop, side_row, theme};
use eframe::egui::{self, Rect, RichText, vec2};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};

type Branch = Arc<Result<Vec<PathBuf>, String>>;
type Loaded = (u64, PathBuf, Branch);

pub enum Action {
    Navigate(PathBuf),
    Drop(Arc<file_drop::Files>, PathBuf),
}

pub struct Tree {
    open: HashSet<PathBuf>,
    branches: HashMap<PathBuf, Option<Branch>>,
    tx: mpsc::Sender<Loaded>,
    rx: mpsc::Receiver<Loaded>,
    epoch: u64,
    hidden: bool,
}

impl Default for Tree {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel();
        Self { open: HashSet::new(), branches: HashMap::new(), tx, rx, epoch: 0, hidden: false }
    }
}

impl Tree {
    pub fn refresh(&mut self) {
        self.epoch += 1;
        self.branches.clear();
    }

    pub fn poll(&mut self) {
        for (epoch, path, branch) in self.rx.try_iter() {
            if epoch == self.epoch {
                self.branches.insert(path, Some(branch));
            }
        }
    }

    pub fn reveal(&mut self, path: &Path) {
        self.open.extend(path.ancestors().skip(1).map(Path::to_path_buf));
    }

    /// `hidden`: list hidden folders too; changing it reloads every open branch.
    pub fn show(&mut self, ui: &mut egui::Ui, root: &Path, label: &str, current: Option<&Path>, hidden: bool) -> Option<Action> {
        if hidden != self.hidden {
            self.hidden = hidden;
            self.refresh();
        }
        self.node(ui, root, label, current, 0)
    }

    fn node(&mut self, ui: &mut egui::Ui, path: &Path, label: &str, current: Option<&Path>, depth: usize) -> Option<Action> {
        let indent = (depth.min(10) as f32 + 1.0) * 14.0;
        let is_open = self.open.contains(path);
        let mut action = None;
        ui.push_id(path, |ui| {
            let row = side_row(ui, label, current == Some(path), indent, |p, c| {
                if depth == 0 {
                    theme::drive_icon(p, Rect::from_center_size(c, vec2(18.0, 18.0)));
                } else {
                    theme::folder_icon(p, c, theme::FOLDER);
                }
            });
            let toggle = Rect::from_center_size(row.rect.left_center() + vec2(indent + 8.0, 0.0), vec2(18.0, row.rect.height()));
            let button = ui.put(toggle, egui::Button::new(if is_open { "▾" } else { "▸" }).frame(false));
            if button.on_hover_text(if is_open { "Dal daralt" } else { "Dal genişlet" }).clicked() {
                if is_open { self.open.remove(path); } else { self.open.insert(path.to_path_buf()); }
            } else if row.clicked() {
                action = Some(Action::Navigate(path.to_path_buf()));
            }
            if let Some(files) = file_drop::target(&row, ui) {
                action = Some(Action::Drop(files, path.to_path_buf()));
            }
            row.context_menu(|ui| {
                if ui.button("Özellikler").clicked() {
                    let _ = crate::shell::properties(path);
                    ui.close();
                }
            });
        });
        if !self.open.contains(path) { return action; }

        if !self.branches.contains_key(path) {
            let path = path.to_path_buf();
            self.branches.insert(path.clone(), None);
            let (tx, ctx, epoch, hidden) = (self.tx.clone(), ui.ctx().clone(), self.epoch, self.hidden);
            std::thread::spawn(move || {
                let result = Arc::new(explorer::child_folders(&path, hidden));
                let _ = tx.send((epoch, path, result));
                ctx.request_repaint();
            });
        }
        let branch = self.branches.get(path).and_then(Option::as_ref).cloned();
        if let Some(Ok(children)) = branch.as_deref() {
            for child in children {
                let name = child.file_name().unwrap_or(child.as_os_str()).to_string_lossy();
                action = self.node(ui, child, &name, current, depth + 1).or(action);
            }
        } else {
            let text = match branch.as_deref() { Some(Err(e)) => e.as_str(), _ => "Klasörler okunuyor…" };
            ui.horizontal(|ui| {
                ui.add_space(indent + 24.0);
                ui.label(RichText::new(text).small().color(theme::MUTED));
            });
        }
        action
    }
}
