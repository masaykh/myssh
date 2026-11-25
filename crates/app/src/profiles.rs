//! Saved connection profiles: `%APPDATA%\myssh\profiles.toml`.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    #[default]
    Direct,
    Iap,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Profile {
    pub name: String,
    pub kind: Kind,
    // Direct
    pub host: String,
    pub port: u16,
    // IAP
    pub project: String,
    pub zone: String,
    pub instance: String,
    /// gcloud account; empty = gcloud's active account.
    pub account: String,
    // Auth
    /// Empty + IAP + key = take the username from OS Login.
    pub user: String,
    /// Private key (.pem / OpenSSH / .ppk); empty = password / keyboard-interactive only.
    pub key_path: String,
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            name: String::new(),
            kind: Kind::Direct,
            host: String::new(),
            port: 22,
            project: String::new(),
            zone: String::new(),
            instance: String::new(),
            account: String::new(),
            user: String::new(),
            key_path: String::new(),
        }
    }
}

impl Profile {
    pub fn transport(&self) -> session::Transport {
        match self.kind {
            Kind::Direct => session::Transport::Direct { host: self.host.trim().into(), port: self.port },
            Kind::Iap => session::Transport::Iap {
                project: self.project.trim().into(),
                zone: self.zone.trim().into(),
                instance: self.instance.trim().into(),
                port: self.port,
                account: Some(self.account.trim().to_string()).filter(|a| !a.is_empty()),
            },
        }
    }

    pub fn summary(&self) -> String {
        let user = if self.user.is_empty() { String::new() } else { format!("{}@", self.user) };
        match self.kind {
            Kind::Direct => format!("{user}{}:{}", self.host, self.port),
            Kind::Iap => format!("{user}{} (IAP {}/{})", self.instance, self.project, self.zone),
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.name.trim().is_empty() {
            return Err("name is required".into());
        }
        match self.kind {
            Kind::Direct if self.host.trim().is_empty() => Err("host is required".into()),
            Kind::Iap if self.project.trim().is_empty() || self.zone.trim().is_empty() || self.instance.trim().is_empty() => {
                Err("project, zone and instance are required".into())
            }
            Kind::Iap if self.user.trim().is_empty() && self.key_path.trim().is_empty() => {
                Err("set a username, or a key so the username can come from OS Login".into())
            }
            _ => Ok(()),
        }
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
    match std::fs::read_to_string(&path) {
        Ok(text) => match toml::from_str::<File>(&text) {
            Ok(f) => f.profiles,
            Err(e) => {
                tracing::error!("cannot parse {}: {e}", path.display());
                Vec::new()
            }
        },
        Err(_) => Vec::new(),
    }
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
}

impl Default for Settings {
    fn default() -> Self {
        let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).map(PathBuf::from).unwrap_or_default();
        Self { download_dir: home.join("Downloads"), show_hidden: false }
    }
}

impl Settings {
    pub fn load() -> Self {
        std::fs::read_to_string(data_dir().join("settings.toml"))
            .ok()
            .and_then(|t| toml::from_str(&t).ok())
            .unwrap_or_default()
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
