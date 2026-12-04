//! FastRustDesk 1.6.0: client side of FastRDServer's device API.
//!
//! FastRDServer 1.6.0 implements the endpoints the upstream client already calls
//! (`/api/heartbeat`, `/api/sysinfo`, `/api/audit/*`) on the account API port, and
//! adds `/api/fast/*`. Its port is plain HTTP, so integrity comes from signatures:
//!
//! * requests are signed with this device's own key -- the pair whose public half
//!   it registered with the rendezvous server through `RegisterPk`;
//! * heartbeat answers are signed with the server key, verified against the `key`
//!   option every client already has. An answer that fails is not acted on.
//!
//! Message formats are shared with the server (`src/fast.rs` there) and must stay
//! byte-identical. Design: FastRustDesk-DESIGN-v1.6.md, section 2.

use hbb_common::tokio;
use hbb_common::{
    config::{Config, LocalConfig},
    log,
    sodiumoxide::crypto::{hash::sha256, sign},
    ResultType,
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr},
    sync::Mutex,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// Accept a server answer at most this far from our clock.
const MAX_SKEW_SECS: i64 = 300;
const CAPS_OK_TTL: Duration = Duration::from_secs(3600);
const CAPS_FAIL_TTL: Duration = Duration::from_secs(600);

/// The only `strategy.config_options` a FastRDServer heartbeat may set. Even a
/// correctly signed answer cannot touch passwords, approval mode and the like, so
/// a leaked server key cannot be turned into control over every device.
pub const ALLOWED_REMOTE_OPTIONS: &[&str] = &[OPT_BLACKLIST_IDS, OPT_BLACKLIST_IPS];
pub const OPT_BLACKLIST_IDS: &str = "fast-blacklist-ids";
pub const OPT_BLACKLIST_IPS: &str = "fast-blacklist-ips";
pub const OPT_WAKE_PROXY: &str = "fast-wake-proxy";

#[derive(Clone, Debug, Default)]
pub struct Caps {
    pub api: i64,
    pub features: Vec<String>,
}

impl Caps {
    pub fn has(&self, f: &str) -> bool {
        self.features.iter().any(|x| x == f)
    }
}

lazy_static::lazy_static! {
    /// (base url, probe result, when). `None` result = not a FastRDServer >= 1.6.
    static ref CAPS: Mutex<Option<(String, Option<Caps>, Instant)>> = Default::default();
    /// Wake commands this device ran as a proxy, reported on the next heartbeat.
    static ref WAKE_RESULTS: Mutex<Vec<Value>> = Default::default();
    static ref WAKE_SEEN: Mutex<HashMap<String, Instant>> = Default::default();
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or_default()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn request_message(method: &str, path: &str, ts: &str, body: &[u8]) -> Vec<u8> {
    format!(
        "FRD1Q\n{}\n{}\n{}\n{}",
        method,
        path,
        ts,
        hex(&sha256::hash(body).0)
    )
    .into_bytes()
}

pub fn response_message(path: &str, ts: &str, body: &[u8]) -> Vec<u8> {
    format!("FRD1R\n{}\n{}\n{}", path, ts, hex(&sha256::hash(body).0)).into_bytes()
}

/// 1.8 (D13): a response bound to the request's device id and nonce.
pub fn response_message_v2(
    path: &str,
    ts: &str,
    device_id: &str,
    nonce: &str,
    body: &[u8],
) -> Vec<u8> {
    format!(
        "FRD2R\n{}\n{}\n{}\n{}\n{}",
        path,
        ts,
        device_id,
        nonce,
        hex(&sha256::hash(body).0)
    )
    .into_bytes()
}

/// 32 lowercase hex chars (16 random bytes) for `X-Fast-Nonce`.
pub fn new_nonce() -> String {
    hex(&hbb_common::sodiumoxide::randombytes::randombytes(16))
}

/// The account API base this device talks to, derived the same way upstream
/// derives it (explicit `api-server`, else rendezvous host with port - 2). Empty
/// for the public RustDesk servers.
pub fn base_url() -> String {
    let url = crate::common::get_api_server(
        Config::get_option("api-server"),
        Config::get_option("custom-rendezvous-server"),
    );
    if url.is_empty() || crate::is_public(&url) {
        return "".to_owned();
    }
    url
}

fn path_of(url: &str) -> String {
    url::Url::parse(url)
        .map(|u| u.path().to_owned())
        .unwrap_or_default()
}

fn base_of(url: &str) -> String {
    match url.find("/api/") {
        Some(i) => url[..i].to_owned(),
        None => url.trim_end_matches('/').to_owned(),
    }
}

/// Cached capabilities for `base`, probing if unknown or stale.
pub async fn caps_for(base: &str) -> Option<Caps> {
    if base.is_empty() {
        return None;
    }
    {
        let c = CAPS.lock().unwrap();
        if let Some((b, caps, at)) = c.as_ref() {
            let ttl = if caps.is_some() {
                CAPS_OK_TTL
            } else {
                CAPS_FAIL_TTL
            };
            if b == base && at.elapsed() < ttl {
                return caps.clone();
            }
        }
    }
    let caps = probe(base).await;
    if let Some(c) = &caps {
        note_rdv_proof(c.features.iter().any(|f| f == "p1"));
    }
    match &caps {
        Some(c) => log::info!(
            "fast_api: {base} is FastRDServer api={} {:?}",
            c.api,
            c.features
        ),
        None => log::info!("fast_api: {base} is not a FastRDServer >= 1.6 (device API off)"),
    }
    *CAPS.lock().unwrap() = Some((base.to_owned(), caps.clone(), Instant::now()));
    caps
}

/// D19 step 2: follow the server's signed caps. Sessions signed in before the
/// server took proofs switch to them here; a server without `p1` (rolled back)
/// gets the raw rdv token again rather than proofs it cannot read.
fn note_rdv_proof(supported: bool) {
    use super::fast_auth::{OPT_RDV_PROOF, OPT_RDV_TOKEN};
    let want = if supported && !LocalConfig::get_option(OPT_RDV_TOKEN).is_empty() { "p1" } else { "" };
    if LocalConfig::get_option(OPT_RDV_PROOF) != want {
        LocalConfig::set_option_fresh(OPT_RDV_PROOF.to_owned(), want.to_owned());
        log::info!("fast_api: signalling proofs {}", if want.is_empty() { "off" } else { "on" });
    }
}

/// Drop the cached capabilities so the next `caps_for` probes again (1.7.0: a
/// server upgraded in the last hour would otherwise go unnoticed that long).
pub fn forget_caps() {
    *CAPS.lock().unwrap() = None;
}

async fn probe(base: &str) -> Option<Caps> {
    let url = format!("{base}/api/fast/caps");
    let client = match super::create_api_client_async(&url) {
        Ok(c) => c,
        Err(e) => {
            log::warn!("fast_api: no API client: {e}");
            return None;
        }
    };
    let resp = client
        .get(&url)
        .timeout(Duration::from_secs(8))
        .send()
        .await
        .map_err(|e| log::debug!("fast_api: caps probe failed: {e}"))
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let (rts, rsig) = sig_headers(resp.headers());
    let body = resp.bytes().await.ok()?;
    parse_caps(&rts, &rsig, &body, verify_server)
}

/// 1.8 (D13): caps count only when signed (FRD1R) by the configured server key,
/// so a forged answer cannot claim or deny FastRDServer features.
fn parse_caps(
    ts: &str,
    sig: &str,
    body: &[u8],
    verify: impl Fn(&str, &str, &str, &[u8]) -> bool,
) -> Option<Caps> {
    if !verify("/api/fast/caps", ts, sig, body) {
        log::warn!("fast_api: caps answer is not signed by the server key, ignored");
        return None;
    }
    let v: Value = serde_json::from_slice(body).ok()?;
    if v["server"].as_str() != Some("FastRDServer") {
        return None;
    }
    let api = v["api"].as_i64().unwrap_or(0);
    if api < 2 {
        return None;
    }
    Some(Caps {
        api,
        features: v["features"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(|s| s.to_owned()))
                    .collect()
            })
            .unwrap_or_default(),
    })
}

