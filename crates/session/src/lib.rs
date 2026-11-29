//! SSH session: connect (direct TCP or Google IAP), authenticate, run interactive shells.
//!
//! The UI talks to each shell (tab) through two channels:
//!  * [`Cmd`] (UI ➡ session): keystrokes, resize, file requests, "open another shell", close
//!  * [`Event`] (session ➡ UI): output bytes, status, prompts that need a user answer
//!
//! One connection can carry several shells ([`Cmd::NewShell`]); it is closed when the last one ends.

pub use russh;

mod files;
mod forward;
mod mux;
mod scp;
pub mod tmux_cc;
pub use files::{basename, join, parent, EntryKind, FileEvent, FileReq, Job, RemoteEntry};
pub use forward::{Forward, ForwardKind};
pub use mux::{Mux, MuxSession};

use anyhow::{anyhow, bail, Context, Result};
use russh::client::{self, AuthResult, KeyboardInteractiveAuthResponse};
use russh::keys::{self, PrivateKeyWithHashAlg, PublicKeyOrCertificate};
use russh::{ChannelMsg, MethodKind, MethodSet};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Transport {
    Direct { host: String, port: u16 },
    Iap { project: String, zone: String, instance: String, port: u16, account: Option<String> },
}

impl Transport {
    /// Name used for known_hosts.
    fn host_key_name(&self) -> (String, u16) {
        match self {
            Transport::Direct { host, port } => (host.clone(), *port),
            // Instance names are only unique per project+zone.
            Transport::Iap { project, zone, instance, port, .. } => (format!("{instance}.{zone}.{project}.iap"), *port),
        }
    }
}

/// Saved credentials (passwords, key passphrases). Names look like `password:<user>`, `passphrase:<key path>`.
pub trait Secrets: Send + Sync {
    fn get(&self, name: &str) -> Option<String>;
    /// `None` forgets.
    fn set(&self, name: &str, value: Option<&str>);
}

/// Never remembers anything.
pub struct NoSecrets;
impl Secrets for NoSecrets {
    fn get(&self, _: &str) -> Option<String> {
        None
    }
    fn set(&self, _: &str, _: Option<&str>) {}
}

#[derive(Clone)]
pub struct ConnectSpec {
    pub transport: Transport,
    /// Empty + IAP + key on an OS Login VM ➡ username comes from the OS Login profile.
    pub user: String,
    pub key_path: Option<PathBuf>,
    /// Try keys from Pageant / the OpenSSH agent.
    pub use_agent: bool,
    pub forwards: Vec<Forward>,
    /// Run this instead of a login shell (e.g. a tmux attach command, see [`Mux::attach_command`]).
    pub command: Option<String>,
    /// Allocate a pty (false for protocol streams such as tmux control mode).
    pub pty: bool,
    pub secrets: Arc<dyn Secrets>,
    pub known_hosts: PathBuf,
    pub cols: u16,
    pub rows: u16,
}

pub type Wake = Arc<dyn Fn() + Send + Sync>;

/// UI ➡ session (one per shell/tab).
pub enum Cmd {
    Data(Vec<u8>),
    Resize { cols: u16, rows: u16 },
    /// File browser / transfer request (opens SFTP on first use).
    Files(FileReq),
    /// Open another shell on this connection (duplicate tab), talking over the given channels.
    NewShell { cmds: mpsc::UnboundedReceiver<Cmd>, events: std::sync::mpsc::Sender<Event>, wake: Wake, cols: u16, rows: u16, command: Option<String>, pty: bool },
    /// Run a command on this connection (no pty) and reply with its stdout.
    Run { command: String, reply: std::sync::mpsc::Sender<Result<String, String>> },
    Close,
}

/// One question in a [`Event::Prompt`].
#[derive(Debug, Clone)]
pub struct PromptField {
    pub label: String,
    pub echo: bool,
}

#[derive(Debug, Clone)]
pub struct PromptReply {
    pub values: Vec<String>,
    /// User ticked "remember" (only offered when the prompt allows it).
    pub remember: bool,
}

