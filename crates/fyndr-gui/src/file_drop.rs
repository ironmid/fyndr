use crate::shell::Op;
use eframe::egui::{self, Response, Stroke, StrokeKind};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub struct Files(pub Vec<PathBuf>);

pub fn target(response: &Response, ui: &egui::Ui) -> Option<Arc<Files>> {
    response.dnd_hover_payload::<Files>()?;
    ui.painter().rect_stroke(response.rect, 2.0, Stroke::new(1.0, crate::theme::ACCENT), StrokeKind::Inside);
    response.dnd_release_payload::<Files>()
}

pub fn plan(files: &[PathBuf], destination: &Path, modifiers: egui::Modifiers) -> (Op, Vec<PathBuf>) {
    // The shell rejects alias/junction cycles too; discard obvious self-drops here.
    let same_volume = files.iter().all(|p| p.components().next() == destination.components().next());
    let copy = modifiers.ctrl || (!modifiers.shift && !same_volume);
    let sources = files.iter().filter(|p| {
        p.is_absolute() && p.parent().is_some()
            && !destination.starts_with(p)
            && (copy || p.parent() != Some(destination))
    }).cloned().collect();
    (if copy { Op::Copy } else { Op::Move }, sources)
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn volume_and_modifiers_choose_copy_or_move() {
        let source = [PathBuf::from(r"C:\source\test.txt")];
        for (target, modifier, op) in [
            (r"C:\dest", egui::Modifiers::NONE, Op::Move),
            (r"D:\dest", egui::Modifiers::NONE, Op::Copy),
            (r"C:\dest", egui::Modifiers::CTRL, Op::Copy),
            (r"D:\dest", egui::Modifiers::SHIFT, Op::Move),
        ] {
            assert_eq!(plan(&source, Path::new(target), modifier), (op, source.to_vec()));
        }
    }

    #[test]
    fn rejects_self_descendant_and_same_parent_moves() {
        let source = [PathBuf::from(r"C:\source\folder")];
        for target in [r"C:\source", r"C:\source\folder", r"C:\source\folder\child"] {
            assert!(plan(&source, Path::new(target), egui::Modifiers::NONE).1.is_empty());
        }
    }
}