/// Does `url` (any endpoint under the account API) belong to a FastRDServer that
/// offers `feature`?
pub async fn is_fast_url(url: &str, feature: &str) -> bool {
    caps_for(&base_of(url))
        .await
        .map(|c| c.has(feature))
        .unwrap_or(false)
}

pub struct SignedResponse {
    pub status: u16,
    pub body: String,
    /// Whether the answer carried a valid server signature.
    pub verified: bool,
}

/// `(X-Fast-Id, X-Fast-Ts, X-Fast-Sig)` for a request signed with this device's key.
pub fn sign_request(method: &str, path: &str, body: &[u8]) -> ResultType<(String, String, String)> {
    let kp = Config::get_key_pair();
    let sk = sign::SecretKey::from_slice(&kp.0)
        .ok_or_else(|| hbb_common::anyhow::anyhow!("no device key"))?;
    let ts = now_secs().to_string();
    let sig = sign::sign_detached(&request_message(method, path, &ts, body), &sk);
    Ok((Config::get_id(), ts, crate::encode64(sig.to_bytes())))
}

fn sig_headers(h: &reqwest::header::HeaderMap) -> (String, String) {
    let get = |k: &str| {
        h.get(k)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned()
    };
    (get("x-fast-ts"), get("x-fast-sig"))
}

/// Signed GET (1.7.0 update download), optionally resuming at `from` bytes.
/// The payload is checked against the signed release manifest, not here.
pub async fn get_signed(url: &str, from: u64) -> ResultType<reqwest::Response> {
    let (id, ts, sig) = sign_request("GET", &path_of(url), b"")?;
    let client = super::create_api_client_async(url)?;
    let mut rb = client
        .get(url)
        .header("X-Fast-Id", id)
        .header("X-Fast-Ts", ts)
        .header("X-Fast-Sig", sig)
        .timeout(Duration::from_secs(3600));
    if from > 0 {
        rb = rb.header("Range", format!("bytes={from}-"));
    }
    Ok(rb.send().await?)
}

/// POST `body` to `url` with this device's signature.
pub async fn post_signed(url: &str, body: String) -> ResultType<SignedResponse> {
    let path = path_of(url);
    let (id, ts, sig) = sign_request("POST", &path, body.as_bytes())?;
    let nonce = new_nonce();
    let client = super::create_api_client_async(url)?;
    let resp = client
        .post(url)
        .header("Content-Type", "application/json")
        .header("X-Fast-Id", &id)
        .header("X-Fast-Ts", ts)
        .header("X-Fast-Sig", sig)
        .header("X-Fast-Nonce", &nonce)
        .body(body)
        .timeout(Duration::from_secs(15))
        .send()
        .await?;
    let status = resp.status().as_u16();
    let (rts, rsig) = sig_headers(resp.headers());
    let sig_v = resp
        .headers()
        .get("x-fast-sig-v")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let body = resp.text().await?;
    // 1.8 (D13): only an answer bound to this request (FRD2R) is trusted.
    let verified =
        sig_v == "2" && verify_server_v2(&path, &rts, &id, &nonce, &rsig, body.as_bytes());
    Ok(SignedResponse {
        status,
        body,
        verified,
    })
}

/// Check a server answer against the configured `key`. No key means no trust:
/// the public RustDesk key would not match our server anyway.
pub fn verify_server(path: &str, ts: &str, sig_b64: &str, body: &[u8]) -> bool {
    let key = Config::get_option("key");
    if key.is_empty() || ts.is_empty() || sig_b64.is_empty() {
        return false;
    }
    let Ok(t) = ts.parse::<i64>() else {
        return false;
    };
    if (now_secs() - t).abs() > MAX_SKEW_SECS {
        log::warn!(
            "fast_api: server answer timestamp off by {} s",
            now_secs() - t
        );
        return false;
    }
    verify_with(&key, path, ts, sig_b64, body)
}

