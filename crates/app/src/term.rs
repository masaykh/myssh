//! Terminal widget: alacritty_terminal state machine + egui renderer + keyboard/mouse input.

use alacritty_terminal::event::{Event as TermEvent, EventListener};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Boundary, Column, Direction, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::search::{Match, RegexSearch};
use alacritty_terminal::term::test::TermSize;
use alacritty_terminal::term::{point_to_viewport, viewport_to_point, Config, Term, TermMode};
use alacritty_terminal::vte::ansi::{Color, CursorShape, NamedColor, Processor, Rgb};
use eframe::egui::{self, pos2, vec2, Color32, FontId, Key, Modifiers, PointerButton, Rect, Sense, Stroke};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct ListenerState {
    pty_write: Vec<u8>,
    title: Option<String>,
}

#[derive(Clone, Default)]
pub struct Listener(Arc<Mutex<ListenerState>>);

impl EventListener for Listener {
    fn send_event(&self, event: TermEvent) {
        let mut s = self.0.lock().unwrap();
        match event {
            TermEvent::PtyWrite(text) => s.pty_write.extend_from_slice(text.as_bytes()),
            TermEvent::Title(t) => s.title = Some(t),
            TermEvent::ResetTitle => s.title = Some(String::new()),
            _ => {}
        }
    }
}

// ───────────────────────────── color schemes ─────────────────────────────

pub struct Scheme {
    pub name: &'static str,
    pub bg: Rgb,
    pub fg: Rgb,
    pub cursor: Rgb,
    pub ansi: [Rgb; 16],
}

const fn rgb(r: u8, g: u8, b: u8) -> Rgb {
    Rgb { r, g, b }
}

const fn hex(v: u32) -> Rgb {
    rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)
}

const fn pal(v: [u32; 16]) -> [Rgb; 16] {
    let mut out = [rgb(0, 0, 0); 16];
    let mut i = 0;
    while i < 16 {
        out[i] = hex(v[i]);
        i += 1;
    }
    out
}

pub static SCHEMES: [Scheme; 4] = [
    Scheme {
        name: "Campbell",
        bg: hex(0x161618),
        fg: hex(0xcccccc),
        cursor: hex(0xe0e0e0),
        ansi: pal([
            0x0c0c0c, 0xc50f1f, 0x13a10e, 0xc19c00, 0x0037da, 0x881798, 0x3a96dd, 0xcccccc, 0x767676, 0xe74856, 0x16c60c, 0xf9f1a5, 0x3b78ff, 0xb4009e, 0x61d6d6, 0xf2f2f2,
        ]),
    },
    Scheme {
        name: "One Half Dark",
        bg: hex(0x282c34),
        fg: hex(0xdcdfe4),
        cursor: hex(0xa3b3cc),
        ansi: pal([
            0x282c34, 0xe06c75, 0x98c379, 0xe5c07b, 0x61afef, 0xc678dd, 0x56b6c2, 0xdcdfe4, 0x5a6374, 0xe06c75, 0x98c379, 0xe5c07b, 0x61afef, 0xc678dd, 0x56b6c2, 0xdcdfe4,
        ]),
    },
    Scheme {
        name: "Solarized Dark",
        bg: hex(0x002b36),
        fg: hex(0x839496),
        cursor: hex(0x93a1a1),
        ansi: pal([
            0x073642, 0xdc322f, 0x859900, 0xb58900, 0x268bd2, 0xd33682, 0x2aa198, 0xeee8d5, 0x002b36, 0xcb4b16, 0x586e75, 0x657b83, 0x839496, 0x6c71c4, 0x93a1a1, 0xfdf6e3,
        ]),
    },
    Scheme {
        name: "One Half Light",
        bg: hex(0xfafafa),
        fg: hex(0x383a42),
        cursor: hex(0x4f525d),
        ansi: pal([
            0x383a42, 0xe45649, 0x50a14f, 0xc18401, 0x0184bc, 0xa626a4, 0x0997b3, 0xfafafa, 0x4f525d, 0xdf6c75, 0x98c379, 0xe4c07a, 0x61afef, 0xc577dd, 0x56b5c1, 0xffffff,
        ]),
    },
];

pub fn scheme(name: &str) -> &'static Scheme {
    SCHEMES.iter().find(|s| s.name == name).unwrap_or(&SCHEMES[0])
}

impl Scheme {
    pub fn background(&self) -> Color32 {
        Color32::from_rgb(self.bg.r, self.bg.g, self.bg.b)
    }

    fn named(&self, n: NamedColor) -> Rgb {
        let i = n as usize;
        if i < 16 {
            return self.ansi[i];
        }
        match n {
            NamedColor::Background => self.bg,
            NamedColor::Foreground => self.fg,
            NamedColor::Cursor => self.cursor,
            NamedColor::BrightForeground => self.ansi[15],
            NamedColor::DimForeground => mix(self.fg, self.bg),
            NamedColor::DimBlack
            | NamedColor::DimRed
            | NamedColor::DimGreen
            | NamedColor::DimYellow
            | NamedColor::DimBlue
            | NamedColor::DimMagenta
            | NamedColor::DimCyan
            | NamedColor::DimWhite => mix(self.ansi[(i - NamedColor::DimBlack as usize) % 8], self.bg),
            _ => self.fg,
        }
    }

