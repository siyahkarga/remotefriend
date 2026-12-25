//! Networking for the viewer: connect to a host (LAN or via the relay), decode video,
//! send input. Runs on its own thread with a small tokio runtime.

use anyhow::{Context, Result};
use remote_friend_common::{Handshake, Packet, PROTOCOL_VERSION};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::mpsc::{channel, Receiver};

/// A computer found on the local network
#[derive(Clone)]
pub(crate) struct LanEntry {
    pub ip: String,
    pub name: String,
    pub port: u16,
    pub last_seen: Instant,
}

pub(crate) struct Shared {
    pub texture: Option<(egui::ColorImage, u32, u32)>, // latest frame
    pub status: String,
    pub host_w: u32,
    pub host_h: u32,
    pub fps: f32,
    /// Trust on first use: (server, fingerprint) waiting for the user's answer.
    pub tofu_pending: Option<(String, String)>,
    pub tofu_answer: Option<bool>,
    /// Connection failed or was rejected (viewer shows an error screen).
    pub failed: bool,
    /// Play the remote computer's sound (sent to the host when the session starts).
    pub sound: bool,
    /// Trusted-device token to log in with (no password needed).
    pub device: Option<String>,
    /// The computer chose "Always allow": save this token for next time.
    pub issued_device: Option<String>,
    /// The saved token was refused (the computer forgot this device).
    pub device_rejected: bool,
    /// From the welcome message: "windows", "macos" or "linux".
    pub host_os: String,
    /// From the welcome message: how the computer introduces itself, until the app took it.
    pub host_name: Option<String>,
    pub perms: Perms,
    /// Text copied on the remote computer, to put on this computer's clipboard.
    pub clip_in: Option<String>,
    /// Short message for the toolbar (permission changes, files...).
    pub banner: Option<(String, Instant)>,
    /// File being sent: (name, bytes confirmed by the computer, total).
    pub upload: Option<(String, u64, u64)>,
    /// The user canceled the upload (the sending thread stops and tells the computer).
    pub cancel_upload: bool,
    /// Last folder listing of the remote computer (file browser).
    pub remote_dir: Option<RemoteDir>,
    /// File being downloaded from the remote computer.
    pub download: Option<Transfer>,
    /// Where the last download was saved on this computer.
    pub downloaded: Option<String>,
    /// What the computer lets us reach among its files: "shared", "disk", "all", "wait"
    /// (its user is asked), "off", or "" (an older computer that doesn't say).
    pub files_level: String,
    /// The computer's shared folder (where files we send land when we may not choose).
    pub files_shared: String,
    /// Largest file we may send (0: the old default).
    pub files_max: u64,
    /// The access changed from "wait" to an answer: the file window lists the start again.
    pub files_refresh: bool,
    /// A folder listing was asked for and has not arrived yet (since when).
    pub ls_asked: Option<Instant>,
    /// Files sent in this session: (name, where it was saved on the computer), newest first.
    pub sent: Vec<(String, String)>,
    /// The computer's user asks to control this computer (switch sides).
    pub switch_req: bool,
    /// The computer accepted switching sides: close this viewer.
    pub switch_ok: bool,
    pub quality: String,
    /// Round trip time (ms) measured with pings.
    pub rtt: u32,
    /// The computer's screens and the one shown.
    pub monitors: Vec<ScreenInfo>,
    /// The computer's user said no to this screen (taken by the screen picker).
    pub screen_refused: Option<usize>,
    /// The computer's user answered a request for more screens (true: they share them now).
    pub share_answer: Option<bool>,
    pub monitor: usize,
    /// Traffic flows directly (peer-to-peer), not through the relay server.
    pub direct: bool,
    /// The computer accepted the login (the typed password can be remembered).
    pub login_ok: bool,
    /// The session started (stays set, unlike `login_ok`).
    pub accepted: bool,
    /// The password was wrong (forget a saved one).
    pub wrong_password: bool,
    /// This login checked the password (not a device-key login): a typed one may be saved.
    pub password_used: bool,
    /// The computer draws its pointer into the picture (hide ours over it).
    pub cursor_in_video: bool,
}

/// A folder on the remote computer.
#[derive(Clone, Debug, Default)]
pub(crate) struct RemoteDir {
    pub path: String,
    pub parent: Option<String>,
    /// (name, is folder, size)
    pub entries: Vec<(String, bool, u64)>,
    pub error: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct Transfer {
    pub id: u64,
    pub name: String,
    pub got: u64,
    pub total: u64,
}

/// What the computer's user currently allows this viewer to do.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Perms {
    pub control: bool,
    pub sound: bool,
    pub files: bool,
    pub clipboard: bool,
}

impl Default for Perms {
    fn default() -> Self {
        Self { control: true, sound: true, files: true, clipboard: true }
    }
}

impl Shared {
    pub(crate) fn new(sound: bool, device: Option<String>) -> Self {
        Self {
            texture: None,
            status: "Connecting...".into(),
            host_w: 0,
            host_h: 0,
            fps: 0.0,
            tofu_pending: None,
            tofu_answer: None,
            failed: false,
            sound,
            device,
            issued_device: None,
            device_rejected: false,
            host_os: String::new(),
            host_name: None,
            perms: Perms::default(),
            clip_in: None,
            banner: None,
            upload: None,
            cancel_upload: false,
            remote_dir: None,
            download: None,
            downloaded: None,
            files_level: String::new(),
            files_shared: String::new(),
            files_max: 0,
            files_refresh: false,
            ls_asked: None,
            sent: Vec::new(),
            switch_req: false,
            switch_ok: false,
            quality: String::new(),
            rtt: 0,
            monitors: Vec::new(),
            screen_refused: None,
            share_answer: None,
            monitor: 0,
            direct: false,
            login_ok: false,
            accepted: false,
            wrong_password: false,
            password_used: false,
            cursor_in_video: false,
        }
    }

