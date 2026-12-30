use crate::shell::Op;
use eframe::egui::{self, Response, Stroke, StrokeKind};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Files being dragged: from this app (move/copy by modifier and drive) or from Windows Explorer
/// (always copied).
pub struct Files {
    pub paths: Vec<PathBuf>,
    pub external: bool,
}

/// winit reports Explorer drags without a cursor position, so egui would hit-test them against
/// wherever the mouse last was. Adds the real position while such a drag is over the window.
#[cfg(windows)]
pub fn track_os_drag(ctx: &egui::Context, raw: &mut egui::RawInput) {
    if raw.hovered_files.is_empty() && raw.dropped_files.is_empty() {
        return;
    }
    let mut p = windows::Win32::Foundation::POINT::default();
    // SAFETY: Win32 fills the writable struct.
    if unsafe { windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut p) }.is_ok() {
        add_pointer(raw, egui::pos2(p.x as f32, p.y as f32), ctx.pixels_per_point());
    }
    // No mouse events arrive during the drag; keep polling so the highlight follows the cursor.
    ctx.request_repaint_after(std::time::Duration::from_millis(16));
}

/// `cursor` is in physical screen pixels; `inner_rect` is in points.
pub(crate) fn add_pointer(raw: &mut egui::RawInput, cursor: egui::Pos2, pixels_per_point: f32) {
    if let Some(inner) = raw.viewport().inner_rect {
        let pos = (cursor / pixels_per_point - inner.min).to_pos2();
        raw.events.push(egui::Event::PointerMoved(pos));
    }
}

/// Drop target handler: highlights while a drag hovers the widget and returns the files on release.
/// Handles both in-app drags and files dragged in from Explorer; an OS drop is taken out of the
/// input so only one target handles it.
pub fn target(response: &Response, ui: &egui::Ui) -> Option<Arc<Files>> {
    let ctx = ui.ctx();
    let inside = response.contains_pointer();
    if response.dnd_hover_payload::<Files>().is_some() {
        ui.painter().rect_stroke(response.rect, 2.0, Stroke::new(1.0, crate::theme::ACCENT), StrokeKind::Inside);
        if let Some(files) = response.dnd_release_payload::<Files>() {
            return Some(files);
        }
        return None;
    }
    let external_hover = ctx.input(|i| !i.raw.hovered_files.is_empty());
    let external_drop = ctx.input(|i| !i.raw.dropped_files.is_empty());
    if inside && (external_hover || external_drop) {
        ui.painter().rect_stroke(response.rect, 2.0, Stroke::new(1.0, crate::theme::ACCENT), StrokeKind::Inside);
    }
    if inside && external_drop {
        let dropped = ctx.input_mut(|i| std::mem::take(&mut i.raw.dropped_files));
        let paths: Vec<PathBuf> = dropped.iter().map(|f| f.path().to_path_buf()).collect();
        if !paths.is_empty() {
            return Some(Arc::new(Files { paths, external: true }));
        }
    }
    None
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