pub fn verify_with(key_b64: &str, path: &str, ts: &str, sig_b64: &str, body: &[u8]) -> bool {
    verify_message(key_b64, sig_b64, &response_message(path, ts, body))
}

fn verify_message(key_b64: &str, sig_b64: &str, msg: &[u8]) -> bool {
    let Some(pk) = crate::common::get_rs_pk(key_b64) else {
        return false;
    };
    let Ok(sig) = crate::decode64(sig_b64) else {
        return false;
    };
    let Ok(sig) = sign::Signature::from_bytes(&sig) else {
        return false;
    };
    sign::verify_detached(&sig, msg, &pk)
}

fn ts_fresh(ts: &str) -> bool {
    let Ok(t) = ts.parse::<i64>() else {
        return false;
    };
    if (now_secs() - t).abs() > MAX_SKEW_SECS {
        log::warn!(
            "fast_api: server answer timestamp off by {} s",
            now_secs() - t
        );
        return false;
    }
    true
}

/// FRD2R check against the configured `key`.
pub fn verify_server_v2(
    path: &str,
    ts: &str,
    device_id: &str,
    nonce: &str,
    sig_b64: &str,
    body: &[u8],
) -> bool {
    let key = Config::get_option("key");
    if key.is_empty() || sig_b64.is_empty() || nonce.is_empty() || !ts_fresh(ts) {
        return false;
    }
    verify_with_v2(&key, path, ts, device_id, nonce, sig_b64, body)
}

pub fn verify_with_v2(
    key_b64: &str,
    path: &str,
    ts: &str,
    device_id: &str,
    nonce: &str,
    sig_b64: &str,
    body: &[u8],
) -> bool {
    verify_message(
        key_b64,
        sig_b64,
        &response_message_v2(path, ts, device_id, nonce, body),
    )
}

/// Keep only the options a FastRDServer may set remotely.
pub fn filter_remote_options(opts: &mut HashMap<String, String>) {
    let before = opts.len();
    opts.retain(|k, _| ALLOWED_REMOTE_OPTIONS.contains(&k.as_str()));
    if opts.len() != before {
        log::warn!(
            "fast_api: ignored {} option(s) a server answer tried to set",
            before - opts.len()
        );
    }
}

// ------------------------------------------------------------------ sysinfo extras

/// Hardware MACs only: locally administered addresses (second-lowest bit of the
/// first octet) are virtual adapters, VPN taps and randomised Wi-Fi addresses.
pub fn usable_mac(mac: &str) -> bool {
    let h: String = mac.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    if h.len() != 12 || h.chars().all(|c| c == '0') {
        return false;
    }
    u8::from_str_radix(&h[0..2], 16)
        .map(|b| b & 0x02 == 0)
        .unwrap_or(false)
}

const SKIP_IF_PREFIX: &[&str] = &[
    "lo", "utun", "awdl", "llw", "bridge", "vmnet", "vboxnet", "docker", "veth", "tap", "tun",
    "zt", "ap", "anpi", "gif", "stf",
];

/// macOS: device -> (hardware port name, MAC) from `networksetup`. default-net
/// 0.14 reads the link-layer address wrongly on macOS (en0 came back as
/// 07:00:06:03:06:00 on a Mac, 2026-11-29) and reports Wi-Fi as Ethernet, so
/// both come from here instead. Cached, since it shells out.
#[cfg(target_os = "macos")]
fn hardware_ports() -> HashMap<String, (String, String)> {
    lazy_static::lazy_static! {
        static ref CACHE: Mutex<Option<(HashMap<String, (String, String)>, Instant)>> = Default::default();
    }
    if let Some((m, at)) = CACHE.lock().unwrap().as_ref() {
        if at.elapsed() < Duration::from_secs(3600) {
            return m.clone();
        }
    }
    let mut map = HashMap::new();
    if let Ok(out) = std::process::Command::new("/usr/sbin/networksetup")
        .arg("-listallhardwareports")
        .output()
    {
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        let (mut port, mut dev) = (String::new(), String::new());
        for line in text.lines() {
            if let Some(p) = line.strip_prefix("Hardware Port: ") {
                port = p.trim().to_owned();
                dev.clear();
            } else if let Some(d) = line.strip_prefix("Device: ") {
                dev = d.trim().to_owned();
            } else if let Some(m) = line.strip_prefix("Ethernet Address: ") {
                if !dev.is_empty() {
                    map.insert(dev.clone(), (port.clone(), m.trim().to_lowercase()));
                }
            }
        }
    }
    *CACHE.lock().unwrap() = Some((map.clone(), Instant::now()));
    map
}

fn is_wired(i: &default_net::Interface) -> bool {
    #[cfg(target_os = "macos")]
    {
        return hardware_ports()
            .get(&i.name)
            .map(|(port, _)| !(port.contains("Wi-Fi") || port.contains("AirPort")))
            .unwrap_or(false);
    }
    #[cfg(target_os = "linux")]
    {
        return !std::path::Path::new(&format!("/sys/class/net/{}/wireless", i.name)).exists();
    }
    #[allow(unreachable_code)]
    {
        use default_net::interface::InterfaceType;
        matches!(
            i.if_type,
            InterfaceType::Ethernet
                | InterfaceType::GigabitEthernet
                | InterfaceType::FastEthernetT
                | InterfaceType::FastEthernetFx
        )
    }
}

