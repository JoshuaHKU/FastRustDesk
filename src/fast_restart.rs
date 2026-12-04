//! FastRustDesk 1.6.0: remote restart of a FileVault Mac that comes back online by
//! itself (design FastRustDesk-DESIGN-v1.6.md, section 4).
//!
//! A FileVault Mac restarted the normal way stops at the pre-boot unlock screen,
//! where nothing of ours runs (seen on a FileVault Mac, 2026-11-29). `fdesetup authrestart` skips that
//! screen once, but even as root it wants the password of a FileVault-enabled user.
//! So the controller types it at restart time and it travels inside the encrypted
//! session; here it is used once and never stored, logged or put on a command line.
//!
//! 1.8 (D08): arm with `-delayminutes 1`, so fdesetup restarts by itself within a
//! minute even if our own `shutdown -r now` (1.5 s later, after answering the
//! controller) fails; the Mac is never left armed indefinitely. Failures are
//! rate-limited in the root process and the controller only sees one generic error.

use hbb_common::{log, ResultType};
use std::{
    io::Write,
    process::{Command, Stdio},
    sync::Mutex,
    time::{Duration, Instant},
};

lazy_static::lazy_static! {
    static ref FV: Mutex<Option<((bool, bool), Instant)>> = Default::default();
    static ref LOCKOUT: Mutex<Lockout> = Default::default();
}

/// D08 lockout: this many failures within the window lock auth-restart out.
pub const LOCKOUT_FAILURES: usize = 5;
pub const LOCKOUT_WINDOW: Duration = Duration::from_secs(10 * 60);
pub const LOCKOUT_DURATION: Duration = Duration::from_secs(20 * 60);
/// How long fdesetup gets to answer. No answer is a failure: we never restart
/// without a positive result. Must stay well below the `--server`'s IPC wait.
pub const ARM_WAIT: Duration = Duration::from_secs(15);
/// The user `--server` waits this long for the root service's answer.
pub const SERVICE_WAIT: Duration = Duration::from_secs(30);

/// Reasons the root side reports to the user `--server` (alarm 1004 `info`).
pub const REASON_AUTH_FAILED: &str = "auth_failed";
pub const REASON_LOCKED: &str = "locked";
pub const REASON_UNAVAILABLE: &str = "unavailable";
/// The only error the controller is told.
pub const ERR_GENERIC: &str = "auth_failed_or_unavailable";

#[derive(Default)]
struct Lockout {
    fails: Vec<Instant>,
    until: Option<Instant>,
}

impl Lockout {
    fn locked(&mut self, now: Instant) -> bool {
        match self.until {
            Some(u) if now < u => true,
            Some(_) => {
                self.until = None;
                self.fails.clear();
                false
            }
            None => false,
        }
    }

    /// Answers whether this failure started a lockout.
    fn fail(&mut self, now: Instant) -> bool {
        self.fails
            .retain(|t| now.saturating_duration_since(*t) < LOCKOUT_WINDOW);
        self.fails.push(now);
        if self.fails.len() >= LOCKOUT_FAILURES {
            self.fails.clear();
            self.until = Some(now + LOCKOUT_DURATION);
            return true;
        }
        false
    }

    fn succeed(&mut self) {
        self.fails.clear();
    }
}

/// 1.8 (D16): the cached value without shelling out; `None` until the
/// background refresher has run once. The login path uses this.
pub fn filevault_cached() -> Option<(bool, bool)> {
    start_filevault_refresher();
    FV.lock().unwrap().map(|(v, _)| v)
}

/// Refreshes the FileVault state now and every ten minutes, off any login path.
/// Started from `--server` at launch; idempotent.
pub fn start_filevault_refresher() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("filevault-refresh".to_owned())
            .spawn(|| loop {
                *FV.lock().unwrap() = None; // force a fresh read
                let v = filevault();
                log::debug!("fast_restart: FileVault {:?}", v);
                std::thread::sleep(Duration::from_secs(600));
            });
    });
}

