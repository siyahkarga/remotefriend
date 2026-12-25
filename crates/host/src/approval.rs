//! Connection approval and the devices this computer knows.
//!
//! Three kinds of viewer: a stranger (password, then a question: Allow / Always allow / Deny),
//! a trusted device ("Always allow": no password, but the question is still asked every time)
//! and one of the user's own devices (no password and no question; set up only from the
//! device list, never from the question). Blocked devices are refused without asking.
//!
//! In the desktop app the question is a window; on the terminal the operator types a letter.
//! A single stdin reader thread is used so a timed-out question can never "steal" the answer
//! to the next one.

use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use crate::status::{self, Answer, PromptKind};

static LINES: OnceLock<Mutex<Receiver<String>>> = OnceLock::new();
static ASK_LOCK: Mutex<()> = Mutex::new(());
const ASK_TIMEOUT: Duration = Duration::from_secs(30);

fn lines() -> &'static Mutex<Receiver<String>> {
    LINES.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("rf-stdin".into())
            .spawn(move || {
                let stdin = std::io::stdin();
                let mut line = String::new();
                loop {
                    line.clear();
                    match stdin.read_line(&mut line) {
                        Ok(0) | Err(_) => break, // no stdin (service / desktop app)
                        Ok(_) => {
                            if tx.send(line.trim().to_string()).is_err() {
                                break;
                            }
                        }
                    }
                }
            })
            .expect("failed to start stdin thread");
        Mutex::new(rx)
    })
}

fn yes(s: &str) -> bool {
    matches!(s.to_lowercase().as_str(), "y" | "yes" | "a" | "allow")
}

/// A short system notification, so a request is noticed while the window is in the background.
fn notify_desktop(req: &Request) {
    // The text ends up on a command line / in AppleScript: strip quotes and backslashes.
    let name: String = req.name.chars().filter(|c| !matches!(c, '"' | '\\' | '\'' | '`' | '$')).collect();
    let who = if req.trusted { format!("{name} (trusted)") } else { name };
    let msg = if status::ui_prompts() {
        format!("{who} wants to connect to this computer. Open RemoteFriends to answer.")
    } else {
        format!("{who} wants to connect to this computer. Answer in the RemoteFriends terminal.")
    };
    #[cfg(target_os = "linux")]
    let _ = std::process::Command::new("notify-send")
        .args(["-a", "RemoteFriends", "-i", "remotefriend", "Connection request", &msg])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("osascript")
        .args(["-e", &format!("display notification \"{msg}\" with title \"Connection request\"")])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let _ = msg;
}

/// The operator's decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Deny,
    /// Deny, and refuse this device from now on without asking.
    Block,
    /// This connection only.
    Once,
    /// Remember the device: no password from now on, but the operator is still asked.
    Trust,
    /// One of the operator's own devices: no password and no question from now on.
    Mine,
}

impl Decision {
    pub fn allowed(self) -> bool {
        matches!(self, Decision::Once | Decision::Trust | Decision::Mine)
    }
}

/// Someone who wants to connect (the password or device key was already verified).
#[derive(Clone, Debug)]
pub struct Request {
    /// Device name, e.g. "mizur" or "Chrome on Android".
    pub name: String,
    /// How it connects, e.g. "RemoteFriends app · internet · 83.135.241.220".
    pub detail: String,
    /// A trusted device: it needed no password, only Allow / Deny are asked.
    pub trusted: bool,
    /// The request carries a device identity, so "Block" can recognise it next time.
    pub can_block: bool,
}

