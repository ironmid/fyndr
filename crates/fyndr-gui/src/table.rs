//! Result/listing table: columns, header, multi-selection and context menus.

use crate::file_drop::{self, Files};
use crate::theme::{self, BORDER, HOVER, MUTED, PANEL, SELECT, STRIPE, TEXT};
use eframe::egui::{self, Align2, Color32, FontId, Modifiers, Rect, ScrollArea, Sense, Stroke, pos2, vec2};
use fyndr_core::{Hit, SortKey};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const ROW_H: f32 = 22.0;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Lay {
    Search,
    Folder,
}

pub fn fmt_num(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push('.');
        }
        out.push(c);
    }
    out
}

pub fn fmt_size(n: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let (mut v, mut u) = (n as f64, 0);
    while v >= 1024.0 && u < U.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 { format!("{n} B") } else { format!("{v:.1} {}", U[u]) }
}

pub fn fmt_date(secs: i64) -> String {
    chrono::DateTime::from_timestamp(secs, 0)
        .map(|d| d.with_timezone(&chrono::Local).format("%d.%m.%Y %H:%M").to_string())
        .unwrap_or_default()
}

// ---------------------------------------------------------------- selection

#[derive(Default)]
pub struct Selection {
    pub set: BTreeSet<usize>,
    /// Row that has keyboard focus (last clicked / moved to).
    pub focus: Option<usize>,
    anchor: Option<usize>,
}

impl Selection {
    pub fn clear(&mut self) {
        self.set.clear();
        self.focus = None;
        self.anchor = None;
    }

    pub fn single(&mut self, i: usize) {
        self.set.clear();
        self.set.insert(i);
        self.focus = Some(i);
        self.anchor = Some(i);
    }

    pub fn toggle(&mut self, i: usize) {
        if !self.set.remove(&i) {
            self.set.insert(i);
        }
        self.focus = Some(i);
        self.anchor = Some(i);
    }

    /// Select anchor..=i (Shift+click / Shift+arrows).
    pub fn extend_to(&mut self, i: usize) {
        let a = self.anchor.unwrap_or(i);
        self.set = (a.min(i)..=a.max(i)).collect();
        self.focus = Some(i);
    }

    pub fn all(&mut self, len: usize) {
        self.set = (0..len).collect();
        self.focus = self.focus.or(Some(0));
        self.anchor = self.anchor.or(Some(0));
    }

    pub fn contains(&self, i: usize) -> bool {
        self.set.contains(&i)
    }

    pub fn first(&self) -> Option<usize> {
        self.set.iter().next().copied()
    }

    /// Every row the selection refers to (selected, focused, anchor).
    pub fn rows(&self) -> impl Iterator<Item = usize> + '_ {
        self.set.iter().copied().chain(self.focus).chain(self.anchor)
    }

    /// Re-point the selection after the rows were replaced; `map` gives a row's new index.
    pub fn remap(&mut self, map: impl Fn(usize) -> Option<usize>) {
        self.set = self.set.iter().filter_map(|&i| map(i)).collect();
        self.focus = self.focus.and_then(&map);
        self.anchor = self.anchor.and_then(&map);
    }
}

// ---------------------------------------------------------------- actions

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MenuCmd {
    Open,
    OpenWith,
    Reveal,
    GoTo,
    Cut,
    CopyFiles,
    Paste,
    Recycle,
    Rename,
    NewFolder,
    NewFile,
    Properties,
    CopyPath,
    CopyName,
    Pin,
    Unpin,
    Refresh,
    ToggleHidden,
}

pub enum Act {
    Click(usize, Modifiers),
    RightClick(usize),
    Activate(usize),
    ClearSelection,
    Menu(MenuCmd),
    Drop(Arc<Files>, PathBuf),
}

/// What the context menu may offer right now.
pub struct MenuCtx {
    pub lay: Lay,
    pub count: usize,
    pub single_is_dir: bool,
    pub single_pinned: bool,
    pub can_paste: bool,
    pub show_hidden: bool,
}

fn item(ui: &mut egui::Ui, out: &mut Option<MenuCmd>, label: &str, hint: &str, cmd: MenuCmd, enabled: bool) {
    let mut b = egui::Button::new(label);
    if !hint.is_empty() {
        b = b.shortcut_text(hint);
    }
    if ui.add_enabled(enabled, b).clicked() {
        *out = Some(cmd);
        ui.close();
    }
}

