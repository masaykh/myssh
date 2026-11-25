//! SSH session: connect (direct TCP or Google IAP), authenticate, run an interactive shell.
//!
//! The UI talks to a session through two channels:
//!  * [`Cmd`] (UI → session): keystrokes, resize, close
//!  * [`Event`] (session → UI): output bytes, status, prompts that need a user answer

pub use russh;

mod files;
mod scp;
pub use files::{basename, join, parent, EntryKind, FileEvent, FileReq, Job, RemoteEntry};

use anyhow::{anyhow, bail, Context, Result};
use russh::client::{self, AuthResult, KeyboardInteractiveAuthResponse};
use russh::keys::{self, PrivateKeyWithHashAlg, PublicKeyOrCertificate};
use russh::{ChannelMsg, MethodKind};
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

#[derive(Debug, Clone)]
pub struct ConnectSpec {
    pub transport: Transport,
    /// Empty + IAP + key on an OS Login VM → username comes from the OS Login profile.
    pub user: String,
    pub key_path: Option<PathBuf>,
    /// Saved password (otherwise asked for if the server wants one).
    pub password: Option<String>,
    pub known_hosts: PathBuf,
    pub cols: u16,
    pub rows: u16,
}

/// UI → session.
#[derive(Debug)]
pub enum Cmd {
    Data(Vec<u8>),
    Resize { cols: u16, rows: u16 },
    /// File browser / transfer request (opens SFTP on first use).
    Files(FileReq),
    Close,
}

/// One question in a [`Event::Prompt`].
#[derive(Debug, Clone)]
pub struct PromptField {
    pub label: String,
    pub echo: bool,
}

/// Session → UI.
pub enum Event {
    Status(String),
    Connected { user: String },
    Data(Vec<u8>),
    /// Ask the user something (passwords, passphrases, MFA). `None` reply = cancel.
    Prompt { title: String, instructions: String, fields: Vec<PromptField>, reply: oneshot::Sender<Option<Vec<String>>> },
    /// First connection to this host: accept and remember its key?
    HostKeyUnknown { host: String, fingerprint: String, reply: oneshot::Sender<bool> },
    Files(FileEvent),
    Closed { error: Option<String> },
}

/// Spawn a session on the tokio runtime. `wake` is called after each event so the UI can repaint.
pub fn spawn(
    rt: &tokio::runtime::Handle,
    spec: ConnectSpec,
    events: std::sync::mpsc::Sender<Event>,
    wake: Arc<dyn Fn() + Send + Sync>,
) -> mpsc::UnboundedSender<Cmd> {
    let (tx, rx) = mpsc::unbounded_channel();
    rt.spawn(async move {
        let ev = Emitter { tx: events, wake };
        let res = run(spec, rx, &ev).await;
        ev.send(Event::Closed { error: res.err().map(|e| format!("{e:#}")) });
    });
    tx
}

