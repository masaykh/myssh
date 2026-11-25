#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod files;
mod profiles;
mod term;

use eframe::egui::{self, Color32, Key, KeyboardShortcut, Modifiers, RichText};
use profiles::{Kind, Profile, Settings};
use session::{Cmd, Event};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::Arc;
use tokio::sync::{mpsc::UnboundedSender, oneshot};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("iap") {
        std::process::exit(run_iap_cli(args[1..].to_vec()));
    }
    if let Err(e) = run_gui(args) {
        eprintln!("myssh: {e}");
        std::process::exit(1);
    }
}

/// `myssh iap …` — the command-line tunnel tool (usable as ssh ProxyCommand).
fn run_iap_cli(args: Vec<String>) -> i32 {
    #[cfg(windows)]
    unsafe {
        // Release builds are GUI-subsystem; borrow the parent console for messages.
        // Redirected stdio (ProxyCommand pipes) is inherited regardless.
        windows_sys::Win32::System::Console::AttachConsole(windows_sys::Win32::System::Console::ATTACH_PARENT_PROCESS);
    }
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_env("IAP_LOG").unwrap_or_else(|_| "info".into()))
        .init();
    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    match rt.block_on(iap::cli::run(args)) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("error: {e:#}");
            1
        }
    }
}

/// `myssh [profile name…]` opens those sessions at startup.
fn run_gui(args: Vec<String>) -> anyhow::Result<()> {
    let dir = profiles::data_dir();
    std::fs::create_dir_all(&dir)?;
    let log = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("myssh.log"))?;
    tracing_subscriber::fmt()
        .with_writer(std::sync::Mutex::new(log))
        .with_ansi(false)
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_env("MYSSH_LOG").unwrap_or_else(|_| "info".into()))
        .init();

    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("myssh")
            .with_inner_size([1200.0, 760.0])
            .with_min_inner_size([480.0, 320.0]),
        ..Default::default()
    };
    eframe::run_native("myssh", options, Box::new(|_cc| Ok(Box::new(App::new(rt, args)))))
        .map_err(|e| anyhow::anyhow!("{e}"))
}

// ───────────────────────────── tabs ─────────────────────────────

enum TabState {
    Connecting,
    Connected,
    Closed,
}

struct PromptUi {
    title: String,
    instructions: String,
    fields: Vec<session::PromptField>,
    values: Vec<String>,
    reply: Option<oneshot::Sender<Option<Vec<String>>>>,
}

struct HostKeyUi {
    host: String,
    fingerprint: String,
    reply: Option<oneshot::Sender<bool>>,
}

struct Tab {
    id: u64,
    profile: Profile,
    title: String,
    term: term::Terminal,
    tx: UnboundedSender<Cmd>,
    rx: Receiver<Event>,
    state: TabState,
    status: String,
    prompt: Option<PromptUi>,
    hostkey: Option<HostKeyUi>,
    want_focus: bool,
    files: files::FilePane,
}

impl Tab {
    fn write_note(&mut self, color: &str, text: &str) {
        let line = format!("\x1b[{color}m{}\x1b[0m\r\n", text.replace('\n', "\r\n"));
        self.term.feed(line.as_bytes());
    }

    /// Drain session events. Returns true if anything happened.
    fn pump(&mut self) {
        loop {
            match self.rx.try_recv() {
                Ok(Event::Data(d)) => self.term.feed(&d),
                Ok(Event::Files(e)) => self.files.on_event(e),
                Ok(Event::Status(s)) => {
                    self.write_note("90", &format!("• {s}"));
                    self.status = s;
                }
                Ok(Event::Connected { user }) => {
                    self.state = TabState::Connected;
                    self.status = format!("connected as {user}");
                    // Clear the connection notes so the shell starts on a clean screen.
                    self.term.feed(b"\x1b[2J\x1b[H");
                }
                Ok(Event::Prompt { title, instructions, fields, reply }) => {
                    let values = vec![String::new(); fields.len()];
                    self.prompt = Some(PromptUi { title, instructions, fields, values, reply: Some(reply) });
                }
                Ok(Event::HostKeyUnknown { host, fingerprint, reply }) => {
                    self.hostkey = Some(HostKeyUi { host, fingerprint, reply: Some(reply) });
                }
                Ok(Event::Closed { error }) => {
                    self.state = TabState::Closed;
                    self.files.on_disconnect();
                    match error {
                        Some(e) => {
                            self.write_note("31", &format!("\r\n✖ {e}"));
                            self.status = format!("error: {e}");
                        }
                        None => {
                            self.write_note("90", "\r\n[session closed]");
                            self.status = "closed".into();
                        }
                    }
                    self.write_note("90", "Press Enter or click Reconnect to connect again.");
                }
                Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
            }
        }
        let replies = self.term.take_replies();
        if !replies.is_empty() {
            let _ = self.tx.send(Cmd::Data(replies));
        }
        if let Some(t) = self.term.take_title() {
            self.title = if t.is_empty() { self.profile.name.clone() } else { t };
        }
    }
}