/// Ask the operator about a connection request.
pub(crate) fn ask(req: &Request) -> Decision {
    let who = if req.detail.is_empty() { req.name.clone() } else { format!("{} ({})", req.name, req.detail) };
    if std::env::var("REMOTE_FRIEND_AUTO_ACCEPT").map(|v| v == "1").unwrap_or(false) {
        status::notice(format!("{who}: accepted automatically (REMOTE_FRIEND_AUTO_ACCEPT=1)"));
        return Decision::Once;
    }
    // Development aid: test a trusted device's session ("Always allow") without clicking.
    #[cfg(debug_assertions)]
    if std::env::var("REMOTE_FRIEND_AUTO_ACCEPT").is_ok_and(|v| v == "trust") {
        return Decision::Trust;
    }
    // ...and one of "My devices" (from its next connection on).
    #[cfg(debug_assertions)]
    if std::env::var("REMOTE_FRIEND_AUTO_ACCEPT").is_ok_and(|v| v == "mine") {
        return Decision::Mine;
    }
    notify_desktop(req);
    crate::chime::play(crate::chime::Chime::Request);
    let decision = if status::ui_prompts() {
        match status::ask_ui(PromptKind::Connection(req.clone()), ASK_TIMEOUT) {
            Some(Answer::Connection(d)) if req.trusted && matches!(d, Decision::Trust | Decision::Mine) => Decision::Once,
            Some(Answer::Connection(Decision::Block)) if !req.can_block => Decision::Deny,
            Some(Answer::Connection(d)) => d,
            _ => Decision::Deny,
        }
    } else {
        let options = if req.trusted {
            "A = allow / N = deny / B = block"
        } else {
            "A = allow once / T = trust (no password next time, still asked) / M = my own device (never asked) / N = deny / B = block"
        };
        let kind = if req.trusted { "Trusted device" } else { "Connection request" };
        let answer = prompt_line(&format!("*** {kind}: {who}\n*** {options}  (30 s, default: deny)"), ASK_TIMEOUT);
        match answer.as_deref().map(|s| s.to_lowercase()) {
            Some(a) if !req.trusted && matches!(a.as_str(), "t" | "trust") => Decision::Trust,
            Some(a) if !req.trusted && matches!(a.as_str(), "m" | "mine") => Decision::Mine,
            Some(a) if req.can_block && matches!(a.as_str(), "b" | "block") => Decision::Block,
            Some(a) if yes(&a) => Decision::Once,
            _ => Decision::Deny,
        }
    };
    status::notice(format!(
        "{}: {}",
        req.name,
        match decision {
            Decision::Deny => "denied",
            Decision::Block => "denied and blocked",
            Decision::Once => "allowed",
            Decision::Trust => "allowed and trusted (no password next time)",
            Decision::Mine => "allowed as your own device",
        }
    ));
    decision
}

/// A trusted device wants to use this computer's folders and disks (without system files)
/// in this session. No answer: only the shared folder.
pub(crate) fn ask_files(label: &str) -> bool {
    if std::env::var("REMOTE_FRIEND_AUTO_ACCEPT").is_ok_and(|v| v == "1" || (cfg!(debug_assertions) && v == "trust")) {
        status::notice(format!("{label}: file access allowed automatically (REMOTE_FRIEND_AUTO_ACCEPT)"));
        return true;
    }
    status::desktop_notify("RemoteFriends: file access", &format!("{label} wants to use the files on this computer"));
    let shared = crate::files::shared_shown();
    let yes = if status::ui_prompts() {
        let kind = PromptKind::FileAccess { label: label.to_string(), shared };
        matches!(status::ask_ui(kind, Duration::from_secs(60)), Some(Answer::Files(true)))
    } else {
        let question = format!(
            "*** {label} wants to use the folders on this computer (no system files).\n*** A = allow / N = only the shared folder {shared}  (60 s, default: only the shared folder)"
        );
        prompt_line(&question, Duration::from_secs(60)).is_some_and(|l| yes(&l))
    };
    status::notice(if yes {
        format!("{label} may use the folders on this computer (no system files)")
    } else {
        format!("{label} may use only the shared folder")
    });
    yes
}

/// First connection to a relay server: trust its certificate fingerprint?
pub(crate) fn trust_server(addr: &str, fingerprint: &str) -> bool {
    if status::ui_prompts() {
        let kind = PromptKind::TrustServer { addr: addr.to_string(), fingerprint: fingerprint.to_string() };
        return matches!(status::ask_ui(kind, Duration::from_secs(300)), Some(Answer::Trust(true)));
    }
    let question = format!(
        "*** First connection to server {addr}\n*** Certificate fingerprint: {fingerprint}\n*** Does it match the fingerprint printed at the end of the VPS setup? Trust and remember it? (y/n, 120 s)"
    );
    prompt_line(&question, Duration::from_secs(120)).is_some_and(|l| yes(&l))
}

