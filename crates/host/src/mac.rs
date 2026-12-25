//! macOS only: permissions (Screen Recording, Accessibility), the keyboard layout, and staying
//! awake while someone is connected.
//!
//! macOS ties the two permissions to the app's signature. When an update carries another
//! signature the switches in System Settings still look on, but macOS refuses: viewers see no
//! screen and can't use mouse and keyboard. The app notices ([`permissions`]) and renews them
//! ([`allow`]): the old entry is removed and macOS asks again.

use crate::mac_keys::Layout;
use crate::status::{self, ScreenState};
use objc2_core_foundation::{CFBoolean, CFData, CFDictionary, CFRetained, CFString, CFType};
use std::ffi::c_void;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> u8;
    fn AXIsProcessTrustedWithOptions(options: *const c_void) -> u8;
    static kAXTrustedCheckOptionPrompt: *const CFString;
}

#[link(name = "Carbon", kind = "framework")]
extern "C" {
    fn TISCopyCurrentKeyboardLayoutInputSource() -> *mut CFType;
    fn TISCopyCurrentASCIICapableKeyboardLayoutInputSource() -> *mut CFType;
    fn TISGetInputSourceProperty(source: *const CFType, key: *const CFString) -> *const CFData;
    static kTISPropertyUnicodeKeyLayoutData: *const CFString;
    fn LMGetKbdType() -> u8;
    #[allow(clippy::too_many_arguments)]
    fn UCKeyTranslate(
        layout: *const u8,
        code: u16,
        action: u16,
        modifiers: u32,
        keyboard: u32,
        options: u32,
        dead_keys: *mut u32,
        max: std::ffi::c_ulong,
        len: *mut std::ffi::c_ulong,
        text: *mut u16,
    ) -> i32;
}

extern "C" {
    fn pthread_main_np() -> std::ffi::c_int;
}

/// Runs `f` on the main thread (where macOS wants keyboard layout and screen names asked) and
/// waits at most `timeout` for the answer. None if the main thread is busy or, in a program
/// without a run loop, never gets to it.
fn on_main<T: Send + 'static>(timeout: Duration, f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    // SAFETY: no arguments, only reads which thread this is.
    if unsafe { pthread_main_np() } != 0 {
        return Some(f());
    }
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    dispatch2::DispatchQueue::main().exec_async(move || {
        let _ = tx.try_send(f());
    });
    rx.recv_timeout(timeout).ok()
}

// ---- keyboard layout ----

struct Cached {
    layout: Arc<Layout>,
    read: Instant,
}

static LAYOUT: Mutex<Option<Cached>> = Mutex::new(None);

/// The layout chosen on this Mac now (the user may switch it at any time). None while the main
/// thread hasn't answered yet.
pub(crate) fn layout() -> Option<Arc<Layout>> {
    let known = |max_age: Option<Duration>| {
        let g = LAYOUT.lock().unwrap_or_else(|e| e.into_inner());
        g.as_ref().filter(|c| max_age.is_none_or(|a| c.read.elapsed() < a)).map(|c| c.layout.clone())
    };
    if let Some(l) = known(Some(Duration::from_secs(1))) {
        return Some(l);
    }
    // While typing, a busy window may delay a key by at most this much, once a second.
    let wait = if known(None).is_some() { Duration::from_millis(30) } else { Duration::from_millis(400) };
    // The answer is stored even if it comes too late for this key.
    on_main(wait, || {
        if let Some(layout) = read_layout().filter(|l| !l.is_empty()) {
            *LAYOUT.lock().unwrap_or_else(|e| e.into_inner()) = Some(Cached { layout: Arc::new(layout), read: Instant::now() });
        }
    });
    known(None)
}

/// Main thread only: macOS ends the app when another thread asks for the layout.
fn read_layout() -> Option<Layout> {
    // SAFETY (all blocks): Carbon text input calls on the main thread; "Copy" results are owned
    // and released by CFRetained, "Get" results live as long as the source they come from.
    let data_of = |source: *mut CFType| -> Option<(CFRetained<CFType>, *const CFData)> {
        let source = unsafe { CFRetained::from_raw(std::ptr::NonNull::new(source)?) };
        let data = unsafe { TISGetInputSourceProperty(&*source, kTISPropertyUnicodeKeyLayoutData) };
        (!data.is_null()).then_some((source, data))
    };
    // Some input methods (Japanese, Chinese) have no layout of their own: the one for Latin letters.
    let (_source, data) = data_of(unsafe { TISCopyCurrentKeyboardLayoutInputSource() })
        .or_else(|| data_of(unsafe { TISCopyCurrentASCIICapableKeyboardLayoutInputSource() }))?;
    let table = unsafe { (*data).to_vec() };
    // The table is read as 32-bit words.
    let mut words = vec![0u32; table.len().div_ceil(4)];
    unsafe { std::ptr::copy_nonoverlapping(table.as_ptr(), words.as_mut_ptr().cast::<u8>(), table.len()) };
    let keyboard = unsafe { LMGetKbdType() } as u32;
    Some(Layout::read(|code, shift, option| {
        const KEY_DOWN: u16 = 0;
        // Shift and Option as in the high byte of an event's modifiers.
        let modifiers = if shift { 2 } else { 0 } | if option { 8 } else { 0 };
        let (mut dead, mut len, mut text) = (0u32, 0, [0u16; 4]);
        let status = unsafe {
            UCKeyTranslate(words.as_ptr().cast(), code, KEY_DOWN, modifiers, keyboard, 0, &mut dead, text.len() as _, &mut len, text.as_mut_ptr())
        };
        if status != 0 || dead != 0 {
            return None;
        }
        let mut chars = char::decode_utf16(text[..(len as usize).min(text.len())].iter().copied());
        match (chars.next(), chars.next()) {
            (Some(Ok(c)), None) => Some(c),
            _ => None,
        }
    }))
}

