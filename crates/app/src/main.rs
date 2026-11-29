// GUI app in every build (no console window); `myssh iap …` attaches to the parent console itself.
#![windows_subsystem = "windows"]

mod emoji;
mod files;
mod fonts;
mod profiles;
mod picker;
mod term;
mod tmux;
mod vault;

use eframe::egui::{self, Color32, Key, KeyboardShortcut, Modifiers, RichText};
use profiles::{Kind, Profile, Settings};
use session::{Cmd, Event, Forward, ForwardKind, Mux, MuxSession, PromptReply};
use std::collections::BTreeMap;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};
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
    eframe::run_native("myssh", options, Box::new(|cc| {
        fonts::install(&cc.egui_ctx);
        Ok(Box::new(App::new(rt, args)))
    })).map_err(|e| anyhow::anyhow!("{e}"))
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
    can_remember: bool,
    remember: bool,
    reply: Option<oneshot::Sender<Option<PromptReply>>>,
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
    /// Active port forwards (or the tunnel's listener).
    forwards: Vec<String>,
    /// Second shell on another tab's connection.
    shared: bool,
    /// tmux / screen session shown in this tab.
    mux: Mux,
    mux_name: String,
    /// Native tmux (control mode) client; the console `term` then only shows connection notes.
    cc: Option<tmux::TmuxView>,
    find: Option<FindUi>,
    /// Auto-reconnect bookkeeping.
    ever_connected: bool,
    attempts: u32,
    retry_at: Option<Instant>,
}

struct FindUi {
    query: String,
    result: Option<term::FindResult>,
    focus: bool,
}

const RETRY_DELAYS: [u64; 5] = [2, 5, 10, 20, 30];

/// Errors where retrying cannot help.
fn is_fatal(e: &str) -> bool {
    ["authentication", "cancelled", "host key", "HOST KEY", "no username", "cannot read key", "cannot listen", "does not use OS Login", "required"]
        .iter()
        .any(|s| e.contains(s))
}

impl Tab {
    fn is_tunnel(&self) -> bool {
        self.profile.kind == Kind::Tunnel
    }

    /// Send queued tmux control commands.
    fn flush_tmux(&mut self) {
        if let Some(v) = &mut self.cc {
            let c = v.take_commands();
            if !c.is_empty() {
                let _ = self.tx.send(Cmd::Data(c));
            }
        }
    }

    /// Native tmux view is showing (attached and connected).
    fn tmux_shown(&self) -> bool {
        matches!(self.state, TabState::Connected) && self.cc.as_ref().is_some_and(|v| v.attached())
    }

    /// The terminal that find and the size readout apply to: the focused tmux pane, else the console.
    fn view_term(&mut self) -> &mut term::Terminal {
        if matches!(self.state, TabState::Connected) {
            if let Some(t) = self.cc.as_mut().filter(|v| v.attached()).and_then(|v| v.active_term_mut()) {
                return t;
            }
        }
        &mut self.term
    }

    fn write_note(&mut self, color: &str, text: &str) {
        let line = format!("\x1b[{color}m{}\x1b[0m\r\n", text.replace('\n', "\r\n"));
        self.term.feed(line.as_bytes());
    }

    /// Drain session events.
    fn pump(&mut self, auto_reconnect: bool) {
        loop {
            match self.rx.try_recv() {
                Ok(Event::Data(d)) => match &mut self.cc {
                    Some(v) => {
                        v.feed(&d);
                        for n in v.take_notes() {
                            let color = if n.starts_with('⚠') { "33" } else { "36" };
                            self.write_note(color, &n);
                        }
                    }
                    None => self.term.feed(&d),
                },
                Ok(Event::Files(e)) => self.files.on_event(e),
                Ok(Event::Status(s)) => {
                    self.write_note("90", &format!("• {s}"));
                    self.status = s;
                }
                Ok(Event::Notice(s)) => {
                    let color = if s.starts_with('⚠') { "33" } else { "36" };
                    let stamp = chrono::Local::now().format("%H:%M:%S");
                    self.write_note(color, &format!("[{stamp}] {s}"));
                }
                Ok(Event::Forwards(f)) => self.forwards = f,
                Ok(Event::Connected { user }) => {
                    self.state = TabState::Connected;
                    self.ever_connected = true;
                    self.attempts = 0;
                    self.status = if self.is_tunnel() {
                        "tunnel listening".into()
                    } else if user.is_empty() {
                        "connected (shares the connection of another tab)".into()
                    } else {
                        format!("connected as {user}")
                    };
                    // Clear the connection notes so the shell starts on a clean screen.
                    self.term.feed(b"\x1b[2J\x1b[H");
                }
                Ok(Event::Prompt { title, instructions, fields, can_remember, reply }) => {
                    let values = vec![String::new(); fields.len()];
                    self.prompt = Some(PromptUi { title, instructions, fields, values, can_remember, remember: false, reply: Some(reply) });
                }
                Ok(Event::HostKeyUnknown { host, fingerprint, reply }) => {
                    self.hostkey = Some(HostKeyUi { host, fingerprint, reply: Some(reply) });
                }
                Ok(Event::Closed { error }) => {
                    self.state = TabState::Closed;
                    // Undo modes a dead program may have left on (mouse reporting, alt screen, app keys).
                    self.term.feed(b"\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1005l\x1b[?1006l\x1b[?2004l\x1b[?1l\x1b[?1049l\x1b[?25h\x1b[0m");
                    self.forwards.clear();
                    self.files.on_disconnect();
                    match &error {
                        Some(e) => {
                            self.write_note("31", &format!("\r\n✖ {e}"));
                            self.status = format!("error: {e}");
                        }
                        None => {
                            self.write_note("90", if self.is_tunnel() { "\r\n[tunnel stopped]" } else { "\r\n[session closed]" });
                            self.status = "closed".into();
                        }
                    }
                    // Unexpected drop of a session that worked before: retry with backoff.
                    let retry = auto_reconnect
                        && self.ever_connected
                        && error.as_deref().is_some_and(|e| !is_fatal(e))
                        && (self.attempts as usize) < RETRY_DELAYS.len();
                    if retry {
                        let delay = RETRY_DELAYS[self.attempts as usize];
                        self.attempts += 1;
                        self.retry_at = Some(Instant::now() + Duration::from_secs(delay));
                        self.write_note("33", &format!("Reconnecting in {delay}s (attempt {}/{}). Esc cancels, Enter reconnects now.", self.attempts, RETRY_DELAYS.len()));
                        self.status = format!("reconnecting in {delay}s");
                    } else {
                        self.write_note("90", "Press Enter or click Reconnect to connect again.");
                    }
                }
                Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
            }
        }
        let replies = self.term.take_replies();
        // A native tmux channel carries tmux commands, never terminal bytes.
        if !replies.is_empty() && !self.is_tunnel() && self.cc.is_none() {
            let _ = self.tx.send(Cmd::Data(replies));
        }
        self.flush_tmux();
        if let Some(t) = self.term.take_title() {
            // Multiplexer tabs keep "profile · session" so they stay identifiable.
            if self.mux == Mux::None {
                self.title = if t.is_empty() { self.profile.name.clone() } else { t };
            }
        }
    }
}

// ───────────────────────────── app ─────────────────────────────

struct Editor {
    index: Option<usize>,
    profile: Profile,
    error: Option<String>,
    /// Typed into the editor; saved to the vault on Save.
    new_password: String,
}