/// Ask a terminal question and return the answer line (timeout / no stdin -> None).
fn prompt_line(question: &str, timeout: Duration) -> Option<String> {
    let _guard = ASK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let rx = lines().lock().unwrap_or_else(|e| e.into_inner());
    while rx.try_recv().is_ok() {}
    status::say(&format!("\x07{question}"));
    match rx.recv_timeout(timeout) {
        Ok(line) => Some(line),
        Err(RecvTimeoutError::Timeout) => {
            status::say("*** timed out: treated as NO");
            None
        }
        Err(RecvTimeoutError::Disconnected) => {
            status::say("*** no terminal input: cannot ask (use the desktop app, trusted devices or REMOTE_FRIEND_AUTO_ACCEPT=1)");
            None
        }
    }
}

// ---- known devices ----
//
// When the operator chooses "Always allow", the device receives a 256-bit token. The
// computer stores (~/.config/remotefriend/trusted_devices.json, 0600) its SHA-256 plus a
// salted PBKDF2 key of it, which lets the device log in end-to-end encrypted without the
// computer's password (that one changes when RemoteFriends starts). Entries from before v0.9
// only have the hash; they are upgraded the next time the device logs in with the password.
// Entries from before v0.14 have no `ask` field: they connected without a question then, so
// they stay the user's own devices.

#[derive(serde::Serialize, serde::Deserialize, Clone)]
struct Device {
    hash: String,
    label: String,
    added: u64,
    /// Public device id (see e2e::device_id); empty for entries from before v0.9.
    #[serde(default)]
    id: String,
    #[serde(default)]
    salt: String,
    #[serde(default)]
    key: String,
    #[serde(default)]
    last_used: u64,
    /// Trusted device: the operator is asked every time. False: one of the operator's own
    /// devices, which connects without a question.
    #[serde(default)]
    ask: bool,
    /// The viewer's install id (see AuthMsg), so a block also covers a later password login.
    #[serde(default)]
    vid: String,
}

/// A known device as shown in the app.
#[derive(Clone, Debug)]
pub struct TrustedDevice {
    /// Stable handle for `remove_device`, `set_device_mine` and `block_device`.
    pub handle: String,
    pub label: String,
    pub added: u64,
    pub last_used: u64,
    /// One of the user's own devices (connects without a question).
    pub mine: bool,
}

/// How a known device may connect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Trust {
    /// Without password; the operator is asked.
    Trusted,
    /// Without password and without a question.
    Mine,
}

impl Device {
    fn trust(&self) -> Trust {
        if self.ask { Trust::Trusted } else { Trust::Mine }
    }
}

/// Key material for a device login.
pub(crate) struct DeviceKey {
    pub salt: [u8; remote_friend_common::e2e::SALT_LEN],
    pub key: [u8; 32],
    pub label: String,
    /// One-time grant (switching sides): consumed by the login.
    pub temporary: bool,
    /// Asked or not (a one-time grant is never asked).
    pub trust: Trust,
}

static DEVICES_LOCK: Mutex<()> = Mutex::new(());

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn devices_path() -> std::path::PathBuf {
    remote_friend_common::identity::config_dir().join("trusted_devices.json")
}

fn load_devices() -> Vec<Device> {
    std::fs::read(devices_path())
        .ok()
        .and_then(|d| serde_json::from_slice(&d).ok())
        .unwrap_or_default()
}

fn save_devices(list: &[Device]) {
    let data = serde_json::to_vec_pretty(list).unwrap_or_default();
    if let Err(e) = remote_friend_common::identity::write_private(&devices_path(), &data) {
        tracing::warn!("could not write trusted device list: {e}");
    }
}

fn token_hash(token: &str) -> Option<String> {
    let token = token.trim().to_ascii_lowercase();
    (token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| remote_friend_common::fingerprint_full(token.as_bytes()))
}

fn with_login_key(mut d: Device, token: &str) -> Device {
    let (salt, key) = remote_friend_common::e2e::device_key(token);
    d.id = remote_friend_common::e2e::device_id(token);
    d.salt = hex::encode(salt);
    d.key = hex::encode(key);
    d
}

/// Remember a device and return the token to hand to the client. `vid`: the viewer's install id.
pub(crate) fn trust_device(label: &str, vid: &str, trust: Trust) -> String {
    let token = remote_friend_common::new_secret_hex().to_ascii_lowercase();
    let device = Device {
        hash: token_hash(&token).expect("64 hex chars"),
        label: label.chars().take(80).collect(),
        added: now_secs(),
        id: String::new(),
        salt: String::new(),
        key: String::new(),
        last_used: now_secs(),
        ask: trust == Trust::Trusted,
        vid: vid.to_string(),
    };
    let device = with_login_key(device, &token);
    let _g = DEVICES_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut list = load_devices();
    // A device that is trusted again replaces its old entry (same install).
    if !vid.is_empty() {
        list.retain(|d| d.vid != vid);
    }
    if list.len() >= 32 {
        list.remove(0);
    }
    list.push(device);
    save_devices(&list);
    token
}