// ---- screen names ----

/// A screen's name ("DELL U2419H"), asked on the main thread and remembered.
pub(crate) fn screen_name(id: u32) -> Option<String> {
    static NAMES: Mutex<Vec<(u32, String)>> = Mutex::new(Vec::new());
    let known = || NAMES.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(i, _)| *i == id).map(|(_, n)| n.clone());
    if let Some(name) = known() {
        return Some(name);
    }
    on_main(Duration::from_millis(300), move || {
        let monitor = xcap::Monitor::all().ok()?.into_iter().find(|m| m.id().is_ok_and(|i| i == id))?;
        let name = monitor.name().ok().filter(|n| !n.starts_with("Unknown Monitor"))?;
        NAMES.lock().unwrap_or_else(|e| e.into_inner()).push((id, name));
        Some(())
    });
    known()
}

/// "Ali's MacBook Air" (System Settings → General → Sharing); the network name is a poorer copy.
pub(crate) fn computer_name() -> Option<String> {
    let out = std::process::Command::new("/usr/sbin/scutil").args(["--get", "ComputerName"]).output().ok()?;
    let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !name.is_empty()).then_some(name)
}

// ---- permissions ----

const BUNDLE_ID: &str = "io.remotefriend.app";

/// What macOS lets RemoteFriends do right now.
pub(crate) fn permissions() -> crate::MacPermissions {
    crate::MacPermissions {
        screen: objc2_core_graphics::CGPreflightScreenCaptureAccess(),
        // SAFETY: no arguments, only reads this process's state.
        input: unsafe { AXIsProcessTrusted() } != 0,
    }
}

/// The app itself, not a program started from a terminal (there macOS asks for the terminal's
/// permissions, and those are not ours to reset).
fn in_app_bundle() -> bool {
    std::env::current_exe().is_ok_and(|p| p.to_string_lossy().contains(".app/Contents/MacOS/"))
}

/// Ask macOS for a missing permission. An entry left from an older version is removed first:
/// it looks switched on but is refused, and macOS would not ask again.
pub(crate) fn allow(what: crate::MacPermission) {
    use crate::MacPermission::*;
    let now = permissions();
    if match what { Screen => now.screen, Input => now.input } {
        return;
    }
    let _ = std::thread::Builder::new().name("rf-permission".into()).spawn(move || {
        let (service, pane) = match what {
            Screen => ("ScreenCapture", "Privacy_ScreenCapture"),
            Input => ("Accessibility", "Privacy_Accessibility"),
        };
        let reset = !in_app_bundle()
            || std::process::Command::new("/usr/bin/tccutil").args(["reset", service, BUNDLE_ID]).status().is_ok_and(|s| s.success());
        match what {
            Screen => {
                objc2_core_graphics::CGRequestScreenCaptureAccess();
            }
            Input => {
                // SAFETY: a constant of the framework and a valid dictionary.
                unsafe {
                    let options = CFDictionary::from_slices(&[&*kAXTrustedCheckOptionPrompt], &[CFBoolean::new(true)]);
                    AXIsProcessTrustedWithOptions((&*options as *const CFDictionary<CFString, CFBoolean>).cast());
                }
            }
        }
        if !reset {
            tracing::warn!("macOS did not remove the old {service} permission");
            let _ = std::process::Command::new("/usr/bin/open")
                .arg(format!("x-apple.systempreferences:com.apple.preference.security?{pane}"))
                .status();
        }
    });
}

/// Watches the permissions (the user may change them at any time) and keeps the Mac awake
/// while someone is connected.
pub(crate) fn start() {
    let _ = std::thread::Builder::new().name("rf-mac".into()).spawn(|| {
        use objc2_foundation::{NSActivityOptions, NSProcessInfo, NSString};
        let info = NSProcessInfo::processInfo();
        let begin = |options, reason: &str| info.beginActivityWithOptions_reason(options, &NSString::from_str(reason));
        // Without this macOS slows the app down while its window is hidden ("App Nap"): the
        // computer drops off the server and the picture stutters. The Mac may still sleep.
        let _no_nap = begin(NSActivityOptions::UserInitiatedAllowingIdleSystemSleep, "Reachable for remote access");
        let mut awake = None;
        let (mut told, mut viewers) = (None, 0);
        loop {
            let p = permissions();
            let sessions = crate::sessions::count();
            if told != Some(p) {
                told = Some(p);
                status::update(|s| {
                    s.screen = if !p.screen {
                        ScreenState::Denied
                    } else if !p.input {
                        ScreenState::NoInput
                    } else {
                        ScreenState::Ready
                    }
                });
                tracing::info!("macOS permissions: screen {}, mouse and keyboard {}", p.screen, p.input);
            }
            if sessions > viewers {
                if let Some(text) = p.for_viewers() {
                    crate::privacy::tell_viewers(text);
                }
            }
            viewers = sessions;
            match (&awake, sessions > 0) {
                (None, true) => {
                    awake = Some(begin(NSActivityOptions::UserInitiated | NSActivityOptions::IdleDisplaySleepDisabled, "Someone is connected"));
                }
                (Some(a), false) => {
                    // SAFETY: the token beginActivity gave us, ended once.
                    unsafe { info.endActivity(a) };
                    awake = None;
                }
                _ => {}
            }
            std::thread::sleep(Duration::from_secs(2));
        }
    });
}
