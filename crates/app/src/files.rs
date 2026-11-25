//! Remote file browser + transfer queue shown beside a tab's terminal.

use crate::profiles::Settings;
use eframe::egui::{self, vec2, Align2, Color32, FontId, Key, Modifiers, Rect, RichText, Sense};
use session::{EntryKind, FileEvent, FileReq, Job, RemoteEntry};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

static NEXT_TRANSFER: AtomicU64 = AtomicU64::new(1);

/// What the pane wants the tab to do.
pub enum Out {
    Req(FileReq),
    /// Text to type into the shell.
    Shell(String),
}

#[derive(Clone, Copy, PartialEq)]
enum SortCol {
    Name,
    Size,
    Modified,
    Perms,
}

enum Dialog {
    Mkdir(String),
    Rename { from: String, name: String },
    Delete(Vec<String>),
    Chmod { paths: Vec<String>, mode: u32 },
}

#[derive(PartialEq)]
enum XState {
    Queued,
    Running,
    Done,
    Failed(String),
}

pub struct Transfer {
    id: u64,
    upload: bool,
    name: String,
    /// Destination directory (remote for uploads, local for downloads).
    dest: String,
    done: u64,
    total: u64,
    file: String,
    state: XState,
    cancel: Arc<AtomicBool>,
    speed: f64,
    sample: (Instant, u64),
    started: Instant,
    took: Option<Duration>,
}

impl Transfer {
    fn active(&self) -> bool {
        matches!(self.state, XState::Queued | XState::Running)
    }
}

enum Act {
    Click(usize, Modifiers),
    Open(usize),
    ContextOn(usize),
    Up,
    Download,
    Upload,
    UploadFolder,
    Mkdir,
    Rename,
    Delete,
    Chmod,
    CopyPath,
    Cd,
    Refresh,
    SelectAll,
    Move(isize),
}

pub struct FilePane {
    pub open: bool,
    backend: Option<&'static str>,
    unavailable: Option<String>,
    requested: bool,
    path: String,
    path_edit: String,
    entries: Vec<RemoteEntry>,
    /// Sorted/filtered indices into `entries`.
    view: Vec<usize>,
    selected: HashSet<String>,
    anchor: Option<usize>,
    sort: SortCol,
    asc: bool,
    show_hidden: bool,
    loading: bool,
    error: Option<String>,
    note: Option<String>,
    dialog: Option<Dialog>,
    transfers: Vec<Transfer>,
    out: Vec<Out>,
    scroll_to: Option<usize>,
    /// Files dropped before the first listing arrived.
    pending_upload: Vec<PathBuf>,
}

pub fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