/// Session ➡ UI.
pub enum Event {
    Status(String),
    /// Informational line for the terminal that should not replace the status.
    Notice(String),
    Connected { user: String },
    Data(Vec<u8>),
    /// Ask the user something (passwords, passphrases, MFA). `None` reply = cancel.
    Prompt { title: String, instructions: String, fields: Vec<PromptField>, can_remember: bool, reply: oneshot::Sender<Option<PromptReply>> },
    /// First connection to this host: accept and remember its key?
    HostKeyUnknown { host: String, fingerprint: String, reply: oneshot::Sender<bool> },
    /// Active port forwards on this connection.
    Forwards(Vec<String>),
    Files(FileEvent),
    Closed { error: Option<String> },
}

/// Spawn a connection with its first shell on the tokio runtime. `wake` is called after each event so the UI can repaint.
pub fn spawn(rt: &tokio::runtime::Handle, spec: ConnectSpec, events: std::sync::mpsc::Sender<Event>, wake: Wake) -> mpsc::UnboundedSender<Cmd> {
    let (tx, rx) = mpsc::unbounded_channel();
    rt.spawn(async move {
        let ev = Emitter { tx: events, wake };
        if let Err(e) = run(spec, rx, &ev).await {
            ev.send(Event::Closed { error: Some(format!("{e:#}")) });
        }
    });
    tx
}

#[derive(Clone)]
pub(crate) struct Emitter {
    tx: std::sync::mpsc::Sender<Event>,
    wake: Wake,
}

impl Emitter {
    fn send(&self, e: Event) {
        let _ = self.tx.send(e);
        (self.wake)();
    }
    fn status(&self, s: impl Into<String>) {
        self.send(Event::Status(s.into()));
    }
    async fn prompt(&self, title: &str, instructions: &str, fields: Vec<PromptField>, can_remember: bool) -> Option<PromptReply> {
        let (reply, rx) = oneshot::channel();
        self.send(Event::Prompt { title: title.into(), instructions: instructions.into(), fields, can_remember, reply });
        rx.await.ok().flatten()
    }
}

struct Handler {
    host: String,
    port: u16,
    known_hosts: PathBuf,
    ev: Emitter,
    remote_fwds: forward::RemoteMap,
}

impl client::Handler for Handler {
    type Error = anyhow::Error;

    async fn check_server_key(&mut self, key: &PublicKeyOrCertificate) -> Result<bool, Self::Error> {
        let PublicKeyOrCertificate::PublicKey { key, .. } = key else {
            bail!("host certificates are not supported yet");
        };
        if let Some(dir) = self.known_hosts.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        match keys::check_known_hosts_path(&self.host, self.port, key, &self.known_hosts) {
            Ok(true) => Ok(true),
            Ok(false) => {
                let fingerprint = key.fingerprint(keys::HashAlg::Sha256).to_string();
                let (reply, rx) = oneshot::channel();
                self.ev.send(Event::HostKeyUnknown {
                    host: format!("{}:{}", self.host, self.port),
                    fingerprint: format!("{} {fingerprint}", key.algorithm()),
                    reply,
                });
                if rx.await.unwrap_or(false) {
                    keys::known_hosts::learn_known_hosts_path(&self.host, self.port, key, &self.known_hosts).context("saving host key")?;
                    Ok(true)
                } else {
                    bail!("host key rejected")
                }
            }
            Err(keys::Error::KeyChanged { line }) => bail!(
                "HOST KEY CHANGED for {}:{} (known_hosts line {line}). Possible man-in-the-middle; \
                 if the server was rebuilt, remove that line from {}",
                self.host,
                self.port,
                self.known_hosts.display()
            ),
            Err(e) => Err(e.into()),
        }
    }

    async fn server_channel_open_forwarded_tcpip(
        &mut self,
        channel: russh::Channel<client::Msg>,
        _connected_address: &str,
        connected_port: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: client::ChannelOpenHandle,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        forward::handle_forwarded(&self.remote_fwds, channel, connected_port, reply).await;
        Ok(())
    }
}

