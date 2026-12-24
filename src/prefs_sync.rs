use std::{fs, path::PathBuf, time::Duration};

use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::sync::Mutex;
use tollgate_core::{EventEntry, Schedule};

#[derive(Clone, Serialize, Deserialize)]
struct Config {
    url: String,
    password: Vec<u8>,
}

struct Inner {
    config: Option<Config>,
    error: Option<String>,
}

pub struct PrefsSync {
    path: PathBuf,
    client: Client,
    inner: Mutex<Inner>,
}

#[derive(Serialize)]
pub struct Status {
    pub configured: bool,
    pub url: Option<String>,
    pub error: Option<String>,
}

impl PrefsSync {
    pub fn new(path: PathBuf) -> Self {
        let config = fs::read(&path).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok());
        Self {
            path,
            client: Client::builder().timeout(Duration::from_secs(8)).build().expect("HTTP client"),
            inner: Mutex::new(Inner { config, error: None }),
        }
    }

    pub async fn status(&self) -> Status {
        let inner = self.inner.lock().await;
        Status {
            configured: inner.config.is_some(),
            url: inner.config.as_ref().map(|c| c.url.clone()),
            error: inner.error.clone(),
        }
    }

    pub async fn server_url(&self) -> Result<String, String> {
        self.inner.lock().await.config.as_ref().map(|c| c.url.clone())
            .ok_or_else(|| "Connect to the Mac mini in Settings first".into())
    }

    pub async fn schedules(&self) -> Result<Vec<Schedule>, String> {
        let mut inner = self.inner.lock().await;
        let config = inner.config.clone().ok_or_else(|| "Connect to the Mac mini in Settings first".to_string())?;
        let result = self.fetch_schedules(&config).await;
        inner.error = result.as_ref().err().cloned();
        result
    }

    async fn fetch_schedules(&self, config: &Config) -> Result<Vec<Schedule>, String> {
        let password = unprotect(&config.password)?;
        let response = self.client.post(format!("{}api/get_schedules", config.url))
            .basic_auth("tollgate", Some(password))
            .json(&serde_json::json!({}))
            .send().await.map_err(|e| format!("Could not reach the Mac mini: {e}"))?;
        if !response.status().is_success() {
            return Err(format!("The Mac mini returned {}. Check the connection in Settings.", response.status()));
        }
        response.json().await.map_err(|e| format!("Could not read the Mac mini schedules: {e}"))
    }

    pub async fn events(&self, limit: usize) -> Result<Vec<EventEntry>, String> {
        let config = self.inner.lock().await.config.clone().ok_or_else(|| "Connect to the Mac mini in Settings first".to_string())?;
        let password = unprotect(&config.password)?;
        let response = self.client.post(format!("{}api/get_events", config.url))
            .basic_auth("tollgate", Some(password))
            .json(&serde_json::json!({ "limit": limit }))
            .send().await.map_err(|e| format!("Could not reach the Mac mini: {e}"))?;
        if !response.status().is_success() {
            return Err(format!("The Mac mini returned {}. Update tollgate-server on the Mac mini to enable the activity log.", response.status()));
        }
        response.json().await.map_err(|e| format!("Could not read the Mac mini activity log: {e}"))
    }

    pub async fn configure(&self, url: String, password: String) -> Result<(), String> {
        let url = normalize_url(&url)?;
        let mut inner = self.inner.lock().await;
        // A blank password keeps the saved one, so switching address doesn't need it retyped.
        let password = match (password.is_empty(), &inner.config) {
            (false, _) => protect(password.as_bytes())?,
            (true, Some(saved)) => saved.password.clone(),
            (true, None) => return Err("Enter the server password".into()),
        };
        let config = Config { url, password };
        self.get_remote(&config).await?;
        if let Some(parent) = self.path.parent() { fs::create_dir_all(parent).map_err(|e| e.to_string())?; }
        let bytes = serde_json::to_vec(&config).map_err(|e| e.to_string())?;
        let tmp = self.path.with_extension("tmp");
        fs::write(&tmp, bytes).map_err(|e| e.to_string())?;
        fs::rename(&tmp, &self.path).map_err(|e| e.to_string())?;
        inner.config = Some(config);
        inner.error = None;
        Ok(())
    }

    pub async fn disconnect(&self) -> Result<(), String> {
        let mut inner = self.inner.lock().await;
        if self.path.exists() { fs::remove_file(&self.path).map_err(|e| e.to_string())?; }
        inner.config = None;
        inner.error = None;
        Ok(())
    }

    pub async fn merge(&self, local: &mut Map<String, Value>) {
        let mut inner = self.inner.lock().await;
        let Some(config) = &inner.config else { return; };
        match self.get_remote(config).await {
            Ok(remote) => {
                for key in ["nicks", "groups"] {
                    match remote.get(key) {
                        Some(value) => { local.insert(key.into(), value.clone()); }
                        None => { local.remove(key); }
                    }
                }
                inner.error = None;
            }
            Err(e) => { inner.error = Some(e); }
        }
    }

    pub async fn set(&self, key: &str, value: &Value) -> Result<(), String> {
        if key != "nicks" && key != "groups" { return Ok(()); }
        let mut inner = self.inner.lock().await;
        let Some(config) = inner.config.clone() else { return Ok(()); };
        let password = unprotect(&config.password)?;
        let response = self.client.post(format!("{}api/set_pref", config.url))
            .basic_auth("tollgate", Some(password))
            .json(&serde_json::json!({"key": key, "value": value}))
            .send().await.map_err(|e| {
                let error = e.to_string();
                inner.error = Some(error.clone());
                error
            })?;
        if !response.status().is_success() {
            let error = format!("Server rejected the change ({})", response.status());
            inner.error = Some(error.clone());
            return Err(error);
        }
        inner.error = None;
        Ok(())
    }

    async fn get_remote(&self, config: &Config) -> Result<Map<String, Value>, String> {
        let password = unprotect(&config.password)?;
        let response = self.client.post(format!("{}api/get_prefs", config.url))
            .basic_auth("tollgate", Some(password))
            .json(&serde_json::json!({}))
            .send().await.map_err(|e| e.to_string())?;
        if !response.status().is_success() { return Err(format!("Server returned {}", response.status())); }
        response.json().await.map_err(|e| e.to_string())
    }
}

