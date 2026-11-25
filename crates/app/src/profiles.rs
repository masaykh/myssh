//! Saved connection profiles: `%APPDATA%\myssh\profiles.toml`; app settings: `settings.toml`.

use serde::{Deserialize, Serialize};
use session::{Forward, Mux};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    #[default]
    Direct,
    Iap,
    /// IAP TCP tunnel to any port, no SSH (`gcloud compute start-iap-tunnel`).
    Tunnel,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Profile {
    /// Stable identifier (vault entries are keyed by it, so renaming keeps saved passwords).
    pub id: String,
    pub name: String,
    /// Sidebar folder; empty = top level.
    pub group: String,
    pub kind: Kind,
    // Direct
    pub host: String,
    /// SSH port, or the instance port for tunnels.
    pub port: u16,
    // IAP
    pub project: String,
    pub zone: String,
    pub instance: String,
    /// gcloud account; empty = gcloud's active account.
    pub account: String,
    // Tunnel
    pub local_port: u16,
    // Auth
    /// Empty + IAP + key = take the username from OS Login.
    pub user: String,
    /// Private key (.pem / OpenSSH / .ppk); empty = password / keyboard-interactive only.
    pub key_path: String,
    /// Try keys from Pageant / the Windows OpenSSH agent.
    pub use_agent: bool,
    /// Run tmux / screen instead of a plain shell: each tab is one multiplexer session.
    pub mux: Mux,
    /// Session name for the first tab (more tabs get name-2, name-3, …). Empty = "main".
    pub mux_session: String,
    #[serde(rename = "forward")]
    pub forwards: Vec<Forward>,
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            group: String::new(),
            kind: Kind::Direct,
            host: String::new(),
            port: 22,
            project: String::new(),
            zone: String::new(),
            instance: String::new(),
            account: String::new(),
            local_port: 0,
            user: String::new(),
            key_path: String::new(),
            use_agent: true,
            mux: Mux::None,
            mux_session: String::new(),
            forwards: Vec::new(),
        }
    }
}

pub fn new_id() -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos());
    format!("{:016x}", h.finish())
}

impl Profile {
    /// Multiplexer session the first tab attaches to.
    pub fn mux_name(&self) -> String {
        let n = self.mux_session.trim();
        if n.is_empty() { "main".into() } else { n.into() }
    }

    fn account(&self) -> Option<String> {
        Some(self.account.trim().to_string()).filter(|a| !a.is_empty())
    }

    pub fn transport(&self) -> session::Transport {
        match self.kind {
            Kind::Direct => session::Transport::Direct { host: self.host.trim().into(), port: self.port },
            Kind::Iap | Kind::Tunnel => session::Transport::Iap {
                project: self.project.trim().into(),
                zone: self.zone.trim().into(),
                instance: self.instance.trim().into(),
                port: self.port,
                account: self.account(),
            },
        }
    }

    pub fn tunnel(&self) -> session::TunnelSpec {
        session::TunnelSpec {
            project: self.project.trim().into(),
            zone: self.zone.trim().into(),
            instance: self.instance.trim().into(),
            port: self.port,
            account: self.account(),
            listen: format!("127.0.0.1:{}", self.local_port),
        }
    }

