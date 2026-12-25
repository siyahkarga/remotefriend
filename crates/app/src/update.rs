//! Updates. Twice a day the app asks blobidea.com which version is current (the manifest the
//! download page uses); only the request itself is sent. Settings → General turns it off.
//!
//! Installing: the manifest is trusted only with a valid Ed25519 signature from the release key
//! (manifest.sig, made on the release PC by deploy/publish-website.sh). The installer for this
//! system is downloaded from blobidea.com, checked against the size and SHA-256 in the signed
//! manifest, and only then run:
//! - Windows: the setup program, silently (it closes RemoteFriends), then RemoteFriends starts again.
//! - macOS: the app in the disk image replaces this one, then it starts again.
//! - Linux .deb: `pkexec apt-get install` (the desktop asks for the password), then a restart.
//! - Linux tar.gz (~/.local): its install.sh, then a restart.
//!
//! Anything else (a self-built copy, an unknown install place) only gets the download page.

use anyhow::{bail, Context, Result};
use base64::Engine;
use sha2::Digest;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const HOST: &str = "blobidea.com";
const DIR: &str = "/downloads/remotefriend/";
pub const DOWNLOAD_PAGE: &str = "https://blobidea.com/products/remotefriend";
/// Public half of the release signing key (deploy/make-update-key.sh). Empty: updates are
/// only offered as a download.
const UPDATE_PUBLIC_KEY: &str = "VITwryCXz1tAZD25eSss3miNIOkMyfH0PT8/XKl2i5o=";

#[derive(Clone, Debug, PartialEq)]
pub struct Update {
    pub version: String,
    /// The installed version has a known security problem that this one fixes.
    pub security: bool,
    /// The installer for this system, from a signed manifest; None: download page only.
    pub install: Option<Installer>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Installer {
    pub file: String,
    pub size: u64,
    pub sha256: String,
    /// The desktop asks for the computer's password (Linux .deb).
    pub needs_password: bool,
}

/// Where an update stands, for the strip above the page.
#[derive(Clone, Debug, Default)]
pub enum Progress {
    #[default]
    Idle,
    /// Another program (its name) installs software now; the update starts when it is done.
    Waiting(String),
    Downloading(u64, u64),
    Checking,
    /// The installer runs; the app restarts or quits by itself.
    Installing,
    Failed(String),
}

pub fn enabled() -> bool {
    !remote_friend_common::identity::load_host_settings().no_update_check
}

pub fn set_enabled(on: bool) {
    let mut s = remote_friend_common::identity::load_host_settings();
    s.no_update_check = !on;
    remote_friend_common::identity::save_host_settings(&s);
}

/// Install updates without a click (when nobody is connected and no password is needed).
pub fn automatic() -> bool {
    !remote_friend_common::identity::load_host_settings().no_auto_update
}

pub fn set_automatic(on: bool) {
    let mut s = remote_friend_common::identity::load_host_settings();
    s.no_auto_update = !on;
    remote_friend_common::identity::save_host_settings(&s);
}

/// Checks in the background and fills `slot` when a newer version exists.
pub fn start(slot: Arc<Mutex<Option<Update>>>, ctx: egui::Context) {
    std::thread::spawn(move || {
        let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
            return;
        };
        rt.block_on(async move {
            tokio::time::sleep(Duration::from_secs(20)).await;
            loop {
                if enabled() {
                    match check().await {
                        Ok(update) => {
                            if let Some(u) = &update {
                                tracing::info!("update available: {} (security: {}, installable: {})", u.version, u.security, u.install.is_some());
                            }
                            *slot.lock().unwrap() = update;
                            ctx.request_repaint();
                        }
                        Err(e) => tracing::debug!("update check failed: {e:#}"),
                    }
                }
                tokio::time::sleep(Duration::from_secs(12 * 3600)).await;
            }
        });
    });
}

async fn check() -> Result<Option<Update>> {
    let manifest_bytes = get(&format!("{DIR}manifest.json"), 64 * 1024, |_, _| {}).await?;
    let manifest: serde_json::Value = serde_json::from_slice(&manifest_bytes)?;
    // An unsigned or badly signed manifest still tells that a version exists, but nothing from
    // it is installed.
    let signed = match get(&format!("{DIR}manifest.sig"), 4096, |_, _| {}).await {
        Ok(sig) => verify(&manifest_bytes, &sig),
        Err(_) => false,
    };
    if !signed {
        tracing::debug!("update manifest is not signed with the release key: download only");
    }
    Ok(evaluate(&manifest, env!("CARGO_PKG_VERSION"), signed.then(install_kind).flatten()))
}

