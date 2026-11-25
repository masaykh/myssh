//! Remote file access over the session's SSH connection: SFTP (preferred) or SCP + shell
//! commands (fallback for servers without the sftp subsystem).
//!
//! The UI sends [`FileReq`]s and receives [`FileEvent`]s. Directory operations run in a
//! per-connection actor; transfers run one at a time in a queue so a large copy never blocks browsing.

use crate::{scp, Emitter, Event};
use anyhow::{anyhow, bail, Context, Result};
use russh::client;
use russh::ChannelMsg;
use russh_sftp::client::SftpSession;
use russh_sftp::protocol::{FileAttributes, OpenFlags};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    Dir,
    File,
    /// Symlink; `RemoteEntry::link_dir` says whether it points at a directory.
    Link,
    Other,
}

#[derive(Debug, Clone)]
pub struct RemoteEntry {
    pub name: String,
    pub kind: EntryKind,
    pub link_dir: bool,
    pub size: u64,
    /// Unix seconds.
    pub mtime: Option<u32>,
    /// Permission bits (07777), 0 if unknown.
    pub perms: u32,
}

impl RemoteEntry {
    pub fn is_dir_like(&self) -> bool {
        self.kind == EntryKind::Dir || (self.kind == EntryKind::Link && self.link_dir)
    }
}

#[derive(Debug, Clone)]
pub enum Job {
    /// Copy a local file or directory (recursively) into `remote_dir`.
    Upload { local: PathBuf, remote_dir: String },
    /// Copy a remote file or directory (recursively) into `local_dir`.
    Download { remote: String, local_dir: PathBuf },
}

/// UI → file actor.
#[derive(Debug)]
pub enum FileReq {
    /// List a directory. Empty path = home directory.
    List { path: String },
    Mkdir { path: String },
    Rename { from: String, to: String },
    /// Delete files/directories (directories recursively).
    Delete { paths: Vec<String> },
    Chmod { path: String, mode: u32 },
    Transfer { id: u64, job: Job, cancel: Arc<AtomicBool> },
}

/// File actor → UI.
#[derive(Debug)]
pub enum FileEvent {
    /// Backend is up; `backend` is "SFTP" or "SCP".
    Ready { backend: &'static str },
    /// Could not start any backend.
    Unavailable { error: String },
    Listing { path: String, entries: Vec<RemoteEntry> },
    /// A directory operation finished; the UI should refresh.
    Changed { message: String },
    Error { op: String, error: String },
    Progress { id: u64, done: u64, total: u64, file: String },
    Finished { id: u64, error: Option<String> },
}

pub fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else if dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

pub fn parent(path: &str) -> String {
    let t = path.trim_end_matches('/');
    match t.rfind('/') {
        Some(0) | None => "/".into(),
        Some(i) => t[..i].into(),
    }
}

pub fn basename(path: &str) -> &str {
    let t = path.trim_end_matches('/');
    t.rsplit('/').next().unwrap_or(t)
}

/// Windows refuses some characters that are legal in Unix file names.
pub(crate) fn local_name(name: &str) -> String {
    let mut s: String = name
        .chars()
        .map(|c| if cfg!(windows) && (matches!(c, '<' | '>' | ':' | '"' | '\\' | '|' | '?' | '*') || (c as u32) < 32) { '_' } else { c })
        .collect();
    if cfg!(windows) && (s.ends_with('.') || s.ends_with(' ')) {
        s.pop();
        s.push('_');
    }
    s
}

pub(crate) enum Backend {
    Sftp(Arc<SftpSession>),
    Scp(Arc<scp::Scp>),
}

/// Open SFTP; fall back to SCP + shell when the subsystem is missing.
async fn open_backend<H: client::Handler + 'static>(handle: &Arc<client::Handle<H>>) -> Result<Backend> {
    let sftp = if std::env::var_os("MYSSH_FORCE_SCP").is_some() { Err(anyhow!("disabled by MYSSH_FORCE_SCP")) } else { open_sftp(handle).await };
    let sftp_err = match sftp {
        Ok(s) => return Ok(Backend::Sftp(Arc::new(s))),
        Err(e) => e,
    };
    tracing::warn!("sftp unavailable ({sftp_err:#}); trying scp");
    let scp = scp::Scp::new(handle.clone()).await.with_context(|| format!("SFTP: {sftp_err:#}; SCP fallback"))?;
    Ok(Backend::Scp(Arc::new(scp)))
}

