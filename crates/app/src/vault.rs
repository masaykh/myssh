//! Saved passwords / key passphrases: `%APPDATA%\myssh\secrets.bin`, encrypted with Windows DPAPI
//! (bound to the current Windows user; no master password). Other platforms keep secrets in memory only.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

pub struct Vault {
    path: PathBuf,
    map: Mutex<BTreeMap<String, String>>,
}

impl Vault {
    pub fn open(path: PathBuf) -> Arc<Self> {
        let map = std::fs::read(&path)
            .ok()
            .and_then(|blob| match unprotect(&blob) {
                Some(plain) => Some(plain),
                None => {
                    tracing::error!("cannot decrypt {} (different Windows user?)", path.display());
                    None
                }
            })
            .and_then(|plain| serde_json_lite::parse(&plain))
            .unwrap_or_default();
        Arc::new(Self { path, map: Mutex::new(map) })
    }

    fn persist(&self, map: &BTreeMap<String, String>) {
        if !cfg!(windows) {
            return;
        }
        let plain = serde_json_lite::dump(map);
        match protect(plain.as_bytes()) {
            Some(blob) => {
                let tmp = self.path.with_extension("tmp");
                if std::fs::write(&tmp, blob).and_then(|_| std::fs::rename(&tmp, &self.path)).is_err() {
                    tracing::error!("cannot write {}", self.path.display());
                }
            }
            None => tracing::error!("DPAPI encryption failed"),
        }
    }

    pub fn get(&self, key: &str) -> Option<String> {
        self.map.lock().unwrap().get(key).cloned()
    }

    pub fn set(&self, key: &str, value: Option<&str>) {
        let mut m = self.map.lock().unwrap();
        let changed = match value {
            Some(v) => m.insert(key.to_string(), v.to_string()).as_deref() != Some(v),
            None => m.remove(key).is_some(),
        };
        if changed {
            self.persist(&m);
        }
    }

    /// Names saved under a profile (without the prefix).
    pub fn names(&self, profile_id: &str) -> Vec<String> {
        let prefix = format!("{profile_id}/");
        self.map.lock().unwrap().keys().filter_map(|k| k.strip_prefix(&prefix).map(str::to_string)).collect()
    }

    pub fn forget_profile(&self, profile_id: &str) {
        let prefix = format!("{profile_id}/");
        let mut m = self.map.lock().unwrap();
        let before = m.len();
        m.retain(|k, _| !k.starts_with(&prefix));
        if m.len() != before {
            self.persist(&m);
        }
    }

    /// The view a session gets: keys are namespaced by profile id.
    pub fn for_profile(self: &Arc<Self>, profile_id: &str) -> Arc<dyn session::Secrets> {
        Arc::new(ProfileSecrets { vault: self.clone(), prefix: format!("{profile_id}/") })
    }
}

struct ProfileSecrets {
    vault: Arc<Vault>,
    prefix: String,
}

impl session::Secrets for ProfileSecrets {
    fn get(&self, name: &str) -> Option<String> {
        self.vault.get(&format!("{}{name}", self.prefix))
    }
    fn set(&self, name: &str, value: Option<&str>) {
        self.vault.set(&format!("{}{name}", self.prefix), value)
    }
}

#[cfg(windows)]
fn protect(data: &[u8]) -> Option<Vec<u8>> {
    dpapi(data, true)
}

#[cfg(windows)]
fn unprotect(data: &[u8]) -> Option<String> {
    dpapi(data, false).and_then(|v| String::from_utf8(v).ok())
}