type Conn = Arc<client::Handle<Handler>>;

/// Request to open a shell, routed from any shell task to the connection task.
struct ShellReq {
    cmds: mpsc::UnboundedReceiver<Cmd>,
    ev: Emitter,
    cols: u16,
    rows: u16,
    command: Option<String>,
    pty: bool,
}

async fn run(spec: ConnectSpec, cmds: mpsc::UnboundedReceiver<Cmd>, ev: &Emitter) -> Result<()> {
    let (kh_host, kh_port) = spec.transport.host_key_name();
    let remote_fwds: forward::RemoteMap = Default::default();
    let handler = Handler { host: kh_host, port: kh_port, known_hosts: spec.known_hosts.clone(), ev: ev.clone(), remote_fwds: remote_fwds.clone() };
    let config = Arc::new(client::Config {
        keepalive_interval: Some(Duration::from_secs(30)),
        keepalive_max: 4,
        inactivity_timeout: None,
        ..Default::default()
    });

    let mut user = spec.user.clone();
    let key = match &spec.key_path {
        Some(p) => Some(load_key(p, &*spec.secrets, ev).await?),
        None => None,
    };

    let mut handle = match &spec.transport {
        Transport::Direct { host, port } => {
            ev.status(format!("Connecting to {host}:{port}…"));
            let tcp = tokio::time::timeout(Duration::from_secs(20), tokio::net::TcpStream::connect((host.as_str(), *port)))
                .await
                .map_err(|_| anyhow!("connection to {host}:{port} timed out"))?
                .with_context(|| format!("connecting to {host}:{port}"))?;
            tcp.set_nodelay(true).ok();
            client::connect_stream(config, tcp, handler).await?
        }
        Transport::Iap { project, zone, instance, port, account } => {
            let tokens = Arc::new(iap::TokenProvider::new(account.clone(), None)?);
            if user.is_empty() {
                user = os_login_user(&tokens, project, zone, instance, spec.key_path.as_ref(), ev).await?;
            }
            ev.status(format!("Opening IAP tunnel to {project}/{zone}/{instance}:{port}…"));
            let target = iap::Target::instance(project, zone, instance, *port);
            let stream = iap::connect(target, tokens).await?;
            client::connect_stream(config, stream, handler).await?
        }
    };
    if user.is_empty() {
        bail!("no username set");
    }

    ev.status(format!("Authenticating as {user}…"));
    authenticate(&mut handle, &user, key, spec.use_agent, &*spec.secrets, ev).await?;
    ev.send(Event::Connected { user: user.clone() });
    let handle: Conn = Arc::new(handle);

    // Port forwards live as long as the connection.
    let mut fwd_tasks = Vec::new();
    if !spec.forwards.is_empty() {
        let mut active = Vec::new();
        for f in &spec.forwards {
            match forward::start(&handle, &remote_fwds, f, &mut fwd_tasks).await {
                Ok(d) => active.push(d),
                Err(e) => ev.send(Event::Notice(format!("⚠ forward {}: {e:#}", f.describe()))),
            }
        }
        ev.send(Event::Forwards(active));
    }

    let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel::<ShellReq>();
    let (done_tx, mut done_rx) = mpsc::unbounded_channel::<()>();
    let start_shell = |req: ShellReq| {
        let (handle, ctl, done) = (handle.clone(), ctl_tx.clone(), done_tx.clone());
        tokio::spawn(async move {
            let ev = req.ev.clone();
            let res = shell(handle.clone(), ctl, req).await;
            let error = match res {
                Err(e) => Some(format!("{e:#}")),
                Ok(()) if handle.is_closed() => Some("connection lost".into()),
                Ok(()) => None,
            };
            ev.send(Event::Closed { error });
            let _ = done.send(());
        });
    };
    start_shell(ShellReq { cmds, ev: ev.clone(), cols: spec.cols, rows: spec.rows, command: spec.command.clone(), pty: spec.pty });
    let mut live = 1usize;
    while live > 0 {
        tokio::select! {
            Some(()) = done_rx.recv() => live -= 1,
            Some(req) = ctl_rx.recv() => {
                live += 1;
                start_shell(req);
            }
        }
    }
    for t in fwd_tasks {
        t.abort();
    }
    let _ = handle.disconnect(russh::Disconnect::ByApplication, "", "en").await;
    Ok(())
}

