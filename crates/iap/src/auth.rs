//! Google access-token provider that reuses the gcloud SDK's stored credentials
//! without starting Python.
//!
//! Chain:
//!  1. `%APPDATA%\gcloud\legacy_credentials\<account>\adc.json` (refresh token) → oauth2 token endpoint
//!  2. `%APPDATA%\gcloud\application_default_credentials.json` (same format)
//!  3. last resort: `gcloud auth print-access-token` (spawns the SDK once)

use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

pub const DEFAULT_SDK_DIR: &str = r"C:\Program Files (x86)\Google\Cloud SDK\google-cloud-sdk";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";

/// Settings read from the active gcloud configuration.
#[derive(Debug, Default, Clone)]
pub struct GcloudConfig {
    pub account: Option<String>,
    pub project: Option<String>,
    pub zone: Option<String>,
}

pub fn gcloud_config_dir() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("CLOUDSDK_CONFIG") {
        return Some(PathBuf::from(p));
    }
    #[cfg(windows)]
    {
        std::env::var("APPDATA").ok().map(|a| PathBuf::from(a).join("gcloud"))
    }
    #[cfg(not(windows))]
    {
        std::env::var("HOME").ok().map(|h| PathBuf::from(h).join(".config/gcloud"))
    }
}

/// Parse `active_config` + `configurations/config_<name>` (INI).
pub fn read_gcloud_config() -> GcloudConfig {
    let mut cfg = GcloudConfig::default();
    let Some(dir) = gcloud_config_dir() else { return cfg };
    let name = std::fs::read_to_string(dir.join("active_config"))
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "default".into());
    let Ok(text) = std::fs::read_to_string(dir.join("configurations").join(format!("config_{name}"))) else {
        return cfg;
    };
    let mut section = String::new();
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].trim().to_string();
        } else if let Some((k, v)) = line.split_once('=') {
            let (k, v) = (k.trim(), v.trim().to_string());
            match (section.as_str(), k) {
                ("core", "account") => cfg.account = Some(v),
                ("core", "project") => cfg.project = Some(v),
                ("compute", "zone") => cfg.zone = Some(v),
                _ => {}
            }
        }
    }
    cfg
}