#[derive(Clone)]
struct Emitter {
    tx: std::sync::mpsc::Sender<Event>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl Emitter {
    fn send(&self, e: Event) {
        let _ = self.tx.send(e);
        (self.wake)();
    }
    fn status(&self, s: impl Into<String>) {
        self.send(Event::Status(s.into()));
    }
    async fn prompt(&self, title: &str, instructions: &str, fields: Vec<PromptField>) -> Option<Vec<String>> {
        let (reply, rx) = oneshot::channel();
        self.send(Event::Prompt { title: title.into(), instructions: instructions.into(), fields, reply });
        rx.await.ok().flatten()
    }
}

struct Handler {
    host: String,
    port: u16,
    known_hosts: PathBuf,
    ev: Emitter,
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
                    keys::known_hosts::learn_known_hosts_path(&self.host, self.port, key, &self.known_hosts)
                        .context("saving host key")?;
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
}

async fn run(spec: ConnectSpec, mut cmds: mpsc::UnboundedReceiver<Cmd>, ev: &Emitter) -> Result<()> {
    let (kh_host, kh_port) = spec.transport.host_key_name();
    let handler = Handler { host: kh_host, port: kh_port, known_hosts: spec.known_hosts.clone(), ev: ev.clone() };
    let config = Arc::new(client::Config {
        keepalive_interval: Some(Duration::from_secs(30)),
        keepalive_max: 4,
        inactivity_timeout: None,
        ..Default::default()
    });

    let mut user = spec.user.clone();
    let key = match &spec.key_path {
        Some(p) => Some(load_key(p, ev).await?),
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
    authenticate(&mut handle, &user, key, spec.password.clone(), ev).await?;
    ev.send(Event::Connected { user: user.clone() });
    let handle = Arc::new(handle);
    let mut files_tx: Option<mpsc::UnboundedSender<FileReq>> = None;

    let mut ch = handle.channel_open_session().await?;
    ch.request_pty(false, "xterm-256color", spec.cols.into(), spec.rows.into(), 0, 0, &[]).await?;
    ch.request_shell(false).await?;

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
                Some(Cmd::Resize { cols, rows }) => ch.window_change(cols.into(), rows.into(), 0, 0).await?,
                Some(Cmd::Files(req)) => {
                    let tx = files_tx.get_or_insert_with(|| {
                        let (t, r) = mpsc::unbounded_channel();
                        tokio::spawn(files::actor(handle.clone(), r, ev.clone()));
                        t
                    });
                    let _ = tx.send(req);
                }
                Some(Cmd::Close) | None => {
                    let _ = ch.eof().await;
                    break;
                }
            }
        }
    }
    let _ = handle.disconnect(russh::Disconnect::ByApplication, "", "en").await;
    Ok(())
}

async fn load_key(path: &PathBuf, ev: &Emitter) -> Result<Arc<keys::PrivateKey>> {
    let text = std::fs::read_to_string(path).with_context(|| format!("reading key {}", path.display()))?;
    match keys::decode_secret_key(&text, None) {
        Ok(k) => Ok(Arc::new(k)),
        Err(keys::Error::KeyIsEncrypted) => loop {
            let Some(ans) = ev
                .prompt("Key passphrase", &path.display().to_string(), vec![PromptField { label: "Passphrase".into(), echo: false }])
                .await
            else {
                bail!("cancelled");
            };
            match keys::decode_secret_key(&text, Some(&ans[0])) {
                Ok(k) => return Ok(Arc::new(k)),
                Err(e) => ev.status(format!("Wrong passphrase ({e})")),
            }
        },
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

async fn authenticate<H: client::Handler>(
    handle: &mut client::Handle<H>,
    user: &str,
    key: Option<Arc<keys::PrivateKey>>,
    mut password: Option<String>,
    ev: &Emitter,
) -> Result<()> {
    let mut methods: Option<russh::MethodSet> = None;
    let allowed = |m: &Option<russh::MethodSet>, k: MethodKind| m.as_ref().map(|s| s.contains(&k)).unwrap_or(true);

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

    if allowed(&methods, MethodKind::Password) {
        for attempt in 0..3 {
            let pw = match password.take() {
                Some(p) if attempt == 0 => p,
                _ => match ev
                    .prompt("Password", &format!("{user}"), vec![PromptField { label: "Password".into(), echo: false }])
                    .await
                {
                    Some(a) => a.into_iter().next().unwrap_or_default(),
                    None => bail!("cancelled"),
                },
            };
            match handle.authenticate_password(user, pw).await? {
                AuthResult::Success => return Ok(()),
                AuthResult::Failure { remaining_methods, .. } => {
                    ev.status("Wrong password");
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
                        ev.prompt(&title, &instructions, fields).await.ok_or_else(|| anyhow!("cancelled"))?
                    };
                    resp = handle.authenticate_keyboard_interactive_respond(answers).await?;
                }
            }
        }
    }

    let offered: Vec<String> = methods
        .map(|m| m.iter().map(|k| format!("{k:?}")).collect())
        .unwrap_or_default();
    bail!("authentication failed (server accepts: {})", if offered.is_empty() { "?".into() } else { offered.join(", ") })
}