/// Ed25519 signature (base64 text) of the manifest bytes by the release key.
fn verify(manifest: &[u8], sig_b64: &[u8]) -> bool {
    let b64 = base64::engine::general_purpose::STANDARD;
    let (Ok(key), Ok(sig)) = (b64.decode(UPDATE_PUBLIC_KEY), b64.decode(String::from_utf8_lossy(sig_b64).trim())) else {
        return false;
    };
    key.len() == 32 && ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, &key).verify(manifest, &sig).is_ok()
}

/// GET a file from blobidea.com (HTTP/1.0 over TLS), at most `limit` bytes.
async fn get(path: &str, limit: u64, mut progress: impl FnMut(u64, u64)) -> Result<Vec<u8>> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut tls = remote_friend_common::tls::tls_connect(&format!("{HOST}:443"), HOST, None).await?;
    // HTTP/1.0: the answer comes in one piece, no chunked encoding to undo.
    let request = format!(
        "GET {path} HTTP/1.0\r\nHost: {HOST}\r\nUser-Agent: RemoteFriend/{}\r\n\r\n",
        env!("CARGO_PKG_VERSION")
    );
    tls.write_all(request.as_bytes()).await?;
    let mut data = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut body_at = None;
    let mut total = 0u64;
    loop {
        let n = tokio::time::timeout(Duration::from_secs(30), tls.read(&mut buf)).await.context("download stalled")??;
        if n == 0 {
            break;
        }
        data.extend_from_slice(&buf[..n]);
        if body_at.is_none() {
            if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&data[..end]).to_string();
                let status = head.split_whitespace().nth(1).unwrap_or("");
                if status != "200" {
                    bail!("HTTP {status}");
                }
                total = head
                    .lines()
                    .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap_or(0)))
                    .unwrap_or(0);
                body_at = Some(end + 4);
            }
        }
        if let Some(at) = body_at {
            let got = (data.len() - at) as u64;
            if got > limit {
                bail!("file larger than expected");
            }
            progress(got, total);
        }
    }
    let at = body_at.context("malformed HTTP answer")?;
    Ok(data.split_off(at))
}

fn parse_version(v: &str) -> Option<(u32, u32, u32)> {
    let mut parts = v.trim().trim_start_matches('v').split('.').map(|p| p.parse::<u32>().ok());
    Some((parts.next()??, parts.next()??, parts.next().flatten().unwrap_or(0)))
}

fn newer(candidate: &str, current: &str) -> bool {
    matches!((parse_version(candidate), parse_version(current)), (Some(a), Some(b)) if a > b)
}

/// `security_since`: the first version that fixes the newest known security problem.
/// `kind`: how this copy was installed, when the manifest is signed.
fn evaluate(manifest: &serde_json::Value, current: &str, kind: Option<Kind>) -> Option<Update> {
    let version = manifest.get("version")?.as_str()?;
    if !newer(version, current) {
        return None;
    }
    let security = manifest
        .get("security_since")
        .and_then(|v| v.as_str())
        .is_some_and(|fixed| newer(fixed, current));
    let install = kind.and_then(|kind| {
        let name = kind.file();
        let entry = manifest.get("files")?.as_array()?.iter().find(|f| f.get("file").and_then(|n| n.as_str()) == Some(name))?;
        let sha256 = entry.get("sha256")?.as_str()?.to_ascii_lowercase();
        let size = entry.get("size")?.as_u64()?;
        (sha256.len() == 64 && sha256.bytes().all(|b| b.is_ascii_hexdigit()) && size > 0 && size < 512 << 20).then(|| Installer {
            file: name.to_string(),
            size,
            sha256,
            needs_password: matches!(kind, Kind::Deb),
        })
    });
    Some(Update { version: version.to_string(), security, install })
}

/// How this copy of RemoteFriends was installed.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    WindowsSetup,
    MacApp,
    Deb,
    Tarball,
}

impl Kind {
    fn file(self) -> &'static str {
        match self {
            Kind::WindowsSetup => "RemoteFriend-Setup.exe",
            Kind::MacApp => "RemoteFriend-macOS.dmg",
            Kind::Deb => "RemoteFriend-linux-amd64.deb",
            Kind::Tarball => "RemoteFriend-linux-x86_64.tar.gz",
        }
    }
}

fn install_kind() -> Option<Kind> {
    let exe = std::env::current_exe().ok()?;
    kind_for(&exe, std::env::var_os("HOME").map(PathBuf::from).as_deref())
}

