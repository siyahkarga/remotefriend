//! Persistent identity and settings files (~/.config/remotefriend/).

use std::io::Write;
use std::path::{Path, PathBuf};

pub fn config_dir() -> PathBuf {
    let base = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| std::env::temp_dir().to_string_lossy().into_owned());
    let d = PathBuf::from(base).join(".config/remotefriend");
    let _ = std::fs::create_dir_all(&d);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700));
    }
    d
}

/// Writes sensitive settings with 0600 permissions on Unix, all at once: the data goes to a new
/// file next to it, which then replaces the old one before waiting for the disk. A crash, a
/// forced quit or the restart after an update never leaves a half-written or empty file (saved
/// passwords, device keys and the list of trusted devices would be lost): it is the old file or
/// the new one, and so is what other threads read meanwhile.
pub fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = path.with_file_name(format!(".{name}.{}.{n}.tmp", std::process::id()));
    let written = (|| {
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).write(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(data)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
            std::fs::rename(&tmp, path)?;
            // The file is in place: a quit from here on keeps it whole.
            f.sync_all()?;
        }
        #[cfg(not(unix))]
        {
            // Windows replaces a file that is still open less reliably: close it first.
            f.sync_all()?;
            drop(f);
            std::fs::rename(&tmp, path)?;
        }
        Ok::<_, std::io::Error>(())
    })();
    if written.is_err() && tmp.exists() {
        let _ = std::fs::remove_file(&tmp);
    }
    remove_stale_temp_files(path, &name);
    written
}