fn normalize_url(input: &str) -> Result<String, String> {
    let url = Url::parse(input.trim()).map_err(|_| "Enter a full server URL".to_string())?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none()
        || !url.username().is_empty() || url.password().is_some()
        || url.query().is_some() || url.fragment().is_some() || url.path() != "/"
    { return Err("Use the server root URL, such as http://192.168.4.20:8790/".into()); }
    Ok(url.to_string())
}

#[cfg(windows)]
fn protect(input: &[u8]) -> Result<Vec<u8>, String> { dpapi(input, true) }
#[cfg(windows)]
fn unprotect(input: &[u8]) -> Result<String, String> {
    String::from_utf8(dpapi(input, false)?).map_err(|_| "Saved password is invalid".into())
}

#[cfg(windows)]
fn dpapi(input: &[u8], encrypt: bool) -> Result<Vec<u8>, String> {
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::Cryptography::{CryptProtectData, CryptUnprotectData, CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN},
    };
    let source = CRYPT_INTEGER_BLOB { cbData: input.len() as u32, pbData: input.as_ptr() as *mut u8 };
    let mut output = CRYPT_INTEGER_BLOB::default();
    let ok = unsafe {
        if encrypt {
            CryptProtectData(&source, std::ptr::null(), std::ptr::null(), std::ptr::null(), std::ptr::null(), CRYPTPROTECT_UI_FORBIDDEN, &mut output)
        } else {
            CryptUnprotectData(&source, std::ptr::null_mut(), std::ptr::null(), std::ptr::null(), std::ptr::null(), CRYPTPROTECT_UI_FORBIDDEN, &mut output)
        }
    };
    if ok == 0 { return Err(format!("Windows could not {} the saved password: {}", if encrypt { "protect" } else { "read" }, std::io::Error::last_os_error())); }
    let bytes = unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec() };
    unsafe { LocalFree(output.pbData as _); }
    Ok(bytes)
}

#[cfg(not(windows))]
fn protect(_: &[u8]) -> Result<Vec<u8>, String> { Err("Desktop sync requires Windows".into()) }
#[cfg(not(windows))]
fn unprotect(_: &[u8]) -> Result<String, String> { Err("Desktop sync requires Windows".into()) }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_url_must_be_a_root_without_credentials() {
        assert_eq!(normalize_url("http://192.168.4.20:8790").unwrap(), "http://192.168.4.20:8790/");
        assert_eq!(normalize_url("https://adpc-macmini.taila1cfba.ts.net/").unwrap(), "https://adpc-macmini.taila1cfba.ts.net/");
        assert!(normalize_url("http://user:password@192.168.4.20:8790/").is_err());
        assert!(normalize_url("http://192.168.4.20:8790/other").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn saved_password_round_trips_through_windows_protection() {
        let encrypted = protect(b"sample-test-password").unwrap();
        assert_ne!(encrypted, b"sample-test-password");
        assert_eq!(unprotect(&encrypted).unwrap(), "sample-test-password");
    }
}