// ───────────────────────────── app ─────────────────────────────

struct Editor {
    index: Option<usize>,
    profile: Profile,
    error: Option<String>,
}

struct App {
    rt: tokio::runtime::Runtime,
    profiles: Vec<Profile>,
    selected: Option<usize>,
    filter: String,
    editor: Option<Editor>,
    tabs: Vec<Tab>,
    active: usize,
    next_id: u64,
    accounts: Vec<String>,
    settings: Settings,
    /// Profiles named on the command line, opened on the first frame.
    startup: Vec<String>,
}

impl App {
    fn new(rt: tokio::runtime::Runtime, startup: Vec<String>) -> Self {
        let profiles = profiles::load();
        Self {
            rt,
            profiles,
            selected: None,
            filter: String::new(),
            editor: None,
            tabs: Vec::new(),
            active: 0,
            next_id: 1,
            accounts: iap::list_accounts(),
            settings: Settings::load(),
            startup,
        }
    }

    fn spawn_session(&self, ctx: &egui::Context, profile: &Profile, size: (u16, u16)) -> (UnboundedSender<Cmd>, Receiver<Event>) {
        let (etx, erx) = std::sync::mpsc::channel();
        let ctx2 = ctx.clone();
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || ctx2.request_repaint());
        let spec = session::ConnectSpec {
            transport: profile.transport(),
            user: profile.user.trim().to_string(),
            key_path: Some(profile.key_path.trim()).filter(|k| !k.is_empty()).map(Into::into),
            password: None,
            known_hosts: profiles::data_dir().join("known_hosts"),
            cols: size.0,
            rows: size.1,
        };
        let tx = session::spawn(self.rt.handle(), spec, etx, wake);
        (tx, erx)
    }

    fn open(&mut self, ctx: &egui::Context, profile: Profile) {
        let term = term::Terminal::new();
        let (tx, rx) = self.spawn_session(ctx, &profile, term.size());
        self.tabs.push(Tab {
            id: self.next_id,
            title: profile.name.clone(),
            profile,
            term,
            tx,
            rx,
            state: TabState::Connecting,
            status: "connecting".into(),
            prompt: None,
            hostkey: None,
            want_focus: true,
            files: files::FilePane::new(self.settings.show_hidden),
        });
        self.next_id += 1;
        self.active = self.tabs.len() - 1;
    }

    fn reconnect(&mut self, ctx: &egui::Context, i: usize) {
        let size = self.tabs[i].term.size();
        let profile = self.tabs[i].profile.clone();
        let (tx, rx) = self.spawn_session(ctx, &profile, size);
        let t = &mut self.tabs[i];
        t.term.feed(b"\r\n");
        t.tx = tx;
        t.rx = rx;
        t.state = TabState::Connecting;
        t.status = "connecting".into();
        t.want_focus = true;
    }

    fn close_tab(&mut self, i: usize) {
        let _ = self.tabs[i].tx.send(Cmd::Close);
        self.tabs.remove(i);
        if self.active >= self.tabs.len() {
            self.active = self.tabs.len().saturating_sub(1);
        }
        if let Some(t) = self.tabs.get_mut(self.active) {
            t.want_focus = true;
        }
    }

    fn shortcuts(&mut self, ctx: &egui::Context) {
        let next = KeyboardShortcut::new(Modifiers::CTRL, Key::Tab);
        let prev = KeyboardShortcut::new(Modifiers::CTRL | Modifiers::SHIFT, Key::Tab);
        let close = KeyboardShortcut::new(Modifiers::CTRL | Modifiers::SHIFT, Key::W);
        let dup = KeyboardShortcut::new(Modifiers::CTRL | Modifiers::SHIFT, Key::T);
        let files = KeyboardShortcut::new(Modifiers::CTRL | Modifiers::SHIFT, Key::F);
        let (n, p, c, d, f) = ctx.input_mut(|i| {
            // Order matters: Ctrl+Shift+Tab must be consumed before Ctrl+Tab.
            let p = i.consume_shortcut(&prev);
            let n = i.consume_shortcut(&next);
            (n, p, i.consume_shortcut(&close), i.consume_shortcut(&dup), i.consume_shortcut(&files))
        });
        if f {
            if let Some(t) = self.tabs.get_mut(self.active) {
                t.files.open = !t.files.open;
                t.want_focus = !t.files.open;
            }
        }
        let mut digit = None;
        for (k, idx) in [(Key::Num1, 0), (Key::Num2, 1), (Key::Num3, 2), (Key::Num4, 3), (Key::Num5, 4), (Key::Num6, 5), (Key::Num7, 6), (Key::Num8, 7), (Key::Num9, 8)] {
            if ctx.input_mut(|i| i.consume_key(Modifiers::ALT, k)) {
                digit = Some(idx);
            }
        }
        if self.tabs.is_empty() {
            return;
        }
        let len = self.tabs.len();
        if n {
            self.active = (self.active + 1) % len;
        }
        if p {
            self.active = (self.active + len - 1) % len;
        }
        if let Some(d) = digit {
            self.active = d.min(len - 1);
        }
        if n || p || digit.is_some() {
            self.tabs[self.active].want_focus = true;
        }
        if d {
            let profile = self.tabs[self.active].profile.clone();
            self.open(ctx, profile);
        }
        if c {
            self.close_tab(self.active);
        }
    }

    fn sidebar(&mut self, ctx: &egui::Context) {
        egui::SidePanel::left("sessions").resizable(true).default_width(240.0).show(ctx, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.heading("Sessions");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("➕").on_hover_text("New session").clicked() {
                        self.editor = Some(Editor { index: None, profile: Profile::default(), error: None });
                    }
                });
            });
            ui.add(egui::TextEdit::singleline(&mut self.filter).hint_text("🔍 filter"));
            ui.separator();

            let mut connect = None;
            let mut edit = None;
            let mut delete = None;
            let mut duplicate = None;
            egui::ScrollArea::vertical().show(ui, |ui| {
                let filter = self.filter.to_lowercase();
                for (i, p) in self.profiles.iter().enumerate() {
                    if !filter.is_empty() && !p.name.to_lowercase().contains(&filter) && !p.summary().to_lowercase().contains(&filter) {
                        continue;
                    }
                    let icon = if p.kind == Kind::Iap { "☁" } else { "🖧" };
                    let r = ui
                        .selectable_label(self.selected == Some(i), format!("{icon} {}", p.name))
                        .on_hover_text(p.summary());
                    if r.clicked() {
                        self.selected = Some(i);
                    }
                    if r.double_clicked() {
                        connect = Some(i);
                    }
                    r.context_menu(|ui| {
                        if ui.button("Connect").clicked() {
                            connect = Some(i);
                            ui.close_menu();
                        }
                        if ui.button("Edit…").clicked() {
                            edit = Some(i);
                            ui.close_menu();
                        }
                        if ui.button("Duplicate").clicked() {
                            duplicate = Some(i);
                            ui.close_menu();
                        }
                        if ui.button("Delete").clicked() {
                            delete = Some(i);
                            ui.close_menu();
                        }
                    });
                }
                if self.profiles.is_empty() {
                    ui.weak("No sessions yet — click ➕");
                }
            });

            if let Some(i) = connect {
                let p = self.profiles[i].clone();
                self.open(ctx, p);
            }
            if let Some(i) = edit {
                self.editor = Some(Editor { index: Some(i), profile: self.profiles[i].clone(), error: None });
            }
            if let Some(i) = duplicate {
                let mut p = self.profiles[i].clone();
                p.name = format!("{} (copy)", p.name);
                self.editor = Some(Editor { index: None, profile: p, error: None });
            }
            if let Some(i) = delete {
                self.profiles.remove(i);
                self.selected = None;
                let _ = profiles::save(&self.profiles);
            }
        });
    }

    fn editor_window(&mut self, ctx: &egui::Context) {
        let Some(ed) = &mut self.editor else { return };
        let mut open = true;
        let mut save = false;
        let mut cancel = false;
        let mut connect_after = false;
        egui::Window::new(if ed.index.is_some() { "Edit session" } else { "New session" })
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                let p = &mut ed.profile;
                egui::Grid::new("profile").num_columns(2).spacing([10.0, 6.0]).show(ui, |ui| {
                    ui.label("Name");
                    ui.text_edit_singleline(&mut p.name);
                    ui.end_row();

                    ui.label("Connection");
                    ui.horizontal(|ui| {
                        ui.radio_value(&mut p.kind, Kind::Direct, "Direct (TCP)");
                        ui.radio_value(&mut p.kind, Kind::Iap, "Google Cloud IAP");
                    });
                    ui.end_row();

                    match p.kind {
                        Kind::Direct => {
                            ui.label("Host");
                            ui.text_edit_singleline(&mut p.host);
                            ui.end_row();
                        }
                        Kind::Iap => {
                            ui.label("Project");
                            ui.text_edit_singleline(&mut p.project);
                            ui.end_row();
                            ui.label("Zone");
                            ui.add(egui::TextEdit::singleline(&mut p.zone).hint_text("europe-west1-b"));
                            ui.end_row();
                            ui.label("Instance");
                            ui.text_edit_singleline(&mut p.instance);
                            ui.end_row();
                            ui.label("gcloud account");
                            egui::ComboBox::from_id_salt("account")
                                .selected_text(if p.account.is_empty() { "(active gcloud account)" } else { p.account.as_str() })
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(&mut p.account, String::new(), "(active gcloud account)");
                                    for a in &self.accounts {
                                        ui.selectable_value(&mut p.account, a.clone(), a);
                                    }
                                });
                            ui.end_row();
                        }
                    }
                    ui.label("Port");
                    ui.add(egui::DragValue::new(&mut p.port).range(1..=65535));
                    ui.end_row();

                    ui.label("Username");
                    let hint = if p.kind == Kind::Iap { "empty = from OS Login" } else { "" };
                    ui.add(egui::TextEdit::singleline(&mut p.user).hint_text(hint));
                    ui.end_row();

                    ui.label("Private key");
                    ui.horizontal(|ui| {
                        ui.add(egui::TextEdit::singleline(&mut p.key_path).hint_text("none = password").desired_width(260.0));
                        if ui.button("…").clicked() {
                            if let Some(f) = rfd::FileDialog::new()
                                .add_filter("Private keys", &["pem", "ppk", "key", ""])
                                .add_filter("All files", &["*"])
                                .pick_file()
                            {
                                p.key_path = f.display().to_string();
                            }
                        }
                    });
                    ui.end_row();
                });
                ui.weak("Passwords and key passphrases are asked for when connecting.");
                if let Some(e) = &ed.error {
                    ui.colored_label(Color32::LIGHT_RED, e);
                }
                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button("Save").clicked() {
                        save = true;
                    }
                    if ui.button("Save & connect").clicked() {
                        save = true;
                        connect_after = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });

        if save {
            let ed = self.editor.as_mut().unwrap();
            match ed.profile.validate() {
                Err(e) => ed.error = Some(e),
                Ok(()) => {
                    let ed = self.editor.take().unwrap();
                    let p = ed.profile.clone();
                    match ed.index {
                        Some(i) => self.profiles[i] = ed.profile,
                        None => {
                            self.profiles.push(ed.profile);
                            self.selected = Some(self.profiles.len() - 1);
                        }
                    }
                    if let Err(e) = profiles::save(&self.profiles) {
                        tracing::error!("saving profiles: {e}");
                    }
                    if connect_after {
                        self.open(ctx, p);
                    }
                }
            }
        } else if cancel || !open {
            self.editor = None;
        }
    }

    fn tab_bar(&mut self, ui: &mut egui::Ui) -> Option<usize> {
        let mut close = None;
        ui.horizontal_wrapped(|ui| {
            if let Some(t) = self.tabs.get_mut(self.active) {
                let n = t.files.active_transfers();
                let label = if n > 0 { format!("🗀 Files ({n} ⬍)") } else { "🗀 Files".to_string() };
                if ui.selectable_label(t.files.open, label).on_hover_text("Remote file browser (Ctrl+Shift+F)").clicked() {
                    t.files.open = !t.files.open;
                }
                ui.separator();
            }
            for (i, t) in self.tabs.iter_mut().enumerate() {
                let dot = match t.state {
                    TabState::Connecting => RichText::new("⏺").color(Color32::YELLOW),
                    TabState::Connected => RichText::new("⏺").color(Color32::GREEN),
                    TabState::Closed => RichText::new("⏺").color(Color32::GRAY),
                };
                ui.label(dot.small());
                let title: String = t.title.chars().take(30).collect();
                if ui.selectable_label(i == self.active, title).clicked() {
                    self.active = i;
                    t.want_focus = true;
                }
                if ui.small_button("✖").on_hover_text("Close (Ctrl+Shift+W)").clicked() {
                    close = Some(i);
                }
                ui.separator();
            }
        });
        close
    }

    /// Files dragged from Explorer onto the window upload to the active tab's remote directory.
    fn handle_drops(&mut self, ctx: &egui::Context) {
        let (hovering, dropped) = ctx.input(|i| {
            (!i.raw.hovered_files.is_empty(), i.raw.dropped_files.iter().filter_map(|f| f.path.clone()).collect::<Vec<_>>())
        });
        let Some(tab) = self.tabs.get_mut(self.active) else { return };
        let connected = matches!(tab.state, TabState::Connected);
        if hovering {
            let text = if !connected {
                "Not connected".to_string()
            } else if tab.files.path().is_empty() {
                "Drop to upload to the home directory".to_string()
            } else {
                format!("Drop to upload to {}", tab.files.path())
            };
            let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::new("drop-overlay")));
            let rect = ctx.screen_rect();
            painter.rect_filled(rect, 0.0, Color32::from_black_alpha(170));
            painter.text(rect.center(), egui::Align2::CENTER_CENTER, text, egui::FontId::proportional(22.0), Color32::WHITE);
        }
        if !dropped.is_empty() && connected {
            tab.files.open = true;
            tab.files.upload(dropped);
        }
    }

    fn modals(&mut self, ctx: &egui::Context) {
        let Some(tab) = self.tabs.get_mut(self.active) else { return };
        if let Some(hk) = &mut tab.hostkey {
            let mut answer = None;
            egui::Window::new("Unknown host key")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.label(format!("First connection to {}.", hk.host));
                    ui.label("Server key fingerprint:");
                    ui.monospace(&hk.fingerprint);
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui.button("Trust and remember").clicked() {
                            answer = Some(true);
                        }
                        if ui.button("Cancel").clicked() {
                            answer = Some(false);
                        }
                    });
                });
            if let Some(a) = answer {
                if let Some(r) = hk.reply.take() {
                    let _ = r.send(a);
                }
                tab.hostkey = None;
                tab.want_focus = true;
            }
        }
        if let Some(pr) = &mut tab.prompt {
            let mut answer: Option<Option<Vec<String>>> = None;
            egui::Window::new(&pr.title)
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    if !pr.instructions.is_empty() {
                        ui.label(&pr.instructions);
                    }
                    let mut enter = false;
                    for (i, f) in pr.fields.iter().enumerate() {
                        ui.label(&f.label);
                        let r = ui.add(egui::TextEdit::singleline(&mut pr.values[i]).password(!f.echo).desired_width(280.0));
                        if i == 0 && !r.has_focus() && pr.values.iter().all(String::is_empty) {
                            r.request_focus();
                        }
                        if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                            enter = true;
                        }
                    }
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui.button("OK").clicked() || enter {
                            answer = Some(Some(pr.values.clone()));
                        }
                        if ui.button("Cancel").clicked() {
                            answer = Some(None);
                        }
                    });
                });
            if let Some(a) = answer {
                if let Some(r) = pr.reply.take() {
                    let _ = r.send(a);
                }
                tab.prompt = None;
                tab.want_focus = true;
            }
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        for name in std::mem::take(&mut self.startup) {
            match self.profiles.iter().find(|p| p.name == name).cloned() {
                Some(p) => {
                    self.open(ctx, p);
                    if std::env::var_os("MYSSH_FILES").is_some() {
                        self.tabs.last_mut().unwrap().files.open = true;
                    }
                }
                None => tracing::warn!("no profile named {name:?}"),
            }
        }
        for t in &mut self.tabs {
            t.pump();
            t.files.tick(matches!(t.state, TabState::Connected));
        }
        self.shortcuts(ctx);
        self.sidebar(ctx);
        self.editor_window(ctx);
        self.modals(ctx);
        self.handle_drops(ctx);

        egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
            ui.horizontal(|ui| match self.tabs.get(self.active) {
                Some(t) => {
                    let (c, r) = t.term.size();
                    ui.label(t.profile.summary());
                    ui.separator();
                    ui.label(&t.status);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.weak(format!("{c}×{r}"));
                        if let Some(b) = t.files.backend() {
                            ui.separator();
                            ui.weak(b);
                        }
                    });
                }
                None => {
                    ui.weak("Double-click a session to connect. Ctrl+Tab switch · Ctrl+Shift+T duplicate · Ctrl+Shift+W close · Ctrl+Shift+F files");
                }
            });
        });

        let modal_open = self.editor.is_some()
            || self.tabs.get(self.active).is_some_and(|t| t.prompt.is_some() || t.hostkey.is_some() || t.files.has_dialog());

        egui::CentralPanel::default().frame(egui::Frame::none()).show(ctx, |ui| {
            if self.tabs.is_empty() {
                ui.centered_and_justified(|ui| ui.weak("No open sessions"));
                return;
            }
            let close = egui::Frame::none().inner_margin(egui::Margin::symmetric(6.0, 3.0)).show(ui, |ui| self.tab_bar(ui)).inner;
            if let Some(i) = close {
                self.close_tab(i);
                if self.tabs.is_empty() {
                    return;
                }
            }

            let active = self.active;
            let closed = matches!(self.tabs[active].state, TabState::Closed);
            if closed {
                let mut reconnect = false;
                ui.horizontal(|ui| {
                    ui.add_space(6.0);
                    reconnect = ui.button("⟳ Reconnect").clicked();
                });
                // Enter in a closed tab reconnects.
                if !modal_open && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter)) {
                    reconnect = true;
                }
                if reconnect {
                    self.reconnect(ctx, active);
                }
            }

            let tab = &mut self.tabs[active];
            let connected = matches!(tab.state, TabState::Connected);
            if tab.files.open {
                let settings = &mut self.settings;
                let changed = egui::SidePanel::right("files-panel")
                    .resizable(true)
                    .default_width(480.0)
                    .min_width(260.0)
                    .show_inside(ui, |ui| ui.push_id(("files", tab.id), |ui| tab.files.ui(ui, settings, connected)).inner)
                    .inner;
                if changed {
                    settings.save();
                }
            }
            for o in tab.files.take_out() {
                match o {
                    files::Out::Req(r) => {
                        let _ = tab.tx.send(Cmd::Files(r));
                    }
                    files::Out::Shell(s) => {
                        if connected {
                            let _ = tab.tx.send(Cmd::Data(s.into_bytes()));
                            tab.want_focus = true;
                        }
                    }
                }
            }

            let focus = std::mem::take(&mut tab.want_focus) && !modal_open;
            let out = egui::Frame::none()
                .inner_margin(egui::Margin::same(4.0))
                .fill(Color32::from_rgb(0x16, 0x16, 0x18))
                .show(ui, |ui| ui.push_id(tab.id, |ui| tab.term.ui(ui, focus)).inner)
                .inner;
            if let Some((cols, rows)) = out.resized {
                let _ = tab.tx.send(Cmd::Resize { cols, rows });
            }
            if !out.input.is_empty() && !modal_open && connected {
                let _ = tab.tx.send(Cmd::Data(out.input));
            }
        });

        // Flush requests made by background tabs' panes (e.g. reconnect listings).
        for t in &mut self.tabs {
            for o in t.files.take_out() {
                if let files::Out::Req(r) = o {
                    let _ = t.tx.send(Cmd::Files(r));
                }
            }
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        for t in &self.tabs {
            let _ = t.tx.send(Cmd::Close);
        }
    }
}