    pub(crate) fn banner(&mut self, text: impl Into<String>) {
        self.banner = Some((text.into(), Instant::now()));
    }
}


pub(crate) async fn net_loop(
    host: &str,
    password: &str,
    shared: Arc<Mutex<Shared>>,
    rx_out: Receiver<Packet>,
    disconnect: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    let socket = remote_friend_common::tls::tcp_connect(host, std::time::Duration::from_secs(10))
        .await
        .with_context(|| format!("cannot connect to {host} (computer offline or wrong address?)"))?;
    remote_friend_common::tune_tcp(&socket);
    let (rd, wr) = socket.into_split();
    run_session(rd, wr, password, shared, rx_out, disconnect).await
}

/// Internet path via the relay: TLS -> Hello(ID) -> the computer dials back -> the same
/// end-to-end encrypted session (the relay only forwards ciphertext).
pub(crate) async fn net_loop_rv(
    server: &str,
    fp: Option<String>,
    id: &str,
    password: &str,
    shared: Arc<Mutex<Shared>>,
    rx_out: Receiver<Packet>,
    mut disconnect: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    use remote_friend_common::io::write_rv;
    use remote_friend_common::RvMsg;
    shared.lock().unwrap().status = format!("Connecting to the server ({server})...");
    let sni = server.split(':').next().unwrap_or("rv").to_string();
    // 1. Try the pinned fingerprint or the system roots
    let mut pinned: Option<String> = fp;
    let mut tls_stream = None;
    if pinned.is_none() {
        match remote_friend_common::tls::tls_connect(server, &sni, None).await {
            Ok(s) => tls_stream = Some(s),
            Err(_) => {} // falls through to trust-on-first-use / plain below
        }
    }
    // 2. Unknown server: show its fingerprint and save it if the user trusts it
    if tls_stream.is_none() && pinned.is_none() {
        if std::env::var("RF_PLAIN_OK").map(|v| v == "1").unwrap_or(false) {
            // test mode: unverified plain connection (below)
        } else if let Ok(fp_fetched) =
            remote_friend_common::tls::fetch_server_fingerprint(server, &sni).await
        {
            {
                let mut sh = shared.lock().unwrap();
                sh.status = "Waiting for you to confirm the server fingerprint...".into();
                sh.tofu_pending = Some((server.to_string(), fp_fetched.clone()));
                sh.tofu_answer = None;
            }
            // Wait for the user's decision (120 s)
            let mut answer = None;
            for _ in 0..600 {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                if disconnect.has_changed().unwrap_or(true) {
                    break;
                }
                if let Some(a) = shared.lock().unwrap().tofu_answer {
                    answer = Some(a);
                    break;
                }
            }
            {
                let mut sh = shared.lock().unwrap();
                sh.tofu_pending = None;
                sh.tofu_answer = None;
            }
            match answer {
                Some(true) => {
                    let mut cfg = remote_friend_common::identity::load_rv_config();
                    cfg.server = server.to_string();
                    cfg.fp = fp_fetched.clone();
                    remote_friend_common::identity::save_rv_config(&cfg);
                    pinned = Some(fp_fetched);
                }
                _ => {
                    shared.lock().unwrap().status = "The server was not trusted".into();
                    anyhow::bail!("server not trusted");
                }
            }
        }
    }
    let (rd, wr, mode): (BoxRd, BoxWr, &'static str) = if let Some(fp) = pinned.clone() {
        let s = remote_friend_common::tls::tls_connect(server, &sni, Some(fp)).await?;
        let (r, w) = tokio::io::split(s);
        (Box::new(r), Box::new(w), "TLS")
    } else if let Some(s) = tls_stream {
        let (r, w) = tokio::io::split(s);
        (Box::new(r), Box::new(w), "TLS-CA")
    } else if std::env::var("RF_PLAIN_OK").map(|v| v == "1").unwrap_or(false) {
        let s = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            tokio::net::TcpStream::connect(server),
        )
        .await
        .context("connection to the server timed out")??;
        remote_friend_common::tune_tcp(&s);
        let (r, w) = s.into_split();
        (Box::new(r), Box::new(w), "PLAIN")
    } else {
        anyhow::bail!("cannot connect securely to the server");
    };
    let _ = mode;
    // The password never goes to the server: it is proven end to end after the link is up.
    // When the computer does not dial back (its link to the server died unnoticed, e.g. after
    // sleep) the server says so; by then the computer is usually registering again: try again.
    let mut link = Some((rd, wr));
    let mut missed = 0;
    let (rd, wr) = loop {
        let (mut rd, mut wr) = match link.take() {
            Some(l) => l,
            None => relay_link(server, &sni, pinned.clone()).await?,
        };
        write_rv(
            &mut wr,
            &RvMsg::Hello { id: id.to_string(), auth: Some(remote_friend_common::e2e::RELAY_AUTH_MARKER.into()) },
        )
        .await?;
        let rejected = match wait_for_dial_back(&mut rd, &shared, &mut disconnect).await? {
            None => break (rd, wr),
            Some(m) => m,
        };
        if *disconnect.borrow() {
            return Ok(());
        }
        // "did not answer": the relay's dial-back timeout (or ours, with older relays);
        // "not online": right after that, the computer may still be registering again.
        let retry = rejected.contains("did not answer") || (missed > 0 && rejected.contains("not online"));
        if retry && missed < 2 {
            missed += 1;
            shared.lock().unwrap().status = "The computer did not answer; trying again...".into();
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_secs(4)) => {}
                _ = disconnect.changed() => return Ok(()),
            }
            continue;
        }
        let mut sh = shared.lock().unwrap();
        sh.status = format!("Rejected: {rejected}");
        sh.failed = true;
        drop(sh);
        anyhow::bail!("rejected: {rejected}");
    };
    run_session(rd, wr, password, shared, rx_out, disconnect).await
}

