//! Fallback file access for servers without the sftp subsystem:
//! listing/rename/delete via shell commands, transfers via the classic `scp -t` / `scp -f` protocol.

use crate::files::{basename, set_local_mtime, walk_local, EntryKind, Progress, RemoteEntry};
use anyhow::{anyhow, bail, Context, Result};
use russh::client::{self, Msg};
use russh::{Channel, ChannelMsg};
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

type Opener = Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Result<Channel<Msg>>> + Send>> + Send + Sync>;

pub(crate) struct Scp {
    open: Opener,
}

/// Single-quote for a POSIX shell.
pub fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

impl Scp {
    pub async fn new<H: client::Handler + 'static>(handle: Arc<client::Handle<H>>) -> Result<Self> {
        let open: Opener = Arc::new(move || {
            let h = handle.clone();
            Box::pin(async move { Ok(h.channel_open_session().await?) })
        });
        let s = Scp { open };
        let out = s.run_checked("command -v scp >/dev/null 2>&1 && echo yes || echo no").await?;
        if out.trim() != "yes" {
            bail!("server has neither sftp nor scp");
        }
        Ok(s)
    }

    /// Run a command; returns (exit status, stdout, stderr).
    pub async fn run(&self, cmd: &str) -> Result<(u32, String, String)> {
        let mut ch = (self.open)().await?;
        ch.exec(true, cmd).await?;
        let (mut out, mut err, mut status) = (Vec::new(), Vec::new(), None);
        while let Some(m) = ch.wait().await {
            match m {
                ChannelMsg::Data { data } => out.extend_from_slice(&data),
                ChannelMsg::ExtendedData { data, .. } => err.extend_from_slice(&data),
                ChannelMsg::ExitStatus { exit_status } => status = Some(exit_status),
                ChannelMsg::Failure => bail!("server refused to run commands"),
                ChannelMsg::Close => break,
                _ => {}
            }
        }
        Ok((status.unwrap_or(255), String::from_utf8_lossy(&out).into_owned(), String::from_utf8_lossy(&err).into_owned()))
    }

    pub async fn run_checked(&self, cmd: &str) -> Result<String> {
        let (st, out, err) = self.run(cmd).await?;
        if st != 0 {
            let msg = err.trim();
            bail!("{}", if msg.is_empty() { format!("exit status {st}") } else { msg.to_string() });
        }
        Ok(out)
    }

    pub async fn list(&self, path: &str) -> Result<(String, Vec<RemoteEntry>)> {
        let cd = match path {
            "" | "~" => "cd".to_string(),
            p if p.starts_with("~/") => format!("cd ~/{}", quote(&p[2..])),
            p => format!("cd -- {}", quote(p)),
        };
        let script = format!(
            "{cd} || exit 1; pwd; (LC_ALL=C ls -lan --time-style=+%s 2>/dev/null || LC_ALL=C ls -lan); \
             echo '//LINKDIRS'; for f in .* *; do [ -L \"$f\" ] && [ -d \"$f\" ] && printf '%s\\n' \"$f\"; done; true"
        );
        let out = self.run_checked(&script).await?;
        let mut lines = out.lines();
        let cwd = lines.next().ok_or_else(|| anyhow!("no output"))?.to_string();
        let mut entries = Vec::new();
        let mut linkdirs = std::collections::HashSet::new();
        let mut in_links = false;
        for l in lines {
            if l == "//LINKDIRS" {
                in_links = true;
            } else if in_links {
                linkdirs.insert(l.to_string());
            } else if let Some(e) = parse_ls(l) {
                entries.push(e);
            }
        }
        for e in &mut entries {
            if e.kind == EntryKind::Link && linkdirs.contains(&e.name) {
                e.link_dir = true;
            }
        }
        Ok((cwd, entries))
    }

    // ───────────── scp -t (upload) ─────────────

    pub async fn upload(&self, local: &Path, remote_dir: &str, p: &mut Progress<'_>) -> Result<()> {
        let items = tokio::task::block_in_place(|| walk_local(local))?;
        p.total = items.iter().map(|i| i.2).sum();
        p.report("");
        let ch = (self.open)().await?;
        ch.exec(true, format!("scp -r -p -t -- {}", quote(remote_dir))).await?;
        let stream = ch.into_stream();
        let (r, mut w) = tokio::io::split(stream);
        let mut r = BufReader::new(r);
        ack(&mut r).await?;
        let base = local.parent().unwrap_or(Path::new(""));
        let mut open_dirs: Vec<String> = Vec::new();
        let mut buf = vec![0u8; 64 * 1024];
        for (rel, is_dir, size, mtime) in items {
            p.check()?;
            let parent = rel.rsplit_once('/').map(|x| x.0.to_string());
            while open_dirs.last().is_some() && open_dirs.last() != parent.as_ref() {
                open_dirs.pop();
                w.write_all(b"E\n").await?;
                ack(&mut r).await?;
            }
            let name = basename(&rel).replace('\n', "_");
            if let Some(t) = mtime.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()) {
                w.write_all(format!("T{0} 0 {0} 0\n", t.as_secs()).as_bytes()).await?;
                ack(&mut r).await?;
            }
            if is_dir {
                w.write_all(format!("D0755 0 {name}\n").as_bytes()).await?;
                ack(&mut r).await.with_context(|| rel.clone())?;
                open_dirs.push(rel);
                continue;
            }
            let lpath = base.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
            let mut f = tokio::fs::File::open(&lpath).await.with_context(|| lpath.display().to_string())?;
            w.write_all(format!("C0644 {size} {name}\n").as_bytes()).await?;
            ack(&mut r).await.with_context(|| rel.clone())?;
            let mut left = size;
            while left > 0 {
                let n = f.read(&mut buf[..(left.min(64 * 1024) as usize)]).await?;
                if n == 0 {
                    bail!("{} shrank while uploading", lpath.display());
                }
                w.write_all(&buf[..n]).await?;
                left -= n as u64;
                p.add(n as u64, &rel)?;
            }
            w.write_all(&[0]).await?;
            ack(&mut r).await.with_context(|| rel.clone())?;
        }
        while open_dirs.pop().is_some() {
            w.write_all(b"E\n").await?;
            ack(&mut r).await?;
        }
        w.shutdown().await.ok();
        p.report("");
        Ok(())
    }

    // ───────────── scp -f (download) ─────────────

    pub async fn download(&self, remote: &str, local_dir: &Path, p: &mut Progress<'_>) -> Result<()> {
        // Total size for the progress bar (GNU du; unknown elsewhere).
        if let Ok(out) = self.run_checked(&format!("du -sb -- {} 2>/dev/null", quote(remote))).await {
            p.total = out.split_whitespace().next().and_then(|s| s.parse().ok()).unwrap_or(0);
        }
        p.report("");
        let ch = (self.open)().await?;
        ch.exec(true, format!("scp -r -p -f -- {}", quote(remote))).await?;
        let (r, mut w) = tokio::io::split(ch.into_stream());
        let mut r = BufReader::new(r);
        let mut dir = local_dir.to_path_buf();
        let mut depth = 0usize;
        let mut mtime: Option<u32> = None;
        let mut buf = vec![0u8; 64 * 1024];
        w.write_all(&[0]).await?;
        loop {
            p.check()?;
            let mut line = Vec::new();
            if r.read_until(b'\n', &mut line).await? == 0 {
                break;
            }
            let text = String::from_utf8_lossy(&line[1..]).trim_end_matches('\n').to_string();
            match line[0] {
                b'\x01' | b'\x02' => bail!("scp: {text}"),
                b'T' => {
                    mtime = String::from_utf8_lossy(&line[1..]).split_whitespace().next().and_then(|s| s.parse().ok());
                }
                b'D' => {
                    let name = text.splitn(3, ' ').nth(2).ok_or_else(|| anyhow!("bad scp line D{text}"))?;
                    dir.push(local_name(name));
                    depth += 1;
                    tokio::fs::create_dir_all(&dir).await.with_context(|| dir.display().to_string())?;
                    mtime = None;
                }
                b'E' => {
                    if depth == 0 {
                        bail!("scp protocol: unbalanced E");
                    }
                    dir.pop();
                    depth -= 1;
                }
                b'C' => {
                    let mut it = text.splitn(3, ' ');
                    let _mode = it.next();
                    let size: u64 = it.next().and_then(|s| s.parse().ok()).ok_or_else(|| anyhow!("bad scp line C{text}"))?;
                    let name = it.next().ok_or_else(|| anyhow!("bad scp line C{text}"))?;
                    let path = dir.join(local_name(name));
                    let shown = path.strip_prefix(local_dir).unwrap_or(&path).display().to_string();
                    w.write_all(&[0]).await?;
                    let mut f = tokio::fs::File::create(&path).await.with_context(|| path.display().to_string())?;
                    let mut left = size;
                    let res: Result<()> = async {
                        while left > 0 {
                            let n = r.read(&mut buf[..(left.min(64 * 1024) as usize)]).await?;
                            if n == 0 {
                                bail!("connection closed during transfer");
                            }
                            f.write_all(&buf[..n]).await?;
                            left -= n as u64;
                            p.add(n as u64, &shown)?;
                        }
                        f.flush().await?;
                        Ok(())
                    }
                    .await;
                    drop(f);
                    if let Err(e) = res {
                        let _ = tokio::fs::remove_file(&path).await;
                        return Err(e);
                    }
                    ack(&mut r).await?;
                    set_local_mtime(&path, mtime.take());
                }
                c => bail!("scp protocol: unexpected byte {c:#x}"),
            }
            w.write_all(&[0]).await?;
        }
        p.report("");
        Ok(())
    }
}

