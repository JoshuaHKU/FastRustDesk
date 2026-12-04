use super::{PrivacyMode, PrivacyModeState, NO_PHYSICAL_DISPLAYS};
use hbb_common::{anyhow::anyhow, bail, config::Config, log, ResultType};
use std::sync::atomic::{AtomicBool, Ordering};

extern "C" {
    fn MacSetPrivacyMode(on: bool) -> bool;
    // FastRustDesk 1.6.0 (src/platform/macos.mm, macos_fast.m).
    fn MacSetPrivacyUseGamma(use_gamma: bool);
    fn fr_privacy_physical_count() -> u32;
    fn fr_notice_show(text: *const std::os::raw::c_char, ids: *mut u32, cap: u32) -> i32;
    fn fr_notice_hide();
    fn fr_lock_screen() -> i32;
}

/// Upstream's mode: physical screens go black (gamma), local input is blocked.
pub const PRIVACY_MODE_IMPL: &str = "privacy_mode_impl_macos";
/// FastRustDesk 1.6.0: same, but the physical screens show a notice instead of
/// black. Offered as a second implementation so the upstream toolbar lists both
/// (FastRustDesk-DESIGN-v1.6.md, section 6).
pub const PRIVACY_MODE_IMPL_NOTICE: &str = "privacy_mode_impl_macos_notice";

pub const OPT_LOCK_ON_END: &str = "fast-privacy-lock-on-end";
pub const OPT_NOTICE_TEXT: &str = "fast-privacy-notice";
/// Used when no translation is available for the controlled Mac's language.
const DEFAULT_NOTICE: &str = "This computer is under remote maintenance. Please do not use it.";
const NOTICE_KEY: &str = "fast_privacy_notice_default";

/// Set by the connection right before it turns privacy mode off because the
/// session is over (normally or not), so that path locks the screen first.
static SESSION_ENDING: AtomicBool = AtomicBool::new(false);

pub fn mark_session_ending() {
    SESSION_ENDING.store(true, Ordering::SeqCst);
}

pub struct PrivacyModeImpl {
    impl_key: String,
    conn_id: i32,
    notice: bool,
}

impl PrivacyModeImpl {
    pub fn new(impl_key: &str) -> Self {
        Self {
            impl_key: impl_key.to_owned(),
            conn_id: 0,
            notice: false,
        }
    }

    fn hide_notice(&mut self) {
        if self.notice {
            unsafe { fr_notice_hide() };
            scrap::sck::set_excluded_windows(Vec::new());
            self.notice = false;
        }
    }

    /// Lock before uncovering the screens, so nobody at the Mac sees the desktop
    /// the remote side left behind (design 6.2).
    fn lock_if_session_ended(&self) {
        let ending = SESSION_ENDING.swap(false, Ordering::SeqCst);
        if ending && self.conn_id != 0 && Config::get_option(OPT_LOCK_ON_END) != "N" {
            let r = unsafe { fr_lock_screen() };
            log::info!("privacy mode: session ended, lock screen -> {}", r);
            // Give the lock screen a moment to come up before gamma is restored.
            std::thread::sleep(std::time::Duration::from_millis(400));
        }
    }
}

impl PrivacyMode for PrivacyModeImpl {
    fn is_async_privacy_mode(&self) -> bool {
        false
    }

    fn init(&self) -> ResultType<()> {
        Ok(())
    }

    fn clear(&mut self) {
        unsafe {
            MacSetPrivacyMode(false);
        }
        self.hide_notice();
        self.conn_id = 0;
    }

    fn turn_on_privacy(&mut self, conn_id: i32) -> ResultType<bool> {
        if self.check_on_conn_id(conn_id)? {
            return Ok(true);
        }
        // A Mac whose only screens are FastRustDesk virtual displays has nothing a
        // passer-by could see (a Mac running without its monitor).
        if unsafe { fr_privacy_physical_count() } == 0 {
            bail!(NO_PHYSICAL_DISPLAYS);
        }
        // A notice window needs the user's GUI session; at the login window the
        // agent runs as root, so fall back to black there.
        let want_notice = self.impl_key == PRIVACY_MODE_IMPL_NOTICE && !crate::platform::is_root();
        if want_notice {
            let mut text = Config::get_option(OPT_NOTICE_TEXT);
            if text.trim().is_empty() {
                // Shown on the controlled Mac, so in that Mac's UI language.
                text = crate::lang::translate(NOTICE_KEY.to_owned());
                if text.trim().is_empty() || text == NOTICE_KEY {
                    text = DEFAULT_NOTICE.to_owned();
                }
            }
            let c = std::ffi::CString::new(text).unwrap_or_default();
            let mut ids = [0u32; 16];
            let n = unsafe { fr_notice_show(c.as_ptr(), ids.as_mut_ptr(), ids.len() as u32) };
            if n <= 0 {
                bail!("Failed to show the privacy notice");
            }
            // Any running capturer sees the list change and rebuilds itself
            // with the new filter (scrap sck::Capturer::excluded_changed); that
            // also covers switching from black to notice inside one session.
            scrap::sck::set_excluded_windows(ids[..(n as usize).min(ids.len())].to_vec());
            self.notice = true;
        }
        unsafe { MacSetPrivacyUseGamma(!want_notice) };
        let success = unsafe { MacSetPrivacyMode(true) };
        if !success {
            self.hide_notice();
            return Err(anyhow!("Failed to turn on privacy mode"));
        }
        log::info!(
            "privacy mode on for conn {} ({})",
            conn_id,
            if want_notice { "notice" } else { "black" }
        );
        self.conn_id = conn_id;
        Ok(true)
    }

    fn turn_off_privacy(&mut self, conn_id: i32, _state: Option<PrivacyModeState>) -> ResultType<()> {
        // Note: The `_state` parameter is intentionally ignored on macOS.
        // On Windows, it's used to notify the connection manager about privacy mode state changes
        // (see win_topmost_window.rs). macOS currently has a simpler single-mode implementation
        // without the need for such cross-component state synchronization.
        self.check_off_conn_id(conn_id)?;
        self.lock_if_session_ended();
        let success = unsafe { MacSetPrivacyMode(false) };
        self.hide_notice();
        if !success {
            return Err(anyhow!("Failed to turn off privacy mode"));
        }
        self.conn_id = 0;
        Ok(())
    }

    fn pre_conn_id(&self) -> i32 {
        self.conn_id
    }

    fn get_impl_key(&self) -> &str {
        &self.impl_key
    }
}

impl Drop for PrivacyModeImpl {
    fn drop(&mut self) {
        // Use the same cleanup logic as other code paths to keep conn_id consistent
        // and ensure all cleanup is centralized in one place.
        self.clear();
    }
}