/// After Hello: None once the computer has dialed back (Accepted), else the server's reason.
/// The dial-back comes within seconds (the password and the approval come after it); older
/// servers only gave up after a minute, so this side stops waiting after 25 s.
async fn wait_for_dial_back(
    rd: &mut BoxRd,
    shared: &Arc<Mutex<Shared>>,
    disconnect: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<Option<String>> {
    use remote_friend_common::io::read_rv;
    use remote_friend_common::RvMsg;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(25);
    loop {
        if *disconnect.borrow() {
            return Ok(Some("canceled".into()));
        }
        let msg = tokio::select! {
            r = tokio::time::timeout_at(deadline, read_rv(rd)) => match r {
                Ok(m) => m?,
                Err(_) => return Ok(Some("the computer did not answer".into())),
            },
            _ = disconnect.changed() => return Ok(Some("canceled".into())),
        };
        match msg {
            RvMsg::Accepted => return Ok(None),
            RvMsg::Rejected(m) => return Ok(Some(m)),
            RvMsg::WaitApproval => {
                shared.lock().unwrap().status = "Waiting for the remote computer...".into();
            }
            _ => {}
        }
    }
}

/// Another link to the relay, trusted the same way as the first one.
async fn relay_link(server: &str, sni: &str, pinned: Option<String>) -> Result<(BoxRd, BoxWr)> {
    if pinned.is_none() && std::env::var("RF_PLAIN_OK").map(|v| v == "1").unwrap_or(false) {
        let s = remote_friend_common::tls::tcp_connect(server, std::time::Duration::from_secs(10)).await?;
        remote_friend_common::tune_tcp(&s);
        let (r, w) = s.into_split();
        return Ok((Box::new(r), Box::new(w)));
    }
    let s = remote_friend_common::tls::tls_connect(server, sni, pinned).await?;
    let (r, w) = tokio::io::split(s);
    Ok((Box::new(r), Box::new(w)))
}

type BoxRd = Box<dyn tokio::io::AsyncRead + Unpin + Send>;
type BoxWr = Box<dyn tokio::io::AsyncWrite + Unpin + Send>;

/// Handshake + approval + video/input loops (shared by all transports).
async fn run_session<R, W>(
    mut rd: R,
    mut wr: W,
    password: &str,
    shared: Arc<Mutex<Shared>>,
    mut rx_out: Receiver<Packet>,
    mut disconnect: tokio::sync::watch::Receiver<bool>,
) -> Result<()>
where
    R: tokio::io::AsyncReadExt + Unpin + Send + 'static,
    W: tokio::io::AsyncWriteExt + Unpin + Send + 'static,
{
    use remote_friend_common::e2e;
    use remote_friend_common::io::{read_blob_limited, read_packet_secure, write_blob, write_packet_secure};
    // A session the computer had accepted plays the "connection ended" sound when it ends.
    struct EndSound(Arc<Mutex<Shared>>);
    impl Drop for EndSound {
        fn drop(&mut self) {
            if self.0.lock().is_ok_and(|s| s.accepted) {
                remote_friend_host::chime::play(remote_friend_host::chime::Chime::Disconnected);
            }
        }
    }
    let _end_sound = EndSound(shared.clone());
    // 1. End-to-end encrypted handshake: both sides prove they know the password, or this
    //    app logs in as a trusted device with its token (no password needed).
    shared.lock().unwrap().status = "Checking the password (encrypted)...".into();
    let hello = tokio::time::timeout(std::time::Duration::from_secs(30), read_blob_limited(&mut rd, 1024))
        .await
        .context("the remote computer did not answer")??;
    let device = shared.lock().unwrap().device.clone().map(|t| t.to_ascii_lowercase());
    // A known device always logs in with its key first (a typed or outdated password doesn't
    // matter, and a one-time password isn't used up); if the computer forgot it, the app tries
    // the password next.
    let device_login = device.is_some() && e2e::parse_hello(&hello)?.device_login();
    shared.lock().unwrap().password_used = !device_login;
    let (hello, secret) = match (&device, device_login) {
        (Some(token), true) => {
            shared.lock().unwrap().status = "Logging in as a trusted device (encrypted)...".into();
            write_blob(&mut wr, &e2e::device_request(token)).await?;
            let second = tokio::time::timeout(std::time::Duration::from_secs(30), read_blob_limited(&mut rd, 1024))
                .await
                .context("the remote computer did not answer")??;
            if !second.starts_with(b"RFE2") {
                let reason = e2e::viewer_result(&second).err().map(|e| e.to_string()).unwrap_or_default();
                let mut sh = shared.lock().unwrap();
                sh.device_rejected = true;
                sh.status = format!("Rejected: {reason}");
                sh.failed = true;
                drop(sh);
                anyhow::bail!("device not trusted");
            }
            (second, token.clone())
        }
        _ => (hello, password.to_string()),
    };
    let (reply, pending) = tokio::task::spawn_blocking(move || e2e::viewer_respond(&hello, &secret)).await??;
    write_blob(&mut wr, &reply.to_bytes()).await?;
    let result = tokio::time::timeout(std::time::Duration::from_secs(30), read_blob_limited(&mut rd, 1024))
        .await
        .context("the remote computer did not answer")??;
    let secure = match e2e::viewer_result(&result).and_then(|mac| pending.finish(mac)) {
        Ok(c) => c,
        Err(e) => {
            let mut sh = shared.lock().unwrap();
            if device_login {
                sh.device_rejected = true;
            } else if e.to_string().contains("wrong password") {
                sh.wrong_password = true;
            }
            sh.status = format!("Rejected: {e}");
            sh.failed = true;
            drop(sh);
            anyhow::bail!("rejected: {e}");
        }
    };
    let e2e::Channel { mut tx, mut rx, direct } = secure;
    let hs = Packet::Handshake(Handshake {
        version: PROTOCOL_VERSION,
        password: String::new(),
        want_video: true,
        want_input: true,
    });
    write_packet_secure(&mut wr, &mut tx, &hs).await?;
    // 2. Login message: who we are, and whether the computer may switch sides with us.
    let me = remote_friend_host::snapshot();
    let auth = serde_json::json!({
        "t": "auth",
        "name": remote_friend_host::public_name(),
        "switch": me.online && !me.id.is_empty(),
        // A token the computer offered no device login for still skips the approval question.
        "device": if device_login { None } else { device.clone() },
        // This install's random id: lets the computer's owner block it if needed.
        "vid": crate::history::viewer_id(),
    });
    write_packet_secure(&mut wr, &mut tx, &Packet::Control(auth.to_string())).await?;
    // Accept / Reject / WaitingForApproval (bounded so a dropped host never hangs forever).
    let approval_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(90);
    loop {
        if *disconnect.borrow() {
            return Ok(());
        }
        let resp = tokio::select! {
            r = tokio::time::timeout_at(approval_deadline, read_packet_secure(&mut rd, &mut rx, 64 * 1024)) => {
                r.context("timed out waiting for the remote computer to accept")??
            }
            _ = disconnect.changed() => return Ok(()),
        };
        match resp {
            Packet::Accept => {
                let mut sh = shared.lock().unwrap();
                sh.status = "Connected".into();
                sh.login_ok = true;
                sh.accepted = true;
                drop(sh);
                remote_friend_host::chime::play(remote_friend_host::chime::Chime::Connected);
                break;
            }
            Packet::Reject(m) => {
                let mut sh = shared.lock().unwrap();
                sh.status = format!("Rejected: {m}");
                sh.failed = true;
                drop(sh);
                anyhow::bail!("rejected: {m}");
            }
            Packet::WaitingForApproval => {
                shared.lock().unwrap().status =
                    "Waiting for the remote computer to accept...".into();
            }
            _ => anyhow::bail!("unexpected reply"),
        }
    }
    let want_sound = shared.lock().unwrap().sound;
    let audio = serde_json::json!({"t": "audio", "on": want_sound});
    write_packet_secure(&mut wr, &mut tx, &Packet::Control(audio.to_string())).await?;

    // Writer: user input, frame acks (the host uses acks to bound latency) and a ping every
    // 2 s (keeps the session alive on a still screen and measures the round trip). Once a
    // direct (peer-to-peer) path is open, everything goes there; a ping still goes through the
    // relay every 10 s so the relay keeps the session.
    use remote_friend_host::p2p;
    let (ack_tx, mut ack_rx) = channel::<u64>(64);
    let (own_tx, mut own_rx) = channel::<Packet>(16);
    let (direct_set, mut direct_set_rx) = channel::<p2p::DirectOut>(2);
    let started = Instant::now();
    let writer = tokio::spawn(async move {
        let mut wr = wr;
        let mut ping = tokio::time::interval(std::time::Duration::from_secs(2));
        let mut relay_ping = tokio::time::interval(std::time::Duration::from_secs(10));
        let mut direct: Option<p2p::DirectOut> = None;
        let ping_packet = || {
            Packet::Control(serde_json::json!({"t": "ping", "ts": started.elapsed().as_millis() as u64}).to_string())
        };
        loop {
            let (p, relay_only) = tokio::select! {
                biased;
                Some(d) = direct_set_rx.recv() => {
                    direct = Some(d);
                    continue;
                }
                p = own_rx.recv() => match p { Some(p) => (p, false), None => break },
                p = rx_out.recv() => match p { Some(p) => (p, false), None => break },
                s = ack_rx.recv() => match s { Some(seq) => (Packet::Ack { seq }, false), None => break },
                _ = ping.tick() => (ping_packet(), false),
                _ = relay_ping.tick() => (ping_packet(), true),
            };
            if !relay_only {
                if let Some(d) = direct.as_mut() {
                    if let Ok(plain) = remote_friend_common::encode(&p) {
                        if d.send(&plain).await {
                            continue;
                        }
                    }
                    direct = None; // the direct path closed: back to the relay
                }
            }
            if write_packet_secure(&mut wr, &mut tx, &p).await.is_err() {
                break;
            }
        }
    });

    // Relay reader in its own task: a read cut short inside select! would lose bytes.
    let (relay_tx, mut relay_rx) = channel::<Result<Packet, String>>(64);
    let reader = tokio::spawn(async move {
        loop {
            let r = read_packet_secure(&mut rd, &mut rx, remote_friend_common::io::MAX_MSG).await;
            let failed = r.is_err();
            if relay_tx.send(r.map_err(|e| format!("{e:#}"))).await.is_err() || failed {
                break;
            }
        }
    });

    // Direct path: offer a data channel to the computer (inside this encrypted session).
    let (direct_in_tx, mut direct_in) = channel::<Packet>(256);
    let mut direct_keys = Some(direct);
    type OfferResult = Result<(String, tokio::sync::oneshot::Sender<String>, tokio::sync::oneshot::Receiver<p2p::Link>)>;
    let mut p2p_setup: Option<std::pin::Pin<Box<dyn std::future::Future<Output = OfferResult> + Send>>> =
        p2p::enabled().then(|| Box::pin(async { p2p::offer(p2p::stun_server().await).await }) as _);
    let mut p2p_answer: Option<tokio::sync::oneshot::Sender<String>> = None;
    let mut p2p_open: Option<tokio::sync::oneshot::Receiver<p2p::Link>> = None;

    // Receiver: video (fresh decoder per connection; P-frames need the chain)
    let mut last = Instant::now();
    let mut n = 0u32;
    let mut total = 0u64;
    let mut h264 = H264Dec::new()?;
    let mut first_frame = false;
    let mut player: Option<crate::audio::Player> = None;
    let mut player_failed = false;
    // The computer answers our pings every 2 s: this long without anything means it is gone
    // (closed, asleep, or its network dropped) even if no link reports an error.
    const SILENCE: std::time::Duration = std::time::Duration::from_secs(15);
    let mut last_rx = Instant::now();
    let mut watchdog = tokio::time::interval(std::time::Duration::from_secs(2));
    loop {
        let pkt = tokio::select! {
            _ = disconnect.changed() => {
                tracing::info!("disconnected by user");
                shared.lock().unwrap().status = "Disconnected".into();
                break;
            }
            r = relay_rx.recv() => match r {
                Some(Ok(p)) => p,
                Some(Err(e)) => {
                    let mut sh = shared.lock().unwrap();
                    sh.status = if format!("{e:#}").contains("end of file") {
                        "The computer closed the connection (RemoteFriends may have been closed there).".into()
                    } else {
                        format!("Connection lost: {e}")
                    };
                    sh.failed = true;
                    break;
                }
                None => {
                    let mut sh = shared.lock().unwrap();
                    sh.status = "The connection to the computer was closed (RemoteFriends may have been closed there).".into();
                    sh.failed = true;
                    break;
                }
            },
            Some(p) = direct_in.recv() => p,
            _ = watchdog.tick() => {
                if last_rx.elapsed() > SILENCE {
                    let mut sh = shared.lock().unwrap();
                    sh.status = "The computer stopped answering (RemoteFriends may have been closed there, or its network dropped).".into();
                    sh.failed = true;
                    break;
                }
                continue;
            }
            r = opt_future(&mut p2p_setup) => {
                p2p_setup = None;
                match r {
                    Ok((sdp, answer_tx, open)) => {
                        let offer = serde_json::json!({"t": "p2p_offer", "sdp": sdp});
                        let _ = own_tx.send(Packet::Control(offer.to_string())).await;
                        p2p_answer = Some(answer_tx);
                        p2p_open = Some(open);
                    }
                    Err(e) => tracing::info!("no direct connection: {e:#}"),
                }
                continue;
            }
            link = opt_future(&mut p2p_open) => {
                p2p_open = None;
                let (Ok(link), Some(keys)) = (link, direct_keys.take()) else {
                    tracing::info!("no direct path (staying on the relay)");
                    continue;
                };
                let p2p::Link { out, mut inc } = link;
                let e2e::DirectPair { tx: dtx, rx: mut drx } = keys;
                let (to_loop, sh) = (direct_in_tx.clone(), shared.clone());
                tokio::spawn(async move {
                    while let Some(ct) = inc.recv().await {
                        let Ok(plain) = drx.decrypt(&ct) else { break };
                        let Ok(p) = remote_friend_common::decode(&plain) else { break };
                        if to_loop.send(p).await.is_err() {
                            break;
                        }
                    }
                    sh.lock().unwrap().direct = false;
                });
                if direct_set.send(p2p::DirectOut { cipher: dtx, out }).await.is_ok() {
                    shared.lock().unwrap().direct = true;
                    tracing::info!("direct connection (peer-to-peer)");
                }
                continue;
            }
        };
        last_rx = Instant::now();
        if let Packet::Control(text) = &pkt {
            if text.contains("\"p2p_answer\"") {
                if let (Some(tx), Ok(v)) = (p2p_answer.take(), serde_json::from_str::<serde_json::Value>(text)) {
                    let _ = tx.send(v.get("sdp").and_then(|x| x.as_str()).unwrap_or("").to_string());
                }
                continue;
            }
            if text.contains("\"p2p_off\"") {
                p2p_answer = None;
                p2p_open = None;
                continue;
            }
            if !on_control(text, &shared, started) {
                break;
            }
            continue;
        }
        if let Packet::File(chunk) = pkt {
            // A download from the remote computer (only while one is in progress).
            let wanted = shared.lock().unwrap().download.as_ref().is_some_and(|d| d.id == chunk.transfer_id);
            if !wanted {
                continue;
            }
            let got = chunk.offset + chunk.data.len() as u64;
            match tokio::task::spawn_blocking(move || remote_friend_host::save_download_chunk(chunk)).await {
                Ok(Ok(Some(path))) => {
                    let mut sh = shared.lock().unwrap();
                    let name = sh.download.take().map(|d| d.name).unwrap_or_default();
                    sh.banner(format!("Downloaded {name} to {path}"));
                    sh.downloaded = Some(path);
                }
                Ok(Ok(None)) => {
                    if let Some(d) = shared.lock().unwrap().download.as_mut() {
                        d.got = got;
                    }
                }
                Ok(Err(e)) => {
                    let mut sh = shared.lock().unwrap();
                    sh.download = None;
                    sh.banner(format!("Download failed: {e:#}"));
                }
                Err(_) => {}
            }
            continue;
        }
        if let Packet::Audio(a) = &pkt {
            if player.is_none() && !player_failed {
                player = crate::audio::Player::start();
                player_failed = player.is_none();
            }
            if let Some(p) = player.as_mut() {
                p.push_opus(&a.data);
            }
            continue;
        }
        if let Packet::Video(f) = pkt {
            n += 1;
            total += 1;
            // Ack on receipt (even if decoding fails, the host's window must not stall).
            let _ = ack_tx.try_send(f.seq);
            let img = match f.codec {
                remote_friend_common::VideoCodec::H264 => match h264.decode_frame(&f.data) {
                    Ok(img) => img,
                    Err(e) => {
                        if total < 10 || total % 100 == 0 {
                            tracing::warn!("h264 frame skipped: {e:#}");
                        }
                        continue;
                    }
                },
                remote_friend_common::VideoCodec::Jpeg => decode_jpeg(&f.data)?,
                remote_friend_common::VideoCodec::RawRgba => continue, // unused
            };
            let mut s = shared.lock().unwrap();
            s.host_w = f.width;
            s.host_h = f.height;
            // Only the newest frame is kept; if the UI hasn't shown the previous one yet it is
            // dropped here, so no queue builds up.
            s.texture = Some((img, f.width, f.height));
            let el = last.elapsed().as_secs_f32();
            if el >= 1.0 {
                s.fps = n as f32 / el;
                n = 0;
                last = Instant::now();
            }
            if !first_frame {
                first_frame = true;
                // Don't lock the same mutex again here (deadlock on the first frame).
                s.status = "Connected".into();
            }
            drop(s);
            if total % 50 == 0 {
                tracing::info!("video: {total} frames received");
            }
        }
    }
    writer.abort();
    reader.abort();
    Ok(())
}

/// Awaits an optional future; pending forever when there is none.
async fn opt_future<F: std::future::Future + Unpin>(f: &mut Option<F>) -> F::Output {
    match f {
        Some(f) => f.await,
        None => std::future::pending().await,
    }
}

fn decode_jpeg(data: &[u8]) -> Result<egui::ColorImage> {
    let dynimg = image::load_from_memory(data).context("jpeg decode")?;
    let rgb = dynimg.to_rgba8();
    let (w, h) = (rgb.width() as usize, rgb.height() as usize);
    let pixels = rgb.into_raw();
    Ok(egui::ColorImage::from_rgba_unmultiplied([w, h], &pixels))
}

/// One decoder per connection (P-frames depend on decoder state).
struct H264Dec {
    dec: openh264::decoder::Decoder,
}

impl H264Dec {
    fn new() -> Result<Self> {
        Ok(Self { dec: openh264::decoder::Decoder::new().context("cannot open the H.264 decoder")? })
    }

    fn decode_frame(&mut self, data: &[u8]) -> Result<egui::ColorImage> {
        use openh264::formats::YUVSource;
        let mut last: Option<(usize, usize, Vec<u8>)> = None;
        for nal in openh264::nal_units(data) {
            match self.dec.decode(nal) {
                Ok(Some(yuv)) => {
                    let (w, h) = yuv.dimensions();
                    let mut rgba = vec![0u8; w * h * 4];
                    yuv.write_rgba8(&mut rgba);
                    last = Some((w, h, rgba));
                }
                Ok(None) => {}
                Err(_) => {} // skip a broken NAL; the next IDR frame recovers
            }
        }
        let (w, h, rgba) = last.context("no decodable frame yet (waiting for a keyframe)")?;
        Ok(egui::ColorImage::from_rgba_unmultiplied([w, h], &rgba))
    }
}

/// A control message from the computer. Returns false when the session is over.
fn on_control(text: &str, shared: &Arc<Mutex<Shared>>, started: Instant) -> bool {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(text) else { return true };
    let str_of = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
    let mut sh = shared.lock().unwrap();
    match v.get("t").and_then(|x| x.as_str()) {
        Some("welcome") => {
            sh.host_os = str_of("os");
            let name: String = str_of("name").chars().filter(|c| !c.is_control()).take(60).collect();
            sh.host_name = Some(name.trim().to_string()).filter(|n| !n.is_empty());
            sh.cursor_in_video = v.get("cursor").and_then(|x| x.as_bool()).unwrap_or(false);
            sh.quality = str_of("preset");
            let token = str_of("device");
            if token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit()) {
                sh.issued_device = Some(token);
                let ask = v.get("ask").and_then(|x| x.as_bool()).unwrap_or(false);
                sh.banner(if ask {
                    "This computer now trusts this device: no password next time (its owner still confirms)."
                } else {
                    "This computer now trusts this device: next time no password is needed."
                });
            }
            if let Some(p) = v.get("perms") {
                sh.perms = parse_perms(p);
            }
            if let Some(m) = v.get("monitors") {
                parse_monitors(m, &mut sh);
            }
        }
        Some("monitors") => {
            let before = sh.monitor;
            parse_monitors(&v, &mut sh);
            if sh.monitor != before {
                let shown = format!("Now showing screen {}", sh.monitor + 1);
                sh.banner(shown);
            }
        }
        Some("monitor_no") => {
            sh.screen_refused = Some(v.get("i").and_then(|x| x.as_u64()).unwrap_or(u64::MAX) as usize);
            sh.banner("The computer's user kept the current screen.");
        }
        Some("share_no") => sh.share_answer = Some(false),
        Some("share_ok") => {
            sh.share_answer = Some(true);
            sh.banner("The computer's user is sharing more screens: RemoteFriends restarts there. Connect again in a moment.");
        }
        Some("perms") => {
            let new = parse_perms(&v);
            let old = sh.perms;
            sh.perms = new;
            let change = |allowed: bool, was: bool, what: &str| -> Option<String> {
                (allowed != was).then(|| {
                    format!("{what} {}", if allowed { "allowed again" } else { "turned off by the computer's user" })
                })
            };
            let msgs: Vec<String> = [
                change(new.control, old.control, "Mouse and keyboard"),
                change(new.sound, old.sound, "Sound"),
                change(new.files, old.files, "File transfer"),
                change(new.clipboard, old.clipboard, "Clipboard sync"),
            ]
            .into_iter()
            .flatten()
            .collect();
            if !msgs.is_empty() {
                sh.banner(msgs.join(" · "));
            }
        }
        Some("clip") => sh.clip_in = Some(str_of("text")),
        Some("quality") => sh.quality = str_of("p"),
        Some("pong") => {
            if let Some(ts) = v.get("ts").and_then(|x| x.as_u64()) {
                sh.rtt = (started.elapsed().as_millis() as u64).saturating_sub(ts) as u32;
            }
        }
        Some("file_progress") => {
            let got = v.get("got").and_then(|x| x.as_u64());
            if let (Some(u), Some(got)) = (sh.upload.as_mut(), got) {
                u.1 = got;
            }
        }
        Some("file_done") => {
            sh.upload = None;
            let msg = format!("Sent {}: saved on the remote computer as {}", str_of("name"), str_of("path"));
            sh.sent.insert(0, (str_of("name"), str_of("path")));
            sh.sent.truncate(5);
            sh.banner(msg);
        }
        Some("files_access") => {
            let level = str_of("level");
            if sh.files_level == "wait" && matches!(level.as_str(), "shared" | "disk" | "all") {
                sh.files_refresh = true;
            }
            sh.files_level = level;
            sh.files_shared = str_of("shared");
            sh.files_max = v.get("max").and_then(|x| x.as_u64()).unwrap_or(0);
        }
        Some("ls") => {
            let entries = v
                .get("entries")
                .and_then(|e| e.as_array())
                .map(|list| {
                    list.iter()
                        .map(|e| {
                            let name = e.get("n").and_then(|x| x.as_str()).unwrap_or("").to_string();
                            let dir = e.get("d").and_then(|x| x.as_bool()).unwrap_or(false);
                            (name, dir, e.get("s").and_then(|x| x.as_u64()).unwrap_or(0))
                        })
                        .collect()
                })
                .unwrap_or_default();
            let error = v.get("error").and_then(|x| x.as_str()).map(String::from);
            let parent = v.get("parent").and_then(|x| x.as_str()).map(String::from);
            sh.ls_asked = None;
            if v.get("wait").and_then(|x| x.as_bool()) == Some(true) {
                sh.files_level = "wait".into();
            }
            if let Some(level) = v.get("level").and_then(|x| x.as_str()) {
                sh.files_level = level.to_string();
            }
            // An error keeps the folder that was shown (a refused folder doesn't empty the list).
            match (error, sh.remote_dir.take()) {
                (Some(e), Some(mut old)) if !old.path.is_empty() || !old.entries.is_empty() => {
                    old.error = Some(e);
                    sh.remote_dir = Some(old);
                }
                (error, _) => sh.remote_dir = Some(RemoteDir { path: str_of("path"), parent, entries, error }),
            }
        }
        Some("get_err") => {
            sh.download = None;
            let msg = format!("Download failed: {}", str_of("msg"));
            sh.banner(msg);
        }
        Some("file_err") => {
            sh.upload = None;
            let msg = format!("File not sent: {}", str_of("msg"));
            sh.banner(msg);
        }
        Some("note") => sh.banner(str_of("text")),
        Some("host_busy") => {
            if v.get("on").and_then(|x| x.as_bool()) == Some(true) {
                sh.banner("The computer's user is using the mouse: yours waits until they stop");
            }
        }
        Some("switch_req") => sh.switch_req = true,
        Some("switch_ok") => sh.switch_ok = true,
        Some("switch_no") => sh.banner("The other side did not switch."),
        Some("ended") => {
            sh.status = str_of("msg");
            sh.failed = true;
            return false;
        }
        _ => {}
    }
    true
}