    fn indexed(&self, i: u8) -> Rgb {
        match i {
            0..=15 => self.ansi[i as usize],
            16..=231 => {
                let i = i - 16;
                let level = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
                rgb(level(i / 36), level((i / 6) % 6), level(i % 6))
            }
            _ => {
                let v = 8 + (i - 232) * 10;
                rgb(v, v, v)
            }
        }
    }

    /// OSC-set colors win, then the scheme.
    fn resolve(&self, color: Color, colors: &alacritty_terminal::term::color::Colors) -> Color32 {
        let c = match color {
            Color::Spec(c) => c,
            Color::Named(n) => colors[n].unwrap_or_else(|| self.named(n)),
            Color::Indexed(i) => colors[i as usize].unwrap_or_else(|| self.indexed(i)),
        };
        Color32::from_rgb(c.r, c.g, c.b)
    }
}

fn mix(a: Rgb, b: Rgb) -> Rgb {
    rgb(((a.r as u16 * 2 + b.r as u16) / 3) as u8, ((a.g as u16 * 2 + b.g as u16) / 3) as u8, ((a.b as u16 * 2 + b.b as u16) / 3) as u8)
}

/// Per-frame appearance settings.
pub struct Style<'a> {
    pub font_size: f32,
    pub scheme: &'a Scheme,
}

// ───────────────────────────── terminal ─────────────────────────────

pub struct Terminal {
    term: Term<Listener>,
    parser: Processor,
    listener: Listener,
    cols: u16,
    rows: u16,
    scroll_acc: f32,
    /// Find: compiled query and the current match.
    search: Option<(String, RegexSearch)>,
    found: Option<Match>,
    /// Mouse reporting: button held (xterm code) and last reported cell.
    mouse_down: Option<u8>,
    mouse_cell: Option<(usize, usize)>,
}

/// What the widget produced this frame.
#[derive(Default)]
pub struct Output {
    /// Bytes to send to the remote side.
    pub input: Vec<u8>,
    /// New size (cols, rows) if it changed.
    pub resized: Option<(u16, u16)>,
    /// The widget has keyboard focus.
    pub focused: bool,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum FindResult {
    Found,
    NotFound,
    BadQuery,
}

/// Plain-text search, case-insensitive unless the query has capitals.
fn search_pattern(query: &str) -> String {
    let mut p = String::new();
    if !query.chars().any(char::is_uppercase) {
        p.push_str("(?i)");
    }
    for c in query.chars() {
        if "\\.+*?()|[]{}^$#&-~".contains(c) {
            p.push('\\');
        }
        p.push(c);
    }
    p
}

impl Terminal {
    pub fn new() -> Self {
        let listener = Listener::default();
        let config = Config { scrolling_history: 10_000, ..Default::default() };
        let term = Term::new(config, &TermSize::new(80, 24), listener.clone());
        Self {
            term,
            parser: Processor::new(),
            listener,
            cols: 80,
            rows: 24,
            scroll_acc: 0.0,
            search: None,
            found: None,
            mouse_down: None,
            mouse_cell: None,
        }
    }

    pub fn size(&self) -> (u16, u16) {
        (self.cols, self.rows)
    }

    /// Feed remote output.
    pub fn feed(&mut self, bytes: &[u8]) {
        self.parser.advance(&mut self.term, bytes);
    }

    /// Replies generated by the emulator (device attributes, cursor reports…) to send back.
    pub fn take_replies(&self) -> Vec<u8> {
        std::mem::take(&mut self.listener.0.lock().unwrap().pty_write)
    }

    pub fn take_title(&self) -> Option<String> {
        self.listener.0.lock().unwrap().title.take()
    }

    /// Find the next (`backwards` = older) occurrence of `query` in screen + scrollback and scroll to it.
    pub fn find(&mut self, query: &str, backwards: bool) -> FindResult {
        if query.is_empty() {
            self.clear_find();
            return FindResult::NotFound;
        }
        if self.search.as_ref().map(|s| s.0.as_str()) != Some(query) {
            match RegexSearch::new(&search_pattern(query)) {
                Ok(r) => self.search = Some((query.to_string(), r)),
                Err(_) => {
                    self.search = None;
                    return FindResult::BadQuery;
                }
            }
            self.found = None;
        }
        let dir = if backwards { Direction::Left } else { Direction::Right };
        let origin = match (&self.found, backwards) {
            (Some(m), true) => m.start().sub(&self.term, Boundary::None, 1),
            (Some(m), false) => m.end().add(&self.term, Boundary::None, 1),
            (None, true) => Point::new(self.term.bottommost_line(), self.term.last_column()),
            (None, false) => Point::new(self.term.topmost_line(), Column(0)),
        };
        let regex = &mut self.search.as_mut().unwrap().1;
        match self.term.search_next(regex, origin, dir, Side::Left, None) {
            Some(m) => {
                self.term.scroll_to_point(*m.start());
                self.found = Some(m);
                FindResult::Found
            }
            None => {
                self.found = None;
                FindResult::NotFound
            }
        }
    }

    pub fn clear_find(&mut self) {
        self.search = None;
        self.found = None;
    }

