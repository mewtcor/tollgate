//! Eero client, timers, schedules and saved preferences, shared by the desktop app and the headless server.

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicI64, Ordering},
        Arc,
    },
    time::Duration,
};

use chrono::Datelike;
use reqwest::{header, Client, Method};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tokio::sync::Mutex;

const HOST: &str = "https://api-user.e2ro.com";
const UA: &str = concat!("Tollgate/", env!("CARGO_PKG_VERSION"));
const ACTIONS: [&str; 4] = ["pause", "unpause", "block", "unblock"];
const MAX_EVENTS: usize = 500;
/// Keys the UI may store with `set_pref`. They used to live in the desktop window's localStorage.
pub const PREF_KEYS: [&str; 6] = ["nicks", "groups", "seenInfo", "known", "unseen", "desktop_scheduler_enabled"];

#[derive(Default)]
struct Inner {
    token: Option<String>,
    pending: Option<String>,
    network: Option<String>,
}

pub struct Eero {
    http: Client,
    dir: PathBuf,
    st: Mutex<Inner>,
    timers: std::sync::Mutex<Vec<Timer>>,
    prefs: std::sync::Mutex<()>,
    events: std::sync::Mutex<Vec<EventEntry>>,
    recent_actions: std::sync::Mutex<HashMap<String, i64>>,
    last_tick: AtomicI64,
}

#[derive(Serialize, Deserialize, Clone)]
struct Timer {
    mac: String,
    resume_at: i64,
}

#[derive(Serialize, Clone)]
pub struct Device {
    pub mac: String,
    pub name: String,
    pub connected: bool,
    pub paused: bool,
    pub blocked: bool,
    pub ip: String,
    pub maker: String,
    pub wired: bool,
    pub resume_at: Option<i64>,
    pub is_private: bool,
    pub is_guest: bool,
    pub node: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct EventEntry {
    pub ts: i64,
    pub kind: String,
    pub mac: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_private: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_guest: bool,
}

fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Schedule {
    mac: String,
    action: String,
    time: String,
    /// 0 = Sunday .. 6 = Saturday. Empty means every day, which is also what older schedules.json files hold.
    #[serde(default)]
    days: Vec<u8>,
    #[serde(default = "yes")]
    enabled: bool,
    /// Links the entries of one schedule as the UI shows it: a time range is a pause plus a resume, and a group schedule has entries for every member.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rule: Option<String>,
    /// The schedule's name, such as "Bedtime".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    /// The group the schedule was made for, so the UI can follow changes to its members.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    group: Option<String>,
}

fn yes() -> bool {
    true
}

enum Body {
    None,
    Form(Vec<(&'static str, String)>),
    Json(Value),
}

fn valid_mac(m: &str) -> bool {
    !m.is_empty() && m.len() <= 17 && m.chars().all(|c| c.is_ascii_hexdigit() || c == ':')
}

/// True when the IEEE 802 locally-administered bit (bit 1 of the first octet) is set,
/// which iOS Private Wi-Fi Address, Android Randomized MAC, and Windows Random Hardware Addresses all use.
pub fn is_locally_administered_mac(mac: &str) -> bool {
    let first = mac.split(':').next().unwrap_or("");
    first.len() == 2 && u8::from_str_radix(first, 16).is_ok_and(|b| (b & 0x02) != 0)
}

fn last_segment(url: &str) -> String {
    url.trim_end_matches('/').rsplit('/').next().unwrap_or("").to_string()
}

fn s(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).unwrap_or("").to_string()
}

/// Writes a file readable by its owner only on Unix. The eero token in session.txt is as good as a password.
fn write_private(path: &Path, data: &str) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::{io::Write, os::unix::fs::OpenOptionsExt};
        let mut f = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?;
        f.write_all(data.as_bytes())
    }
    #[cfg(not(unix))]
    {
        fs::write(path, data)
    }
}