impl Editor {
    fn new(index: Option<usize>, profile: Profile) -> Self {
        Self { index, profile, error: None, new_password: String::new() }
    }
}

enum TabAction {
    Close(usize),
    Duplicate(usize),
    NewConnection(usize),
    Reconnect(usize),
    Sessions(usize, Mux),
}

/// "tmux sessions" / "screen sessions" window for one tab's host.
struct MuxBrowser {
    tab_id: u64,
    mux: Mux,
    host: String,
    pending: Option<Receiver<Result<String, String>>>,
    /// A kill is running; refresh when it finishes.
    killing: Option<Receiver<Result<String, String>>>,
    result: Option<Result<Vec<MuxSession>, String>>,
    new_name: String,
}

enum MuxAction {
    Open(String),
    Kill(String),
    Refresh,
    Close,
}

struct App {
    rt: tokio::runtime::Runtime,
    vault: Arc<vault::Vault>,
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
    settings_open: bool,
    picker: Option<picker::Picker>,
    zoom_pending: bool,
    applied_theme: String,
    mux_browser: Option<MuxBrowser>,
}

/// Icon parts for a tab or profile: transport (colored by state), multiplexer, shared-connection mark.
fn kind_badges(kind: Kind, mux: Mux, shared: bool, state_color: Color32) -> (Vec<RichText>, String) {
    let (glyph, transport) = match kind {
        Kind::Direct => ("🖧", "SSH"),
        Kind::Iap => ("☁", "Cloud IAP"),
        Kind::Tunnel => ("⬌", "IAP tunnel"),
    };
    let mut parts = vec![RichText::new(glyph).color(state_color)];
    let mut what = String::new();
    match mux {
        Mux::Tmux => {
            parts.push(RichText::new("⊞").color(Color32::from_rgb(0x5f, 0xc8, 0x7a)));
            what.push_str("tmux over ");
        }
        Mux::Screen => {
            parts.push(RichText::new("🗐").color(Color32::from_rgb(0xe8, 0xa0, 0x40)));
            what.push_str("screen over ");
        }
        Mux::TmuxNative => {
            parts.push(RichText::new("⊞").color(Color32::from_rgb(0x4a, 0x90, 0xe2)));
            what.push_str("native tmux (windows and panes drawn by myssh) over ");
        }
        Mux::None => {}
    }
    what.push_str(transport);
    if shared {
        parts.push(RichText::new("🔗").color(Color32::from_rgb(0x4a, 0x90, 0xe2)));
        what.push_str(" · shares the connection of another tab");
    }
    (parts, what)
}

impl App {
    fn new(rt: tokio::runtime::Runtime, startup: Vec<String>) -> Self {
        let profiles = profiles::load();
        Self {
            rt,
            vault: vault::Vault::open(profiles::data_dir().join("secrets.bin")),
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
            settings_open: false,
            picker: None,
            zoom_pending: false,
            applied_theme: String::new(),
            mux_browser: None,
        }
    }

    fn wake(ctx: &egui::Context) -> session::Wake {
        let ctx = ctx.clone();
        Arc::new(move || ctx.request_repaint())
    }

    fn spawn_session(&self, ctx: &egui::Context, profile: &Profile, size: (u16, u16), mux: Mux, mux_name: &str) -> (UnboundedSender<Cmd>, Receiver<Event>) {
        let (etx, erx) = std::sync::mpsc::channel();
        let wake = Self::wake(ctx);
        if profile.kind == Kind::Tunnel {
            return (session::spawn_tunnel(self.rt.handle(), profile.tunnel(), etx, wake), erx);
        }
        let spec = session::ConnectSpec {
            transport: profile.transport(),
            user: profile.user.trim().to_string(),
            key_path: Some(profile.key_path.trim()).filter(|k| !k.is_empty()).map(Into::into),
            use_agent: profile.use_agent,
            forwards: profile.forwards.clone(),
            command: mux.attach_command(mux_name),
            pty: !mux.is_native(),
            secrets: self.vault.for_profile(&profile.id),
            known_hosts: profiles::data_dir().join("known_hosts"),
            cols: size.0,
            rows: size.1,
        };
        (session::spawn(self.rt.handle(), spec, etx, wake), erx)
    }

    #[allow(clippy::too_many_arguments)]
    fn push_tab(&mut self, profile: Profile, term: term::Terminal, tx: UnboundedSender<Cmd>, rx: Receiver<Event>, shared: bool, mux: Mux, mux_name: String) {
        let title = if mux == Mux::None { profile.name.clone() } else { format!("{} · {mux_name}", profile.name) };
        self.tabs.push(Tab {
            id: self.next_id,
            title,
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
            forwards: Vec::new(),
            shared,
            cc: mux.is_native().then(tmux::TmuxView::new),
            mux,
            mux_name,
            find: None,
            ever_connected: false,
            attempts: 0,
            retry_at: None,
        });
        self.next_id += 1;
        self.active = self.tabs.len() - 1;
    }

    /// Index of an open (not closed) tab showing this multiplexer session.
    fn mux_tab(&self, profile_id: &str, mux: Mux, name: &str) -> Option<usize> {
        self.tabs
            .iter()
            .position(|t| t.profile.id == profile_id && t.mux == mux && t.mux_name == name && !matches!(t.state, TabState::Closed))
    }

    /// `base`, else `base-2`, `base-3`, … — the first name no open tab of this profile uses.
    fn free_mux_name(&self, profile_id: &str, mux: Mux, base: &str) -> String {
        (1..)
            .map(|n| if n == 1 { base.to_string() } else { format!("{base}-{n}") })
            .find(|name| self.mux_tab(profile_id, mux, name).is_none())
            .unwrap()
    }

    fn open(&mut self, ctx: &egui::Context, profile: Profile) {
        // One tunnel per local port: switch to the running one instead of failing to bind.
        if profile.kind == Kind::Tunnel {
            if let Some(i) = self.tabs.iter().position(|t| t.profile.id == profile.id && !matches!(t.state, TabState::Closed)) {
                self.active = i;
                return;
            }
        }
        let mux = if profile.kind == Kind::Tunnel { Mux::None } else { profile.mux };
        let name = if mux == Mux::None { String::new() } else { self.free_mux_name(&profile.id, mux, &profile.mux_name()) };
        let term = term::Terminal::new();
        let (tx, rx) = self.spawn_session(ctx, &profile, term.size(), mux, &name);
        self.push_tab(profile, term, tx, rx, false, mux, name);
    }

    /// New tab on tab `i`'s connection (no new login / IAP handshake) running `mux` session `name`.
    fn open_on_connection(&mut self, ctx: &egui::Context, i: usize, mux: Mux, name: String) {
        let src = &self.tabs[i];
        let profile = src.profile.clone();
        if mux != Mux::None {
            if let Some(j) = self.mux_tab(&profile.id, mux, &name) {
                self.active = j;
                self.tabs[j].want_focus = true;
                return;
            }
        }
        let term = term::Terminal::new();
        let size = term.size();
        if src.is_tunnel() || !matches!(src.state, TabState::Connected) {
            let (tx, rx) = self.spawn_session(ctx, &profile, size, mux, &name);
            self.push_tab(profile, term, tx, rx, false, mux, name);
            return;
        }
        let (ctx_tx, crx) = tokio::sync::mpsc::unbounded_channel();
        let (etx, erx) = std::sync::mpsc::channel();
        let cmd = Cmd::NewShell { cmds: crx, events: etx, wake: Self::wake(ctx), cols: size.0, rows: size.1, command: mux.attach_command(&name), pty: !mux.is_native() };
        if src.tx.send(cmd).is_err() {
            let (tx, rx) = self.spawn_session(ctx, &profile, size, mux, &name);
            self.push_tab(profile, term, tx, rx, false, mux, name);
            return;
        }
        self.push_tab(profile, term, ctx_tx, erx, true, mux, name);
    }