/// `[{mac, ipv4, prefix, wired}]` for physical-looking, configured interfaces.
pub fn collect_nics() -> Vec<Value> {
    let mut out = Vec::new();
    for i in default_net::get_interfaces() {
        let lname = i.name.to_lowercase();
        if SKIP_IF_PREFIX.iter().any(|p| lname.starts_with(p)) {
            continue;
        }
        #[cfg(target_os = "macos")]
        let mac = hardware_ports().get(&i.name).map(|(_, m)| m.clone());
        #[cfg(not(target_os = "macos"))]
        let mac = i.mac_addr.as_ref().map(|m| m.to_string().to_lowercase());
        let Some(mac) = mac else {
            continue;
        };
        if !usable_mac(&mac) {
            continue;
        }
        let Some(v4) = i
            .ipv4
            .iter()
            .find(|n| !n.addr.is_loopback() && !n.addr.is_link_local())
        else {
            continue;
        };
        out.push(json!({
            "mac": mac,
            "ipv4": v4.addr.to_string(),
            "prefix": v4.prefix_len,
            "wired": is_wired(&i),
            "name": i.name,
        }));
    }
    out
}

/// Best-effort "can this machine be woken" hints (design 3.2).
pub fn wol_hint(nics: &[Value]) -> Value {
    let wired = nics.iter().any(|n| n["wired"].as_bool().unwrap_or(false));
    let mut v = json!({ "wired": wired });
    #[cfg(target_os = "macos")]
    if let Ok(out) = std::process::Command::new("/usr/bin/pmset")
        .arg("-g")
        .output()
    {
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        if let Some(line) = text.lines().find(|l| l.trim_start().starts_with("womp")) {
            v["magic"] = json!(line.split_whitespace().nth(1) == Some("1"));
        }
    }
    #[cfg(windows)]
    {
        v["magic"] = windows_magic_packet();
    }
    v
}

#[cfg(windows)]
fn windows_magic_packet() -> Value {
    // P0 ④: Get-NetAdapterPowerManagement exposes WakeOnMagicPacket. PowerShell is
    // slow to start, so cache for six hours.
    lazy_static::lazy_static! {
        static ref CACHE: Mutex<Option<(Value, Instant)>> = Default::default();
    }
    if let Some((v, at)) = CACHE.lock().unwrap().as_ref() {
        if at.elapsed() < Duration::from_secs(6 * 3600) {
            return v.clone();
        }
    }
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let v = std::process::Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "(Get-NetAdapter -Physical | ? Status -eq Up | Get-NetAdapterPowerManagement -ErrorAction SilentlyContinue | ? WakeOnMagicPacket -eq 'Enabled' | Measure-Object).Count",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()
        .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse::<i64>().ok())
        .map(|n| json!(n > 0))
        .unwrap_or(Value::Null);
    *CACHE.lock().unwrap() = Some((v.clone(), Instant::now()));
    v
}

pub fn fast_caps() -> Vec<&'static str> {
    let mut v = Vec::new();
    if Config::get_option(OPT_WAKE_PROXY) != "N" {
        v.push("wake_proxy");
    }
    v
}

// ------------------------------------------------------------------ wake proxy

pub fn take_wake_results() -> Vec<Value> {
    std::mem::take(&mut *WAKE_RESULTS.lock().unwrap())
}

/// Put results back when the heartbeat carrying them failed.
pub fn requeue_wake_results(mut v: Vec<Value>) {
    if v.is_empty() {
        return;
    }
    let mut r = WAKE_RESULTS.lock().unwrap();
    v.append(&mut r);
    *r = v;
}

/// Directed broadcast for `ip/prefix`, e.g. 192.168.1.255 for 192.168.1.81/24.
pub fn directed_broadcast(ip: Ipv4Addr, prefix: u8) -> Ipv4Addr {
    let p = prefix.min(32) as u32;
    let host = if p == 32 { 0 } else { u32::MAX >> p };
    Ipv4Addr::from(u32::from(ip) | host)
}

fn same_subnet(a: Ipv4Addr, b: Ipv4Addr, prefix: u8) -> bool {
    let p = prefix.min(32) as u32;
    if p == 0 {
        return false;
    }
    let mask = u32::MAX.checked_shl(32 - p).unwrap_or(0);
    (u32::from(a) & mask) == (u32::from(b) & mask)
}

/// Run wake commands from a verified heartbeat answer, off the heartbeat task.
pub fn run_wake_commands(cmds: Vec<Value>) {
    if Config::get_option(OPT_WAKE_PROXY) == "N" {
        let mut r = WAKE_RESULTS.lock().unwrap();
        for c in cmds {
            r.push(json!({"task": c["task"], "sent": 0, "error": "proxy disabled"}));
        }
        return;
    }
    std::thread::spawn(move || {
        for c in cmds {
            let task = c["task"].as_str().unwrap_or("").to_owned();
            {
                let mut seen = WAKE_SEEN.lock().unwrap();
                seen.retain(|_, t| t.elapsed() < Duration::from_secs(600));
                if seen.insert(task.clone(), Instant::now()).is_some() {
                    continue;
                }
            }
            let (sent, err) = send_magic(&c);
            log::info!("fast_api: wake task {task}: sent {sent} packet(s) {err}");
            WAKE_RESULTS
                .lock()
                .unwrap()
                .push(json!({"task": task, "sent": sent, "error": err}));
        }
    });
}

