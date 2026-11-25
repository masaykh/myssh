//! IAP TCP-forwarding tunnel over WebSocket, exposed as an in-process byte stream.

use crate::auth::TokenProvider;
use crate::frame::{self, Frame, MAX_DATA_FRAME_SIZE, SUBPROTOCOL_NAME};
use anyhow::{anyhow, bail, Context, Result};
use futures_util::{SinkExt, StreamExt};
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, ReadHalf, WriteHalf};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

const HOST: &str = "tunnel.cloudproxy.app";
const USER_AGENT: &str = concat!("myssh/", env!("CARGO_PKG_VERSION"));
/// Ack once this many received bytes are unacknowledged (gcloud uses 2 × max frame).
const ACK_WINDOW: u64 = 2 * MAX_DATA_FRAME_SIZE as u64;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_RECONNECTS: u32 = 5;

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// What to tunnel to.
#[derive(Debug, Clone)]
pub enum Target {
    /// A Compute Engine VM by name.
    Instance { project: String, zone: String, instance: String, interface: String, port: u16 },
    /// An arbitrary host inside a VPC (IAP "destination group" / host-based tunnel).
    Host { project: String, region: String, network: String, host: String, group: Option<String>, port: u16 },
}

impl Target {
    pub fn instance(project: &str, zone: &str, instance: &str, port: u16) -> Self {
        Target::Instance {
            project: project.into(),
            zone: zone.into(),
            instance: instance.into(),
            interface: "nic0".into(),
            port,
        }
    }

    fn connect_url(&self) -> String {
        let mut u = url::Url::parse(&format!("wss://{HOST}/v4/connect")).unwrap();
        {
            let mut q = u.query_pairs_mut();
            match self {
                Target::Instance { project, zone, instance, interface, port } => {
                    q.append_pair("project", project)
                        .append_pair("port", &port.to_string())
                        .append_pair("newWebsocket", "True")
                        .append_pair("zone", zone)
                        .append_pair("instance", instance)
                        .append_pair("interface", interface);
                }
                Target::Host { project, region, network, host, group, port } => {
                    q.append_pair("project", project)
                        .append_pair("port", &port.to_string())
                        .append_pair("newWebsocket", "True")
                        .append_pair("region", region)
                        .append_pair("network", network)
                        .append_pair("host", host);
                    if let Some(g) = group {
                        q.append_pair("group", g);
                    }
                }
            }
        }
        u.into()
    }

    fn reconnect_url(&self, sid: &str, ack: u64) -> String {
        let mut u = url::Url::parse(&format!("wss://{HOST}/v4/reconnect")).unwrap();
        {
            let mut q = u.query_pairs_mut();
            q.append_pair("sid", sid).append_pair("ack", &ack.to_string()).append_pair("newWebsocket", "True");
            match self {
                Target::Instance { zone, .. } => q.append_pair("zone", zone),
                Target::Host { region, .. } => q.append_pair("region", region),
            };
        }
        u.into()
    }
}

impl std::fmt::Display for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Target::Instance { project, zone, instance, port, .. } => write!(f, "{project}/{zone}/{instance}:{port}"),
            Target::Host { project, region, host, port, .. } => write!(f, "{project}/{region}/{host}:{port}"),
        }
    }
}

/// Open a tunnel. Returns once IAP has confirmed the backend connection, so
/// permission / firewall errors surface here rather than as a silent EOF.
///
/// The returned stream is `AsyncRead + AsyncWrite` and can be handed straight to an SSH client.
pub async fn connect(target: Target, tokens: Arc<TokenProvider>) -> Result<DuplexStream> {
    let (ws, sid) = tokio::time::timeout(CONNECT_TIMEOUT, open(&target, &tokens, None))
        .await
        .map_err(|_| anyhow!("IAP connect to {target} timed out"))??;
    let sid = sid.ok_or_else(|| anyhow!("IAP did not return a session id"))?;
    tracing::info!("IAP tunnel to {target} established");

    let (ours, theirs) = tokio::io::duplex(4 * MAX_DATA_FRAME_SIZE);
    let (rd, wr) = tokio::io::split(ours);
    tokio::spawn(async move {
        let mut pump = Pump { target, tokens, sid, ws, rd, wr, rx_total: 0, rx_acked: 0, tx_total: 0, unacked: VecDeque::new() };
        if let Err(e) = pump.run().await {
            tracing::warn!("IAP tunnel closed: {e:#}");
        }
    });
    Ok(theirs)
}