/// One of the computer's screens, as the viewer lists them.
#[derive(Clone, Debug, PartialEq)]
pub struct ScreenInfo {
    pub i: usize,
    pub label: String,
    /// false: switching there needs the OK of the computer's user.
    pub open: bool,
    pub primary: bool,
    /// false: the computer's desktop doesn't give it to RemoteFriends (Wayland: not picked in its
    /// sharing dialog); asking for it asks the computer's user to share more screens.
    pub shared: bool,
    /// Place and size on that computer's desktop (computers before v0.15 send no place).
    pub x: i64,
    pub y: i64,
    pub w: u64,
    pub h: u64,
}

fn parse_monitors(v: &serde_json::Value, sh: &mut Shared) {
    let list = v.get("list").and_then(|l| l.as_array()).cloned().unwrap_or_default();
    sh.monitors = list
        .iter()
        .filter_map(|m| {
            let i = m.get("i")?.as_u64()? as usize;
            let num = |k: &str| m.get(k).and_then(|x| x.as_u64()).unwrap_or(0);
            let name = m.get("name").and_then(|x| x.as_str()).unwrap_or("Screen");
            let (w, h) = (num("w"), num("h"));
            let label = if name.starts_with("Screen ") {
                format!("Screen {} · {w}×{h}", i + 1)
            } else {
                format!("Screen {} · {name} · {w}×{h}", i + 1)
            };
            Some(ScreenInfo {
                i,
                label,
                shared: true,
                // Computers before v0.14 don't say: every screen was open then.
                open: m.get("open").and_then(|x| x.as_bool()).unwrap_or(true),
                primary: m.get("primary").and_then(|x| x.as_bool()).unwrap_or(false),
                x: m.get("x").and_then(|x| x.as_i64()).unwrap_or(0),
                y: m.get("y").and_then(|x| x.as_i64()).unwrap_or(0),
                w,
                h,
            })
        })
        .collect();
    // Screens the desktop didn't share (v0.15.1 on): shown, but only to ask for.
    let unshared = v.get("unshared").and_then(|l| l.as_array()).cloned().unwrap_or_default();
    let num = |m: &serde_json::Value, k: &str| m.get(k).and_then(|x| x.as_i64()).unwrap_or(0);
    for m in &unshared {
        let Some(i) = m.get("i").and_then(|x| x.as_u64()).map(|i| i as usize) else { continue };
        if sh.monitors.iter().any(|s| s.i == i) {
            continue;
        }
        let (w, h) = (num(m, "w").max(0) as u64, num(m, "h").max(0) as u64);
        sh.monitors.push(ScreenInfo {
            i,
            label: format!("Screen {} · {w}×{h}", i + 1),
            shared: false,
            open: false,
            primary: false,
            x: num(m, "x"),
            y: num(m, "y"),
            w,
            h,
        });
    }
    sh.monitor = v.get("current").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
}

