//! Headless smoke test of the session engine (same code path as the GUI): shell, resize, and a
//! file round trip (upload dir → download → compare → delete).
//!   cargo run -p session --example smoke -- <project> <zone> <instance> <key> [user]
//! Set MYSSH_FORCE_SCP=1 to exercise the SCP fallback instead of SFTP.
use session::{Cmd, ConnectSpec, Event, FileEvent, FileReq, Job, Transport};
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
        password: None,
        known_hosts: kh,
        cols: 100,
        rows: 30,
    };
    let src: PathBuf = tmp.join("up").join("myssh-smoke-dir");
    let dl: PathBuf = tmp.join("down");
    make_tree(&src);
    let _ = std::fs::remove_dir_all(&dl);
    std::fs::create_dir_all(&dl).unwrap();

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
    for ev in erx {
        match ev {
            Event::Status(s) => eprintln!("[status] {s}"),
            Event::Connected { user } => eprintln!("[connected] as {user}"),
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
                if !started {
                    started = true;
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
                        tx.send(Cmd::Data(b"echo SMOKE:$(whoami)@$(hostname):$(tput cols)x$(tput lines); exit\r".to_vec())).unwrap();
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
