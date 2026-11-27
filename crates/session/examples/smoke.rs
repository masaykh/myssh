//! Headless smoke test of the session engine (same code path as the GUI): shell, resize, and a
//! file round trip (upload dir → download → compare → delete).
//!   cargo run -p session --example smoke -- <project> <zone> <instance> <key> [user]
//! Set MYSSH_FORCE_SCP=1 to exercise the SCP fallback instead of SFTP.
use session::{Cmd, ConnectSpec, Event, FileEvent, FileReq, Forward, ForwardKind, Job, Transport};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Instant;

fn make_tree(root: &Path) {
    let _ = std::fs::remove_dir_all(root);
    std::fs::create_dir_all(root.join("sub/deeper")).unwrap();
    std::fs::write(root.join("a.txt"), b"hello\n").unwrap();
    std::fs::write(root.join("empty"), b"").unwrap();
    std::fs::write(root.join("sub/name with spaces.txt"), b"spaces ok\n").unwrap();
    let big: Vec<u8> = (0..8_000_000u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect();
    std::fs::write(root.join("sub/deeper/big.bin"), big).unwrap();
}

fn same_tree(a: &Path, b: &Path) -> Result<usize, String> {
    let mut n = 0;
    for e in std::fs::read_dir(a).map_err(|e| e.to_string())? {
        let e = e.unwrap();
        let other = b.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            n += same_tree(&e.path(), &other)?;
        } else {
            let x = std::fs::read(e.path()).unwrap();
            let y = std::fs::read(&other).map_err(|err| format!("{}: {err}", other.display()))?;
            if x != y {
                return Err(format!("{} differs", other.display()));
            }
            n += 1;
        }
    }
    Ok(n)
}

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let tmp = std::env::temp_dir().join("myssh-smoke");
    let kh = std::env::temp_dir().join("myssh-smoke-known_hosts");
    let spec = ConnectSpec {
        transport: Transport::Iap { project: a[0].clone(), zone: a[1].clone(), instance: a[2].clone(), port: 22, account: None },
        user: a.get(4).cloned().unwrap_or_default(),
        key_path: Some(a[3].clone().into()),
        use_agent: false,
        forwards: vec![
            Forward { kind: ForwardKind::Local, bind_port: 18022, host: "localhost".into(), port: 22, ..Default::default() },
            Forward { kind: ForwardKind::Dynamic, bind_port: 18023, ..Default::default() },
            Forward { kind: ForwardKind::Remote, bind_port: 18024, host: "127.0.0.1".into(), port: 18025, ..Default::default() },
        ],
        secrets: Arc::new(session::NoSecrets),
        command: None,
        pty: true,
        known_hosts: kh,
        cols: 100,
        rows: 30,
    };
    let src: PathBuf = tmp.join("up").join("myssh-smoke-dir");
    let dl: PathBuf = tmp.join("down");
    make_tree(&src);
    let _ = std::fs::remove_dir_all(&dl);
    std::fs::create_dir_all(&dl).unwrap();

    remote_and_tunnel_checks(rt.handle(), &a);
    let (etx, erx) = std::sync::mpsc::channel();
    let tx = session::spawn(rt.handle(), spec, etx, Arc::new(|| {}));
    let cancel = Arc::new(AtomicBool::new(false));
    let mut started = false;
    let mut home = String::new();
    let mut step = 0;
    let mut t0 = Instant::now();
    let mut out = Vec::new();
    let mut ok = true;
    let mut changes = 0;
    let mut joins: Vec<std::thread::JoinHandle<()>> = Vec::new();
    for ev in erx {
        match ev {
            Event::Status(s) => eprintln!("[status] {s}"),
            Event::Connected { user } => eprintln!("[connected] as {user}"),
            Event::HostKeyUnknown { host, fingerprint, reply } => {
                eprintln!("[hostkey] {host} {fingerprint} -> accept");
                let _ = reply.send(true);
            }
            Event::Notice(n) => eprintln!("[notice] {n}"),
            Event::Forwards(f) => eprintln!("[forwards] {f:?}"),
            Event::Prompt { title, reply, .. } => {
                eprintln!("[prompt] {title} -> cancel");
                let _ = reply.send(None);
            }
            Event::Data(d) => {
                out.extend_from_slice(&d);
                if !started {
                    started = true;
                    std::thread::spawn(forward_checks);
                    // Second shell on the same connection.
                    let (t2, r2) = tokio::sync::mpsc::unbounded_channel();
                    let (e2, er2) = std::sync::mpsc::channel();
                    tx.send(Cmd::NewShell { cmds: r2, events: e2, wake: Arc::new(|| {}), cols: 80, rows: 24, command: session::Mux::Tmux.attach_command("myssh-smoke"), pty: true }).unwrap();
                    let (rt2, rr2) = std::sync::mpsc::channel();
                    tx.send(Cmd::Run { command: "tmux -V; screen -v | head -1".into(), reply: rt2 }).unwrap();
                    std::thread::spawn(move || eprintln!("[run] {:?}", rr2.recv()));
                    let txl = tx.clone();
                    joins.push(std::thread::spawn(move || {
                        std::thread::sleep(std::time::Duration::from_millis(1500));
                        let (lt, lr) = std::sync::mpsc::channel();
                        txl.send(Cmd::Run { command: session::Mux::Tmux.list_command().unwrap().into(), reply: lt }).unwrap();
                        if let Ok(Ok(out)) = lr.recv() {
                            eprintln!("[tmux ls] {:?}", session::Mux::Tmux.parse_list(&out));
                        }
                    }));
                    joins.push(std::thread::spawn(move || {
                        let mut sent = false;
                        let mut buf = Vec::new();
                        for ev in er2 {
                            match ev {
                                Event::Data(d) => {
                                    buf.extend_from_slice(&d);
                                    if !sent {
                                        sent = true;
                                        t2.send(Cmd::Data(b"sleep 5; echo SHELL2:$((6*7)):${TMUX:+in-tmux}; tmux kill-session\r".to_vec())).unwrap();
                                    }
                                }
                                Event::Closed { error } => {
                                    let ok = String::from_utf8_lossy(&buf).contains("SHELL2:42:in-tmux");
                                    eprintln!("[shell2] closed {error:?}, output ok: {ok}");
                                    break;
                                }
                                _ => {}
                            }
                        }
                    }));
                    tx.send(Cmd::Resize { cols: 120, rows: 40 }).unwrap();
                    tx.send(Cmd::Files(FileReq::List { path: String::new() })).unwrap();
                }
            }
            Event::Files(f) => match f {
                FileEvent::Ready { backend } => eprintln!("[files] backend {backend}"),
                FileEvent::Unavailable { error } => {
                    eprintln!("[files] UNAVAILABLE {error}");
                    ok = false;
                    tx.send(Cmd::Close).unwrap();
                }
                FileEvent::Listing { path, entries } if path.ends_with("myssh-smoke-renamed") => {
                    let names: Vec<_> = entries.iter().map(|e| e.name.as_str()).collect();
                    eprintln!("[files] renamed dir contains {names:?}");
                    if !names.contains(&"new dir") {
                        ok = false;
                    }
                    tx.send(Cmd::Files(FileReq::Delete { paths: vec![path] })).unwrap();
                }
                FileEvent::Listing { path, entries } => {
                    let has = entries.iter().any(|e| e.name == "myssh-smoke-dir");
                    eprintln!("[files] {path}: {} entries, test dir present: {has}", entries.len());
                    if step == 0 {
                        home = path;
                        step = 1;
                        t0 = Instant::now();
                        let job = Job::Upload { local: src.clone(), remote_dir: home.clone() };
                        tx.send(Cmd::Files(FileReq::Transfer { id: 1, job, cancel: cancel.clone() })).unwrap();
                    } else {
                        if has {
                            ok = false;
                            eprintln!("[files] FAIL: delete did not remove the directory");
                        }
                        tx.send(Cmd::Data(b"echo REMOTEFWD > /dev/tcp/localhost/18024; echo SMOKE:$(whoami)@$(hostname):$(tput cols)x$(tput lines); exit\r".to_vec())).unwrap();
                    }
                }
                FileEvent::Progress { id, done, total, file } => eprintln!("[xfer {id}] {done}/{total} {file}"),
                FileEvent::Finished { id, error } => {
                    eprintln!("[xfer {id}] finished in {:.1}s: {error:?}", t0.elapsed().as_secs_f32());
                    if error.is_some() {
                        ok = false;
                    }
                    if id == 1 {
                        t0 = Instant::now();
                        let job = Job::Download { remote: session::join(&home, "myssh-smoke-dir"), local_dir: dl.clone() };
                        tx.send(Cmd::Files(FileReq::Transfer { id: 2, job, cancel: cancel.clone() })).unwrap();
                    } else {
                        match same_tree(&src, &dl.join("myssh-smoke-dir")) {
                            Ok(n) => eprintln!("[files] round trip OK: {n} files identical"),
                            Err(e) => {
                                ok = false;
                                eprintln!("[files] FAIL: {e}");
                            }
                        }
                        tx.send(Cmd::Files(FileReq::Mkdir { path: session::join(&home, "myssh-smoke-dir/new dir") })).unwrap();
                    }
                }
                FileEvent::Changed { message } => {
                    eprintln!("[files] {message}");
                    changes += 1;
                    let d1 = session::join(&home, "myssh-smoke-dir");
                    let d2 = session::join(&home, "myssh-smoke-renamed");
                    let req = match changes {
                        1 => FileReq::Rename { from: d1, to: d2 },
                        2 => FileReq::Chmod { path: d2, mode: 0o700 },
                        3 => FileReq::List { path: d2 },
                        _ => FileReq::List { path: home.clone() },
                    };
                    tx.send(Cmd::Files(req)).unwrap();
                }
                FileEvent::Error { op, error } => {
                    ok = false;
                    eprintln!("[files] ERROR {op}: {error}");
                    tx.send(Cmd::Data(b"exit\r".to_vec())).unwrap();
                }
            },
            Event::Closed { error } => {
                eprintln!("[closed] {error:?}");
                break;
            }
        }
    }
    for j in joins {
        let _ = j.join();
    }
    let text = String::from_utf8_lossy(&out);
    if std::env::var_os("SMOKE_RAW").is_some() {
        let tail: String = text.chars().rev().take(600).collect::<Vec<_>>().into_iter().rev().collect();
        println!("{tail:?}");
    }
    for l in text.lines().map(|l| l.trim_start_matches('\r')).filter(|l| l.contains("SMOKE:")) {
        println!("{}", &l[l.find("SMOKE:").unwrap()..]);
    }
    println!("FILES: {}", if ok { "OK" } else { "FAILED" });
}