async fn shell(handle: Conn, ctl: mpsc::UnboundedSender<ShellReq>, req: ShellReq) -> Result<()> {
    let ShellReq { mut cmds, ev, cols, rows, command, pty } = req;
    let mut ch = handle.channel_open_session().await.context("opening shell channel")?;
    // Ask for UTF-8 character handling (servers that don't AcceptEnv LC_* ignore it). Only LC_CTYPE, so the
    // server's own language and formats stay.
    let _ = ch.set_env(false, "LC_CTYPE", "C.UTF-8").await;
    if pty {
        ch.request_pty(false, "xterm-256color", cols.into(), rows.into(), 0, 0, &[]).await?;
    }
    match &command {
        Some(c) => ch.exec(false, c.as_str()).await?,
        None => ch.request_shell(false).await?,
    }
    let mut files_tx: Option<mpsc::UnboundedSender<FileReq>> = None;

    loop {
        tokio::select! {
            msg = ch.wait() => match msg {
                Some(ChannelMsg::Data { data }) => ev.send(Event::Data(data.to_vec())),
                Some(ChannelMsg::ExtendedData { data, .. }) => ev.send(Event::Data(data.to_vec())),
                Some(ChannelMsg::ExitStatus { exit_status }) => tracing::info!("remote exit status {exit_status}"),
                Some(ChannelMsg::Eof | ChannelMsg::Close) | None => break,
                Some(_) => {}
            },
            cmd = cmds.recv() => match cmd {
                Some(Cmd::Data(d)) => ch.data_bytes(d).await?,
                Some(Cmd::Resize { cols, rows }) => if pty { ch.window_change(cols.into(), rows.into(), 0, 0).await? },
                Some(Cmd::Files(req)) => {
                    let tx = files_tx.get_or_insert_with(|| {
                        let (t, r) = mpsc::unbounded_channel();
                        tokio::spawn(files::actor(handle.clone(), r, ev.clone()));
                        t
                    });
                    let _ = tx.send(req);
                }
                Some(Cmd::NewShell { cmds, events, wake, cols, rows, command, pty }) => {
                    let new_ev = Emitter { tx: events, wake };
                    new_ev.send(Event::Connected { user: String::new() });
                    let _ = ctl.send(ShellReq { cmds, ev: new_ev, cols, rows, command, pty });
                }
                Some(Cmd::Run { command, reply }) => {
                    let (h, wake) = (handle.clone(), ev.wake.clone());
                    tokio::spawn(async move {
                        let r = run_capture(&h, &command).await.map_err(|e| format!("{e:#}"));
                        let _ = reply.send(r);
                        wake();
                    });
                }
                Some(Cmd::Close) | None => {
                    let _ = ch.eof().await;
                    break;
                }
            }
        }
    }
    Ok(())
}

async fn load_key(path: &PathBuf, secrets: &dyn Secrets, ev: &Emitter) -> Result<Arc<keys::PrivateKey>> {
    let text = std::fs::read_to_string(path).with_context(|| format!("reading key {}", path.display()))?;
    match keys::decode_secret_key(&text, None) {
        Ok(k) => Ok(Arc::new(k)),
        Err(keys::Error::KeyIsEncrypted) => {
            let name = format!("passphrase:{}", path.display());
            if let Some(saved) = secrets.get(&name) {
                match keys::decode_secret_key(&text, Some(&saved)) {
                    Ok(k) => return Ok(Arc::new(k)),
                    Err(_) => {
                        ev.status("Saved passphrase no longer works");
                        secrets.set(&name, None);
                    }
                }
            }
            loop {
                let Some(ans) = ev
                    .prompt("Key passphrase", &path.display().to_string(), vec![PromptField { label: "Passphrase".into(), echo: false }], true)
                    .await
                else {
                    bail!("cancelled");
                };
                let pass = ans.values.into_iter().next().unwrap_or_default();
                match keys::decode_secret_key(&text, Some(&pass)) {
                    Ok(k) => {
                        if ans.remember {
                            secrets.set(&name, Some(&pass));
                        }
                        return Ok(Arc::new(k));
                    }
                    Err(e) => ev.status(format!("Wrong passphrase ({e})")),
                }
            }
        }
        Err(e) => Err(anyhow!("cannot read key {}: {e}", path.display())),
    }
}