/// Password login that also presented a device token from before v0.9: is it a known device?
/// Such entries get their login key now, so the device can log in without the password next time.
/// Returns its trust level and public device id.
pub(crate) fn legacy_trust(token: &str) -> Option<(Trust, String)> {
    let hash = token_hash(token)?;
    let _g = DEVICES_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut list = load_devices();
    let pos = list.iter().position(|d| remote_friend_common::constant_time_eq(d.hash.as_bytes(), hash.as_bytes()))?;
    let mut d = list[pos].clone();
    if d.key.is_empty() {
        d = with_login_key(d, token);
    }
    d.last_used = now_secs();
    let trust = d.trust();
    let id = d.id.clone();
    list[pos] = d;
    save_devices(&list);
    Some((trust, id))
}

/// Key material for a device login, by public device id.
pub(crate) fn device_login_key(id: &str) -> Option<DeviceKey> {
    if let Some(k) = take_temporary(id) {
        return Some(k);
    }
    let _g = DEVICES_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let d = load_devices().into_iter().find(|d| !d.id.is_empty() && d.id == id)?;
    let salt = hex::decode(&d.salt).ok()?.try_into().ok()?;
    let key = hex::decode(&d.key).ok()?.try_into().ok()?;
    let trust = d.trust();
    Some(DeviceKey { salt, key, label: d.label, temporary: false, trust })
}

/// A successful device login: remember when the device was last used and what it calls itself
/// now (its user may have set a name since it was trusted).
pub(crate) fn device_used(id: &str, name: &str) {
    let _g = DEVICES_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut list = load_devices();
    if let Some(d) = list.iter_mut().find(|d| d.id == id) {
        d.last_used = now_secs();
        if !name.trim().is_empty() {
            d.label = name.trim().chars().take(80).collect();
        }
        save_devices(&list);
    }
}

pub fn trusted_count() -> usize {
    load_devices().len()
}

/// Known devices (trusted and own), most recently used first.
pub fn trusted_devices() -> Vec<TrustedDevice> {
    let mut list: Vec<TrustedDevice> = load_devices()
        .into_iter()
        .map(|d| TrustedDevice {
            mine: d.trust() == Trust::Mine,
            handle: d.hash,
            label: d.label,
            added: d.added,
            last_used: d.last_used.max(d.added),
        })
        .collect();
    list.sort_by(|a, b| b.last_used.cmp(&a.last_used));
    list
}

/// Remove one known device (it will need the password and approval again).
pub fn remove_device(handle: &str) -> bool {
    let _g = DEVICES_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut list = load_devices();
    let before = list.len();
    list.retain(|d| d.hash != handle);
    let removed = list.len() != before;
    if removed {
        save_devices(&list);
        revoke_all_resumes();
    }
    removed
}

/// Make a known device one of the user's own (connects without a question) or a trusted
/// device again (asked every time).
pub fn set_device_mine(handle: &str, mine: bool) -> bool {
    let _g = DEVICES_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut list = load_devices();
    let Some(d) = list.iter_mut().find(|d| d.hash == handle) else { return false };
    d.ask = !mine;
    save_devices(&list);
    if !mine {
        revoke_all_resumes();
    }
    true
}

/// Forget all known devices. Returns how many were removed.
pub(crate) fn forget_devices() -> usize {
    let _g = DEVICES_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let n = load_devices().len();
    let _ = std::fs::remove_file(devices_path());
    revoke_all_resumes();
    n
}

// ---- blocked devices ----
//
// A blocked device is refused without asking, even with the right password. It is recognised
// by its install id (sent by every viewer since v0.14) or its device key id.
// ~/.config/remotefriend/blocked_devices.json, 0600.

#[derive(serde::Serialize, serde::Deserialize, Clone)]
struct Blocked {
    /// Handle for the app (random).
    handle: String,
    label: String,
    #[serde(default)]
    vid: String,
    #[serde(default)]
    device: String,
    added: u64,
}

/// A blocked device as shown in the app.
#[derive(Clone, Debug)]
pub struct BlockedDevice {
    pub handle: String,
    pub label: String,
    pub added: u64,
}