#[cfg(windows)]
fn dpapi(data: &[u8], encrypt: bool) -> Option<Vec<u8>> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB};
    // Extra entropy ties blobs to this app (other DPAPI users of the same account can't trivially reuse them).
    const ENTROPY: &[u8] = b"myssh vault v1";
    let input = CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 };
    let entropy = CRYPT_INTEGER_BLOB { cbData: ENTROPY.len() as u32, pbData: ENTROPY.as_ptr() as *mut u8 };
    let mut out = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };
    let ok = unsafe {
        if encrypt {
            CryptProtectData(&input, std::ptr::null(), &entropy, std::ptr::null(), std::ptr::null(), CRYPTPROTECT_UI_FORBIDDEN, &mut out)
        } else {
            CryptUnprotectData(&input, std::ptr::null_mut(), &entropy, std::ptr::null(), std::ptr::null(), CRYPTPROTECT_UI_FORBIDDEN, &mut out)
        }
    };
    if ok == 0 || out.pbData.is_null() {
        return None;
    }
    let v = unsafe { std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec() };
    unsafe { LocalFree(out.pbData as _) };
    Some(v)
}

#[cfg(not(windows))]
fn protect(_: &[u8]) -> Option<Vec<u8>> {
    None
}

#[cfg(not(windows))]
fn unprotect(_: &[u8]) -> Option<String> {
    None
}

/// Tiny flat string→string JSON object codec (avoids pulling serde_json into the app).
mod serde_json_lite {
    use std::collections::BTreeMap;

    pub fn dump(m: &BTreeMap<String, String>) -> String {
        let esc = |s: &str| {
            let mut o = String::with_capacity(s.len() + 2);
            o.push('"');
            for c in s.chars() {
                match c {
                    '"' => o.push_str("\\\""),
                    '\\' => o.push_str("\\\\"),
                    c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
                    c => o.push(c),
                }
            }
            o.push('"');
            o
        };
        let body: Vec<String> = m.iter().map(|(k, v)| format!("{}:{}", esc(k), esc(v))).collect();
        format!("{{{}}}", body.join(","))
    }

    pub fn parse(s: &str) -> Option<BTreeMap<String, String>> {
        let mut it = s.trim().chars().peekable();
        let mut m = BTreeMap::new();
        if it.next()? != '{' {
            return None;
        }
        let read_str = |it: &mut std::iter::Peekable<std::str::Chars>| -> Option<String> {
            while it.peek()?.is_whitespace() {
                it.next();
            }
            if it.next()? != '"' {
                return None;
            }
            let mut o = String::new();
            loop {
                match it.next()? {
                    '"' => return Some(o),
                    '\\' => match it.next()? {
                        'u' => {
                            let hex: String = (0..4).filter_map(|_| it.next()).collect();
                            o.push(char::from_u32(u32::from_str_radix(&hex, 16).ok()?)?);
                        }
                        'n' => o.push('\n'),
                        c => o.push(c),
                    },
                    c => o.push(c),
                }
            }
        };
        loop {
            while it.peek()?.is_whitespace() {
                it.next();
            }
            if *it.peek()? == '}' {
                return Some(m);
            }
            let k = read_str(&mut it)?;
            while it.peek()?.is_whitespace() {
                it.next();
            }
            if it.next()? != ':' {
                return None;
            }
            let v = read_str(&mut it)?;
            m.insert(k, v);
            while it.peek()?.is_whitespace() {
                it.next();
            }
            match it.next()? {
                ',' => continue,
                '}' => return Some(m),
                _ => return None,
            }
        }
    }

    #[cfg(test)]
    #[test]
    fn roundtrip() {
        let mut m = BTreeMap::new();
        m.insert("a/password:root".to_string(), "p\"a\\ss\nw\u{1}örd".to_string());
        m.insert("b".to_string(), String::new());
        assert_eq!(parse(&dump(&m)), Some(m));
        assert_eq!(parse("{}"), Some(BTreeMap::new()));
    }
}

#[cfg(all(test, windows))]
mod tests {
    #[test]
    fn dpapi_roundtrip() {
        let blob = super::protect(b"secret").unwrap();
        assert_ne!(blob, b"secret");
        assert_eq!(super::unprotect(&blob).as_deref(), Some("secret"));
    }
}