/// (FileVault on, authrestart supported). Both work without root (P0 ①).
/// Cached for ten minutes: it shells out, and this runs on every login.
pub fn filevault() -> (bool, bool) {
    if let Some((v, at)) = *FV.lock().unwrap() {
        if at.elapsed() < Duration::from_secs(600) {
            return v;
        }
    }
    let on = Command::new("/usr/bin/fdesetup")
        .arg("isactive")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    let auth = on
        && Command::new("/usr/bin/fdesetup")
            .arg("supportsauthrestart")
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "true")
            .unwrap_or(false);
    let v = (on, auth);
    *FV.lock().unwrap() = Some((v, Instant::now()));
    v
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// Overwrite a secret's bytes before it is dropped.
fn wipe(s: &mut String) {
    zeroize::Zeroize::zeroize(s);
}

#[derive(Debug, PartialEq)]
enum ArmError {
    /// fdesetup rejected the credentials (counts towards the lockout).
    Auth(String),
    /// Could not run fdesetup or it gave no answer in time (does not count).
    Unavailable(String),
}

/// Root only. Arms a one-time unlock and a restart one minute out; validates the
/// credentials. Only fdesetup exiting successfully within `ARM_WAIT` is success.
fn arm(username: &str, password: &str) -> Result<(), ArmError> {
    let mut plist = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\
<plist version=\"1.0\"><dict><key>Username</key><string>{}</string>\
<key>Password</key><string>{}</string></dict></plist>",
        xml_escape(username),
        xml_escape(password)
    );
    let mut child = Command::new("/usr/bin/fdesetup")
        .args(["authrestart", "-inputplist", "-delayminutes", "1"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            wipe(&mut plist);
            ArmError::Unavailable(format!("fdesetup: {e}"))
        })?;
    let write = child
        .stdin
        .take()
        .map(|mut i| i.write_all(plist.as_bytes()))
        .unwrap_or(Ok(()));
    wipe(&mut plist);
    if let Err(e) = write {
        let _ = child.kill();
        let _ = child.wait();
        return Err(ArmError::Unavailable(format!("fdesetup stdin: {e}")));
    }
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if started.elapsed() < ARM_WAIT => {
                std::thread::sleep(Duration::from_millis(100))
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(ArmError::Unavailable(format!(
                    "fdesetup gave no answer within {ARM_WAIT:?}"
                )));
            }
            Err(e) => return Err(ArmError::Unavailable(format!("fdesetup: {e}"))),
        }
    }
    let out = child
        .wait_with_output()
        .map_err(|e| ArmError::Unavailable(format!("fdesetup: {e}")))?;
    if out.status.success() {
        return Ok(());
    }
    // e.g. "Error: Authentication failed." (P0 ①). Never echo stdin back.
    let msg = String::from_utf8_lossy(&out.stderr)
        .lines()
        .chain(String::from_utf8_lossy(&out.stdout).lines())
        .map(|l| l.trim().to_owned())
        .find(|l| !l.is_empty())
        .unwrap_or_else(|| format!("fdesetup exit {:?}", out.status.code()));
    Err(ArmError::Auth(msg))
}

/// Root only: arm, then restart a moment later so the caller can answer first.
/// The error is a reason code (`REASON_*`); details stay in this machine's log.
pub fn run_as_root(mut username: String, mut password: String) -> Result<(), String> {
    if !crate::platform::is_root() {
        wipe(&mut password);
        wipe(&mut username);
        return Err(REASON_UNAVAILABLE.to_owned());
    }
    if LOCKOUT.lock().unwrap().locked(Instant::now()) {
        wipe(&mut password);
        wipe(&mut username);
        log::warn!("fast_restart: refused, locked out after repeated failures");
        return Err(REASON_LOCKED.to_owned());
    }
    let r = arm(&username, &password);
    wipe(&mut password);
    match r {
        Ok(()) => {
            LOCKOUT.lock().unwrap().succeed();
            log::info!("fast_restart: one-time FileVault unlock armed for {username}, restarting");
            wipe(&mut username);
            std::thread::spawn(|| {
                std::thread::sleep(Duration::from_millis(1500));
                match Command::new("/sbin/shutdown").args(["-r", "now"]).status() {
                    Ok(s) if s.success() => {}
                    other => log::error!("fast_restart: shutdown -r failed: {other:?}"),
                }
            });
            Ok(())
        }
        Err(ArmError::Unavailable(e)) => {
            log::warn!("fast_restart: not armed, not restarting: {e}");
            wipe(&mut username);
            Err(REASON_UNAVAILABLE.to_owned())
        }
        Err(ArmError::Auth(e)) => {
            let locked = LOCKOUT.lock().unwrap().fail(Instant::now());
            log::warn!("fast_restart: arming failed for {username}: {e}");
            wipe(&mut username);
            if locked {
                log::warn!(
                    "fast_restart: {LOCKOUT_FAILURES} failures within {LOCKOUT_WINDOW:?}, locked for {LOCKOUT_DURATION:?}"
                );
            }
            Err(REASON_AUTH_FAILED.to_owned())
        }
    }
}