async fn open_sftp<H: client::Handler>(handle: &client::Handle<H>) -> Result<SftpSession> {
    let mut ch = handle.channel_open_session().await?;
    ch.request_subsystem(true, "sftp").await?;
    loop {
        match tokio::time::timeout(Duration::from_secs(15), ch.wait()).await.map_err(|_| anyhow!("timeout"))? {
            Some(ChannelMsg::Success) => break,
            Some(ChannelMsg::Failure) => bail!("server refused the sftp subsystem"),
            Some(ChannelMsg::Close | ChannelMsg::Eof) | None => bail!("channel closed"),
            Some(_) => {}
        }
    }
    let s = SftpSession::new(ch.into_stream()).await.map_err(|e| anyhow!("sftp init: {e}"))?;
    s.set_timeout(60);
    Ok(s)
}

/// Runs until the request channel closes (tab closed / session ended).
pub(crate) async fn actor<H: client::Handler + 'static>(handle: Arc<client::Handle<H>>, mut rx: mpsc::UnboundedReceiver<FileReq>, ev: Emitter) {
    let send = |e: FileEvent| ev.send(Event::Files(e));
    let backend = match open_backend(&handle).await {
        Ok(b) => Arc::new(b),
        Err(e) => {
            send(FileEvent::Unavailable { error: format!("{e:#}") });
            // Keep draining so the sender never errors; answer transfers with failure.
            while let Some(r) = rx.recv().await {
                if let FileReq::Transfer { id, .. } = r {
                    send(FileEvent::Finished { id, error: Some("file transfer unavailable".into()) });
                }
            }
            return;
        }
    };
    send(FileEvent::Ready { backend: if matches!(*backend, Backend::Sftp(_)) { "SFTP" } else { "SCP" } });

    let (qtx, mut qrx) = mpsc::unbounded_channel::<(u64, Job, Arc<AtomicBool>)>();
    {
        let backend = backend.clone();
        let ev = ev.clone();
        tokio::spawn(async move {
            while let Some((id, job, cancel)) = qrx.recv().await {
                let error = if cancel.load(Ordering::Relaxed) {
                    Some("cancelled".to_string())
                } else {
                    let mut p = Progress { id, done: 0, total: 0, last: Instant::now(), ev: &ev, cancel: &cancel };
                    run_job(&backend, &job, &mut p).await.err().map(|e| format!("{e:#}"))
                };
                ev.send(Event::Files(FileEvent::Finished { id, error }));
            }
        });
    }

    while let Some(req) = rx.recv().await {
        let res = match req {
            FileReq::Transfer { id, job, cancel } => {
                let _ = qtx.send((id, job, cancel));
                continue;
            }
            FileReq::List { path } => match list(&backend, &path).await {
                Ok((path, entries)) => {
                    send(FileEvent::Listing { path, entries });
                    continue;
                }
                Err(e) => Err(("list", e)),
            },
            FileReq::Mkdir { path } => mkdir(&backend, &path).await.map(|_| format!("created {path}")).map_err(|e| ("mkdir", e)),
            FileReq::Rename { from, to } => rename(&backend, &from, &to).await.map(|_| format!("renamed to {to}")).map_err(|e| ("rename", e)),
            FileReq::Delete { paths } => {
                let mut r = Ok(format!("deleted {} item(s)", paths.len()));
                for p in &paths {
                    if let Err(e) = delete(&backend, p).await {
                        r = Err(("delete", e.context(p.clone())));
                        break;
                    }
                }
                r
            }
            FileReq::Chmod { path, mode } => chmod(&backend, &path, mode).await.map(|_| format!("chmod {mode:o} {path}")).map_err(|e| ("chmod", e)),
        };
        match res {
            Ok(message) => send(FileEvent::Changed { message }),
            Err((op, e)) => send(FileEvent::Error { op: op.into(), error: format!("{e:#}") }),
        }
    }
}

fn sftp_err(e: russh_sftp::client::error::Error) -> anyhow::Error {
    anyhow!("{e}")
}