fn kind_for(exe: &Path, home: Option<&Path>) -> Option<Kind> {
    let text = exe.to_string_lossy().replace('\\', "/").to_lowercase();
    if cfg!(windows) {
        return text.ends_with("/programs/remotefriend/remotefriend.exe").then_some(Kind::WindowsSetup);
    }
    if cfg!(target_os = "macos") {
        return text.contains(".app/contents/macos/").then_some(Kind::MacApp);
    }
    if !cfg!(target_arch = "x86_64") {
        return None;
    }
    if text == "/usr/bin/remotefriend" {
        return Some(Kind::Deb);
    }
    let local = home?.join(".local/bin/remotefriend");
    (exe == local).then_some(Kind::Tarball)
}

/// Download, check and install `update` in the background; `progress` tells the UI.
pub fn install(update: &Update, progress: Arc<Mutex<Progress>>, ctx: egui::Context) {
    let Some(inst) = update.install.clone() else { return };
    let version = update.version.clone();
    // Set at once: a second click must not start a second install.
    *progress.lock().unwrap() = Progress::Downloading(0, inst.size);
    std::thread::spawn(move || {
        let report = |p: Progress| {
            *progress.lock().unwrap() = p;
            ctx.request_repaint();
        };
        let result = (|| -> Result<()> {
            let kind = install_kind().context("unknown install place")?;
            if kind == Kind::Deb {
                wait_for_package_lock(|other| report(Progress::Waiting(other)))?;
            }
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
            let data = rt.block_on(get(&format!("{DIR}{}", inst.file), inst.size, |got, _| {
                report(Progress::Downloading(got, inst.size));
            }))?;
            report(Progress::Checking);
            let digest = hex::encode(sha2::Sha256::digest(&data));
            if data.len() as u64 != inst.size || digest != inst.sha256 {
                bail!("the download does not match the signed checksum");
            }
            let dir = std::env::temp_dir().join(format!("remotefriend-update-{version}"));
            let _ = std::fs::remove_dir_all(&dir);
            // Never a folder that is already there: in /tmp it could belong to another user, who
            // could swap the checked file.
            std::fs::create_dir(&dir).with_context(|| format!("cannot use {}", dir.display()))?;
            let file = dir.join(&inst.file);
            std::fs::write(&file, &data)?;
            report(Progress::Installing);
            run_installer(kind, &file, &dir)
        })();
        if let Err(e) = result {
            tracing::warn!("update failed: {e:#}");
            report(Progress::Failed(format!("{e:#}")));
        }
    });
}

fn run_installer(kind: Kind, file: &Path, dir: &Path) -> Result<()> {
    use std::process::Command;
    let exe = std::env::current_exe()?;
    match kind {
        Kind::WindowsSetup => {
            // The setup closes RemoteFriends itself; cmd waits for it and starts the new version.
            let line = format!("\"\"{}\" /S & start \"\" \"{}\"\"", file.display(), exe.display());
            let mut cmd = Command::new("cmd");
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                // cmd has its own quoting: the line goes in as it is.
                cmd.arg("/C").raw_arg(&line).creation_flags(0x0800_0000); // CREATE_NO_WINDOW
            }
            #[cfg(not(windows))]
            cmd.arg("/C").arg(&line);
            cmd.spawn()?;
            std::thread::sleep(Duration::from_secs(1));
            std::process::exit(0);
        }
        Kind::MacApp => {
            let bundle = exe.ancestors().find(|p| p.extension().is_some_and(|e| e == "app")).context("no app bundle")?.to_path_buf();
            let mount = dir.join("mnt");
            std::fs::create_dir_all(&mount)?;
            let ok = Command::new("hdiutil")
                .args(["attach", "-nobrowse", "-noautoopen", "-quiet", "-mountpoint"])
                .arg(&mount)
                .arg(file)
                .status()?
                .success();
            if !ok {
                bail!("could not open the disk image");
            }
            let app = std::fs::read_dir(&mount)?
                .filter_map(|e| e.ok().map(|e| e.path()))
                .find(|p| p.extension().is_some_and(|e| e == "app"));
            let replaced = app.context("no app in the disk image").and_then(|app| replace_bundle(&app, &bundle));
            let _ = Command::new("hdiutil").args(["detach", "-quiet"]).arg(&mount).status();
            replaced?;
            Command::new("open").arg("-n").arg(&bundle).spawn()?;
            std::process::exit(0);
        }
        Kind::Deb => {
            // Should another program start installing meanwhile, apt itself waits for it.
            let out = Command::new("pkexec")
                .args(["apt-get", "install", "-y", "-o", "DPkg::Lock::Timeout=60"])
                .arg(file)
                .output()
                .context("pkexec is missing")?;
            if !out.status.success() {
                let said = String::from_utf8_lossy(&out.stderr);
                tracing::warn!("pkexec apt-get: {}: {}", out.status, said.trim());
                bail!("{}", deb_error(out.status.code(), &said));
            }
            crate::restart_app();
            Ok(())
        }
        Kind::Tarball => {
            let ok = Command::new("tar").arg("-xzf").arg(file).arg("-C").arg(dir).status()?.success();
            if !ok {
                bail!("could not unpack the update");
            }
            let script = find_file(dir, "install.sh", 3).context("install.sh missing in the update")?;
            let ok = Command::new("sh").arg(&script).status()?.success();
            if !ok {
                bail!("install.sh failed");
            }
            crate::restart_app();
            Ok(())
        }
    }
}