/// OS Login: import the key (like `gcloud compute ssh`) and use the profile's POSIX username.
async fn os_login_user(
    tokens: &iap::TokenProvider,
    project: &str,
    zone: &str,
    instance: &str,
    key_path: Option<&PathBuf>,
    ev: &Emitter,
) -> Result<String> {
    let key_path = key_path.ok_or_else(|| anyhow!("no username set (and no key to register with OS Login)"))?;
    let gce = iap::gce::Gce::new(tokens);
    ev.status("Checking OS Login…");
    let (method, _, _) = gce.detect(project, zone, instance).await?;
    if method != iap::gce::Method::OsLogin {
        bail!("{instance} does not use OS Login; set a username in the profile");
    }
    let pubkey = iap::gce::read_public_key(key_path)?;
    ev.status("Registering key with OS Login…");
    let r = gce.register_key(project, zone, instance, &pubkey, None).await?;
    Ok(r.username)
}

/// Outcome of one auth method: success, or the methods the server still accepts.
enum Step {
    Done,
    Remaining(Option<MethodSet>),
}

async fn agent_keys<S, H>(handle: &mut client::Handle<H>, user: &str, mut agent: keys::agent::client::AgentClient<S>, ev: &Emitter) -> Result<Step>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    H: client::Handler,
{
    let ids = agent.request_identities().await?;
    if ids.is_empty() {
        return Ok(Step::Remaining(None));
    }
    let rsa_hash = handle.best_supported_rsa_hash().await?.flatten();
    let mut remaining = None;
    for id in ids {
        let key = id.public_key().into_owned();
        let hash = if key.algorithm().is_rsa() { rsa_hash } else { None };
        match handle.authenticate_publickey_with(user, key, hash, &mut agent).await {
            Ok(AuthResult::Success) => return Ok(Step::Done),
            Ok(AuthResult::Failure { remaining_methods, .. }) => {
                let more = remaining_methods.contains(&MethodKind::PublicKey);
                remaining = Some(remaining_methods);
                if !more {
                    break;
                }
            }
            Err(e) => {
                ev.status(format!("Agent signing failed: {e}"));
                break;
            }
        }
    }
    Ok(Step::Remaining(remaining))
}

/// Try the OpenSSH agent and Pageant (Windows) or $SSH_AUTH_SOCK (Unix).
async fn try_agent<H: client::Handler>(handle: &mut client::Handle<H>, user: &str, ev: &Emitter) -> Result<Step> {
    #[allow(unused_mut)]
    let mut remaining = None;
    #[cfg(windows)]
    {
        use keys::agent::client::AgentClient;
        if let Ok(Ok(a)) = tokio::time::timeout(Duration::from_secs(2), AgentClient::connect_named_pipe(r"\\.\pipe\openssh-ssh-agent")).await {
            ev.status("Trying keys from the OpenSSH agent…");
            match agent_keys(handle, user, a, ev).await? {
                Step::Done => return Ok(Step::Done),
                Step::Remaining(r) => remaining = r.or(remaining),
            }
        }
        if let Ok(Ok(a)) = tokio::time::timeout(Duration::from_secs(2), AgentClient::connect_pageant()).await {
            match agent_keys(handle, user, a, ev).await {
                Ok(Step::Done) => return Ok(Step::Done),
                Ok(Step::Remaining(r)) => remaining = r.or(remaining),
                Err(e) => tracing::debug!("pageant: {e}"),
            }
        }
    }
    #[cfg(unix)]
    {
        if let Ok(a) = keys::agent::client::AgentClient::connect_env().await {
            ev.status("Trying keys from the SSH agent…");
            match agent_keys(handle, user, a, ev).await? {
                Step::Done => return Ok(Step::Done),
                Step::Remaining(r) => remaining = r,
            }
        }
    }
    Ok(Step::Remaining(remaining))
}