fn local_name(name: &str) -> String {
    crate::files::local_name(name)
}

async fn ack<R: tokio::io::AsyncBufRead + Unpin>(r: &mut R) -> Result<()> {
    let mut b = [0u8; 1];
    r.read_exact(&mut b).await.context("scp: connection closed")?;
    match b[0] {
        0 => Ok(()),
        1 | 2 => {
            let mut msg = Vec::new();
            r.read_until(b'\n', &mut msg).await?;
            bail!("scp: {}", String::from_utf8_lossy(&msg).trim())
        }
        c => bail!("scp protocol: unexpected byte {c:#x}"),
    }
}

/// Parse one `ls -lan` line (with or without `--time-style=+%s`).
fn parse_ls(line: &str) -> Option<RemoteEntry> {
    let mut rest = line;
    let mut tok = || -> Option<&str> {
        let t = rest.trim_start_matches(' ');
        let end = t.find(' ').unwrap_or(t.len());
        let (a, b) = t.split_at(end);
        rest = b;
        (!a.is_empty()).then_some(a)
    };
    let mode = tok()?;
    if mode.len() < 10 || mode == "total" {
        return None;
    }
    let _links = tok()?;
    let _uid = tok()?;
    let _gid = tok()?;
    let mut size_tok = tok()?;
    if size_tok.ends_with(',') {
        size_tok = tok()?; // device: "major, minor"
    }
    let t1 = tok()?;
    let mtime = if t1.len() >= 9 && t1.bytes().all(|c| c.is_ascii_digit()) {
        t1.parse().ok()
    } else {
        tok()?;
        tok()?;
        None
    };
    let name_part = rest.strip_prefix(' ')?;
    let kind = match mode.as_bytes()[0] {
        b'd' => EntryKind::Dir,
        b'-' => EntryKind::File,
        b'l' => EntryKind::Link,
        _ => EntryKind::Other,
    };
    let name = if kind == EntryKind::Link { name_part.split(" -> ").next().unwrap_or(name_part) } else { name_part };
    if name == "." || name == ".." {
        return None;
    }
    Some(RemoteEntry { name: name.into(), kind, link_dir: false, size: size_tok.parse().unwrap_or(0), mtime, perms: perms_from(mode) })
}