    /// Ctrl+Shift+T: another shell (or a new multiplexer session) on the same connection.
    fn duplicate(&mut self, ctx: &egui::Context, i: usize) {
        let (mux, base, pid) = {
            let t = &self.tabs[i];
            let base = if t.mux == Mux::None { String::new() } else { t.profile.mux_name() };
            (t.mux, base, t.profile.id.clone())
        };
        let name = if mux == Mux::None { String::new() } else { self.free_mux_name(&pid, mux, &base) };
        self.open_on_connection(ctx, i, mux, name);
    }

    fn reconnect(&mut self, ctx: &egui::Context, i: usize) {
        let size = self.tabs[i].term.size();
        let profile = self.tabs[i].profile.clone();
        let (mux, name) = (self.tabs[i].mux, self.tabs[i].mux_name.clone());
        let _ = self.tabs[i].tx.send(Cmd::Close);
        let (tx, rx) = self.spawn_session(ctx, &profile, size, mux, &name);
        let t = &mut self.tabs[i];
        t.term.feed(b"\r\n");
        t.tx = tx;
        t.rx = rx;
        t.state = TabState::Connecting;
        t.status = "connecting".into();
        t.want_focus = true;
        t.shared = false;
        t.retry_at = None;
        t.cc = t.mux.is_native().then(tmux::TmuxView::new);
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

    fn tab_action(&mut self, ctx: &egui::Context, a: TabAction) {
        match a {
            TabAction::Close(i) => self.close_tab(i),
            TabAction::Duplicate(i) => self.duplicate(ctx, i),
            TabAction::NewConnection(i) => {
                let p = self.tabs[i].profile.clone();
                let mux = self.tabs[i].mux;
                let name = if mux == Mux::None { String::new() } else { self.free_mux_name(&p.id, mux, &p.mux_name()) };
                let term = term::Terminal::new();
                let (tx, rx) = self.spawn_session(ctx, &p, term.size(), mux, &name);
                self.push_tab(p, term, tx, rx, false, mux, name);
            }
            TabAction::Reconnect(i) => self.reconnect(ctx, i),
            TabAction::Sessions(i, mux) => {
                let t = &self.tabs[i];
                let mut b = MuxBrowser { tab_id: t.id, mux, host: t.profile.name.clone(), pending: None, killing: None, result: None, new_name: String::new() };
                b.pending = Self::mux_run(t, mux.list_command().unwrap_or("true"));
                self.mux_browser = Some(b);
            }
        }
    }

    fn mux_run(t: &Tab, command: &str) -> Option<Receiver<Result<String, String>>> {
        let (reply, rx) = std::sync::mpsc::channel();
        t.tx.send(Cmd::Run { command: command.into(), reply }).ok().map(|_| rx)
    }

    fn mux_browser_window(&mut self, ctx: &egui::Context) {
        let Some(b) = &mut self.mux_browser else { return };
        let Some(ti) = self.tabs.iter().position(|t| t.id == b.tab_id) else {
            self.mux_browser = None;
            return;
        };
        if let Some(rx) = &b.pending {
            match rx.try_recv() {
                Ok(r) => {
                    b.result = Some(r.map(|out| b.mux.parse_list(&out)));
                    b.pending = None;
                }
                Err(TryRecvError::Disconnected) => {
                    b.result = Some(Err("connection closed".into()));
                    b.pending = None;
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        let mut refresh = false;
        if let Some(rx) = &b.killing {
            match rx.try_recv() {
                Ok(Err(e)) => {
                    b.result = Some(Err(e));
                    b.killing = None;
                }
                Ok(Ok(_)) | Err(TryRecvError::Disconnected) => {
                    b.killing = None;
                    refresh = true;
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        let mut action = if refresh { Some(MuxAction::Refresh) } else { None };
        let mut open = true;
        let pid = self.tabs[ti].profile.id.clone();
        let tabs = &self.tabs;
        let open_in_tab = |name: &str| tabs.iter().any(|t| t.profile.id == pid && t.mux == b.mux && t.mux_name == name && !matches!(t.state, TabState::Closed));
        egui::Window::new(format!("{} sessions on {}", b.mux.label(), b.host))
            .id(egui::Id::new("mux-browser"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.set_min_width(380.0);
                if b.pending.is_some() || b.killing.is_some() {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.weak("asking the server…");
                    });
                }
                match &b.result {
                    Some(Err(e)) => {
                        ui.colored_label(Color32::LIGHT_RED, e);
                    }
                    Some(Ok(list)) if list.is_empty() => {
                        ui.weak(format!("No {} sessions are running.", b.mux.label()));
                    }
                    Some(Ok(list)) => {
                        egui::Grid::new("mux-list").num_columns(4).spacing([12.0, 6.0]).striped(true).show(ui, |ui| {
                            for s in list {
                                ui.label(RichText::new(&s.name).strong());
                                let mut info = Vec::new();
                                if let Some(w) = s.windows {
                                    info.push(format!("{w} window{}", if w == 1 { "" } else { "s" }));
                                }
                                info.push(if open_in_tab(&s.name) { "open in a tab".into() } else if s.attached { "attached elsewhere".into() } else { "detached".into() });
                                ui.weak(info.join(" · "));
                                if ui.button(if open_in_tab(&s.name) { "Show" } else { "Open" }).clicked() {
                                    action = Some(MuxAction::Open(s.name.clone()));
                                }
                                if ui.button(RichText::new("Kill").color(Color32::LIGHT_RED)).on_hover_text("End this session and everything running in it").clicked() {
                                    action = Some(MuxAction::Kill(s.name.clone()));
                                }
                                ui.end_row();
                            }
                        });
                    }
                    None => {}
                }
                ui.separator();
                ui.horizontal(|ui| {
                    let r = ui.add(egui::TextEdit::singleline(&mut b.new_name).hint_text("new session name").desired_width(180.0));
                    let name = b.new_name.trim().to_string();
                    let enter = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    if (ui.add_enabled(!name.is_empty(), egui::Button::new("Create & open")).clicked() || enter) && !name.is_empty() {
                        action = Some(MuxAction::Open(name));
                    }
                    if ui.button("⟳").on_hover_text("Refresh").clicked() {
                        action = Some(MuxAction::Refresh);
                    }
                });
                ui.weak("Each session opens in its own tab on this connection.");
            });
        if !open {
            action = Some(MuxAction::Close);
        }
        match action {
            Some(MuxAction::Open(name)) => {
                let mux = b.mux;
                self.mux_browser = None;
                self.open_on_connection(ctx, ti, mux, name);
            }
            Some(MuxAction::Kill(name)) => {
                if let Some(cmd) = b.mux.kill_command(&name) {
                    b.killing = Self::mux_run(&self.tabs[ti], &cmd);
                }
            }
            Some(MuxAction::Refresh) => {
                b.pending = Self::mux_run(&self.tabs[ti], b.mux.list_command().unwrap_or("true"));
            }
            Some(MuxAction::Close) => self.mux_browser = None,
            None => {}
        }
    }

    fn shortcuts(&mut self, ctx: &egui::Context) {
        let next = KeyboardShortcut::new(Modifiers::CTRL, Key::Tab);
        let prev = KeyboardShortcut::new(Modifiers::CTRL | Modifiers::SHIFT, Key::Tab);
        let close = KeyboardShortcut::new(Modifiers::CTRL | Modifiers::SHIFT, Key::W);
        let dup = KeyboardShortcut::new(Modifiers::CTRL | Modifiers::SHIFT, Key::T);
        let files = KeyboardShortcut::new(Modifiers::CTRL | Modifiers::SHIFT, Key::E);
        let find = KeyboardShortcut::new(Modifiers::CTRL | Modifiers::SHIFT, Key::F);
        let (n, p, c, d, f, fnd) = ctx.input_mut(|i| {
            // Order matters: Ctrl+Shift+Tab must be consumed before Ctrl+Tab.
            let p = i.consume_shortcut(&prev);
            let n = i.consume_shortcut(&next);
            (n, p, i.consume_shortcut(&close), i.consume_shortcut(&dup), i.consume_shortcut(&files), i.consume_shortcut(&find))
        });
        if f {
            if let Some(t) = self.tabs.get_mut(self.active).filter(|t| !t.is_tunnel()) {
                t.files.open = !t.files.open;
                t.want_focus = !t.files.open;
            }
        }
        if fnd {
            if let Some(t) = self.tabs.get_mut(self.active) {
                match &mut t.find {
                    Some(f) => f.focus = true,
                    None => t.find = Some(FindUi { query: String::new(), result: None, focus: true }),
                }
            }
        }
        // Font size: Ctrl+= / Ctrl+- / Ctrl+0, Ctrl+wheel.
        let (bigger, smaller, reset, zoom) = ctx.input_mut(|i| {
            let b = i.consume_key(Modifiers::CTRL, Key::Equals) || i.consume_key(Modifiers::CTRL, Key::Plus) || i.consume_key(Modifiers::CTRL | Modifiers::SHIFT, Key::Equals);
            (b, i.consume_key(Modifiers::CTRL, Key::Minus), i.consume_key(Modifiers::CTRL, Key::Num0), i.zoom_delta())
        });
        let old = self.settings.font_size;
        let mut size = old;
        if bigger {
            size += 1.0;
        }
        if smaller {
            size -= 1.0;
        }
        if reset {
            size = 14.0;
        }
        if zoom != 1.0 {
            size *= zoom;
        }
        self.settings.font_size = size.clamp(8.0, 32.0);
        if self.settings.font_size != old && (bigger || smaller || reset) {
            self.settings.save();
        }
        if zoom == 1.0 && self.zoom_pending {
            self.zoom_pending = false;
            self.settings.font_size = self.settings.font_size.round();
            self.settings.save();
        } else if zoom != 1.0 {
            self.zoom_pending = true;
        }
        // Retry countdown: Esc cancels, Enter reconnects now (handled with the Reconnect button).
        if let Some(t) = self.tabs.get_mut(self.active) {
            if t.retry_at.is_some() && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
                t.retry_at = None;
                t.status = "reconnect cancelled".into();
                t.write_note("90", "Auto-reconnect cancelled. Press Enter or click Reconnect to connect again.");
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
            self.duplicate(ctx, self.active);
        }
        if c {
            self.close_tab(self.active);
        }
    }

    fn toggle_sidebar(&mut self) {
        self.settings.sidebar_open = !self.settings.sidebar_open;
        self.settings.save();
    }

    fn sidebar(&mut self, ctx: &egui::Context) {
        if ctx.input_mut(|i| i.consume_shortcut(&KeyboardShortcut::new(Modifiers::CTRL | Modifiers::SHIFT, Key::B))) {
            self.toggle_sidebar();
        }
        if !self.settings.sidebar_open {
            // Collapsed: a thin strip with the essentials.
            let mut expand = false;
            egui::SidePanel::left("sessions-collapsed").resizable(false).exact_width(30.0).show(ctx, |ui| {
                ui.add_space(4.0);
                ui.vertical_centered(|ui| {
                    expand = ui.button("⏵").on_hover_text("Show sessions (Ctrl+Shift+B)").clicked();
                    if ui.button("➕").on_hover_text("New session").clicked() {
                        self.editor = Some(Editor::new(None, Profile::default()));
                    }
                    if ui.button("⚙").on_hover_text("Settings").clicked() {
                        self.settings_open = !self.settings_open;
                    }
                });
            });
            if expand {
                self.toggle_sidebar();
            }
            return;
        }
        let mut collapse = false;
        egui::SidePanel::left("sessions").resizable(true).default_width(240.0).show(ctx, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                collapse = ui.small_button("⏴").on_hover_text("Hide sessions (Ctrl+Shift+B)").clicked();
                ui.heading("Sessions");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("⚙").on_hover_text("Settings").clicked() {
                        self.settings_open = !self.settings_open;
                    }
                    if ui.button("➕").on_hover_text("New session").clicked() {
                        self.editor = Some(Editor::new(None, Profile::default()));
                    }
                });
            });
            ui.add(egui::TextEdit::singleline(&mut self.filter).hint_text("🔍 filter"));
            ui.separator();

            #[derive(Clone, Copy)]
            enum Act {
                Connect(usize),
                Edit(usize),
                Copy(usize),
                Delete(usize),
                Forget(usize),
            }
            let mut act = None;
            let filter = self.filter.to_lowercase();
            let mut groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
            for (i, p) in self.profiles.iter().enumerate() {
                let hay = format!("{} {} {}", p.name, p.summary(), p.group).to_lowercase();
                if filter.is_empty() || hay.contains(&filter) {
                    groups.entry(p.group.trim().to_string()).or_default().push(i);
                }
            }
            egui::ScrollArea::vertical().show(ui, |ui| {
                let mut row = |ui: &mut egui::Ui, i: usize, act: &mut Option<Act>| {
                    let p = &self.profiles[i];
                    // Same icon parts as the tabs (multicolored), then the name.
                    let mux = if p.kind == Kind::Tunnel { Mux::None } else { p.mux };
                    let (badges, what) = kind_badges(p.kind, mux, false, ui.visuals().text_color());
                    let mut job = egui::text::LayoutJob::default();
                    for b in badges {
                        b.append_to(&mut job, ui.style(), egui::FontSelection::Default, egui::Align::Center);
                    }
                    RichText::new(format!(" {}", p.name)).append_to(&mut job, ui.style(), egui::FontSelection::Default, egui::Align::Center);
                    let hover = if mux == Mux::None { format!("{}\n{what}", p.summary()) } else { format!("{}\n{what}, session \"{}\"", p.summary(), p.mux_name()) };
                    let r = ui.selectable_label(self.selected == Some(i), job).on_hover_text(hover);
                    if r.clicked() {
                        self.selected = Some(i);
                    }
                    if r.double_clicked() {
                        *act = Some(Act::Connect(i));
                    }
                    let saved = self.vault.names(&p.id);
                    r.context_menu(|ui| {
                        ui.set_min_width(190.0);
                        let label = if p.kind == Kind::Tunnel { "Start tunnel" } else { "Connect" };
                        for (text, a) in [(label, Act::Connect(i)), ("Edit…", Act::Edit(i)), ("Duplicate", Act::Copy(i))] {
                            if ui.button(text).clicked() {
                                *act = Some(a);
                                ui.close_menu();
                            }
                        }
                        if !saved.is_empty() && ui.button("Forget saved passwords").on_hover_text(saved.join("\n")).clicked() {
                            *act = Some(Act::Forget(i));
                            ui.close_menu();
                        }
                        ui.separator();
                        if ui.button("Delete").clicked() {
                            *act = Some(Act::Delete(i));
                            ui.close_menu();
                        }
                    });
                };
                for (group, idxs) in &groups {
                    if group.is_empty() {
                        for &i in idxs {
                            row(ui, i, &mut act);
                        }
                    }
                }
                for (group, idxs) in &groups {
                    if !group.is_empty() {
                        egui::CollapsingHeader::new(format!("🗀 {group}")).id_salt(("group", group)).default_open(true).show(ui, |ui| {
                            for &i in idxs {
                                row(ui, i, &mut act);
                            }
                        });
                    }
                }
                if self.profiles.is_empty() {
                    ui.weak("No sessions yet — click ➕");
                }
            });

            match act {
                Some(Act::Connect(i)) => {
                    let p = self.profiles[i].clone();
                    self.open(ctx, p);
                }
                Some(Act::Edit(i)) => self.editor = Some(Editor::new(Some(i), self.profiles[i].clone())),
                Some(Act::Copy(i)) => {
                    let mut p = self.profiles[i].clone();
                    p.name = format!("{} (copy)", p.name);
                    p.id = String::new();
                    self.editor = Some(Editor::new(None, p));
                }
                Some(Act::Forget(i)) => self.vault.forget_profile(&self.profiles[i].id),
                Some(Act::Delete(i)) => {
                    let p = self.profiles.remove(i);
                    self.vault.forget_profile(&p.id);
                    self.selected = None;
                    let _ = profiles::save(&self.profiles);
                }
                None => {}
            }
        });
        if collapse {
            self.toggle_sidebar();
        }
    }

