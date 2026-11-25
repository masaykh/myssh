//! Register an SSH public key for a Compute Engine VM, the way `gcloud compute ssh` does:
//! OS Login profile import if OS Login is enabled, otherwise `ssh-keys` metadata.
//! Mirrors googlecloudsdk/command_lib/util/ssh/ssh.py + api_lib/oslogin/client.py.

use crate::auth::TokenProvider;
use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

const COMPUTE: &str = "https://compute.googleapis.com/compute/v1";
const OSLOGIN: &str = "https://oslogin.googleapis.com/v1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Method {
    OsLogin,
    ProjectMetadata,
    InstanceMetadata,
}

#[derive(Debug)]
pub struct Registration {
    pub method: Method,
    pub username: String,
    /// false if the key was already present (nothing written).
    pub changed: bool,
}

/// gcloud's key pair: `~/.ssh/google_compute_engine{,.pub,.ppk}`.
pub fn default_key_path() -> Option<PathBuf> {
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?;
    Some(PathBuf::from(home).join(".ssh").join("google_compute_engine"))
}

/// gcloud's default metadata username: local user name (if ASCII, no spaces), else the account's local part.
pub fn default_metadata_username(account: &str) -> String {
    let local = std::env::var("USERNAME").or_else(|_| std::env::var("USER")).unwrap_or_default();
    if !local.is_empty() && local.chars().all(|c| c.is_ascii() && c != ' ') {
        local
    } else {
        account.split('@').next().unwrap_or(account).replace(|c: char| !c.is_ascii_alphanumeric(), "_").to_lowercase()
    }
}

#[derive(Debug, Clone)]
pub struct InstanceInfo {
    pub name: String,
    pub zone: String,
    pub status: String,
    pub machine_type: String,
    pub internal_ip: String,
}

pub struct Gce<'a> {
    tokens: &'a TokenProvider,
    http: reqwest::Client,
}

fn metadata_value<'v>(md: &'v Value, key: &str) -> Option<&'v str> {
    md.get("items")?.as_array()?.iter().find(|i| i["key"] == key)?.get("value")?.as_str()
}

fn flag(md: &Value, key: &str) -> Option<bool> {
    metadata_value(md, key).map(|v| v.eq_ignore_ascii_case("true"))
}

impl<'a> Gce<'a> {
    pub fn new(tokens: &'a TokenProvider) -> Self {
        Self { tokens, http: reqwest::Client::new() }
    }