pub fn human_size(n: u64) -> String {
    const U: [&str; 5] = ["B", "K", "M", "G", "T"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else if v < 10.0 {
        format!("{v:.1} {}", U[i])
    } else {
        format!("{v:.0} {}", U[i])
    }
}

fn fmt_time(t: Option<u32>) -> String {
    use chrono::TimeZone;
    t.and_then(|t| chrono::Local.timestamp_opt(t as i64, 0).single())
        .map(|d| d.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

fn fmt_perms(p: u32, kind: EntryKind) -> String {
    let mut s = String::with_capacity(10);
    s.push(match kind {
        EntryKind::Dir => 'd',
        EntryKind::Link => 'l',
        EntryKind::Other => '?',
        EntryKind::File => '-',
    });
    for (bit, c) in [(0o400, 'r'), (0o200, 'w'), (0o100, 'x'), (0o040, 'r'), (0o020, 'w'), (0o010, 'x'), (0o004, 'r'), (0o002, 'w'), (0o001, 'x')] {
        s.push(if p & bit != 0 { c } else { '-' });
    }
    s
}

impl FilePane {
    pub fn new(show_hidden: bool) -> Self {
        Self {
            open: false,
            backend: None,
            unavailable: None,
            requested: false,
            path: String::new(),
            path_edit: String::new(),
            entries: Vec::new(),
            view: Vec::new(),
            selected: HashSet::new(),
            anchor: None,
            sort: SortCol::Name,
            asc: true,
            show_hidden,
            loading: false,
            error: None,
            note: None,
            dialog: None,
            transfers: Vec::new(),
            out: Vec::new(),
            scroll_to: None,
            pending_upload: Vec::new(),
        }
    }

    pub fn take_out(&mut self) -> Vec<Out> {
        std::mem::take(&mut self.out)
    }

    pub fn backend(&self) -> Option<&'static str> {
        self.backend
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn active_transfers(&self) -> usize {
        self.transfers.iter().filter(|t| t.active()).count()
    }

    pub fn has_dialog(&self) -> bool {
        self.dialog.is_some()
    }

    /// Called every frame; requests the first listing once the pane is visible and connected.
    pub fn tick(&mut self, connected: bool) {
        if self.open && connected && !self.requested {
            self.requested = true;
            let p = self.path.clone();
            self.go(p);
        }
    }

    pub fn on_disconnect(&mut self) {
        self.requested = false;
        self.backend = None;
        self.loading = false;
        for t in &mut self.transfers {
            if t.active() {
                t.state = XState::Failed("connection closed".into());
            }
        }
    }

    fn go(&mut self, path: String) {
        self.loading = true;
        self.out.push(Out::Req(FileReq::List { path }));
    }

    fn refresh(&mut self) {
        let p = self.path.clone();
        self.go(p);
    }

    pub fn on_event(&mut self, e: FileEvent) {
        match e {
            FileEvent::Ready { backend } => {
                self.backend = Some(backend);
                self.unavailable = None;
            }
            FileEvent::Unavailable { error } => {
                self.loading = false;
                self.unavailable = Some(error);
            }
            FileEvent::Listing { path, entries } => {
                if path != self.path {
                    self.selected.clear();
                    self.anchor = None;
                    self.scroll_to = Some(0);
                }
                self.path_edit = path.clone();
                self.path = path;
                self.entries = entries;
                self.loading = false;
                self.error = None;
                let names: HashSet<&str> = self.entries.iter().map(|e| e.name.as_str()).collect();
                self.selected.retain(|n| names.contains(n.as_str()));
                self.rebuild_view();
                if !self.pending_upload.is_empty() {
                    let p = std::mem::take(&mut self.pending_upload);
                    self.upload(p);
                }
            }
            FileEvent::Changed { message } => {
                self.note = Some(message);
                self.error = None;
                self.refresh();
            }
            FileEvent::Error { op, error } => {
                self.loading = false;
                self.path_edit = self.path.clone();
                self.error = Some(format!("{op}: {error}"));
                self.note = None;
            }
            FileEvent::Progress { id, done, total, file } => {
                if let Some(t) = self.transfers.iter_mut().find(|t| t.id == id) {
                    if t.state == XState::Queued {
                        t.state = XState::Running;
                        t.started = Instant::now();
                        t.sample = (Instant::now(), done);
                    }
                    let dt = t.sample.0.elapsed().as_secs_f64();
                    if dt >= 0.5 {
                        let rate = done.saturating_sub(t.sample.1) as f64 / dt;
                        t.speed = if t.speed == 0.0 { rate } else { t.speed * 0.6 + rate * 0.4 };
                        t.sample = (Instant::now(), done);
                    }
                    t.done = done;
                    t.total = total;
                    if !file.is_empty() {
                        t.file = file;
                    }
                }
            }
            FileEvent::Finished { id, error } => {
                let mut refresh = false;
                if let Some(t) = self.transfers.iter_mut().find(|t| t.id == id) {
                    t.took = Some(t.started.elapsed());
                    t.state = match error {
                        None => XState::Done,
                        Some(e) => XState::Failed(e),
                    };
                    refresh = t.upload && t.dest == self.path;
                }
                if refresh {
                    self.refresh();
                }
            }
        }
    }

    fn rebuild_view(&mut self) {
        let e = &self.entries;
        let mut v: Vec<usize> = (0..e.len()).filter(|&i| self.show_hidden || !e[i].name.starts_with('.')).collect();
        let (col, asc) = (self.sort, self.asc);
        v.sort_by(|&a, &b| {
            let (x, y) = (&e[a], &e[b]);
            y.is_dir_like().cmp(&x.is_dir_like()).then_with(|| {
                let o = match col {
                    SortCol::Name => x.name.to_lowercase().cmp(&y.name.to_lowercase()),
                    SortCol::Size => x.size.cmp(&y.size),
                    SortCol::Modified => x.mtime.cmp(&y.mtime),
                    SortCol::Perms => x.perms.cmp(&y.perms),
                }
                .then_with(|| x.name.cmp(&y.name));
                if asc {
                    o
                } else {
                    o.reverse()
                }
            })
        });
        self.view = v;
    }

    fn full(&self, name: &str) -> String {
        session::join(&self.path, name)
    }

    fn selection(&self) -> Vec<&RemoteEntry> {
        self.view.iter().map(|&i| &self.entries[i]).filter(|e| self.selected.contains(&e.name)).collect()
    }

    pub fn upload(&mut self, locals: Vec<PathBuf>) {
        if self.path.is_empty() {
            self.pending_upload.extend(locals);
            self.open = true;
            return;
        }
        for local in locals {
            let name = local.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| local.display().to_string());
            let job = Job::Upload { local, remote_dir: self.path.clone() };
            self.queue(true, name, self.path.clone(), job);
        }
    }

    fn download_selection(&mut self, dir: PathBuf) {
        if let Err(e) = std::fs::create_dir_all(&dir) {
            self.error = Some(format!("{}: {e}", dir.display()));
            return;
        }
        let items: Vec<String> = self.selection().iter().map(|e| e.name.clone()).collect();
        for name in items {
            let job = Job::Download { remote: self.full(&name), local_dir: dir.clone() };
            self.queue(false, name, dir.display().to_string(), job);
        }
    }

    fn queue(&mut self, upload: bool, name: String, dest: String, job: Job) {
        let id = NEXT_TRANSFER.fetch_add(1, Ordering::Relaxed);
        let cancel = Arc::new(AtomicBool::new(false));
        self.transfers.push(Transfer {
            id,
            upload,
            name,
            dest,
            done: 0,
            total: 0,
            file: String::new(),
            state: XState::Queued,
            cancel: cancel.clone(),
            speed: 0.0,
            sample: (Instant::now(), 0),
            started: Instant::now(),
            took: None,
        });
        self.out.push(Out::Req(FileReq::Transfer { id, job, cancel }));
    }

    // ───────────────────────────── UI ─────────────────────────────

    /// Returns true if settings changed.
    pub fn ui(&mut self, ui: &mut egui::Ui, settings: &mut Settings, connected: bool) -> bool {
        let mut changed = false;
        if self.show_hidden != settings.show_hidden {
            self.show_hidden = settings.show_hidden;
            self.rebuild_view();
        }
        let mut acts: Vec<Act> = Vec::new();
        let ready = connected && self.backend.is_some();

        ui.add_space(2.0);
        ui.horizontal(|ui| {
            ui.add_enabled_ui(ready, |ui| {
                if ui.button("⬆").on_hover_text("Parent directory (Backspace)").clicked() {
                    acts.push(Act::Up);
                }
                if ui.button("⟳").on_hover_text("Refresh (F5)").clicked() {
                    acts.push(Act::Refresh);
                }
                if ui.button("🏠").on_hover_text("Home directory").clicked() {
                    self.go(String::new());
                }
                let r = ui.add(egui::TextEdit::singleline(&mut self.path_edit).desired_width(f32::INFINITY).hint_text("path"));
                if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                    let p = self.path_edit.trim().to_string();
                    self.go(p);
                }
            });
        });
        ui.horizontal(|ui| {
            ui.add_enabled_ui(ready, |ui| {
                if ui.button("⬆ Upload…").on_hover_text("Upload files (or drop files from Explorer onto the window)").clicked() {
                    acts.push(Act::Upload);
                }
                if ui.button("Folder…").on_hover_text("Upload a folder").clicked() {
                    acts.push(Act::UploadFolder);
                }
                let has_sel = !self.selected.is_empty();
                if ui.add_enabled(has_sel, egui::Button::new("⬇ Download")).clicked() {
                    acts.push(Act::Download);
                }
                if ui.button("New folder").clicked() {
                    acts.push(Act::Mkdir);
                }
                if ui.add_enabled(has_sel, egui::Button::new("🗑")).on_hover_text("Delete (Del)").clicked() {
                    acts.push(Act::Delete);
                }
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.checkbox(&mut settings.show_hidden, "hidden").changed() {
                    changed = true;
                }
            });
        });

        // Status line.
        if let Some(u) = &self.unavailable {
            ui.colored_label(Color32::LIGHT_RED, format!("File transfer unavailable: {u}"));
        } else if !connected {
            ui.weak("Not connected");
        } else if self.backend.is_none() || (self.loading && self.entries.is_empty()) {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.weak("Opening file session…");
            });
        } else if let Some(e) = &self.error {
            let e = e.clone();
            ui.horizontal(|ui| {
                ui.colored_label(Color32::LIGHT_RED, &e);
                if ui.small_button("✖").clicked() {
                    self.error = None;
                }
            });
        } else {
            ui.horizontal(|ui| {
                let n = self.view.len();
                let sel = self.selected.len();
                let mut s = format!("{n} items");
                if sel > 0 {
                    let bytes: u64 = self.selection().iter().filter(|e| !e.is_dir_like()).map(|e| e.size).sum();
                    s += &format!(" · {sel} selected ({})", human_size(bytes));
                }
                ui.weak(s);
                if let Some(nt) = &self.note {
                    ui.weak(format!("· {nt}"));
                }
                if self.loading {
                    ui.spinner();
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if let Some(b) = self.backend {
                        ui.weak(b);
                    }
                });
            });
        }

        egui::TopBottomPanel::bottom("transfers")
            .resizable(true)
            .default_height(130.0)
            .min_height(60.0)
            .show_inside(ui, |ui| {
                if self.transfers_ui(ui, settings) {
                    changed = true;
                }
            });

        if ready || !self.entries.is_empty() {
            self.list_ui(ui, &mut acts);
        }
        self.apply(acts, settings);
        self.dialog_ui(ui.ctx());
        changed
    }

    fn list_ui(&mut self, ui: &mut egui::Ui, acts: &mut Vec<Act>) {
        let row_h = 20.0;
        let font = FontId::proportional(13.0);
        let mono = FontId::monospace(12.0);
        let w = ui.available_width();
        let (w_size, w_mod, w_perm) = (64.0, 116.0, 84.0);
        let narrow = w < 420.0;
        let w_name = if narrow { w - w_size } else { w - w_size - w_mod - w_perm }.max(60.0);
        let cols: Vec<(SortCol, &str, f32)> = if narrow {
            vec![(SortCol::Name, "Name", w_name), (SortCol::Size, "Size", w_size)]
        } else {
            vec![(SortCol::Name, "Name", w_name), (SortCol::Size, "Size", w_size), (SortCol::Modified, "Modified", w_mod), (SortCol::Perms, "Perms", w_perm)]
        };
        let text_col = ui.visuals().text_color();
        let weak_col = ui.visuals().weak_text_color();

        // Header.
        let (hr, _) = ui.allocate_exact_size(vec2(w, row_h), Sense::hover());
        let mut x = hr.left();
        for (col, label, cw) in &cols {
            let r = Rect::from_min_size(egui::pos2(x, hr.top()), vec2(*cw, row_h));
            let resp = ui.interact(r, ui.id().with(("hdr", *label)), Sense::click());
            if resp.hovered() {
                ui.painter().rect_filled(r, 2.0, ui.visuals().widgets.hovered.weak_bg_fill);
            }
            let arrow = if self.sort == *col { if self.asc { " ⏶" } else { " ⏷" } } else { "" };
            let (pos, align) = if *col == SortCol::Size { (r.right_center() - vec2(6.0, 0.0), Align2::RIGHT_CENTER) } else { (r.left_center() + vec2(4.0, 0.0), Align2::LEFT_CENTER) };
            ui.painter().text(pos, align, format!("{label}{arrow}"), font.clone(), weak_col);
            if resp.clicked() {
                if self.sort == *col {
                    self.asc = !self.asc;
                } else {
                    self.sort = *col;
                    self.asc = true;
                }
                self.rebuild_view();
            }
            x += cw;
        }
        ui.painter().hline(hr.x_range(), hr.bottom(), ui.visuals().widgets.noninteractive.bg_stroke);

        // Background: focus target for keyboard navigation, click-on-empty, context menu.
        let list_id = ui.id().with("file-list");
        let area = ui.available_rect_before_wrap();
        let bg = ui.interact(area, list_id, Sense::click());
        if bg.clicked() {
            self.selected.clear();
            bg.request_focus();
        }
        bg.context_menu(|ui| {
            if ui.button("Upload files…").clicked() {
                acts.push(Act::Upload);
                ui.close_menu();
            }
            if ui.button("Upload folder…").clicked() {
                acts.push(Act::UploadFolder);
                ui.close_menu();
            }
            if ui.button("New folder…").clicked() {
                acts.push(Act::Mkdir);
                ui.close_menu();
            }
            if ui.button("Open in terminal (cd)").clicked() {
                self.selected.clear();
                acts.push(Act::Cd);
                ui.close_menu();
            }
            if ui.button("Refresh").clicked() {
                acts.push(Act::Refresh);
                ui.close_menu();
            }
        });
        let focused = bg.has_focus();
        if focused {
            ui.memory_mut(|m| {
                m.set_focus_lock_filter(list_id, egui::EventFilter { tab: false, horizontal_arrows: true, vertical_arrows: true, escape: false })
            });
            ui.input_mut(|i| {
                if i.consume_key(Modifiers::NONE, Key::ArrowDown) {
                    acts.push(Act::Move(1));
                }
                if i.consume_key(Modifiers::NONE, Key::ArrowUp) {
                    acts.push(Act::Move(-1));
                }
                if i.consume_key(Modifiers::NONE, Key::Enter) {
                    if let Some(a) = self.anchor {
                        acts.push(Act::Open(a));
                    }
                }
                if i.consume_key(Modifiers::NONE, Key::Backspace) {
                    acts.push(Act::Up);
                }
                if i.consume_key(Modifiers::NONE, Key::Delete) && !self.selected.is_empty() {
                    acts.push(Act::Delete);
                }
                if i.consume_key(Modifiers::NONE, Key::F2) && self.selected.len() == 1 {
                    acts.push(Act::Rename);
                }
                if i.consume_key(Modifiers::NONE, Key::F5) {
                    acts.push(Act::Refresh);
                }
                if i.consume_key(Modifiers::CTRL, Key::A) {
                    acts.push(Act::SelectAll);
                }
            });
        }

        let up_row = self.path != "/" && !self.path.is_empty();
        let off = up_row as usize;
        let n = self.view.len() + off;
        let sel_fill = ui.visuals().selection.bg_fill;
        let hover_fill = ui.visuals().widgets.hovered.weak_bg_fill;
        let mut sa = egui::ScrollArea::vertical().id_salt("file-rows").auto_shrink([false, false]);
        if let Some(r) = self.scroll_to.take() {
            sa = sa.vertical_scroll_offset((r as f32 * row_h).max(0.0));
        }
        let entries = &self.entries;
        let view = &self.view;
        let selected = &self.selected;
        let anchor = self.anchor;
        sa.show_rows(ui, row_h, n, |ui, range| {
            for ri in range {
                let (rect, resp) = ui.allocate_exact_size(vec2(w, row_h), Sense::click());
                if up_row && ri == 0 {
                    if resp.hovered() {
                        ui.painter().rect_filled(rect, 0.0, hover_fill);
                    }
                    ui.painter().text(rect.left_center() + vec2(4.0, 0.0), Align2::LEFT_CENTER, "🗀  ..", font.clone(), weak_col);
                    if resp.double_clicked() {
                        acts.push(Act::Up);
                    } else if resp.clicked() {
                        bg.request_focus();
                    }
                    continue;
                }
                let vi = ri - off;
                let e = &entries[view[vi]];
                let is_sel = selected.contains(&e.name);
                if is_sel {
                    ui.painter().rect_filled(rect, 0.0, sel_fill);
                } else if resp.hovered() {
                    ui.painter().rect_filled(rect, 0.0, hover_fill);
                }
                if focused && anchor == Some(vi) {
                    ui.painter().rect_stroke(rect.shrink(0.5), 0.0, egui::Stroke::new(1.0_f32, weak_col));
                }
                let icon = match e.kind {
                    EntryKind::Dir => "🗀",
                    EntryKind::Link if e.link_dir => "🗀",
                    EntryKind::Link => "🔗",
                    EntryKind::File => "🗋",
                    EntryKind::Other => "⚙",
                };
                let mut x = rect.left();
                let name_rect = Rect::from_min_size(egui::pos2(x, rect.top()), vec2(w_name - 4.0, row_h));
                let color = if e.is_dir_like() { Color32::from_rgb(0x8c, 0xb4, 0xff) } else { text_col };
                let label = if e.kind == EntryKind::Link { format!("{icon}  {} ⤴", e.name) } else { format!("{icon}  {}", e.name) };
                ui.painter().with_clip_rect(name_rect).text(name_rect.left_center() + vec2(4.0, 0.0), Align2::LEFT_CENTER, label, font.clone(), color);
                x += w_name;
                let size = if e.is_dir_like() { String::new() } else { human_size(e.size) };
                ui.painter().text(egui::pos2(x + w_size - 6.0, rect.center().y), Align2::RIGHT_CENTER, size, font.clone(), weak_col);
                x += w_size;
                if !narrow {
                    ui.painter().text(egui::pos2(x + 4.0, rect.center().y), Align2::LEFT_CENTER, fmt_time(e.mtime), font.clone(), weak_col);
                    x += w_mod;
                    if e.perms != 0 {
                        ui.painter().text(egui::pos2(x + 4.0, rect.center().y), Align2::LEFT_CENTER, fmt_perms(e.perms, e.kind), mono.clone(), weak_col);
                    }
                }
                let resp = resp.on_hover_text_at_pointer(format!(
                    "{}\n{}{}",
                    e.name,
                    if e.is_dir_like() { "directory".to_string() } else { format!("{} bytes", e.size) },
                    if e.mtime.is_some() { format!(" · {}", fmt_time(e.mtime)) } else { String::new() }
                ));
                if resp.double_clicked() {
                    acts.push(Act::Open(vi));
                } else if resp.clicked() {
                    acts.push(Act::Click(vi, ui.input(|i| i.modifiers)));
                    bg.request_focus();
                }
                if resp.secondary_clicked() {
                    acts.push(Act::ContextOn(vi));
                    bg.request_focus();
                }
                resp.context_menu(|ui| {
                    if ui.button("⬇ Download").clicked() {
                        acts.push(Act::Download);
                        ui.close_menu();
                    }
                    if e.is_dir_like() && ui.button("Open in terminal (cd)").clicked() {
                        acts.push(Act::Cd);
                        ui.close_menu();
                    }
                    ui.separator();
                    if ui.button("Rename…  (F2)").clicked() {
                        acts.push(Act::Rename);
                        ui.close_menu();
                    }
                    if ui.button("Permissions…").clicked() {
                        acts.push(Act::Chmod);
                        ui.close_menu();
                    }
                    if ui.button("Copy path").clicked() {
                        acts.push(Act::CopyPath);
                        ui.close_menu();
                    }
                    ui.separator();
                    if ui.button("🗑 Delete…  (Del)").clicked() {
                        acts.push(Act::Delete);
                        ui.close_menu();
                    }
                });
            }
        });
    }

    fn apply(&mut self, acts: Vec<Act>, settings: &mut Settings) {
        for a in acts {
            match a {
                Act::Click(vi, m) => {
                    let name = self.entries[self.view[vi]].name.clone();
                    if m.shift {
                        let a = self.anchor.unwrap_or(vi);
                        if !m.ctrl {
                            self.selected.clear();
                        }
                        for i in a.min(vi)..=a.max(vi) {
                            self.selected.insert(self.entries[self.view[i]].name.clone());
                        }
                    } else if m.ctrl {
                        if !self.selected.remove(&name) {
                            self.selected.insert(name);
                        }
                        self.anchor = Some(vi);
                    } else {
                        self.selected.clear();
                        self.selected.insert(name);
                        self.anchor = Some(vi);
                    }
                }
                Act::ContextOn(vi) => {
                    let name = self.entries[self.view[vi]].name.clone();
                    if !self.selected.contains(&name) {
                        self.selected.clear();
                        self.selected.insert(name);
                    }
                    self.anchor = Some(vi);
                }
                Act::Move(d) => {
                    if self.view.is_empty() {
                        continue;
                    }
                    let cur = self.anchor.map(|a| a as isize).unwrap_or(-1);
                    let next = (cur + d).clamp(0, self.view.len() as isize - 1) as usize;
                    self.anchor = Some(next);
                    self.selected.clear();
                    self.selected.insert(self.entries[self.view[next]].name.clone());
                    self.scroll_to = Some(next.saturating_sub(5));
                }
                Act::SelectAll => {
                    self.selected = self.view.iter().map(|&i| self.entries[i].name.clone()).collect();
                }
                Act::Open(vi) => {
                    let e = &self.entries[self.view[vi]];
                    if e.is_dir_like() {
                        let p = self.full(&e.name);
                        self.go(p);
                    } else {
                        self.selected.clear();
                        self.selected.insert(e.name.clone());
                        self.download_selection(settings.download_dir.clone());
                    }
                }
                Act::Up => {
                    let p = session::parent(&self.path);
                    self.go(p);
                }
                Act::Refresh => self.refresh(),
                Act::Download => self.download_selection(settings.download_dir.clone()),
                Act::Upload => {
                    if let Some(files) = rfd::FileDialog::new().set_title("Upload files").pick_files() {
                        self.upload(files);
                    }
                }
                Act::UploadFolder => {
                    if let Some(dir) = rfd::FileDialog::new().set_title("Upload folder").pick_folder() {
                        self.upload(vec![dir]);
                    }
                }
                Act::Mkdir => self.dialog = Some(Dialog::Mkdir(String::new())),
                Act::Rename => {
                    if let Some(e) = self.selection().first() {
                        self.dialog = Some(Dialog::Rename { from: e.name.clone(), name: e.name.clone() });
                    }
                }
                Act::Delete => {
                    let paths: Vec<String> = self.selection().iter().map(|e| self.full(&e.name)).collect();
                    if !paths.is_empty() {
                        self.dialog = Some(Dialog::Delete(paths));
                    }
                }
                Act::Chmod => {
                    let sel = self.selection();
                    if let Some(first) = sel.first() {
                        let mode = first.perms;
                        let paths = sel.iter().map(|e| self.full(&e.name)).collect();
                        self.dialog = Some(Dialog::Chmod { paths, mode });
                    }
                }
                Act::CopyPath => {
                    let text = self.selection().iter().map(|e| self.full(&e.name)).collect::<Vec<_>>().join("\n");
                    if let Ok(mut cb) = arboard::Clipboard::new() {
                        let _ = cb.set_text(text);
                    }
                }
                Act::Cd => {
                    let target = match self.selection().first() {
                        Some(e) if e.is_dir_like() => self.full(&e.name),
                        _ => self.path.clone(),
                    };
                    self.out.push(Out::Shell(format!("cd {}\r", quote(&target))));
                }
            }
        }
    }

    fn dialog_ui(&mut self, ctx: &egui::Context) {
        let Some(d) = &mut self.dialog else { return };
        let mut close = false;
        let mut req = None;
        let title = match d {
            Dialog::Mkdir(_) => "New folder",
            Dialog::Rename { .. } => "Rename",
            Dialog::Delete(_) => "Delete",
            Dialog::Chmod { .. } => "Permissions",
        };
        egui::Window::new(title).collapsible(false).resizable(false).anchor(Align2::CENTER_CENTER, [0.0, 0.0]).show(ctx, |ui| {
            let enter = ui.input(|i| i.key_pressed(Key::Enter));
            let esc = ui.input(|i| i.key_pressed(Key::Escape));
            let mut ok = false;
            match d {
                Dialog::Mkdir(name) => {
                    ui.label(format!("in {}", self.path));
                    let r = ui.add(egui::TextEdit::singleline(name).desired_width(300.0));
                    if !r.has_focus() && name.is_empty() {
                        r.request_focus();
                    }
                    ok = enter && !name.trim().is_empty();
                    ui.horizontal(|ui| {
                        ok |= ui.add_enabled(!name.trim().is_empty(), egui::Button::new("Create")).clicked();
                        close |= ui.button("Cancel").clicked();
                    });
                    if ok {
                        req = Some(FileReq::Mkdir { path: session::join(&self.path, name.trim()) });
                    }
                }
                Dialog::Rename { from, name } => {
                    let r = ui.add(egui::TextEdit::singleline(name).desired_width(300.0));
                    if !r.has_focus() && name == from {
                        r.request_focus();
                    }
                    let valid = !name.trim().is_empty() && name != from;
                    ok = enter && valid;
                    ui.horizontal(|ui| {
                        ok |= ui.add_enabled(valid, egui::Button::new("Rename")).clicked();
                        close |= ui.button("Cancel").clicked();
                    });
                    if ok {
                        // A name containing '/' is a move relative to the current directory (or absolute).
                        let to = if name.starts_with('/') { name.clone() } else { session::join(&self.path, name.trim()) };
                        req = Some(FileReq::Rename { from: session::join(&self.path, from), to });
                    }
                }
                Dialog::Delete(paths) => {
                    ui.label(format!("Delete {} item(s)? Folders are deleted with all their contents.", paths.len()));
                    for p in paths.iter().take(8) {
                        ui.monospace(p);
                    }
                    if paths.len() > 8 {
                        ui.weak(format!("… and {} more", paths.len() - 8));
                    }
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ok = ui.button(RichText::new("Delete").color(Color32::LIGHT_RED)).clicked();
                        close |= ui.button("Cancel").clicked();
                    });
                    if ok {
                        req = Some(FileReq::Delete { paths: paths.clone() });
                    }
                }
                Dialog::Chmod { paths, mode } => {
                    if paths.len() == 1 {
                        ui.monospace(&paths[0]);
                    } else {
                        ui.label(format!("{} items", paths.len()));
                    }
                    egui::Grid::new("chmod").num_columns(4).show(ui, |ui| {
                        ui.label("");
                        ui.label("read");
                        ui.label("write");
                        ui.label("exec");
                        ui.end_row();
                        for (who, shift) in [("owner", 6), ("group", 3), ("others", 0)] {
                            ui.label(who);
                            for bit in [4u32, 2, 1] {
                                let mask = bit << shift;
                                let mut on = *mode & mask != 0;
                                if ui.checkbox(&mut on, "").changed() {
                                    *mode = if on { *mode | mask } else { *mode & !mask };
                                }
                            }
                            ui.end_row();
                        }
                    });
                    ui.monospace(format!("{:04o}  {}", *mode & 0o7777, fmt_perms(*mode, EntryKind::File)));
                    ui.horizontal(|ui| {
                        ok = ui.button("Apply").clicked() || enter;
                        close |= ui.button("Cancel").clicked();
                    });
                    if ok {
                        for p in paths.iter() {
                            self.out.push(Out::Req(FileReq::Chmod { path: p.clone(), mode: *mode }));
                        }
                        close = true;
                    }
                }
            }
            close |= esc || ok;
        });
        if let Some(r) = req {
            self.loading = true;
            self.out.push(Out::Req(r));
        }
        if close {
            self.dialog = None;
        }
    }

    /// Returns true if settings changed.
    fn transfers_ui(&mut self, ui: &mut egui::Ui, settings: &mut Settings) -> bool {
        let mut changed = false;
        ui.add_space(2.0);
        ui.horizontal(|ui| {
            let active = self.active_transfers();
            ui.strong(if active > 0 { format!("Transfers · {active} active") } else { "Transfers".to_string() });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("Clear finished").clicked() {
                    self.transfers.retain(|t| t.active());
                }
            });
        });
        ui.horizontal(|ui| {
            ui.weak("Downloads to");
            let d = settings.download_dir.display().to_string();
            if ui.link(&d).on_hover_text("Open in Explorer").clicked() {
                open_in_explorer(&settings.download_dir, false);
            }
            if ui.small_button("Change…").clicked() {
                if let Some(dir) = rfd::FileDialog::new().set_directory(&settings.download_dir).pick_folder() {
                    settings.download_dir = dir;
                    changed = true;
                }
            }
        });
        ui.separator();
        let mut remove = None;
        egui::ScrollArea::vertical().id_salt("xfers").auto_shrink([false, false]).stick_to_bottom(true).show(ui, |ui| {
            if self.transfers.is_empty() {
                ui.weak("Nothing yet. Drop files on the window to upload; double-click a remote file to download.");
            }
            for t in &self.transfers {
                ui.horizontal(|ui| {
                    let arrow = if t.upload { "⬆" } else { "⬇" };
                    ui.label(RichText::new(format!("{arrow} {}", t.name)).strong());
                    ui.weak(format!("➡ {}", t.dest));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if t.active() {
                            if ui.small_button("✖").on_hover_text("Cancel").clicked() {
                                t.cancel.store(true, Ordering::Relaxed);
                            }
                        } else {
                            if ui.small_button("✖").on_hover_text("Remove from list").clicked() {
                                remove = Some(t.id);
                            }
                            if !t.upload && t.state == XState::Done && ui.small_button("🗀").on_hover_text("Show in Explorer").clicked() {
                                open_in_explorer(&PathBuf::from(&t.dest).join(&t.name), true);
                            }
                        }
                    });
                });
                match &t.state {
                    XState::Queued => {
                        ui.weak("queued");
                    }
                    XState::Running => {
                        let frac = if t.total > 0 { t.done as f32 / t.total as f32 } else { 0.0 };
                        let mut text = format!("{} / {}", human_size(t.done), if t.total > 0 { human_size(t.total) } else { "?".into() });
                        if t.speed > 0.0 {
                            text += &format!(" · {}/s", human_size(t.speed as u64));
                            if t.total > t.done {
                                let eta = (t.total - t.done) as f64 / t.speed;
                                text += &format!(" · {}", fmt_dur(eta));
                            }
                        }
                        ui.add(egui::ProgressBar::new(frac).text(text).desired_height(14.0));
                        if !t.file.is_empty() {
                            ui.weak(&t.file);
                        }
                    }
                    XState::Done => {
                        let secs = t.took.map(|d| d.as_secs_f64()).unwrap_or(0.0);
                        let rate = if secs > 0.05 { format!(" · {}/s", human_size((t.done as f64 / secs) as u64)) } else { String::new() };
                        ui.colored_label(Color32::from_rgb(0x6a, 0xc0, 0x6a), format!("✔ {} in {}{rate}", human_size(t.done), fmt_dur(secs)));
                    }
                    XState::Failed(e) => {
                        let color = if e == "cancelled" { Color32::GRAY } else { Color32::LIGHT_RED };
                        ui.colored_label(color, format!("✖ {e}"));
                    }
                }
                ui.add_space(3.0);
            }
        });
        if let Some(id) = remove {
            self.transfers.retain(|t| t.id != id);
        }
        changed
    }
}

fn fmt_dur(secs: f64) -> String {
    let s = secs.round() as u64;
    if s < 60 {
        format!("{:.1}s", secs.max(0.0))
    } else if s < 3600 {
        format!("{}m{:02}s", s / 60, s % 60)
    } else {
        format!("{}h{:02}m", s / 3600, (s % 3600) / 60)
    }
}

fn open_in_explorer(path: &std::path::Path, select: bool) {
    #[cfg(windows)]
    {
        let mut cmd = std::process::Command::new("explorer");
        if select {
            cmd.arg(format!("/select,{}", path.display()));
        } else {
            cmd.arg(path);
        }
        let _ = cmd.spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let mut cmd = std::process::Command::new("open");
        if select {
            cmd.arg("-R");
        }
        let _ = cmd.arg(path).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let p = if select { path.parent().unwrap_or(path) } else { path };
        let _ = std::process::Command::new("xdg-open").arg(p).spawn();
    }
}