fn perms_from(mode: &str) -> u32 {
    let b = mode.as_bytes();
    let mut p = 0;
    for (i, bit) in [(1, 0o400), (2, 0o200), (3, 0o100), (4, 0o040), (5, 0o020), (6, 0o010), (7, 0o004), (8, 0o002), (9, 0o001)] {
        if matches!(b[i], b'r' | b'w' | b'x' | b's' | b't') {
            p |= bit;
        }
    }
    if matches!(b[3], b's' | b'S') {
        p |= 0o4000;
    }
    if matches!(b[6], b's' | b'S') {
        p |= 0o2000;
    }
    if matches!(b[9], b't' | b'T') {
        p |= 0o1000;
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ls_epoch() {
        let e = parse_ls("-rw-r--r-- 1 1000 1000 1234 1700000000 my file.txt").unwrap();
        assert_eq!(e.name, "my file.txt");
        assert_eq!(e.size, 1234);
        assert_eq!(e.mtime, Some(1700000000));
        assert_eq!(e.perms, 0o644);
        let l = parse_ls("lrwxrwxrwx 1 0 0 7 1700000000 bin -> usr/bin").unwrap();
        assert_eq!((l.name.as_str(), l.kind), ("bin", EntryKind::Link));
        assert!(parse_ls("total 12").is_none());
        assert!(parse_ls("drwxr-xr-x 2 0 0 4096 1700000000 .").is_none());
    }
    #[test]
    fn ls_plain() {
        let e = parse_ls("drwxrwxrwt  9 0 0  4096 Nov 25 10:01 tmp").unwrap();
        assert_eq!((e.name.as_str(), e.kind, e.mtime, e.perms), ("tmp", EntryKind::Dir, None, 0o1777));
        let d = parse_ls("crw-rw-rw- 1 0 0 1, 3 Nov 25 10:01 null").unwrap();
        assert_eq!(d.kind, EntryKind::Other);
    }
    #[test]
    fn quoting() {
        assert_eq!(quote("it's"), r"'it'\''s'");
    }
}