    /// Visible screen as text (tests).
    #[cfg(test)]
    pub fn screen_text(&self) -> String {
        let mut s = String::new();
        let mut line = None;
        for c in self.term.renderable_content().display_iter {
            if line.is_some_and(|l| l != c.point.line) {
                s.push('\n');
            }
            line = Some(c.point.line);
            s.push(c.cell.c);
        }
        s
    }

    /// Size of one character cell in points.
    pub fn cell_size(ui: &egui::Ui, font_size: f32) -> (f32, f32) {
        let font = FontId::monospace(font_size);
        // Measure the cell width from a laid-out run rather than a single glyph: text runs are painted
        // as galleys whose per-glyph advance (after pixel rounding) can differ from `glyph_width`, which
        // made text drift away from the grid used for selection/mouse hit-testing on long lines.
        const PROBE: usize = 256;
        ui.fonts(|f| {
            let w = f.layout_no_wrap("M".repeat(PROBE), font.clone(), Color32::WHITE).size().x / PROBE as f32;
            (if w > 0.0 { w } else { f.glyph_width(&font, 'M') }, f.row_height(&font))
        })
    }

    /// Set the grid size; true if it changed.
    pub fn resize(&mut self, cols: u16, rows: u16) -> bool {
        let (cols, rows) = (cols.max(2), rows.max(1));
        if (cols, rows) == (self.cols, self.rows) {
            return false;
        }
        self.cols = cols;
        self.rows = rows;
        self.term.resize(TermSize::new(cols as usize, rows as usize));
        true
    }

    /// Fill the rest of `ui` and size the grid to fit.
    pub fn ui(&mut self, ui: &mut egui::Ui, focus: bool, style: &Style) -> Output {
        let rect = ui.available_rect_before_wrap();
        ui.advance_cursor_after_rect(rect);
        let id = ui.id().with("terminal");
        self.show(ui, rect, id, focus, style, None)
    }

    /// Draw into `rect`. `fixed` = grid size decided elsewhere (a tmux pane); otherwise it follows `rect`.
    pub fn show(&mut self, ui: &mut egui::Ui, rect: Rect, id: egui::Id, focus: bool, style: &Style, fixed: Option<(u16, u16)>) -> Output {
        let mut out = Output::default();
        let font = FontId::monospace(style.font_size);
        let (cw, ch) = Self::cell_size(ui, style.font_size);
        let resp = ui.interact(rect, id, Sense::click_and_drag());

        if focus || resp.clicked() || resp.drag_started() || resp.secondary_clicked() {
            resp.request_focus();
        }
        ui.memory_mut(|m| m.set_focus_lock_filter(id, egui::EventFilter { tab: true, horizontal_arrows: true, vertical_arrows: true, escape: true }));
        let has_focus = resp.has_focus();
        out.focused = has_focus;

        match fixed {
            Some((c, r)) => {
                self.resize(c, r);
            }
            None => {
                let cols = ((rect.width() / cw).floor() as u16).max(2);
                let rows = ((rect.height() / ch).floor() as u16).max(1);
                if self.resize(cols, rows) {
                    out.resized = Some((cols, rows));
                }
            }
        }
        let (cols, rows) = (self.cols, self.rows);

        let grid_cell = |pos: egui::Pos2| -> (usize, usize, f32) {
            let x = ((pos.x - rect.left()) / cw).max(0.0);
            let col = (x as usize).min(cols as usize - 1);
            let row = (((pos.y - rect.top()) / ch).max(0.0) as usize).min(rows as usize - 1);
            (col, row, x.fract())
        };

        // Apps that asked for the mouse (mc, htop, vim with mouse=a) get it; Shift overrides for local selection.
        let mode = *self.term.mode();
        let mouse_mode = mode.intersects(TermMode::MOUSE_MODE) && !ui.input(|i| i.modifiers.shift);
        if mouse_mode {
            self.report_mouse(ui, rect, mode, &grid_cell, &mut out.input);
        } else {
            self.mouse_down = None;
            let display_offset = self.term.grid().display_offset();
            let cell_at = |pos: egui::Pos2| -> (Point, Side) {
                let (col, row, frac) = grid_cell(pos);
                let side = if frac < 0.5 { Side::Left } else { Side::Right };
                (viewport_to_point(display_offset, Point::new(row, Column(col))), side)
            };
            if let Some(pos) = resp.interact_pointer_pos() {
                let (p, side) = cell_at(pos);
                if resp.triple_clicked() {
                    self.term.selection = Some(Selection::new(SelectionType::Lines, p, side));
                    self.copy_selection(ui);
                } else if resp.double_clicked() {
                    self.term.selection = Some(Selection::new(SelectionType::Semantic, p, side));
                    self.copy_selection(ui);
                } else if resp.drag_started_by(PointerButton::Primary) {
                    self.term.selection = Some(Selection::new(SelectionType::Simple, p, side));
                } else if resp.dragged_by(PointerButton::Primary) {
                    if let Some(sel) = &mut self.term.selection {
                        sel.update(p, side);
                    }
                } else if resp.clicked() {
                    self.term.selection = None;
                }
            }
            if resp.drag_stopped_by(PointerButton::Primary) {
                self.copy_selection(ui); // copy-on-select
            }
            if resp.secondary_clicked() {
                if let Some(text) = arboard::Clipboard::new().ok().and_then(|mut c| c.get_text().ok()) {
                    self.paste(&text, &mut out.input);
                }
            }
        }

        // Keyboard and wheel.
        let hover_cell = ui.input(|i| i.pointer.hover_pos()).filter(|p| rect.contains(*p)).map(|p| grid_cell(p));
        if has_focus {
            self.handle_input(ui, &mut out.input);
        }
        // Side-by-side panes: only the one under the pointer scrolls.
        if resp.hovered() || (has_focus && fixed.is_none()) {
            let wheel_cell = if mouse_mode { hover_cell.map(|(c, r, _)| (c, r)) } else { None };
            self.handle_scroll(ui, ch, mode, wheel_cell, &mut out.input);
        }
        if !out.input.is_empty() {
            self.term.scroll_display(Scroll::Bottom);
        }

        self.paint(ui, rect, &font, cw, ch, has_focus, style.scheme);
        out
    }