async fn authenticate<H: client::Handler>(
    handle: &mut client::Handle<H>,
    user: &str,
    key: Option<Arc<keys::PrivateKey>>,
    use_agent: bool,
    secrets: &dyn Secrets,
    ev: &Emitter,
) -> Result<()> {
    let mut methods: Option<MethodSet> = None;
    let allowed = |m: &Option<MethodSet>, k: MethodKind| m.as_ref().map(|s| s.contains(&k)).unwrap_or(true);

    if let Some(key) = key {
        let hash = handle.best_supported_rsa_hash().await?.flatten();
        match handle.authenticate_publickey(user, PrivateKeyWithHashAlg::new(key, hash)).await? {
            AuthResult::Success => return Ok(()),
            AuthResult::Failure { remaining_methods, .. } => {
                ev.status("Key rejected");
                methods = Some(remaining_methods);
            }
        }
    }

    if use_agent && allowed(&methods, MethodKind::PublicKey) {
        match try_agent(handle, user, ev).await {
            Ok(Step::Done) => return Ok(()),
            Ok(Step::Remaining(Some(m))) => methods = Some(m),
            Ok(Step::Remaining(None)) => {}
            Err(e) => tracing::info!("agent: {e:#}"),
        }
    }

    if allowed(&methods, MethodKind::Password) {
        let name = format!("password:{user}");
        let mut saved = secrets.get(&name);
        for _ in 0..4 {
            let (pw, remember, from_store) = match saved.take() {
                Some(p) => (p, false, true),
                None => match ev.prompt("Password", user, vec![PromptField { label: "Password".into(), echo: false }], true).await {
                    Some(a) => (a.values.into_iter().next().unwrap_or_default(), a.remember, false),
                    None => bail!("cancelled"),
                },
            };
            match handle.authenticate_password(user, pw.clone()).await? {
                AuthResult::Success => {
                    if remember {
                        secrets.set(&name, Some(&pw));
                    }
                    return Ok(());
                }
                AuthResult::Failure { remaining_methods, .. } => {
                    if from_store {
                        ev.status("Saved password was rejected");
                        secrets.set(&name, None);
                    } else {
                        ev.status("Wrong password");
                    }
                    let no_pw = !remaining_methods.contains(&MethodKind::Password);
                    methods = Some(remaining_methods);
                    if no_pw {
                        break;
                    }
                }
            }
        }
    }

    if allowed(&methods, MethodKind::KeyboardInteractive) {
        let mut resp = handle.authenticate_keyboard_interactive_start(user, None).await?;
        loop {
            match resp {
                KeyboardInteractiveAuthResponse::Success => return Ok(()),
                KeyboardInteractiveAuthResponse::Failure { remaining_methods, .. } => {
                    methods = Some(remaining_methods);
                    break;
                }
                KeyboardInteractiveAuthResponse::InfoRequest { name, instructions, prompts } => {
                    let answers = if prompts.is_empty() {
                        vec![]
                    } else {
                        let fields = prompts.iter().map(|p| PromptField { label: p.prompt.clone(), echo: p.echo }).collect();
                        let title = if name.is_empty() { "Authentication".to_string() } else { name };
                        ev.prompt(&title, &instructions, fields, false).await.ok_or_else(|| anyhow!("cancelled"))?.values
                    };
                    resp = handle.authenticate_keyboard_interactive_respond(answers).await?;
                }
            }
        }
    }

    let offered: Vec<String> = methods.map(|m| m.iter().map(|k| format!("{k:?}")).collect()).unwrap_or_default();
    bail!("authentication failed (server accepts: {})", if offered.is_empty() { "?".into() } else { offered.join(", ") })
}