/// Temporary files of writes that a quit interrupted (older than a minute: not in progress).
fn remove_stale_temp_files(path: &Path, name: &str) {
    let Some(dir) = path.parent() else { return };
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let prefix = format!(".{name}.");
    for e in entries.flatten() {
        let file = e.file_name().to_string_lossy().into_owned();
        if !(file.starts_with(&prefix) && file.ends_with(".tmp")) {
            continue;
        }
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > std::time::Duration::from_secs(60));
        if old {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// Persistent 9-digit host ID (generated with a CSPRNG and saved if missing).
pub fn load_or_create_host_id() -> String {
    let p = config_dir().join("host_id");
    if let Ok(id) = std::fs::read_to_string(&p) {
        let id = id.trim().to_string();
        if id.len() == 9 && id.chars().all(|c| c.is_ascii_digit()) {
            return id;
        }
    }
    let id = super::new_host_id();
    let _ = write_private(&p, id.as_bytes());
    id
}

/// Persistent 256-bit secret proving the host's identity to the relay.
/// Never shown to clients; only used for host<->relay registration inside TLS.
pub fn load_or_create_host_secret() -> String {
    let p = config_dir().join("host_secret");
    if let Ok(secret) = std::fs::read_to_string(&p) {
        let secret = secret.trim().to_ascii_lowercase();
        if secret.len() == 64 && secret.chars().all(|c| c.is_ascii_hexdigit()) {
            return secret;
        }
    }
    let secret = super::new_secret_hex();
    let _ = write_private(&p, secret.as_bytes());
    secret
}

/// The built-in relay, used when Settings name none: its address, the SHA-256 fingerprint of its
/// certificate (pinned, so nobody is asked whether to trust it) and its web page for phones.
/// They come from the build (RF_DEFAULT_SERVER, RF_DEFAULT_SERVER_FP, RF_DEFAULT_WEB_URL; the
/// release builds set them), so the source names no server. Without them there is no built-in
/// server and the app works on the local network until one is set in Settings.
pub const DEFAULT_SERVER: &str = match option_env!("RF_DEFAULT_SERVER") {
    Some(s) => s,
    None => "",
};
pub const DEFAULT_SERVER_FP: &str = match option_env!("RF_DEFAULT_SERVER_FP") {
    Some(s) => s,
    None => "",
};
pub const DEFAULT_WEB_URL: &str = match option_env!("RF_DEFAULT_WEB_URL") {
    Some(s) => s,
    None => "",
};

/// Relay server settings (address + pinned certificate fingerprint + public web URL).
#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, Default)]
pub struct RvConfig {
    pub server: String,
    pub fp: String,
    /// Address phones/browsers open (e.g. https://remote.example.com). Optional.
    #[serde(default)]
    pub web_url: String,
    /// Access key for the server (from its owner): lets this computer register there.
    #[serde(default)]
    pub register_key: String,
    /// Local network only: no server at all, not even the default one.
    #[serde(default)]
    pub no_server: bool,
}

/// Host settings (~/.config/remotefriend/settings.json).
#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, Default)]
pub struct HostSettings {
    /// Accept direct connections from the local network (off: only via the server).
    #[serde(default)]
    pub lan: bool,
    /// Old setting (v0.9): keep the same password. Replaced by `password_change`.
    #[serde(default)]
    pub fixed_password: bool,
    /// When the password changes: "never" (only by hand; the default, also when empty),
    /// "start" (each time RemoteFriends starts) or "session" (after every session that used it).
    #[serde(default)]
    pub password_change: String,
    /// Never try direct (peer-to-peer) connections; everything goes through the server.
    #[serde(default)]
    pub direct_off: bool,
    /// Viewers see everything; otherwise RemoteFriends and private apps are hidden (safe view).
    #[serde(default)]
    pub full_view: bool,
    /// Name parts of private apps hidden in the safe view (empty: the built-in list, unless
    /// `private_apps_set`).
    #[serde(default)]
    pub private_apps: Vec<String>,
    /// The user edited the private-app list: an empty list then means no private apps.
    #[serde(default)]
    pub private_apps_set: bool,
    /// The server owner's notices up to this id were shown once ("while you were away" doesn't
    /// show them again, whatever the server says).
    #[serde(default)]
    pub notices_shown_upto: u64,
    /// Don't ask blobidea.com for new versions.
    #[serde(default)]
    pub no_update_check: bool,
    /// Don't install updates by themselves (they are still offered).
    #[serde(default)]
    pub no_auto_update: bool,
    /// The app's welcome screen (sign in with email) was finished or skipped.
    #[serde(default)]
    pub welcome_done: bool,
    /// Screens viewers may switch to by themselves (indexes); empty: all of them. Other
    /// screens are shown only when this computer's user agrees.
    #[serde(default)]
    pub viewer_screens: Vec<usize>,
    /// No sounds when someone connects, disconnects or asks to connect.
    #[serde(default)]
    pub sounds_off: bool,
    /// The user's name, shown to the people they connect with (empty: the computer's name).
    #[serde(default)]
    pub nickname: String,
    /// The app asked for the name once (it can be set in Settings any time).
    #[serde(default)]
    pub nickname_asked: bool,
}

pub fn load_host_settings() -> HostSettings {
    std::fs::read_to_string(config_dir().join("settings.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save_host_settings(s: &HostSettings) {
    let data = serde_json::to_vec_pretty(s).unwrap_or_default();
    let _ = write_private(&config_dir().join("settings.json"), &data);
}

/// Relay settings as used for connections: the default server when none is saved.
pub fn load_rv_config() -> RvConfig {
    let mut c = load_rv_config_saved();
    if c.no_server {
        c.server.clear();
    } else if c.server.trim().is_empty() && !DEFAULT_SERVER.is_empty() {
        c.server = DEFAULT_SERVER.into();
        c.fp = DEFAULT_SERVER_FP.into();
        if c.web_url.trim().is_empty() {
            c.web_url = DEFAULT_WEB_URL.into();
        }
    }
    c
}

/// Relay settings exactly as saved (empty server: the default one).
pub fn load_rv_config_saved() -> RvConfig {
    let p = config_dir().join("rendezvous.json");
    std::fs::read_to_string(p)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save_rv_config(c: &RvConfig) {
    let p = config_dir().join("rendezvous.json");
    let data = serde_json::to_vec_pretty(c).unwrap_or_default();
    let _ = write_private(&p, &data);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_files_are_replaced_whole() {
        let dir = std::env::temp_dir().join(format!("rf-write-private-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("recents.json");
        write_private(&p, b"[1,2,3]").unwrap();
        write_private(&p, b"[4]").unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"[4]");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        }
        // Nothing is left next to it.
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