fn row_menu(ui: &mut egui::Ui, mc: &MenuCtx) -> Option<MenuCmd> {
    let mut out = None;
    let single = mc.count == 1;
    ui.set_min_width(230.0);
    item(ui, &mut out, "Aç", "Enter", MenuCmd::Open, true);
    if single && !mc.single_is_dir {
        item(ui, &mut out, "Birlikte aç…", "", MenuCmd::OpenWith, true);
    }
    item(ui, &mut out, "Windows Gezgini'nde göster", "", MenuCmd::Reveal, single);
    if mc.lay == Lay::Search {
        item(ui, &mut out, "Konuma git", "", MenuCmd::GoTo, single);
    }
    ui.separator();
    item(ui, &mut out, "Kes", "Ctrl+X", MenuCmd::Cut, true);
    item(ui, &mut out, "Kopyala", "Ctrl+C", MenuCmd::CopyFiles, true);
    ui.separator();
    item(ui, &mut out, "Yolu kopyala", "", MenuCmd::CopyPath, true);
    item(ui, &mut out, "Adı kopyala", "", MenuCmd::CopyName, true);
    if single && mc.single_is_dir {
        if mc.single_pinned {
            item(ui, &mut out, "Hızlı erişimden kaldır", "", MenuCmd::Unpin, true);
        } else {
            item(ui, &mut out, "Hızlı erişime sabitle", "", MenuCmd::Pin, true);
        }
    }
    ui.separator();
    item(ui, &mut out, "Sil", "Del", MenuCmd::Recycle, true);
    item(ui, &mut out, "Yeniden adlandır", "F2", MenuCmd::Rename, single);
    ui.separator();
    item(ui, &mut out, "Özellikler", "Alt+Enter", MenuCmd::Properties, single);
    out
}

fn background_menu(ui: &mut egui::Ui, mc: &MenuCtx) -> Option<MenuCmd> {
    let mut out = None;
    ui.set_min_width(230.0);
    ui.menu_button("Yeni", |ui| {
        item(ui, &mut out, "Klasör", "Ctrl+Shift+N", MenuCmd::NewFolder, true);
        item(ui, &mut out, "Metin belgesi", "", MenuCmd::NewFile, true);
    });
    ui.separator();
    item(ui, &mut out, "Yapıştır", "Ctrl+V", MenuCmd::Paste, mc.can_paste);
    ui.separator();
    item(ui, &mut out, "Yenile", "F5", MenuCmd::Refresh, true);
    item(
        ui,
        &mut out,
        if mc.show_hidden { "Gizli öğeleri gizle" } else { "Gizli öğeleri göster" },
        "",
        MenuCmd::ToggleHidden,
        true,
    );
    ui.separator();
    item(ui, &mut out, "Özellikler", "", MenuCmd::Properties, true);
    out
}

// ---------------------------------------------------------------- columns

struct Col {
    l: f32,
    r: f32,
    right: bool,
}

/// Column rectangles: `[name, c1, c2, c3]`.
/// Search: name, path, size, modified. Folder: name, modified, type, size.
fn columns(rect: Rect, lay: Lay) -> [Col; 4] {
    let right = rect.right() - 12.0;
    let name_l = rect.left() + 34.0;
    match lay {
        Lay::Search => {
            let date = Col { l: right - 120.0, r: right, right: false };
            let size = Col { l: date.l - 14.0 - 80.0, r: date.l - 14.0, right: true };
            let name_w = ((size.l - 12.0 - name_l) * 0.38).clamp(140.0, 480.0);
            let name = Col { l: name_l, r: name_l + name_w, right: false };
            let path = Col { l: name.r + 12.0, r: size.l - 12.0, right: false };
            [name, path, size, date]
        }
        Lay::Folder => {
            let size = Col { l: right - 80.0, r: right, right: true };
            let ty = Col { l: size.l - 14.0 - 130.0, r: size.l - 14.0, right: false };
            let date = Col { l: ty.l - 14.0 - 140.0, r: ty.l - 14.0, right: false };
            let name = Col { l: name_l, r: date.l - 12.0, right: false };
            [name, date, ty, size]
        }
    }
}