    fn report_mouse(&mut self, ui: &egui::Ui, rect: Rect, mode: TermMode, grid_cell: &dyn Fn(egui::Pos2) -> (usize, usize, f32), input: &mut Vec<u8>) {
        let events = ui.input(|i| i.events.clone());
        let mods = ui.input(|i| i.modifiers);
        for ev in events {
            match ev {
                egui::Event::PointerButton { pos, button, pressed, modifiers } => {
                    let b = match button {
                        PointerButton::Primary => 0,
                        PointerButton::Middle => 1,
                        PointerButton::Secondary => 2,
                        _ => continue,
                    };
                    if pressed && !rect.contains(pos) {
                        continue;
                    }
                    if !pressed && self.mouse_down != Some(b) {
                        continue;
                    }
                    let (col, row, _) = grid_cell(pos);
                    self.mouse_down = if pressed { Some(b) } else { None };
                    self.mouse_cell = Some((col, row));
                    input.extend(mouse_seq(mode, b, col, row, pressed, modifiers));
                }
                egui::Event::PointerMoved(pos) => {
                    let (col, row, _) = grid_cell(pos);
                    if self.mouse_cell == Some((col, row)) {
                        continue;
                    }
                    let code = match self.mouse_down {
                        Some(b) if mode.intersects(TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION) => 32 + b,
                        None if mode.contains(TermMode::MOUSE_MOTION) && rect.contains(pos) => 35,
                        _ => continue,
                    };
                    self.mouse_cell = Some((col, row));
                    input.extend(mouse_seq(mode, code, col, row, true, mods));
                }
                _ => {}
            }
        }
    }

    fn copy_selection(&self, ui: &egui::Ui) {
        if let Some(s) = self.term.selection_to_string().filter(|s| !s.is_empty()) {
            ui.ctx().copy_text(s);
        }
    }

    fn paste(&self, text: &str, input: &mut Vec<u8>) {
        let text = text.replace("\r\n", "\r").replace('\n', "\r");
        if self.term.mode().contains(TermMode::BRACKETED_PASTE) {
            input.extend_from_slice(b"\x1b[200~");
            input.extend_from_slice(text.replace('\x1b', "").as_bytes());
            input.extend_from_slice(b"\x1b[201~");
        } else {
            input.extend_from_slice(text.as_bytes());
        }
    }

    fn handle_scroll(&mut self, ui: &egui::Ui, ch: f32, mode: TermMode, mouse_cell: Option<(usize, usize)>, input: &mut Vec<u8>) {
        // Ctrl+wheel is font zoom (handled by the app).
        let (dy, ctrl) = ui.input(|i| (i.raw_scroll_delta.y, i.modifiers.ctrl));
        if dy == 0.0 || ctrl {
            return;
        }
        self.scroll_acc += dy / ch;
        let lines = self.scroll_acc.trunc() as i32;
        if lines == 0 {
            return;
        }
        self.scroll_acc -= lines as f32;
        if let Some((col, row)) = mouse_cell {
            let b = if lines > 0 { 64 } else { 65 };
            for _ in 0..lines.abs() {
                input.extend(mouse_seq(mode, b, col, row, true, Modifiers::NONE));
            }
        } else if mode.contains(TermMode::ALT_SCREEN) {
            // Full-screen apps without mouse support (less, man): emulate with arrow keys.
            let seq: &[u8] = if lines > 0 { b"\x1bOA" } else { b"\x1bOB" };
            for _ in 0..lines.abs() * 3 {
                input.extend_from_slice(seq);
            }
        } else {
            self.term.scroll_display(Scroll::Delta(lines * 3));
        }
    }