/// Local forward and SOCKS5 proxy both reach the server's own sshd: expect an SSH banner.
fn forward_checks() {
    std::thread::sleep(std::time::Duration::from_millis(500));
    let banner = |mut s: std::net::TcpStream| -> String {
        s.set_read_timeout(Some(std::time::Duration::from_secs(10))).unwrap();
        let mut b = [0u8; 64];
        let n = s.read(&mut b).unwrap_or(0);
        String::from_utf8_lossy(&b[..n]).lines().next().unwrap_or("").to_string()
    };
    match std::net::TcpStream::connect("127.0.0.1:18022") {
        Ok(s) => eprintln!("[fwd L] {}", banner(s)),
        Err(e) => eprintln!("[fwd L] FAIL {e}"),
    }
    let r = (|| -> std::io::Result<String> {
        let mut s = std::net::TcpStream::connect("127.0.0.1:18023")?;
        s.write_all(&[5, 1, 0])?;
        let mut r = [0u8; 2];
        s.read_exact(&mut r)?;
        let host = b"localhost";
        let mut req = vec![5, 1, 0, 3, host.len() as u8];
        req.extend_from_slice(host);
        req.extend_from_slice(&22u16.to_be_bytes());
        s.write_all(&req)?;
        let mut rep = [0u8; 10];
        s.read_exact(&mut rep)?;
        if rep[1] != 0 {
            return Ok(format!("SOCKS error {}", rep[1]));
        }
        Ok(banner(s))
    })();
    eprintln!("[fwd D] {r:?}");
}