/// Why `pkexec apt-get install` did not work, for the user.
fn deb_error(code: Option<i32>, stderr: &str) -> String {
    match code {
        Some(126) => "the password window was closed".into(),
        Some(127) => "the password was not accepted".into(),
        // The first error is the cause ("Could not get lock … held by process 1012 (apt)").
        _ => match stderr.lines().find_map(|l| l.trim().strip_prefix("E: ")) {
            Some(why) => format!("installing did not work: {why}"),
            None => "installing did not work".into(),
        },
    }
}

/// Linux packages: only one program at a time may install software, and an "apt upgrade" left at
/// its question in a terminal holds the others off for hours. Waits a minute for it, before
/// anything is downloaded or a password asked; then says what is in the way.
fn wait_for_package_lock(waiting: impl Fn(String)) -> Result<()> {
    let started = std::time::Instant::now();
    while let Some(other) = package_lock_holder() {
        if started.elapsed() > Duration::from_secs(60) {
            bail!("another program is installing software ({other}), perhaps in an open terminal. Finish or close it, then try again");
        }
        waiting(other);
        std::thread::sleep(Duration::from_secs(1));
    }
    Ok(())
}

/// The program that installs or removes packages right now.
#[cfg(target_os = "linux")]
fn package_lock_holder() -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let locks = std::fs::read_to_string("/proc/locks").ok()?;
    ["/var/lib/dpkg/lock-frontend", "/var/lib/dpkg/lock"].iter().find_map(|file| {
        let pid = lock_owner(&locks, std::fs::metadata(file).ok()?.ino())?;
        // Only root installs packages: another disk may have a locked file of the same number.
        if std::fs::metadata(format!("/proc/{pid}")).ok()?.uid() != 0 {
            return None;
        }
        Some(std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?.trim().to_string())
    })
}

#[cfg(not(target_os = "linux"))]
fn package_lock_holder() -> Option<String> {
    None
}

/// Who holds the write lock on the file with this number, from /proc/locks:
/// `17: POSIX  ADVISORY  WRITE 1012051 103:02:12199273 0 EOF` (`17: -> POSIX …` only waits).
#[cfg(any(target_os = "linux", test))]
fn lock_owner(locks: &str, inode: u64) -> Option<u32> {
    locks.lines().find_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let [_, _, _, "WRITE", pid, place, ..] = fields[..] else { return None };
        if place.rsplit(':').next()?.parse() != Ok(inode) {
            return None;
        }
        pid.parse().ok()
    })
}

/// Puts the new macOS app in place of this one, whole or not at all: the copy is made next to it
/// and its signature checked first. macOS refuses to start an app whose files don't match its
/// signature, and gives permissions only to one that does.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn replace_bundle(new: &Path, bundle: &Path) -> Result<()> {
    use std::process::Command;
    let ditto = |to: &Path| Command::new("/usr/bin/ditto").arg(new).arg(to).status().is_ok_and(|s| s.success());
    let intact = |app: &Path| {
        Command::new("/usr/bin/codesign").args(["--verify", "--deep", "--strict"]).arg(app).status().is_ok_and(|s| s.success())
    };
    if !intact(new) {
        bail!("the downloaded app is damaged (its signature doesn't match)");
    }
    let name = bundle.file_name().context("no app name")?.to_string_lossy().into_owned();
    let (staged, old) = (bundle.with_file_name(format!(".{name}.new")), bundle.with_file_name(format!(".{name}.old")));
    let clear = |p: &Path| {
        let _ = std::fs::remove_dir_all(p);
    };
    clear(&staged);
    clear(&old);
    if ditto(&staged) && intact(&staged) && std::fs::rename(bundle, &old).is_ok() {
        if let Err(e) = std::fs::rename(&staged, bundle) {
            std::fs::rename(&old, bundle).context("could not put the previous version back")?;
            clear(&staged);
            bail!("could not replace {}: {e}", bundle.display());
        }
        clear(&old);
        return Ok(());
    }
    clear(&staged);
    // Only the app itself may be written to, not the folder it is in.
    if !ditto(bundle) {
        bail!("could not replace {} (no write permission?)", bundle.display());
    }
    if !intact(bundle) {
        bail!("the update is not complete; please download RemoteFriends again");
    }
    Ok(())
}