    fn handle_input(&mut self, ui: &egui::Ui, input: &mut Vec<u8>) {
        let (events, mods) = ui.input(|i| (i.events.clone(), i.modifiers));
        let app_cursor = self.term.mode().contains(TermMode::APP_CURSOR);
        for ev in events {
            match ev {
                egui::Event::Text(t) => {
                    if mods.alt && !mods.ctrl {
                        input.push(0x1b);
                    }
                    input.extend_from_slice(t.as_bytes());
                }
                egui::Event::Copy => {
                    if self.term.selection_to_string().is_some_and(|s| !s.is_empty()) {
                        self.copy_selection(ui);
                        self.term.selection = None;
                    } else {
                        input.push(0x03); // Ctrl+C
                    }
                }
                // IME composition (CJK input methods, the Win+. emoji picker) delivers its result here.
                egui::Event::Ime(egui::ImeEvent::Commit(t)) => input.extend_from_slice(t.as_bytes()),
                egui::Event::Cut => input.push(0x18), // Ctrl+X
                egui::Event::Paste(text) => self.paste(&text, input),
                #[allow(unused_variables)]
                egui::Event::Key { key, physical_key, pressed: true, modifiers, .. } => {
                    // Shift+PageUp/Down scrolls local history.
                    if modifiers.shift && !modifiers.ctrl && matches!(key, Key::PageUp | Key::PageDown) {
                        let page = self.rows as i32 - 1;
                        self.term.scroll_display(Scroll::Delta(if key == Key::PageUp { page } else { -page }));
                        continue;
                    }
                    // AltGr arrives as Ctrl+Alt and egui drops its text; ask the keyboard layout instead.
                    #[cfg(windows)]
                    if modifiers.ctrl && modifiers.alt {
                        if let Some(s) = physical_key.and_then(|k| altgr::text(k, modifiers.shift, None)) {
                            input.extend_from_slice(s.as_bytes());
                            continue;
                        }
                    }
                    if let Some(bytes) = key_bytes(key, modifiers, app_cursor) {
                        input.extend_from_slice(&bytes);
                    }
                }
                _ => {}
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint(&self, ui: &egui::Ui, rect: Rect, font: &FontId, cw: f32, ch: f32, focused: bool, scheme: &Scheme) {
        let painter = ui.painter_at(rect);
        let content = self.term.renderable_content();
        let colors = content.colors;
        let default_bg = scheme.resolve(Color::Named(NamedColor::Background), colors);
        painter.rect_filled(rect, 0.0, default_bg);

        let cell_rect = |line: usize, col: usize, width: usize| {
            Rect::from_min_size(pos2(rect.left() + col as f32 * cw, rect.top() + line as f32 * ch), vec2(cw * width as f32, ch))
        };

        struct Run {
            line: usize,
            col: usize,
            text: String,
            color: Color32,
            underline: bool,
        }
        let mut runs: Vec<Run> = Vec::new();
        struct Glyph {
            line: usize,
            col: usize,
            width: usize,
            text: String,
            color: Color32,
            underline: bool,
        }
        let mut glyphs: Vec<Glyph> = Vec::new();
        let selection = content.selection;
        let found = self.found.clone();

        for indexed in content.display_iter {
            let cell = indexed.cell;
            if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                continue;
            }
            let Some(vp) = point_to_viewport(content.display_offset, indexed.point) else { continue };
            let (line, col) = (vp.line, vp.column.0);

            let mut fg_c = cell.fg;
            if cell.flags.contains(Flags::BOLD) {
                if let Color::Named(n) = fg_c {
                    if (n as usize) < 8 {
                        fg_c = Color::Named(n.to_bright());
                    }
                }
            }
            let mut fg = scheme.resolve(fg_c, colors);
            let mut bg = scheme.resolve(cell.bg, colors);
            if cell.flags.contains(Flags::DIM) {
                fg = fg.gamma_multiply(0.66);
            }
            let mut inverse = cell.flags.contains(Flags::INVERSE);
            if selection.is_some_and(|s| s.contains(indexed.point)) {
                inverse = !inverse;
            }
            if inverse {
                std::mem::swap(&mut fg, &mut bg);
            }
            if found.as_ref().is_some_and(|m| m.contains(&indexed.point)) {
                bg = Color32::from_rgb(0xff, 0xc8, 0x3d);
                fg = Color32::BLACK;
            }
            let width = if cell.flags.contains(Flags::WIDE_CHAR) { 2 } else { 1 };
            if bg != default_bg {
                painter.rect_filled(cell_rect(line, col, width), 0.0, bg);
            }
            if cell.flags.contains(Flags::HIDDEN) || cell.c == ' ' || cell.c == '\0' {
                continue;
            }
            let underline = cell.flags.intersects(Flags::ALL_UNDERLINES);
            // ASCII is batched into runs; anything else (or ASCII with combining marks / a keycap) is placed
            // in its own cells for exact alignment.
            let zw = cell.zerowidth();
            if cell.c.is_ascii() && zw.is_none() {
                if let Some(r) = runs.last_mut() {
                    if r.line == line && r.col + r.text.len() == col && r.color == fg && r.underline == underline {
                        r.text.push(cell.c);
                        continue;
                    }
                }
                runs.push(Run { line, col, text: cell.c.to_string(), color: fg, underline });
            } else {
                let mut text = cell.c.to_string();
                text.extend(zw.into_iter().flatten());
                glyphs.push(Glyph { line, col, width, text, color: fg, underline });
            }
        }

        // Multi-part emoji (ZWJ sequences, skin tones, flags) span several cells, as the remote side counts
        // them; drawn as one picture over those cells when the emoji font joins them.
        let ppp = ui.ctx().pixels_per_point();
        let mut i = 0;
        while i < glyphs.len() {
            let mut j = i + 1;
            let mut text = glyphs[i].text.clone();
            while j < glyphs.len() && glyphs[j].line == glyphs[i].line && glyphs[j].col == glyphs[j - 1].col + glyphs[j - 1].width && joins(&text, &glyphs[j].text) {
                text.push_str(&glyphs[j].text);
                j += 1;
            }
            let (first, last) = (&glyphs[i], &glyphs[j - 1]);
            let span = cell_rect(first.line, first.col, last.col + last.width - first.col);
            let tex = if crate::emoji::wants_color(&text) {
                crate::emoji::texture(ui.ctx(), &text, (span.width() * ppp).round() as u32, (span.height() * ppp).round() as u32)
            } else {
                None
            };
            let parts: &[Glyph] = &glyphs[i..j];
            match tex {
                Some(t) => {
                    painter.image(t.id(), span, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
                }
                // Not joined: each part on its own (colour emoji where possible).
                None if parts.len() > 1 => {
                    for g in parts {
                        let r = cell_rect(g.line, g.col, g.width);
                        match crate::emoji::wants_color(&g.text).then(|| crate::emoji::texture(ui.ctx(), &g.text, (r.width() * ppp).round() as u32, (r.height() * ppp).round() as u32)).flatten() {
                            Some(t) => {
                                painter.image(t.id(), r, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
                            }
                            None => {
                                painter.text(r.center(), egui::Align2::CENTER_CENTER, g.text.trim_end_matches('\u{200D}'), font.clone(), g.color);
                            }
                        }
                    }
                }
                None => {
                    painter.text(span.center(), egui::Align2::CENTER_CENTER, &text, font.clone(), first.color);
                }
            }
            for g in parts.iter().filter(|g| g.underline) {
                let r = cell_rect(g.line, g.col, g.width);
                painter.hline(r.x_range(), r.bottom() - 1.0, Stroke::new(1.0_f32, g.color));
            }
            i = j;
        }
        for r in runs {
            let pos = pos2(rect.left() + r.col as f32 * cw, rect.top() + r.line as f32 * ch);
            painter.text(pos, egui::Align2::LEFT_TOP, &r.text, font.clone(), r.color);
            if r.underline {
                let y = pos.y + ch - 1.0;
                painter.hline(pos.x..=pos.x + cw * r.text.len() as f32, y, Stroke::new(1.0_f32, r.color));
            }
        }

        // Cursor.
        let cursor = content.cursor;
        if focused {
            // Enables the OS input method while the terminal has focus and places its candidate window.
            let cursor_rect = point_to_viewport(content.display_offset, cursor.point).map_or(rect, |vp| cell_rect(vp.line, vp.column.0, 1));
            ui.ctx().output_mut(|o| o.ime = Some(egui::output::IMEOutput { rect, cursor_rect }));
        }
        if content.mode.contains(TermMode::SHOW_CURSOR) && cursor.shape != CursorShape::Hidden {
            if let Some(vp) = point_to_viewport(content.display_offset, cursor.point) {
                let r = cell_rect(vp.line, vp.column.0, 1);
                let c = scheme.resolve(Color::Named(NamedColor::Cursor), colors);
                let _ = match (focused, cursor.shape) {
                    (true, CursorShape::Beam) => painter.rect_filled(Rect::from_min_size(r.min, vec2(2.0, ch)), 0.0, c),
                    (true, CursorShape::Underline) => painter.rect_filled(Rect::from_min_size(pos2(r.left(), r.bottom() - 2.0), vec2(cw, 2.0)), 0.0, c),
                    (true, _) => painter.rect_filled(r, 0.0, c.gamma_multiply(0.6)),
                    (false, _) => painter.rect_stroke(r.shrink(0.5), 0.0, Stroke::new(1.0_f32, c)),
                };
            }
        }
    }
}

/// xterm mouse report for button code `b` at 0-based cell (col, row).
fn mouse_seq(mode: TermMode, b: u8, col: usize, row: usize, pressed: bool, m: Modifiers) -> Vec<u8> {
    let mods = 4 * (m.shift as u8) + 8 * (m.alt as u8) + 16 * (m.ctrl as u8);
    let (x, y) = (col + 1, row + 1);
    if mode.contains(TermMode::SGR_MOUSE) {
        return format!("\x1b[<{};{x};{y}{}", b + mods, if pressed { 'M' } else { 'm' }).into_bytes();
    }
    // Legacy X10/normal encoding: release has no button number.
    let code = if pressed { b + mods } else { 3 + mods + (b & !3 & !64) };
    let mut v = b"\x1b[M".to_vec();
    v.push(32 + code);
    for c in [x, y] {
        if mode.contains(TermMode::UTF8_MOUSE) {
            let mut buf = [0u8; 4];
            v.extend_from_slice(char::from_u32(32 + c as u32).unwrap_or(' ').encode_utf8(&mut buf).as_bytes());
        } else if c <= 223 {
            v.push(32 + c as u8);
        } else {
            return Vec::new(); // can't encode; xterm drops these too
        }
    }
    v
}

/// xterm-style key encoding.
fn key_bytes(key: Key, m: Modifiers, app_cursor: bool) -> Option<Vec<u8>> {
    let mod_param = 1 + (m.shift as u8) + 2 * (m.alt as u8) + 4 * (m.ctrl as u8);
    let csi_mod = |final_: char| -> Vec<u8> {
        if mod_param > 1 {
            format!("\x1b[1;{mod_param}{final_}").into_bytes()
        } else if app_cursor {
            format!("\x1bO{final_}").into_bytes()
        } else {
            format!("\x1b[{final_}").into_bytes()
        }
    };
    let tilde = |n: u8| -> Vec<u8> {
        if mod_param > 1 {
            format!("\x1b[{n};{mod_param}~").into_bytes()
        } else {
            format!("\x1b[{n}~").into_bytes()
        }
    };
    let ss3 = |c: char| -> Vec<u8> {
        if mod_param > 1 {
            format!("\x1b[1;{mod_param}{c}").into_bytes()
        } else {
            format!("\x1bO{c}").into_bytes()
        }
    };
    Some(match key {
        Key::Enter => b"\r".to_vec(),
        Key::Tab if m.shift => b"\x1b[Z".to_vec(),
        Key::Tab => b"\t".to_vec(),
        Key::Backspace if m.ctrl => b"\x08".to_vec(),
        Key::Backspace if m.alt => b"\x1b\x7f".to_vec(),
        Key::Backspace => b"\x7f".to_vec(),
        Key::Escape => b"\x1b".to_vec(),
        Key::ArrowUp => csi_mod('A'),
        Key::ArrowDown => csi_mod('B'),
        Key::ArrowRight => csi_mod('C'),
        Key::ArrowLeft => csi_mod('D'),
        Key::Home => csi_mod('H'),
        Key::End => csi_mod('F'),
        Key::Insert => tilde(2),
        Key::Delete => tilde(3),
        Key::PageUp => tilde(5),
        Key::PageDown => tilde(6),
        Key::F1 => ss3('P'),
        Key::F2 => ss3('Q'),
        Key::F3 => ss3('R'),
        Key::F4 => ss3('S'),
        Key::F5 => tilde(15),
        Key::F6 => tilde(17),
        Key::F7 => tilde(18),
        Key::F8 => tilde(19),
        Key::F9 => tilde(20),
        Key::F10 => tilde(21),
        Key::F11 => tilde(23),
        Key::F12 => tilde(24),
        _ if m.ctrl && !m.shift => {
            // Ctrl+letter and the classic Ctrl+symbol control codes.
            let name = key.name();
            let c = name.chars().next()?;
            let code = match (name.len(), c) {
                (1, 'A'..='Z') => c as u8 - b'A' + 1,
                _ => match key {
                    Key::Space => 0,
                    Key::OpenBracket => 0x1b,
                    Key::Backslash => 0x1c,
                    Key::CloseBracket => 0x1d,
                    Key::Slash => 0x1f,
                    _ => return None,
                },
            };
            let mut v = Vec::new();
            if m.alt {
                v.push(0x1b);
            }
            v.push(code);
            v
        }
        _ => return None,
    })
}

/// AltGr characters on Windows (egui-winit treats AltGr as Ctrl+Alt and drops the text).
#[cfg(windows)]
pub mod altgr {
    use eframe::egui::Key;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetKeyboardLayout, MapVirtualKeyExW, ToUnicodeEx, HKL, MAPVK_VSC_TO_VK_EX};

    /// Set-1 scancode of the key at this physical (US-layout-named) position.
    fn scancode(k: Key) -> Option<u32> {
        use Key::*;
        Some(match k {
            Num1 => 0x02,
            Num2 => 0x03,
            Num3 => 0x04,
            Num4 => 0x05,
            Num5 => 0x06,
            Num6 => 0x07,
            Num7 => 0x08,
            Num8 => 0x09,
            Num9 => 0x0a,
            Num0 => 0x0b,
            Minus => 0x0c,
            Equals => 0x0d,
            Q => 0x10,
            W => 0x11,
            E => 0x12,
            R => 0x13,
            T => 0x14,
            Y => 0x15,
            U => 0x16,
            I => 0x17,
            O => 0x18,
            P => 0x19,
            OpenBracket => 0x1a,
            CloseBracket => 0x1b,
            A => 0x1e,
            S => 0x1f,
            D => 0x20,
            F => 0x21,
            G => 0x22,
            H => 0x23,
            J => 0x24,
            K => 0x25,
            L => 0x26,
            Semicolon => 0x27,
            Quote => 0x28,
            Backtick => 0x29,
            Backslash => 0x2b,
            Z => 0x2c,
            X => 0x2d,
            C => 0x2e,
            V => 0x2f,
            B => 0x30,
            N => 0x31,
            M => 0x32,
            Comma => 0x33,
            Period => 0x34,
            Slash => 0x35,
            Space => 0x39,
            _ => return None,
        })
    }

    /// Text the layout produces for AltGr(+Shift)+key, if any. `layout` None = this thread's layout.
    pub fn text(k: Key, shift: bool, layout: Option<HKL>) -> Option<String> {
        let sc = scancode(k)?;
        unsafe {
            let hkl = layout.unwrap_or_else(|| GetKeyboardLayout(0));
            let vk = MapVirtualKeyExW(sc, MAPVK_VSC_TO_VK_EX, hkl);
            if vk == 0 {
                return None;
            }
            let mut state = [0u8; 256];
            for v in [0x11usize, 0x12, 0xa2, 0xa5] {
                state[v] = 0x80; // CONTROL, MENU, LCONTROL, RMENU = AltGr
            }
            if shift {
                state[0x10] = 0x80;
                state[0xa0] = 0x80;
            }
            let mut buf = [0u16; 8];
            // flags 4: don't touch the kernel's dead-key state.
            let n = ToUnicodeEx(vk, sc, state.as_ptr(), buf.as_mut_ptr(), buf.len() as i32, 4, hkl);
            if n <= 0 {
                return None;
            }
            let s = String::from_utf16_lossy(&buf[..n as usize]);
            // Control characters mean "no AltGr meaning" (Ctrl+Alt+letter); let the normal path handle it.
            (!s.chars().any(char::is_control)).then_some(s)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::LoadKeyboardLayoutW;

        fn layout(id: &str) -> HKL {
            let w: Vec<u16> = id.encode_utf16().chain([0]).collect();
            unsafe { LoadKeyboardLayoutW(w.as_ptr(), 0) }
        }

        #[test]
        fn german_and_polish_altgr() {
            let de = layout("00000407");
            assert_eq!(text(Key::Q, false, Some(de)).as_deref(), Some("@"));
            assert_eq!(text(Key::E, false, Some(de)).as_deref(), Some("€"));
            assert_eq!(text(Key::Num7, false, Some(de)).as_deref(), Some("{"));
            let pl = layout("00000415");
            assert_eq!(text(Key::A, false, Some(pl)).as_deref(), Some("ą"));
            assert_eq!(text(Key::A, true, Some(pl)).as_deref(), Some("Ą"));
            let us = layout("00000409");
            assert_eq!(text(Key::Q, false, Some(us)), None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mouse_encoding() {
        let sgr = TermMode::SGR_MOUSE | TermMode::MOUSE_REPORT_CLICK;
        assert_eq!(mouse_seq(sgr, 0, 4, 9, true, Modifiers::NONE), b"\x1b[<0;5;10M");
        assert_eq!(mouse_seq(sgr, 0, 4, 9, false, Modifiers::NONE), b"\x1b[<0;5;10m");
        assert_eq!(mouse_seq(sgr, 64, 0, 0, true, Modifiers::CTRL), b"\x1b[<80;1;1M");
        let x10 = TermMode::MOUSE_REPORT_CLICK;
        assert_eq!(mouse_seq(x10, 2, 0, 0, true, Modifiers::NONE), vec![0x1b, b'[', b'M', 34, 33, 33]);
        assert_eq!(mouse_seq(x10, 2, 0, 0, false, Modifiers::NONE), vec![0x1b, b'[', b'M', 35, 33, 33]);
    }

    #[test]
    fn emoji_sequences_group_across_cells() {
        use alacritty_terminal::index::Line;
        // Cell texts of row 0 as the painter sees them, then grouped with `joins`.
        let groups = |s: &str| -> Vec<String> {
            let mut t = Terminal::new();
            t.feed(s.as_bytes());
            let row = &t.term.grid()[Line(0)];
            let mut cells: Vec<String> = Vec::new();
            for c in 0..t.cols as usize {
                let cell = &row[Column(c)];
                if cell.flags.contains(Flags::WIDE_CHAR_SPACER) || cell.c == ' ' {
                    continue;
                }
                let mut text = cell.c.to_string();
                text.extend(cell.zerowidth().into_iter().flatten());
                cells.push(text);
            }
            let mut out: Vec<String> = Vec::new();
            for c in cells {
                match out.last_mut() {
                    Some(cur) if joins(cur, &c) => cur.push_str(&c),
                    _ => out.push(c),
                }
            }
            out
        };
        assert_eq!(groups("\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}"), ["\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}"]);
        assert_eq!(groups("\u{1F44D}\u{1F3FD}\u{1F44D}"), ["\u{1F44D}\u{1F3FD}", "\u{1F44D}"]);
        assert_eq!(groups("\u{1F1FA}\u{1F1E6}\u{1F1F5}\u{1F1F1}"), ["\u{1F1FA}\u{1F1E6}", "\u{1F1F5}\u{1F1F1}"]);
        assert_eq!(groups("1\u{FE0F}\u{20E3}"), ["1\u{FE0F}\u{20E3}"]);
        assert_eq!(groups("e\u{301}"), ["e\u{301}"]);
    }

    #[test]
    fn find_in_scrollback() {
        let mut t = Terminal::new();
        for i in 0..200 {
            t.feed(format!("line {i} {}\r\n", if i == 17 { "Needle here" } else { "hay" }).as_bytes());
        }
        assert_eq!(t.find("needle", true), FindResult::Found);
        assert_eq!(t.found.as_ref().unwrap().start().line.0, 17 - (200 + 1 - 24) as i32);
        assert_eq!(t.find("nothing-like-this", true), FindResult::NotFound);
        assert_eq!(t.find("a.b(c", true), FindResult::NotFound); // special chars are literal
        assert_eq!(search_pattern("Ab.c"), "Ab\\.c");
    }
}

/// Whether the cell text `next` continues the emoji sequence `cur` (built from preceding cells).
fn joins(cur: &str, next: &str) -> bool {
    let regional = |c: char| ('\u{1F1E6}'..='\u{1F1FF}').contains(&c);
    let Some(n) = next.chars().next() else { return false };
    cur.ends_with('\u{200D}')
        || ('\u{1F3FB}'..='\u{1F3FF}').contains(&n) // skin tone modifier
        || (regional(n) && cur.chars().count() == 1 && cur.chars().all(regional)) // second half of a flag
}
