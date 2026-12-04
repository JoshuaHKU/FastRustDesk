//! FastRustDesk 1.7.0: updates distributed by the self-hosted FastRDServer.
//!
//! Trust (FastRustDesk-DESIGN-v1.7-update.md, section 4): every release carries a
//! manifest signed with an offline *release key*. Its public half is compiled in
//! (env `FAST_RELEASE_PUBKEY` at build time); without it this whole module is
//! inert, which is how the public source ships. The server only stores files, so
//! a compromised server or a man in the middle on the plain-HTTP API port can at
//! worst withhold an update -- never install one. Before anything is installed:
//!
//! 1. the manifest signature checks out against the compiled-in key;
//! 2. platform matches, build is strictly newer (no downgrade/replay), and our
//!    build is at least `min_from_build`;
//! 3. size and sha256 of the downloaded file match the manifest;
//! 4. macOS: the bundle's version/build match, `codesign --verify --deep --strict`
//!    passes, and its designated requirement equals the installed app's (a
//!    different one would cost every device its TCC grants).
//!
//! The privileged half re-checks everything itself on a root-only copy of the
//! file: on macOS the user `--server` downloads and asks the root service over the
//! protected `_service` IPC (like 1.6.0's secure restart); on Windows the
//! `--server` already runs as SYSTEM.
//!
//! Installation reuses upstream's transactional updaters (macOS
//! `update_from_zip_as_root`, Windows `--update`), with one addition: a health
//! check. The new build must complete a heartbeat with the server within
//! `HEALTH_SECS`; it then writes a marker the installer (macOS) or a watchdog
//! task (Windows) waits for, and without it the old build is put back.
//!
//! Triggers: the heartbeat answer's `update_hint` (shown as a banner in the main
//! window), the GUI ("check" / "install"), a controller's push (`update` in the
//! heartbeat answer, no prompt), and the opt-in unattended mode.

use crate::hbbs_http::fast_api;
use hbb_common::{
    bail,
    config::{Config, LocalConfig},
    log,
    sodiumoxide::crypto::{hash::sha256, sign},
    tokio, ResultType,
};
use serde_json::{json, Value};
use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

const PUBKEY: Option<&str> = option_env!("FAST_RELEASE_PUBKEY");
/// Seconds the new build has to reach the server before it is rolled back.
pub const HEALTH_SECS: u32 = 300;

/// Main-window banner and manual checks (default on).
pub const OPT_CHECK: &str = "fast-update-check";
/// Install unattended between 02:00 and 05:00 when idle (default off).
pub const OPT_AUTO: &str = "fast-update-auto";
/// `to|from|unix_ts`, written just before installing, read by the next start.
const OPT_PENDING: &str = "fast-update-pending";
/// A build the user chose to skip; no banner for it.
const OPT_SKIP: &str = "fast-update-skip";
/// `build|unix_ts` of the last failed attempt: no automatic retry for a day.
const OPT_FAILED: &str = "fast-update-failed";

/// The build number (the `+74` in pubspec `1.6.0+74`), set by build.rs.
pub fn build() -> i64 {
    env!("FAST_BUILD").parse().unwrap_or(0)
}

pub fn platform() -> Option<&'static str> {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some("macos-arm64")
    } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        Some("windows-x64")
    } else {
        None
    }
}

fn release_pk() -> Option<sign::PublicKey> {
    let raw = crate::decode64(PUBKEY?.trim()).ok()?;
    sign::PublicKey::from_slice(&raw)
}

/// Built with a release key and for a platform we can update.
pub fn compiled_in() -> bool {
    platform().is_some() && release_pk().is_some()
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or_default()
}

// ------------------------------------------------------------------ manifest

#[derive(Debug, Clone, Default)]
pub struct Manifest {
    pub platform: String,
    pub version: String,
    pub build: i64,
    pub min_from_build: i64,
    pub file: String,
    pub size: u64,
    pub sha256: String,
    pub notes_zh: String,
    pub notes_en: String,
    pub macos_requirement: String,
}

/// Same message as the server and `fastrd-release.py`.
pub fn release_message(manifest: &[u8]) -> Vec<u8> {
    let h: String = sha256::hash(manifest)
        .0
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("FRD1U\n{h}").into_bytes()
}

pub fn verify_with(pk: &sign::PublicKey, manifest: &[u8], sig_b64: &str) -> bool {
    let Ok(sig) = crate::decode64(sig_b64.trim()) else {
        return false;
    };
    let Ok(sig) = sign::Signature::from_bytes(&sig) else {
        return false;
    };
    sign::verify_detached(&sig, &release_message(manifest), pk)
}

fn valid_file_name(f: &str) -> bool {
    !f.is_empty()
        && f.len() <= 128
        && !f.starts_with('.')
        && f.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'+'))
}

pub fn parse_manifest(raw: &[u8]) -> ResultType<Manifest> {
    let v: Value = serde_json::from_slice(raw)?;
    if v["product"].as_str() != Some("FastRustDesk") {
        bail!("not a FastRustDesk manifest");
    }
    let s = |k: &str| v[k].as_str().unwrap_or("").to_owned();
    let m = Manifest {
        platform: s("platform"),
        version: s("version"),
        build: v["build"].as_i64().unwrap_or(0),
        min_from_build: v["min_from_build"].as_i64().unwrap_or(0),
        file: s("file"),
        size: v["size"].as_u64().unwrap_or(0),
        sha256: s("sha256").to_lowercase(),
        notes_zh: s("notes_zh"),
        notes_en: s("notes_en"),
        macos_requirement: s("macos_requirement"),
    };
    if !valid_file_name(&m.file) || m.size == 0 || m.sha256.len() != 64 || m.version.is_empty() {
        bail!("malformed manifest");
    }
    Ok(m)
}

/// Signature, platform and build rules (steps 1 and 2 above).
pub fn verify_release(raw: &[u8], sig: &str, current_build: i64) -> ResultType<Manifest> {
    let Some(pk) = release_pk() else {
        bail!("no release key compiled in");
    };
    if !verify_with(&pk, raw, sig) {
        bail!("release signature invalid");
    }
    let m = parse_manifest(raw)?;
    check_rules(&m, platform().unwrap_or(""), current_build)?;
    Ok(m)
}

fn check_rules(m: &Manifest, platform: &str, current_build: i64) -> ResultType<()> {
    if m.platform != platform {
        bail!("release is for {}, not {}", m.platform, platform);
    }
    if m.build <= current_build {
        bail!(
            "release build {} is not newer than {}",
            m.build,
            current_build
        );
    }
    if current_build < m.min_from_build {
        bail!("this build is too old to update automatically");
    }
    Ok(())
}