fn entry_from_attrs(name: String, a: &FileAttributes) -> RemoteEntry {
    let kind = if a.is_symlink() {
        EntryKind::Link
    } else if a.is_dir() {
        EntryKind::Dir
    } else if a.is_regular() {
        EntryKind::File
    } else {
        EntryKind::Other
    };
    RemoteEntry { name, kind, link_dir: false, size: a.size.unwrap_or(0), mtime: a.mtime, perms: a.permissions.unwrap_or(0) & 0o7777 }
}

async fn list(b: &Backend, path: &str) -> Result<(String, Vec<RemoteEntry>)> {
    match b {
        Backend::Sftp(s) => {
            let p = if path.is_empty() || path == "~" { "." } else { path };
            let p = match p.strip_prefix("~/") {
                Some(rest) => format!("./{rest}"),
                None => p.to_string(),
            };
            let canon = s.canonicalize(p).await.map_err(sftp_err)?;
            let mut out = Vec::new();
            for e in s.read_dir(canon.clone()).await.map_err(sftp_err)? {
                let mut r = entry_from_attrs(e.file_name(), &e.metadata());
                if r.kind == EntryKind::Link {
                    if let Ok(t) = s.metadata(e.path()).await {
                        r.link_dir = t.is_dir();
                        if !r.link_dir {
                            r.size = t.size.unwrap_or(0);
                        }
                    }
                }
                out.push(r);
            }
            Ok((canon, out))
        }
        Backend::Scp(s) => s.list(path).await,
    }
}

async fn mkdir(b: &Backend, path: &str) -> Result<()> {
    match b {
        Backend::Sftp(s) => s.create_dir(path).await.map_err(sftp_err),
        Backend::Scp(s) => s.run_checked(&format!("mkdir -- {}", scp::quote(path))).await.map(|_| ()),
    }
}

async fn rename(b: &Backend, from: &str, to: &str) -> Result<()> {
    match b {
        Backend::Sftp(s) => {
            // posix-rename overwrites (like mv); plain SFTP rename refuses existing targets.
            match s.posix_rename(from, to).await {
                Ok(true) => Ok(()),
                _ => s.rename(from, to).await.map_err(sftp_err),
            }
        }
        Backend::Scp(s) => s.run_checked(&format!("mv -- {} {}", scp::quote(from), scp::quote(to))).await.map(|_| ()),
    }
}

async fn chmod(b: &Backend, path: &str, mode: u32) -> Result<()> {
    match b {
        Backend::Sftp(s) => {
            let mut a = FileAttributes::empty();
            a.permissions = Some(mode & 0o7777);
            s.set_metadata(path, a).await.map_err(sftp_err)
        }
        Backend::Scp(s) => s.run_checked(&format!("chmod {:o} -- {}", mode & 0o7777, scp::quote(path))).await.map(|_| ()),
    }
}

async fn delete(b: &Backend, path: &str) -> Result<()> {
    if path.trim_end_matches('/').is_empty() {
        bail!("refusing to delete /");
    }
    match b {
        Backend::Sftp(s) => {
            let a = s.symlink_metadata(path).await.map_err(sftp_err)?;
            if a.is_dir() {
                // Iterative depth-first: collect, then delete children before parents.
                let mut stack = vec![path.to_string()];
                let mut dirs = Vec::new();
                while let Some(d) = stack.pop() {
                    for e in s.read_dir(d.clone()).await.map_err(sftp_err)? {
                        let a = e.metadata();
                        if a.is_dir() && !a.is_symlink() {
                            stack.push(e.path());
                        } else {
                            s.remove_file(e.path()).await.map_err(sftp_err).with_context(|| e.path())?;
                        }
                    }
                    dirs.push(d);
                }
                for d in dirs.into_iter().rev() {
                    s.remove_dir(d.clone()).await.map_err(sftp_err).with_context(|| d)?;
                }
                Ok(())
            } else {
                s.remove_file(path).await.map_err(sftp_err)
            }
        }
        Backend::Scp(s) => s.run_checked(&format!("rm -rf -- {}", scp::quote(path))).await.map(|_| ()),
    }
}

// ───────────────────────────── transfers ─────────────────────────────