    pub fn summary(&self) -> String {
        let user = if self.user.is_empty() { String::new() } else { format!("{}@", self.user) };
        match self.kind {
            Kind::Direct => format!("{user}{}:{}", self.host, self.port),
            Kind::Iap => format!("{user}{} (IAP {}/{})", self.instance, self.project, self.zone),
            Kind::Tunnel => format!("localhost:{} ➡ {}:{} (IAP {}/{})", self.local_port, self.instance, self.port, self.project, self.zone),
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.name.trim().is_empty() {
            return Err("name is required".into());
        }
        let iap_missing = self.project.trim().is_empty() || self.zone.trim().is_empty() || self.instance.trim().is_empty();
        match self.kind {
            Kind::Direct if self.host.trim().is_empty() => return Err("host is required".into()),
            Kind::Iap | Kind::Tunnel if iap_missing => return Err("project, zone and instance are required".into()),
            Kind::Iap if self.user.trim().is_empty() && self.key_path.trim().is_empty() => {
                return Err("set a username, or a key so the username can come from OS Login".into())
            }
            Kind::Tunnel if self.local_port == 0 => return Err("local port is required".into()),
            _ => {}
        }
        if self.kind != Kind::Tunnel {
            for f in &self.forwards {
                f.validate()?;
            }
        }
        Ok(())
    }
}

#[derive(Default, Serialize, Deserialize)]
struct File {
    #[serde(default, rename = "profile")]
    profiles: Vec<Profile>,
}

pub fn data_dir() -> PathBuf {
    #[cfg(windows)]
    let base = std::env::var_os("APPDATA").map(PathBuf::from);
    #[cfg(not(windows))]
    let base = std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config"));
    base.unwrap_or_else(|| PathBuf::from(".")).join("myssh")
}

pub fn load() -> Vec<Profile> {
    let path = data_dir().join("profiles.toml");
    let mut profiles = match std::fs::read_to_string(&path) {
        Ok(text) => match toml::from_str::<File>(&text) {
            Ok(f) => f.profiles,
            Err(e) => {
                tracing::error!("cannot parse {}: {e}", path.display());
                Vec::new()
            }
        },
        Err(_) => Vec::new(),
    };
    // Profiles from before ids existed.
    let mut changed = false;
    for p in &mut profiles {
        if p.id.is_empty() {
            p.id = new_id();
            changed = true;
        }
    }
    if changed {
        let _ = save(&profiles);
    }
    profiles
}

pub fn save(profiles: &[Profile]) -> std::io::Result<()> {
    let dir = data_dir();
    std::fs::create_dir_all(&dir)?;
    let text = toml::to_string_pretty(&File { profiles: profiles.to_vec() }).map_err(std::io::Error::other)?;
    let tmp = dir.join("profiles.toml.tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(tmp, dir.join("profiles.toml"))
}

/// App-wide preferences: `%APPDATA%\myssh\settings.toml`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Where downloads go.
    pub download_dir: PathBuf,
    pub show_hidden: bool,
    pub font_size: f32,
    /// Terminal color scheme name (see term::SCHEMES).
    pub scheme: String,
    /// "system", "dark" or "light".
    pub theme: String,
    /// Reconnect automatically when a connection drops.
    pub auto_reconnect: bool,
    /// Session list expanded (Ctrl+Shift+B toggles).
    pub sidebar_open: bool,
}

impl Default for Settings {
    fn default() -> Self {
        let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).map(PathBuf::from).unwrap_or_default();
        Self {
            download_dir: home.join("Downloads"),
            show_hidden: false,
            font_size: 14.0,
            scheme: "Campbell".into(),
            theme: "system".into(),
            auto_reconnect: true,
            sidebar_open: true,
        }
    }
}

impl Settings {
    pub fn load() -> Self {
        std::fs::read_to_string(data_dir().join("settings.toml")).ok().and_then(|t| toml::from_str(&t).ok()).unwrap_or_default()
    }

    pub fn save(&self) {
        let dir = data_dir();
        let _ = std::fs::create_dir_all(&dir);
        if let Ok(text) = toml::to_string_pretty(self) {
            let tmp = dir.join("settings.toml.tmp");
            if std::fs::write(&tmp, text).is_ok() {
                let _ = std::fs::rename(tmp, dir.join("settings.toml"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn roundtrip_with_forwards() {
        let mut p = Profile { name: "x".into(), host: "h".into(), id: new_id(), ..Default::default() };
        p.forwards.push(Forward { kind: session::ForwardKind::Dynamic, bind_port: 1080, ..Default::default() });
        let text = toml::to_string_pretty(&File { profiles: vec![p.clone()] }).unwrap();
        let back: File = toml::from_str(&text).unwrap();
        assert_eq!(back.profiles[0].forwards, p.forwards);
        assert_eq!(back.profiles[0].id, p.id);
        // Old files without the new fields still load with defaults.
        let old: File = toml::from_str("[[profile]]\nname = \"a\"\nkind = \"iap\"\n").unwrap();
        assert!(old.profiles[0].use_agent && old.profiles[0].forwards.is_empty());
    }
}