fn sha256_file(p: &Path) -> std::io::Result<(String, u64)> {
    use std::io::Read;
    let mut f = std::fs::File::open(p)?;
    let mut st = sha256::State::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut n = 0u64;
    loop {
        let r = f.read(&mut buf)?;
        if r == 0 {
            break;
        }
        st.update(&buf[..r]);
        n += r as u64;
    }
    Ok((
        st.finalize().0.iter().map(|b| format!("{b:02x}")).collect(),
        n,
    ))
}

fn check_file(m: &Manifest, p: &Path) -> ResultType<()> {
    let md = std::fs::symlink_metadata(p)?;
    if !md.file_type().is_file() {
        bail!("download is not a regular file");
    }
    let (h, n) = sha256_file(p)?;
    if n != m.size || h != m.sha256 {
        bail!("download does not match the manifest (size or sha256)");
    }
    Ok(())
}

// ------------------------------------------------------------------ state for the UI

#[derive(Default, Clone)]
struct Available {
    version: String,
    build: i64,
    notes_zh: String,
    notes_en: String,
}

#[derive(Clone)]
struct State {
    /// idle | checking | downloading | waiting | installing | failed | uptodate
    phase: &'static str,
    error: String,
    done: u64,
    total: u64,
    available: Option<Available>,
}

lazy_static::lazy_static! {
    // 1.8 (D16): parking_lot -- a panic elsewhere must not poison the update state.
    static ref STATE: parking_lot::Mutex<State> = parking_lot::Mutex::new(State {
        phase: "idle", error: String::new(), done: 0, total: 0, available: None,
    });
}
static BUSY: AtomicBool = AtomicBool::new(false);

fn set_phase(phase: &'static str, error: &str) {
    let mut s = STATE.lock();
    s.phase = phase;
    s.error = error.to_owned();
}

fn state_json() -> String {
    let s = STATE.lock().clone();
    let skip = LocalConfig::get_option(OPT_SKIP)
        .parse::<i64>()
        .unwrap_or(0);
    let avail = s.available.as_ref().map(|a| {
        json!({"version": a.version, "build": a.build, "notes_zh": a.notes_zh,
               "notes_en": a.notes_en, "skipped": a.build == skip})
    });
    // D17: why updates cannot work here, so the settings card can say so
    // instead of disappearing.
    let reason = if !compiled_in() { "no_pubkey" } else { fast_api::unavailable_reason() };
    json!({
        "enabled": compiled_in(),
        "reason": reason,
        "check": Config::get_option(OPT_CHECK) != "N",
        "auto": Config::get_option(OPT_AUTO) == "Y",
        "version": crate::VERSION,
        "build": build(),
        "installed": is_installed(),
        "service": update_owner_ok(),
        "phase": s.phase,
        "error": s.error,
        "done": s.done,
        "total": s.total,
        "available": avail,
    })
    .to_string()
}

/// 1.9 b106: Windows updates run only in the SYSTEM service's `--server`. With
/// the service stopped ("stop service" deletes it), the main window runs the
/// server in its own process, as the user, and the update cannot run there.
fn update_owner_ok() -> bool {
    #[cfg(windows)]
    {
        crate::platform::is_root()
    }
    #[cfg(not(windows))]
    {
        true
    }
}

const NO_SERVICE: &str =
    "service not running: start the service on this device, or install the update by hand";

fn is_installed() -> bool {
    #[cfg(windows)]
    {
        crate::platform::is_installed()
    }
    #[cfg(not(windows))]
    {
        true
    }
}

// ------------------------------------------------------------------ heartbeat glue

/// Added to the heartbeat body as `fast_update` when the server offers `update`.
pub fn heartbeat_field() -> Option<Value> {
    if !compiled_in() {
        return None;
    }
    Some(json!({"platform": platform(), "build": build(), "version": crate::VERSION}))
}

fn base() -> String {
    fast_api::base_url()
}

/// Called with every verified heartbeat answer from a FastRDServer.
pub fn on_heartbeat(hint: Option<Value>, push: Option<Value>) {
    if !compiled_in() {
        return;
    }
    #[cfg(windows)]
    secure_once();
    let healthy = mark_healthy();
    after_start(healthy);
    if let Some(h) = hint {
        let b = h["build"].as_i64().unwrap_or(0);
        if b > build() && is_installed() && !update_owner_ok() {
            // 1.9 b106: say so once per offered build, so the server's status
            // shows why this device stays behind before anyone clicks.
            static TOLD: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
            if TOLD.swap(b, Ordering::SeqCst) != b {
                log::warn!("fast_update: build {b} offered, but {NO_SERVICE}");
                let from = build();
                std::thread::spawn(move || report_blocking(from, b, "failed", NO_SERVICE));
            }
        }
        if b > build() {
            let known = STATE.lock().available.as_ref().map(|a| a.build) == Some(b);
            if !known {
                // Fetch the signed manifest so the banner shows verified notes.
                std::thread::spawn(|| {
                    let _ = check_only();
                });
            } else if Config::get_option(OPT_AUTO) == "Y" && auto_window() && !recently_failed(b) {
                spawn_run(Trigger::Auto);
            }
        }
    }
    if let Some(p) = push {
        log::info!("fast_update: update pushed by a controller: {p}");
        spawn_run(Trigger::Push);
    }
}

fn auto_window() -> bool {
    use chrono::Timelike;
    let h = chrono::Local::now().hour();
    (2..5).contains(&h)
}

fn recently_failed(b: i64) -> bool {
    let v = LocalConfig::get_option(OPT_FAILED);
    let mut it = v.split('|');
    let fb = it.next().and_then(|x| x.parse::<i64>().ok()).unwrap_or(0);
    let ts = it.next().and_then(|x| x.parse::<i64>().ok()).unwrap_or(0);
    fb == b && now() - ts < 86400
}

/// Where the new build proves it reached the server (read by the installer).
/// macOS: the 1.7 marker `/tmp/<app>-<uid>/fast-health`, writable by that user and
/// therefore forgeable by any local process of theirs. Only installs started by a
/// build before `ROOT_HEALTH_SINCE` still read it (see `mark_healthy`); newer
/// installers trust `root_health_path()` only (D15).
pub fn health_marker() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        // Same directory the root update script checks: /tmp/<app>-<uid>/.
        let ipc = Config::ipc_path("");
        Path::new(&ipc)
            .parent()
            .map(|p| p.join("fast-health"))
            .unwrap_or_else(|| PathBuf::from("/tmp/fast-health"))
    }
    #[cfg(not(target_os = "macos"))]
    {
        update_dir().join("health")
    }
}

