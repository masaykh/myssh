//! Native tmux tab: a tmux control-mode client. tmux windows are shown as a strip of sub-tabs, panes
//! are laid out from tmux's layout strings, and each pane has its own terminal emulator (so scrollback,
//! selection and find are local). Keystrokes go back with `send-keys -H`.

use crate::term::{Style, Terminal};
use eframe::egui::{self, vec2, Color32, CursorIcon, Rect, Sense, Stroke};
use session::tmux_cc::{self, Msg, PaneGeom, PaneState, WindowInfo};
use std::collections::{HashMap, VecDeque};

/// Lines of history fetched when a pane is first shown.
const HISTORY: u32 = 5000;

/// What the next reply to one of our commands is for (tmux answers in order).
enum Pending {
    Ignore,
    Windows,
    State(u32),
    Capture(u32),
}

struct Pane {
    term: Terminal,
    /// Waiting for the initial capture: output until then is already part of it.
    capturing: bool,
    state: Option<PaneState>,
}

/// A border being dragged: resize pane `pane` to `size` cells along `horizontal` (= width).
struct Drag {
    pane: u32,
    horizontal: bool,
    sent: u16,
}

pub struct TmuxView {
    parser: tmux_cc::Parser,
    pending: VecDeque<Pending>,
    out: Vec<u8>,
    /// Sorted by index.
    windows: Vec<WindowInfo>,
    panes: HashMap<u32, Pane>,
    active_window: Option<u32>,
    windows_queued: bool,
    /// Something changed after the queued list-windows was sent: ask again when it answers.
    windows_dirty: bool,
    /// Last size sent with refresh-client.
    size: Option<(u16, u16)>,
    notes: Vec<String>,
    exit: Option<String>,
    /// Give this pane keyboard focus once it is on screen.
    focus_pane: Option<u32>,
    /// Give the active window's active pane focus once that window is known (e.g. after a strip click).
    refocus: bool,
    drag: Option<Drag>,
    session: String,
}

impl TmuxView {
    pub fn new() -> Self {
        let mut v = Self {
            parser: tmux_cc::Parser::new(),
            pending: VecDeque::new(),
            out: Vec::new(),
            windows: Vec::new(),
            panes: HashMap::new(),
            active_window: None,
            windows_queued: false,
            windows_dirty: false,
            size: None,
            notes: Vec::new(),
            exit: None,
            focus_pane: None,
            refocus: false,
            drag: None,
            session: String::new(),
        };
        v.queue_windows();
        v
    }

    /// The window list arrived: show panes instead of the connection console.
    pub fn attached(&self) -> bool {
        !self.windows.is_empty() && self.exit.is_none()
    }