fn header_fields(lay: Lay) -> [(&'static str, Option<SortKey>); 4] {
    match lay {
        Lay::Search => [
            ("Ad", Some(SortKey::Name)),
            ("Yol", Some(SortKey::Path)),
            ("Boyut", Some(SortKey::Size)),
            ("Değiştirilme", Some(SortKey::Modified)),
        ],
        Lay::Folder => [
            ("Ad", Some(SortKey::Name)),
            ("Değiştirilme", Some(SortKey::Modified)),
            ("Tür", None),
            ("Boyut", Some(SortKey::Size)),
        ],
    }
}

fn cell_text(h: &Hit, lay: Lay, col: usize) -> String {
    let size = || if h.is_dir { String::new() } else { fmt_size(h.size) };
    match (lay, col) {
        (Lay::Search, 1) => std::path::Path::new(&h.path)
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default(),
        (Lay::Search, 2) => size(),
        (Lay::Search, 3) => fmt_date(h.modified),
        (Lay::Folder, 1) => fmt_date(h.modified),
        (Lay::Folder, 2) => crate::explorer::type_name(h),
        (Lay::Folder, 3) => size(),
        _ => String::new(),
    }
}

pub fn draw_header(ui: &mut egui::Ui, lay: Lay, sort: &mut SortKey, desc: &mut bool) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 24.0), Sense::hover());
    ui.painter().rect_filled(rect, 0.0, PANEL);
    let cols = columns(rect, lay);
    let arrow = if *desc { "  ↓" } else { "  ↑" };
    for (i, (label, key)) in header_fields(lay).into_iter().enumerate() {
        let c = &cols[i];
        let cell = Rect::from_min_max(pos2(c.l - 4.0, rect.top()), pos2(c.r + 4.0, rect.bottom()));
        let resp = ui.interact(cell, ui.scope_id().with(("hdr", i)), Sense::click());
        let active = key.is_some_and(|k| k == *sort);
        if key.is_some() && resp.hovered() {
            ui.painter().rect_filled(cell, 0.0, HOVER);
        }
        let text = if active { format!("{label}{arrow}") } else { label.to_owned() };
        let (x, align) = if c.right { (c.r, Align2::RIGHT_CENTER) } else { (c.l, Align2::LEFT_CENTER) };
        ui.painter_at(cell).text(
            pos2(x, rect.center().y),
            align,
            text,
            FontId::proportional(13.0),
            if active { TEXT } else { MUTED },
        );
        if let Some(key) = key
            && resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
        {
            if active {
                *desc = !*desc;
            } else {
                *sort = key;
                *desc = matches!(key, SortKey::Size | SortKey::Modified);
            }
        }
    }
    ui.painter()
        .line_segment([rect.left_bottom(), rect.right_bottom()], Stroke::new(1.0, BORDER));
}

// ---------------------------------------------------------------- list

pub struct ListArgs<'a> {
    pub count: usize,
    pub lay: Lay,
    pub sel: &'a Selection,
    pub scroll_to: &'a mut Option<usize>,
    pub scroll_state: &'a mut (f32, f32),
    pub mc: &'a MenuCtx,
    /// Folder view only: right-click on empty space opens the "New / Paste" menu.
    pub background_menu: bool,
    pub folder: Option<&'a Path>,
}