    fn editor_window(&mut self, ctx: &egui::Context) {
        let Some(ed) = &mut self.editor else { return };
        let mut open = true;
        let mut save = false;
        let mut cancel = false;
        let mut connect_after = false;
        let groups: Vec<String> = {
            let mut g: Vec<String> = self.profiles.iter().map(|p| p.group.clone()).filter(|g| !g.is_empty()).collect();
            g.sort();
            g.dedup();
            g
        };
        let saved = if ed.profile.id.is_empty() { Vec::new() } else { self.vault.names(&ed.profile.id) };
        let mut forget = false;
        let mut browse = false;
        egui::Window::new(if ed.index.is_some() { "Edit session" } else { "New session" })
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().max_height(ctx.screen_rect().height() - 120.0).show(ui, |ui| {
                    let p = &mut ed.profile;
                    egui::Grid::new("profile").num_columns(2).spacing([10.0, 6.0]).show(ui, |ui| {
                        ui.label("Name");
                        ui.text_edit_singleline(&mut p.name);
                        ui.end_row();

                        ui.label("Folder");
                        ui.horizontal(|ui| {
                            ui.add(egui::TextEdit::singleline(&mut p.group).hint_text("none").desired_width(180.0));
                            if !groups.is_empty() {
                                ui.menu_button("⏷", |ui| {
                                    for g in &groups {
                                        if ui.button(g).clicked() {
                                            p.group = g.clone();
                                            ui.close_menu();
                                        }
                                    }
                                });
                            }
                        });
                        ui.end_row();

                        ui.label("Type");
                        ui.horizontal(|ui| {
                            ui.radio_value(&mut p.kind, Kind::Direct, "SSH");
                            ui.radio_value(&mut p.kind, Kind::Iap, "SSH via Cloud IAP");
                            if ui.radio_value(&mut p.kind, Kind::Tunnel, "IAP tunnel (any port)").clicked() && p.port == 22 && p.local_port == 0 {
                                p.local_port = 2222;
                            }
                        });
                        ui.end_row();

                        match p.kind {
                            Kind::Direct => {
                                ui.label("Host");
                                ui.text_edit_singleline(&mut p.host);
                                ui.end_row();
                            }
                            Kind::Iap | Kind::Tunnel => {
                                ui.label("Project");
                                ui.text_edit_singleline(&mut p.project);
                                ui.end_row();
                                ui.label("Zone");
                                ui.add(egui::TextEdit::singleline(&mut p.zone).hint_text("europe-west1-b"));
                                ui.end_row();
                                ui.label("Instance");
                                ui.horizontal(|ui| {
                                    ui.add(egui::TextEdit::singleline(&mut p.instance).desired_width(200.0));
                                    if ui.button("Browse…").on_hover_text("Pick a project and VM from your Google Cloud account").clicked() {
                                        browse = true;
                                    }
                                });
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
                        ui.label(if p.kind == Kind::Tunnel { "Instance port" } else { "Port" });
                        ui.add(egui::DragValue::new(&mut p.port).range(1..=65535));
                        ui.end_row();

                        if p.kind == Kind::Tunnel {
                            ui.label("Local port");
                            ui.horizontal(|ui| {
                                ui.add(egui::DragValue::new(&mut p.local_port).range(0..=65535));
                                ui.weak(format!("listen on 127.0.0.1:{}", p.local_port));
                            });
                            ui.end_row();
                        } else {
                            ui.label("Username");
                            let hint = if p.kind == Kind::Iap { "empty = from OS Login" } else { "" };
                            ui.add(egui::TextEdit::singleline(&mut p.user).hint_text(hint));
                            ui.end_row();

                            ui.label("Private key");
                            ui.horizontal(|ui| {
                                ui.add(egui::TextEdit::singleline(&mut p.key_path).hint_text("none").desired_width(260.0));
                                if ui.button("…").clicked() {
                                    if let Some(f) = rfd::FileDialog::new().add_filter("Private keys", &["pem", "ppk", "key", ""]).add_filter("All files", &["*"]).pick_file() {
                                        p.key_path = f.display().to_string();
                                    }
                                }
                            });
                            ui.end_row();

                            ui.label("");
                            ui.checkbox(&mut p.use_agent, "Try keys from Pageant / OpenSSH agent");
                            ui.end_row();

                            ui.label("Multiplexer");
                            ui.horizontal(|ui| {
                                ui.radio_value(&mut p.mux, Mux::None, "none");
                                ui.radio_value(&mut p.mux, Mux::Tmux, "⊞ tmux");
                                ui.radio_value(&mut p.mux, Mux::TmuxNative, "⊞ tmux (native)")
                                    .on_hover_text("tmux control mode: tmux windows become sub-tabs and panes are drawn by myssh, with local scrollback, selection and find");
                                ui.radio_value(&mut p.mux, Mux::Screen, "🗐 screen");
                                if p.mux != Mux::None {
                                    ui.add(egui::TextEdit::singleline(&mut p.mux_session).hint_text("main").desired_width(90.0))
                                        .on_hover_text("Session to attach to (created if missing). More tabs get name-2, name-3…");
                                }
                            });
                            ui.end_row();

                            ui.label("Password");
                            ui.horizontal(|ui| {
                                let has = saved.iter().any(|n| n.starts_with("password:"));
                                let hint = if has { "saved — type to replace" } else { "ask when connecting" };
                                ui.add(egui::TextEdit::singleline(&mut ed.new_password).password(true).hint_text(hint).desired_width(200.0));
                            });
                            ui.end_row();
                        }
                    });

                    if !saved.is_empty() {
                        ui.horizontal(|ui| {
                            ui.weak(format!("Saved (encrypted for your Windows account): {}", saved.join(", ")));
                            if ui.small_button("Forget").clicked() {
                                forget = true;
                            }
                        });
                    }

                    if p.kind != Kind::Tunnel {
                        ui.add_space(4.0);
                        egui::CollapsingHeader::new(format!("Port forwarding ({})", p.forwards.len())).default_open(!p.forwards.is_empty()).show(ui, |ui| {
                            let mut remove = None;
                            egui::Grid::new("fwds").num_columns(5).spacing([6.0, 4.0]).show(ui, |ui| {
                                if !p.forwards.is_empty() {
                                    ui.weak("type");
                                    ui.weak("listen port");
                                    ui.weak("destination host");
                                    ui.weak("port");
                                    ui.end_row();
                                }
                                for (i, f) in p.forwards.iter_mut().enumerate() {
                                    egui::ComboBox::from_id_salt(("fk", i))
                                        .width(110.0)
                                        .selected_text(match f.kind {
                                            ForwardKind::Local => "Local (-L)",
                                            ForwardKind::Remote => "Remote (-R)",
                                            ForwardKind::Dynamic => "SOCKS (-D)",
                                        })
                                        .show_ui(ui, |ui| {
                                            ui.selectable_value(&mut f.kind, ForwardKind::Local, "Local (-L): here ➡ server side");
                                            ui.selectable_value(&mut f.kind, ForwardKind::Remote, "Remote (-R): server ➡ here");
                                            ui.selectable_value(&mut f.kind, ForwardKind::Dynamic, "SOCKS proxy (-D)");
                                        });
                                    ui.add(egui::DragValue::new(&mut f.bind_port).range(0..=65535));
                                    if f.kind == ForwardKind::Dynamic {
                                        ui.weak("any (SOCKS)");
                                        ui.label("");
                                    } else {
                                        ui.add(egui::TextEdit::singleline(&mut f.host).desired_width(140.0));
                                        ui.add(egui::DragValue::new(&mut f.port).range(0..=65535));
                                    }
                                    if ui.small_button("✖").on_hover_text("Remove").clicked() {
                                        remove = Some(i);
                                    }
                                    ui.end_row();
                                }
                            });
                            if let Some(i) = remove {
                                p.forwards.remove(i);
                            }
                            if ui.button("➕ Add forward").clicked() {
                                p.forwards.push(Forward::default());
                            }
                            ui.weak("Local forwards and the SOCKS proxy listen on 127.0.0.1; remote forwards on the server's localhost.");
                        });
                    }
                });
                if let Some(e) = &ed.error {
                    ui.colored_label(Color32::LIGHT_RED, e);
                }
                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button("Save").clicked() {
                        save = true;
                    }
                    let go = if ed.profile.kind == Kind::Tunnel { "Save & start" } else { "Save & connect" };
                    if ui.button(go).clicked() {
                        save = true;
                        connect_after = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });

        if browse {
            let p = &self.editor.as_ref().unwrap().profile;
            self.picker = Some(picker::Picker::new(self.rt.handle(), ctx, &p.account, &p.project));
        }
        if forget {
            let id = self.editor.as_ref().unwrap().profile.id.clone();
            self.vault.forget_profile(&id);
        }
        if save {
            let ed = self.editor.as_mut().unwrap();
            match ed.profile.validate() {
                Err(e) => ed.error = Some(e),
                Ok(()) => {
                    let mut ed = self.editor.take().unwrap();
                    if ed.profile.id.is_empty() {
                        ed.profile.id = profiles::new_id();
                    }
                    if !ed.new_password.is_empty() {
                        let user = ed.profile.user.trim();
                        self.vault.for_profile(&ed.profile.id).set(&format!("password:{user}"), Some(&ed.new_password));
                    }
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

    fn tab_bar(&mut self, ui: &mut egui::Ui) -> Option<TabAction> {
        let mut action = None;
        // Files toggle on the right (the panel opens on the right); tabs wrap in the space to its left.
        let files_label = self.tabs.get(self.active).filter(|t| !t.is_tunnel()).map(|t| {
            let n = t.files.active_transfers();
            if n > 0 { format!("🗀 Files ({n} ⬍)") } else { "🗀 Files".to_string() }
        });
        ui.horizontal_top(|ui| {
            let files_w = files_label.as_ref().map_or(0.0, |l| {
                let font = egui::TextStyle::Button.resolve(ui.style());
                let text_w = ui.fonts(|f| f.layout_no_wrap(l.clone(), font, Color32::WHITE).size().x);
                text_w + 2.0 * ui.spacing().button_padding.x + ui.spacing().item_spacing.x
            });
            let tabs_w = (ui.available_width() - files_w).max(0.0);
            ui.allocate_ui_with_layout(egui::vec2(tabs_w, 0.0), egui::Layout::left_to_right(egui::Align::Center).with_main_wrap(true), |ui| {
            ui.set_min_width(tabs_w);
            for (i, t) in self.tabs.iter_mut().enumerate() {
                // Keep icon, title and close button on one row: wrap before the tab if it will not fit.
                {
                    let title: String = t.title.chars().take(30).collect();
                    let font = egui::TextStyle::Button.resolve(ui.style());
                    let text_w = ui.fonts(|f| f.layout_no_wrap(title, font, Color32::WHITE).size().x);
                    let badges = 1 + (t.mux != Mux::None) as usize + t.shared as usize + (t.prompt.is_some() || t.hostkey.is_some()) as usize;
                    let est = text_w + badges as f32 * 18.0 + 60.0;
                    if ui.available_width() < est {
                        ui.end_row();
                    }
                }
                let color = match t.state {
                    TabState::Connecting => Color32::from_rgb(0xd9, 0x9a, 0x00),
                    TabState::Connected => Color32::from_rgb(0x2e, 0xb8, 0x4b),
                    TabState::Closed => Color32::GRAY,
                };
                let state = match t.state {
                    TabState::Connecting => "connecting",
                    TabState::Connected => "connected",
                    TabState::Closed => "closed",
                };
                let (badges, what) = kind_badges(t.profile.kind, t.mux, t.shared, color);
                // One label (multicolored layout job) so the wrapping layout can measure it.
                let mut job = egui::text::LayoutJob::default();
                for b in badges {
                    b.append_to(&mut job, ui.style(), egui::FontSelection::Default, egui::Align::Center);
                }
                let icon = ui.label(job);
                icon.on_hover_text(format!("{what} · {state}"));
                if t.prompt.is_some() || t.hostkey.is_some() {
                    ui.label(RichText::new("⚠").color(Color32::from_rgb(0xff, 0x8c, 0x00))).on_hover_text("waiting for your answer — open this tab");
                }
                let title: String = t.title.chars().take(30).collect();
                let r = ui.selectable_label(i == self.active, title);
                if r.clicked() {
                    self.active = i;
                    t.want_focus = true;
                }
                let connected = matches!(t.state, TabState::Connected);
                let tunnel = t.is_tunnel();
                let tab_mux = t.mux;
                r.on_hover_text(format!("{what} · {state}")).context_menu(|ui| {
                    ui.set_min_width(250.0);
                    let dup = if tab_mux == Mux::None { "Duplicate (same connection)   Ctrl+Shift+T".to_string() } else { format!("New {} session (same connection)   Ctrl+Shift+T", tab_mux.label()) };
                    if !tunnel && ui.add_enabled(connected, egui::Button::new(dup)).clicked() {
                        action = Some(TabAction::Duplicate(i));
                        ui.close_menu();
                    }
                    if !tunnel {
                        // The tab's own multiplexer first; both are offered for plain shells.
                        let muxes: &[Mux] = match tab_mux {
                            Mux::Tmux => &[Mux::Tmux, Mux::TmuxNative, Mux::Screen],
                            Mux::TmuxNative => &[Mux::TmuxNative, Mux::Tmux, Mux::Screen],
                            Mux::Screen => &[Mux::Screen, Mux::Tmux, Mux::TmuxNative],
                            Mux::None => &[Mux::Tmux, Mux::TmuxNative, Mux::Screen],
                        };
                        for &m in muxes {
                            if ui.add_enabled(connected, egui::Button::new(format!("{} sessions…", m.label()))).clicked() {
                                action = Some(TabAction::Sessions(i, m));
                                ui.close_menu();
                            }
                        }
                        ui.separator();
                    }
                    if !tunnel && ui.button("New connection to same host").clicked() {
                        action = Some(TabAction::NewConnection(i));
                        ui.close_menu();
                    }
                    if ui.button("Reconnect").clicked() {
                        action = Some(TabAction::Reconnect(i));
                        ui.close_menu();
                    }
                    ui.separator();
                    if ui.button("Close   Ctrl+Shift+W").clicked() {
                        action = Some(TabAction::Close(i));
                        ui.close_menu();
                    }
                });
                if ui.small_button("✖").on_hover_text("Close (Ctrl+Shift+W)").clicked() {
                    action = Some(TabAction::Close(i));
                }
                ui.separator();
            }
            });
            if let (Some(label), Some(t)) = (files_label, self.tabs.get_mut(self.active)) {
                if ui.selectable_label(t.files.open, label).on_hover_text("Remote file browser (Ctrl+Shift+E)").clicked() {
                    t.files.open = !t.files.open;
                }
            }
        });
        action
    }

    /// Files dragged from Explorer onto the window upload to the active tab's remote directory.
    fn handle_drops(&mut self, ctx: &egui::Context) {
        let (hovering, dropped) = ctx.input(|i| (!i.raw.hovered_files.is_empty(), i.raw.dropped_files.iter().filter_map(|f| f.path.clone()).collect::<Vec<_>>()));
        let Some(tab) = self.tabs.get_mut(self.active) else { return };
        let connected = matches!(tab.state, TabState::Connected) && !tab.is_tunnel();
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

    fn picker_window(&mut self, ctx: &egui::Context) {
        let Some(pk) = &mut self.picker else { return };
        match pk.ui(ctx, self.rt.handle()) {
            None => {}
            Some(choice) => {
                if let (Some((project, zone, instance)), Some(ed)) = (choice, &mut self.editor) {
                    let p = &mut ed.profile;
                    if p.name.trim().is_empty() {
                        p.name = instance.clone();
                    }
                    p.project = project;
                    p.zone = zone;
                    p.instance = instance;
                }
                self.picker = None;
            }
        }
    }

    fn settings_window(&mut self, ctx: &egui::Context) {
        if !self.settings_open {
            return;
        }
        let mut open = true;
        let mut changed = false;
        let s = &mut self.settings;
        egui::Window::new("Settings").open(&mut open).collapsible(false).resizable(false).show(ctx, |ui| {
            egui::Grid::new("settings").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
                ui.label("Appearance");
                ui.horizontal(|ui| {
                    for (v, label) in [("system", "System"), ("dark", "Dark"), ("light", "Light")] {
                        changed |= ui.radio_value(&mut s.theme, v.to_string(), label).changed();
                    }
                });
                ui.end_row();

                ui.label("Terminal colors");
                egui::ComboBox::from_id_salt("scheme").selected_text(s.scheme.clone()).show_ui(ui, |ui| {
                    for sc in &term::SCHEMES {
                        changed |= ui.selectable_value(&mut s.scheme, sc.name.to_string(), sc.name).changed();
                    }
                });
                ui.end_row();

                ui.label("Font size");
                ui.horizontal(|ui| {
                    changed |= ui.add(egui::Slider::new(&mut s.font_size, 8.0..=32.0).step_by(1.0)).changed();
                    ui.weak("Ctrl+= / Ctrl+- / Ctrl+0, Ctrl+wheel");
                });
                ui.end_row();

                ui.label("Connections");
                changed |= ui.checkbox(&mut s.auto_reconnect, "Reconnect automatically when a connection drops").changed();
                ui.end_row();

                ui.label("Downloads");
                ui.horizontal(|ui| {
                    ui.label(s.download_dir.display().to_string());
                    if ui.small_button("Change…").clicked() {
                        if let Some(d) = rfd::FileDialog::new().set_directory(&s.download_dir).pick_folder() {
                            s.download_dir = d;
                            changed = true;
                        }
                    }
                });
                ui.end_row();
            });
            ui.separator();
            ui.weak(format!("Data folder: {}", profiles::data_dir().display()));
        });
        if changed {
            self.settings.save();
        }
        if !open {
            self.settings_open = false;
        }
    }

    fn apply_theme(&mut self, ctx: &egui::Context) {
        if self.applied_theme == self.settings.theme {
            return;
        }
        self.applied_theme = self.settings.theme.clone();
        // Ctrl+= etc. are terminal font size, not UI zoom.
        ctx.options_mut(|o| o.zoom_with_keyboard = false);
        ctx.set_theme(match self.settings.theme.as_str() {
            "dark" => egui::ThemePreference::Dark,
            "light" => egui::ThemePreference::Light,
            _ => egui::ThemePreference::System,
        });
    }

    fn modals(&mut self, ctx: &egui::Context) {
        // Trusting a key also answers other tabs waiting on the same host and key.
        let mut trusted: Option<(String, String)> = None;
        let Some(tab) = self.tabs.get_mut(self.active) else { return };
        if let Some(hk) = &mut tab.hostkey {
            let mut answer = None;
            egui::Window::new("Unknown host key").collapsible(false).resizable(false).anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]).show(ctx, |ui| {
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
                if a {
                    trusted = Some((hk.host.clone(), hk.fingerprint.clone()));
                }
                if let Some(r) = hk.reply.take() {
                    let _ = r.send(a);
                }
                tab.hostkey = None;
                tab.want_focus = true;
            }
        }
        if let Some(pr) = &mut tab.prompt {
            let mut answer: Option<Option<PromptReply>> = None;
            egui::Window::new(&pr.title).collapsible(false).resizable(false).anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]).show(ctx, |ui| {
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
                if pr.can_remember {
                    ui.checkbox(&mut pr.remember, "Remember (encrypted for your Windows account)");
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button("OK").clicked() || enter {
                        answer = Some(Some(PromptReply { values: pr.values.clone(), remember: pr.remember }));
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
        if let Some((host, fp)) = trusted {
            for t in &mut self.tabs {
                if t.hostkey.as_ref().is_some_and(|k| k.host == host && k.fingerprint == fp) {
                    if let Some(r) = t.hostkey.take().and_then(|mut k| k.reply.take()) {
                        let _ = r.send(true);
                    }
                }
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
        self.apply_theme(ctx);
        let mut due = Vec::new();
        for (i, t) in self.tabs.iter_mut().enumerate() {
            t.pump(self.settings.auto_reconnect);
            let ok = matches!(t.state, TabState::Connected) && !t.is_tunnel();
            t.files.tick(ok);
            if let Some(at) = t.retry_at {
                let now = Instant::now();
                if at <= now {
                    due.push(i);
                } else {
                    ctx.request_repaint_after(at - now);
                }
            }
        }
        for i in due {
            self.reconnect(ctx, i);
        }
        self.shortcuts(ctx);
        self.sidebar(ctx);
        self.editor_window(ctx);
        self.picker_window(ctx);
        self.mux_browser_window(ctx);
        self.settings_window(ctx);
        self.modals(ctx);
        self.handle_drops(ctx);

        egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
            ui.horizontal(|ui| match self.tabs.get(self.active) {
                Some(t) => {
                    let (c, r) = if t.tmux_shown() { t.cc.as_ref().and_then(|v| v.size()).unwrap_or_default() } else { t.term.size() };
                    ui.label(t.profile.summary());
                    ui.separator();
                    ui.label(&t.status);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if !t.is_tunnel() {
                            ui.weak(format!("{c}×{r}"));
                        }
                        if let Some(b) = t.files.backend() {
                            ui.separator();
                            ui.weak(b);
                        }
                        if !t.forwards.is_empty() && !t.is_tunnel() {
                            ui.separator();
                            let n = t.forwards.len();
                            ui.label(format!("⬌ {n} forward{}", if n == 1 { "" } else { "s" })).on_hover_text(t.forwards.join("\n"));
                        }
                    });
                }
                None => {
                    ui.weak("Double-click a session to connect. Ctrl+Tab switch · Ctrl+Shift+T duplicate · Ctrl+Shift+W close · Ctrl+Shift+E files · Ctrl+Shift+F find · Ctrl+Shift+B sessions");
                }
            });
        });

        let modal_open = self.editor.is_some() || self.picker.is_some() || self.mux_browser.is_some() || self.tabs.get(self.active).is_some_and(|t| t.prompt.is_some() || t.hostkey.is_some() || t.files.has_dialog());

        egui::CentralPanel::default().frame(egui::Frame::none().fill(ctx.style().visuals.panel_fill)).show(ctx, |ui| {
            if self.tabs.is_empty() {
                ui.centered_and_justified(|ui| ui.weak("No open sessions"));
                return;
            }
            let action = egui::Frame::none().inner_margin(egui::Margin::symmetric(6.0, 3.0)).show(ui, |ui| self.tab_bar(ui)).inner;
            if let Some(a) = action {
                self.tab_action(ctx, a);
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
                    let t = &mut self.tabs[active];
                    if let Some(at) = t.retry_at {
                        let left = at.saturating_duration_since(Instant::now()).as_secs() + 1;
                        ui.weak(format!("automatic retry in {left}s ({}/{})", t.attempts, RETRY_DELAYS.len()));
                        if ui.small_button("Cancel").clicked() {
                            t.retry_at = None;
                        }
                        ctx.request_repaint_after(Duration::from_millis(250));
                    }
                });
                // Enter in a closed tab reconnects.
                if !modal_open && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter)) {
                    reconnect = true;
                }
                if reconnect {
                    self.reconnect(ctx, active);
                }
            } else if self.tabs[active].is_tunnel() && matches!(self.tabs[active].state, TabState::Connected) {
                let mut stop = false;
                ui.horizontal(|ui| {
                    ui.add_space(6.0);
                    if let Some(f) = self.tabs[active].forwards.first() {
                        ui.label(RichText::new(format!("⬌ {f}")).strong());
                    }
                    stop = ui.button("⏹ Stop").clicked();
                });
                if stop {
                    let _ = self.tabs[active].tx.send(Cmd::Close);
                }
            }

            let tab = &mut self.tabs[active];
            let connected = matches!(tab.state, TabState::Connected);
            let tunnel = tab.is_tunnel();
            if tab.files.open && !tunnel {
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
                            match &mut tab.cc {
                                Some(v) => v.send_input(s.as_bytes()),
                                None => {
                                    let _ = tab.tx.send(Cmd::Data(s.into_bytes()));
                                }
                            }
                            tab.want_focus = true;
                        }
                    }
                }
            }