pub(crate) struct Progress<'a> {
    id: u64,
    pub done: u64,
    pub total: u64,
    last: Instant,
    ev: &'a Emitter,
    cancel: &'a AtomicBool,
}

impl Progress<'_> {
    pub fn add(&mut self, n: u64, file: &str) -> Result<()> {
        self.done += n;
        if self.last.elapsed() >= Duration::from_millis(150) {
            self.last = Instant::now();
            self.report(file);
        }
        self.check()
    }
    pub fn report(&self, file: &str) {
        self.ev.send(Event::Files(FileEvent::Progress { id: self.id, done: self.done, total: self.total, file: file.into() }));
    }
    pub fn check(&self) -> Result<()> {
        if self.cancel.load(Ordering::Relaxed) {
            bail!("cancelled");
        }
        Ok(())
    }
}

const BUF: usize = 256 * 1024;

async fn run_job(b: &Backend, job: &Job, p: &mut Progress<'_>) -> Result<()> {
    match (b, job) {
        (Backend::Sftp(s), Job::Upload { local, remote_dir }) => sftp_upload(s, local, remote_dir, p).await,
        (Backend::Sftp(s), Job::Download { remote, local_dir }) => sftp_download(s, remote, local_dir, p).await,
        (Backend::Scp(s), Job::Upload { local, remote_dir }) => s.upload(local, remote_dir, p).await,
        (Backend::Scp(s), Job::Download { remote, local_dir }) => s.download(remote, local_dir, p).await,
    }
}

/// Local tree under `root`: (relative unix path, is_dir, size, mtime).
pub(crate) fn walk_local(root: &Path) -> Result<Vec<(String, bool, u64, Option<SystemTime>)>> {
    let md = std::fs::metadata(root).with_context(|| root.display().to_string())?;
    let name = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "upload".into());
    let mut out = vec![(name.clone(), md.is_dir(), if md.is_dir() { 0 } else { md.len() }, md.modified().ok())];
    if md.is_dir() {
        let mut stack = vec![(root.to_path_buf(), name)];
        while let Some((dir, rel)) = stack.pop() {
            let mut items: Vec<_> = std::fs::read_dir(&dir).with_context(|| dir.display().to_string())?.flatten().collect();
            items.sort_by_key(|e| e.file_name());
            for e in items {
                let Ok(md) = e.metadata() else { continue };
                let r = format!("{rel}/{}", e.file_name().to_string_lossy());
                if md.is_dir() {
                    out.push((r.clone(), true, 0, md.modified().ok()));
                    stack.push((e.path(), r));
                } else if md.is_file() {
                    out.push((r, false, md.len(), md.modified().ok()));
                }
            }
        }
    }
    // Component-wise order = pre-order traversal: parents first, each directory's subtree contiguous
    // (SCP's D…E nesting relies on this).
    out.sort_by(|a, b| a.0.split('/').cmp(b.0.split('/')));
    Ok(out)
}

fn unix_secs(t: Option<SystemTime>) -> Option<u32> {
    t.and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs() as u32)
}

async fn sftp_upload(s: &SftpSession, local: &Path, remote_dir: &str, p: &mut Progress<'_>) -> Result<()> {
    let items = tokio::task::block_in_place(|| walk_local(local))?;
    p.total = items.iter().map(|i| i.2).sum();
    p.report("");
    let base = local.parent().unwrap_or(Path::new(""));
    for (rel, is_dir, _, mtime) in items {
        p.check()?;
        let rpath = join(remote_dir, &rel);
        if is_dir {
            match s.metadata(rpath.clone()).await {
                Ok(a) if a.is_dir() => {}
                _ => s.create_dir(rpath.clone()).await.map_err(sftp_err).with_context(|| format!("mkdir {rpath}"))?,
            }
            continue;
        }
        let lpath = base.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
        let mut src = tokio::fs::File::open(&lpath).await.with_context(|| lpath.display().to_string())?;
        let mut dst = s
            .open_with_flags(rpath.clone(), OpenFlags::CREATE | OpenFlags::TRUNCATE | OpenFlags::WRITE)
            .await
            .map_err(sftp_err)
            .with_context(|| format!("create {rpath}"))?;
        let mut buf = vec![0u8; BUF];
        loop {
            let n = src.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            dst.write_all(&buf[..n]).await.with_context(|| format!("write {rpath}"))?;
            p.add(n as u64, &rel)?;
        }
        dst.shutdown().await.with_context(|| format!("close {rpath}"))?;
        drop(dst);
        if let Some(t) = unix_secs(mtime) {
            let mut a = FileAttributes::empty();
            a.atime = Some(t);
            a.mtime = Some(t);
            let _ = s.set_metadata(rpath, a).await;
        }
    }
    p.report("");
    Ok(())
}