/// 1.8 (D15): the first build that writes the root-owned marker. An install
/// begun by an older build runs that build's script, which polls the legacy path.
#[cfg(target_os = "macos")]
pub const ROOT_HEALTH_SINCE: i64 = 87;

/// 1.8 (D15, macOS): `/var/run/<app>`, root 0755. Only the root service writes
/// here, and only its own build number, so no user process can fake health.
#[cfg(target_os = "macos")]
pub fn root_health_dir() -> PathBuf {
    PathBuf::from(format!("/var/run/{}", crate::get_app_name()))
}

#[cfg(target_os = "macos")]
pub fn root_health_path() -> PathBuf {
    root_health_dir().join("health")
}

/// Root service side of `Data::FastHealth`: the console user's `--server` (or a
/// root `--server` at the login window, directly) reports that `build` reached
/// the server. Accepted only for the root process's own build: a process of the
/// old build still running during the install cannot vouch for the new one.
#[cfg(target_os = "macos")]
pub fn write_root_health(b: i64) -> Result<(), String> {
    if !crate::platform::is_root() {
        return Err("the health marker is written by the root service".into());
    }
    if b != build() {
        return Err(format!("build {b} is not this service's build {}", build()));
    }
    write_health_in(&root_health_dir(), b, true)
}

/// Writes `<dir>/health` = `b`: the directory must be a real directory (not a
/// symlink) of mode 0755, owned by root when `root_owner`; anything else at that
/// path is removed and recreated. The file is written to a fresh temporary name
/// and renamed into place, so a reader never sees a partial or foreign file.
#[cfg(target_os = "macos")]
fn write_health_in(dir: &Path, b: i64, root_owner: bool) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    let trusted = |md: &std::fs::Metadata| {
        md.file_type().is_dir() && (!root_owner || md.uid() == 0) && md.mode() & 0o022 == 0
    };
    match std::fs::symlink_metadata(dir) {
        Ok(md) if trusted(&md) => {}
        Ok(md) => {
            log::warn!("fast_update: replacing untrusted {}", dir.display());
            if md.file_type().is_dir() {
                std::fs::remove_dir_all(dir).map_err(|e| e.to_string())?;
            } else {
                std::fs::remove_file(dir).map_err(|e| e.to_string())?;
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.to_string()),
    }
    if std::fs::symlink_metadata(dir).is_err() {
        std::fs::create_dir(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;
    }
    let md = std::fs::symlink_metadata(dir).map_err(|e| e.to_string())?;
    if !trusted(&md) {
        return Err(format!("{} is not a private directory", dir.display()));
    }
    let tmp = dir.join(format!(".health.{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(&tmp)
        .map_err(|e| e.to_string())?;
    f.write_all(b.to_string().as_bytes())
        .and_then(|_| f.sync_all())
        .map_err(|e| e.to_string())?;
    drop(f);
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644))
        .map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, dir.join("health")).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        e.to_string()
    })
}

/// Console user's `--server` -> root service over the protected `_service`
/// channel (same peer checks as `FastUpdateInstall`).
#[cfg(target_os = "macos")]
#[tokio::main(flavor = "current_thread")]
async fn send_root_health(b: i64) -> ResultType<()> {
    let mut conn = crate::ipc::connect_service(3000).await?;
    conn.send(&crate::ipc::Data::FastHealth { build: b }).await?;
    match conn.next_timeout(10_000).await? {
        Some(crate::ipc::Data::FastHealthResult { ok: true, .. }) => Ok(()),
        Some(crate::ipc::Data::FastHealthResult { error, .. }) => bail!(error),
        _ => bail!("no answer from the root service"),
    }
}

/// Writes the health marker once; true when it has been written.
#[cfg(not(target_os = "macos"))]
fn mark_healthy() -> bool {
    static DONE: AtomicBool = AtomicBool::new(false);
    // Windows: only the SYSTEM service updates (and can write the marker).
    #[cfg(windows)]
    if !crate::platform::is_root() {
        return false;
    }
    if DONE.swap(true, Ordering::SeqCst) {
        return true;
    }
    if let Err(e) = std::fs::write(health_marker(), build().to_string()) {
        log::warn!("fast_update: cannot write health marker: {e}");
        DONE.store(false, Ordering::SeqCst);
        return false;
    }
    // Like D15 on macOS: a watchdog generated by a build before 84 polls the
    // 1.7 path.
    #[cfg(windows)]
    if watchdog_may_run() && pending_from_build() < 84 {
        write_legacy_health_marker();
    }
    true
}

/// macOS (D15): the root service writes the marker. A user `--server` asks it
/// over IPC from a helper thread (this runs on the heartbeat task), so the first
/// heartbeat returns false and a later one, once root has answered, true.
#[cfg(target_os = "macos")]
fn mark_healthy() -> bool {
    use std::sync::atomic::AtomicU8;
    const NO: u8 = 0;
    const ASKING: u8 = 1;
    const YES: u8 = 2;
    static STATE: AtomicU8 = AtomicU8::new(NO);
    if STATE
        .compare_exchange(NO, ASKING, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return STATE.load(Ordering::SeqCst) == YES;
    }
    // An install started by an older build runs that build's script, which polls
    // the legacy per-user marker.
    if watchdog_may_run() && pending_from_build() < ROOT_HEALTH_SINCE {
        if let Err(e) = std::fs::write(health_marker(), build().to_string()) {
            log::warn!("fast_update: cannot write the legacy health marker: {e}");
        }
    }
    if crate::platform::is_root() {
        return match write_root_health(build()) {
            Ok(()) => {
                STATE.store(YES, Ordering::SeqCst);
                true
            }
            Err(e) => {
                log::warn!("fast_update: cannot write health marker: {e}");
                STATE.store(NO, Ordering::SeqCst);
                false
            }
        };
    }
    std::thread::spawn(|| match send_root_health(build()) {
        Ok(()) => STATE.store(YES, Ordering::SeqCst),
        Err(e) => {
            log::warn!("fast_update: root service did not record health: {e}");
            STATE.store(NO, Ordering::SeqCst);
        }
    });
    false
}