/// Remote forward target (server:18024 → here:18025) and an SSH-less IAP tunnel (here:18030 → instance:22).
fn remote_and_tunnel_checks(rt: &tokio::runtime::Handle, a: &[String]) {
    let l = std::net::TcpListener::bind("127.0.0.1:18025").unwrap();
    std::thread::spawn(move || {
        if let Ok((mut s, _)) = l.accept() {
            let mut b = String::new();
            let _ = s.read_to_string(&mut b);
            eprintln!("[fwd R] received {:?}", b.trim());
        }
    });
    let (etx, erx) = std::sync::mpsc::channel();
    let spec = session::TunnelSpec {
        project: a[0].clone(),
        zone: a[1].clone(),
        instance: a[2].clone(),
        port: 22,
        account: None,
        listen: "127.0.0.1:18030".into(),
    };
    let tx = session::spawn_tunnel(rt, spec, etx, Arc::new(|| {}));
    std::thread::spawn(move || {
        for ev in erx {
            match ev {
                Event::Connected { .. } => {
                    let mut s = std::net::TcpStream::connect("127.0.0.1:18030").unwrap();
                    s.set_read_timeout(Some(std::time::Duration::from_secs(15))).unwrap();
                    let mut b = [0u8; 64];
                    let n = s.read(&mut b).unwrap_or(0);
                    eprintln!("[tunnel] {}", String::from_utf8_lossy(&b[..n]).trim());
                    drop(s);
                    std::thread::sleep(std::time::Duration::from_millis(300));
                    let _ = tx.send(Cmd::Close);
                }
                Event::Notice(n) => eprintln!("[tunnel] {n}"),
                Event::Closed { error } => {
                    eprintln!("[tunnel] stopped {error:?}");
                    break;
                }
                _ => {}
            }
        }
    });
}