/// From the connection: do it here when root (login window), otherwise hand it to
/// the root service over the protected `_service` channel.
pub async fn request(username: String, password: String) -> ResultType<Result<(), String>> {
    if crate::platform::is_root() {
        return Ok(tokio_blocking(move || run_as_root(username, password)).await);
    }
    let mut conn = crate::ipc::connect_service(3000).await?;
    let data = crate::ipc::Data::FastAuthRestart {
        username: crate::ipc::Secret(username),
        password: crate::ipc::Secret(password),
    };
    let sent = conn.send_secret(&data).await;
    drop(data);
    sent?;
    // fdesetup can take a few seconds to verify the password.
    match conn.next_timeout(SERVICE_WAIT.as_millis() as u64).await? {
        Some(crate::ipc::Data::FastAuthRestartResult { ok: true, .. }) => Ok(Ok(())),
        Some(crate::ipc::Data::FastAuthRestartResult { error, .. }) => Ok(Err(error)),
        Some(other) => Ok(Err(format!(
            "unexpected answer from service: {:?}",
            std::mem::discriminant(&other)
        ))),
        None => Ok(Err("no answer from service".to_owned())),
    }
}

async fn tokio_blocking<F: FnOnce() -> Result<(), String> + Send + 'static>(
    f: F,
) -> Result<(), String> {
    hbb_common::tokio::task::spawn_blocking(f)
        .await
        .unwrap_or_else(|e| Err(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lockout_after_five_failures_for_twenty_minutes() {
        let t0 = Instant::now();
        let mut l = Lockout::default();
        for i in 0..LOCKOUT_FAILURES - 1 {
            assert!(!l.locked(t0));
            assert!(!l.fail(t0 + Duration::from_secs(i as u64 * 60)));
        }
        let t = t0 + Duration::from_secs(5 * 60);
        assert!(l.fail(t));
        assert!(l.locked(t + LOCKOUT_DURATION - Duration::from_secs(1)));
        assert!(!l.locked(t + LOCKOUT_DURATION));
        // The slate is clean after the lockout ends.
        assert!(!l.fail(t + LOCKOUT_DURATION));
    }

    #[test]
    fn lockout_window_slides_and_success_resets() {
        let t0 = Instant::now();
        let mut l = Lockout::default();
        for i in 0..LOCKOUT_FAILURES - 1 {
            l.fail(t0 + Duration::from_secs(i as u64));
        }
        // The earlier failures have aged out of the 10-minute window.
        assert!(!l.fail(t0 + LOCKOUT_WINDOW + Duration::from_secs(10)));
        assert!(!l.locked(t0 + LOCKOUT_WINDOW + Duration::from_secs(10)));
        let mut l = Lockout::default();
        for i in 0..LOCKOUT_FAILURES - 1 {
            l.fail(t0 + Duration::from_secs(i as u64));
        }
        l.succeed();
        assert!(!l.fail(t0 + Duration::from_secs(30)));
    }

    #[test]
    fn timeouts_nest() {
        // Root answers before the --server gives up, which answers before the
        // controller's dialog (50 s) stops waiting.
        assert!(ARM_WAIT + Duration::from_secs(5) < SERVICE_WAIT);
        assert!(SERVICE_WAIT + Duration::from_secs(10) < Duration::from_secs(50));
    }

    #[test]
    fn escaping_and_wipe() {
        assert_eq!(xml_escape("a<b>&\"'"), "a&lt;b&gt;&amp;&quot;&apos;");
        let mut s = "secret".to_owned();
        wipe(&mut s);
        assert!(s.is_empty());
    }
}