/// Called with every verified heartbeat: report how the last update went.
///
/// `fast-update-pending` = `to|from|ts[|ok]`. The new build reports `ok` only
/// once its health marker is written (that is what the installer waits for),
/// and keeps the record for 30 minutes: if the installer still rolls back, the
/// old build finds `to != build()` and reports `rolled_back`, overriding the
/// `ok` (found in the 80->81 rollback test, where 81 had reported `ok` on its
/// first heartbeat and the restored 80 had nothing left to report).
fn after_start(healthy: bool) {
    let p = LocalConfig::get_option(OPT_PENDING);
    if p.is_empty() {
        return;
    }
    let parts: Vec<&str> = p.split('|').collect();
    let num = |i: usize| {
        parts
            .get(i)
            .and_then(|x| x.parse::<i64>().ok())
            .unwrap_or(0)
    };
    let (to, from, ts) = (num(0), num(1), num(2));
    let reported = parts.get(3) == Some(&"ok");
    // The process that launched the install keeps running (and heartbeating)
    // until the new bundle replaces it, so its own build always differs from
    // `to`: only a process started after the install began may conclude that
    // the update was rolled back. A pre-install process still alive long after
    // the health window means the install never took effect at all.
    if build() != to && !rollback_decidable(process_start(), ts, now()) {
        return;
    }
    if build() != to {
        LocalConfig::set_option_fresh(OPT_PENDING.to_owned(), "".to_owned());
        LocalConfig::set_option_fresh(OPT_FAILED.to_owned(), format!("{to}|{}", now()));
        let err = format!("still running build {}", build());
        log::info!("fast_update: update {from}->{to}: rolled_back");
        std::thread::spawn(move || report_blocking(from, to, "rolled_back", &err));
        return;
    }
    if !reported && healthy {
        LocalConfig::set_option_fresh(OPT_PENDING.to_owned(), format!("{to}|{from}|{ts}|ok"));
        // The installed package is no longer needed (23 MB left behind on a test machine).
        // Windows: done by secure_once, once the watchdog can no longer run.
        #[cfg(not(windows))]
        if let Ok(d) = download_dir() {
            if let Ok(rd) = std::fs::read_dir(&d) {
                for e in rd.flatten() {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
        log::info!("fast_update: update {from}->{to}: ok");
        std::thread::spawn(move || report_blocking(from, to, "ok", ""));
    } else if reported && now() - ts > 1800 {
        LocalConfig::set_option_fresh(OPT_PENDING.to_owned(), "".to_owned());
    }
}

/// Seconds since the epoch when this process first looked at the update state.
fn process_start() -> i64 {
    static START: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    *START.get_or_init(now)
}

/// Whether a build mismatch may be judged now (see `after_start`).
fn rollback_decidable(started: i64, install_ts: i64, now: i64) -> bool {
    started > install_ts || now - install_ts > HEALTH_SECS as i64 + 600
}

#[tokio::main(flavor = "current_thread")]
async fn report_blocking(from: i64, to: i64, st: &str, err: &str) {
    report(from, to, st, err).await;
}

async fn report(from: i64, to: i64, st: &str, err: &str) {
    let url = format!("{}/api/fast/update/report", base());
    let body = json!({"from_build": from, "to_build": to, "state": st, "error": err}).to_string();
    if let Err(e) = fast_api::post_signed(&url, body).await {
        log::debug!("fast_update: report failed: {e}");
    }
}

// ------------------------------------------------------------------ check / download

pub struct Release {
    pub raw: String,
    pub sig: String,
    pub url: String,
    pub m: Manifest,
}

async fn check() -> ResultType<Option<Release>> {
    let base = base();
    let has = |c: Option<fast_api::Caps>| c.map(|c| c.has("update")).unwrap_or(false);
    if base.is_empty() {
        bail!("server does not distribute updates");
    }
    if !has(fast_api::caps_for(&base).await) {
        // The cache may predate a server upgrade: ask once more before giving up.
        fast_api::forget_caps();
        if !has(fast_api::caps_for(&base).await) {
            bail!("server does not distribute updates");
        }
    }
    let url = format!("{base}/api/fast/update/check");
    let body = json!({"platform": platform(), "build": build()}).to_string();
    let r = fast_api::post_signed(&url, body).await?;
    if r.status != 200 || !r.verified {
        bail!("update check answer not verified (status {})", r.status);
    }
    let v: Value = serde_json::from_str(&r.body)?;
    let (Some(raw), Some(sig), Some(path)) =
        (v["manifest"].as_str(), v["sig"].as_str(), v["url"].as_str())
    else {
        return Ok(None);
    };
    if !path.starts_with("/api/fast/update/file/") {
        bail!("unexpected download path");
    }
    let m = verify_release(raw.as_bytes(), sig, build())?;
    Ok(Some(Release {
        raw: raw.to_owned(),
        sig: sig.to_owned(),
        url: format!("{base}{path}"),
        m,
    }))
}

#[tokio::main(flavor = "current_thread")]
async fn check_only() -> ResultType<()> {
    if BUSY.load(Ordering::SeqCst) {
        return Ok(());
    }
    set_phase("checking", "");
    match check().await {
        Ok(Some(rel)) => {
            let mut s = STATE.lock();
            s.available = Some(Available {
                version: rel.m.version.clone(),
                build: rel.m.build,
                notes_zh: rel.m.notes_zh.clone(),
                notes_en: rel.m.notes_en.clone(),
            });
            s.phase = "idle";
            s.error.clear();
        }
        Ok(None) => {
            let mut s = STATE.lock();
            s.available = None;
            s.phase = "uptodate";
        }
        Err(e) => {
            log::warn!("fast_update: check failed: {e}");
            set_phase("failed", &e.to_string());
        }
    }
    Ok(())
}

/// A directory only we (and root/SYSTEM) can write, for the download.
fn download_dir() -> ResultType<PathBuf> {
    #[cfg(windows)]
    {
        use crate::platform::windows::fast_secure_dir::secure_child_dir;
        secure_child_dir(&secure_update_dir()?, "dl")
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;
        // $TMPDIR is per-user and private on macOS; as root it is /var/folders/...
        // of root. Either way we tighten the directory we create.
        let d = std::env::temp_dir().join("fastrustdesk-update");
        std::fs::create_dir_all(&d)?;
        let md = std::fs::symlink_metadata(&d)?;
        if !md.file_type().is_dir() {
            bail!("download dir is not a directory");
        }
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700))?;
        Ok(d)
    }
}

#[cfg(windows)]
fn program_data() -> PathBuf {
    PathBuf::from(std::env::var("ProgramData").unwrap_or_else(|_| "C:\\ProgramData".to_owned()))
}

/// 1.8: `%ProgramData%\<app>-update`, a top-level directory of its own, so
/// `%ProgramData%\<app>` (service recordings, user-accessible) stays untouched.
/// Only the path: anything written there goes through `secure_update_dir` first.
#[cfg(windows)]
pub fn update_dir() -> PathBuf {
    program_data().join(format!("{}-update", crate::get_app_name()))
}

/// 1.7's `%ProgramData%\<app>\update`. Not trusted and not cleaned up; only the
/// 83-generated watchdog of the 83->84 update still looks there.
#[cfg(windows)]
fn legacy_update_dir() -> PathBuf {
    program_data().join(crate::get_app_name()).join("update")
}

/// 1.8 (D07): `update_dir()` checked on a handle opened without following
/// reparse points (refused), owned by SYSTEM with a protected DACL for SYSTEM +
/// Administrators only. If untrusted it is renamed aside and recreated.
#[cfg(windows)]
pub fn secure_update_dir() -> ResultType<PathBuf> {
    use crate::platform::windows::fast_secure_dir::secure_child_dir;
    if !crate::platform::is_root() {
        bail!("the update directory is managed by the SYSTEM service only");
    }
    let name = update_dir()
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    secure_child_dir(&program_data(), &name)
}

/// The 1.7 health marker, for the 83-generated watchdog of 83->84 only (it
/// polls the old path). That directory is not trusted: no reparse points are
/// followed and an existing file is never written through (a hard link would
/// redirect the write); the marker is always created fresh.
#[cfg(windows)]
fn write_legacy_health_marker() {
    use crate::platform::windows::fast_secure_dir::is_plain_dir;
    use std::io::Write;
    let old = legacy_update_dir();
    if !old.parent().map(is_plain_dir).unwrap_or(false) || !is_plain_dir(&old) {
        return;
    }
    let f = old.join("health");
    let _ = std::fs::remove_file(&f);
    let r = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&f)
        .and_then(|mut h| h.write_all(build().to_string().as_bytes()));
    if let Err(e) = r {
        log::warn!("fast_update: cannot write the legacy health marker: {e}");
    }
}