fn parse_perms(v: &serde_json::Value) -> Perms {
    let b = |k: &str| v.get(k).and_then(|x| x.as_bool()).unwrap_or(true);
    Perms { control: b("control"), sound: b("sound"), files: b("files"), clipboard: b("clipboard") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screens_keep_their_place_and_whether_they_ask() {
        let mut sh = Shared::new(false, None);
        let v = serde_json::json!({"current": 1, "list": [
            {"i": 0, "name": "DP-1", "w": 1920, "h": 1080, "primary": true, "open": true, "x": 0, "y": 0},
            {"i": 1, "name": "Screen 2", "w": 1280, "h": 1024, "open": false, "x": -1280, "y": 56},
        ]});
        parse_monitors(&v, &mut sh);
        assert_eq!(sh.monitor, 1);
        assert_eq!(sh.monitors[0].label, "Screen 1 · DP-1 · 1920×1080");
        assert_eq!(sh.monitors[1].label, "Screen 2 · 1280×1024");
        assert!(sh.monitors[0].primary && sh.monitors[0].open);
        assert!(!sh.monitors[1].open);
        assert_eq!((sh.monitors[1].x, sh.monitors[1].y), (-1280, 56));
    }

    #[test]
    fn older_computers_send_screens_without_place_or_answer() {
        let mut sh = Shared::new(false, None);
        parse_monitors(&serde_json::json!({"list": [{"i": 0, "w": 800, "h": 600}, {"i": 1, "w": 800, "h": 600}]}), &mut sh);
        assert_eq!(sh.monitor, 0);
        assert!(sh.monitors.iter().all(|s| s.open && s.x == 0 && s.y == 0));
    }

    #[test]
    fn screens_the_desktop_did_not_share_can_only_be_asked_for() {
        let mut sh = Shared::new(false, None);
        let v = serde_json::json!({"current": 0, "list": [{"i": 0, "w": 1920, "h": 1080, "x": 1920, "y": 0}],
            "unshared": [{"i": 1, "name": "DP-5", "w": 1920, "h": 1080, "x": 0, "y": 0}]});
        parse_monitors(&v, &mut sh);
        assert_eq!(sh.monitors.len(), 2);
        assert!(sh.monitors[0].shared && !sh.monitors[1].shared && !sh.monitors[1].open);
        assert_eq!((sh.monitors[1].i, sh.monitors[1].x), (1, 0));
    }
}