fn send_magic(c: &Value) -> (i64, String) {
    let macs: Vec<wol::MacAddr> = c["macs"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|m| m.as_str())
                .filter_map(|m| m.replace('-', ":").parse().ok())
                .collect()
        })
        .unwrap_or_default();
    if macs.is_empty() {
        return (0, "no usable MAC".to_owned());
    }
    let targets: Vec<(Ipv4Addr, u8)> = c["subnets"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|s| {
                    Some((
                        s["ip"].as_str()?.parse().ok()?,
                        s["prefix"].as_u64().unwrap_or(24) as u8,
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    // Local interfaces that sit in one of the target's subnets.
    let mut routes: Vec<(Ipv4Addr, Ipv4Addr)> = Vec::new(); // (bind, broadcast)
    for i in default_net::get_interfaces() {
        for n in &i.ipv4 {
            if n.addr.is_loopback() {
                continue;
            }
            if targets
                .iter()
                .any(|(t, p)| same_subnet(n.addr, *t, (*p).min(n.prefix_len)))
            {
                routes.push((n.addr, directed_broadcast(n.addr, n.prefix_len)));
            }
        }
    }
    let mut sent = 0;
    let mut last_err = String::new();
    for round in 0..3 {
        for mac in &macs {
            let attempts: Vec<(Option<IpAddr>, Option<IpAddr>)> = if routes.is_empty() {
                vec![(None, None)]
            } else {
                routes
                    .iter()
                    .flat_map(|(bind, bc)| {
                        [
                            (None, Some(IpAddr::V4(*bind))),
                            (Some(IpAddr::V4(*bc)), Some(IpAddr::V4(*bind))),
                        ]
                    })
                    .collect()
            };
            for (bc, bind) in attempts {
                match wol::send_wol(*mac, bc, bind) {
                    Ok(_) => sent += 1,
                    Err(e) => last_err = e.to_string(),
                }
            }
        }
        if round < 2 {
            std::thread::sleep(Duration::from_secs(1));
        }
    }
    (sent, if sent > 0 { String::new() } else { last_err })
}

// ------------------------------------------------------------------ user API (UI)

/// For the Flutter UI (flutter_ffi.rs `main_get_common("fast-user-api:<json>")`):
/// one call to FastRDServer's `/api/fast/*` with the signed-in account's token.
/// `req` = `{"method":"GET"|"POST","path":"/api/fast/...","body":{...}}`. Answers
/// `{"status":n,"body":...}` or `{"error":{"code":..,"detail":..}}` (1.8, D17:
/// the UI shows a translated message for `code` and only logs `detail`, which
/// may contain the server URL). Paths outside `/api/fast/` are refused, so this
/// cannot be turned into a general HTTP client.
pub async fn user_api(req: &str) -> Value {
    let v: Value = match serde_json::from_str(req) {
        Ok(v) => v,
        Err(e) => return api_error("bad_request", &e.to_string()),
    };
    let method = v["method"].as_str().unwrap_or("GET").to_uppercase();
    let path = v["path"].as_str().unwrap_or("");
    if !path.starts_with("/api/fast/") || path.contains("..") {
        return api_error("forbidden", "path not allowed");
    }
    let base = base_url();
    if caps_for(&base).await.is_none() {
        return api_error("fast_api_unavailable", "");
    }
    let token = hbb_common::config::LocalConfig::get_option("access_token");
    if token.is_empty() {
        return api_error("not_logged_in", "");
    }
    let url = format!("{base}{path}");
    let client = match super::create_api_client_async(&url) {
        Ok(c) => c,
        Err(e) => return api_error("transport", &e.to_string()),
    };
    let rb = if method == "POST" {
        client
            .post(&url)
            .header("Content-Type", "application/json")
            .body(v["body"].to_string())
    } else {
        client.get(&url)
    };
    match rb
        .header("Authorization", format!("Bearer {token}"))
        .timeout(Duration::from_secs(15))
        .send()
        .await
    {
        Ok(r) => {
            let status = r.status().as_u16();
            let text = r.text().await.unwrap_or_default();
            let body = serde_json::from_str::<Value>(&text).unwrap_or(Value::String(text));
            json!({"status": status, "body": body})
        }
        Err(e) => api_error(if e.is_timeout() || e.is_connect() { "offline" } else { "transport" }, &e.to_string()),
    }
}

/// D17: the one error shape `user_api` answers itself.
fn api_error(code: &str, detail: &str) -> Value {
    json!({"error": {"code": code, "detail": detail}})
}

/// D17 / D19 step 2: probe the server once from the UI process. On Windows the
/// `--server` runs as SYSTEM and records `fast-rdv-proof` in SYSTEM's config,
/// so a window signed in before proofs existed would never switch to them.
pub fn refresh_caps_in_background() {
    std::thread::spawn(|| {
        let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
            return;
        };
        rt.block_on(async {
            let base = base_url();
            if !base.is_empty() {
                caps_for(&base).await;
            }
        });
    });
}

/// D17: what the update card should say when the device API is not usable,
/// without probing (the `--server` probes on its own schedule). "" = fine or
/// not known yet.
pub fn unavailable_reason() -> &'static str {
    let base = base_url();
    if base.is_empty() {
        return "no_server";
    }
    match CAPS.lock().unwrap().as_ref() {
        Some((b, None, _)) if *b == base => "not_fast",
        Some((b, Some(c), _)) if *b == base && !c.features.iter().any(|f| f == "update") => "disabled",
        _ => "",
    }
}

// ------------------------------------------------------------------ account binding

/// 1.8 (D12): monotonic per device. Written by the process that owns this
/// LocalConfig (the UI on desktop, the app on Android); `--server` reads the file.
pub const OPT_BIND_SEQ: &str = "fast-bind-seq";
/// r2: `"<bind|unbind>|<seq>"`, written before the bind call and replayed on the
/// heartbeat until the server's stored seq reaches it.
pub const OPT_BIND_PENDING: &str = "fast-bind-pending";
/// Furthest a seq may run ahead of the clock (the server rejects > 1 day).
const MAX_SEQ_AHEAD: u64 = 3600;

#[derive(Clone, Debug, PartialEq)]
pub struct PendingBind {
    pub action: String,
    pub seq: u64,
}

impl PendingBind {
    pub fn parse(s: &str) -> Option<Self> {
        let (action, seq) = s.trim().split_once('|')?;
        if action != "bind" && action != "unbind" {
            return None;
        }
        Some(Self {
            action: action.to_owned(),
            seq: seq.parse().ok().filter(|s| *s > 0)?,
        })
    }

    pub fn encode(&self) -> String {
        format!("{}|{}", self.action, self.seq)
    }
}

lazy_static::lazy_static! {
    /// `--server`: the last bind handed over by the UI (Windows' SYSTEM service
    /// cannot read the UI's LocalConfig), with the token for a "bind".
    static ref BIND_MEM: Mutex<Option<(PendingBind, zeroize::Zeroizing<String>)>> = Default::default();
}
/// Highest seq the server confirmed storing (`bind_seq_stored`).
static BIND_ACKED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn current_bind_seq() -> u64 {
    LocalConfig::get_option_from_file(OPT_BIND_SEQ)
        .parse()
        .unwrap_or(0)
}

/// Unix time as a floor keeps the sequence ahead of the server's stored maximum
/// even if this LocalConfig was reset; the ceiling keeps a bad value from
/// running into the server's sanity limit.
fn next_seq(last: u64, now: u64) -> u64 {
    last.saturating_add(1).max(now).min(now + MAX_SEQ_AHEAD)
}

/// Owner process: allocate the next seq and record the pending intent, both
/// persisted before the request is sent.
fn begin_bind(action: &str) -> PendingBind {
    let last = LocalConfig::get_option(OPT_BIND_SEQ).parse().unwrap_or(0);
    let p = PendingBind {
        action: action.to_owned(),
        seq: next_seq(last, now_secs().max(0) as u64),
    };
    LocalConfig::set_option_fresh(OPT_BIND_SEQ.to_owned(), p.seq.to_string());
    LocalConfig::set_option_fresh(OPT_BIND_PENDING.to_owned(), p.encode());
    p
}

/// Owner process: drop the pending record once the server has stored its seq.
fn clear_pending_if_acked(stored: u64) {
    if let Some(p) = PendingBind::parse(&LocalConfig::get_option(OPT_BIND_PENDING)) {
        if stored >= p.seq {
            LocalConfig::set_option_fresh(OPT_BIND_PENDING.to_owned(), String::new());
        }
    }
}

/// `bind_seq_stored` from a signed heartbeat answer or a bind response.
pub fn note_bind_stored(stored: u64) {
    BIND_ACKED.fetch_max(stored, std::sync::atomic::Ordering::SeqCst);
    // Single process: the heartbeat runs where the LocalConfig is owned. On
    // desktop, `--server` must not write the UI's file (it would store its own
    // stale copy over it); the UI clears it from the FastBind answer.
    #[cfg(target_os = "android")]
    clear_pending_if_acked(stored);
}

/// The binding part of a heartbeat: `(bind_action, bind_seq, account_token)`.
fn choose_heartbeat_bind(
    file_pending: Option<PendingBind>,
    mem_pending: Option<PendingBind>,
    acked: u64,
    file_seq: u64,
) -> (Option<PendingBind>, u64) {
    let p = match (file_pending, mem_pending) {
        (Some(a), Some(b)) => Some(if b.seq > a.seq { b } else { a }),
        (a, b) => a.or(b),
    }
    .filter(|p| p.seq > acked);
    match p {
        Some(p) => {
            let seq = p.seq;
            (Some(p), seq)
        }
        None => (None, file_seq),
    }
}

/// Fields the heartbeat adds for r2: `bind_action` only while an intent is
/// unacknowledged, `bind_seq`, and `account_token` (empty for an unbind).
pub fn heartbeat_bind_fields() -> (Option<String>, u64, String) {
    let mem = BIND_MEM.lock().unwrap().clone();
    let file_pending = PendingBind::parse(&LocalConfig::get_option_from_file(OPT_BIND_PENDING));
    let (p, seq) = choose_heartbeat_bind(
        file_pending,
        mem.as_ref().map(|(p, _)| p.clone()),
        BIND_ACKED.load(std::sync::atomic::Ordering::SeqCst),
        current_bind_seq(),
    );
    match p {
        Some(p) if p.action == "unbind" => (Some(p.action), seq, String::new()),
        Some(p) => {
            let token = match &mem {
                Some((m, t)) if m.seq == p.seq => t.to_string(),
                _ => LocalConfig::get_option_from_file("access_token"),
            };
            (Some(p.action), seq, token)
        }
        None => (None, seq, LocalConfig::get_option_from_file("access_token")),
    }
}

fn bind_body(action: &str, token: &str, seq: u64) -> String {
    let token = if action == "bind" { token } else { "" };
    json!({"account_token": token, "action": action, "seq": seq}).to_string()
}

/// `bind_seq_stored` of a 200 or 409 `/api/fast/bind` answer.
fn stored_seq_of(body: &str) -> Option<u64> {
    serde_json::from_str::<Value>(body).ok()?["bind_seq_stored"].as_u64()
}

/// Device-signed `POST /api/fast/bind`, in the process holding the device key.
/// Answers `(bound, bind_seq_stored)`.
pub async fn bind(action: &str, token: &str, seq: u64) -> ResultType<(bool, u64)> {
    if action != "bind" && action != "unbind" {
        hbb_common::bail!("bad bind action");
    }
    {
        let mut m = BIND_MEM.lock().unwrap();
        if m.as_ref().map(|(p, _)| p.seq < seq).unwrap_or(true) {
            let p = PendingBind {
                action: action.to_owned(),
                seq,
            };
            *m = Some((p, zeroize::Zeroizing::new(token.to_owned())));
        }
    }
    let base = base_url();
    if !caps_for(&base)
        .await
        .map(|c| c.has("bind"))
        .unwrap_or(false)
    {
        hbb_common::bail!("server does not offer bind");
    }
    let r = post_signed(
        &format!("{base}/api/fast/bind"),
        bind_body(action, token, seq),
    )
    .await?;
    if !r.verified {
        hbb_common::bail!("bind answer not verified: HTTP {}", r.status);
    }
    let stored = stored_seq_of(&r.body).unwrap_or(0);
    note_bind_stored(stored);
    match r.status {
        200 => {
            let v: Value = serde_json::from_str(&r.body)?;
            Ok((v["bound"].as_bool().unwrap_or(false), stored))
        }
        // Superseded or already applied: report the server's current binding
        // (servers before this field existed answer without it -> unknown, false).
        409 if stored >= seq => {
            let v: Value = serde_json::from_str(&r.body).unwrap_or(Value::Null);
            Ok((v["bound"].as_bool().unwrap_or(false), stored))
        }
        s => hbb_common::bail!("bind refused: HTTP {s}"),
    }
}

fn bind_result_json(r: ResultType<(bool, u64)>, seq: u64) -> String {
    match r {
        Ok((bound, stored)) => {
            clear_pending_if_acked(stored);
            json!({"ok": true, "bound": bound, "seq": seq, "stored": stored})
        }
        // The pending record stays; the heartbeat replays it.
        Err(e) => json!({"error": e.to_string(), "seq": seq}),
    }
    .to_string()
}

/// Desktop UI, after login (`"bind"`) or logout (`"unbind"`): record the intent,
/// then hand it to `--server`, which holds the device key.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
#[hbb_common::tokio::main(flavor = "current_thread")]
pub async fn gui_bind(action: &str) -> String {
    if action != "bind" && action != "unbind" {
        return json!({"error": "bad bind action"}).to_string();
    }
    let token = if action == "bind" {
        LocalConfig::get_option("access_token")
    } else {
        String::new()
    };
    let p = begin_bind(action);
    let r: ResultType<(bool, u64)> = async {
        let mut c = crate::ipc::connect(1000, "").await?;
        c.send_secret(&crate::ipc::Data::FastBind {
            action: p.action.clone(),
            token: crate::ipc::Secret(token),
            seq: p.seq,
        })
        .await?;
        match c.next_timeout(20_000).await? {
            Some(crate::ipc::Data::FastBindResult {
                ok: true,
                bound,
                stored,
                ..
            }) => Ok((bound, stored)),
            Some(crate::ipc::Data::FastBindResult { error, .. }) => hbb_common::bail!(error),
            _ => hbb_common::bail!("no answer"),
        }
    }
    .await;
    bind_result_json(r, p.seq)
}

/// Android: the app process holds the device key and runs the heartbeat itself.
#[cfg(target_os = "android")]
#[hbb_common::tokio::main(flavor = "current_thread")]
pub async fn local_bind(action: &str) -> String {
    if action != "bind" && action != "unbind" {
        return json!({"error": "bad bind action"}).to_string();
    }
    let token = zeroize::Zeroizing::new(if action == "bind" {
        LocalConfig::get_option("access_token")
    } else {
        String::new()
    });
    let p = begin_bind(action);
    bind_result_json(bind(&p.action, &token, p.seq).await, p.seq)
}

// ------------------------------------------------------------------ blacklist

fn list_option(key: &str) -> Vec<String> {
    Config::get_option(key)
        .split(|c: char| c == ',' || c == '\n' || c.is_whitespace())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Design 5.5: the IP list is the real defence (the address is not self-reported).
pub fn ip_blacklisted(ip: IpAddr) -> bool {
    use cidr_utils::cidr::IpCidr;
    let ip = match ip {
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(v6)),
        v4 => v4,
    };
    list_option(OPT_BLACKLIST_IPS)
        .iter()
        .any(|x| IpCidr::from_str(x).map(|c| c.contains(ip)).unwrap_or(false))
}

/// `my_id` is self-reported by the controller; this only stops honest clients.
pub fn id_blacklisted(id: &str) -> bool {
    !id.is_empty() && list_option(OPT_BLACKLIST_IDS).iter().any(|x| x == id)
}

// Manual runtime interop test against a live FastRDServer 1.8 (`#[ignore]`d).
// A child module so it drives the real private bind bookkeeping.
#[cfg(test)]
#[path = "interop_tests.rs"]
mod interop_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signature_roundtrip_matches_server_format() {
        hbb_common::sodiumoxide::init().ok();
        let (pk, sk) = sign::gen_keypair();
        let key = crate::encode64(pk.as_ref());
        let body = br#"{"disconnect":[3]}"#;
        let sig = crate::encode64(
            sign::sign_detached(&response_message("/api/heartbeat", "1700000000", body), &sk)
                .to_bytes(),
        );
        assert!(verify_with(
            &key,
            "/api/heartbeat",
            "1700000000",
            &sig,
            body
        ));
        // Any change to path, time or body breaks it.
        assert!(!verify_with(&key, "/api/sysinfo", "1700000000", &sig, body));
        assert!(!verify_with(
            &key,
            "/api/heartbeat",
            "1700000001",
            &sig,
            body
        ));
        assert!(!verify_with(
            &key,
            "/api/heartbeat",
            "1700000000",
            &sig,
            br#"{"disconnect":[4]}"#
        ));
        let (pk2, _) = sign::gen_keypair();
        assert!(!verify_with(
            &crate::encode64(pk2.as_ref()),
            "/api/heartbeat",
            "1700000000",
            &sig,
            body
        ));
        // Request format: fixed so the server's verifier agrees.
        let m = String::from_utf8(request_message("POST", "/api/audit/conn", "1", b"")).unwrap();
        assert_eq!(m, "FRD1Q\nPOST\n/api/audit/conn\n1\ne3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
    }

    fn signed(sk: &sign::SecretKey, msg: &[u8]) -> String {
        crate::encode64(sign::sign_detached(msg, sk).to_bytes())
    }

    #[test]
    fn caps_must_be_signed() {
        hbb_common::sodiumoxide::init().ok();
        let (pk, sk) = sign::gen_keypair();
        let key = crate::encode64(pk.as_ref());
        let body = br#"{"server":"FastRDServer","api":4,"features":["heartbeat","sig2","bind"]}"#;
        let ts = "1700000000";
        let sig = signed(&sk, &response_message("/api/fast/caps", ts, body));
        let verify = |p: &str, t: &str, s: &str, b: &[u8]| verify_with(&key, p, t, s, b);
        let caps = parse_caps(ts, &sig, body, verify).unwrap();
        assert_eq!(caps.api, 4);
        assert!(caps.has("bind") && caps.has("sig2"));
        // Unsigned, tampered, or signed by another key: not a FastRDServer.
        assert!(parse_caps(ts, "", body, verify).is_none());
        let tampered = br#"{"server":"FastRDServer","api":4,"features":["heartbeat"]}"#;
        assert!(parse_caps(ts, &sig, tampered, verify).is_none());
        let (_, sk2) = sign::gen_keypair();
        let sig2 = signed(&sk2, &response_message("/api/fast/caps", ts, body));
        assert!(parse_caps(ts, &sig2, body, verify).is_none());
    }

    #[test]
    fn frd2r_binds_device_and_nonce() {
        hbb_common::sodiumoxide::init().ok();
        let (pk, sk) = sign::gen_keypair();
        let key = crate::encode64(pk.as_ref());
        let body = br#"{"ok":true,"bound":true}"#;
        let nonce = new_nonce();
        assert_eq!(nonce.len(), 32);
        assert!(nonce
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        assert_ne!(nonce, new_nonce());
        let m = response_message_v2("/api/fast/bind", "1700000000", "123456789", &nonce, body);
        assert!(String::from_utf8(m.clone()).unwrap().starts_with(&format!(
            "FRD2R\n/api/fast/bind\n1700000000\n123456789\n{nonce}\n"
        )));
        let sig = signed(&sk, &m);
        let ok = |id: &str, n: &str, b: &[u8]| {
            verify_with_v2(&key, "/api/fast/bind", "1700000000", id, n, &sig, b)
        };
        assert!(ok("123456789", &nonce, body));
        assert!(!ok("987654321", &nonce, body));
        assert!(!ok("123456789", &new_nonce(), body));
        assert!(!ok("123456789", &nonce, br#"{"ok":true,"bound":false}"#));
        // An FRD1R signature over the same answer is not accepted as FRD2R.
        let v1 = signed(&sk, &response_message("/api/fast/bind", "1700000000", body));
        assert!(!verify_with_v2(
            &key,
            "/api/fast/bind",
            "1700000000",
            "123456789",
            &nonce,
            &v1,
            body
        ));
    }

    #[test]
    fn bind_seq_and_body() {
        assert_eq!(next_seq(0, 1_700_000_000), 1_700_000_000);
        assert_eq!(next_seq(1_700_000_005, 1_700_000_000), 1_700_000_006);
        // Clamped to an hour ahead of the clock.
        assert_eq!(next_seq(u64::MAX, 1_700_000_000), 1_700_003_600);
        assert_eq!(next_seq(1_800_000_000, 1_700_000_000), 1_700_003_600);
        let b: Value = serde_json::from_str(&bind_body("bind", "<tok>", 7)).unwrap();
        assert_eq!(
            b,
            json!({"account_token": "<tok>", "action": "bind", "seq": 7})
        );
        let u: Value = serde_json::from_str(&bind_body("unbind", "<tok>", 8)).unwrap();
        assert_eq!(u["account_token"], "");
        assert_eq!(u["action"], "unbind");
    }

    #[test]
    fn pending_bind_record() {
        let p = PendingBind::parse("unbind|1700000001").unwrap();
        assert_eq!((p.action.as_str(), p.seq), ("unbind", 1_700_000_001));
        assert_eq!(p.encode(), "unbind|1700000001");
        assert!(PendingBind::parse("").is_none());
        assert!(PendingBind::parse("bind|0").is_none());
        assert!(PendingBind::parse("drop|5").is_none());
        assert!(PendingBind::parse("bind|x").is_none());
        assert_eq!(
            stored_seq_of(r#"{"error":"stale_seq","bind_seq_stored":9}"#),
            Some(9)
        );
        assert_eq!(stored_seq_of(r#"{"ok":true,"bound":false}"#), None);
    }

    #[test]
    fn heartbeat_replays_unacknowledged_intent() {
        let pb = |a: &str, s| {
            Some(PendingBind {
                action: a.to_owned(),
                seq: s,
            })
        };
        // Logout race: the unbind rides on every heartbeat until stored.
        assert_eq!(
            choose_heartbeat_bind(pb("unbind", 10), None, 9, 10),
            (pb("unbind", 10), 10)
        );
        assert_eq!(
            choose_heartbeat_bind(pb("unbind", 10), None, 10, 10),
            (None, 10)
        );
        // The newer of the file record and the one handed over by IPC wins.
        assert_eq!(
            choose_heartbeat_bind(pb("bind", 10), pb("unbind", 11), 0, 10),
            (pb("unbind", 11), 11)
        );
        assert_eq!(
            choose_heartbeat_bind(pb("bind", 12), pb("unbind", 11), 0, 12),
            (pb("bind", 12), 12)
        );
        // Nothing pending: current seq, no action (token rules, empty = keep).
        assert_eq!(choose_heartbeat_bind(None, None, 0, 7), (None, 7));
    }

    #[test]
    fn remote_option_allowlist() {
        let mut o: HashMap<String, String> = [
            ("fast-blacklist-ips", "1.2.3.4"),
            ("approve-mode", "click"),
            ("verification-method", "use-permanent-password"),
            ("fast-blacklist-ids", ""),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        filter_remote_options(&mut o);
        let mut keys: Vec<_> = o.keys().cloned().collect();
        keys.sort();
        assert_eq!(keys, vec!["fast-blacklist-ids", "fast-blacklist-ips"]);
    }

    #[test]
    fn mac_and_broadcast() {
        assert!(usable_mac("00:1c:42:12:34:56"));
        assert!(!usable_mac("02:00:5e:10:20:30"));
        assert_eq!(
            directed_broadcast("192.168.1.81".parse().unwrap(), 24),
            "192.168.1.255".parse::<Ipv4Addr>().unwrap()
        );
        assert_eq!(
            directed_broadcast("10.1.2.3".parse().unwrap(), 16),
            "10.1.255.255".parse::<Ipv4Addr>().unwrap()
        );
        assert!(same_subnet(
            "192.168.1.80".parse().unwrap(),
            "192.168.1.81".parse().unwrap(),
            24
        ));
        assert!(!same_subnet(
            "192.168.1.80".parse().unwrap(),
            "192.168.2.240".parse().unwrap(),
            24
        ));
        assert_eq!(base_of("http://h:41114/api/audit/conn"), "http://h:41114");
        assert_eq!(path_of("http://h:41114/api/audit/conn"), "/api/audit/conn");
    }
}