fn blocked_path() -> std::path::PathBuf {
    remote_friend_common::identity::config_dir().join("blocked_devices.json")
}

fn load_blocked() -> Vec<Blocked> {
    std::fs::read(blocked_path()).ok().and_then(|d| serde_json::from_slice(&d).ok()).unwrap_or_default()
}

fn save_blocked(list: &[Blocked]) {
    let data = serde_json::to_vec_pretty(list).unwrap_or_default();
    if let Err(e) = remote_friend_common::identity::write_private(&blocked_path(), &data) {
        tracing::warn!("could not write blocked device list: {e}");
    }
}

/// Block a viewer by its install id and/or device key id; it is also forgotten as a known device.
pub(crate) fn block(label: &str, vid: &str, device: &str) {
    if vid.is_empty() && device.is_empty() {
        return;
    }
    let _g = DEVICES_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut devices = load_devices();
    let before = devices.len();
    devices.retain(|d| !((!vid.is_empty() && d.vid == vid) || (!device.is_empty() && d.id == device)));
    if devices.len() != before {
        save_devices(&devices);
    }
    let mut list = load_blocked();
    if list.len() >= 256 {
        list.remove(0);
    }
    list.push(Blocked {
        handle: remote_friend_common::new_secret_hex()[..16].to_string(),
        label: label.chars().take(80).collect(),
        vid: vid.to_string(),
        device: device.to_string(),
        added: now_secs(),
    });
    save_blocked(&list);
    if vid.is_empty() {
        revoke_all_resumes();
    } else {
        revoke_resumes_for_vid(vid);
    }
}

/// Block a known device from the device list.
pub fn block_device(handle: &str) -> bool {
    let Some(d) = load_devices().into_iter().find(|d| d.hash == handle) else { return false };
    block(&d.label, &d.vid, &d.id);
    true
}

/// Is this viewer blocked?
pub(crate) fn is_blocked(vid: &str, device: &str) -> bool {
    load_blocked()
        .iter()
        .any(|b| (!vid.is_empty() && b.vid == vid) || (!device.is_empty() && b.device == device))
}

/// Blocked devices, newest first.
pub fn blocked_devices() -> Vec<BlockedDevice> {
    let mut list: Vec<BlockedDevice> =
        load_blocked().into_iter().map(|b| BlockedDevice { handle: b.handle, label: b.label, added: b.added }).collect();
    list.reverse();
    list
}

/// Unblock a device: it can ask again (with the password).
pub fn unblock(handle: &str) -> bool {
    let _g = DEVICES_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut list = load_blocked();
    let before = list.len();
    list.retain(|b| b.handle != handle);
    let removed = list.len() != before;
    if removed {
        save_blocked(&list);
    }
    removed
}

// One-time grants: "switch sides" lets the computer we are controlling connect back to us
// once, within a few minutes, without our password and without asking.
static TEMPORARY: Mutex<Vec<(String, DeviceKeyStored, std::time::Instant)>> = Mutex::new(Vec::new());
const TEMPORARY_TTL: Duration = Duration::from_secs(180);

struct DeviceKeyStored {
    salt: [u8; remote_friend_common::e2e::SALT_LEN],
    key: [u8; 32],
    label: String,
}

/// Grant a one-time login and return its token.
pub fn grant_temporary(label: &str) -> String {
    let token = remote_friend_common::new_secret_hex().to_ascii_lowercase();
    let (salt, key) = remote_friend_common::e2e::device_key(&token);
    let id = remote_friend_common::e2e::device_id(&token);
    let mut list = TEMPORARY.lock().unwrap_or_else(|e| e.into_inner());
    list.retain(|(_, _, t)| t.elapsed() < TEMPORARY_TTL);
    list.push((id, DeviceKeyStored { salt, key, label: label.chars().take(80).collect() }, std::time::Instant::now()));
    token
}

fn take_temporary(id: &str) -> Option<DeviceKey> {
    let mut list = TEMPORARY.lock().unwrap_or_else(|e| e.into_inner());
    list.retain(|(_, _, t)| t.elapsed() < TEMPORARY_TTL);
    let pos = list.iter().position(|(i, _, _)| i == id)?;
    let (_, k, _) = list.remove(pos);
    Some(DeviceKey { salt: k.salt, key: k.key, label: k.label, temporary: true, trust: Trust::Mine })
}