// ───────────────────────────── IAP tunnel (no SSH) ─────────────────────────────

#[derive(Debug, Clone)]
pub struct TunnelSpec {
    pub project: String,
    pub zone: String,
    pub instance: String,
    pub port: u16,
    pub account: Option<String>,
    /// e.g. 127.0.0.1:3389
    pub listen: String,
}

/// Local port ➡ IAP ➡ instance:port, like `gcloud compute start-iap-tunnel`. Events: Status/Notice/Connected/Forwards/Closed.
pub fn spawn_tunnel(rt: &tokio::runtime::Handle, spec: TunnelSpec, events: std::sync::mpsc::Sender<Event>, wake: Wake) -> mpsc::UnboundedSender<Cmd> {
    let (tx, mut rx) = mpsc::unbounded_channel::<Cmd>();
    rt.spawn(async move {
        let ev = Emitter { tx: events, wake };
        let res: Result<()> = async {
            let tokens = Arc::new(iap::TokenProvider::new(spec.account.clone(), None)?);
            ev.status("Getting access token…");
            tokens.token().await?;
            let listener = tokio::net::TcpListener::bind(spec.listen.as_str()).await.with_context(|| format!("cannot listen on {}", spec.listen))?;
            let addr = listener.local_addr()?;
            let target = iap::Target::instance(&spec.project, &spec.zone, &spec.instance, spec.port);
            ev.send(Event::Connected { user: String::new() });
            ev.send(Event::Notice(format!("Listening on {addr} ➡ {}/{}:{} via IAP", spec.zone, spec.instance, spec.port)));
            ev.send(Event::Forwards(vec![format!("{addr} ➡ {}:{}", spec.instance, spec.port)]));
            let mut n = 0u64;
            loop {
                tokio::select! {
                    acc = listener.accept() => {
                        let (mut sock, peer) = acc?;
                        n += 1;
                        let id = n;
                        let (target, tokens, ev) = (target.clone(), tokens.clone(), ev.clone());
                        tokio::spawn(async move {
                            ev.send(Event::Notice(format!("#{id} {peer}: connecting…")));
                            match iap::connect(target, tokens).await {
                                Ok(mut tun) => {
                                    let _ = sock.set_nodelay(true);
                                    ev.send(Event::Notice(format!("#{id} open")));
                                    match tokio::io::copy_bidirectional(&mut sock, &mut tun).await {
                                        Ok((up, down)) => ev.send(Event::Notice(format!("#{id} closed (sent {up} B, received {down} B)"))),
                                        Err(e) => ev.send(Event::Notice(format!("#{id} closed: {e}"))),
                                    }
                                }
                                Err(e) => ev.send(Event::Notice(format!("#{id} ✖ {e:#}"))),
                            }
                        });
                    }
                    cmd = rx.recv() => match cmd {
                        Some(Cmd::Close) | None => break,
                        _ => {}
                    }
                }
            }
            Ok(())
        }
        .await;
        ev.send(Event::Closed { error: res.err().map(|e| format!("{e:#}")) });
    });
    tx
}

/// Run `command` on its own channel (no pty) and return stdout (stderr appended on failure).
async fn run_capture(handle: &Conn, command: &str) -> Result<String> {
    let mut ch = handle.channel_open_session().await?;
    ch.exec(true, command).await?;
    let (mut out, mut err) = (Vec::new(), Vec::new());
    while let Some(m) = ch.wait().await {
        match m {
            ChannelMsg::Data { data } => out.extend_from_slice(&data),
            ChannelMsg::ExtendedData { data, .. } => err.extend_from_slice(&data),
            ChannelMsg::Failure => bail!("server refused to run the command"),
            ChannelMsg::Close => break,
            _ => {}
        }
    }
    if out.is_empty() && !err.is_empty() {
        bail!("{}", String::from_utf8_lossy(&err).trim());
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}