/// Virtualised row list shared by search results and folder listings.
pub fn list_ui(ui: &mut egui::Ui, a: ListArgs, get: &dyn Fn(usize) -> Option<Hit>) -> Option<Act> {
    let mut act: Option<Act> = None;

    // Registered before the rows so that rows sit on top and win hit-testing.
    let bg_rect = ui.available_rect_before_wrap();
    let bg = ui.interact(bg_rect, ui.scope_id().with("list-bg"), Sense::click());
    if bg.clicked() {
        act = Some(Act::ClearSelection);
    }
    if a.background_menu {
        bg.context_menu(|ui| {
            if let Some(c) = background_menu(ui, a.mc) {
                act = Some(Act::Menu(c));
            }
        });
    }

    let mut area = ScrollArea::vertical().auto_shrink([false, false]);
    if let Some(sel) = a.scroll_to.take() {
        let (off, view) = *a.scroll_state;
        let top = sel as f32 * ROW_H;
        if top < off {
            area = area.vertical_scroll_offset(top);
        } else if top + ROW_H > off + view {
            area = area.vertical_scroll_offset(top + ROW_H - view);
        }
    }
    let lay = a.lay;
    let out = area.show_rows(ui, ROW_H, a.count, |ui, range| {
        ui.spacing_mut().item_spacing.y = 0.0;
        for i in range {
            let Some(hit) = get(i) else {
                ui.allocate_space(vec2(ui.available_width(), ROW_H));
                continue;
            };
            let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_H), Sense::click_and_drag());
            let selected = a.sel.contains(i);
            let fill = if selected {
                Some(SELECT)
            } else if resp.hovered() {
                Some(HOVER)
            } else if i % 2 == 1 {
                Some(STRIPE)
            } else {
                None
            };
            if let Some(f) = fill {
                ui.painter().rect_filled(rect, 0.0, f);
            }
            let cols = columns(rect, lay);
            let mid = rect.center().y;
            if hit.is_dir {
                theme::folder_icon(ui.painter(), pos2(rect.left() + 20.0, mid), theme::FOLDER);
            } else {
                theme::file_icon(ui.painter(), pos2(rect.left() + 20.0, mid), theme::FILE);
            }
            let muted = if selected { Color32::from_gray(0xc8) } else { MUTED };
            for (ci, c) in cols.iter().enumerate() {
                let (text, color) =
                    if ci == 0 { (hit.name.clone(), TEXT) } else { (cell_text(&hit, lay, ci), muted) };
                if text.is_empty() {
                    continue;
                }
                let clip = ui.painter_at(Rect::from_min_max(
                    pos2(c.l, rect.top()),
                    pos2(c.r + if ci == 0 { -4.0 } else { 0.0 }, rect.bottom()),
                ));
                let (x, align) = if c.right { (c.r, Align2::RIGHT_CENTER) } else { (c.l, Align2::LEFT_CENTER) };
                clip.text(pos2(x, mid), align, text, FontId::proportional(if ci == 0 { 13.5 } else { 13.0 }), color);
            }

            if resp.drag_started_by(egui::PointerButton::Primary) {
                let paths = if selected {
                    a.sel.set.iter().filter_map(|&row| get(row).map(|hit| PathBuf::from(hit.path))).collect()
                } else {
                    vec![PathBuf::from(&hit.path)]
                };
                resp.dnd_set_drag_payload(Files { paths, external: false });
            }
            if hit.is_dir && let Some(files) = file_drop::target(&resp, ui) {
                act = Some(Act::Drop(files, PathBuf::from(&hit.path)));
            }
            if resp.clicked() {
                act = Some(Act::Click(i, ui.input(|s| s.modifiers)));
            }
            if resp.secondary_clicked() {
                act = Some(Act::RightClick(i));
            }
            if resp.double_clicked() {
                act = Some(Act::Activate(i));
            }
            resp.context_menu(|ui| {
                if let Some(c) = row_menu(ui, a.mc) {
                    act = Some(Act::Menu(c));
                }
            });
        }
    });
    if act.is_none() && let Some(folder) = a.folder && let Some(files) = file_drop::target(&bg, ui) {
        act = Some(Act::Drop(files, folder.to_path_buf()));
    }
    *a.scroll_state = (out.state.clamped_offset().y, out.inner_rect.height());
    act
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(path: &str, is_dir: bool) -> Hit {
        let name = Path::new(path).file_name().unwrap().to_string_lossy().into_owned();
        Hit { path: path.into(), name, is_dir, size: 0, modified: 0 }
    }

    /// Drags row 0 (a file) onto row 2 (a folder) through real egui frames.
    #[test]
    fn dragging_a_row_onto_a_folder_row_drops_it_there() {
        let rows = [hit(r"C:\t\a.txt", false), hit(r"C:\t\b.txt", false), hit(r"C:\t\dst", true)];
        let ctx = egui::Context::default();
        let (mut sel, mut scroll_to, mut scroll_state) = (Selection::default(), None, (0.0, 0.0));
        let mc = MenuCtx { lay: Lay::Folder, count: 3, single_is_dir: false, single_pinned: false, can_paste: false, show_hidden: false };
        let folder = PathBuf::from(r"C:\t");
        let x = 300.0;
        let y = |row: usize| ROW_H * row as f32 + ROW_H / 2.0;
        let press = |down| egui::Event::PointerButton {
            pos: pos2(x, if down { y(0) } else { y(2) }),
            button: egui::PointerButton::Primary,
            pressed: down,
            modifiers: Modifiers::NONE,
        };
        let mut frames: Vec<Vec<egui::Event>> = vec![vec![egui::Event::PointerMoved(pos2(x, y(0)))], vec![press(true)]];
        for step in 1..=10 {
            frames.push(vec![egui::Event::PointerMoved(pos2(x, y(0) + (y(2) - y(0)) * step as f32 / 10.0))]);
        }
        frames.push(vec![egui::Event::PointerMoved(pos2(x, y(2)))]);
        frames.push(vec![press(false)]);
        frames.push(vec![]);

        let mut dropped = None;
        for (n, events) in frames.into_iter().enumerate() {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, 400.0))),
                time: Some(n as f64 * 0.05),
                events,
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| {
                let args = ListArgs {
                    count: rows.len(),
                    lay: Lay::Folder,
                    sel: &sel,
                    scroll_to: &mut scroll_to,
                    scroll_state: &mut scroll_state,
                    mc: &mc,
                    background_menu: true,
                    folder: Some(&folder),
                };
                match list_ui(ui, args, &|i| rows.get(i).cloned()) {
                    Some(Act::Drop(files, dest)) => dropped = Some((files.paths.clone(), dest)),
                    Some(Act::Click(i, _)) => sel.single(i),
                    _ => {}
                }
            });
            out.textures_delta.clear();
        }
        assert_eq!(dropped, Some((vec![PathBuf::from(r"C:\t\a.txt")], PathBuf::from(r"C:\t\dst"))));
    }

    #[derive(Debug)]
    struct Dropped(PathBuf);

    impl egui::DroppedFile for Dropped {
        fn path(&self) -> &Path {
            &self.0
        }
        fn bytes(&self) -> Result<Vec<u8>, String> {
            Err("unused".into())
        }
    }

    /// Drops an Explorer file with the cursor over `row`, the last mouse event having been over
    /// row 0. The window sits at (100, 50) points on a 200% display.
    fn explorer_drop(row: usize) -> Option<(Vec<PathBuf>, PathBuf, bool)> {
        let rows = [hit(r"C:\t\a.txt", false), hit(r"C:\t\b.txt", false), hit(r"C:\t\dst", true)];
        let ctx = egui::Context::default();
        let sel = Selection::default();
        let (mut scroll_to, mut scroll_state) = (None, (0.0, 0.0));
        let mc = MenuCtx { lay: Lay::Folder, count: 3, single_is_dir: false, single_pinned: false, can_paste: false, show_hidden: false };
        let folder = PathBuf::from(r"C:\t");
        let cursor = pos2((100.0 + 300.0) * 2.0, (50.0 + ROW_H * (row as f32 + 0.5)) * 2.0);
        let mut dropped = None;
        for n in 0..5 {
            let mut input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, 400.0))),
                time: Some(n as f64 * 0.05),
                ..Default::default()
            };
            let viewport = input.viewports.get_mut(&egui::ViewportId::ROOT).unwrap();
            viewport.native_pixels_per_point = Some(2.0);
            viewport.inner_rect = Some(Rect::from_min_size(pos2(100.0, 50.0), vec2(800.0, 400.0)));
            match n {
                0 => input.events.push(egui::Event::PointerMoved(pos2(300.0, ROW_H / 2.0))),
                2 => input.hovered_files.push(egui::HoveredFile::default()),
                3 => input.dropped_files.push(std::sync::Arc::new(Dropped(PathBuf::from(r"D:\x.txt")))),
                _ => {}
            }
            if n == 2 || n == 3 {
                file_drop::add_pointer(&mut input, cursor, 2.0);
            }
            let mut out = ctx.run_ui(input, |ui| {
                let args = ListArgs {
                    count: rows.len(),
                    lay: Lay::Folder,
                    sel: &sel,
                    scroll_to: &mut scroll_to,
                    scroll_state: &mut scroll_state,
                    mc: &mc,
                    background_menu: true,
                    folder: Some(&folder),
                };
                if let Some(Act::Drop(files, dest)) = list_ui(ui, args, &|i| rows.get(i).cloned()) {
                    assert!(dropped.is_none(), "handled twice");
                    dropped = Some((files.paths.clone(), dest, files.external));
                }
            });
            out.textures_delta.clear();
        }
        dropped
    }

    #[test]
    fn explorer_drop_goes_to_the_row_under_the_cursor() {
        let files = vec![PathBuf::from(r"D:\x.txt")];
        assert_eq!(explorer_drop(2), Some((files.clone(), PathBuf::from(r"C:\t\dst"), true)));
        // On a file row and on empty space: the open folder.
        assert_eq!(explorer_drop(1), Some((files.clone(), PathBuf::from(r"C:\t"), true)));
        assert_eq!(explorer_drop(8), Some((files, PathBuf::from(r"C:\t"), true)));
    }
}
