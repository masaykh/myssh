//! Port forwarding over an SSH connection (local `-L`, remote `-R`, dynamic SOCKS `-D`)
//! and plain IAP TCP tunnels without SSH (`gcloud compute start-iap-tunnel`).

use anyhow::{anyhow, bail, Context, Result};
use russh::client;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ForwardKind {
    /// Listen locally, connect from the server (`ssh -L`).
    #[default]
    Local,
    /// Listen on the server, connect from here (`ssh -R`).
    Remote,
    /// Local SOCKS4/5 proxy, connections made from the server (`ssh -D`).
    Dynamic,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Forward {
    pub kind: ForwardKind,
    /// Listen address; empty = 127.0.0.1 (local/dynamic) or localhost (remote).
    pub bind_addr: String,
    pub bind_port: u16,
    /// Destination (unused for dynamic).
    pub host: String,
    pub port: u16,
}

impl Default for Forward {
    fn default() -> Self {
        Self { kind: ForwardKind::Local, bind_addr: String::new(), bind_port: 0, host: "localhost".into(), port: 0 }
    }
}

impl Forward {
    fn bind(&self) -> String {
        if !self.bind_addr.trim().is_empty() {
            self.bind_addr.trim().to_string()
        } else if self.kind == ForwardKind::Remote {
            "localhost".into()
        } else {
            "127.0.0.1".into()
        }
    }

    pub fn describe(&self) -> String {
        match self.kind {
            ForwardKind::Local => format!("L {}:{} ➡ {}:{}", self.bind(), self.bind_port, self.host, self.port),
            ForwardKind::Remote => format!("R server {}:{} ➡ {}:{}", self.bind(), self.bind_port, self.host, self.port),
            ForwardKind::Dynamic => format!("D SOCKS {}:{}", self.bind(), self.bind_port),
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.bind_port == 0 && self.kind != ForwardKind::Remote {
            return Err(format!("{}: listen port is required", self.describe()));
        }
        if self.kind != ForwardKind::Dynamic && (self.host.trim().is_empty() || self.port == 0) {
            return Err(format!("{}: destination host and port are required", self.describe()));
        }
        Ok(())
    }
}

/// Remote forwards: server-side port ➡ local destination. Shared with the client handler,
/// which receives the server's `forwarded-tcpip` channel opens.
pub(crate) type RemoteMap = Arc<Mutex<HashMap<u32, (String, u16)>>>;

pub(crate) async fn handle_forwarded(map: &RemoteMap, channel: russh::Channel<client::Msg>, port: u32, reply: client::ChannelOpenHandle) {
    let target = map.lock().unwrap().get(&port).cloned();
    let Some((host, p)) = target else {
        tracing::warn!("server opened forwarded channel for unknown port {port}");
        return; // dropping `reply` rejects
    };
    reply.accept().await;
    tokio::spawn(async move {
        match TcpStream::connect((host.as_str(), p)).await {
            Ok(mut sock) => {
                let _ = sock.set_nodelay(true);
                let mut ch = channel.into_stream();
                let _ = tokio::io::copy_bidirectional(&mut sock, &mut ch).await;
            }
            Err(e) => tracing::warn!("remote forward ➡ {host}:{p}: {e}"),
        }
    });
}

/// Start one forward. Returns a description of what is now active (with the actual port).
pub(crate) async fn start<H: client::Handler + 'static>(
    handle: &Arc<client::Handle<H>>,
    remote: &RemoteMap,
    f: &Forward,
    tasks: &mut Vec<tokio::task::JoinHandle<()>>,
) -> Result<String> {
    f.validate().map_err(|e| anyhow!(e))?;
    match f.kind {
        ForwardKind::Remote => {
            let bind = f.bind();
            let port = handle.tcpip_forward(bind.clone(), f.bind_port as u32).await.with_context(|| format!("server refused {}", f.describe()))?;
            let port = if port == 0 { f.bind_port as u32 } else { port };
            remote.lock().unwrap().insert(port, (f.host.clone(), f.port));
            Ok(format!("R server {bind}:{port} ➡ {}:{}", f.host, f.port))
        }
        ForwardKind::Local | ForwardKind::Dynamic => {
            let listener = TcpListener::bind((f.bind(), f.bind_port)).await.with_context(|| format!("cannot listen on {}:{}", f.bind(), f.bind_port))?;
            let addr = listener.local_addr()?;
            let h = handle.clone();
            let f2 = f.clone();
            tasks.push(tokio::spawn(async move {
                loop {
                    let Ok((sock, peer)) = listener.accept().await else { break };
                    let h = h.clone();
                    let f = f2.clone();
                    tokio::spawn(async move {
                        let _ = sock.set_nodelay(true);
                        let r = if f.kind == ForwardKind::Local {
                            pipe(&h, sock, &f.host, f.port, peer).await
                        } else {
                            socks(&h, sock, peer).await
                        };
                        if let Err(e) = r {
                            tracing::info!("forward {} from {peer}: {e:#}", f.describe());
                        }
                    });
                }
            }));
            Ok(match f.kind {
                ForwardKind::Local => format!("L {addr} ➡ {}:{}", f.host, f.port),
                _ => format!("D SOCKS {addr}"),
            })
        }
    }
}

async fn pipe<H: client::Handler>(h: &client::Handle<H>, mut sock: TcpStream, host: &str, port: u16, peer: std::net::SocketAddr) -> Result<()> {
    let ch = h
        .channel_open_direct_tcpip(host, port as u32, peer.ip().to_string(), peer.port() as u32)
        .await
        .with_context(|| format!("server could not connect to {host}:{port}"))?;
    let mut cs = ch.into_stream();
    tokio::io::copy_bidirectional(&mut sock, &mut cs).await?;
    Ok(())
}

/// Minimal SOCKS4/4a/5 server (no auth, CONNECT only).
async fn socks<H: client::Handler>(h: &client::Handle<H>, mut s: TcpStream, peer: std::net::SocketAddr) -> Result<()> {
    let ver = s.read_u8().await?;
    let (host, port) = match ver {
        5 => {
            let n = s.read_u8().await? as usize;
            let mut methods = vec![0u8; n];
            s.read_exact(&mut methods).await?;
            if !methods.contains(&0) {
                s.write_all(&[5, 0xff]).await?;
                bail!("SOCKS5 client requires authentication");
            }
            s.write_all(&[5, 0]).await?;
            let mut hdr = [0u8; 4];
            s.read_exact(&mut hdr).await?;
            if hdr[1] != 1 {
                s.write_all(&[5, 7, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
                bail!("SOCKS5 command {} not supported", hdr[1]);
            }
            let host = match hdr[3] {
                1 => {
                    let mut a = [0u8; 4];
                    s.read_exact(&mut a).await?;
                    std::net::Ipv4Addr::from(a).to_string()
                }
                3 => {
                    let n = s.read_u8().await? as usize;
                    let mut d = vec![0u8; n];
                    s.read_exact(&mut d).await?;
                    String::from_utf8_lossy(&d).into_owned()
                }
                4 => {
                    let mut a = [0u8; 16];
                    s.read_exact(&mut a).await?;
                    std::net::Ipv6Addr::from(a).to_string()
                }
                t => bail!("SOCKS5 address type {t}"),
            };
            let port = s.read_u16().await?;
            (host, port)
        }
        4 => {
            let cmd = s.read_u8().await?;
            let port = s.read_u16().await?;
            let mut ip = [0u8; 4];
            s.read_exact(&mut ip).await?;
            read_cstr(&mut s).await?; // user id
            let host = if ip[0] == 0 && ip[3] != 0 { read_cstr(&mut s).await? } else { std::net::Ipv4Addr::from(ip).to_string() };
            if cmd != 1 {
                s.write_all(&[0, 0x5b, 0, 0, 0, 0, 0, 0]).await?;
                bail!("SOCKS4 command {cmd} not supported");
            }
            (host, port)
        }
        v => bail!("not a SOCKS request (version byte {v})"),
    };
    let ch = match h.channel_open_direct_tcpip(host.clone(), port as u32, peer.ip().to_string(), peer.port() as u32).await {
        Ok(ch) => ch,
        Err(e) => {
            let _ = s.write_all(if ver == 5 { &[5, 5, 0, 1, 0, 0, 0, 0, 0, 0][..] } else { &[0, 0x5b, 0, 0, 0, 0, 0, 0][..] }).await;
            return Err(anyhow!("server could not connect to {host}:{port}: {e}"));
        }
    };
    s.write_all(if ver == 5 { &[5, 0, 0, 1, 0, 0, 0, 0, 0, 0][..] } else { &[0, 0x5a, 0, 0, 0, 0, 0, 0][..] }).await?;
    let mut cs = ch.into_stream();
    tokio::io::copy_bidirectional(&mut s, &mut cs).await?;
    Ok(())
}

async fn read_cstr(s: &mut TcpStream) -> Result<String> {
    let mut v = Vec::new();
    loop {
        let b = s.read_u8().await?;
        if b == 0 {
            break;
        }
        v.push(b);
        if v.len() > 255 {
            bail!("SOCKS4 string too long");
        }
    }
    Ok(String::from_utf8_lossy(&v).into_owned())
}