/// Accounts gcloud has credentials for.
pub fn list_accounts() -> Vec<String> {
    let Some(dir) = gcloud_config_dir() else { return vec![] };
    let mut v: Vec<String> = std::fs::read_dir(dir.join("legacy_credentials"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().join("adc.json").exists())
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    v.sort();
    v
}

#[derive(Deserialize)]
struct AuthorizedUser {
    client_id: String,
    client_secret: String,
    refresh_token: String,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    expires_in: Option<u64>,
}

#[derive(Debug, Clone)]
enum Source {
    RefreshFile(PathBuf),
    GcloudCli,
}

pub struct TokenProvider {
    source: Source,
    account: Option<String>,
    sdk_dir: PathBuf,
    http: reqwest::Client,
    cache: Mutex<Option<(String, Instant)>>,
}

impl TokenProvider {
    /// Build a provider for `account` (or the active gcloud account if `None`).
    pub fn new(account: Option<String>, sdk_dir: Option<PathBuf>) -> Result<Self> {
        let account = account.or_else(|| read_gcloud_config().account);
        let dir = gcloud_config_dir();
        let mut source = Source::GcloudCli;
        if let Some(dir) = &dir {
            let candidates = account
                .iter()
                .map(|a| dir.join("legacy_credentials").join(a).join("adc.json"))
                .chain(std::iter::once(dir.join("application_default_credentials.json")));
            for p in candidates {
                if is_authorized_user(&p) {
                    source = Source::RefreshFile(p);
                    break;
                }
            }
        }
        Ok(Self {
            source,
            account,
            sdk_dir: sdk_dir.unwrap_or_else(|| PathBuf::from(DEFAULT_SDK_DIR)),
            http: reqwest::Client::builder().timeout(Duration::from_secs(30)).build()?,
            cache: Mutex::new(None),
        })
    }

    pub fn account(&self) -> Option<&str> {
        self.account.as_deref()
    }

    pub fn source_description(&self) -> String {
        match &self.source {
            Source::RefreshFile(p) => format!("refresh token from {}", p.display()),
            Source::GcloudCli => format!("gcloud CLI in {}", self.sdk_dir.display()),
        }
    }

    /// Cached access token, refreshed 2 minutes before expiry.
    ///
    /// Order: in-memory cache → gcloud's own cached token (access_tokens.db) →
    /// refresh-token grant (with gcloud's RAPT token, for Workspace reauth policies) → gcloud CLI.
    pub async fn token(&self) -> Result<String> {
        const MARGIN: Duration = Duration::from_secs(120);
        let mut cache = self.cache.lock().await;
        if let Some((tok, exp)) = cache.as_ref() {
            if Instant::now() + MARGIN < *exp {
                return Ok(tok.clone());
            }
        }
        let stored = self.account.as_deref().and_then(gcloud_cached_token);
        let skip_cached = std::env::var_os("IAP_SKIP_GCLOUD_CACHE").is_some(); // debug: force refresh path
        if let Some(s) = &stored {
            if s.remaining > MARGIN && !skip_cached {
                tracing::debug!("using gcloud cached access token ({}s left)", s.remaining.as_secs());
                *cache = Some((s.access_token.clone(), Instant::now() + s.remaining));
                return Ok(s.access_token.clone());
            }
        }
        let rapt = stored.as_ref().and_then(|s| s.rapt_token.clone());
        let (tok, ttl) = match &self.source {
            Source::RefreshFile(p) => match self.refresh(p, rapt.as_deref()).await {
                Ok(r) => r,
                Err(e) => {
                    tracing::warn!("refresh-token flow failed ({e:#}); falling back to gcloud CLI");
                    self.from_cli().await.map_err(|cli| {
                        let reauth = format!("{e:#}").contains("rapt");
                        if reauth {
                            anyhow!(
                                "Google requires reauthentication for {}. Run `gcloud auth login {}` once, then retry.\n({cli:#})",
                                self.account.as_deref().unwrap_or("this account"),
                                self.account.as_deref().unwrap_or("")
                            )
                        } else {
                            cli
                        }
                    })?
                }
            },
            Source::GcloudCli => self.from_cli().await?,
        };
        *cache = Some((tok.clone(), Instant::now() + ttl));
        Ok(tok)
    }

    async fn refresh(&self, path: &Path, rapt: Option<&str>) -> Result<(String, Duration)> {
        let creds: AuthorizedUser = serde_json::from_slice(&std::fs::read(path)?)
            .with_context(|| format!("parsing {}", path.display()))?;
        let mut form = vec![
            ("grant_type", "refresh_token"),
            ("client_id", creds.client_id.as_str()),
            ("client_secret", creds.client_secret.as_str()),
            ("refresh_token", creds.refresh_token.as_str()),
        ];
        if let Some(r) = rapt {
            form.push(("rapt", r));
        }
        let resp = self.http.post(TOKEN_URL).form(&form).send().await?;
        let status = resp.status();
        if !status.is_success() {
            bail!("token endpoint returned {status}: {}", resp.text().await.unwrap_or_default());
        }
        let t: TokenResponse = resp.json().await?;
        Ok((t.access_token, Duration::from_secs(t.expires_in.unwrap_or(3600))))
    }

    async fn from_cli(&self) -> Result<(String, Duration)> {
        let exe = if cfg!(windows) { "gcloud.cmd" } else { "gcloud" };
        let path = self.sdk_dir.join("bin").join(exe);
        let mut cmd = tokio::process::Command::new(if path.exists() { path.as_os_str() } else { exe.as_ref() });
        cmd.args(["auth", "print-access-token"]);
        if let Some(a) = &self.account {
            cmd.arg(a);
        }
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let out = cmd.output().await.context("running gcloud auth print-access-token")?;
        if !out.status.success() {
            return Err(anyhow!("gcloud failed: {}", String::from_utf8_lossy(&out.stderr)));
        }
        let tok = String::from_utf8(out.stdout)?.trim().to_string();
        Ok((tok, Duration::from_secs(50 * 60)))
    }
}

struct StoredToken {
    access_token: String,
    remaining: Duration,
    rapt_token: Option<String>,
}

/// Read gcloud's token cache (`access_tokens.db`) read-only. Never writes to gcloud's files.
fn gcloud_cached_token(account: &str) -> Option<StoredToken> {
    let path = gcloud_config_dir()?.join("access_tokens.db");
    let mut row = crate::sqlite::query_row(
        &path,
        "SELECT access_token, token_expiry, rapt_token FROM access_tokens WHERE account_id = ?1",
        account,
        3,
    )?
    .into_iter();
    let (tok, expiry, rapt) = (row.next()?, row.next()?, row.next()?);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_secs() as i64;
    let remaining = expiry.as_deref().and_then(parse_utc).map(|e| e - now).unwrap_or(0);
    Some(StoredToken {
        access_token: tok.unwrap_or_default(),
        remaining: Duration::from_secs(remaining.max(0) as u64),
        rapt_token: rapt.filter(|r| !r.is_empty()),
    })
}

/// Parse gcloud's `YYYY-MM-DD HH:MM:SS[.ffffff]` (UTC) to unix seconds.
fn parse_utc(s: &str) -> Option<i64> {
    let (date, time) = s.trim().split_once([' ', 'T'])?;
    let mut d = date.split('-').map(|x| x.parse::<i64>());
    let (y, m, day) = (d.next()?.ok()?, d.next()?.ok()?, d.next()?.ok()?);
    let mut t = time.split(['.', 'Z', '+']).next()?.split(':').map(|x| x.parse::<i64>());
    let (hh, mm, ss) = (t.next()?.ok()?, t.next()?.ok()?, t.next()?.ok()?);
    // days_from_civil (H. Hinnant)
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(days * 86400 + hh * 3600 + mm * 60 + ss)
}

#[cfg(test)]
mod tests {
    #[test]
    fn parse_utc() {
        assert_eq!(super::parse_utc("1970-01-01 00:00:00"), Some(0));
        assert_eq!(super::parse_utc("2026-11-25 10:44:32.043575"), Some(1795603472));
    }
}

fn is_authorized_user(p: &Path) -> bool {
    std::fs::read(p)
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .map(|v| v.get("type").and_then(|t| t.as_str()) == Some("authorized_user") && v.get("refresh_token").is_some())
        .unwrap_or(false)
}