/// WebSocket handshake; for a fresh connect waits for CONNECT_SUCCESS_SID,
/// for a reconnect waits for RECONNECT_SUCCESS_ACK (returned via `Err`-free path in the pump).
async fn open(target: &Target, tokens: &TokenProvider, reconnect: Option<(&str, u64)>) -> Result<(Ws, Option<String>)> {
    let url = match reconnect {
        None => target.connect_url(),
        Some((sid, ack)) => target.reconnect_url(sid, ack),
    };
    let token = tokens.token().await.context("obtaining Google access token")?;
    let mut req = url.as_str().into_client_request()?;
    let h = req.headers_mut();
    h.insert("Sec-WebSocket-Protocol", HeaderValue::from_static(SUBPROTOCOL_NAME));
    h.insert("Origin", HeaderValue::from_static("bot:iap-tunneler"));
    h.insert("User-Agent", HeaderValue::from_static(USER_AGENT));
    h.insert("Authorization", HeaderValue::from_str(&format!("Bearer {token}"))?);

    let (mut ws, _resp) = tokio_tungstenite::connect_async(req).await.map_err(|e| match e {
        tokio_tungstenite::tungstenite::Error::Http(r) => {
            let body = r.body().as_ref().map(|b| String::from_utf8_lossy(b).into_owned()).unwrap_or_default();
            anyhow!("IAP handshake rejected: HTTP {} {}", r.status(), body.trim())
        }
        e => anyhow!("IAP websocket connect failed: {e}"),
    })?;

    if reconnect.is_some() {
        return Ok((ws, None));
    }
    // Wait for the session id.
    loop {
        match ws.next().await {
            Some(Ok(Message::Binary(b))) => {
                for f in frame::decode_all(&b).map_err(|_| anyhow!("malformed IAP frame"))? {
                    if let Frame::ConnectSuccessSid(sid) = f {
                        return Ok((ws, Some(String::from_utf8_lossy(&sid).into_owned())));
                    }
                }
            }
            Some(Ok(Message::Close(cf))) => bail!("IAP refused the tunnel: {}", describe_close(cf.as_ref())),
            Some(Ok(_)) => {}
            Some(Err(e)) => bail!("IAP websocket error: {e}"),
            None => bail!("IAP closed the connection before the tunnel was established"),
        }
    }
}

fn describe_close(cf: Option<&CloseFrame>) -> String {
    match cf {
        None => "connection closed".into(),
        Some(cf) => {
            let code: u16 = cf.code.into();
            let hint = match code {
                4003 => " (failed to connect to backend — is the VM running and does the firewall allow 35.235.240.0/20?)",
                4033 => " (not authorized — need roles/iap.tunnelResourceAccessor)",
                4047 => " (instance not found)",
                4004 | 4005 => " (reauthentication required)",
                _ => "",
            };
            format!("code {code}: {}{hint}", cf.reason)
        }
    }
}

struct Pump {
    target: Target,
    tokens: Arc<TokenProvider>,
    sid: String,
    ws: Ws,
    rd: ReadHalf<DuplexStream>,
    wr: WriteHalf<DuplexStream>,
    rx_total: u64,
    rx_acked: u64,
    tx_total: u64,
    /// Sent data not yet acknowledged by IAP: (stream offset of first byte, bytes).
    unacked: VecDeque<(u64, Vec<u8>)>,
}

enum Exit {
    LocalClosed,
    RemoteClosed,
    WsBroken(String),
}

impl Pump {
    async fn run(&mut self) -> Result<()> {
        let mut reconnects = 0;
        loop {
            match self.session().await? {
                Exit::LocalClosed => {
                    let _ = self.ws.close(None).await;
                    return Ok(());
                }
                Exit::RemoteClosed => {
                    let _ = self.wr.shutdown().await;
                    return Ok(());
                }
                Exit::WsBroken(why) => {
                    reconnects += 1;
                    if reconnects > MAX_RECONNECTS {
                        let _ = self.wr.shutdown().await;
                        bail!("giving up after {MAX_RECONNECTS} reconnects: {why}");
                    }
                    tracing::info!("IAP websocket dropped ({why}); reconnecting ({reconnects}/{MAX_RECONNECTS})");
                    tokio::time::sleep(Duration::from_millis(500 * reconnects as u64)).await;
                    if let Err(e) = self.reconnect().await {
                        tracing::warn!("reconnect failed: {e:#}");
                    }
                }
            }
        }
    }