/// The build that installed the pending update (`to|from|ts[|ok]`).
#[cfg(any(windows, target_os = "macos"))]
fn pending_from_build() -> i64 {
    LocalConfig::get_option(OPT_PENDING)
        .split('|')
        .nth(1)
        .and_then(|x| x.parse().ok())
        .unwrap_or(0)
}

/// Could a watchdog of the last install still be running? Its script and the
/// legacy marker must stay put until it is done.
#[cfg(any(windows, target_os = "macos"))]
fn watchdog_may_run() -> bool {
    let p = LocalConfig::get_option(OPT_PENDING);
    let ts = p
        .split('|')
        .nth(2)
        .and_then(|x| x.parse::<i64>().ok())
        .unwrap_or(0);
    !p.is_empty() && now() - ts < HEALTH_SECS as i64 + 600
}

/// Once per run: secure the directory (so the health marker can be written),
/// and once no watchdog can still be running, clear old downloads and run dirs.
#[cfg(windows)]
fn secure_once() {
    static SECURED: AtomicBool = AtomicBool::new(false);
    static CLEANED: AtomicBool = AtomicBool::new(false);
    if !crate::platform::is_root() {
        return;
    }
    if !SECURED.swap(true, Ordering::SeqCst) {
        if let Err(e) = secure_update_dir() {
            log::error!("fast_update: update directory not usable: {e}");
        }
    }
    if CLEANED.load(Ordering::SeqCst) || watchdog_may_run() {
        return;
    }
    CLEANED.store(true, Ordering::SeqCst);
    let dir = match secure_update_dir() {
        Ok(d) => d,
        Err(e) => {
            log::error!("fast_update: update directory not usable: {e}");
            return;
        }
    };
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            if e.file_name().to_string_lossy().starts_with("run-") {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    }
    if let Ok(d) = download_dir() {
        if let Ok(rd) = std::fs::read_dir(&d) {
            for e in rd.flatten() {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
}
#[cfg(not(windows))]
#[allow(dead_code)]
pub fn update_dir() -> PathBuf {
    std::env::temp_dir().join("fastrustdesk-update")
}

async fn download(rel: &Release) -> ResultType<PathBuf> {
    let dir = download_dir()?;
    let dst = dir.join(&rel.m.file);
    if dst.exists() && check_file(&rel.m, &dst).is_ok() {
        return Ok(dst);
    }
    let part = dir.join(format!("{}.part", rel.m.file));
    let tag = dir.join(format!("{}.part.sha256", rel.m.file));
    // 1.8 (D07): only resume what this service wrote.
    #[cfg(windows)]
    for f in [&part, &tag] {
        use crate::platform::windows::fast_secure_dir::file_owner_trusted;
        if std::fs::symlink_metadata(f).is_ok() && !file_owner_trusted(f) {
            log::warn!("fast_update: discarding untrusted {}", f.display());
            std::fs::remove_file(f)?;
        }
    }
    // A partial file from another release is useless.
    if std::fs::read_to_string(&tag).unwrap_or_default().trim() != rel.m.sha256 {
        let _ = std::fs::remove_file(&part);
        std::fs::write(&tag, &rel.m.sha256)?;
    }
    let mut tries = 0;
    loop {
        let have = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
        if have >= rel.m.size {
            break;
        }
        match download_range(rel, &part, have).await {
            Ok(()) => tries = 0,
            Err(e) => {
                tries += 1;
                log::warn!("fast_update: download interrupted at {have} bytes: {e}");
                if tries >= 5 {
                    bail!("download failed: {e}");
                }
                tokio::time::sleep(Duration::from_secs(5 * tries)).await;
            }
        }
    }
    check_file(&rel.m, &part)?;
    std::fs::rename(&part, &dst)?;
    let _ = std::fs::remove_file(&tag);
    Ok(dst)
}

async fn download_range(rel: &Release, part: &Path, from: u64) -> ResultType<()> {
    use std::io::Write;
    let mut resp = fast_api::get_signed(&rel.url, from).await?;
    let status = resp.status().as_u16();
    let mut f = if from > 0 && status == 206 {
        std::fs::OpenOptions::new().append(true).open(part)?
    } else if status == 200 {
        std::fs::File::create(part)?
    } else {
        bail!("HTTP {status}");
    };
    let mut done = if status == 206 { from } else { 0 };
    {
        let mut s = STATE.lock();
        s.total = rel.m.size;
        s.done = done;
    }
    while let Some(chunk) = resp.chunk().await? {
        f.write_all(&chunk)?;
        done += chunk.len() as u64;
        if done > rel.m.size {
            bail!("download larger than the manifest says");
        }
        STATE.lock().done = done;
    }
    f.sync_all()?;
    Ok(())
}

// ------------------------------------------------------------------ run

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Trigger {
    /// From the main window: the user is there and agreed.
    Manual,
    /// A controller pushed it; nobody needs to be asked.
    Push,
    /// Unattended mode in its night window.
    Auto,
}

pub fn spawn_run(t: Trigger) {
    process_start(); // before any install can write the pending record
    if BUSY.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(move || {
        let r = run_blocking(t);
        if let Err(e) = &r {
            log::error!("fast_update: {t:?} update failed: {e}");
            set_phase("failed", &e.to_string());
        }
        BUSY.store(false, Ordering::SeqCst);
    });
}

fn idle() -> bool {
    crate::updater::has_no_active_conns()
}

#[tokio::main(flavor = "current_thread")]
async fn run_blocking(t: Trigger) -> ResultType<()> {
    set_phase("checking", "");
    let Some(rel) = check().await? else {
        set_phase("uptodate", "");
        return Ok(());
    };
    if t == Trigger::Auto && recently_failed(rel.m.build) {
        bail!(
            "build {} failed within the last day; not retrying automatically",
            rel.m.build
        );
    }
    if !is_installed() {
        bail!("portable copy: download the installer instead");
    }
    // 1.9 b106: fail here, before downloading, instead of in `download_dir`
    // with "the update directory is managed by the SYSTEM service only".
    if !update_owner_ok() {
        LocalConfig::set_option_fresh(OPT_FAILED.to_owned(), format!("{}|{}", rel.m.build, now()));
        report(build(), rel.m.build, "failed", NO_SERVICE).await;
        bail!(NO_SERVICE);
    }
    // Manual = someone clicked "update now" after the warning that sessions will
    // close; that may be the remote operator themselves, so don't wait for idle.
    let from = build();
    set_phase("downloading", "");
    report(from, rel.m.build, "downloading", "").await;
    let file = match download(&rel).await {
        Ok(f) => f,
        Err(e) => {
            report(from, rel.m.build, "failed", &e.to_string()).await;
            return Err(e);
        }
    };
    // Push / auto: wait for the sessions to end (at most a day).
    let started = Instant::now();
    while t != Trigger::Manual && !idle() {
        set_phase("waiting", "");
        if started.elapsed() > Duration::from_secs(86400) {
            bail!("still busy after a day; giving up");
        }
        tokio::time::sleep(Duration::from_secs(60)).await;
    }
    set_phase("installing", "");
    report(from, rel.m.build, "installing", "").await;
    LocalConfig::set_option_fresh(
        OPT_PENDING.to_owned(),
        format!("{}|{}|{}", rel.m.build, from, now()),
    );
    let _ = std::fs::remove_file(health_marker());
    let r = install(&rel, &file, t == Trigger::Manual).await;
    if let Err(e) = &r {
        LocalConfig::set_option_fresh(OPT_PENDING.to_owned(), "".to_owned());
        LocalConfig::set_option_fresh(OPT_FAILED.to_owned(), format!("{}|{}", rel.m.build, now()));
        report(from, rel.m.build, "failed", &e.to_string()).await;
    }
    // On success this process is about to be replaced.
    r
}

async fn install(rel: &Release, file: &Path, interrupt: bool) -> ResultType<()> {
    #[cfg(target_os = "macos")]
    {
        let path = file.to_string_lossy().to_string();
        if crate::platform::is_root() {
            let (raw, sig) = (rel.raw.clone(), rel.sig.clone());
            return tokio::task::spawn_blocking(move || {
                install_as_root(&raw, &sig, &path, interrupt)
            })
            .await?
            .map_err(|e| hbb_common::anyhow::anyhow!(e));
        }
        let mut conn = crate::ipc::connect_service(3000).await?;
        conn.send(&crate::ipc::Data::FastUpdateInstall {
            manifest: rel.raw.clone(),
            sig: rel.sig.clone(),
            path,
            interrupt,
        })
        .await?;
        match conn.next_timeout(180_000).await? {
            Some(crate::ipc::Data::FastUpdateInstallResult { ok: true, .. }) => Ok(()),
            Some(crate::ipc::Data::FastUpdateInstallResult { error, .. }) => bail!(error),
            _ => bail!("no answer from the root service"),
        }
    }
    #[cfg(windows)]
    {
        let _ = interrupt; // Windows `--update` has no session guard.
        let (raw, sig, path) = (rel.raw.clone(), rel.sig.clone(), file.to_path_buf());
        tokio::task::spawn_blocking(move || install_windows(&raw, &sig, &path))
            .await?
            .map_err(|e| hbb_common::anyhow::anyhow!(e))
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = (rel, file, interrupt);
        bail!("unsupported platform")
    }
}

// ------------------------------------------------------------------ macOS, root side

#[cfg(target_os = "macos")]
fn run_out(cmd: &str, args: &[&str]) -> Result<String, String> {
    let o = std::process::Command::new(cmd)
        .args(args)
        .output()
        .map_err(|e| format!("{cmd}: {e}"))?;
    if !o.status.success() {
        return Err(format!(
            "{cmd} failed: {}",
            String::from_utf8_lossy(&o.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&o.stdout).to_string() + &String::from_utf8_lossy(&o.stderr))
}

#[cfg(target_os = "macos")]
fn designated_requirement(app: &str) -> Result<String, String> {
    let out = run_out("/usr/bin/codesign", &["-dr", "-", app])?;
    out.lines()
        .find_map(|l| l.strip_prefix("designated => "))
        .map(|s| s.trim().to_owned())
        .ok_or_else(|| "no designated requirement".to_owned())
}

/// Root side (the `_service` handler, or the login-window agent itself). Trusts
/// nothing it was handed: re-verifies the manifest, copies the file somewhere only
/// root can write, re-hashes the copy, checks the bundle, then hands the copy to
/// upstream's transactional installer with our health check enabled.
#[cfg(target_os = "macos")]
pub fn install_as_root(raw: &str, sig: &str, path: &str, interrupt: bool) -> Result<(), String> {
    let m = verify_release(raw.as_bytes(), sig, build()).map_err(|e| e.to_string())?;
    // D15: the new build must vouch for itself again after this install.
    let _ = std::fs::remove_file(root_health_path());
    let src = Path::new(path);
    let md = std::fs::symlink_metadata(src).map_err(|e| e.to_string())?;
    if !md.file_type().is_file() {
        return Err("not a regular file".into());
    }
    let tmp = run_out("/usr/bin/mktemp", &["-d", "/tmp/.fastupdate-XXXXXX"])?
        .trim()
        .to_owned();
    if tmp.is_empty() {
        return Err("mktemp failed".into());
    }
    let r = (|| -> Result<(), String> {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| e.to_string())?;
        let zip = Path::new(&tmp).join(&m.file);
        std::fs::copy(src, &zip).map_err(|e| format!("copy: {e}"))?;
        check_file(&m, &zip).map_err(|e| e.to_string())?;
        let x = format!("{tmp}/x");
        run_out("/usr/bin/ditto", &["-x", "-k", &zip.to_string_lossy(), &x])?;
        let app_name = crate::get_app_name();
        let app = format!("{x}/{app_name}.app");
        let plist = format!("{app}/Contents/Info.plist");
        let pl = |k: &str| {
            run_out(
                "/usr/libexec/PlistBuddy",
                &["-c", &format!("Print :{k}"), &plist],
            )
            .map(|s| s.trim().to_owned())
        };
        if pl("CFBundleVersion")? != m.build.to_string() {
            return Err("bundle build differs from the manifest".into());
        }
        if pl("CFBundleShortVersionString")? != m.version {
            return Err("bundle version differs from the manifest".into());
        }
        run_out(
            "/usr/bin/codesign",
            &["--verify", "--deep", "--strict", &app],
        )?;
        let new_req = designated_requirement(&app)?;
        let cur_req = designated_requirement(&format!("/Applications/{app_name}.app"))?;
        if new_req != cur_req || (!m.macos_requirement.is_empty() && new_req != m.macos_requirement)
        {
            return Err(format!("code signature identity differs ({new_req})"));
        }
        log::info!(
            "fast_update: verified {} build {}, installing",
            m.version,
            m.build
        );
        crate::platform::update_from_zip_as_root(
            &zip.to_string_lossy(),
            &m.version,
            m.build,
            interrupt,
        )
        .map_err(|e| e.to_string())
    })();
    let _ = std::fs::remove_dir_all(&tmp);
    r
}

// ------------------------------------------------------------------ Windows (SYSTEM)

#[cfg(windows)]
fn install_windows(raw: &str, sig: &str, file: &Path) -> Result<(), String> {
    use std::process::Command;
    let m = verify_release(raw.as_bytes(), sig, build()).map_err(|e| e.to_string())?;
    check_file(&m, file).map_err(|e| e.to_string())?;
    if !crate::platform::is_root() {
        return Err("the Windows update must run in the service's SYSTEM process".into());
    }
    use crate::platform::windows::fast_secure_dir::{
        lock_for_execution, new_run_dir, secure_child_dir,
    };
    let (_, install_dir, _, _) = crate::platform::get_install_info();
    let dir = secure_update_dir().map_err(|e| e.to_string())?;
    let prev = secure_child_dir(&dir, "prev").map_err(|e| e.to_string())?;
    // 1.8 (D07): run from a fresh directory holding only the installer and the
    // watchdog (no DLL planting next to it), re-hashed while a read-only-share
    // handle keeps it from being swapped until it has been launched.
    let run = new_run_dir(&dir).map_err(|e| e.to_string())?;
    let file_name = file
        .file_name()
        .ok_or_else(|| "bad installer path".to_owned())?;
    let installer = run.join(file_name);
    std::fs::copy(file, &installer).map_err(|e| format!("copy installer: {e}"))?;
    let _lock = lock_for_execution(&installer).map_err(|e| e.to_string())?;
    check_file(&m, &installer).map_err(|e| e.to_string())?;
    // 1. Backup of the installed files, for the watchdog.
    let st = Command::new("robocopy")
        .arg(&install_dir)
        .arg(&prev)
        .args(["/MIR", "/R:1", "/W:1", "/NFL", "/NDL", "/NJH", "/NJS"])
        .status()
        .map_err(|e| format!("robocopy: {e}"))?;
    if st.code().unwrap_or(16) >= 8 {
        return Err(format!("backup failed (robocopy {st})"));
    }
    // 2. Watchdog: a one-shot SYSTEM task that restores `prev` unless the new
    //    build writes the health marker within HEALTH_SECS.
    let health = health_marker();
    let _ = std::fs::remove_file(&health);
    let app = crate::get_app_name();
    let ps = format!(
        r#"$ErrorActionPreference = 'SilentlyContinue'
$health = '{health}'
$log = '{log}'
$ok = $false
for ($i = 0; $i -lt {loops}; $i++) {{
  if ((Test-Path $health) -and ((Get-Content $health -Raw).Trim() -eq '{build}')) {{ $ok = $true; break }}
  Start-Sleep -Seconds 5
}}
if ($ok) {{
  Add-Content $log "$(Get-Date -Format s) build {build} healthy"
}} else {{
  Add-Content $log "$(Get-Date -Format s) build {build} not healthy, restoring previous files"
  sc.exe stop {app} | Out-Null
  Start-Sleep -Seconds 3
  taskkill /F /IM {app}.exe | Out-Null
  robocopy '{prev}' '{install}' /MIR /R:2 /W:2 | Out-Null
  sc.exe start {app} | Out-Null
  Add-Content $log "$(Get-Date -Format s) restored"
}}
Unregister-ScheduledTask -TaskName '{app}UpdateWatchdog' -Confirm:$false
"#,
        health = health.display(),
        log = dir.join("watchdog.log").display(),
        loops = HEALTH_SECS / 5 + 24, // + 2 minutes for the installer itself
        build = m.build,
        app = app,
        prev = prev.display(),
        install = install_dir,
    );
    let script = run.join("watchdog.ps1");
    std::fs::write(&script, ps).map_err(|e| e.to_string())?;
    let reg = format!(
        "$a = New-ScheduledTaskAction -Execute 'powershell.exe' -Argument '-NoProfile -ExecutionPolicy Bypass -File \"{s}\"'; \
         $t = New-ScheduledTaskTrigger -Once -At (Get-Date).AddSeconds(30); \
         $p = New-ScheduledTaskPrincipal -UserId 'SYSTEM' -LogonType ServiceAccount -RunLevel Highest; \
         Register-ScheduledTask -TaskName '{app}UpdateWatchdog' -Action $a -Trigger $t -Principal $p -Force | Out-Null",
        s = script.display(),
        app = app
    );
    let st = Command::new("powershell.exe")
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", &reg])
        .status()
        .map_err(|e| format!("powershell: {e}"))?;
    if !st.success() {
        return Err("could not register the watchdog task".into());
    }
    // 3. Upstream's `--update` (update_me): stops the service, copies itself over
    //    the installation, restarts the service.
    let session = crate::platform::get_current_process_session_id().unwrap_or(0);
    let cmd = format!("\"{}\" --update", installer.display());
    match crate::platform::launch_privileged_process(session, &cmd) {
        Ok(h) if !h.is_null() => {
            log::info!("fast_update: launched {cmd}");
            Ok(())
        }
        Ok(_) | Err(_) => {
            let _ = Command::new("powershell.exe")
                .args([
                    "-NoProfile",
                    "-Command",
                    &format!(
                        "Unregister-ScheduledTask -TaskName '{app}UpdateWatchdog' -Confirm:$false"
                    ),
                ])
                .status();
            Err("could not launch the installer".into())
        }
    }
}

// ------------------------------------------------------------------ GUI <-> server

/// The `--server` side of `Data::FastUpdate(cmd)` from the main window.
pub fn ipc_command(cmd: &str) -> String {
    match cmd {
        "check" => {
            if compiled_in() && !BUSY.load(Ordering::SeqCst) {
                std::thread::spawn(|| {
                    let _ = check_only();
                });
            }
        }
        "install" => {
            if compiled_in() {
                spawn_run(Trigger::Manual);
            }
        }
        "skip" => {
            if let Some(a) = STATE.lock().available.as_ref() {
                LocalConfig::set_option_fresh(OPT_SKIP.to_owned(), a.build.to_string());
            }
        }
        _ => {}
    }
    state_json()
}

/// GUI side: ask the `--server` process (which owns the device key and runs the
/// heartbeat). Answers the state JSON, or `{"error":...}`.
#[tokio::main(flavor = "current_thread")]
pub async fn gui_command(cmd: &str) -> String {
    let r: ResultType<String> = async {
        let mut c = crate::ipc::connect(1000, "").await?;
        c.send(&crate::ipc::Data::FastUpdate(cmd.to_owned()))
            .await?;
        match c.next_timeout(2000).await? {
            Some(crate::ipc::Data::FastUpdateState(s)) => Ok(s),
            _ => bail!("no answer"),
        }
    }
    .await;
    r.unwrap_or_else(|e| {
        let reason = if compiled_in() { "ipc_failed" } else { "no_pubkey" };
        json!({"error": e.to_string(), "enabled": compiled_in(), "reason": reason}).to_string()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(build: i64, min_from: i64, platform: &str) -> Vec<u8> {
        json!({"product":"FastRustDesk","platform":platform,"version":"1.7.0","build":build,
               "min_from_build":min_from,"channel":"stable","file":"FastRustDesk-1.7.0-macos-arm64.zip",
               "size":3,"sha256":"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"})
        .to_string()
        .into_bytes()
    }

    #[test]
    fn signature_and_rules() {
        let (pk, sk) = sign::gen_keypair();
        let raw = manifest(75, 74, "macos-arm64");
        let sig = crate::encode64(sign::sign_detached(&release_message(&raw), &sk).to_bytes());
        assert!(verify_with(&pk, &raw, &sig));
        let mut bad = raw.clone();
        bad[30] ^= 1;
        assert!(!verify_with(&pk, &bad, &sig));
        let (other, _) = sign::gen_keypair();
        assert!(!verify_with(&other, &raw, &sig));
        let m = parse_manifest(&raw).unwrap();
        assert!(check_rules(&m, "macos-arm64", 74).is_ok());
        assert!(check_rules(&m, "macos-arm64", 75).is_err(), "same build");
        assert!(check_rules(&m, "macos-arm64", 80).is_err(), "downgrade");
        assert!(check_rules(&m, "windows-x64", 74).is_err(), "platform");
        assert!(
            check_rules(&m, "macos-arm64", 73).is_err(),
            "min_from_build"
        );
    }

    #[test]
    fn file_check() {
        let raw = manifest(75, 0, "macos-arm64");
        let m = parse_manifest(&raw).unwrap();
        let p = std::env::temp_dir().join(format!("fu-test-{}", std::process::id()));
        std::fs::write(&p, b"abc").unwrap();
        assert!(check_file(&m, &p).is_ok());
        std::fs::write(&p, b"abd").unwrap();
        assert!(check_file(&m, &p).is_err());
        let _ = std::fs::remove_file(&p);
        assert!(!valid_file_name("x-host=a,key=b,.exe"));
    }
}

#[cfg(test)]
mod rollback_tests {
    use super::rollback_decidable;

    #[test]
    fn old_process_does_not_judge_during_install() {
        // Install began at 1000 in this (old) process started at 900.
        assert!(!rollback_decidable(900, 1000, 1002));
        assert!(!rollback_decidable(900, 1000, 1000 + super::HEALTH_SECS as i64 + 600));
        // Still alive far past the health window: the install never happened.
        assert!(rollback_decidable(900, 1000, 1000 + super::HEALTH_SECS as i64 + 601));
        // A process started after the install began may judge immediately.
        assert!(rollback_decidable(1005, 1000, 1006));
    }
}

#[cfg(all(test, target_os = "macos"))]
mod health_tests {
    use super::write_health_in;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    fn scratch(tag: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("fu-health-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn writes_marker_0644_in_private_dir() {
        let base = scratch("ok");
        let dir = base.join("app");
        write_health_in(&dir, 87, false).unwrap();
        let f = dir.join("health");
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "87");
        assert_eq!(std::fs::metadata(&f).unwrap().mode() & 0o777, 0o644);
        assert_eq!(std::fs::metadata(&dir).unwrap().mode() & 0o777, 0o755);
        // Rewriting replaces the content; no temporary file is left behind.
        write_health_in(&dir, 88, false).unwrap();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "88");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn replaces_symlinked_dir_without_touching_target() {
        let base = scratch("link");
        let target = base.join("elsewhere");
        std::fs::create_dir(&target).unwrap();
        let dir = base.join("app");
        std::os::unix::fs::symlink(&target, &dir).unwrap();
        write_health_in(&dir, 87, false).unwrap();
        assert!(std::fs::symlink_metadata(&dir).unwrap().file_type().is_dir());
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), 0);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn replaces_group_writable_dir_and_planted_file() {
        let base = scratch("perm");
        let dir = base.join("app");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("health"), "87").unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        write_health_in(&dir, 87, false).unwrap();
        assert_eq!(std::fs::metadata(&dir).unwrap().mode() & 0o777, 0o755);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn root_owner_required_when_asked() {
        if unsafe { hbb_common::libc::geteuid() } == 0 {
            return;
        }
        let base = scratch("root");
        // A directory we own is not root's: it is replaced, then still not root's.
        assert!(write_health_in(&base.join("app"), 87, true).is_err());
        std::fs::remove_dir_all(&base).unwrap();
    }
}