            // Find bar (Ctrl+Shift+F): Enter = older match, Shift+Enter = newer, Esc closes.
            let (mut find_go, mut find_close) = (None, false);
            if let Some(f) = &mut tab.find {
                let mut close = false;
                let mut go: Option<bool> = None;
                ui.horizontal(|ui| {
                    ui.add_space(6.0);
                    ui.label("🔍");
                    let r = ui.add(egui::TextEdit::singleline(&mut f.query).hint_text("find in scrollback").desired_width(260.0));
                    if std::mem::take(&mut f.focus) {
                        r.request_focus();
                    }
                    if r.changed() {
                        go = Some(true);
                    }
                    let (enter, shift, esc) = ui.input(|i| (i.key_pressed(Key::Enter), i.modifiers.shift, i.key_pressed(Key::Escape)));
                    if r.lost_focus() && enter {
                        go = Some(!shift);
                        r.request_focus();
                    }
                    if r.has_focus() && esc || r.lost_focus() && esc {
                        close = true;
                    }
                    if ui.button("⏶").on_hover_text("Older (Enter)").clicked() {
                        go = Some(true);
                    }
                    if ui.button("⏷").on_hover_text("Newer (Shift+Enter)").clicked() {
                        go = Some(false);
                    }
                    match f.result {
                        Some(term::FindResult::NotFound) if !f.query.is_empty() => {
                            ui.colored_label(Color32::LIGHT_RED, "not found");
                        }
                        Some(term::FindResult::BadQuery) => {
                            ui.colored_label(Color32::LIGHT_RED, "invalid");
                        }
                        _ => {}
                    }
                    if ui.small_button("✖").on_hover_text("Close (Esc)").clicked() {
                        close = true;
                    }
                });
                find_go = go.map(|b| (f.query.clone(), b));
                find_close = close;
            }
            // Applied to the focused tmux pane in native tmux tabs.
            if let Some((q, backwards)) = find_go {
                let r = tab.view_term().find(&q, backwards);
                if let Some(f) = &mut tab.find {
                    f.result = Some(r);
                }
            }
            if find_close {
                tab.view_term().clear_find();
                tab.find = None;
                tab.want_focus = true;
            }