async fn sftp_download(s: &SftpSession, remote: &str, local_dir: &Path, p: &mut Progress<'_>) -> Result<()> {
    let top = s.metadata(remote).await.map_err(sftp_err).with_context(|| remote.to_string())?;
    // (remote path, local relative path, is_dir, size, mtime)
    let mut items = vec![(remote.to_string(), local_name(basename(remote)), top.is_dir(), top.size.unwrap_or(0), top.mtime)];
    if top.is_dir() {
        let mut stack = vec![(remote.to_string(), items[0].1.clone())];
        while let Some((dir, rel)) = stack.pop() {
            p.check()?;
            let mut entries: Vec<_> = s.read_dir(dir.clone()).await.map_err(sftp_err).with_context(|| dir.clone())?.collect();
            entries.sort_by_key(|e| e.file_name());
            for e in entries {
                let a = e.metadata();
                let r = format!("{rel}/{}", local_name(&e.file_name()));
                // Skip symlinked directories (loops); follow symlinked files.
                let a = if a.is_symlink() {
                    match s.metadata(e.path()).await {
                        Ok(t) if t.is_dir() => continue,
                        Ok(t) => t,
                        Err(_) => continue,
                    }
                } else {
                    a
                };
                if a.is_dir() {
                    items.push((e.path(), r.clone(), true, 0, a.mtime));
                    stack.push((e.path(), r));
                } else if a.is_regular() {
                    items.push((e.path(), r, false, a.size.unwrap_or(0), a.mtime));
                }
            }
        }
    }
    p.total = items.iter().filter(|i| !i.2).map(|i| i.3).sum();
    p.report("");
    for (rpath, rel, is_dir, _, mtime) in items {
        p.check()?;
        let lpath = local_dir.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
        if is_dir {
            tokio::fs::create_dir_all(&lpath).await.with_context(|| lpath.display().to_string())?;
            continue;
        }
        let mut src = s.open(rpath.clone()).await.map_err(sftp_err).with_context(|| format!("open {rpath}"))?;
        let mut dst = tokio::fs::File::create(&lpath).await.with_context(|| lpath.display().to_string())?;
        let mut buf = vec![0u8; BUF];
        let res: Result<()> = async {
            loop {
                let n = src.read(&mut buf).await.with_context(|| format!("read {rpath}"))?;
                if n == 0 {
                    break;
                }
                dst.write_all(&buf[..n]).await?;
                p.add(n as u64, &rel)?;
            }
            dst.flush().await?;
            Ok(())
        }
        .await;
        drop(dst);
        if let Err(e) = res {
            // Don't leave a truncated file behind that looks complete.
            let _ = tokio::fs::remove_file(&lpath).await;
            return Err(e);
        }
        set_local_mtime(&lpath, mtime);
    }
    p.report("");
    Ok(())
}

pub(crate) fn set_local_mtime(path: &Path, mtime: Option<u32>) {
    if let Some(t) = mtime {
        if let Ok(f) = std::fs::OpenOptions::new().write(true).open(path) {
            let _ = f.set_modified(UNIX_EPOCH + Duration::from_secs(t as u64));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn paths() {
        assert_eq!(join("/home/a", "b"), "/home/a/b");
        assert_eq!(join("/", "b"), "/b");
        assert_eq!(parent("/home/a/"), "/home");
        assert_eq!(parent("/home"), "/");
        assert_eq!(parent("/"), "/");
        assert_eq!(basename("/x/y.txt"), "y.txt");
        assert_eq!(basename("/x/dir/"), "dir");
    }
    #[cfg(windows)]
    #[test]
    fn names() {
        assert_eq!(local_name("a:b?.txt"), "a_b_.txt");
        assert_eq!(local_name("dots."), "dots_");
    }
}
