//! Headless smoke test of the session engine (same code path as the GUI).
//!   cargo run -p session --example smoke -- <project> <zone> <instance> <key> [user]
use session::{Cmd, ConnectSpec, Event, Transport};
use std::sync::Arc;

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let kh = std::env::temp_dir().join("myssh-smoke-known_hosts");
    let spec = ConnectSpec {
        transport: Transport::Iap { project: a[0].clone(), zone: a[1].clone(), instance: a[2].clone(), port: 22, account: None },
        user: a.get(4).cloned().unwrap_or_default(),
        key_path: Some(a[3].clone().into()),
        password: None,
        known_hosts: kh,
        cols: 100,
        rows: 30,
    };
    let (etx, erx) = std::sync::mpsc::channel();
    let tx = session::spawn(rt.handle(), spec, etx, Arc::new(|| {}));
    let mut sent = false;
    let mut out = Vec::new();
    for ev in erx {
        match ev {
            Event::Status(s) => eprintln!("[status] {s}"),
            Event::Connected { user } => {
                eprintln!("[connected] as {user}");
            }
            Event::HostKeyUnknown { host, fingerprint, reply } => {
                eprintln!("[hostkey] {host} {fingerprint} -> accept");
                let _ = reply.send(true);
            }
            Event::Prompt { title, reply, .. } => {
                eprintln!("[prompt] {title} -> cancel");
                let _ = reply.send(None);
            }
            Event::Data(d) => {
                out.extend_from_slice(&d);
                if !sent {
                    sent = true;
                    tx.send(Cmd::Resize { cols: 120, rows: 40 }).unwrap();
                    tx.send(Cmd::Data(b"echo SMOKE:$(whoami)@$(hostname):$(tput cols)x$(tput lines); exit\r".to_vec())).unwrap();
                }
            }
            Event::Closed { error } => {
                eprintln!("[closed] {error:?}");
                break;
            }
        }
    }
    let text = String::from_utf8_lossy(&out);
    if std::env::var_os("SMOKE_RAW").is_some() {
        let tail: String = text.chars().rev().take(600).collect::<Vec<_>>().into_iter().rev().collect();
        println!("{tail:?}");
    }
    for l in text.lines().map(|l| l.trim_start_matches('\r')).filter(|l| l.starts_with("SMOKE:")) {
        println!("{l}");
    }
}