    async fn call(&self, method: reqwest::Method, url: &str, body: Option<Value>) -> Result<Value> {
        let mut req = self.http.request(method, url).bearer_auth(self.tokens.token().await?);
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req.send().await?;
        let status = resp.status();
        let text = resp.text().await?;
        if !status.is_success() {
            let msg = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v["error"]["message"].as_str().map(str::to_owned))
                .unwrap_or(text);
            bail!("HTTP {status}: {msg}");
        }
        Ok(if text.is_empty() { Value::Null } else { serde_json::from_str(&text)? })
    }

    async fn wait_op(&self, op: &Value) -> Result<()> {
        let Some(link) = op["selfLink"].as_str() else { return Ok(()) };
        for _ in 0..60 {
            let cur = self.call(reqwest::Method::GET, link, None).await?;
            if cur["status"] == "DONE" {
                if let Some(e) = cur.get("error") {
                    bail!("operation failed: {e}");
                }
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
        bail!("timed out waiting for metadata update")
    }

    /// All VMs in a project, every zone (compute.instances.list).
    pub async fn list_instances(&self, project: &str) -> Result<Vec<InstanceInfo>> {
        let mut out = Vec::new();
        let mut page = String::new();
        loop {
            let mut url = format!(
                "{COMPUTE}/projects/{project}/aggregated/instances?returnPartialSuccess=true&maxResults=500\
                 &fields=nextPageToken,items/*/instances(name,zone,status,machineType,networkInterfaces/networkIP)"
            );
            if !page.is_empty() {
                url += &format!("&pageToken={page}");
            }
            let v = self.call(reqwest::Method::GET, &url, None).await.context("listing instances (needs compute.instances.list)")?;
            if let Some(items) = v["items"].as_object() {
                for scope in items.values() {
                    for i in scope["instances"].as_array().into_iter().flatten() {
                        let last = |s: &Value| s.as_str().unwrap_or("").rsplit('/').next().unwrap_or("").to_string();
                        out.push(InstanceInfo {
                            name: i["name"].as_str().unwrap_or("").into(),
                            zone: last(&i["zone"]),
                            status: i["status"].as_str().unwrap_or("").into(),
                            machine_type: last(&i["machineType"]),
                            internal_ip: i["networkInterfaces"][0]["networkIP"].as_str().unwrap_or("").into(),
                        });
                    }
                }
            }
            match v["nextPageToken"].as_str() {
                Some(t) if !t.is_empty() => page = t.to_string(),
                _ => break,
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    /// Active projects visible to the account: (project id, display name).
    pub async fn list_projects(&self) -> Result<Vec<(String, String)>> {
        let mut out = Vec::new();
        let mut page = String::new();
        loop {
            let mut url = "https://cloudresourcemanager.googleapis.com/v1/projects?filter=lifecycleState:ACTIVE&pageSize=500".to_string();
            if !page.is_empty() {
                url += &format!("&pageToken={page}");
            }
            let v = self.call(reqwest::Method::GET, &url, None).await.context("listing projects")?;
            for p in v["projects"].as_array().into_iter().flatten() {
                out.push((p["projectId"].as_str().unwrap_or("").to_string(), p["name"].as_str().unwrap_or("").to_string()));
            }
            match v["nextPageToken"].as_str() {
                Some(t) if !t.is_empty() => page = t.to_string(),
                _ => break,
            }
        }
        out.sort();
        Ok(out)
    }

    /// Decide how keys are delivered to this VM (read-only).
    pub async fn detect(&self, project: &str, zone: &str, instance: &str) -> Result<(Method, Value, Option<Value>)> {
        let inst = self
            .call(reqwest::Method::GET, &format!("{COMPUTE}/projects/{project}/zones/{zone}/instances/{instance}"), None)
            .await
            .context("reading instance (needs compute.instances.get)")?;
        let imd = &inst["metadata"];
        // Project metadata may be unreadable for limited roles; treat as unset like gcloud does.
        let proj = self.call(reqwest::Method::GET, &format!("{COMPUTE}/projects/{project}"), None).await.ok();
        let pmd = proj.as_ref().map(|p| &p["commonInstanceMetadata"]);

        let oslogin = flag(imd, "enable-oslogin").or_else(|| pmd.and_then(|m| flag(m, "enable-oslogin"))).unwrap_or(false);
        let method = if oslogin {
            Method::OsLogin
        } else if flag(imd, "block-project-ssh-keys") == Some(true) || proj.is_none() {
            Method::InstanceMetadata
        } else {
            Method::ProjectMetadata
        };
        Ok((method, inst, proj))
    }

    /// Register `pubkey` (OpenSSH one-line format) so it can log in to the VM.
    pub async fn register_key(
        &self,
        project: &str,
        zone: &str,
        instance: &str,
        pubkey: &str,
        user_override: Option<&str>,
    ) -> Result<Registration> {
        let account = self.tokens.account().ok_or_else(|| anyhow!("no gcloud account selected"))?.to_string();
        let pubkey = pubkey.trim();
        let (method, inst, proj) = self.detect(project, zone, instance).await?;

        if method == Method::OsLogin {
            let url = format!("{OSLOGIN}/users/{account}:importSshPublicKey?projectId={project}");
            let profile = self
                .call(reqwest::Method::POST, &url, Some(json!({ "key": pubkey })))
                .await
                .context("importing key into OS Login profile")?;
            let accounts = profile["loginProfile"]["posixAccounts"].as_array().cloned().unwrap_or_default();
            let username = accounts
                .iter()
                .find(|a| a["primary"] == true)
                .or(accounts.first())
                .and_then(|a| a["username"].as_str())
                .map(str::to_owned)
                .ok_or_else(|| anyhow!("OS Login profile has no POSIX username"))?;
            return Ok(Registration { method, username, changed: true });
        }

        let user = user_override.map(str::to_owned).unwrap_or_else(|| default_metadata_username(&account));
        let entry = format!("{user}:{pubkey}");
        let key_body = pubkey.split_whitespace().nth(1).unwrap_or(pubkey);

        let try_set = |md: &Value| -> Option<Value> {
            let existing = metadata_value(md, "ssh-keys").unwrap_or("");
            if existing.lines().any(|l| l.starts_with(&format!("{user}:")) && l.contains(key_body)) {
                return None; // already there
            }
            let mut items: Vec<Value> = md["items"].as_array().cloned().unwrap_or_default();
            let new_val = if existing.is_empty() { entry.clone() } else { format!("{}\n{entry}", existing.trim_end()) };
            match items.iter_mut().find(|i| i["key"] == "ssh-keys") {
                Some(i) => i["value"] = Value::String(new_val),
                None => items.push(json!({ "key": "ssh-keys", "value": new_val })),
            }
            Some(json!({ "fingerprint": md["fingerprint"], "items": items }))
        };

        if method == Method::ProjectMetadata {
            let pmd = &proj.as_ref().unwrap()["commonInstanceMetadata"];
            let Some(body) = try_set(pmd) else {
                return Ok(Registration { method, username: user, changed: false });
            };
            let url = format!("{COMPUTE}/projects/{project}/setCommonInstanceMetadata");
            match self.call(reqwest::Method::POST, &url, Some(body)).await {
                Ok(op) => {
                    self.wait_op(&op).await?;
                    return Ok(Registration { method, username: user, changed: true });
                }
                Err(e) => tracing::info!("project metadata update failed ({e:#}); trying instance metadata"),
            }
        }

        let imd = &inst["metadata"];
        let Some(body) = try_set(imd) else {
            return Ok(Registration { method: Method::InstanceMetadata, username: user, changed: false });
        };
        let url = format!("{COMPUTE}/projects/{project}/zones/{zone}/instances/{instance}/setMetadata");
        let op = self.call(reqwest::Method::POST, &url, Some(body)).await.context("updating instance metadata")?;
        self.wait_op(&op).await?;
        Ok(Registration { method: Method::InstanceMetadata, username: user, changed: true })
    }
}

/// Find and read the public key belonging to `private_key` (`key.pub`, or `key.pem` → `key.pub`),
/// returned in OpenSSH one-line format. A path that is itself a `.pub` file is read directly.
/// Accepts OpenSSH and RFC 4716 / SSH2 ("---- BEGIN SSH2 PUBLIC KEY ----", as written by PuTTYgen).
pub fn read_public_key(private_key: &Path) -> Result<String> {
    let mut candidates = Vec::new();
    if private_key.extension().is_some_and(|e| e == "pub") {
        candidates.push(private_key.to_path_buf());
    }
    let mut appended = private_key.as_os_str().to_owned();
    appended.push(".pub");
    candidates.push(PathBuf::from(appended));
    candidates.push(private_key.with_extension("pub"));
    let path = candidates
        .into_iter()
        .find(|p| p.exists())
        .ok_or_else(|| anyhow!("no .pub file next to {}", private_key.display()))?;
    let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    to_openssh_public(&text).with_context(|| format!("parsing {}", path.display()))
}

fn to_openssh_public(text: &str) -> Result<String> {
    let text = text.trim();
    if !text.starts_with("---- BEGIN SSH2 PUBLIC KEY ----") {
        let mut parts = text.split_whitespace();
        let (ty, body) = (parts.next(), parts.next());
        return match (ty, body) {
            (Some(ty), Some(body)) if ty.starts_with("ssh-") || ty.starts_with("ecdsa-") || ty.starts_with("sk-") => {
                Ok(format!("{ty} {body}"))
            }
            _ => bail!("not an OpenSSH or SSH2 public key"),
        };
    }
    // RFC 4716: header lines are "Key: value", possibly continued with a trailing backslash.
    let mut body = String::new();
    let mut continued = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with("---- ") {
            continue;
        }
        if continued || line.contains(':') {
            continued = line.ends_with('\\');
            continue;
        }
        body.push_str(line);
    }
    use base64::Engine;
    let blob = base64::engine::general_purpose::STANDARD.decode(&body)?;
    let len = u32::from_be_bytes(blob.get(..4).ok_or_else(|| anyhow!("truncated key"))?.try_into()?) as usize;
    let ty = std::str::from_utf8(blob.get(4..4 + len).ok_or_else(|| anyhow!("truncated key"))?)?;
    Ok(format!("{ty} {body}"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn ssh2_to_openssh() {
        // blob = string "ssh-rsa" + junk
        let ssh2 = "---- BEGIN SSH2 PUBLIC KEY ----\nComment: \"imported-openssh-key\"\nAAAAB3NzaC1yc2EAAAADAQAB\n---- END SSH2 PUBLIC KEY ----\n";
        assert_eq!(super::to_openssh_public(ssh2).unwrap(), "ssh-rsa AAAAB3NzaC1yc2EAAAADAQAB");
        assert_eq!(super::to_openssh_public("ssh-ed25519 AAAAC3 me@host\n").unwrap(), "ssh-ed25519 AAAAC3");
    }
}