    async fn reconnect(&mut self) -> Result<()> {
        let (ws, _) = tokio::time::timeout(
            CONNECT_TIMEOUT,
            open(&self.target, &self.tokens, Some((&self.sid, self.rx_total))),
        )
        .await
        .map_err(|_| anyhow!("timeout"))??;
        self.ws = ws;
        self.rx_acked = self.rx_total;
        // Wait for RECONNECT_SUCCESS_ACK, then resend what the server hasn't seen.
        loop {
            match self.ws.next().await {
                Some(Ok(Message::Binary(b))) => {
                    for f in frame::decode_all(&b).map_err(|_| anyhow!("malformed IAP frame"))? {
                        match f {
                            Frame::ReconnectSuccessAck(n) => {
                                self.drop_acked(n);
                                let pending: Vec<(u64, Vec<u8>)> = self.unacked.iter().cloned().collect();
                                for (off, data) in pending {
                                    let skip = n.saturating_sub(off) as usize;
                                    if skip < data.len() {
                                        self.ws.send(Message::binary(frame::encode_data(&data[skip..]))).await?;
                                    }
                                }
                                return Ok(());
                            }
                            other => self.handle_frame(other).await?,
                        }
                    }
                }
                Some(Ok(Message::Close(cf))) => bail!("reconnect refused: {}", describe_close(cf.as_ref())),
                Some(Ok(_)) => {}
                Some(Err(e)) => bail!("{e}"),
                None => bail!("closed during reconnect"),
            }
        }
    }

    fn drop_acked(&mut self, acked: u64) {
        while let Some((off, data)) = self.unacked.front() {
            if off + data.len() as u64 <= acked {
                self.unacked.pop_front();
            } else {
                break;
            }
        }
    }

    async fn handle_frame(&mut self, f: Frame) -> Result<()> {
        match f {
            Frame::Data(d) => {
                self.rx_total += d.len() as u64;
                self.wr.write_all(&d).await?;
                if self.rx_total - self.rx_acked > ACK_WINDOW {
                    self.ws.send(Message::binary(frame::encode_ack(self.rx_total))).await?;
                    self.rx_acked = self.rx_total;
                }
            }
            Frame::Ack(n) => self.drop_acked(n),
            Frame::ConnectSuccessSid(_) | Frame::ReconnectSuccessAck(_) => {}
            Frame::Unknown(tag) => tracing::debug!("ignoring IAP frame tag {tag:#06x}"),
        }
        Ok(())
    }

    async fn session(&mut self) -> Result<Exit> {
        let mut buf = vec![0u8; MAX_DATA_FRAME_SIZE];
        loop {
            tokio::select! {
                n = self.rd.read(&mut buf) => {
                    let n = n?;
                    if n == 0 {
                        return Ok(Exit::LocalClosed);
                    }
                    let chunk = buf[..n].to_vec();
                    let msg = Message::binary(frame::encode_data(&chunk));
                    self.unacked.push_back((self.tx_total, chunk));
                    self.tx_total += n as u64;
                    if let Err(e) = self.ws.send(msg).await {
                        return Ok(Exit::WsBroken(e.to_string()));
                    }
                }
                msg = self.ws.next() => match msg {
                    Some(Ok(Message::Binary(b))) => {
                        let frames = frame::decode_all(&b).map_err(|_| anyhow!("malformed IAP frame"))?;
                        for f in frames {
                            if let Err(e) = self.handle_frame(f).await {
                                // Local side gone (write failed) → treat as local close.
                                tracing::debug!("local write failed: {e:#}");
                                return Ok(Exit::LocalClosed);
                            }
                        }
                    }
                    Some(Ok(Message::Close(cf))) => {
                        let code: u16 = cf.as_ref().map(|c| c.code.into()).unwrap_or(1000);
                        // 1000 = normal; 4xxx other than reconnectable ones = final.
                        if code == 1000 || (4000..5000).contains(&code) && code != 4004 && code != 4005 {
                            tracing::info!("IAP closed tunnel: {}", describe_close(cf.as_ref()));
                            return Ok(Exit::RemoteClosed);
                        }
                        return Ok(Exit::WsBroken(describe_close(cf.as_ref())));
                    }
                    Some(Ok(_)) => {}
                    Some(Err(e)) => return Ok(Exit::WsBroken(e.to_string())),
                    None => return Ok(Exit::WsBroken("stream ended".into())),
                }
            }
        }
    }
}

/// Local port-forward mode (drop-in for `gcloud compute start-iap-tunnel`):
/// one IAP tunnel per accepted TCP connection.
pub async fn serve_local(listen: std::net::SocketAddr, target: Target, tokens: Arc<TokenProvider>) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(listen).await.with_context(|| format!("binding {listen}"))?;
    tracing::info!("listening on {} → IAP {target}", listener.local_addr()?);
    loop {
        let (mut sock, peer) = listener.accept().await?;
        let (target, tokens) = (target.clone(), tokens.clone());
        tokio::spawn(async move {
            match connect(target, tokens).await {
                Ok(mut tun) => {
                    tracing::info!("{peer}: tunnel open");
                    let r = tokio::io::copy_bidirectional(&mut sock, &mut tun).await;
                    tracing::info!("{peer}: closed {r:?}");
                }
                Err(e) => tracing::warn!("{peer}: {e:#}"),
            }
        });
    }
}