            let focus = std::mem::take(&mut tab.want_focus) && !modal_open;
            let scheme = term::scheme(&self.settings.scheme);
            let style = term::Style { font_size: self.settings.font_size, scheme };
            if tab.tmux_shown() {
                // Native tmux: windows strip + panes. Input becomes send-keys commands inside the view.
                let v = tab.cc.as_mut().unwrap();
                egui::Frame::none()
                    .inner_margin(egui::Margin::same(4.0))
                    .fill(scheme.background())
                    .show(ui, |ui| ui.push_id(tab.id, |ui| v.ui(ui, focus && !modal_open, &style)));
                tab.flush_tmux();
            } else {
                let out = egui::Frame::none()
                    .inner_margin(egui::Margin::same(4.0))
                    .fill(scheme.background())
                    .show(ui, |ui| ui.push_id(tab.id, |ui| tab.term.ui(ui, focus, &style)).inner)
                    .inner;
                // Native tmux tabs show this console only while connecting / after closing: never type into tmux's command stream.
                if !tunnel && tab.cc.is_none() {
                    if let Some((cols, rows)) = out.resized {
                        let _ = tab.tx.send(Cmd::Resize { cols, rows });
                    }
                    if !out.input.is_empty() && !modal_open && connected {
                        let _ = tab.tx.send(Cmd::Data(out.input));
                    }
                }
            }
        });

        if self.tabs.iter().any(|t| t.want_focus) {
            ctx.request_repaint();
        }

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