fn log(msg: impl AsRef<str>) {
    eprintln!("{} {}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"), msg.as_ref());
}

impl Eero {
    pub fn new(dir: PathBuf) -> Self {
        let token = fs::read_to_string(dir.join("session.txt")).ok().map(|t| t.trim().to_string()).filter(|t| !t.is_empty());
        let timers = fs::read_to_string(dir.join("timers.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        let events = fs::read_to_string(dir.join("events.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        Eero {
            http: Client::new(),
            dir,
            st: Mutex::new(Inner { token, ..Default::default() }),
            timers: std::sync::Mutex::new(timers),
            prefs: std::sync::Mutex::new(()),
            events: std::sync::Mutex::new(events),
            recent_actions: std::sync::Mutex::new(HashMap::new()),
            last_tick: AtomicI64::new(0),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn ensure_dir(&self) -> Result<(), String> {
        fs::create_dir_all(&self.dir).map_err(|x| x.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&self.dir, fs::Permissions::from_mode(0o700));
        }
        Ok(())
    }

    fn save_timers(&self, t: &[Timer]) {
        let _ = self.ensure_dir();
        let _ = fs::write(self.dir.join("timers.json"), serde_json::to_string(t).unwrap());
    }

    fn forget_timer(&self, mac: &str) {
        let mut t = self.timers.lock().unwrap();
        let n = t.len();
        t.retain(|x| x.mac != mac);
        if t.len() != n {
            self.save_timers(&t);
        }
    }

    async fn call(&self, method: Method, url: &str, token: Option<&str>, body: Body) -> Result<Value, String> {
        // lets verification point the app at a fake Eero server
        let url = match std::env::var("EERO_HOST") {
            Ok(h) => url.replacen(HOST, &h, 1),
            Err(_) => url.to_string(),
        };
        let mut rb = self
            .http
            .request(method, &url)
            .header(header::ACCEPT, "application/json")
            .header(header::USER_AGENT, UA)
            .header(header::ACCEPT_LANGUAGE, "en-US");
        if let Some(t) = token {
            rb = rb.header("X-User-Token", t).header(header::COOKIE, format!("s={t}"));
        }
        rb = match body {
            Body::None => rb,
            Body::Form(f) => rb.form(&f),
            Body::Json(j) => rb.json(&j),
        };
        let res = rb.send().await.map_err(|e| format!("Network error: {e}"))?;
        let status = res.status();
        let text = res.text().await.map_err(|e| e.to_string())?;
        let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if status.is_success() {
            return Ok(v);
        }
        if status.as_u16() == 401 && token.is_some() {
            let mut st = self.st.lock().await;
            if st.pending.is_none() {
                st.token = None;
                let _ = fs::remove_file(self.dir.join("session.txt"));
                log("eero rejected the session (401); signed out until someone signs in again");
            }
        }
        let msg = v["meta"]["error"].as_str().map(str::to_string).unwrap_or_else(|| text.chars().take(160).collect());
        Err(format!("Eero said {}: {msg}", status.as_u16()))
    }

    async fn token(&self) -> Result<String, String> {
        self.st.lock().await.token.clone().ok_or_else(|| "Not signed in".to_string())
    }

    pub async fn status(&self) -> bool {
        self.st.lock().await.token.is_some()
    }

    pub async fn login(&self, user: String) -> Result<(), String> {
        let v = self.call(Method::POST, &format!("{HOST}/2.2/login"), None, Body::Form(vec![("login", user)])).await?;
        let tok = v["data"]["user_token"].as_str().ok_or("Eero did not send a login token")?.to_string();
        self.st.lock().await.pending = Some(tok);
        Ok(())
    }

    pub async fn verify(&self, code: String) -> Result<(), String> {
        let tok = self.st.lock().await.pending.clone().ok_or("Request a code first")?;
        self.call(Method::POST, &format!("{HOST}/2.2/login/verify"), Some(&tok), Body::Form(vec![("code", code)])).await?;
        let mut st = self.st.lock().await;
        st.token = Some(tok.clone());
        st.pending = None;
        self.ensure_dir()?;
        write_private(&self.dir.join("session.txt"), &tok).map_err(|x| x.to_string())?;
        log("signed in");
        Ok(())
    }

    pub async fn logout(&self) {
        *self.st.lock().await = Inner::default();
        let _ = fs::remove_file(self.dir.join("session.txt"));
        log("signed out");
    }

    async fn network(&self, token: &str) -> Result<String, String> {
        if let Some(n) = self.st.lock().await.network.clone() {
            return Ok(n);
        }
        let from_list = |v: &Value| -> Option<String> {
            let d = &v["data"];
            let list = d.as_array().or_else(|| d["networks"].as_array()).or_else(|| d["networks"]["data"].as_array())?;
            list.first().map(|n| last_segment(n["url"].as_str().unwrap_or("")))
        };
        let mut id = from_list(&self.call(Method::GET, &format!("{HOST}/2.2/networks"), Some(token), Body::None).await?);
        if id.as_deref().map_or(true, str::is_empty) {
            id = from_list(&self.call(Method::GET, &format!("{HOST}/2.2/account"), Some(token), Body::None).await?);
        }
        let id = id.filter(|i| !i.is_empty() && i.chars().all(|c| c.is_ascii_digit())).ok_or("No eero network found on this account")?;
        self.st.lock().await.network = Some(id.clone());
        Ok(id)
    }

    pub async fn list(&self) -> Result<Vec<Device>, String> {
        let t = self.token().await?;
        let n = self.network(&t).await?;
        let v = self.call(Method::GET, &format!("{HOST}/2.2/networks/{n}/devices"), Some(&t), Body::None).await?;
        let list = v["data"].as_array().or_else(|| v["data"]["devices"].as_array()).cloned().unwrap_or_default();
        let timers = self.timers.lock().unwrap().clone();
        Ok(list
            .iter()
            .map(|d| {
                let mac = s(d, "mac");
                let name = [s(d, "nickname"), s(d, "display_name"), s(d, "hostname")].into_iter().find(|x| !x.is_empty()).unwrap_or_else(|| mac.clone());
                let is_private = d["is_private"].as_bool().unwrap_or(false) || is_locally_administered_mac(&mac);
                let is_guest = d["is_guest"].as_bool().unwrap_or(false);
                let node = d.get("source").and_then(|src| src.get("location")).and_then(Value::as_str).unwrap_or("").to_string();
                Device {
                    resume_at: timers.iter().find(|t| t.mac == mac).map(|t| t.resume_at),
                    mac,
                    name,
                    connected: d["connected"].as_bool().unwrap_or(false),
                    paused: d["paused"].as_bool().unwrap_or(false),
                    blocked: d["blacklisted"].as_bool().unwrap_or(false),
                    ip: s(d, "ip"),
                    maker: s(d, "manufacturer"),
                    wired: s(d, "connection_type") == "wired",
                    is_private,
                    is_guest,
                    node,
                }
            })
            .collect())
    }

    pub async fn apply(&self, mac: &str, action: &str) -> Result<(), String> {
        if !valid_mac(mac) || !ACTIONS.contains(&action) {
            return Err("Bad device or action".into());
        }
        let t = self.token().await?;
        let n = self.network(&t).await?;
        let t = Some(t.as_str());
        match action {
            // device writes are silently dropped on API 2.2, only 2.3 persists them
            "pause" | "unpause" => {
                let url = format!("{HOST}/2.3/networks/{n}/devices/{mac}");
                self.call(Method::PUT, &url, t, Body::Json(json!({ "paused": action == "pause" }))).await?;
            }
            "block" => {
                let url = format!("{HOST}/2.2/networks/{n}/blacklist");
                self.call(Method::POST, &url, t, Body::Form(vec![("mac", mac.to_string())])).await?;
            }
            _ => {
                let url = format!("{HOST}/2.2/networks/{n}/blacklist/{mac}");
                self.call(Method::DELETE, &url, t, Body::None).await?;
            }
        }
        if action == "pause" || action == "unpause" {
            self.forget_timer(mac);
        }
        self.mark_recent_action(mac);
        Ok(())
    }

    pub async fn apply_with_source(&self, mac: &str, action: &str, source: &str) -> Result<(), String> {
        let res = self.apply(mac, action).await;
        let kind = match action {
            "pause" => "paused",
            "unpause" => "unpaused",
            "block" => "blocked",
            _ => "unblocked",
        };
        let detail = match &res {
            Ok(()) => source.to_string(),
            Err(e) => format!("{source} failed: {e}"),
        };
        self.record_event(EventEntry {
            ts: chrono::Utc::now().timestamp(),
            kind: kind.into(),
            mac: mac.to_string(),
            name: self.nick_or_mac(mac),
            detail,
            is_private: is_locally_administered_mac(mac),
            is_guest: false,
        });
        res
    }

    pub async fn pause_for(&self, mac: String, minutes: i64) -> Result<(), String> {
        if !(1..=1440).contains(&minutes) {
            return Err("Timer must be 1 to 1440 minutes".into());
        }
        self.apply(&mac, "pause").await?;
        let mut t = self.timers.lock().unwrap();
        t.push(Timer { mac, resume_at: chrono::Utc::now().timestamp() + minutes * 60 });
        self.save_timers(&t);
        Ok(())
    }

    pub fn schedules(&self) -> Vec<Schedule> {
        fs::read_to_string(self.dir.join("schedules.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
    }

    pub fn set_schedules(&self, items: Vec<Schedule>) -> Result<(), String> {
        for i in &items {
            chrono::NaiveTime::parse_from_str(&i.time, "%H:%M").map_err(|_| "Time must be HH:MM")?;
            let long = [&i.rule, &i.name, &i.group].iter().any(|v| v.as_ref().is_some_and(|t| t.chars().count() > 64));
            if !valid_mac(&i.mac) || !ACTIONS.contains(&i.action.as_str()) || i.days.iter().any(|&d| d > 6) || long {
                return Err("Bad schedule".into());
            }
        }
        self.ensure_dir()?;
        fs::write(self.dir.join("schedules.json"), serde_json::to_string_pretty(&items).unwrap()).map_err(|x| x.to_string())
    }

    /// Device nicknames, groups and new-device tracking, as one JSON object keyed by `PREF_KEYS`.
    pub fn prefs(&self) -> Map<String, Value> {
        let _g = self.prefs.lock().unwrap();
        self.read_prefs()
    }

    fn read_prefs(&self) -> Map<String, Value> {
        fs::read_to_string(self.dir.join("prefs.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
    }

    pub fn set_pref(&self, key: &str, value: Value) -> Result<(), String> {
        if !PREF_KEYS.contains(&key) {
            return Err("Unknown setting".into());
        }
        let _g = self.prefs.lock().unwrap();
        let mut p = self.read_prefs();
        p.insert(key.to_string(), value);
        self.ensure_dir()?;
        let tmp = self.dir.join("prefs.json.tmp");
        fs::write(&tmp, serde_json::to_string_pretty(&p).unwrap()).map_err(|x| x.to_string())?;
        fs::rename(&tmp, self.dir.join("prefs.json")).map_err(|x| x.to_string())
    }

    /// Unix time of the scheduler's last pass, 0 before the first one.
    pub fn last_tick(&self) -> i64 {
        self.last_tick.load(Ordering::Relaxed)
    }

    fn nick_or_mac(&self, mac: &str) -> String {
        let p = self.prefs();
        if let Some(n) = p.get("nicks").and_then(|v| v.get(mac)).and_then(Value::as_str).filter(|s| !s.is_empty()) {
            return n.to_string();
        }
        if let Some(n) = p.get("seenInfo").and_then(|v| v.get(mac)).and_then(|v| v.get("name")).and_then(Value::as_str).filter(|s| !s.is_empty()) {
            return n.to_string();
        }
        mac.to_string()
    }

    fn mark_recent_action(&self, mac: &str) {
        let now = chrono::Utc::now().timestamp();
        let mut r = self.recent_actions.lock().unwrap();
        r.retain(|_, ts| now - *ts < 60);
        r.insert(mac.to_string(), now);
    }

    fn had_recent_action(&self, mac: &str) -> bool {
        let now = chrono::Utc::now().timestamp();
        self.recent_actions.lock().unwrap().get(mac).is_some_and(|ts| now - *ts < 45)
    }

    pub fn record_event(&self, entry: EventEntry) {
        let mut list = self.events.lock().unwrap();
        list.push(entry);
        if list.len() > MAX_EVENTS {
            let drop = list.len() - MAX_EVENTS;
            list.drain(0..drop);
        }
        let _ = self.ensure_dir();
        let tmp = self.dir.join("events.json.tmp");
        if fs::write(&tmp, serde_json::to_string(&*list).unwrap()).is_ok() {
            let _ = fs::rename(&tmp, self.dir.join("events.json"));
        }
    }

    /// Returns the most recent events, newest first.
    pub fn events(&self, limit: usize) -> Vec<EventEntry> {
        let list = self.events.lock().unwrap();
        let cap = limit.clamp(1, MAX_EVENTS);
        list.iter().rev().take(cap).cloned().collect()
    }

    pub fn clear_events(&self) -> Result<(), String> {
        let mut list = self.events.lock().unwrap();
        list.clear();
        self.ensure_dir()?;
        let tmp = self.dir.join("events.json.tmp");
        fs::write(&tmp, "[]").map_err(|x| x.to_string())?;
        fs::rename(&tmp, self.dir.join("events.json")).map_err(|x| x.to_string())
    }
}

#[derive(Clone)]
struct DevSnap {
    name: String,
    connected: bool,
    paused: bool,
    blocked: bool,
    ip: String,
}

fn device_detail(d: &Device) -> String {
    let mut parts = Vec::new();
    if d.is_private { parts.push("Random MAC".to_string()); }
    if d.is_guest { parts.push("Guest Wi-Fi".to_string()); }
    if !d.ip.is_empty() { parts.push(d.ip.clone()); }
    if !d.node.is_empty() { parts.push(d.node.clone()); }
    if !d.maker.is_empty() { parts.push(d.maker.clone()); }
    parts.join(" · ")
}

fn diff_devices(
    prev: &HashMap<String, DevSnap>,
    curr: &[Device],
    now_ts: i64,
    had_recent: impl Fn(&str) -> bool,
) -> Vec<EventEntry> {
    let mut out = Vec::new();
    for d in curr {
        let detail = device_detail(d);
        match prev.get(&d.mac) {
            None => {
                out.push(EventEntry {
                    ts: now_ts,
                    kind: "new_device".into(),
                    mac: d.mac.clone(),
                    name: d.name.clone(),
                    detail,
                    is_private: d.is_private,
                    is_guest: d.is_guest,
                });
            }
            Some(old) => {
                if d.connected != old.connected {
                    out.push(EventEntry {
                        ts: now_ts,
                        kind: if d.connected { "connected" } else { "disconnected" }.into(),
                        mac: d.mac.clone(),
                        name: d.name.clone(),
                        detail: detail.clone(),
                        is_private: d.is_private,
                        is_guest: d.is_guest,
                    });
                }
                if !d.ip.is_empty() && !old.ip.is_empty() && d.ip != old.ip {
                    out.push(EventEntry {
                        ts: now_ts,
                        kind: "ip_changed".into(),
                        mac: d.mac.clone(),
                        name: d.name.clone(),
                        detail: format!("{} → {}", old.ip, d.ip),
                        is_private: d.is_private,
                        is_guest: d.is_guest,
                    });
                }
                if !d.name.is_empty() && !old.name.is_empty() && d.name != old.name {
                    out.push(EventEntry {
                        ts: now_ts,
                        kind: "name_changed".into(),
                        mac: d.mac.clone(),
                        name: d.name.clone(),
                        detail: format!("{} → {}", old.name, d.name),
                        is_private: d.is_private,
                        is_guest: d.is_guest,
                    });
                }
                if d.paused != old.paused && !had_recent(&d.mac) {
                    out.push(EventEntry {
                        ts: now_ts,
                        kind: if d.paused { "paused" } else { "unpaused" }.into(),
                        mac: d.mac.clone(),
                        name: d.name.clone(),
                        detail: "changed outside Tollgate".into(),
                        is_private: d.is_private,
                        is_guest: d.is_guest,
                    });
                }
                if d.blocked != old.blocked && !had_recent(&d.mac) {
                    out.push(EventEntry {
                        ts: now_ts,
                        kind: if d.blocked { "blocked" } else { "unblocked" }.into(),
                        mac: d.mac.clone(),
                        name: d.name.clone(),
                        detail: "changed outside Tollgate".into(),
                        is_private: d.is_private,
                        is_guest: d.is_guest,
                    });
                }
            }
        }
    }
    out
}

/// Runs timers and schedules forever. `notify` gets a `{mac, action, error}` object for each one that ran.
pub async fn scheduler(e: Arc<Eero>, notify: impl Fn(Value) + Send + Sync + 'static) {
    scheduler_when(e, notify, || true).await;
}

/// Runs the scheduler only while `enabled` is true. The server always enables it; the desktop can
/// leave manual device controls available while another machine owns schedules and timers.
pub async fn scheduler_when(
    e: Arc<Eero>,
    notify: impl Fn(Value) + Send + Sync + 'static,
    enabled: impl Fn() -> bool + Send + Sync + 'static,
) {
    let mut last = String::new();
    let mut snap: Option<HashMap<String, DevSnap>> = None;
    loop {
        e.last_tick.store(chrono::Utc::now().timestamp(), Ordering::Relaxed);
        if enabled() && e.st.lock().await.token.is_some() {
            // a failed resume stays queued and retries on the next tick
            let ts = chrono::Utc::now().timestamp();
            let due: Vec<String> = e.timers.lock().unwrap().iter().filter(|t| t.resume_at <= ts).map(|t| t.mac.clone()).collect();
            for mac in due {
                if !enabled() { break; }
                match e.apply_with_source(&mac, "unpause", "timer").await {
                    Ok(()) => {
                        log(format!("timer: resumed {mac}"));
                        notify(json!({ "mac": mac, "action": "unpause", "error": Value::Null }));
                    }
                    Err(x) => log(format!("timer: resume {mac} failed, will retry: {x}")),
                }
            }

            let local = chrono::Local::now();
            let now = local.format("%H:%M").to_string();
            if now != last {
                last = now.clone();
                let today = local.weekday().num_days_from_sunday() as u8;
                for sc in e.schedules().into_iter().filter(|x| x.enabled && x.time == now && (x.days.is_empty() || x.days.contains(&today))) {
                    if !enabled() { break; }
                    let label = sc.name.as_deref().filter(|s| !s.is_empty()).map(|n| format!("schedule ({n})")).unwrap_or_else(|| format!("schedule ({now})"));
                    let ok = e.apply_with_source(&sc.mac, &sc.action, &label).await;
                    match &ok {
                        Ok(()) => log(format!("schedule {now}: {} {}", sc.action, sc.mac)),
                        Err(x) => log(format!("schedule {now}: {} {} failed: {x}", sc.action, sc.mac)),
                    }
                    notify(json!({ "mac": sc.mac, "action": sc.action, "error": ok.err() }));
                }
            }

            if let Ok(curr) = e.list().await {
                let now_ts = chrono::Utc::now().timestamp();
                if let Some(prev) = &snap {
                    for ev in diff_devices(prev, &curr, now_ts, |m| e.had_recent_action(m)) {
                        if ev.kind == "new_device" {
                            log(format!("new device: {} ({}) {}", ev.name, ev.mac, ev.detail));
                        }
                        e.record_event(ev);
                    }
                }
                snap = Some(curr.into_iter().map(|d| (d.mac, DevSnap { name: d.name, connected: d.connected, paused: d.paused, blocked: d.blocked, ip: d.ip })).collect());
            }
        }
        tokio::time::sleep(Duration::from_secs(20)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_locally_administered_macs() {
        // 2nd hex char in {2,6,a,e} => locally administered (randomized)
        assert!(is_locally_administered_mac("da:a1:19:00:11:22"));
        assert!(is_locally_administered_mac("02:11:22:33:44:55"));
        assert!(is_locally_administered_mac("F6:11:22:33:44:55"));
        assert!(is_locally_administered_mac("3e:11:22:33:44:55"));
        // Real vendor OUIs (bit 1 = 0)
        assert!(!is_locally_administered_mac("00:11:22:33:44:55"));
        assert!(!is_locally_administered_mac("a4:83:e7:11:22:33"));
        assert!(!is_locally_administered_mac("bc:9f:ef:aa:bb:cc"));
        assert!(!is_locally_administered_mac(""));
    }

    #[test]
    fn event_log_caps_and_persists() {
        let dir = std::env::temp_dir().join(format!("tollgate-test-{}", chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)));
        let e = Eero::new(dir.clone());
        for i in 0..(MAX_EVENTS + 10) {
            e.record_event(EventEntry {
                ts: i as i64,
                kind: "connected".into(),
                mac: "00:11:22:33:44:55".into(),
                name: format!("dev-{i}"),
                detail: String::new(),
                is_private: false,
                is_guest: false,
            });
        }
        let got = e.events(MAX_EVENTS);
        assert_eq!(got.len(), MAX_EVENTS);
        assert_eq!(got[0].ts, (MAX_EVENTS + 9) as i64);
        assert_eq!(got.last().unwrap().ts, 10);

        let reloaded = Eero::new(dir.clone());
        assert_eq!(reloaded.events(5).len(), 5);
        assert_eq!(reloaded.events(1)[0].ts, (MAX_EVENTS + 9) as i64);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn diffs_new_device_connect_ip_and_external_unpause() {
        let mut prev = HashMap::new();
        prev.insert("00:11:22:33:44:55".into(), DevSnap {
            name: "Kid-iPad".into(),
            connected: false,
            paused: true,
            blocked: false,
            ip: "192.168.4.20".into(),
        });
        let curr = vec![
            Device {
                mac: "00:11:22:33:44:55".into(),
                name: "Kid-iPad".into(),
                connected: true,
                paused: false,
                blocked: false,
                ip: "192.168.4.99".into(),
                maker: "Apple".into(),
                wired: false,
                resume_at: None,
                is_private: false,
                is_guest: false,
                node: "Hallway".into(),
            },
            Device {
                mac: "da:a1:19:00:11:22".into(),
                name: "iPhone".into(),
                connected: true,
                paused: false,
                blocked: false,
                ip: "192.168.4.101".into(),
                maker: "".into(),
                wired: false,
                resume_at: None,
                is_private: true,
                is_guest: false,
                node: "Bedroom".into(),
            },
        ];
        let evs = diff_devices(&prev, &curr, 1000, |_| false);
        let kinds: Vec<&str> = evs.iter().map(|e| e.kind.as_str()).collect();
        assert_eq!(kinds, vec!["connected", "ip_changed", "unpaused", "new_device"]);
        assert!(evs[3].is_private);
        assert!(evs[3].detail.contains("Random MAC"));
    }
}