// ---- resume token ----
//
// When an approved session drops briefly (phone switched networks, tab went to the
// background) nobody should have to approve it again. Single use, valid for 3 minutes,
// bound to the same viewer install id, required TOGETHER with the password (it does not
// replace it), and revoked immediately when either side disconnects intentionally, the
// password changes, or device trust is reduced.

struct Resume {
    token: String,
    session: u64,
    vid: String,
    access: crate::sessions::Access,
    created: std::time::Instant,
}

static RESUME: Mutex<Vec<Resume>> = Mutex::new(Vec::new());
const RESUME_TTL: Duration = Duration::from_secs(180);

pub(crate) fn grant_resume(session: u64, vid: &str, access: crate::sessions::Access) -> String {
    let token = remote_friend_common::new_secret_hex()[..32].to_string();
    let mut list = RESUME.lock().unwrap_or_else(|e| e.into_inner());
    list.retain(|r| r.created.elapsed() < RESUME_TTL && r.session != session);
    if list.len() >= 16 {
        list.remove(0);
    }
    list.push(Resume {
        token: token.clone(),
        session,
        vid: vid.to_string(),
        access,
        created: std::time::Instant::now(),
    });
    token
}

/// Consumes the token if valid (and from the same viewer install) and returns the session's access level.
pub(crate) fn consume_resume(token: &str, vid: &str) -> Option<crate::sessions::Access> {
    if token.len() != 32 {
        return None;
    }
    let mut list = RESUME.lock().unwrap_or_else(|e| e.into_inner());
    list.retain(|r| r.created.elapsed() < RESUME_TTL);
    let pos = list.iter().position(|r| {
        remote_friend_common::constant_time_eq(r.token.as_bytes(), token.as_bytes())
            && (r.vid.is_empty() || r.vid == vid)
    })?;
    Some(list.remove(pos).access)
}

/// Revoke the resume token of a session that was ended on purpose (Disconnect / bye).
pub(crate) fn revoke_resume(session: u64) {
    RESUME.lock().unwrap_or_else(|e| e.into_inner()).retain(|r| r.session != session);
}

fn revoke_resumes_for_vid(vid: &str) {
    if !vid.is_empty() {
        RESUME.lock().unwrap_or_else(|e| e.into_inner()).retain(|r| r.vid != vid);
    }
}

/// Revoke every pending resume token (password changed, device removed or downgraded).
pub(crate) fn revoke_all_resumes() {
    RESUME.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn devices_from_before_trust_levels_stay_own_devices() {
        let old: Device = serde_json::from_str(r#"{"hash":"h","label":"laptop","added":1,"id":"i","salt":"","key":""}"#).unwrap();
        assert_eq!(old.trust(), Trust::Mine);
        let trusted: Device = serde_json::from_str(r#"{"hash":"h","label":"ali","added":1,"ask":true}"#).unwrap();
        assert_eq!(trusted.trust(), Trust::Trusted);
    }

    #[test]
    fn only_allowing_decisions_allow() {
        assert!(Decision::Once.allowed() && Decision::Trust.allowed() && Decision::Mine.allowed());
        assert!(!Decision::Deny.allowed() && !Decision::Block.allowed());
    }

    #[test]
    fn resume_tokens_are_single_use_bound_and_revoked_on_disconnect() {
        use crate::sessions::Access;
        let t = grant_resume(101, "viewer_a_01234567", Access::Trusted);
        // Another viewer install cannot use it.
        assert_eq!(consume_resume(&t, "viewer_b_01234567"), None);
        // The same viewer gets its original access level, once.
        assert_eq!(consume_resume(&t, "viewer_a_01234567"), Some(Access::Trusted));
        assert_eq!(consume_resume(&t, "viewer_a_01234567"), None);
        assert_eq!(consume_resume("00000000000000000000000000000000", "viewer_a_01234567"), None);
        // Revoking on Disconnect immediately invalidates it.
        let t2 = grant_resume(102, "viewer_a_01234567", Access::Guest);
        revoke_resume(102);
        assert_eq!(consume_resume(&t2, "viewer_a_01234567"), None);
        // Revoking all (e.g. password change) invalidates everything.
        let t3 = grant_resume(103, "viewer_a_01234567", Access::Mine);
        revoke_all_resumes();
        assert_eq!(consume_resume(&t3, "viewer_a_01234567"), None);
    }
}