    /// Control-mode commands to write to the channel.
    pub fn take_commands(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.out)
    }

    /// Text for the console: stray output (e.g. "tmux is not installed"), errors, exit reason.
    pub fn take_notes(&mut self) -> Vec<String> {
        std::mem::take(&mut self.notes)
    }

    /// Size of the tmux client in cells.
    pub fn size(&self) -> Option<(u16, u16)> {
        self.size
    }

    fn active(&self) -> Option<&WindowInfo> {
        self.windows.iter().find(|w| Some(w.id) == self.active_window)
    }

    fn active_pane(&self) -> Option<u32> {
        self.active().map(|w| w.active_pane)
    }

    /// The focused pane's terminal (for find).
    pub fn active_term_mut(&mut self) -> Option<&mut Terminal> {
        let p = self.active_pane()?;
        self.panes.get_mut(&p).map(|p| &mut p.term)
    }

    /// Type into the focused pane (e.g. a `cd` from the file browser).
    pub fn send_input(&mut self, bytes: &[u8]) {
        if let Some(p) = self.active_pane() {
            for c in tmux_cc::cmd_send_bytes(p, bytes) {
                self.cmd(&c, Pending::Ignore);
            }
        }
    }

    fn cmd(&mut self, c: &str, p: Pending) {
        self.out.extend_from_slice(c.as_bytes());
        self.out.push(b'\n');
        self.pending.push_back(p);
    }

    fn queue_windows(&mut self) {
        if self.windows_queued {
            self.windows_dirty = true;
        } else {
            self.windows_queued = true;
            self.cmd(tmux_cc::LIST_WINDOWS, Pending::Windows);
        }
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        for m in self.parser.feed(bytes) {
            match m {
                Msg::Output { pane, data } => {
                    if let Some(p) = self.panes.get_mut(&pane).filter(|p| !p.capturing) {
                        p.term.feed(&data);
                    }
                }
                Msg::Reply { ok, ours, lines } => {
                    if ours {
                        self.reply(ok, lines);
                    }
                }
                Msg::Notify { name, args } => self.notify(&name, &args),
                Msg::Exit(reason) => {
                    let r = reason.unwrap_or_else(|| "detached".into());
                    self.notes.push(format!("tmux: {r}"));
                    self.exit = Some(r);
                }
                Msg::Stray(l) => self.notes.push(String::from_utf8_lossy(&l).into_owned()),
            }
        }
    }

    fn reply(&mut self, ok: bool, lines: Vec<Vec<u8>>) {
        let Some(p) = self.pending.pop_front() else { return };
        if !ok {
            let text: Vec<String> = lines.iter().map(|l| String::from_utf8_lossy(l).into_owned()).collect();
            self.notes.push(format!("⚠ tmux: {}", text.join(" ")));
        }
        match p {
            Pending::Ignore => {}
            Pending::Windows => {
                self.windows_queued = false;
                if ok {
                    self.set_windows(tmux_cc::parse_windows(&lines));
                }
                if std::mem::take(&mut self.windows_dirty) {
                    self.queue_windows();
                }
            }
            Pending::State(id) => {
                if let Some(p) = self.panes.get_mut(&id) {
                    p.state = PaneState::parse(&lines);
                }
            }
            Pending::Capture(id) => {
                if let Some(p) = self.panes.get_mut(&id) {
                    p.capturing = false;
                    if ok {
                        let mut st = p.state.unwrap_or(PaneState { cursor_visible: true, ..Default::default() });
                        if st.height == 0 {
                            st.height = p.term.size().1;
                        }
                        p.term.feed(&st.replay(&lines));
                        let _ = p.term.take_replies();
                    }
                }
            }
        }
    }

    fn notify(&mut self, name: &str, args: &str) {
        let mut f = args.split(' ');
        match name {
            // %layout-change @win layout visible-layout flags
            "layout-change" => {
                let (Some(w), _, Some(vis)) = (f.next().and_then(|s| tmux_cc::parse_id(s, '@')), f.next(), f.next()) else { return };
                match (self.windows.iter_mut().find(|x| x.id == w), tmux_cc::parse_layout(vis)) {
                    (Some(win), Some(layout)) => {
                        win.layout = layout;
                        self.sync_panes();
                    }
                    _ => self.queue_windows(),
                }
            }
            // %window-pane-changed @win %pane
            "window-pane-changed" => {
                let (Some(w), Some(p)) = (f.next().and_then(|s| tmux_cc::parse_id(s, '@')), f.next().and_then(|s| tmux_cc::parse_id(s, '%'))) else { return };
                if let Some(win) = self.windows.iter_mut().find(|x| x.id == w) {
                    win.active_pane = p;
                    if Some(w) == self.active_window {
                        self.focus_pane = Some(p);
                    }
                }
            }
            // %session-window-changed $session @win
            "session-window-changed" => {
                if let Some(w) = f.nth(1).and_then(|s| tmux_cc::parse_id(s, '@')) {
                    self.active_window = Some(w);
                    self.focus_pane = None;
                    self.refocus = true;
                    if self.active().is_none() {
                        self.queue_windows();
                    }
                }
            }
            // %window-renamed @win name
            "window-renamed" => {
                if let Some(w) = f.next().and_then(|s| tmux_cc::parse_id(s, '@')) {
                    let name = args.split_once(' ').map(|x| x.1).unwrap_or("");
                    if let Some(win) = self.windows.iter_mut().find(|x| x.id == w) {
                        win.name = name.to_string();
                    }
                }
            }
            "session-changed" => {
                self.session = args.split_once(' ').map(|x| x.1.to_string()).unwrap_or_default();
                self.queue_windows();
            }
            "window-close" | "unlinked-window-close" => {
                if let Some(w) = f.next().and_then(|s| tmux_cc::parse_id(s, '@')) {
                    self.windows.retain(|x| x.id != w);
                    self.sync_panes();
                }
                self.queue_windows();
            }
            "window-add" => self.queue_windows(),
            _ => {}
        }
    }

    fn set_windows(&mut self, mut list: Vec<WindowInfo>) {
        list.sort_by_key(|w| w.index);
        let active = list.iter().find(|w| w.active).or(list.first()).map(|w| w.id);
        if self.active_window != active {
            self.active_window = active;
            self.focus_pane = None;
            self.refocus = true;
        }
        self.windows = list;
        self.sync_panes();
    }

    /// Create emulators for new panes (with their current content), resize the rest, drop gone ones.
    fn sync_panes(&mut self) {
        let geoms: Vec<PaneGeom> = self.windows.iter().flat_map(|w| w.layout.iter().copied()).collect();
        self.panes.retain(|id, _| geoms.iter().any(|g| g.id == *id));
        for g in geoms {
            match self.panes.get_mut(&g.id) {
                Some(p) => {
                    p.term.resize(g.w, g.h);
                }
                None => {
                    let mut term = Terminal::new();
                    term.resize(g.w, g.h);
                    self.panes.insert(g.id, Pane { term, capturing: true, state: None });
                    self.cmd(&tmux_cc::cmd_pane_state(g.id), Pending::State(g.id));
                    self.cmd(&format!("capture-pane -p -e -t %{} -S -{HISTORY}", g.id), Pending::Capture(g.id));
                }
            }
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, focus: bool, style: &Style) {
        self.strip(ui);
        let area = ui.available_rect_before_wrap();
        ui.advance_cursor_after_rect(area);
        let (cw, ch) = Terminal::cell_size(ui, style.font_size);
        let size = (((area.width() / cw).floor() as u16).max(10), ((area.height() / ch).floor() as u16).max(3));
        if self.size != Some(size) {
            self.size = Some(size);
            self.cmd(&format!("refresh-client -C {}x{}", size.0, size.1), Pending::Ignore);
        }
        let painter = ui.painter_at(area);
        painter.rect_filled(area, 0.0, style.scheme.background());

        let Some(win) = self.active().cloned() else { return };
        let cell = |x: u16, y: u16, w: u16, h: u16| Rect::from_min_size(area.min + vec2(x as f32 * cw, y as f32 * ch), vec2(w as f32 * cw, h as f32 * ch));
        let border = Color32::from_gray(110);
        let accent = Color32::from_rgb(0x5f, 0xc8, 0x7a);
        let many = win.layout.len() > 1;
        if std::mem::take(&mut self.refocus) {
            self.focus_pane = Some(win.active_pane);
        }
        // Focus a pane only once its emulator exists (notifications can name it before the layout does).
        let want = match self.focus_pane {
            Some(p) if win.layout.iter().any(|g| g.id == p) && self.panes.contains_key(&p) => self.focus_pane.take(),
            Some(_) => None,
            None => focus.then_some(win.active_pane),
        };
        let mut clicked = None;
        let mut input = Vec::new();
        for g in &win.layout {
            let Some(p) = self.panes.get_mut(&g.id) else { continue };
            let r = cell(g.x, g.y, g.w, g.h).intersect(area);
            let id = ui.id().with(("tmux-pane", g.id));
            let out = p.term.show(ui, r, id, want == Some(g.id), style, Some((g.w, g.h)));
            // tmux already answered the program's queries; the local emulator's replies would be duplicates.
            let _ = p.term.take_replies();
            let _ = p.term.take_title();
            if out.focused && g.id != win.active_pane {
                clicked = Some(g.id);
            }
            if !out.input.is_empty() {
                input.push((g.id, out.input));
            }
            if many {
                let c = if g.id == win.active_pane { accent } else { border };
                // Borders sit in the one-cell gaps tmux leaves between panes.
                if g.x > 0 {
                    let x = r.left() - cw / 2.0;
                    painter.vline(x, r.y_range(), Stroke::new(1.0_f32, c));
                }
                if g.y > 0 {
                    let y = r.top() - ch / 2.0;
                    painter.hline(r.x_range(), y, Stroke::new(1.0_f32, c));
                }
            }
        }
        for (pane, bytes) in input {
            for c in tmux_cc::cmd_send_bytes(pane, &bytes) {
                self.cmd(&c, Pending::Ignore);
            }
        }
        if let Some(p) = clicked {
            self.cmd(&format!("select-pane -t %{p}"), Pending::Ignore);
            if let Some(w) = self.windows.iter_mut().find(|w| w.id == win.id) {
                w.active_pane = p;
            }
        }
        if many {
            self.borders(ui, area, &win.layout, cw, ch);
        }
    }

    /// Drag the gap between panes to resize them (the pane left of / above the gap gets the new size).
    fn borders(&mut self, ui: &mut egui::Ui, area: Rect, layout: &[PaneGeom], cw: f32, ch: f32) {
        let pointer = ui.input(|i| i.pointer.interact_pos());
        for a in layout {
            for horizontal in [true, false] {
                // Gap right of (or below) pane a, as long as some pane starts just after it.
                let has_neighbor = layout.iter().any(|b| {
                    if horizontal {
                        b.x == a.x + a.w + 1 && b.y < a.y + a.h && a.y < b.y + b.h
                    } else {
                        b.y == a.y + a.h + 1 && b.x < a.x + a.w && a.x < b.x + b.w
                    }
                });
                if !has_neighbor {
                    continue;
                }
                let gap = if horizontal {
                    Rect::from_min_size(area.min + vec2((a.x + a.w) as f32 * cw, a.y as f32 * ch), vec2(cw, a.h as f32 * ch))
                } else {
                    Rect::from_min_size(area.min + vec2(a.x as f32 * cw, (a.y + a.h) as f32 * ch), vec2(a.w as f32 * cw, ch))
                };
                let resp = ui.interact(gap, ui.id().with(("tmux-gap", a.id, horizontal)), Sense::drag());
                if resp.hovered() || resp.dragged() {
                    ui.ctx().set_cursor_icon(if horizontal { CursorIcon::ResizeHorizontal } else { CursorIcon::ResizeVertical });
                }
                if resp.drag_started() {
                    self.drag = Some(Drag { pane: a.id, horizontal, sent: if horizontal { a.w } else { a.h } });
                }
                if resp.dragged() {
                    if let (Some(d), Some(pos)) = (&mut self.drag, pointer) {
                        if d.pane == a.id && d.horizontal == horizontal {
                            let size = if horizontal { ((pos.x - area.left()) / cw).round() - a.x as f32 } else { ((pos.y - area.top()) / ch).round() - a.y as f32 };
                            let size = size.max(1.0) as u16;
                            if size != d.sent {
                                d.sent = size;
                                let c = format!("resize-pane -t %{} -{} {size}", a.id, if horizontal { 'x' } else { 'y' });
                                self.cmd(&c, Pending::Ignore);
                            }
                        }
                    }
                }
                if resp.drag_stopped() {
                    self.drag = None;
                }
            }
        }
    }

    /// Window sub-tabs plus pane actions.
    fn strip(&mut self, ui: &mut egui::Ui) {
        let mut cmds: Vec<String> = Vec::new();
        let active_pane = self.active_pane();
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            for w in &self.windows {
                let active = Some(w.id) == self.active_window;
                let label = format!("{}: {}", w.index, w.name);
                let r = ui.selectable_label(active, label);
                if r.clicked() && !active {
                    cmds.push(format!("select-window -t @{}", w.id));
                }
                if r.middle_clicked() {
                    cmds.push(format!("kill-window -t @{}", w.id));
                }
                let n = w.layout.len();
                r.on_hover_text(format!("tmux session {} · window @{} · {n} pane{} · middle-click closes", self.session, w.id, if n == 1 { "" } else { "s" })).context_menu(|ui| {
                    if ui.button("Close window").clicked() {
                        cmds.push(format!("kill-window -t @{}", w.id));
                        ui.close_menu();
                    }
                });
            }
            if ui.small_button("+").on_hover_text("New tmux window").clicked() {
                cmds.push("new-window".into());
            }
            ui.separator();
            if let Some(p) = active_pane {
                for (label, hover, c) in [
                    ("Split right", "Split the focused pane side by side", format!("split-window -h -t %{p}")),
                    ("Split down", "Split the focused pane top and bottom", format!("split-window -v -t %{p}")),
                    ("Zoom", "Show only the focused pane (toggle)", format!("resize-pane -Z -t %{p}")),
                    ("Close pane", "End the focused pane and what runs in it", format!("kill-pane -t %{p}")),
                ] {
                    if ui.small_button(label).on_hover_text(hover).clicked() {
                        cmds.push(c);
                    }
                }
            }
        });
        // Buttons take keyboard focus when clicked: hand it back to the pane.
        if !cmds.is_empty() {
            self.refocus = true;
        }
        for c in cmds {
            self.cmd(&c, Pending::Ignore);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmds(v: &mut TmuxView) -> Vec<String> {
        String::from_utf8(v.take_commands()).unwrap().lines().map(String::from).collect()
    }

    #[test]
    fn attach_flow() {
        let mut v = TmuxView::new();
        assert_eq!(cmds(&mut v), vec![tmux_cc::LIST_WINDOWS.to_string()]);
        // The attach's own reply (flag 0) is not ours; then the window list.
        v.feed(b"%begin 1 1 0\n%end 1 1 0\n%session-changed $0 main\n");
        assert_eq!(v.session, "main");
        v.feed(b"%output %0 early\n%begin 1 2 1\n@0\t0\t1\t6b8b,100x30,0,0{50x30,0,0,0,49x30,51,0,1}\t%1\tbash\n%end 1 2 1\n");
        assert!(v.attached());
        assert_eq!(v.active_pane(), Some(1));
        let c = cmds(&mut v);
        // State+capture per new pane; session-changed arrived while list-windows was in flight ➡ asked again.
        assert!(c[0].starts_with("display -p -t %0") && c[1].starts_with("capture-pane -p -e -t %0"));
        assert!(c[2].starts_with("display -p -t %1") && c[3].starts_with("capture-pane -p -e -t %1"));
        assert_eq!(c[4], tmux_cc::LIST_WINDOWS);
        assert_eq!(v.panes[&0].term.size(), (50, 30));

        // Replies in that order.
        v.feed(b"%output %0 dropped-while-capturing\n");
        v.feed(b"%begin 1 4 1\n2,1,0,1,0,0,29,0,0,0,0,30\n%end 1 4 1\n%begin 1 5 1\nhello\nworld\n%end 1 5 1\n");
        assert!(!v.panes[&0].capturing && v.panes[&1].capturing);
        v.feed(b"%begin 1 6 1\n0,0,0,1,0,0,29,0,0,0,0,30\n%end 1 6 1\n%begin 1 7 1\n\n%end 1 7 1\n");
        v.feed(b"%begin 1 3 1\n@0\t0\t1\t6b8b,100x30,0,0{50x30,0,0,0,49x30,51,0,1}\t%1\tbash\n%end 1 3 1\n");
        assert!(!v.panes[&1].capturing && v.pending.is_empty());
        v.feed(b"%output %0 !\n");

        // Layout change shrinks pane 0; closing pane 1 drops it.
        v.feed(b"%layout-change @0 a87d,100x30,0,0,0 a87d,100x30,0,0,0 *\n");
        assert!(!v.panes.contains_key(&1));
        assert_eq!(v.panes[&0].term.size(), (100, 30));

        v.feed(b"%window-pane-changed @0 %0\n");
        assert_eq!(v.active_pane(), Some(0));
        v.send_input(b"ls\r");
        assert!(cmds(&mut v).iter().any(|c| c == "send-keys -t %0 -H 6c 73 0d"));

        v.feed(b"%exit\n");
        assert!(!v.attached());
        assert_eq!(v.take_notes(), vec!["tmux: detached".to_string()]);
    }

    /// Drives a real `tmux -C` in WSL (`cargo test -p myssh live_wsl -- --ignored --nocapture`).
    #[test]
    #[ignore]
    fn live_wsl() {
        use std::io::{Read, Write};
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};
        let sock = "myssh-live-test";
        let _ = Command::new("wsl").args(["-d", "Ubuntu-26.04", "--", "tmux", "-L", sock, "kill-server"]).output();
        let mut child = Command::new("wsl")
            .args(["-d", "Ubuntu-26.04", "--", "env", "PS1=$ ", "tmux", "-L", sock, "-u", "-C", "new-session", "-A", "-s", "live", "bash --norc"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("wsl");
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            let mut buf = [0u8; 65536];
            while let Ok(n) = stdout.read(&mut buf) {
                if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        let mut v = TmuxView::new();
        let mut step = |v: &mut TmuxView, what: &str, done: &dyn Fn(&mut TmuxView) -> bool| {
            let t0 = Instant::now();
            loop {
                let c = v.take_commands();
                if !c.is_empty() {
                    stdin.write_all(&c).unwrap();
                    stdin.flush().unwrap();
                }
                if done(v) {
                    eprintln!("ok: {what} ({} ms)", t0.elapsed().as_millis());
                    return;
                }
                if let Ok(d) = rx.recv_timeout(Duration::from_millis(50)) {
                    v.feed(&d);
                }
                for n in v.take_notes() {
                    eprintln!("note: {n}");
                }
                assert!(t0.elapsed() < Duration::from_secs(10), "timed out: {what}");
            }
        };
        let text = |v: &mut TmuxView| v.active_term_mut().map(|t| t.screen_text()).unwrap_or_default();
        // tmux sizes panes once this control client reports a size.
        v.cmd("refresh-client -C 100x30", Pending::Ignore);
        step(&mut v, "attached", &|v| v.attached() && v.pending.is_empty());
        v.send_input("echo hi-$((6*7)) é✓\r".as_bytes());
        step(&mut v, "typed command echoed with UTF-8", &|v| text(v).contains("hi-42 é✓"));
        let first = v.active_pane().unwrap();
        v.cmd(&format!("split-window -h -t %{first}"), Pending::Ignore);
        step(&mut v, "split shows two panes", &|v| v.active().is_some_and(|w| w.layout.len() == 2) && v.active_pane() != Some(first));
        assert_eq!(v.panes[&first].term.size().0 + v.panes[&v.active_pane().unwrap()].term.size().0 + 1, 100);
        v.send_input(b"printf '\\033[31mred\\033[0m'; tput cols\r");
        step(&mut v, "second pane gets its own output and width", &|v| text(v).contains("49"));
        // The first pane kept its content: reattaching would capture it the same way.
        assert!(v.panes[&first].term.screen_text().contains("hi-42"));
        v.cmd("new-window -n second", Pending::Ignore);
        step(&mut v, "new window becomes active", &|v| v.windows.len() == 2 && v.active().is_some_and(|w| w.name == "second"));
        v.cmd(&format!("resize-pane -t %{first} -x 30"), Pending::Ignore);
        step(&mut v, "resize via -x reaches the other window's layout", &|v| v.panes[&first].term.size().0 == 30);
        // A fresh client sees existing panes via capture.
        let mut w = TmuxView::new();
        std::mem::swap(&mut v, &mut w);
        drop(w);
        v.cmd("refresh-client -C 100x30", Pending::Ignore);
        v.cmd("select-window -t :0", Pending::Ignore);
        step(&mut v, "re-captured first pane", &|v| v.panes.get(&first).is_some_and(|p| !p.capturing && p.term.screen_text().contains("hi-42")));
        let _ = Command::new("wsl").args(["-d", "Ubuntu-26.04", "--", "tmux", "-L", sock, "kill-server"]).output();
        let _ = child.wait();
    }

    /// After `clear`, tmux keeps the old screen as history and the capture ends with blank screen rows:
    /// the replay must keep those rows so the cursor lands on the prompt, not on history.
    #[test]
    fn replay_with_history_and_blank_rows() {
        let mut t = Terminal::new();
        t.resize(20, 4);
        let st = PaneState { cx: 2, cy: 1, cursor_visible: true, height: 4, ..Default::default() };
        let lines: Vec<Vec<u8>> = ["old-1", "old-2", "old-3", "abc-ok", "$ ", "", ""].iter().map(|s| s.as_bytes().to_vec()).collect();
        t.feed(&st.replay(&lines));
        t.feed(b"typed");
        let screen = t.screen_text();
        let rows: Vec<&str> = screen.lines().map(str::trim_end).collect();
        assert_eq!(rows, vec!["abc-ok", "$ typed", "", ""]);
    }

    #[test]
    fn stray_text_is_a_note() {
        let mut v = TmuxView::new();
        v.feed(b"myssh: tmux is not installed on this host\n");
        assert_eq!(v.take_notes(), vec!["myssh: tmux is not installed on this host".to_string()]);
        assert!(!v.attached());
    }
}