fn find_file(dir: &Path, name: &str, depth: u32) -> Option<PathBuf> {
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        if path.file_name().is_some_and(|n| n == name) {
            return Some(path);
        }
        if depth > 0 && path.is_dir() {
            if let Some(found) = find_file(&path, name, depth - 1) {
                return Some(found);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest() -> serde_json::Value {
        serde_json::json!({"version": "0.12.3", "security_since": "0.12.1", "files": [
            {"file": "RemoteFriend-linux-amd64.deb", "size": 100, "sha256": "ab".repeat(32)},
        ]})
    }

    #[test]
    fn versions() {
        let m = manifest();
        assert_eq!(evaluate(&m, "0.12.3", None), None);
        assert_eq!(evaluate(&m, "0.12.2", None), Some(Update { version: "0.12.3".into(), security: false, install: None }));
        assert!(evaluate(&m, "0.12.0", None).unwrap().security);
        assert_eq!(evaluate(&serde_json::json!({"version": "0.13.0"}), "0.12.9", None).map(|u| u.security), Some(false));
        assert!(newer("0.10.0", "0.9.9"));
        assert_eq!(evaluate(&serde_json::json!({"version": "garbage"}), "0.1.0", None), None);
    }

    #[test]
    fn only_the_file_for_this_install_from_a_signed_manifest() {
        let deb = evaluate(&manifest(), "0.12.0", Some(Kind::Deb)).unwrap().install.unwrap();
        assert_eq!(deb.file, "RemoteFriend-linux-amd64.deb");
        assert!(deb.needs_password);
        // No entry for this kind: download page only.
        assert_eq!(evaluate(&manifest(), "0.12.0", Some(Kind::Tarball)).unwrap().install, None);
    }

    #[test]
    fn a_wrong_signature_is_refused() {
        // Whatever key is built in, garbage never verifies.
        assert!(!verify(b"{}", b"bm90IGEgc2lnbmF0dXJl"));
        assert!(!verify(b"{}", b""));
    }

    #[test]
    fn a_release_signature_verifies() {
        // Made with the release key the way deploy/publish-website.sh signs (openssl pkeyutl -rawin).
        let message = b"RemoteFriend update signature test\n";
        let signature = b"Ws/fsBCRtWR3QZZ7BtLQjg5Mo/7f5jtHyi8aoX5kTqO6qekoJ143/7hC5YWRAXG/erFkWRMWcsRBYWFlbxp8CQ==";
        assert!(verify(message, signature));
        assert!(!verify(b"RemoteFriend update signature test!", signature));
    }

    #[test]
    fn who_holds_the_package_lock() {
        let locks = "1: FLOCK  ADVISORY  WRITE 900 103:02:77 0 EOF\n\
                     2: POSIX  ADVISORY  READ 901 103:02:12199273 0 EOF\n\
                     3: POSIX  ADVISORY  WRITE 1012051 103:02:12199273 0 EOF\n\
                     3: -> POSIX  ADVISORY  WRITE 902 103:02:12199273 0 EOF\n\
                     4: -> POSIX  ADVISORY  WRITE 903 103:02:55 0 EOF\n";
        assert_eq!(lock_owner(locks, 12199273), Some(1012051));
        assert_eq!(lock_owner(locks, 55), None);
        assert_eq!(lock_owner(locks, 2199273), None);
        assert_eq!(lock_owner("", 1), None);
    }

    #[test]
    fn a_failed_deb_install_says_why() {
        let locked = "W: something\nE: Could not get lock /var/lib/dpkg/lock-frontend. It is held by process 1012051 (apt)\n\
                      E: Unable to acquire the dpkg frontend lock (/var/lib/dpkg/lock-frontend), is another process using it?\n";
        assert_eq!(
            deb_error(Some(100), locked),
            "installing did not work: Could not get lock /var/lib/dpkg/lock-frontend. It is held by process 1012051 (apt)"
        );
        assert_eq!(deb_error(Some(126), "Error executing command as another user: Request dismissed"), "the password window was closed");
        assert_eq!(deb_error(Some(127), "Error executing command as another user: Not authorized"), "the password was not accepted");
        assert_eq!(deb_error(None, ""), "installing did not work");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_mac_app_is_replaced_whole() {
        use std::process::Command;
        let dir = std::env::temp_dir().join(format!("rf-replace-{}", std::process::id()));
        let app = |place: &str, version: &str, extra: &str| {
            let app = dir.join(place).join("RemoteFriend.app");
            std::fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
            std::fs::create_dir_all(app.join("Contents/Resources")).unwrap();
            std::fs::copy("/bin/echo", app.join("Contents/MacOS/remotefriend")).unwrap();
            std::fs::write(app.join("Contents/Resources").join(extra), version).unwrap();
            std::fs::write(
                app.join("Contents/Info.plist"),
                format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?><plist version=\"1.0\"><dict><key>CFBundleIdentifier</key><string>io.remotefriend.test</string><key>CFBundleExecutable</key><string>remotefriend</string><key>CFBundleVersion</key><string>{version}</string></dict></plist>"),
            )
            .unwrap();
            assert!(Command::new("codesign").args(["--force", "--deep", "--sign", "-"]).arg(&app).status().unwrap().success());
            app
        };
        let (new, installed) = (app("image", "2", "new.txt"), app("Applications", "1", "old.txt"));
        replace_bundle(&new, &installed).unwrap();
        // The new version alone: a file only the old one had would break the signature.
        assert!(installed.join("Contents/Resources/new.txt").exists() && !installed.join("Contents/Resources/old.txt").exists());
        assert!(Command::new("codesign").args(["--verify", "--deep", "--strict"]).arg(&installed).status().unwrap().success());
        assert_eq!(std::fs::read_dir(dir.join("Applications")).unwrap().count(), 1);
        // A damaged download changes nothing.
        std::fs::write(new.join("Contents/Resources/new.txt"), "changed").unwrap();
        assert!(replace_bundle(&new, &installed).is_err());
        assert_eq!(std::fs::read_to_string(installed.join("Contents/Resources/new.txt")).unwrap(), "2");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn install_places_on_linux() {
        let home = Path::new("/home/ali");
        if cfg!(target_arch = "x86_64") {
            assert_eq!(kind_for(Path::new("/usr/bin/remotefriend"), Some(home)), Some(Kind::Deb));
            assert_eq!(kind_for(Path::new("/home/ali/.local/bin/remotefriend"), Some(home)), Some(Kind::Tarball));
        }
        assert_eq!(kind_for(Path::new("/home/ali/src/target/debug/remotefriend"), Some(home)), None);
    }

    /// Run by deploy/deb-update-test.sh in a closed-off copy: updates the program it runs as.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore]
    fn the_deb_updates_itself() {
        assert_eq!(install_kind(), Some(Kind::Deb), "only in deploy/deb-update-test.sh");
        remote_friend_common::tls::init_crypto();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let bytes = rt.block_on(get(&format!("{DIR}manifest.json"), 64 * 1024, |_, _| {})).unwrap();
        let update = evaluate(&serde_json::from_slice(&bytes).unwrap(), "0.0.1", Some(Kind::Deb)).unwrap();
        let progress = Arc::new(Mutex::new(Progress::Idle));
        install(&update, progress.clone(), egui::Context::default());
        let mut last = String::new();
        // When it works this process becomes the new version.
        loop {
            let now = progress.lock().unwrap().clone();
            let text = match &now {
                Progress::Downloading(..) => "Downloading".into(),
                other => format!("{other:?}"),
            };
            if text != last {
                eprintln!("progress: {text}");
                last = text;
            }
            if matches!(now, Progress::Failed(_)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Network: cargo test -p remotefriend -- --ignored live_manifest
    #[test]
    #[ignore]
    fn live_manifest() {
        remote_friend_common::tls::init_crypto();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let bytes = rt.block_on(get(&format!("{DIR}manifest.json"), 64 * 1024, |_, _| {})).unwrap();
        let manifest: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(parse_version(manifest["version"].as_str().unwrap()).is_some());
        assert!(evaluate(&manifest, "0.0.1", None).is_some());
    }
}
